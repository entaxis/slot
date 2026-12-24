//! The rows of the ids: the file `orders-1.jsonl` of the state directory.
//!
//! One row per id, saved before the service acts on its order: a line with
//! the id, the tree, the commit, the name of the check, the job number
//! kept for it, the caller that ordered it and the time. When the order
//! has its first answer, a second line has the id and the octets of that
//! answer, and with them what is saved of the file of the check's output
//! ([`super::output`]). An order that gets a lasting refusal has both in
//! its one line, without a job number.
//!
//! The file only grows: no order and no command deletes a row, so an id is
//! never free again. Each line is written in one write and synced to disk
//! before the service goes on. A line that was not written to its end is
//! cut off again, at once or by the daemon that starts next; a whole line
//! that is no row stops the start.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::frame::Check;
use super::output::Kept;

/// The name of the file in the state directory.
pub const FILE: &str = "orders-1.jsonl";

/// What is saved for one id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// What the order named.
    pub check: Check,
    /// The job number kept for the check; `None` for an order that was
    /// refused before one was kept.
    pub job: Option<i64>,
    /// The octets of the first answer, without the line feed; `None` while
    /// the order has none.
    pub first: Option<String>,
    /// The caller whose order saved the row: the SHA-256 of the
    /// certificate it showed. `None` in a row of a release that saved
    /// none.
    pub caller: Option<String>,
    /// What is saved of the file of the check's output; `None` without
    /// such a file.
    pub output: Option<Kept>,
}

/// One line of the file.
#[derive(Debug, Serialize, Deserialize)]
struct Line {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    job: Option<i64>,
    #[serde(default)]
    at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    caller: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output: Option<Kept>,
}

/// The rows, in memory and in their file.
#[derive(Debug)]
pub struct Rows {
    file: File,
    by_id: BTreeMap<String, Row>,
    /// The ids with a saved output, the oldest first.
    outputs: Vec<String>,
    /// The octets of the file: where the next line starts.
    len: u64,
    /// A part of a line is in the file and could not be cut off: nothing
    /// is written behind it.
    broken: bool,
    /// A test seam: the next line is written up to this octet, and its
    /// write fails.
    #[cfg(test)]
    fail_after: Option<usize>,
    /// A test seam: the next cut of a part of a line fails.
    #[cfg(test)]
    fail_cut: bool,
}

fn no_row(n: usize, why: &str) -> io::Error {
    let why = format!("line {n} is no row: {why}");
    io::Error::new(io::ErrorKind::InvalidData, why)
}

impl Rows {
    /// Opens the file of `state_dir` and reads every line of it. A last
    /// line that was not written to its end is no row and is cut off. A
    /// whole line that is no row is an error: the file is not what the
    /// service wrote.
    pub fn open(state_dir: &Path) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .mode(0o600)
            .open(state_dir.join(FILE))?;
        let mut text = Vec::new();
        file.read_to_end(&mut text)?;
        let whole = text
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |at| at + 1);
        if whole < text.len() {
            text.truncate(whole);
            file.set_len(whole as u64)?;
            file.sync_data()?;
        }
        let mut rows = BTreeMap::new();
        let mut outputs = Vec::new();
        for (n, line) in text.split_inclusive(|b| *b == b'\n').enumerate() {
            let line = &line[..line.len() - 1];
            let l = serde_json::from_slice::<Line>(line);
            let l = l.map_err(|e| no_row(n + 1, &e.to_string()))?;
            if let (Some(tree), Some(commit), Some(name)) = (l.tree, l.commit, l.name) {
                let row = Row {
                    check: Check { tree, commit, name },
                    job: l.job,
                    first: l.answer,
                    caller: l.caller,
                    output: None,
                };
                rows.entry(l.id).or_insert(row);
            } else {
                let Some(row) = rows.get_mut(&l.id) else {
                    return Err(no_row(n + 1, "an answer for an id without a row"));
                };
                if row.first.is_none() {
                    row.first = l.answer;
                    row.output = l.output;
                    if row.output.is_some() {
                        outputs.push(l.id);
                    }
                }
            }
        }
        Ok(Self {
            file,
            by_id: rows,
            outputs,
            len: whole as u64,
            broken: false,
            #[cfg(test)]
            fail_after: None,
            #[cfg(test)]
            fail_cut: false,
        })
    }

    /// The row of the id `id`.
    pub fn get(&self, id: &str) -> Option<&Row> {
        self.by_id.get(id)
    }

    /// The highest job number a row keeps; 0 without one.
    pub fn highest_job(&self) -> i64 {
        let jobs = self.by_id.values().filter_map(|r| r.job);
        jobs.max().unwrap_or(0)
    }

    /// The ids of the rows without a first answer, with what each named
    /// and the job number kept for it.
    pub fn open_rows(&self) -> impl Iterator<Item = (&str, &Check, i64)> {
        let open = self.by_id.iter().filter(|(_, r)| r.first.is_none());
        open.filter_map(|(id, r)| Some((id.as_str(), &r.check, r.job?)))
    }

    /// The ids whose saved output is older than the newest `kept` ones,
    /// the oldest first: the files of these are not kept.
    pub fn beyond(&self, kept: usize) -> &[String] {
        &self.outputs[..self.outputs.len().saturating_sub(kept)]
    }

    /// Saves the row of the id `id` before its order is carried out: what
    /// it named, the job number kept for its check, and the caller
    /// `caller` that ordered it.
    pub fn save(
        &mut self,
        id: &str,
        check: &Check,
        job: i64,
        at_ms: i64,
        caller: &str,
    ) -> io::Result<()> {
        self.insert(id, check, Some(job), None, at_ms, caller)
    }

    /// Saves the row of an id whose order, of the caller `caller`, got the
    /// lasting refusal that the line `first` says.
    pub fn save_refused(
        &mut self,
        id: &str,
        check: &Check,
        first: &str,
        at_ms: i64,
        caller: &str,
    ) -> io::Result<()> {
        self.insert(id, check, None, Some(first), at_ms, caller)
    }

    fn insert(
        &mut self,
        id: &str,
        check: &Check,
        job: Option<i64>,
        first: Option<&str>,
        at_ms: i64,
        caller: &str,
    ) -> io::Result<()> {
        if self.by_id.contains_key(id) {
            return Err(io::Error::other("the id has a row"));
        }
        self.append(&Line {
            id: id.to_string(),
            tree: Some(check.tree.clone()),
            commit: Some(check.commit.clone()),
            name: Some(check.name.clone()),
            job,
            at_ms,
            answer: first.map(str::to_string),
            caller: Some(caller.to_string()),
            output: None,
        })?;
        let row = Row {
            check: check.clone(),
            job,
            first: first.map(str::to_string),
            caller: Some(caller.to_string()),
            output: None,
        };
        self.by_id.insert(id.to_string(), row);
        Ok(())
    }

    /// Saves the first answer `first` of the id `id`, whose row is there
    /// and has none, and with it what `output` says of the file of the
    /// check's output: one line, so the answer and the file are saved
    /// together or not at all.
    pub fn save_first(
        &mut self,
        id: &str,
        first: &str,
        output: Option<&Kept>,
        at_ms: i64,
    ) -> io::Result<()> {
        if self.by_id.get(id).is_none_or(|r| r.first.is_some()) {
            return Err(io::Error::other("the id has no row without an answer"));
        }
        self.append(&Line {
            id: id.to_string(),
            tree: None,
            commit: None,
            name: None,
            job: None,
            at_ms,
            answer: Some(first.to_string()),
            caller: None,
            output: output.cloned(),
        })?;
        if let Some(row) = self.by_id.get_mut(id) {
            row.first = Some(first.to_string());
            row.output = output.cloned();
            if output.is_some() {
                self.outputs.push(id.to_string());
            }
        }
        Ok(())
    }

    /// Writes one line in one write and syncs it to disk. What a write
    /// that failed left of the line is cut off, so that the next line
    /// starts a line of its own; if that fails too, no line is written any
    /// more.
    fn append(&mut self, line: &Line) -> io::Result<()> {
        if self.broken {
            return Err(io::Error::other("a part of a line could not be cut off"));
        }
        let mut octets = serde_json::to_vec(line).map_err(io::Error::other)?;
        octets.push(b'\n');
        let written = self.write(&octets).and_then(|()| self.file.sync_data());
        if let Err(e) = written {
            self.broken = self.cut().is_err();
            return Err(e);
        }
        self.len += octets.len() as u64;
        Ok(())
    }

    /// Cuts off what a write that failed left of a line.
    fn cut(&mut self) -> io::Result<()> {
        #[cfg(test)]
        if std::mem::take(&mut self.fail_cut) {
            return Err(io::Error::other("a cut that fails, for a test"));
        }
        self.file.set_len(self.len)?;
        self.file.sync_data()
    }

    fn write(&mut self, octets: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        if let Some(part) = self.fail_after.take() {
            self.file.write_all(&octets[..part.min(octets.len())])?;
            return Err(io::Error::other("a write that fails, for a test"));
        }
        self.file.write_all(octets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(name: &str) -> Check {
        Check {
            tree: "t1".into(),
            commit: "0".repeat(40),
            name: name.into(),
        }
    }

    #[test]
    fn a_whole_line_of_the_file_that_is_no_row_stops_the_start() {
        let d = tempfile::tempdir().unwrap();
        {
            let mut rows = Rows::open(d.path()).unwrap();
            rows.save("o-1", &check("a"), 1, 10, "c-1").unwrap();
        }
        // Half a line, and a whole line written behind it.
        let path = d.path().join(FILE);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str(r#"{"id":"o-2","tree":"t1","comm"#);
        text.push_str(r#"{"id":"o-3","tree":"t1","commit":"0","name":"a","job":3,"at_ms":1}"#);
        text.push('\n');
        std::fs::write(&path, text).unwrap();
        assert!(Rows::open(d.path()).is_err());
    }

    #[test]
    fn a_line_whose_write_fails_is_cut_off_and_the_next_row_is_whole() {
        let d = tempfile::tempdir().unwrap();
        let mut rows = Rows::open(d.path()).unwrap();
        rows.save("o-1", &check("a"), 1, 10, "c-1").unwrap();
        rows.fail_after = Some(12);
        assert!(rows.save("o-2", &check("a"), 2, 11, "c-1").is_err());
        assert_eq!(rows.get("o-2"), None);
        rows.save("o-3", &check("a"), 3, 12, "c-1").unwrap();
        rows.fail_after = Some(5);
        assert!(rows.save_first("o-1", "{}", None, 13).is_err());
        assert_eq!(rows.get("o-1").unwrap().first, None);
        rows.save_first("o-1", "{\"ok\":true}", None, 14).unwrap();
        drop(rows);
        let text = std::fs::read_to_string(d.path().join(FILE)).unwrap();
        assert_eq!(text.lines().count(), 3, "{text}");
        let rows = Rows::open(d.path()).unwrap();
        assert_eq!(rows.get("o-2"), None);
        assert_eq!(rows.get("o-3").and_then(|r| r.job), Some(3));
        let first = rows.get("o-1").and_then(|r| r.first.as_deref());
        assert_eq!(first, Some("{\"ok\":true}"));
    }

    #[test]
    fn after_a_part_of_a_line_that_cannot_be_cut_off_no_line_is_written_any_more() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join(FILE);
        let mut rows = Rows::open(d.path()).unwrap();
        rows.save("o-1", &check("a"), 1, 10, "c-1").unwrap();
        let whole = std::fs::read(&path).unwrap();
        // A write that fails after 12 octets, and a cut that fails too.
        rows.fail_after = Some(12);
        rows.fail_cut = true;
        assert!(rows.save("o-2", &check("a"), 2, 11, "c-1").is_err());
        let half = std::fs::read(&path).unwrap();
        assert_eq!(half.len(), whole.len() + 12);
        // No save writes a line behind that part, and each says why.
        let why = "a part of a line could not be cut off";
        let row = rows.save("o-3", &check("a"), 3, 12, "c-1");
        assert_eq!(row.unwrap_err().to_string(), why);
        let answer = rows.save_first("o-1", "{}", None, 13);
        assert_eq!(answer.unwrap_err().to_string(), why);
        let refused = rows.save_refused("o-4", &check("a"), "{}", 14, "c-1");
        assert_eq!(refused.unwrap_err().to_string(), why);
        assert_eq!(std::fs::read(&path).unwrap(), half);
        // In memory is the row that was saved, without an answer.
        let kept = rows.get("o-1").unwrap();
        assert_eq!((kept.job, kept.first.as_deref()), (Some(1), None));
        for id in ["o-2", "o-3", "o-4"] {
            assert_eq!(rows.get(id), None, "{id}");
        }
        drop(rows);
        // The rows that are opened again cut the part off and save.
        let mut rows = Rows::open(d.path()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), whole);
        rows.save("o-2", &check("a"), 2, 15, "c-1").unwrap();
        rows.save_first("o-1", "{}", None, 16).unwrap();
        drop(rows);
        let rows = Rows::open(d.path()).unwrap();
        assert_eq!(rows.get("o-2").and_then(|r| r.job), Some(2));
        let first = rows.get("o-1").and_then(|r| r.first.as_deref());
        assert_eq!(first, Some("{}"));
    }

    #[test]
    fn an_answer_for_an_id_without_a_row_stops_the_start() {
        let d = tempfile::tempdir().unwrap();
        let line = "{\"id\":\"o-9\",\"at_ms\":1,\"answer\":\"{}\"}\n";
        std::fs::write(d.path().join(FILE), line).unwrap();
        assert!(Rows::open(d.path()).is_err());
    }

    #[test]
    fn a_row_is_read_back_with_its_job_and_its_first_answer() {
        let d = tempfile::tempdir().unwrap();
        let mut rows = Rows::open(d.path()).unwrap();
        assert_eq!(rows.highest_job(), 0);
        rows.save("o-1", &check("unit"), 7, 1, "c-1").unwrap();
        rows.save("o-2", &check("unit"), 9, 2, "c-1").unwrap();
        rows.save_refused("o-3", &check("lint"), "{\"ok\":false}", 3, "c-1")
            .unwrap();
        rows.save_first("o-1", "{\"ok\":true}", None, 4).unwrap();
        // An id has one row, and a row one first answer.
        assert!(rows.save("o-1", &check("lint"), 8, 5, "c-1").is_err());
        assert!(rows.save_first("o-1", "{}", None, 5).is_err());
        assert!(rows.save_first("o-0", "{}", None, 5).is_err());
        drop(rows);
        let rows = Rows::open(d.path()).unwrap();
        let first = rows.get("o-1").unwrap();
        assert_eq!(first.check, check("unit"));
        assert_eq!(first.job, Some(7));
        assert_eq!(first.first.as_deref(), Some("{\"ok\":true}"));
        let refused = rows.get("o-3").unwrap();
        assert_eq!((refused.job, refused.check.name.as_str()), (None, "lint"));
        assert_eq!(refused.first.as_deref(), Some("{\"ok\":false}"));
        assert_eq!(rows.get("o-0"), None);
        assert_eq!(rows.highest_job(), 9);
        let open: Vec<_> = rows.open_rows().map(|(id, _, job)| (id, job)).collect();
        assert_eq!(open, [("o-2", 9)]);
    }

    #[test]
    fn a_row_keeps_its_caller_and_what_is_saved_of_its_output() {
        let d = tempfile::tempdir().unwrap();
        let output = |length| Kept {
            length,
            sha256: "0".repeat(64),
            left_out: 2,
        };
        let mut rows = Rows::open(d.path()).unwrap();
        for (id, job) in [("o-3", 1), ("o-1", 2), ("o-2", 3), ("o-4", 4)] {
            rows.save(id, &check("unit"), job, 1, "c-1").unwrap();
        }
        rows.save_refused("o-5", &check("unit"), "{}", 2, "c-2")
            .unwrap();
        // The outputs in the order they were saved, which is not that of
        // the ids; an answer without an output is none of them.
        rows.save_first("o-3", "{}", Some(&output(3)), 3).unwrap();
        rows.save_first("o-4", "{}", None, 4).unwrap();
        rows.save_first("o-1", "{}", Some(&output(1)), 5).unwrap();
        assert_eq!(rows.beyond(2), [""; 0]);
        rows.save_first("o-2", "{}", Some(&output(2)), 6).unwrap();
        for _ in 0..2 {
            assert_eq!(rows.beyond(4), [""; 0]);
            assert_eq!(rows.beyond(2), ["o-3"]);
            assert_eq!(rows.beyond(1), ["o-3", "o-1"]);
            assert_eq!(rows.beyond(0), ["o-3", "o-1", "o-2"]);
            let row = rows.get("o-3").unwrap();
            assert_eq!(row.caller.as_deref(), Some("c-1"));
            assert_eq!(row.output, Some(output(3)));
            assert_eq!(rows.get("o-4").unwrap().output, None);
            let refused = rows.get("o-5").unwrap();
            assert_eq!(refused.caller.as_deref(), Some("c-2"));
            assert_eq!(refused.output, None);
            // The rows that are opened again read the same.
            rows = Rows::open(d.path()).unwrap();
        }
    }

    #[test]
    fn a_row_of_a_release_that_saved_no_caller_and_no_output_is_read() {
        let d = tempfile::tempdir().unwrap();
        let lines = "{\"id\":\"o-1\",\"tree\":\"t1\",\"commit\":\"0\",\"name\":\"a\",\"job\":3,\
                     \"at_ms\":1}\n{\"id\":\"o-1\",\"at_ms\":2,\"answer\":\"{}\"}\n";
        std::fs::write(d.path().join(FILE), lines).unwrap();
        let rows = Rows::open(d.path()).unwrap();
        let row = rows.get("o-1").unwrap();
        assert_eq!((row.job, row.first.as_deref()), (Some(3), Some("{}")));
        assert_eq!((row.caller.as_deref(), row.output.as_ref()), (None, None));
        assert_eq!(rows.beyond(0), [""; 0]);
    }

    #[test]
    fn a_last_line_that_was_not_written_to_its_end_is_no_row() {
        let d = tempfile::tempdir().unwrap();
        let mut rows = Rows::open(d.path()).unwrap();
        rows.save("o-1", &check("unit"), 7, 1, "c-1").unwrap();
        drop(rows);
        let path = d.path().join(FILE);
        let mut text = std::fs::read(&path).unwrap();
        text.extend_from_slice(b"{\"id\":\"o-2\",\"tree\":\"t1\",\"comm");
        std::fs::write(&path, text).unwrap();
        let mut rows = Rows::open(d.path()).unwrap();
        assert_eq!(rows.get("o-2"), None);
        // The half line is cut off: the file ends with the row of `o-1`,
        // whose last field is its caller.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.ends_with("\"at_ms\":1,\"caller\":\"c-1\"}\n"),
            "{text}"
        );
        // The next row is on a line of its own.
        rows.save("o-3", &check("unit"), 8, 2, "c-1").unwrap();
        drop(rows);
        let rows = Rows::open(d.path()).unwrap();
        assert_eq!(rows.get("o-2"), None);
        assert_eq!(rows.get("o-3").and_then(|r| r.job), Some(8));
        assert_eq!(rows.get("o-1").and_then(|r| r.job), Some(7));
    }
}

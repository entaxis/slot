//! The rows of the ids: the file `orders-1.jsonl` of the state directory.
//!
//! One row per id, saved before the service acts on its order: a line with
//! the id, the tree, the commit, the name of the check, the job number
//! kept for it and the time. When the order has its first answer, a second
//! line has the id and the octets of that answer. An order that gets a
//! lasting refusal has both in its one line, without a job number.
//!
//! The file only grows: no order and no command deletes a row, so an id is
//! never free again. Each line is written in one write and synced to disk
//! before the service goes on.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::frame::Check;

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
}

/// The rows, in memory and in their file.
#[derive(Debug)]
pub struct Rows {
    file: File,
    rows: BTreeMap<String, Row>,
}

impl Rows {
    /// Opens the file of `state_dir` and reads every line of it. A last
    /// line that was not written to its end is no row.
    pub fn open(state_dir: &Path) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .mode(0o600)
            .open(state_dir.join(FILE))?;
        let mut text = Vec::new();
        file.read_to_end(&mut text)?;
        let mut rows = BTreeMap::new();
        for line in text.split(|b| *b == b'\n') {
            let Ok(l) = serde_json::from_slice::<Line>(line) else {
                continue;
            };
            match (l.tree, l.commit, l.name) {
                (Some(tree), Some(commit), Some(name)) => {
                    let row = Row {
                        check: Check { tree, commit, name },
                        job: l.job,
                        first: l.answer,
                    };
                    rows.entry(l.id).or_insert(row);
                }
                _ => {
                    if let Some(row) = rows.get_mut(&l.id)
                        && row.first.is_none()
                    {
                        row.first = l.answer;
                    }
                }
            }
        }
        // The next line starts a line of its own.
        if text.last().is_some_and(|b| *b != b'\n') {
            file.write_all(b"\n")?;
            file.sync_data()?;
        }
        Ok(Self { file, rows })
    }

    /// The row of the id `id`.
    pub fn get(&self, id: &str) -> Option<&Row> {
        self.rows.get(id)
    }

    /// The highest job number a row keeps; 0 without one.
    pub fn highest_job(&self) -> i64 {
        let jobs = self.rows.values().filter_map(|r| r.job);
        jobs.max().unwrap_or(0)
    }

    /// The ids of the rows without a first answer, with what each named
    /// and the job number kept for it.
    pub fn open_rows(&self) -> impl Iterator<Item = (&str, &Check, i64)> {
        let open = self.rows.iter().filter(|(_, r)| r.first.is_none());
        open.filter_map(|(id, r)| Some((id.as_str(), &r.check, r.job?)))
    }

    /// Saves the row of the id `id` before its order is carried out: what
    /// it named and the job number kept for its check.
    pub fn save(&mut self, id: &str, check: &Check, job: i64, at_ms: i64) -> io::Result<()> {
        self.insert(id, check, Some(job), None, at_ms)
    }

    /// Saves the row of an id whose order got the lasting refusal that the
    /// line `first` says.
    pub fn save_refused(
        &mut self,
        id: &str,
        check: &Check,
        first: &str,
        at_ms: i64,
    ) -> io::Result<()> {
        self.insert(id, check, None, Some(first), at_ms)
    }

    fn insert(
        &mut self,
        id: &str,
        check: &Check,
        job: Option<i64>,
        first: Option<&str>,
        at_ms: i64,
    ) -> io::Result<()> {
        if self.rows.contains_key(id) {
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
        })?;
        let row = Row {
            check: check.clone(),
            job,
            first: first.map(str::to_string),
        };
        self.rows.insert(id.to_string(), row);
        Ok(())
    }

    /// Saves the first answer `first` of the id `id`, whose row is there
    /// and has none.
    pub fn save_first(&mut self, id: &str, first: &str, at_ms: i64) -> io::Result<()> {
        if self.rows.get(id).is_none_or(|r| r.first.is_some()) {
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
        })?;
        if let Some(row) = self.rows.get_mut(id) {
            row.first = Some(first.to_string());
        }
        Ok(())
    }

    /// Writes one line in one write and syncs it to disk.
    fn append(&mut self, line: &Line) -> io::Result<()> {
        let mut octets = serde_json::to_vec(line).map_err(io::Error::other)?;
        octets.push(b'\n');
        self.file.write_all(&octets)?;
        self.file.sync_data()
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
            rows.save("o-1", &check("a"), 1, 10).unwrap();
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
    fn a_row_is_read_back_with_its_job_and_its_first_answer() {
        let d = tempfile::tempdir().unwrap();
        let mut rows = Rows::open(d.path()).unwrap();
        assert_eq!(rows.highest_job(), 0);
        rows.save("o-1", &check("unit"), 7, 1).unwrap();
        rows.save("o-2", &check("unit"), 9, 2).unwrap();
        rows.save_refused("o-3", &check("lint"), "{\"ok\":false}", 3)
            .unwrap();
        rows.save_first("o-1", "{\"ok\":true}", 4).unwrap();
        // An id has one row, and a row one first answer.
        assert!(rows.save("o-1", &check("lint"), 8, 5).is_err());
        assert!(rows.save_first("o-1", "{}", 5).is_err());
        assert!(rows.save_first("o-0", "{}", 5).is_err());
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
    fn a_last_line_that_was_not_written_to_its_end_is_no_row() {
        let d = tempfile::tempdir().unwrap();
        let mut rows = Rows::open(d.path()).unwrap();
        rows.save("o-1", &check("unit"), 7, 1).unwrap();
        drop(rows);
        let path = d.path().join(FILE);
        let mut text = std::fs::read(&path).unwrap();
        text.extend_from_slice(b"{\"id\":\"o-2\",\"tree\":\"t1\",\"comm");
        std::fs::write(&path, text).unwrap();
        let mut rows = Rows::open(d.path()).unwrap();
        assert_eq!(rows.get("o-2"), None);
        // The next row is on a line of its own.
        rows.save("o-3", &check("unit"), 8, 2).unwrap();
        drop(rows);
        let rows = Rows::open(d.path()).unwrap();
        assert_eq!(rows.get("o-2"), None);
        assert_eq!(rows.get("o-3").and_then(|r| r.job), Some(8));
        assert_eq!(rows.get("o-1").and_then(|r| r.job), Some(7));
    }
}

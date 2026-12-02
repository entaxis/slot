//! What the last sync of a tree sent, so a repeat sync reads only the
//! files that changed.
//!
//! A sync compares files by content (`--checksum`, [`crate::sync::sync`]),
//! and rsync reads every file it lists to do that: in a tree of 3 GB each
//! sync read 3.4 GB. After a sync that ended well the client keeps, beside
//! the sent list of that mirror, the stamp of every regular file it listed
//! ([`Stamp`]: size, modification time, inode and change time) and the
//! destination it went to. The next sync of that mirror first runs the same
//! rsync as a dry run without `--checksum`: no file is read on either side,
//! and its lines name what the server lacks, holds at another size, or would
//! delete ([`dry_items`]). A file whose stamp here is the kept one and that
//! the server holds at its size is not compared again. Every other file
//! goes by content, in an rsync that lists only those files and deletes only
//! what the dry run named ([`Pick`], [`rules`]); with nothing to send or
//! delete no second rsync runs.
//!
//! A file changed here at the same size and modification time, the case
//! `--checksum` is there for, has another change time (or inode), which no
//! program can set back: it goes by content. A sibling mirror is a base
//! only for a file that goes by content. A tree whose manifest is missing,
//! names another destination, or whose changes exceed [`MAX_PICKED`] syncs
//! as before, every file by content.
//!
//! What this does not see: a file the job changed on the server at the same
//! size while the return sync is off ([`crate::return_sync`] brings such a
//! change back here, which changes the stamp).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

/// A regular file's size, modification time, inode and change time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    len: u64,
    mtime: i64,
    mtime_ns: i64,
    ino: u64,
    ctime: i64,
    ctime_ns: i64,
}

impl Stamp {
    /// The stamp of `m`, when it is a regular file's.
    pub fn of(m: &std::fs::Metadata) -> Option<Self> {
        m.file_type().is_file().then(|| Self {
            len: m.len(),
            mtime: m.mtime(),
            mtime_ns: m.mtime_nsec(),
            ino: m.ino(),
            ctime: m.ctime(),
            ctime_ns: m.ctime_nsec(),
        })
    }
}

/// The stamps of a tree's regular files, by path relative to the tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stamps(HashMap<String, Stamp>);

impl Stamps {
    /// Stamps each of `files` (relative to `top`) as it is now; a file
    /// that is gone or no regular file has none.
    pub fn of(top: &Path, files: &[String]) -> Self {
        Self(
            files
                .iter()
                .filter_map(|f| {
                    let m = top.join(f).symlink_metadata().ok()?;
                    Some((f.clone(), Stamp::of(&m)?))
                })
                .collect(),
        )
    }

    /// How many files have a stamp.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether no file has a stamp.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The first line of a manifest file.
const HEADER: &str = "slot-manifest 1";

/// Where the manifest of the sent list `list` is kept: `<list>.stamps`.
pub fn path_of(list: &Path) -> PathBuf {
    let mut p = list.as_os_str().to_owned();
    p.push(".stamps");
    PathBuf::from(p)
}

/// The manifest at `path` of a sync to `dest`; `None` without one, for
/// another destination, or when a line does not read.
pub fn read(path: Option<&Path>, dest: &str) -> Option<Stamps> {
    let text = std::fs::read_to_string(path?).ok()?;
    let mut lines = text.lines();
    if lines.next()? != HEADER || lines.next()? != dest {
        return None;
    }
    let mut out = HashMap::new();
    for l in lines {
        let mut f = l.splitn(7, ' ');
        let mut num = || f.next()?.parse::<i64>().ok();
        let len = u64::try_from(num()?).ok()?;
        let (mtime, mtime_ns) = (num()?, num()?);
        let ino = u64::try_from(num()?).ok()?;
        let (ctime, ctime_ns) = (num()?, num()?);
        let name = f.next()?;
        out.insert(
            name.to_string(),
            Stamp {
                len,
                mtime,
                mtime_ns,
                ino,
                ctime,
                ctime_ns,
            },
        );
    }
    Some(Stamps(out))
}

/// Writes `stamps` of a sync to `dest` to `path`, by a rename, so a
/// manifest read at the same time is the old one or the new one. A name
/// with a line break is left out (it goes by content every time); a
/// manifest that cannot be written is removed.
pub fn write(path: Option<&Path>, dest: &str, stamps: &Stamps) {
    let Some(path) = path else { return };
    let mut body = format!("{HEADER}\n{dest}\n");
    let mut names: Vec<_> = stamps.0.iter().filter(|(n, _)| !n.contains('\n')).collect();
    names.sort_by(|a, b| a.0.cmp(b.0));
    for (n, s) in names {
        let _ = writeln!(
            body,
            "{} {} {} {} {} {} {n}",
            s.len, s.mtime, s.mtime_ns, s.ino, s.ctime, s.ctime_ns
        );
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let ok = path
        .parent()
        .is_some_and(|d| std::fs::create_dir_all(d).is_ok())
        && std::fs::write(&tmp, body).is_ok()
        && std::fs::rename(&tmp, path).is_ok();
    if !ok {
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(path);
    }
}

/// Removes the manifest at `path`: the server's copy is no longer known.
pub fn forget(path: Option<&Path>) {
    if let Some(p) = path {
        let _ = std::fs::remove_file(p);
    }
}

/// One line of the dry run (`rsync -n -i`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DryItem {
    /// The server has it and the tree here does not: it would be deleted.
    Delete(String),
    /// A regular file the server lacks or holds at another size.
    Differs(String),
    /// A regular file the server holds at its size, with another time.
    SameSize(String),
    /// A directory.
    Dir,
    /// Any other entry (a symbolic link, a device) that would change.
    Other(String),
}

/// The items of a dry run's output; `None` when a line does not read as
/// one, or names a path that a filter rule cannot name: then every file
/// goes by content.
pub fn dry_items(out: &str) -> Option<Vec<DryItem>> {
    let mut items = Vec::new();
    for line in out.lines().filter(|l| !l.is_empty()) {
        if line.starts_with("created directory ") {
            continue;
        }
        let (flags, name) = (line.get(..11)?, line.get(12..)?);
        if line.as_bytes().get(11) != Some(&b' ') || !plain_name(name) {
            return None;
        }
        if flags.trim_end() == "*deleting" {
            items.push(DryItem::Delete(name.to_string()));
            continue;
        }
        let mut f = flags.chars();
        let (Some(_), Some(kind)) = (f.next(), f.next()) else {
            return None;
        };
        let attrs: String = f.collect();
        let item = match kind {
            'f' if attrs.contains(['+', 's']) => DryItem::Differs(name.to_string()),
            'f' => DryItem::SameSize(name.to_string()),
            'd' => DryItem::Dir,
            'L' => DryItem::Other(name.split(" -> ").next()?.to_string()),
            'D' | 'S' => DryItem::Other(name.to_string()),
            _ => return None,
        };
        items.push(item);
    }
    Some(items)
}

/// Whether `name` can stand in a line of a filter file as it is: no line
/// break, no white space at either end, and no escape of rsync's output
/// (`\#ooo`), which would name another path.
fn plain_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('\n') && !name.contains("\\#") && name.trim() == name
}

/// Files above this count, sent and deleted together, go in one sync of
/// every file by content: each one is a filter rule that rsync tries on
/// every path.
pub const MAX_PICKED: usize = 2000;

/// What a repeat sync sends by content and deletes on the server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pick {
    /// Paths sent by content: regular files that changed here or that the
    /// server lacks or holds at another size, and other entries that
    /// differ.
    pub send: Vec<String>,
    /// Paths the dry run would delete.
    pub delete: Vec<String>,
}

impl Pick {
    /// Whether nothing is sent and nothing deleted.
    pub fn is_empty(&self) -> bool {
        self.send.is_empty() && self.delete.is_empty()
    }
}

/// What a repeat sync sends and deletes: `now` are the stamps of the files
/// listed here, `kept` the manifest of the last sync, `dry` the dry run's
/// items. `None` when more than [`MAX_PICKED`] would go, or a path cannot
/// be named: then every file goes by content.
pub fn pick(now: &Stamps, kept: &Stamps, dry: &[DryItem]) -> Option<Pick> {
    let mut send = std::collections::BTreeSet::new();
    let mut delete = Vec::new();
    for item in dry {
        match item {
            DryItem::Delete(n) => delete.push(n.clone()),
            DryItem::Differs(n) | DryItem::Other(n) => {
                send.insert(n.clone());
            }
            DryItem::SameSize(n) if !now.0.contains_key(n) => {
                send.insert(n.clone());
            }
            DryItem::SameSize(_) | DryItem::Dir => {}
        }
    }
    for (n, s) in &now.0 {
        if kept.0.get(n) != Some(s) {
            if !plain_name(n) {
                return None;
            }
            send.insert(n.clone());
        }
    }
    if send.len() + delete.len() > MAX_PICKED {
        return None;
    }
    Some(Pick {
        send: send.into_iter().collect(),
        delete,
    })
}

/// The lines of the filter file of `p`, read ahead of every other filter:
/// each path the dry run deletes may be deleted on the server (`R`), and
/// each path sent is listed by the sender (`S`). [`AFTER`] follows every
/// other filter.
pub fn rules(p: &Pick, literal: impl Fn(&str) -> String) -> Vec<String> {
    p.delete
        .iter()
        .map(|d| format!("R /{}", literal(d)))
        .chain(p.send.iter().map(|s| format!("S /{}", literal(s))))
        .collect()
}

/// The filters after every other one of a sync of a [`Pick`]: the sender
/// lists every directory and nothing else that is not picked, and the
/// server keeps everything it was not told to delete.
pub const AFTER: [&str; 3] = ["--filter=S */", "--filter=H *", "--filter=P *"];

#[cfg(test)]
mod tests {
    use super::*;

    fn stamps(top: &Path, names: &[&str]) -> Stamps {
        let files: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
        Stamps::of(top, &files)
    }

    #[test]
    fn a_dry_run_names_deletions_sizes_links_and_directories() {
        let out = "*deleting   gone/g\n*deleting   gone/\n>f..T...... a\ncLc.T...... link -> sub/b\n\
                   >f+++++++++ n\n>f.sT...... sub/b\ncd+++++++++ new/\ncreated directory dest\n";
        assert_eq!(
            dry_items(out),
            Some(vec![
                DryItem::Delete("gone/g".into()),
                DryItem::Delete("gone/".into()),
                DryItem::SameSize("a".into()),
                DryItem::Other("link".into()),
                DryItem::Differs("n".into()),
                DryItem::Differs("sub/b".into()),
                DryItem::Dir,
            ])
        );
        assert_eq!(dry_items(">f+++++++++ odd\\#012name\n"), None);
        assert_eq!(dry_items("rsync: something else went wrong\n"), None);
        assert_eq!(dry_items(""), Some(Vec::new()));
    }

    #[test]
    fn only_files_changed_here_or_on_the_server_are_picked() {
        let t = tempfile::tempdir().unwrap();
        for f in ["same", "touched", "server-short", "new-here"] {
            std::fs::write(t.path().join(f), f).unwrap();
        }
        let kept = stamps(t.path(), &["same", "touched", "server-short"]);
        // Written again with the same bytes: the size and maybe the second
        // stay, the change time does not.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(t.path().join("touched"), "touched").unwrap();
        let now = stamps(t.path(), &["same", "touched", "server-short", "new-here"]);
        let dry = vec![
            DryItem::SameSize("same".into()),
            DryItem::SameSize("touched".into()),
            DryItem::Differs("server-short".into()),
            DryItem::Differs("new-here".into()),
            DryItem::Delete("old".into()),
        ];
        let p = pick(&now, &kept, &dry).unwrap();
        assert_eq!(p.send, ["new-here", "server-short", "touched"]);
        assert_eq!(p.delete, ["old"]);
        let unchanged = pick(&kept, &kept, &[DryItem::SameSize("same".into())]).unwrap();
        assert!(unchanged.is_empty(), "{unchanged:?}");
    }

    #[test]
    fn a_manifest_is_read_back_only_for_its_destination() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("a b"), "x").unwrap();
        let s = stamps(t.path(), &["a b"]);
        let m = t.path().join("list.stamps");
        write(Some(&m), "node:/w/tree", &s);
        assert_eq!(read(Some(&m), "node:/w/tree"), Some(s));
        assert_eq!(read(Some(&m), "node:/w/other"), None);
        forget(Some(&m));
        assert_eq!(read(Some(&m), "node:/w/tree"), None);
    }

    #[test]
    fn too_many_changes_go_by_content_together() {
        let now = Stamps::default();
        let dry: Vec<DryItem> = (0..=MAX_PICKED)
            .map(|i| DryItem::Differs(format!("f{i}")))
            .collect();
        assert_eq!(pick(&now, &now, &dry), None);
    }
}

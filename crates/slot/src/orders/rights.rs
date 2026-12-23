//! The rights of the daemon's user on the directories it empties.
//!
//! A check may leave a directory that the daemon's user cannot write or
//! read: in its copy, in a `.git` there, in slot's git directory beside
//! it. Before the daemon or git removes what is in such a directory, the
//! daemon gives its user the rights to read, write and search it, added
//! to the rights the directory has.
//!
//! A directory is reached from its parent alone. One name is opened on the
//! descriptor of the parent with `O_PATH`, `O_DIRECTORY` and `O_NOFOLLOW`:
//! a link is not followed, and no path is resolved a second time. The
//! rights are read from that descriptor and set through its entry in
//! `/proc/self/fd`, and the names in the directory are read through a
//! second descriptor, opened as `.` on the first. A name that is no
//! directory when it is opened is left as it is.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use rustix::fs::{Dir, FileType, Mode, OFlags};
use rustix::io::Errno;

/// How many directories deep the rights are given. A deeper one is left
/// as it is.
const DEPTH: usize = 128;

/// The directories that paths name below one directory.
#[derive(Debug, Default)]
struct Named {
    /// A path ends here: when it is a directory, every directory below it
    /// is named too.
    all: bool,
    below: BTreeMap<Vec<u8>, Named>,
}

/// What `paths` name: each is relative, ended by a NUL, and may end with a
/// `/`, as `git ls-files -z` prints them. A path with a component `.` or
/// `..` names nothing.
fn named(paths: &[u8]) -> Named {
    let mut root = Named::default();
    for path in paths.split(|b| *b == 0) {
        let parts = path.split(|b| *b == b'/').filter(|p| !p.is_empty());
        let parts: Vec<&[u8]> = parts.collect();
        if parts.iter().any(|part| matches!(*part, b"." | b"..")) {
            continue;
        }
        let mut at = &mut root;
        for part in &parts {
            at = at.below.entry(part.to_vec()).or_default();
        }
        if !parts.is_empty() {
            at.all = true;
        }
    }
    root
}

/// The flags that open one name as a directory and follow no link.
fn held() -> OFlags {
    OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// Whether `e` says that the name is no directory: nothing of that name
/// is there, or it is a file of another kind or a link.
fn no_directory(e: Errno) -> bool {
    e == Errno::NOTDIR || e == Errno::NOENT || e == Errno::LOOP
}

/// The directory `name` in the directory behind `dir`, opened by that one
/// name; `None` when the name is no directory.
fn step(dir: BorrowedFd<'_>, name: &[u8]) -> Result<Option<OwnedFd>, Errno> {
    match rustix::fs::openat(dir, name, held(), Mode::empty()) {
        Ok(found) => Ok(Some(found)),
        Err(e) if no_directory(e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Gives the daemon's user the rights to read, write and search the
/// directory behind `dir`.
fn open_up(dir: BorrowedFd<'_>) -> Result<(), Errno> {
    let mode = Mode::from_raw_mode(rustix::fs::fstat(dir)?.st_mode);
    if mode.contains(Mode::RWXU) {
        return Ok(());
    }
    // `fchmod` takes no descriptor opened with `O_PATH`. The entry of the
    // descriptor in `/proc/self/fd` is the directory itself, whatever
    // name it has by now.
    let entry = format!("/proc/self/fd/{}", dir.as_raw_fd());
    rustix::fs::chmod(entry, mode | Mode::RWXU)
}

/// The names in the directory behind `dir` that may be directories.
fn directories(dir: BorrowedFd<'_>) -> Result<Vec<Vec<u8>>, Errno> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let listed = Dir::new(rustix::fs::openat(dir, ".", flags, Mode::empty())?)?;
    let mut names = Vec::new();
    for entry in listed {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        let kind = entry.file_type();
        let may_be = matches!(kind, FileType::Directory | FileType::Unknown);
        if may_be && !matches!(name, b"." | b"..") {
            names.push(name.to_vec());
        }
    }
    Ok(names)
}

/// Why the rights on the directory `at` of `root` are not given.
fn failed(root: &Path, at: &[u8], e: Errno) -> String {
    let mut dir = root.to_path_buf();
    if !at.is_empty() {
        dir.push(OsStr::from_bytes(at));
    }
    let e = std::io::Error::from(e);
    format!("the rights on `{}`: {e}", dir.display())
}

/// Gives the rights on the directory behind `dir`, which is `at` in
/// `root`, and on the directories below it that `named` names: on every
/// one without `named`.
fn visit(
    root: &Path,
    dir: BorrowedFd<'_>,
    at: &mut Vec<u8>,
    named: Option<&Named>,
    depth: usize,
) -> Result<(), String> {
    open_up(dir).map_err(|e| failed(root, at, e))?;
    if let Some(named) = named.filter(|named| !named.all) {
        for (name, below) in &named.below {
            descend(root, dir, at, name, Some(below), depth)?;
        }
    } else {
        let names = directories(dir).map_err(|e| failed(root, at, e))?;
        for name in &names {
            descend(root, dir, at, name, None, depth)?;
        }
    }
    Ok(())
}

/// Goes on to the name `name` in the directory behind `dir`, when it is a
/// directory there and not deeper than [`DEPTH`].
fn descend(
    root: &Path,
    dir: BorrowedFd<'_>,
    at: &mut Vec<u8>,
    name: &[u8],
    named: Option<&Named>,
    depth: usize,
) -> Result<(), String> {
    if depth == DEPTH {
        return Ok(());
    }
    let kept = at.len();
    if kept > 0 {
        at.push(b'/');
    }
    at.extend_from_slice(name);
    let below = step(dir, name).map_err(|e| failed(root, at, e))?;
    let done = match &below {
        Some(below) => visit(root, below.as_fd(), at, named, depth + 1),
        // A file, a link, or nothing of that name.
        None => Ok(()),
    };
    at.truncate(kept);
    done
}

/// Gives the rights on `root`, when it is a directory and no link, and on
/// the directories below it that `named` names. A `root` that is something
/// else is passed over without an error. Who makes the copy looked before:
/// `tree::renew` refuses a copy and a home of a tree that are a link or a
/// file before its first step, and removes slot's git directory by its
/// name, whatever is there.
fn at_root(root: &Path, named: Option<&Named>) -> Result<(), String> {
    let dir = match rustix::fs::open(root, held(), Mode::empty()) {
        Ok(dir) => dir,
        Err(e) if no_directory(e) => return Ok(()),
        Err(e) => return Err(failed(root, b"", e)),
    };
    visit(root, dir.as_fd(), &mut Vec::new(), named, 0)
}

/// Gives the daemon's user the rights on the directories of `root` that
/// `paths` name: `root`, each directory on the way to a path and, where a
/// path is a directory, that one and every directory below it. `paths`
/// are relative to `root`, each ended by a NUL, as `git ls-files -z`
/// prints them. Nothing is done without a path, and for a `root` that is
/// no directory. The error names the directory.
pub fn give(root: &Path, paths: &[u8]) -> Result<(), String> {
    let named = named(paths);
    if named.below.is_empty() {
        return Ok(());
    }
    at_root(root, Some(&named))
}

/// Gives the daemon's user the rights on `root` and on every directory
/// below it. Nothing is done for a `root` that is no directory. The error
/// names the directory.
pub fn give_all(root: &Path) -> Result<(), String> {
    at_root(root, None)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// Sets the rights of the directory `dir` to `mode`.
    fn set(dir: &Path, mode: u32) -> std::io::Result<()> {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode))
    }

    /// The rights of the directory `dir`; 0 when they cannot be read.
    fn mode_of(dir: &Path) -> u32 {
        let found = std::fs::symlink_metadata(dir);
        found.map_or(0, |meta| meta.permissions().mode() & 0o7777)
    }

    /// The directories `named` names below `at`, one text each; `/*` ends
    /// one below which every directory is named.
    fn shown(named: &Named, at: &str, out: &mut Vec<String>) {
        for (name, below) in &named.below {
            let name = String::from_utf8_lossy(name);
            let path = if at.is_empty() {
                name.into_owned()
            } else {
                format!("{at}/{name}")
            };
            let mark = if below.all { "/*" } else { "" };
            out.push(format!("{path}{mark}"));
            shown(below, &path, out);
        }
    }

    #[test]
    fn paths_name_the_directories_on_their_way_and_all_below_their_end() {
        let named = named(b"a/b/c\0a/d/\0e\0\0../x\0./y\0");
        assert!(!named.all);
        let mut names = Vec::new();
        shown(&named, "", &mut names);
        assert_eq!(names, ["a", "a/b", "a/b/c/*", "a/d/*", "e/*"]);
    }

    #[test]
    fn the_named_directories_get_the_rights_of_the_user_and_no_other_does() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        for dir in ["closed/deep", "dark/deep", "kept", "tracked"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("tracked/file"), "").unwrap();
        // From the deepest up: each is reached while its parent is open.
        let before = [
            ("closed/deep", 0o000),
            ("closed", 0o555),
            ("dark/deep", 0o500),
            ("dark", 0o000),
            ("kept", 0o500),
            ("tracked", 0o555),
            ("", 0o555),
        ];
        for (dir, mode) in before {
            set(&root.join(dir), mode).unwrap();
        }
        let given = give(&root, b"closed/\0dark/\0tracked/file\0");
        // From the top down: `kept` is not named and keeps its rights.
        let want = [
            ("", 0o755),
            ("closed", 0o755),
            ("closed/deep", 0o700),
            ("dark", 0o700),
            ("dark/deep", 0o700),
            ("tracked", 0o755),
            ("kept", 0o500),
        ];
        let modes = want.iter().map(|(dir, _)| mode_of(&root.join(dir)));
        let found: Vec<u32> = modes.collect();
        // The directory of the test can be removed, whatever was given.
        for (dir, _) in want {
            let _ = set(&root.join(dir), 0o755);
        }
        assert_eq!(given, Ok(()));
        let wanted: Vec<u32> = want.iter().map(|(_, mode)| *mode).collect();
        assert_eq!(found, wanted);
    }

    #[test]
    fn a_link_in_the_place_of_a_directory_is_not_followed() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (copy, outside) = (root.join("copy"), root.join("outside"));
        std::fs::create_dir_all(copy.join("real")).unwrap();
        std::fs::create_dir_all(outside.join("deep")).unwrap();
        set(&outside.join("deep"), 0o500).unwrap();
        set(&outside, 0o500).unwrap();
        // A link where a path names a directory, one in a directory below
        // which every directory is named, and one in the place of the
        // root.
        std::os::unix::fs::symlink(&outside, copy.join("link")).unwrap();
        std::os::unix::fs::symlink(&outside, copy.join("real/link")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();
        let by_name = give(&copy, b"link/\0link/deep/\0real/\0");
        let below = give_all(&copy);
        let as_root = give(&root.join("linked"), b"deep/\0");
        let all_as_root = give_all(&root.join("linked"));
        let found = [mode_of(&outside), mode_of(&outside.join("deep"))];
        let _ = set(&outside, 0o755);
        let _ = set(&outside.join("deep"), 0o755);
        for given in [by_name, below, as_root, all_as_root] {
            assert_eq!(given, Ok(()));
        }
        assert_eq!(found, [0o500, 0o500]);
    }

    #[test]
    fn every_directory_below_a_root_gets_the_rights_and_no_root_is_no_error() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let own = root.join("own");
        std::fs::create_dir_all(own.join("a/b")).unwrap();
        std::fs::write(own.join("a/b/file"), "").unwrap();
        set(&own.join("a/b"), 0o000).unwrap();
        set(&own.join("a"), 0o100).unwrap();
        let given = give_all(&own);
        let found = [mode_of(&own.join("a")), mode_of(&own.join("a/b"))];
        let _ = set(&own.join("a"), 0o755);
        let _ = set(&own.join("a/b"), 0o755);
        assert_eq!(given, Ok(()));
        assert_eq!(found, [0o700, 0o700]);
        // Nothing of that name, and a file.
        assert_eq!(give_all(&root.join("none")), Ok(()));
        assert_eq!(give_all(&own.join("a/b/file")), Ok(()));
        assert_eq!(give(&root.join("none"), b"a/\0"), Ok(()));
    }
}

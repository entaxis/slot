//! The tree an order names, the commit it holds, and the copy of that
//! commit in which the check runs.
//!
//! A tree is a direct child of the folder `trees` of one repository of the
//! settings: its name selects a directory and is no part of any command.
//! The daemon asks git in that directory two things with constant
//! arguments: which commit it holds and where the objects of its
//! repository are.
//!
//! The check does not run in the tree. It runs in a copy of the commit
//! under the daemon's state directory, one per tree, kept between checks
//! and brought back to the commit before each one: the files of the commit
//! as they are in it, what the commit ignores (a build's output) kept, the
//! rest removed. The copy has no `.git`. The daemon makes it from a git
//! directory of its own beside it, made new for each check, which borrows
//! the objects of the tree's repository and has none of its settings. A
//! file of the copy that already is the commit's is not written again.
//!
//! A check may leave a directory that the daemon's user cannot write or
//! read. Before a step empties a directory, that user gets the rights on
//! it ([`rights`]): slot's git directory, a `.git` in the copy, the
//! directories of the commit's files, and what git lists as not the
//! commit's and not ignored.
//!
//! A check may leave a symbolic link in the place of the directory that a
//! check writes through a bind of its own, its target directory, or of a
//! directory on the way to it. Such a link is removed when the copy is at
//! its commit, before the check: the link, and not what it names. A link
//! that the commit holds stays as the commit has it.
//!
//! The home of a tree and the copy in it are directories the daemon made.
//! Before the copy is made, and before the changed files are counted, both
//! are looked at without following a link: a link or a file in the place
//! of one fails the order, and nothing is made, removed or counted there
//! or where a link leads.
//!
//! No step here starts a program that the tree's settings or files name:
//! the two questions in the tree read no index and run no hook, and the
//! commands that make the copy read slot's own git directory, whose
//! settings slot writes each time. Every git command gets an environment
//! of its own with the user's and the system's git settings switched off,
//! and a time to end in: one that takes longer is stopped. A git command
//! that makes or reads the copy holds the lock file of its order as its
//! standard input, as the command of the check does.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use rustix::fs::{Mode, OFlags};

use super::Settings;
use super::frame::is_commit;
use super::rights;

/// The oldest git the service runs: the first that knows
/// `GIT_NO_LAZY_FETCH`, which keeps git from fetching an object that is
/// not there.
pub const GIT_SINCE: (u32, u32) = (2, 45);

/// A tree found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The name of its repository in the settings.
    pub repository: String,
    /// Its directory.
    pub dir: PathBuf,
}

/// What a tree holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    /// The full commit.
    pub commit: String,
    /// The directory of the objects of the tree's repository.
    pub objects: PathBuf,
}

/// How long one git command may take. One that takes longer is stopped,
/// with every process it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// A question about a tree.
    pub ask: Duration,
    /// A command that makes or reads the copy.
    pub copy: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            ask: Duration::from_secs(30),
            copy: Duration::from_secs(600),
        }
    }
}

/// Why git gave no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoAnswer {
    /// git ran and said no.
    Refused(String),
    /// git did not start, did not end in its time, or was ended.
    Failed(String),
}

impl NoAnswer {
    /// The reason, for the daemon's log.
    pub fn why(&self) -> &str {
        match self {
            Self::Refused(why) | Self::Failed(why) => why,
        }
    }
}

/// The repositories of `settings` whose folder of trees has the tree
/// named `tree`: a directory of that name, a real one (no link) of the
/// daemon's user. `tree` has the form of an id, so it is one path
/// component.
pub fn holders(settings: &Settings, tree: &str) -> Vec<Found> {
    let own = nix::unistd::getuid().as_raw();
    let found = settings.repositories.iter().filter_map(|(name, r)| {
        let dir = r.trees.join(tree);
        let meta = std::fs::symlink_metadata(&dir).ok()?;
        (meta.is_dir() && meta.uid() == own).then(|| Found {
            repository: name.clone(),
            dir,
        })
    });
    found.collect()
}

/// The tree named `tree`: the one of exactly one repository of `settings`
/// ([`holders`]).
pub fn find(settings: &Settings, tree: &str) -> Option<Found> {
    let mut found = holders(settings, tree);
    (found.len() == 1).then(|| found.remove(0))
}

/// Whether every program the service starts by name is found the same way
/// in every directory: each entry of `path`, the daemon's `PATH`, is an
/// absolute path.
pub fn path_usable(path: Option<&OsStr>) -> Result<(), String> {
    let Some(path) = path.filter(|p| !p.is_empty()) else {
        return Err("PATH is not set, so git is not found".into());
    };
    match std::env::split_paths(path).find(|entry| !entry.is_absolute()) {
        Some(entry) => Err(format!(
            "PATH has the entry `{}`, which is no absolute path",
            entry.display()
        )),
        None => Ok(()),
    }
}

/// The version `git version` printed, as its first two numbers.
fn version(printed: &str) -> Option<(u32, u32)> {
    let mut numbers = printed.strip_prefix("git version ")?.split('.');
    let major = numbers.next()?.parse().ok()?;
    let minor = numbers.next()?;
    let digits = minor.bytes().take_while(u8::is_ascii_digit).count();
    Some((major, minor[..digits].parse().ok()?))
}

/// Whether the service can run git: the daemon's `PATH` is usable
/// ([`path_usable`]) and its git is not older than [`GIT_SINCE`].
pub fn usable(limits: Limits) -> Result<(), String> {
    path_usable(std::env::var_os("PATH").as_deref())?;
    let printed = run(git(Path::new("/")).arg("version"), "git", limits.ask);
    let printed = printed.map_err(|e| e.why().to_string())?;
    let printed = String::from_utf8_lossy(&line(printed)).into_owned();
    let (major, minor) = GIT_SINCE;
    match version(&printed) {
        Some(found) if found >= GIT_SINCE => Ok(()),
        Some((a, b)) => Err(format!("git {a}.{b} is older than {major}.{minor}")),
        None => Err(format!("`{printed}` names no version of git")),
    }
}

/// A git command in `dir` with an environment of its own: the daemon's
/// `PATH` and nothing else of it, no settings of the user or the system,
/// no question on a terminal, no fetch of an object that is not there.
/// What the settings of a repository could name as a program is switched
/// off on the command line as well. Every git command of the service is
/// made here and started by [`run`].
fn git(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.current_dir(dir).env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        c.env("PATH", path);
    }
    c.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("LC_ALL", "C")
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "core.hooksPath=/dev/null"])
        .stdin(Stdio::null());
    c
}

/// Runs `command` and returns what it printed; `what` names it in the
/// reason of a command that gave no answer. The command runs in a process
/// group of its own and has `limit` to end: after that the group is
/// stopped.
fn run(command: &mut Command, what: &str, limit: Duration) -> Result<Vec<u8>, NoAnswer> {
    let failed = |e: std::io::Error| NoAnswer::Failed(format!("{what}: git: {e}"));
    command
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = command.spawn().map_err(failed)?;
    let group = i32::try_from(child.id()).ok().filter(|pid| *pid > 0);
    let (done, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(child.wait_with_output());
    });
    let Ok(out) = ended.recv_timeout(limit) else {
        if let Some(group) = group {
            let _ = killpg(Pid::from_raw(group), Signal::SIGKILL);
        }
        let s = limit.as_secs_f32();
        let why = format!("{what}: git did not end in {s} s and was stopped");
        return Err(NoAnswer::Failed(why));
    };
    let out = out.map_err(failed)?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let said = said.lines().next().unwrap_or_default();
    let why = format!("{what}: git ended with {}: {said}", out.status);
    // An exit code is git's own word; without one a signal ended it.
    Err(match out.status.code() {
        Some(_) => NoAnswer::Refused(why),
        None => NoAnswer::Failed(why),
    })
}

/// One line git printed, without its line feed.
fn line(mut out: Vec<u8>) -> Vec<u8> {
    if out.last() == Some(&b'\n') {
        out.pop();
    }
    out
}

/// A git command that asks the tree in `dir` itself: git looks for no
/// repository above the tree's directory.
fn in_tree(dir: &Path) -> Command {
    let mut c = git(dir);
    let above = dir.canonicalize().ok();
    if let Some(above) = above.as_deref().and_then(Path::parent) {
        c.env("GIT_CEILING_DIRECTORIES", above);
    }
    c
}

/// What the tree in `dir` holds: the commit of its `HEAD` and the
/// directory of its repository's objects. [`NoAnswer::Refused`] for a
/// tree in which git names no commit.
pub fn held(dir: &Path, limits: Limits) -> Result<Held, NoAnswer> {
    let no_commit = || NoAnswer::Refused("the tree holds no commit that git names".into());
    let head = run(
        in_tree(dir).args(["rev-parse", "--verify", "HEAD^{commit}"]),
        "the commit of the tree",
        limits.ask,
    );
    let head = match head {
        Ok(head) => head,
        Err(NoAnswer::Refused(_)) => return Err(no_commit()),
        Err(failed) => return Err(failed),
    };
    let commit = String::from_utf8_lossy(&line(head)).into_owned();
    if !is_commit(&commit) {
        return Err(no_commit());
    }
    let failed = |e: NoAnswer| NoAnswer::Failed(e.why().to_string());
    let objects = run(
        in_tree(dir).args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ]),
        "the objects of the tree",
        limits.ask,
    )
    .map_err(failed)?;
    let objects = PathBuf::from(OsString::from_vec(line(objects)));
    if !objects.is_absolute() || objects.as_os_str().as_bytes().contains(&b'\n') {
        let why = "the objects of the tree: no path that can be borrowed from";
        return Err(NoAnswer::Failed(why.into()));
    }
    Ok(Held { commit, objects })
}

/// The directory of the copy in the home `home` of a tree.
pub fn copy(home: &Path) -> PathBuf {
    home.join("copy")
}

/// The settings of slot's own git directory for a commit of `hex` digits.
fn own_settings(hex: usize) -> String {
    let mut s = String::from("[core]\n");
    s.push_str(if hex == 64 {
        "\trepositoryformatversion = 1\n"
    } else {
        "\trepositoryformatversion = 0\n"
    });
    s.push_str("\tbare = false\n\tfsmonitor = false\n\thooksPath = /dev/null\n");
    s.push_str("\tattributesFile = /dev/null\n\texcludesFile = /dev/null\n");
    s.push_str("[submodule]\n\trecurse = false\n");
    if hex == 64 {
        s.push_str("[extensions]\n\tobjectformat = sha256\n");
    }
    s
}

/// Runs a git command on the copy in `home`, read through slot's own git
/// directory beside it. git holds `lock`, the lock file of the order, as
/// its standard input: while it works on the copy, the order reads
/// `running`. A lock that cannot be handed to git fails the command. The
/// reason of a git that gave no answer names the directory of the copy.
fn on_copy(
    home: &Path,
    lock: &File,
    args: &[&str],
    what: &str,
    limit: Duration,
) -> Result<Vec<u8>, String> {
    let lock = lock.try_clone();
    let lock = lock.map_err(|e| format!("{what}: the lock of the order for git: {e}"))?;
    let copy = copy(home);
    let mut c = git(&copy);
    c.args(["--git-dir=../git", "--work-tree=."])
        .args(args)
        .stdin(Stdio::from(lock));
    let answer = run(&mut c, what, limit);
    let at = copy.display();
    answer.map_err(|e| format!("{} (the copy is `{at}`)", e.why()))
}

/// Removes `path`, whatever it is; nothing to remove is no error.
fn remove(path: &Path) -> std::io::Result<()> {
    let gone = match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    match gone {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The paths in what `git ls-files -s -z` printed, each ended by a NUL,
/// without the directories of submodules. A record is the mode, the
/// object and the stage, a tab and the path; the mode of a submodule is
/// 160000.
fn files(staged: &[u8]) -> Vec<u8> {
    let mut paths = Vec::new();
    for record in staged.split(|b| *b == 0) {
        let Some(tab) = record.iter().position(|b| *b == b'\t') else {
            continue;
        };
        if !record.starts_with(b"160000 ") {
            paths.extend_from_slice(&record[tab + 1..]);
            paths.push(0);
        }
    }
    paths
}

/// Looks at `path` without following a link: it is a directory, or nothing
/// of that name is there. The error names a path that is something else:
/// a link, a file.
fn real(path: &Path) -> Result<(), String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("`{}`: {e}", path.display())),
    };
    let kind = meta.file_type();
    if kind.is_dir() {
        Ok(())
    } else if kind.is_symlink() {
        Err(format!("`{}` is a link", path.display()))
    } else {
        Err(format!("`{}` is no directory", path.display()))
    }
}

/// Looks at the home `home` of a tree and at the copy in it ([`real`]).
/// The daemon made both as directories: in the place of a link or of a
/// file it makes, removes and counts nothing.
fn places(home: &Path) -> Result<(), String> {
    let looked = real(home).and_then(|()| real(&copy(home)));
    looked.map_err(|why| format!("the copy of the commit: {why}"))
}

/// The first symbolic link on the way from the directory `copy` to
/// `written`, a path relative to it: its path, and its path in the copy as
/// git prints one. No part is followed. `None` where every part is a
/// directory, and where the way ends at a part that is something else, is
/// not there or cannot be looked at. A path that leaves the copy has none.
fn link_on_the_way(copy: &Path, written: &Path) -> Option<(PathBuf, Vec<u8>)> {
    let mut at = copy.to_path_buf();
    let mut below: Vec<u8> = Vec::new();
    for part in written.components() {
        let Component::Normal(part) = part else {
            return None;
        };
        at.push(part);
        if !below.is_empty() {
            below.push(b'/');
        }
        below.extend_from_slice(part.as_bytes());
        let meta = std::fs::symlink_metadata(&at).ok()?;
        if meta.file_type().is_symlink() {
            return Some((at, below));
        }
        if !meta.is_dir() {
            return None;
        }
    }
    None
}

/// Whether `path` is a symbolic link of the commit in what
/// `git ls-files -s -z` printed: the mode of a link is 120000.
fn is_link(staged: &[u8], path: &[u8]) -> bool {
    staged.split(|b| *b == 0).any(|record| {
        let tab = record.iter().position(|b| *b == b'\t');
        let link = record.starts_with(b"120000 ");
        tab.is_some_and(|tab| link && record[tab + 1..] == *path)
    })
}

/// Removes a symbolic link that a check left on the way from the copy in
/// `home` to `written`: a path in the copy, relative to it, that the next
/// check writes through a bind of its own, its target directory. The first
/// part of the path that is a link is removed, the link and never what it
/// names, unless the commit holds it: that one stays as the commit has it,
/// and its path is returned. `None` when no link is on the way any more.
/// The daemon's user gets the rights on the directories that hold the link
/// ([`rights`]). For the copy that [`renew`] brought to its commit: there a
/// link at a path of the commit is the commit's own. git holds `lock` when
/// it is asked for the paths of the commit, and the home and the copy are
/// looked at first (`places`).
pub fn remove_left_link(
    home: &Path,
    written: &Path,
    lock: &File,
    limits: Limits,
) -> Result<Option<PathBuf>, String> {
    places(home)?;
    let copy = copy(home);
    let Some((at, below)) = link_on_the_way(&copy, written) else {
        return Ok(None);
    };
    let paths = ["ls-files", "-s", "-z"];
    let staged = on_copy(home, lock, &paths, "the paths of the commit", limits.copy)?;
    if is_link(&staged, &below) {
        return Ok(Some(at));
    }
    let mut named = below;
    named.push(0);
    rights::give(&copy, &named)?;
    let gone = std::fs::remove_file(&at);
    let at = at.display();
    gone.map_err(|e| format!("the copy of the commit: `{at}`: {e}"))?;
    Ok(None)
}

/// Brings the copy in `home` to `commit`, whose objects are in `objects`:
/// every file of the commit as it is in it, what the commit ignores kept,
/// every other file removed. Returns the changed files it then counts
/// ([`changed`]). Each git command holds `lock`. Before a step empties a
/// directory, the daemon's user gets the rights on it ([`rights`]): a
/// check may have left it without them. Before the first step the home and
/// the copy are looked at (`places`): for one that is no directory
/// nothing is made or removed, and no git starts.
pub fn renew(
    home: &Path,
    objects: &Path,
    commit: &str,
    lock: &File,
    limits: Limits,
) -> Result<u64, String> {
    let failed = |e: std::io::Error| format!("the copy of the commit: {e}");
    places(home)?;
    let own = home.join("git");
    // Slot's own git directory is made new for each check: it names the
    // commit and where its objects are, and nothing else.
    rights::give_all(&own)?;
    remove(&own).map_err(failed)?;
    for dir in [own.join("objects/info"), own.join("refs"), copy(home)] {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let mut borrowed = objects.as_os_str().as_bytes().to_vec();
    borrowed.push(b'\n');
    std::fs::write(own.join("objects/info/alternates"), borrowed).map_err(failed)?;
    std::fs::write(own.join("config"), own_settings(commit.len())).map_err(failed)?;
    std::fs::write(own.join("HEAD"), format!("{commit}\n")).map_err(failed)?;
    // The copy has no `.git` of its own.
    let copy = copy(home);
    rights::give(&copy, b".git\0")?;
    remove(&copy.join(".git")).map_err(failed)?;
    let step = |args: &[&str], what: &str| on_copy(home, lock, args, what, limits.copy);
    // The index of the commit, then the directories of its files: a file
    // is written into one, and a directory in the place of a file is
    // emptied.
    step(&["read-tree", "HEAD"], "the index of the commit")?;
    let staged = step(&["ls-files", "-s", "-z"], "the paths of the commit")?;
    rights::give(&copy, &files(&staged))?;
    // The files of the copy that already are the commit's: such a file is
    // not written again and keeps its time. A file that cannot be compared
    // is written by the next step.
    let _ = step(
        &["update-index", "-q", "--refresh"],
        "the files of the copy",
    );
    step(
        &["read-tree", "--reset", "-u", "HEAD"],
        "the files of the commit",
    )?;
    // What the clean removes: a directory that is not the commit's is
    // listed by its name alone, and git does not go into it for that.
    let others = [
        "ls-files",
        "-z",
        "--others",
        "--exclude-standard",
        "--directory",
    ];
    let others = step(&others, "the paths that are not the commit's")?;
    rights::give(&copy, &others)?;
    step(
        &["clean", "-f", "-f", "-d", "-q"],
        "the files that are not the commit's",
    )?;
    changed(home, lock, limits)
}

/// The changed files of the copy in `home`: the files of its commit that
/// differ or are gone, and the files that are neither the commit's nor
/// ignored by it. git holds `lock` while it counts. The home and the copy
/// are looked at first (`places`): for one that is no directory no git
/// starts.
pub fn changed(home: &Path, lock: &File, limits: Limits) -> Result<u64, String> {
    places(home)?;
    let args = [
        "status",
        "--porcelain",
        "-z",
        "--no-renames",
        "--untracked-files=all",
        "--ignore-submodules=all",
    ];
    let listed = on_copy(home, lock, &args, "the changed files", limits.copy)?;
    Ok(listed.iter().fold(0, |n, b| n + u64::from(*b == 0)))
}

/// The file in the home of a tree that keeps the changed files at the
/// start of its check, for the daemon that sees a check end which another
/// one started.
const AT_START: &str = "changed-at-start";

/// The name under which that count is written before it has its own.
const AT_START_NEW: &str = "changed-at-start.new";

/// Keeps `count`, the changed files at the start of a check, in the home
/// `home`. The count is written to a file made new under a second name,
/// one that was not there and is no link, and that file then takes the
/// name of the count. What had the name before, a link too, is replaced
/// and not written, and no reader finds a part of a count. The home and
/// the copy are looked at first (`places`).
pub fn keep_at_start(home: &Path, count: u64) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{AT_START} in `{}`: {e}", home.display());
    places(home)?;
    let (new, kept) = (home.join(AT_START_NEW), home.join(AT_START));
    // Whatever has the second name goes: the file is made with `O_EXCL`.
    remove(&new).map_err(failed)?;
    let made_new = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL;
    let flags = made_new | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let made = rustix::fs::open(&new, flags, Mode::RUSR | Mode::WUSR);
    let mut file = File::from(made.map_err(|e| failed(e.into()))?);
    let line = format!("{count}\n");
    file.write_all(line.as_bytes()).map_err(failed)?;
    file.sync_all().map_err(failed)?;
    std::fs::rename(&new, &kept).map_err(failed)
}

/// The changed files at the start of a check that [`keep_at_start`] kept
/// in the home `home`. The file is opened by its name with `O_NOFOLLOW`:
/// a link in its place is not followed, and the count is not read. A name
/// that is no file is not waited for. The home and the copy are looked at
/// first (`places`).
pub fn at_start(home: &Path) -> Result<u64, String> {
    let failed = |e: std::io::Error| format!("{AT_START} in `{}`: {e}", home.display());
    places(home)?;
    let kept = home.join(AT_START);
    let read = OFlags::RDONLY | OFlags::NONBLOCK;
    let flags = read | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let found = rustix::fs::open(&kept, flags, Mode::empty());
    let file = File::from(found.map_err(|e| failed(e.into()))?);
    // A count is at most twenty digits and a line feed.
    let mut text = String::new();
    file.take(32).read_to_string(&mut text).map_err(failed)?;
    let count = text.trim().parse::<u64>();
    count.map_err(|e| format!("{AT_START}: {e}"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    use super::super::settings::Repository;
    use super::*;

    /// The trimmed output of `git args…` in `dir`, with an identity for a
    /// commit and none of the user's settings.
    fn fixture(dir: &Path, args: &[&str]) -> String {
        let out = git(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgSign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A repository with one commit of two files, one of them ignored
    /// output: its directory and the commit.
    fn repository(root: &Path) -> (PathBuf, String) {
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        fixture(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "1\n").unwrap();
        std::fs::write(repo.join(".gitignore"), "out/\n").unwrap();
        fixture(&repo, &["add", "a.txt", ".gitignore"]);
        fixture(&repo, &["commit", "-q", "-m", "one"]);
        let commit = fixture(&repo, &["rev-parse", "HEAD"]);
        (repo, commit)
    }

    /// A file beside the home `home` that stands for the lock of an order.
    fn lock(home: &Path) -> File {
        let path = home.with_extension("lock");
        std::fs::write(&path, "").unwrap();
        File::open(path).unwrap()
    }

    /// Brings the copy in `home` to `commit`, as a check does.
    fn renewed(home: &Path, held: &Held, commit: &str) -> Result<u64, String> {
        renew(home, &held.objects, commit, &lock(home), Limits::default())
    }

    /// The changed files of the copy in `home`.
    fn counted(home: &Path) -> Result<u64, String> {
        changed(home, &lock(home), Limits::default())
    }

    fn settings(trees: &[(&str, &Path)]) -> Settings {
        let repositories: BTreeMap<String, Repository> = trees
            .iter()
            .map(|(name, trees)| {
                let repository = Repository {
                    trees: trees.to_path_buf(),
                    checks: BTreeMap::new(),
                };
                ((*name).to_string(), repository)
            })
            .collect();
        Settings {
            listen: "127.0.0.1:1".parse().unwrap(),
            certificate: PathBuf::new(),
            key: PathBuf::new(),
            client_ca: PathBuf::new(),
            client_name: String::new(),
            open_orders: 1,
            output_octets: 1,
            kept_outputs: 1,
            repositories,
        }
    }

    #[test]
    fn a_tree_is_a_real_directory_in_the_folder_of_one_repository() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::create_dir_all(a.join("t1")).unwrap();
        std::fs::create_dir_all(b.join("t2")).unwrap();
        std::fs::create_dir_all(b.join("both")).unwrap();
        std::fs::create_dir_all(a.join("both")).unwrap();
        std::fs::write(a.join("file"), "").unwrap();
        std::os::unix::fs::symlink(a.join("t1"), a.join("link")).unwrap();
        let s = settings(&[("one", &a), ("two", &b)]);
        let t1 = find(&s, "t1").unwrap();
        assert_eq!((t1.repository.as_str(), t1.dir), ("one", a.join("t1")));
        assert_eq!(find(&s, "t2").unwrap().repository, "two");
        // No directory, a file, a link, and a name two repositories have.
        for name in ["t3", "file", "link", "both"] {
            assert_eq!(find(&s, name), None, "{name}");
        }
    }

    #[test]
    fn the_copy_is_brought_back_to_the_commit_and_keeps_what_the_commit_ignores() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (repo, commit) = repository(&root);
        let held = held(&repo, Limits::default()).unwrap();
        assert_eq!(held.commit, commit);
        assert_eq!(held.objects, repo.join(".git/objects"));
        let home = root.join("home");
        assert_eq!(renewed(&home, &held, &commit), Ok(0));
        let copy = copy(&home);
        assert_eq!(std::fs::read_to_string(copy.join("a.txt")).unwrap(), "1\n");
        assert!(!copy.join(".git").exists());
        // A changed file, a new one, a removed one and ignored output.
        std::fs::write(copy.join("a.txt"), "changed\n").unwrap();
        std::fs::write(copy.join("new.txt"), "new\n").unwrap();
        std::fs::remove_file(copy.join(".gitignore")).unwrap();
        std::fs::create_dir_all(copy.join("out")).unwrap();
        std::fs::write(copy.join("out/built"), "kept\n").unwrap();
        std::fs::create_dir_all(copy.join(".git")).unwrap();
        // Without `.gitignore` the output counts too.
        assert_eq!(counted(&home), Ok(4));
        assert_eq!(renewed(&home, &held, &commit), Ok(0));
        assert_eq!(std::fs::read_to_string(copy.join("a.txt")).unwrap(), "1\n");
        assert!(!copy.join("new.txt").exists());
        assert!(copy.join(".gitignore").exists());
        assert!(copy.join("out/built").exists());
        assert!(!copy.join(".git").exists());
    }

    #[test]
    fn the_git_directory_of_the_copy_is_made_new_and_an_unchanged_file_keeps_its_time() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (repo, commit) = repository(&root);
        let held = held(&repo, Limits::default()).unwrap();
        let home = root.join("home");
        assert_eq!(renewed(&home, &held, &commit), Ok(0));
        let file = copy(&home).join("a.txt");
        let then = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let times = std::fs::FileTimes::new().set_modified(then);
        let opened = std::fs::File::options().write(true).open(&file).unwrap();
        opened.set_times(times).unwrap();
        // What a git that did not end leaves, and files slot did not write.
        let own = home.join("git");
        std::fs::write(own.join("index.lock"), "half").unwrap();
        std::fs::write(own.join("index"), "half").unwrap();
        std::fs::create_dir_all(own.join("hooks")).unwrap();
        std::fs::write(own.join("hooks/post-checkout"), "#!/bin/sh\n").unwrap();
        std::fs::write(own.join("left"), "").unwrap();
        assert_eq!(renewed(&home, &held, &commit), Ok(0));
        assert!(!own.join("index.lock").exists());
        assert!(!own.join("hooks").exists());
        assert!(!own.join("left").exists());
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), then);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n");
    }

    #[test]
    fn the_paths_of_the_index_are_those_of_its_files_and_of_no_submodule() {
        let staged = b"100644 aa 0\ta.txt\x00160000 bb 0\tsub\x00100755 cc 0\tb/c\td\x00";
        assert_eq!(files(staged), b"a.txt\0b/c\td\0");
        // A record without a tab names no path.
        assert_eq!(files(b"100644 aa 0 a.txt\0"), Vec::<u8>::new());
    }

    /// Gives the directory `dir` the rights `mode`.
    fn rights(dir: &Path, mode: u32) {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(dir, mode).unwrap();
    }

    #[test]
    fn a_directory_without_the_right_to_write_and_one_without_any_right_leave_the_copy() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (repo, commit) = repository(&root);
        let held = held(&repo, Limits::default()).unwrap();
        let home = root.join("home");
        assert_eq!(renewed(&home, &held, &commit), Ok(0));
        let copy = copy(&home);
        // What a check leaves: a directory without the right to write and
        // one without any right, each with a file in it.
        let (closed, dark) = (copy.join("closed"), copy.join("dark"));
        for dir in [&closed, &dark] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("in"), "x\n").unwrap();
        }
        rights(&closed, 0o555);
        rights(&dark, 0o000);
        let again = renewed(&home, &held, &commit);
        // The directory of the test can be removed, whatever became of
        // the two.
        for dir in [&closed, &dark] {
            if dir.is_dir() {
                rights(dir, 0o755);
            }
        }
        assert_eq!(again, Ok(0));
        assert!(!closed.exists() && !dark.exists());
    }

    #[test]
    fn a_copy_without_the_right_to_write_is_brought_back_to_the_commit() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (repo, commit) = repository(&root);
        let held = held(&repo, Limits::default()).unwrap();
        let home = root.join("home");
        assert_eq!(renewed(&home, &held, &commit), Ok(0));
        let copy = copy(&home);
        // A changed file, a new one, and a `.git` with a directory that
        // cannot be read, in a copy that cannot be written.
        std::fs::write(copy.join("a.txt"), "changed\n").unwrap();
        std::fs::write(copy.join("new.txt"), "new\n").unwrap();
        let dark = copy.join(".git/dark");
        std::fs::create_dir_all(&dark).unwrap();
        std::fs::write(dark.join("in"), "x\n").unwrap();
        rights(&dark, 0o000);
        rights(&copy, 0o555);
        let again = renewed(&home, &held, &commit);
        for dir in [&copy, &dark] {
            if dir.is_dir() {
                rights(dir, 0o755);
            }
        }
        assert_eq!(again, Ok(0));
        assert_eq!(std::fs::read_to_string(copy.join("a.txt")).unwrap(), "1\n");
        assert!(!copy.join("new.txt").exists());
        assert!(!copy.join(".git").exists());
    }

    #[test]
    fn a_directory_without_rights_in_the_place_of_a_file_of_the_commit_becomes_the_file() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (repo, commit) = repository(&root);
        let held = held(&repo, Limits::default()).unwrap();
        let home = root.join("home");
        assert_eq!(renewed(&home, &held, &commit), Ok(0));
        let file = copy(&home).join("a.txt");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir_all(&file).unwrap();
        std::fs::write(file.join("in"), "x\n").unwrap();
        rights(&file, 0o000);
        let again = renewed(&home, &held, &commit);
        if file.is_dir() {
            rights(&file, 0o755);
        }
        assert_eq!(again, Ok(0));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n");
    }

    #[test]
    fn the_git_directory_of_the_copy_with_a_directory_without_rights_is_made_new() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (repo, commit) = repository(&root);
        let held = held(&repo, Limits::default()).unwrap();
        let home = root.join("home");
        assert_eq!(renewed(&home, &held, &commit), Ok(0));
        let left = home.join("git/left");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::write(left.join("in"), "x\n").unwrap();
        rights(&left, 0o000);
        let again = renewed(&home, &held, &commit);
        if left.is_dir() {
            rights(&left, 0o755);
        }
        assert_eq!(again, Ok(0));
        assert!(!left.exists());
    }

    #[test]
    fn a_copy_that_is_a_link_is_refused_and_nothing_is_removed_where_it_leads() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (repo, commit) = repository(&root);
        let held = held(&repo, Limits::default()).unwrap();
        // The copy is a link to a repository with a commit and a file that
        // no commit holds.
        std::fs::write(repo.join("left.txt"), "left\n").unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let link = copy(&home);
        std::os::unix::fs::symlink(&repo, &link).unwrap();
        let refused = renewed(&home, &held, &commit);
        // That repository has its `.git`, its commit and that file.
        assert!(repo.join(".git").is_dir(), "{refused:?}");
        assert_eq!(fixture(&repo, &["rev-parse", "HEAD"]), commit);
        let left = std::fs::read_to_string(repo.join("left.txt"));
        assert_eq!(left.ok().as_deref(), Some("left\n"));
        // The reason names the link, and nothing was made beside it.
        let refused = refused.unwrap_err();
        assert!(refused.contains(link.to_str().unwrap()), "{refused}");
        assert!(!home.join("git").exists());
        // The changed files are not counted where it leads either.
        let counted = counted(&home).unwrap_err();
        assert!(counted.contains(link.to_str().unwrap()), "{counted}");
    }

    #[test]
    fn a_home_of_a_tree_that_is_a_link_is_refused_and_nothing_is_removed_where_it_leads() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (repo, commit) = repository(&root);
        let held = held(&repo, Limits::default()).unwrap();
        // The home is a link to a directory with a `git` and a `copy` of
        // its own, each with a file.
        let place = root.join("place");
        for kept in ["git", "copy"] {
            std::fs::create_dir_all(place.join(kept)).unwrap();
            std::fs::write(place.join(kept).join("kept"), "kept\n").unwrap();
        }
        let home = root.join("home");
        std::os::unix::fs::symlink(&place, &home).unwrap();
        let refused = renewed(&home, &held, &commit);
        for kept in ["git", "copy"] {
            let found = std::fs::read_to_string(place.join(kept).join("kept"));
            assert_eq!(found.ok().as_deref(), Some("kept\n"), "{kept}");
        }
        // The reason names the link, and the changed files are not counted
        // where it leads either.
        let refused = refused.unwrap_err();
        assert!(refused.contains(home.to_str().unwrap()), "{refused}");
        let counted = counted(&home).unwrap_err();
        assert!(counted.contains(home.to_str().unwrap()), "{counted}");
    }

    #[test]
    fn a_file_in_the_place_of_the_copy_is_refused_before_anything_is_made() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (repo, commit) = repository(&root);
        let held = held(&repo, Limits::default()).unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let file = copy(&home);
        std::fs::write(&file, "a file\n").unwrap();
        // The reason names the file. It stays, and nothing is made beside
        // it.
        let refused = renewed(&home, &held, &commit).unwrap_err();
        assert!(refused.contains(file.to_str().unwrap()), "{refused}");
        assert!(!home.join("git").exists());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "a file\n");
    }

    #[test]
    fn the_reason_of_a_git_that_cannot_bring_the_copy_back_names_the_copy() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (repo, commit) = repository(&root);
        let held = held(&repo, Limits::default()).unwrap();
        let home = root.join("home");
        assert_eq!(renewed(&home, &held, &commit), Ok(0));
        // The objects of the commit are not where the daemon was told: git
        // reads no commit and leaves the copy as it is.
        let nowhere = Held {
            commit: commit.clone(),
            objects: root.join("nowhere"),
        };
        let refused = renewed(&home, &nowhere, &commit).unwrap_err();
        let copy = copy(&home);
        assert!(refused.contains(copy.to_str().unwrap()), "{refused}");
        assert_eq!(std::fs::read_to_string(copy.join("a.txt")).unwrap(), "1\n");
    }

    #[test]
    fn the_count_at_the_start_takes_its_name_from_a_link_and_is_read_back() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        // A link with the name of the count and one with the name the
        // count is written under, each to a file of the test.
        let target = root.join("target");
        std::fs::write(&target, "kept\n").unwrap();
        let (kept, new) = (home.join(AT_START), home.join(AT_START_NEW));
        for name in [&kept, &new] {
            std::os::unix::fs::symlink(&target, name).unwrap();
        }
        assert_eq!(keep_at_start(&home, 3), Ok(()));
        // The file of the test is as it was. The count has its name as a
        // file of its own, the second name is gone, and the count is read.
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept\n");
        assert!(std::fs::symlink_metadata(&kept).unwrap().is_file());
        assert!(std::fs::symlink_metadata(&new).is_err());
        assert_eq!(at_start(&home), Ok(3));
        // A count kept again takes the place of the one before.
        assert_eq!(keep_at_start(&home, 0), Ok(()));
        assert_eq!(at_start(&home), Ok(0));
    }

    #[test]
    fn a_link_or_a_pipe_in_the_place_of_the_count_at_the_start_is_not_read() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let kept = home.join(AT_START);
        // No count was kept.
        assert!(at_start(&home).is_err());
        // A link to a file that holds a count.
        let target = root.join("target");
        std::fs::write(&target, "7\n").unwrap();
        std::os::unix::fs::symlink(&target, &kept).unwrap();
        let refused = at_start(&home).unwrap_err();
        assert!(refused.starts_with(AT_START), "{refused}");
        // A pipe that nobody writes: the read does not wait for it.
        std::fs::remove_file(&kept).unwrap();
        let made = Command::new("mkfifo").arg(&kept).status();
        assert!(made.unwrap().success());
        assert!(at_start(&home).is_err());
    }

    #[test]
    fn a_program_that_does_not_start_or_does_not_end_gives_no_answer() {
        // The program that does not start and the one that says no have as
        // long as git has on the copy: how soon one gets its turn decides
        // nothing.
        let limit = Limits::default().copy;
        let gone = run(&mut Command::new("/no/such/program"), "a test", limit);
        assert!(matches!(gone, Err(NoAnswer::Failed(_))), "{gone:?}");
        // `sleep 30` is the program that does not end in its time, 200 ms.
        // Left to itself it ends well and `run` returns what it printed:
        // no answer is the word of the limit alone.
        let mut long = Command::new("sleep");
        long.arg("30");
        let stopped = run(&mut long, "a test", Duration::from_millis(200));
        assert!(matches!(stopped, Err(NoAnswer::Failed(_))), "{stopped:?}");
        // A program that ran and said no.
        let no = run(&mut Command::new("false"), "a test", limit);
        assert!(matches!(no, Err(NoAnswer::Refused(_))), "{no:?}");
    }

    #[test]
    fn the_version_of_git_is_its_first_two_numbers() {
        assert_eq!(version("git version 2.45.0"), Some((2, 45)));
        assert_eq!(version("git version 2.39.5 (Apple Git-154)"), Some((2, 39)));
        assert_eq!(version("git version 2.45.1.windows.1"), Some((2, 45)));
        assert_eq!(version("git version 3.0-rc1"), Some((3, 0)));
        assert_eq!(version("git version two"), None);
        assert_eq!(version("version 2.45.0"), None);
        assert!((2, 44) < GIT_SINCE && (2, 45) >= GIT_SINCE && (3, 0) >= GIT_SINCE);
        // The git of the tests is one the service runs.
        assert_eq!(usable(Limits::default()), Ok(()));
    }

    #[test]
    fn a_path_is_usable_when_each_of_its_entries_is_absolute() {
        let usable = |path: &str| path_usable(Some(OsStr::new(path)));
        assert_eq!(usable("/usr/bin:/bin"), Ok(()));
        for path in ["bin:/usr/bin", "/usr/bin:.", "/usr/bin::/bin", ":/bin"] {
            assert!(usable(path).is_err(), "{path}");
        }
        assert!(usable("").is_err());
        assert!(path_usable(None).is_err());
    }

    #[test]
    fn a_tree_without_a_commit_holds_none() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        fixture(&repo, &["init", "-q", "-b", "main"]);
        let none = held(&repo, Limits::default());
        assert!(matches!(none, Err(NoAnswer::Refused(_))), "{none:?}");
        // A directory that is no tree of git.
        let plain = d.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let none = held(&plain, Limits::default());
        assert!(matches!(none, Err(NoAnswer::Refused(_))), "{none:?}");
    }
}

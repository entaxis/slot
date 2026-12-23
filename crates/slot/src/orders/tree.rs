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
//! No step here starts a program that the tree's settings or files name:
//! the two questions in the tree read no index and run no hook, and the
//! commands that make the copy read slot's own git directory, whose
//! settings slot writes each time. Every git command gets an environment
//! of its own with the user's and the system's git settings switched off.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::Settings;
use super::frame::is_commit;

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

/// The tree named `tree`: the directory of that name in the folder of
/// trees of exactly one repository of `settings`, a real directory (no
/// link) of the daemon's user. `tree` has the form of an id, so it is one
/// path component.
pub fn find(settings: &Settings, tree: &str) -> Option<Found> {
    let own = nix::unistd::getuid().as_raw();
    let mut found = settings.repositories.iter().filter_map(|(name, r)| {
        let dir = r.trees.join(tree);
        let meta = std::fs::symlink_metadata(&dir).ok()?;
        (meta.is_dir() && meta.uid() == own).then(|| Found {
            repository: name.clone(),
            dir,
        })
    });
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// A git command in `dir` with an environment of its own: the daemon's
/// `PATH` and nothing else of it, no settings of the user or the system,
/// no question on a terminal, no fetch of an object that is not there.
/// What the settings of a repository could name as a program is switched
/// off on the command line as well.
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
/// error of a command that failed.
fn run(command: &mut Command, what: &str) -> Result<Vec<u8>, String> {
    let out = command.output().map_err(|e| format!("{what}: git: {e}"))?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        let said = said.lines().next().unwrap_or_default();
        return Err(format!("{what}: git ended with {}: {said}", out.status));
    }
    Ok(out.stdout)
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
/// directory of its repository's objects.
pub fn held(dir: &Path) -> Result<Held, String> {
    let head = in_tree(dir)
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .output();
    let head = head.map_err(|e| format!("the commit of the tree: git: {e}"))?;
    let commit = String::from_utf8_lossy(&line(head.stdout)).into_owned();
    if !head.status.success() || !is_commit(&commit) {
        return Err("the tree holds no commit that git names".into());
    }
    let objects = run(
        in_tree(dir).args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ]),
        "the objects of the tree",
    )?;
    let objects = PathBuf::from(OsString::from_vec(line(objects)));
    if !objects.is_absolute() || objects.as_os_str().as_bytes().contains(&b'\n') {
        return Err("the objects of the tree: no path that can be borrowed from".into());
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

/// A git command on the copy in `home`, read through slot's own git
/// directory beside it.
fn on_copy(home: &Path) -> Command {
    let mut c = git(&copy(home));
    c.args(["--git-dir=../git", "--work-tree=."]);
    c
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

/// Brings the copy in `home` to `commit`, whose objects are in `objects`:
/// every file of the commit as it is in it, what the commit ignores kept,
/// every other file removed. Returns the changed files it then counts
/// ([`changed`]).
pub fn renew(home: &Path, objects: &Path, commit: &str) -> Result<u64, String> {
    let failed = |e: std::io::Error| format!("the copy of the commit: {e}");
    let own = home.join("git");
    // Slot's own git directory is made new for each check: it names the
    // commit and where its objects are, and nothing else.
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
    remove(&copy(home).join(".git")).map_err(failed)?;
    // The index of the commit, then the files of the copy that already
    // are the commit's: such a file is not written again and keeps its
    // time. A file that cannot be compared is written by the next step.
    run(
        on_copy(home).args(["read-tree", "HEAD"]),
        "the index of the commit",
    )?;
    let _ = on_copy(home)
        .args(["update-index", "-q", "--refresh"])
        .output();
    run(
        on_copy(home).args(["read-tree", "--reset", "-u", "HEAD"]),
        "the files of the commit",
    )?;
    run(
        on_copy(home).args(["clean", "-f", "-f", "-d", "-q"]),
        "the files that are not the commit's",
    )?;
    changed(home)
}

/// The changed files of the copy in `home`: the files of its commit that
/// differ or are gone, and the files that are neither the commit's nor
/// ignored by it.
pub fn changed(home: &Path) -> Result<u64, String> {
    let listed = run(
        on_copy(home)
            .args(["status", "--porcelain", "-z", "--no-renames"])
            .args(["--untracked-files=all", "--ignore-submodules=all"]),
        "the changed files",
    )?;
    Ok(listed.iter().fold(0, |n, b| n + u64::from(*b == 0)))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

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
        let held = held(&repo).unwrap();
        assert_eq!(held.commit, commit);
        assert_eq!(held.objects, repo.join(".git/objects"));
        let home = root.join("home");
        assert_eq!(renew(&home, &held.objects, &commit), Ok(0));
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
        assert_eq!(changed(&home), Ok(4));
        assert_eq!(renew(&home, &held.objects, &commit), Ok(0));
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
        let held = held(&repo).unwrap();
        let home = root.join("home");
        assert_eq!(renew(&home, &held.objects, &commit), Ok(0));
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
        assert_eq!(renew(&home, &held.objects, &commit), Ok(0));
        assert!(!own.join("index.lock").exists());
        assert!(!own.join("hooks").exists());
        assert!(!own.join("left").exists());
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), then);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n");
    }

    #[test]
    fn a_tree_without_a_commit_holds_none() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        fixture(&repo, &["init", "-q", "-b", "main"]);
        assert!(held(&repo).is_err());
        // A directory that is no tree of git.
        let plain = d.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(held(&plain).is_err());
    }
}

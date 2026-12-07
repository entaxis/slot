//! The allow list of remote mode: the remotes whose trees may reach a build
//! node.
//!
//! The deny lists (`never_sync.rs`, `git_deps.rs`) name what must stay
//! here, and so only what someone thought of in advance: a repository with
//! no remote matches no `origin:` pattern. The allow list turns that
//! around. Its path is `allow_origins_file` of the host configuration
//! (`cluster.toml`), else `$XDG_CONFIG_HOME/slot/remote-allow-origins`; one
//! shell pattern per line (`case` semantics, without regard to case; an
//! `origin:` before it is allowed), `#` starts a comment.
//!
//! When the file exists, a tree goes to a node only when one of its own
//! remotes (`remote.<name>.url` of the repository's configuration) matches
//! a line in one of the forms the deny check knows without a lookup (as
//! written, normalised, bare: `git_deps::forms`), and no `origin:` pattern
//! of the deny lists matches one of its remotes. A tree with no remote, or
//! no git at all, stays here. The client checks the job's own tree and
//! every tree `.slot.toml` declares; a refused tree runs here with
//! `local_reason` `never sync: no allowed remote (<tree>)`. Without the
//! file nothing changes. A file that cannot be read keeps every job here.
//!
//! A repository that has no remote at all is allowed by its path: a line
//! `path:/abs/repo` names the checkout at that path, and each linked
//! worktree of it (its git common directory is `/abs/repo/.git`). Both are
//! compared after links are resolved. Such a line allows only a checkout
//! git answers for and that has no remote in its own configuration: one
//! with a remote is judged by its remotes alone. The deny lists still
//! apply. A `path:` line that is not an absolute path allows nothing.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::git_deps;
use crate::never_sync::REASON_PREFIX;

/// File name of the default list in slot's configuration directory.
pub const FILE_NAME: &str = "remote-allow-origins";

/// The reason of a refused tree, before the tree.
pub const NO_ALLOWED_REMOTE: &str = "never sync: no allowed remote";

/// Default path of the list: `$XDG_CONFIG_HOME/slot/remote-allow-origins`.
pub fn default_path() -> PathBuf {
    crate::hostconfig::config_dir().join(FILE_NAME)
}

/// The list's path: `allow_origins_file` of the host configuration file at
/// `cluster` (`None`: no file is read), else [`default_path`].
pub fn path_from(cluster: Option<&Path>) -> Result<PathBuf, String> {
    crate::never_sync::file_from(cluster, "allow_origins_file", default_path)
}

/// The parsed list: patterns, in lower case, and the repositories of
/// `path:` lines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct List {
    patterns: Vec<String>,
    paths: Vec<PathBuf>,
}

/// The path of a `path:` line (`path:`, any case, white space around the
/// `:`); `None` for another line.
fn path_entry(line: &str) -> Option<&str> {
    let (key, rest) = git_deps::uncommented(line).split_once(':')?;
    key.trim().eq_ignore_ascii_case("path").then(|| rest.trim())
}

impl List {
    /// Parses the file's text: each line that is not empty or a comment is
    /// a pattern, with an `origin:` before it taken off, or a `path:` line,
    /// whose path keeps its case. A `path:` line without an absolute path
    /// is dropped: it allows nothing.
    pub fn parse(text: &str) -> Self {
        let mut list = Self::default();
        for line in text.lines() {
            if let Some(p) = path_entry(line) {
                if p.starts_with('/') {
                    list.paths.push(crate::never_sync::lexical(Path::new(p)));
                }
                continue;
            }
            let p = git_deps::origin_pattern(line).unwrap_or_else(|| git_deps::uncommented(line));
            if !p.is_empty() {
                list.patterns.push(p.to_lowercase());
            }
        }
        list
    }

    /// Whether a `path:` line names the checkout at `tree`: the checkout at
    /// that path, or a linked worktree of it (git's common directory is
    /// `<path>/.git`), each compared after links are resolved. A folder git
    /// does not answer for is none.
    ///
    /// The checkout is the one git finds at `tree` with no `GIT_*` variable
    /// of the caller ([`git`]): its top and its git directory. It is the
    /// named repository when its top is the path and its git directory is
    /// `<path>/.git` itself; a linked worktree of it when its git directory
    /// is `<path>/.git/worktrees/<name>` and that entry's `gitdir` file
    /// names `<top>/.git`. A folder whose `.git` file points into the
    /// repository from elsewhere is neither.
    pub fn names_tree(&self, tree: &Path) -> bool {
        if self.paths.is_empty() {
            return false;
        }
        let (Some(top), Some(dir)) = (
            git(tree, &["rev-parse", "--show-toplevel"]),
            git(tree, &["rev-parse", "--absolute-git-dir"]),
        ) else {
            return false;
        };
        let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        let top = real(Path::new(&top));
        let dir = real(Path::new(&dir));
        self.paths.iter().any(|p| {
            let p = real(p);
            let main = p.join(".git");
            if dir == main {
                return top == p;
            }
            dir.parent() == Some(main.join("worktrees").as_path())
                && std::fs::read_to_string(dir.join("gitdir"))
                    .is_ok_and(|g| real(Path::new(g.trim())) == real(&top.join(".git")))
        })
    }

    /// The list at `path`; `None` when there is no file.
    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(Self::parse(&text))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// Whether a pattern matches `url` in one of its forms: as written,
    /// normalised and bare (`git_deps::forms`, no lookup); only as written
    /// when it cannot be taken apart.
    pub fn allows(&self, url: &str) -> bool {
        let forms = git_deps::forms(url, &[]).unwrap_or_else(|| vec![url.to_string()]);
        forms.iter().any(|f| {
            let lower = f.to_lowercase();
            self.patterns
                .iter()
                .any(|p| git_deps::glob_match(p, &lower))
        })
    }
}

/// Why the tree at `tree` (the root of a checkout; `None` for no git) may
/// not leave this machine under `list`, without the tree: none of its own
/// remotes is allowed ([`NO_ALLOWED_REMOTE`]), or one is on the deny lists
/// `deny` (`never sync: origin <url>`).
pub fn check_with(
    list: &List,
    tree: Option<&Path>,
    deny: &git_deps::DenyLists,
    lk: &git_deps::Lookup,
) -> Option<String> {
    let Some(tree) = tree else {
        return Some(NO_ALLOWED_REMOTE.into());
    };
    let urls = git_deps::local_remote_urls(tree);
    let by_path = urls.is_empty() && list.names_tree(tree) && !has_any_remote(tree);
    if !by_path && !urls.iter().any(|u| list.allows(u)) {
        return Some(NO_ALLOWED_REMOTE.into());
    }
    git_deps::remote_denied(tree, deny, lk)
}

/// The variables that steer git to another repository or another config
/// than the one at the directory it is given; none of the caller's reach
/// the git calls of a `path:` decision.
const GIT_STEERING: [&str; 9] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_NAMESPACE",
];

/// `git -C <dir> <args>` without [`GIT_STEERING`] and without the caller's
/// `GIT_CONFIG_KEY_<n>` and `GIT_CONFIG_VALUE_<n>`.
fn git_command(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new("git");
    c.env("LC_ALL", "C");
    for k in GIT_STEERING {
        c.env_remove(k);
    }
    for (k, _) in std::env::vars_os() {
        let k = k.to_string_lossy();
        if k.starts_with("GIT_CONFIG_KEY_") || k.starts_with("GIT_CONFIG_VALUE_") {
            c.env_remove(k.as_ref());
        }
    }
    c.arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    c
}

/// The trimmed output of [`git_command`]; `None` where git fails or prints
/// nothing.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git_command(dir, args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Whether any configuration git reads at `dir` names a remote: the
/// repository's own, a file it includes, a worktree's `config.worktree`,
/// and the user's and the system's. A `path:` line admits only a
/// repository that has none.
fn has_any_remote(dir: &Path) -> bool {
    git(dir, &["config", "--get-regexp", r"^remote\..*\.url$"]).is_some()
}

/// [`check_with`] against the lists this machine configures: `None` when
/// there is no allow list. A list that cannot be read keeps the tree here.
pub fn refusal(tree: Option<&Path>) -> Option<String> {
    let list =
        match path_from(crate::hostconfig::client_path().as_deref()).and_then(|p| List::load(&p)) {
            Ok(Some(l)) => l,
            Ok(None) => return None,
            Err(e) => return Some(format!("{REASON_PREFIX}allow list unreadable ({e})")),
        };
    let deny = match git_deps::lists() {
        Ok(d) => d,
        Err(e) => return Some(format!("{REASON_PREFIX}list unreadable ({e})")),
    };
    check_with(&list, tree, &deny, &git_deps::Lookup::here())
}

/// [`refusal`] of the job's own tree `top` (its checkout's root; `None`
/// outside git, where `cwd` is the tree), with the tree named:
/// `never sync: no allowed remote (<tree>)`.
pub fn of_job(top: Option<&Path>, cwd: &Path) -> Option<String> {
    refusal(top).map(|why| format!("{why} ({})", top.unwrap_or(cwd).display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    fn checkout(root: &Path, name: &str, remotes: &[&str]) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        for (i, url) in remotes.iter().enumerate() {
            git(&dir, &["remote", "add", &format!("r{i}"), url]);
        }
        dir
    }

    fn lookup() -> git_deps::Lookup {
        git_deps::Lookup {
            git: vec!["git".into()],
            ssh: vec!["true".into()],
            limit: std::time::Duration::from_secs(10),
            cargo_home: Ok(PathBuf::from("/nonexistent")),
        }
    }

    #[test]
    fn the_file_takes_patterns_comments_and_origin_lines() {
        let list = List::parse(
            "# forges\n*git.example.org[:/]team/*\n\n  ORIGIN: *Forge.example/o/* # second\n#x\n",
        );
        assert_eq!(
            list.patterns,
            ["*git.example.org[:/]team/*", "*forge.example/o/*"]
        );
    }

    #[test]
    fn a_pattern_matches_any_form_of_a_url_without_regard_to_case() {
        let list = List::parse("*git.example.org[:/]team/*\nhttps://forge.example/o/r\n");
        for yes in [
            "https://git.example.org/team/a.git",
            "git@GIT.example.org:team/a.git",
            "ssh://git@git.example.org:2222/team/a",
            "git@forge.example:o/r.git",
        ] {
            assert!(list.allows(yes), "{yes}");
        }
        for no in [
            "https://git.example.org/teamwork/a.git",
            "https://forge.example/o/rx",
            "/srv/git/a.git",
        ] {
            assert!(!list.allows(no), "{no}");
        }
        assert!(!List::default().allows("https://git.example.org/team/a"));
    }

    #[test]
    fn a_tree_needs_an_allowed_remote_of_its_own_and_no_denied_one() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let list = List::parse("*git.example.org[:/]team/*\n");
        let none = git_deps::DenyLists::default();
        let lk = lookup();
        let bare = checkout(&root, "bare", &[]);
        let other = checkout(&root, "other", &["https://elsewhere.example/x/y.git"]);
        let mixed = checkout(
            &root,
            "mixed",
            &[
                "https://elsewhere.example/x/y.git",
                "git@git.example.org:team/a.git",
            ],
        );
        let reason = Some(NO_ALLOWED_REMOTE.to_string());
        assert_eq!(check_with(&list, None, &none, &lk), reason, "no git");
        assert_eq!(check_with(&list, Some(&bare), &none, &lk), reason);
        assert_eq!(check_with(&list, Some(&other), &none, &lk), reason);
        assert_eq!(check_with(&list, Some(&mixed), &none, &lk), None);
        let deny = git_deps::DenyLists::parse(["origin:*elsewhere.example/*\n"]);
        assert_eq!(
            check_with(&list, Some(&mixed), &deny, &lk),
            Some("never sync: origin https://elsewhere.example/x/y.git".into())
        );
        let folder = root.join("folder");
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(check_with(&list, Some(&folder), &none, &lk), reason);
    }

    #[test]
    fn a_path_line_names_a_repository_and_keeps_its_case() {
        let list = List::parse(
            "*git.example.org[:/]team/*\npath:/srv/Work/zig # bench\n  PATH : /srv/b/./c/\npath:rel/x\npath:\n",
        );
        assert_eq!(list.patterns, ["*git.example.org[:/]team/*"]);
        assert_eq!(
            list.paths,
            [PathBuf::from("/srv/Work/zig"), PathBuf::from("/srv/b/c")]
        );
        assert!(!list.allows("path:/srv/Work/zig"), "a path is no pattern");
    }

    fn commit(dir: &Path) {
        git(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.org",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "x",
            ],
        );
    }

    #[test]
    fn a_path_line_allows_a_repository_without_a_remote_and_its_worktrees_only() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let none = git_deps::DenyLists::default();
        let lk = lookup();
        let reason = Some(NO_ALLOWED_REMOTE.to_string());
        let local = checkout(&root, "local", &[]);
        commit(&local);
        git(
            &local,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                root.join("wt").to_str().unwrap(),
            ],
        );
        let other = checkout(&root, "other", &[]);
        let remote = checkout(&root, "remote", &["https://elsewhere.example/x/y.git"]);
        std::os::unix::fs::symlink(&local, root.join("alias")).unwrap();
        let folder = root.join("folder");
        std::fs::create_dir(&folder).unwrap();
        let list = List::parse(&format!(
            "path:{}\npath:{}\npath:{}\n",
            local.display(),
            remote.display(),
            folder.display()
        ));
        assert_eq!(check_with(&list, Some(&local), &none, &lk), None);
        assert_eq!(
            check_with(&list, Some(&root.join("wt")), &none, &lk),
            None,
            "a linked worktree of the named repository"
        );
        assert_eq!(check_with(&list, Some(&other), &none, &lk), reason);
        assert_eq!(
            check_with(&list, Some(&remote), &none, &lk),
            reason,
            "a repository with a remote is judged by its remotes"
        );
        assert_eq!(
            check_with(&list, Some(&folder), &none, &lk),
            reason,
            "a folder git does not answer for"
        );
        let by_alias = List::parse(&format!("path:{}\n", root.join("alias").display()));
        assert_eq!(
            check_with(&by_alias, Some(&local), &none, &lk),
            None,
            "the path is compared after links are resolved"
        );
        assert_eq!(
            check_with(
                &List::parse("path:relative/local\n"),
                Some(&local),
                &none,
                &lk
            ),
            reason
        );
    }

    #[test]
    fn a_path_line_does_not_admit_a_folder_whose_git_file_points_into_the_repository() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let none = git_deps::DenyLists::default();
        let lk = lookup();
        let reason = Some(NO_ALLOWED_REMOTE.to_string());
        let local = checkout(&root, "local", &[]);
        commit(&local);
        git(
            &local,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                root.join("wt").to_str().unwrap(),
            ],
        );
        let list = List::parse(&format!("path:{}\n", local.display()));
        let fake = root.join("fake");
        std::fs::create_dir(&fake).unwrap();
        std::fs::write(
            fake.join(".git"),
            format!("gitdir: {}\n", local.join(".git").display()),
        )
        .unwrap();
        assert_eq!(
            check_with(&list, Some(&fake), &none, &lk),
            reason,
            "a .git file naming the repository's git directory"
        );
        let fake_wt = root.join("fake-wt");
        std::fs::create_dir(&fake_wt).unwrap();
        std::fs::write(
            fake_wt.join(".git"),
            format!("gitdir: {}\n", local.join(".git/worktrees/wt").display()),
        )
        .unwrap();
        assert_eq!(
            check_with(&list, Some(&fake_wt), &none, &lk),
            reason,
            "a .git file naming a worktree entry that names another tree"
        );
        assert_eq!(check_with(&list, Some(&root.join("wt")), &none, &lk), None);
    }

    #[test]
    fn the_git_calls_of_a_path_line_drop_the_callers_git_variables() {
        let c = git_command(Path::new("/"), &["rev-parse"]);
        let removed: Vec<String> = c
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        for k in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_CONFIG_PARAMETERS",
        ] {
            assert!(
                removed.iter().any(|r| r == k),
                "{k} reaches git: {removed:?}"
            );
        }
    }

    #[test]
    fn a_path_line_does_not_admit_a_repository_whose_included_config_names_a_remote() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let none = git_deps::DenyLists::default();
        let lk = lookup();
        let inc = checkout(&root, "inc", &[]);
        let extra = root.join("extra.config");
        std::fs::write(
            &extra,
            "[remote \"o\"]\n\turl = https://elsewhere.example/x/y.git\n",
        )
        .unwrap();
        git(&inc, &["config", "include.path", extra.to_str().unwrap()]);
        assert!(
            git_deps::local_remote_urls(&inc).is_empty(),
            "the remote is not in the repository's own file"
        );
        let list = List::parse(&format!("path:{}\n", inc.display()));
        assert_eq!(
            check_with(&list, Some(&inc), &none, &lk),
            Some(NO_ALLOWED_REMOTE.to_string())
        );
    }

    #[test]
    fn the_host_configuration_names_the_list_and_no_file_is_no_list() {
        let t = tempfile::tempdir().unwrap();
        let cluster = t.path().join("cluster.toml");
        assert_eq!(path_from(Some(&cluster)), Ok(default_path()));
        std::fs::write(&cluster, "allow_origins_file = \"/etc/slot/allow\"\n").unwrap();
        assert_eq!(
            path_from(Some(&cluster)),
            Ok(PathBuf::from("/etc/slot/allow"))
        );
        std::fs::write(&cluster, "allow_origins_file = \"allow\"\n").unwrap();
        assert!(path_from(Some(&cluster)).unwrap_err().contains("absolute"));
        let (nodes, _) = crate::hostconfig::parse_all(
            "allow_origins_file = \"/etc/slot/allow\"\n[remote.a]\nssh = \"ssh a\"\n",
        )
        .unwrap();
        assert_eq!(nodes.len(), 1, "the daemon accepts the key");
        assert_eq!(List::load(&t.path().join("none")), Ok(None));
        assert!(List::load(t.path()).is_err(), "a directory is not a list");
    }
}

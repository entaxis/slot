//! The git state of the caller's tree, which a remote job gets in variables
//! (`SLOT_GIT_HEAD`, `SLOT_GIT_DIRTY`, `SLOT_GIT_BRANCH`). A node's copy of
//! the tree holds no git state of its own that a job could trust: a mirror
//! has no `.git`, and a same-path tree has the git directory of its last
//! sync that ended well. The variables are read here, from the tree the job
//! was synced from, so every node gives a job the same answer.
//!
//! They describe that tree only, not a checkout nested in it (a git-ignored
//! tool checkout sent with the tree). The node's daemon adds
//! `SLOT_GIT_TOPLEVEL`, the tree's root where the job runs ([`set_toplevel`]):
//! a consumer takes the three only when git names that directory as its
//! own toplevel, or names none (a mirror has no `.git`).

use std::path::Path;
use std::process::{Command, Stdio};

/// The commit the tree's `HEAD` names, in full.
pub const HEAD_ENV: &str = "SLOT_GIT_HEAD";
/// `1` when `git status --porcelain` lists anything, else `0`.
pub const DIRTY_ENV: &str = "SLOT_GIT_DIRTY";
/// The branch `HEAD` is on; not set on a detached head.
pub const BRANCH_ENV: &str = "SLOT_GIT_BRANCH";
/// The root of the tree the three describe, as a path where the job runs;
/// set by the daemon that runs the job, with [`HEAD_ENV`].
pub const TOPLEVEL_ENV: &str = "SLOT_GIT_TOPLEVEL";

/// Every name this module sets.
pub const NAMES: [&str; 4] = [HEAD_ENV, DIRTY_ENV, BRANCH_ENV, TOPLEVEL_ENV];

/// The git state of one tree; `None` where git did not answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitState {
    /// Full sha of `HEAD`.
    pub head: Option<String>,
    /// Whether `git status --porcelain` listed anything.
    pub dirty: Option<bool>,
    /// Short name of the branch `HEAD` is on.
    pub branch: Option<String>,
}

impl GitState {
    /// The state of the checkout at `top`. A folder that is no checkout,
    /// or one without a commit, has none.
    pub fn of(top: &Path) -> Self {
        let Some(head) = git(top, &["rev-parse", "--verify", "-q", "HEAD"]) else {
            return Self::default();
        };
        Self {
            head: Some(head),
            dirty: git(top, &["status", "--porcelain"]).map(|s| !s.is_empty()),
            branch: git(top, &["symbolic-ref", "-q", "--short", "HEAD"]).filter(|b| !b.is_empty()),
        }
    }

    /// `NAME=value` entries of a job's environment.
    pub fn env(&self) -> Vec<String> {
        let mut v = Vec::new();
        if let Some(h) = &self.head {
            v.push(format!("{HEAD_ENV}={h}"));
        }
        if let Some(d) = self.dirty {
            v.push(format!("{DIRTY_ENV}={}", u8::from(d)));
        }
        if let Some(b) = &self.branch {
            v.push(format!("{BRANCH_ENV}={b}"));
        }
        v
    }
}

/// Whether `entry` (`NAME=value`) sets one of [`NAMES`].
pub fn is_named(entry: &str) -> bool {
    let k = entry.split_once('=').map_or(entry, |(k, _)| k);
    NAMES.contains(&k)
}

/// Replaces every [`NAMES`] entry of `env` with the state of `top`: a
/// value the caller forwarded (`SLOT_ENV`) never stands for the tree.
pub fn set(env: &mut Vec<String>, top: &Path) {
    env.retain(|e| !is_named(e));
    env.extend(GitState::of(top).env());
}

/// Sets [`TOPLEVEL_ENV`] in a job's environment `env` to `root`, the tree's
/// root where the job runs, resolved as git prints a toplevel (no link in
/// it), when `env` carries [`HEAD_ENV`]; any other value goes.
pub fn set_toplevel(env: &mut Vec<String>, root: &Path) {
    let key = format!("{TOPLEVEL_ENV}=");
    env.retain(|e| !e.starts_with(&key));
    let head = format!("{HEAD_ENV}=");
    if env.iter().any(|e| e.starts_with(&head)) {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        env.push(format!("{key}{}", root.display()));
    }
}

/// The trimmed output of `git -C dir args…`, when it exits 0. Takes no
/// optional lock: `git status` would otherwise write the caller's index.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("--no-optional-locks")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args([
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(ok.status.success(), "{ok:?}");
    }

    #[test]
    fn the_state_names_head_dirt_and_branch() {
        let t = tempfile::tempdir().unwrap();
        let top = t.path().canonicalize().unwrap();
        assert_eq!(GitState::of(&top), GitState::default(), "no checkout");
        run(&top, &["init", "-q", "-b", "trunk"]);
        assert_eq!(GitState::of(&top), GitState::default(), "no commit");
        std::fs::write(top.join("a"), "1\n").unwrap();
        run(&top, &["add", "a"]);
        run(&top, &["commit", "-qm", "a"]);
        let s = GitState::of(&top);
        let head = s.head.clone().unwrap();
        assert_eq!(head.len(), 40, "{head}");
        assert_eq!(s.dirty, Some(false));
        assert_eq!(s.branch.as_deref(), Some("trunk"));
        assert_eq!(
            s.env(),
            [
                format!("SLOT_GIT_HEAD={head}"),
                "SLOT_GIT_DIRTY=0".into(),
                "SLOT_GIT_BRANCH=trunk".into()
            ]
        );
        // An untracked file is a change too, as `git status --porcelain` says.
        std::fs::write(top.join("b"), "").unwrap();
        assert_eq!(GitState::of(&top).dirty, Some(true));
        std::fs::remove_file(top.join("b")).unwrap();
        std::fs::write(top.join("a"), "2\n").unwrap();
        assert_eq!(GitState::of(&top).dirty, Some(true));
        run(&top, &["checkout", "-q", "--detach"]);
        assert_eq!(GitState::of(&top).branch, None, "detached");
        assert!(
            !top.join(".git/index.lock").exists(),
            "git status took the index lock"
        );
    }

    #[test]
    fn a_forwarded_value_is_replaced_by_the_trees() {
        let t = tempfile::tempdir().unwrap();
        let mut env = vec![
            "SLOT_GIT_HEAD=feed".to_string(),
            "SLOT_GIT_DIRTY=0".into(),
            "SLOT_GIT_BRANCHES=x".into(),
            "TERM=dumb".into(),
        ];
        set(&mut env, t.path());
        assert_eq!(env, ["SLOT_GIT_BRANCHES=x", "TERM=dumb"]);
        let mut fwd = vec!["SLOT_GIT_TOPLEVEL=/elsewhere".to_string()];
        set(&mut fwd, t.path());
        assert!(fwd.is_empty(), "a forwarded toplevel stayed: {fwd:?}");
    }

    #[test]
    fn the_toplevel_goes_with_the_head_and_names_the_resolved_root() {
        let t = tempfile::tempdir().unwrap();
        let real = t.path().canonicalize().unwrap();
        std::fs::create_dir(real.join("tree")).unwrap();
        std::os::unix::fs::symlink(real.join("tree"), real.join("link")).unwrap();
        let mut env = vec![
            "SLOT_GIT_HEAD=feed".to_string(),
            "SLOT_GIT_TOPLEVEL=/elsewhere".into(),
        ];
        set_toplevel(&mut env, &real.join("link"));
        assert_eq!(
            env,
            [
                "SLOT_GIT_HEAD=feed".to_string(),
                format!("SLOT_GIT_TOPLEVEL={}", real.join("tree").display())
            ]
        );
        let mut none = vec!["SLOT_GIT_TOPLEVEL=/elsewhere".to_string()];
        set_toplevel(&mut none, &real);
        assert!(none.is_empty(), "no git state, yet a toplevel: {none:?}");
    }
}

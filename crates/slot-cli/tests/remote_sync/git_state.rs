//! A remote job gets the git state of the caller's tree, the same on every
//! node: `SLOT_GIT_HEAD`, `SLOT_GIT_DIRTY` and `SLOT_GIT_BRANCH`. A node's
//! mirror holds no `.git`, also when an earlier sync or mechanism left one
//! there: git in the job would read that one's commit, not the caller's.

use std::path::Path;
use std::process::Command;

use super::{
    Daemon, SAME_PATH, forced_ssh, forced_ssh_with, git, remote_call, remote_call_env, repository,
};

/// What a build script reads: the variables, and git in the checkout. The
/// job runs at the tree's root, so `SLOT_GIT_TOPLEVEL` is its directory.
const PRINT: &str = "echo \"head=$SLOT_GIT_HEAD dirty=$SLOT_GIT_DIRTY \
                     branch=${SLOT_GIT_BRANCH-unset}\"; \
                     echo \"git=$(git rev-parse HEAD 2>/dev/null || echo none)\"; \
                     if [ \"${SLOT_GIT_TOPLEVEL-unset}\" = \"$(pwd -P)\" ]; then echo top=root; \
                     else echo \"top=${SLOT_GIT_TOPLEVEL-unset} pwd=$(pwd -P)\"; fi";

/// The consumer rule of the docs (remote-builds.md, git state of the job):
/// the variables are a checkout's only when git names no toplevel (a
/// mirror has no `.git`) or names `SLOT_GIT_TOPLEVEL`.
const CONSUMER: &str = "own=$(git rev-parse --show-toplevel 2>/dev/null); \
                        if [ -n \"${SLOT_GIT_HEAD:-}\" ] && \
                        { [ -z \"$own\" ] || [ \"$own\" = \"${SLOT_GIT_TOPLEVEL:-}\" ]; }; \
                        then head=$SLOT_GIT_HEAD; else head=$(git rev-parse HEAD); fi; \
                        echo \"head=$head\"";

fn out_of(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[test]
fn two_nodes_give_a_job_the_same_git_state_of_the_callers_tree() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, _) = repository(&root);
    let (older, newer) = (Daemon::start(), Daemon::start());
    for n in ["older", "newer"] {
        std::fs::create_dir(root.join(n)).unwrap();
    }
    let ssh_older = forced_ssh(&root.join("older"), &older, "");
    let ssh_newer = forced_ssh(&root.join("newer"), &newer, "");

    // The older node synced the tree before, and its mirror got the git
    // directory of that commit from an earlier sync.
    let first = remote_call(&older, &ssh_older, &a, &["true"]);
    let err = String::from_utf8_lossy(&first.stderr);
    assert_eq!(first.status.code(), Some(0), "{err}");
    // The job's output names the caller's paths, not the mirror's.
    let mirror = std::fs::read_dir(older.dir.path().join("state/ws"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("f00.bin").is_file())
        .unwrap_or_else(|| panic!("no mirror: {err}"));
    let cp = Command::new("cp")
        .arg("-a")
        .arg(a.join(".git"))
        .arg(mirror.join(".git"))
        .status()
        .unwrap();
    assert!(cp.success());

    // The caller's tree moves on, and has a change not committed.
    std::fs::write(a.join("note.txt"), "one\n").unwrap();
    git(&a, &["add", "note.txt"]);
    git(&a, &["commit", "-qm", "note"]);
    std::fs::write(a.join("note.txt"), "two\n").unwrap();
    let head = out_of(&a, &["rev-parse", "HEAD"]);
    let branch = out_of(&a, &["symbolic-ref", "--short", "HEAD"]);

    let mut seen = Vec::new();
    for (name, d, ssh) in [("older", &older, &ssh_older), ("newer", &newer, &ssh_newer)] {
        let out = remote_call(d, ssh, &a, &["sh", "-c", PRINT]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{name}: {err}");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            stdout.starts_with(&format!("head={head} dirty=1 branch={branch}\n")),
            "{name} node: {stdout}{err}"
        );
        assert!(
            stdout.ends_with("\ntop=root\n"),
            "{name} node: SLOT_GIT_TOPLEVEL is not the mirror's root: {stdout}{err}"
        );
        seen.push(stdout);
    }
    assert_eq!(seen[0], seen[1], "the two nodes answered differently");
    assert!(
        !mirror.join(".git").exists(),
        "the older node's mirror kept the stale .git"
    );
}

/// A same-path job, the route of a job the daemon hands to a node, gets the
/// variables too: a clean linked worktree on a detached head has no branch.
#[test]
fn a_same_path_job_gets_the_git_state_of_a_clean_detached_worktree() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (_, b) = repository(&root);
    let d = Daemon::start_with(&["--same-path-root".as_ref(), root.as_os_str()]);
    let ssh = forced_ssh_with(
        &root,
        &d,
        "",
        &format!("--same-path-root {}", root.display()),
    );
    let head = out_of(&b, &["rev-parse", "HEAD"]);
    let out = remote_call_env(&d, &ssh, &b, &["sh", "-c", PRINT], SAME_PATH);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("head={head} dirty=0 branch=unset\ngit={head}\ntop=root\n"),
        "{err}"
    );
}

/// A nested checkout in the tree (a git-ignored tool checkout, sent with
/// `SLOT_SYNC_IGNORED=1`) is not the tree the variables describe:
/// `SLOT_GIT_TOPLEVEL` names the tree's root, and a consumer that follows
/// the documented rule takes the variables there and its own commit in the
/// nested checkout.
#[test]
fn a_nested_checkout_tells_the_trees_git_state_from_its_own() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (_, b) = repository(&root);
    let tool = b.join(".tools/tool");
    std::fs::create_dir_all(&tool).unwrap();
    git(&tool, &["init", "-q"]);
    std::fs::write(tool.join("lib.txt"), "tool\n").unwrap();
    git(&tool, &["add", "lib.txt"]);
    git(&tool, &["commit", "-qm", "tool"]);
    std::fs::write(b.join(".gitignore"), ".tools/\n").unwrap();
    let d = Daemon::start_with(&["--same-path-root".as_ref(), root.as_os_str()]);
    let ssh = forced_ssh_with(
        &root,
        &d,
        "",
        &format!("--same-path-root {}", root.display()),
    );
    let outer = out_of(&b, &["rev-parse", "HEAD"]);
    let inner = out_of(&tool, &["rev-parse", "HEAD"]);
    assert_ne!(outer, inner);
    let script = format!(
        "echo \"top=${{SLOT_GIT_TOPLEVEL-unset}}\"; {CONSUMER}; cd .tools/tool && {CONSUMER}"
    );
    let env = [SAME_PATH, &[("SLOT_SYNC_IGNORED", "1")]].concat();
    let out = remote_call_env(&d, &ssh, &b, &["sh", "-c", &script], &env);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("top={}\nhead={outer}\nhead={inner}\n", b.display()),
        "{err}"
    );
}

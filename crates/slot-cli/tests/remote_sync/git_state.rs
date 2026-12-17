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

/// Every root of the workspace after the first gets the git state of its
/// tree as it is here, numbered in the order of the record's
/// `extra_trees`, with its place where the job runs; a root that is no
/// checkout gets its place only. The job's own tree keeps its three. No
/// value of git's configuration (a remote with a login, the user) reaches
/// the job.
#[test]
fn each_root_gets_the_git_state_of_its_tree_and_nothing_of_git_config() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, _) = repository(&root);
    let specs = root.join("specs");
    let plain = root.join("plain");
    std::fs::create_dir(&specs).unwrap();
    std::fs::create_dir(&plain).unwrap();
    std::fs::write(plain.join("p.txt"), "plain\n").unwrap();
    git(&specs, &["init", "-q", "-b", "topic"]);
    for (k, v) in [
        (
            "remote.origin.url",
            "https://login:hunter2@git.example.org/team/specs.git",
        ),
        ("user.name", "Config Person"),
        ("slot.secret", "config-only-value"),
    ] {
        git(&specs, &["config", k, v]);
        git(&a, &["config", k, v]);
    }
    std::fs::write(specs.join("spec.txt"), "the spec\n").unwrap();
    git(&specs, &["add", "spec.txt"]);
    git(&specs, &["commit", "-qm", "spec"]);
    std::fs::write(specs.join("spec.txt"), "changed\n").unwrap();
    std::fs::write(
        a.join(".slot.toml"),
        "roots = [\"../specs\", \"../plain\"]\n",
    )
    .unwrap();
    let d = Daemon::start_with(&["--same-path-root".as_ref(), root.as_os_str()]);
    let ssh = forced_ssh_with(
        &root,
        &d,
        "",
        &format!("--same-path-root {}", root.display()),
    );
    let head = out_of(&a, &["rev-parse", "HEAD"]);
    let specs_head = out_of(&specs, &["rev-parse", "HEAD"]);
    let out = remote_call_env(&d, &ssh, &a, &["env"], SAME_PATH);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    let env = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut git: Vec<&str> = env.lines().filter(|l| l.starts_with("SLOT_GIT_")).collect();
    git.sort_unstable();
    let mut want = vec![
        "SLOT_GIT_DIRTY=1".to_string(),
        format!("SLOT_GIT_HEAD={head}"),
        "SLOT_GIT_ROOT_1_BRANCH=topic".to_string(),
        "SLOT_GIT_ROOT_1_DIRTY=1".into(),
        format!("SLOT_GIT_ROOT_1_HEAD={specs_head}"),
        format!("SLOT_GIT_ROOT_1_TOPLEVEL={}", specs.display()),
        format!("SLOT_GIT_ROOT_2_TOPLEVEL={}", plain.display()),
        format!("SLOT_GIT_TOPLEVEL={}", a.display()),
    ];
    let branch = out_of(&a, &["symbolic-ref", "--short", "HEAD"]);
    want.push(format!("SLOT_GIT_BRANCH={branch}"));
    want.sort_unstable();
    assert_eq!(git, want, "{err}");
    for part in ["hunter2", "login:", "Config Person", "config-only-value"] {
        assert!(
            !env.contains(part),
            "the job got a config value {part}: {env}"
        );
    }
}

/// A same-path job whose git directory another sync on this machine still
/// holds (a first sync of a large `.git` under the upload cap) never runs
/// on the node's older copy of it (#226): when its wait for that sync ends
/// first, the job does not start on the node and says why; a job the
/// daemon handed there goes back to its queue. The test holds the git
/// directory's sync lock, as the other sync would.
#[test]
fn a_job_does_not_run_on_a_git_directory_another_sync_still_holds() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, b) = repository(&root);
    let run = root.join("run");
    std::fs::create_dir(&run).unwrap();
    let d = Daemon::start_with(&["--same-path-root".as_ref(), root.as_os_str()]);
    let ssh = forced_ssh_with(
        &root,
        &d,
        "",
        &format!("--same-path-root {}", root.display()),
    );
    let run_env = [SAME_PATH, &[("XDG_RUNTIME_DIR", run.to_str().unwrap())]].concat();
    let first = remote_call_env(&d, &ssh, &b, &["true"], &run_env);
    let err = String::from_utf8_lossy(&first.stderr);
    assert_eq!(first.status.code(), Some(0), "{err}");
    let lock = std::fs::read_dir(&run)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.extension().is_some_and(|x| x == "lock")
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("slot-sync-git"))
        })
        .unwrap_or_else(|| panic!("no lock of the git directory's sync: {err}"));
    let held = std::fs::File::options().write(true).open(&lock).unwrap();
    held.lock().unwrap();

    // The tree moves on while the other sync of its git directory runs.
    std::fs::write(b.join("note.txt"), "one\n").unwrap();
    git(&b, &["add", "note.txt"]);
    git(&b, &["commit", "-qm", "note"]);
    let env = [&run_env[..], &[("SLOT_SYNC_LIMIT", "3s")]].concat();
    let out = remote_call_env(&d, &ssh, &b, &["sh", "-c", "echo ran"], &env);
    let err = String::from_utf8_lossy(&out.stderr);
    held.unlock().unwrap();
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "", "it ran: {err}");
    let why = format!(
        "git directory {} not synced: another sync",
        a.join(".git").display()
    );
    assert!(err.contains(&why), "{err}");
    assert!(err.contains("ran longer than 3 s"), "{err}");
    assert!(err.contains("the job did not run"), "{err}");
}

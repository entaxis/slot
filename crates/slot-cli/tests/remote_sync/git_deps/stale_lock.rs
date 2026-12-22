//! A `Cargo.lock` that is out of date against its manifest, in a remote job.
//! The fetch on this machine writes it only where cargo itself would, by
//! the caller's own command: in the job's own tree, for a cargo command
//! that passes neither `--locked` nor `--frozen` (the test of that case is
//! in the module above). In a root the job reads, for a wrapper's job and
//! for a `--locked` job the file stays as it is and the job runs nowhere,
//! with one line that names the file and the command that brings it up to
//! date. A job this machine's daemon handed to a node, whose caller named
//! no node, goes back to that daemon's queue and runs here. A warm-up that
//! daemon handed on does not: it builds nowhere.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use super::super::{
    Daemon, FALLBACK, SAME_PATH, SLOT, forced_ssh_with, git, node_view, remote_call_env, script,
    tiny_crate,
};
use super::{app, app_with_an_old_lock, forge, here_env, node};

/// `app` of [`app`] whose manifest moved on to version 0.2.0 after its
/// `Cargo.lock` was written: the lock file names the git source, and cargo
/// would change one line of it.
fn app_ahead_of_its_lock(root: &Path, url: &str, rev: &str) -> PathBuf {
    let r = app(root, url, rev);
    let manifest = std::fs::read_to_string(r.join("Cargo.toml")).unwrap();
    std::fs::write(
        r.join("Cargo.toml"),
        manifest.replace("version = \"0.1.0\"", "version = \"0.2.0\""),
    )
    .unwrap();
    git(&r, &["commit", "-qam", "0.2.0"]);
    r
}

/// What git says differs in the checkout at `dir`, ignored files included:
/// empty when no tracked file changed and no file was added.
fn changed(dir: &Path) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "status",
            "--porcelain",
            "--ignored",
            "--untracked-files=all",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The one line of `err` about the out-of-date lock file `lock`: it names
/// the file, says it is out of date against its manifest and names the
/// command that brings it up to date in its directory. No line says a lock
/// file was updated or a tree synced.
fn stale_line<'a>(err: &'a str, lock: &Path) -> &'a str {
    let named: Vec<&str> = err.lines().filter(|l| l.contains("Cargo.lock")).collect();
    assert_eq!(named.len(), 1, "one line names the lock file: {err}");
    let line = named[0];
    assert!(
        line.starts_with(&format!(
            "slot: {} is out of date against its manifest",
            lock.display()
        )),
        "{err}"
    );
    assert!(
        line.contains(&format!(
            "`slot cargo fetch` in {}",
            lock.parent().unwrap().display()
        )),
        "{err}"
    );
    assert!(!err.contains("cargo fetch updated"), "{err}");
    assert!(!err.contains("slot: synced to"), "{err}");
    line
}

/// `out` is a job that did not run for the out-of-date lock file `lock`:
/// exit 2, no output, and the one line of [`stale_line`], which ends by
/// saying so.
pub(super) fn refused_for(out: &Output, lock: &Path) {
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{err}");
    let line = stale_line(&err, lock);
    assert!(line.ends_with("the job did not run"), "{err}");
}

/// `out` is the client of a job a daemon handed to the node `host`, ended
/// on the out-of-date lock file `lock`: the one line of [`stale_line`],
/// which ends with the node the tree did not go to, and the exit of a
/// remote start that failed (3), on which that daemon queues the job on
/// its own machine again. The line does not say that the job did not run.
fn sent_back_for(out: &Output, lock: &Path, host: &str) {
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{err}");
    let line = stale_line(&err, lock);
    assert!(
        line.ends_with(&format!("; the tree is not synced to {host}")),
        "{err}"
    );
    assert!(!err.contains("the job did not run"), "{err}");
}

/// What ssh was asked to run; empty when nothing was sent to the node.
fn sent(root: &Path) -> String {
    std::fs::read_to_string(root.join("ssh.log")).unwrap_or_default()
}

/// The command the line of a refused job names does what the line says,
/// also for a git dependency that only the checkout's own git settings
/// reach (a URL rewrite here, as for a credential helper). `slot cargo
/// fetch` in the directory is a cargo job of that tree without `--locked`:
/// the fetch on this machine updates the lock file with the checkout's
/// settings, and the job that was refused then runs. The same `cargo fetch`
/// run directly, as the PATH shim runs it, reads the account's settings and
/// not the checkout's: it fails and leaves the lock file out of date.
#[test]
fn slot_cargo_fetch_in_the_named_directory_brings_the_lock_file_up_to_date() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (_, rev) = forge(&root);
    let alias = format!("file://{}/alias/dep.git", root.display());
    let repo = app_with_an_old_lock(&root, &alias, &rev);
    git(
        &repo,
        &[
            "config",
            &format!("url.file://{}/forge/.insteadOf", root.display()),
            &format!("file://{}/alias/", root.display()),
        ],
    );
    let global = root.join("gitconfig");
    std::fs::write(&global, "").unwrap();
    let lock = repo.join("Cargo.lock");
    let before = std::fs::read(&lock).unwrap();
    let here_home = root.join("cargo-here");
    let n = node(&root, |_| String::new());
    let env = [
        ("CARGO_HOME", here_home.to_str().unwrap()),
        ("GIT_CONFIG_GLOBAL", global.to_str().unwrap()),
    ];
    // A wrapper's job that builds with the lock file as it is.
    let job = ["sh", "-c", "exec \"$0\" run -q --locked", env!("CARGO")];
    let out = remote_call_env(&n.d, &n.ssh, &repo, &job, &env);
    refused_for(&out, &lock);
    assert_eq!(std::fs::read(&lock).unwrap(), before);

    let direct = Command::new(env!("CARGO"))
        .arg("fetch")
        .current_dir(&repo)
        .envs(env)
        .env("SLOT_SHIM_OFF", "1")
        .env_remove("CARGO_NET_OFFLINE")
        .output()
        .unwrap();
    assert!(
        !direct.status.success(),
        "cargo fetch outside slot reached the dependency: {}",
        String::from_utf8_lossy(&direct.stderr)
    );
    assert_eq!(std::fs::read(&lock).unwrap(), before);

    let fetch = remote_call_env(&n.d, &n.ssh, &repo, &[env!("CARGO"), "fetch"], &env);
    let err = String::from_utf8_lossy(&fetch.stderr);
    assert_eq!(fetch.status.code(), Some(0), "{err}");
    assert!(
        err.lines().any(|l| l
            == format!(
                "slot: git dependencies: cargo fetch updated {}",
                lock.display()
            )),
        "{err}"
    );
    let now = std::fs::read_to_string(&lock).unwrap();
    assert!(
        now.contains(&format!("source = \"git+{alias}#{rev}\"")),
        "{now}"
    );

    let out = remote_call_env(&n.d, &n.ssh, &repo, &job, &env);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "dep says 7\n",
        "{err}"
    );
    assert!(!err.contains("out of date"), "{err}");
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), now, "{err}");
}

/// A root the job names with `--root` is read, never written: its lock
/// file, which is out of date, stays byte for byte as it is, nothing else in
/// that checkout changes, and the job does not run. Whether the job's
/// command is a wrapper's or a cargo command that may update the lock file
/// of its own tree makes no difference to a root.
#[test]
fn an_out_of_date_lock_file_of_a_root_stays_as_it_is_and_the_job_does_not_run() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (url, rev) = forge(&root);
    let lib = app_ahead_of_its_lock(&root, &url, &rev);
    let lock = lib.join("Cargo.lock");
    let before = std::fs::read(&lock).unwrap();
    let job = tiny_crate(&root, "");
    let d = Daemon::start_with(&["--same-path-root".as_ref(), root.as_os_str()]);
    let ssh = forced_ssh_with(
        &root,
        &d,
        "",
        &format!("--same-path-root {}", root.display()),
    );
    let here_home = root.join("cargo-here");
    let env = [SAME_PATH[0], here_env(&here_home)[0]];
    let commands: [&[&str]; 2] = [&["echo", "ran"], &[env!("CARGO"), "check"]];
    for argv in commands {
        let call = [&["--root", "../app"][..], argv].concat();
        let out = remote_call_env(&d, &ssh, &job, &call, &env);
        let err = String::from_utf8_lossy(&out.stderr);
        refused_for(&out, &lock);
        assert_eq!(
            std::fs::read(&lock).unwrap(),
            before,
            "{argv:?}: the root's lock file was written: {err}"
        );
        assert_eq!(changed(&lib), "", "{argv:?}: the root changed: {err}");
        assert_eq!(sent(&root), "", "{argv:?}: something was sent: {err}");
        assert_eq!(d.logged(argv), 0, "{argv:?}: the job ran: {err}");
    }
}

/// A job that ends for the lock file of a root has written nothing of its
/// own tree either. The job is a cargo command without `--locked` whose own
/// lock file is out of date too, the one case in which the fetch here
/// would update it; a root of it has an out-of-date lock file. The roots
/// are read before the job's own tree is fetched: the job ends for the
/// root's file, and its own lock file and checkout are as they were.
#[test]
fn a_job_that_ends_for_a_roots_lock_file_leaves_its_own_lock_file_as_it_was() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (url, rev) = forge(&root);
    let lib = app_ahead_of_its_lock(&root.join("lib"), &url, &rev);
    let lib_lock = lib.join("Cargo.lock");
    let lib_before = std::fs::read(&lib_lock).unwrap();
    let job = app_with_an_old_lock(&root.join("job"), &url, &rev);
    let lock = job.join("Cargo.lock");
    let before = std::fs::read(&lock).unwrap();
    let d = Daemon::start_with(&["--same-path-root".as_ref(), root.as_os_str()]);
    let ssh = forced_ssh_with(
        &root,
        &d,
        "",
        &format!("--same-path-root {}", root.display()),
    );
    let here_home = root.join("cargo-here");
    let env = [SAME_PATH[0], here_env(&here_home)[0]];
    let argv = [env!("CARGO"), "check"];
    let call = [&["--root", "../../lib/app"][..], &argv].concat();
    let out = remote_call_env(&d, &ssh, &job, &call, &env);
    let err = String::from_utf8_lossy(&out.stderr);
    refused_for(&out, &lib_lock);
    assert_eq!(
        std::fs::read(&lock).unwrap(),
        before,
        "the job's own lock file was written: {err}"
    );
    assert_eq!(changed(&job), "", "the job's tree changed: {err}");
    assert_eq!(std::fs::read(&lib_lock).unwrap(), lib_before, "{err}");
    assert_eq!(changed(&lib), "", "the root changed: {err}");
    assert_eq!(sent(&root), "", "something was sent: {err}");
    assert_eq!(d.logged(&argv), 0, "the job ran: {err}");
}

/// A wrapper's job (`task`, `make`, a script) on an out-of-date lock file
/// of its own tree does not run and the file stays as it is: the wrapper's
/// own `--locked` check is not answered for it by a lock file the client
/// rewrote first. Neither a lock file that lacks a git dependency of its
/// manifest nor one that names its git sources and is behind its manifest
/// is written. A caller's job runs nowhere: not on this machine's daemon
/// with `SLOT_REMOTE_FALLBACK=local`, and not with `SLOT_SPILLED` of a
/// caller's environment. The client of a job a daemon handed to a node runs
/// nothing either, and ends with the exit on which that daemon queues the
/// job on its own machine again ([`sent_back_for`]): its caller named no
/// node, and the job runs there as it would without one.
#[test]
fn a_wrappers_job_on_an_out_of_date_lock_file_of_its_tree_runs_nowhere() {
    type Fixture = fn(&Path, &str, &str) -> PathBuf;
    let fixtures: [(&str, Fixture); 2] = [
        ("lacks-the-dependency", app_with_an_old_lock),
        ("behind-its-manifest", app_ahead_of_its_lock),
    ];
    let t = tempfile::tempdir().unwrap();
    for (name, fixture) in fixtures {
        let root = t.path().canonicalize().unwrap().join(name);
        std::fs::create_dir_all(&root).unwrap();
        let (url, rev) = forge(&root);
        let repo = fixture(&root, &url, &rev);
        let lock = repo.join("Cargo.lock");
        let before = std::fs::read(&lock).unwrap();
        let here_home = root.join("cargo-here");
        let n = node(&root, |_| String::new());
        let phases = root.join("phases.json");
        let home = here_env(&here_home)[0];
        let contexts: [(&str, Vec<(&str, &str)>); 4] = [
            ("plain", vec![home]),
            ("fallback", vec![home, FALLBACK[0]]),
            (
                "handed",
                vec![
                    home,
                    ("SLOT_SPILLED", "1"),
                    ("SLOT_PHASES_FILE", phases.to_str().unwrap()),
                ],
            ),
            (
                "caller-says-spilled",
                vec![home, ("SLOT_SPILLED", "1"), ("SLOT_PHASES_FILE", "")],
            ),
        ];
        // The wrapper's own check of the lock file.
        let argv = [
            "sh",
            "-c",
            "exec \"$0\" metadata --locked --format-version 1",
            env!("CARGO"),
        ];
        for (context, env) in &contexts {
            let out = remote_call_env(&n.d, &n.ssh, &repo, &argv, env);
            let err = String::from_utf8_lossy(&out.stderr);
            eprintln!("{name}, {context}: {err}");
            if *context == "handed" {
                sent_back_for(&out, &lock, "node");
            } else {
                refused_for(&out, &lock);
            }
            assert_eq!(
                std::fs::read(&lock).unwrap(),
                before,
                "{name}, {context}: the lock file was written: {err}"
            );
            assert_eq!(changed(&repo), "", "{name}, {context}: {err}");
            assert_eq!(sent(&root), "", "{name}, {context}: sent: {err}");
            assert_eq!(n.d.logged(&argv), 0, "{name}, {context}: ran: {err}");
        }
        // The client of a warm-up a daemon handed to the node (`slot run
        // --warm`, in the handed client's environment) does not send it
        // back: it ends as a caller's job does, and builds nowhere.
        let warm = [&["run", "--warm", "--"][..], &argv[..]].concat();
        let out = remote_call_env(&n.d, &n.ssh, &repo, &warm, &contexts[2].1);
        let err = String::from_utf8_lossy(&out.stderr);
        eprintln!("{name}, handed warm-up: {err}");
        refused_for(&out, &lock);
        assert_eq!(
            std::fs::read(&lock).unwrap(),
            before,
            "{name}, handed warm-up: the lock file was written: {err}"
        );
        assert_eq!(changed(&repo), "", "{name}, handed warm-up: {err}");
        assert_eq!(sent(&root), "", "{name}, handed warm-up: sent: {err}");
        assert_eq!(n.d.logged(&argv), 0, "{name}, handed warm-up: ran: {err}");
    }
}

/// rustup's home as the tests' own environment has it: a `cargo` on `PATH`
/// that is rustup's finds its toolchains there also for a caller with
/// another `HOME`.
fn rustup_home() -> PathBuf {
    std::env::var_os("RUSTUP_HOME").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".rustup"),
        PathBuf::from,
    )
}

/// The index of the first line of `lines` that `is` holds for.
fn at(lines: &[&str], is: impl Fn(&str) -> bool) -> Option<usize> {
    lines.iter().position(|line| is(line))
}

/// This machine's daemon (`hub`, state in `hd`) with one node, `node-a`,
/// that takes its queued jobs: a daemon of the test's own.
struct Handing {
    hub: node_view::Web,
    _node: node_view::Web,
    hd: PathBuf,
}

/// A [`Handing`] under `root`, once the node answered a poll. The node
/// answers the daemon's poll. Any other call is logged in `<root>/ssh.log`
/// and fails: none is expected.
fn handing(root: &Path) -> Handing {
    let (nd, hd) = (root.join("node"), root.join("hub"));
    std::fs::create_dir_all(&nd).unwrap();
    std::fs::create_dir_all(&hd).unwrap();
    let node = node_view::serve(&nd, "off");
    let ssh = root.join("node-ssh");
    script(
        &ssh,
        &format!(
            "shift\ncase \"$*\" in *\" state\") ;; *) echo \"$*\" >> {log}; exit 255 ;; esac\n\
             SSH_ORIGINAL_COMMAND=\"$*\" exec {SLOT} shell --socket {sock} --state-dir {state} --http {http}",
            log = root.join("ssh.log").display(),
            sock = nd.join("sock").display(),
            state = nd.join("state").display(),
            http = node.http,
        ),
    );
    let cluster = root.join("cluster.toml");
    std::fs::write(
        &cluster,
        format!(
            "[remote.node-a]\nssh = \"{} node-a\"\nslot_path = \"{SLOT}\"\ndeadline = \"2030-01-01T00:00:00Z\"\n",
            ssh.display()
        ),
    )
    .unwrap();
    let hub = node_view::serve(&hd, cluster.to_str().unwrap());
    let ready = || {
        node_view::get(&hub.http, "/api/nodes").is_some_and(|b| {
            serde_json::from_str::<Vec<serde_json::Value>>(&b).is_ok_and(|rows| {
                rows.iter()
                    .any(|r| r["node_id"] == "node-a" && r["state"] == "Ready")
            })
        })
    };
    assert!(node_view::until(ready), "the node did not answer a poll");
    Handing {
        hub,
        _node: node,
        hd,
    }
}

impl Handing {
    /// `slot ARGS…` in `repo` by a caller of this machine's daemon that
    /// names no node and holds no route.
    fn caller(&self, root: &Path, repo: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(SLOT);
        c.args(args)
            // The caller's home: the tree is not under its `.cache`, wherever
            // the tests' own directory lies, so the daemon may hand the job on.
            .env("HOME", root.join("home"))
            .env("RUSTUP_HOME", rustup_home())
            .env("CARGO_HOME", root.join("cargo-here"))
            .env("SLOT_SOCKET", self.hd.join("sock"))
            .env("XDG_CONFIG_HOME", self.hd.join("config"))
            .env("SLOT_CLUSTER_FILE", "off")
            .env("SLOT_REMOTE_SAME_PATH_ROOT", root)
            .env("SLOT_SYNC_STALL", "2s")
            .env("SLOT_SYNC_LIMIT", "30s")
            .env("SLOT_NODE_WAIT", "0")
            .env_remove("CARGO_NET_OFFLINE")
            .env_remove("SLOT_JOB")
            .env_remove("SLOT_HOST")
            .env_remove("SLOT_NODE")
            .env_remove("SLOT_PLACED")
            .env_remove("SLOT_LOCAL_REASON")
            .env_remove("SLOT_SPILLED")
            .env_remove("SLOT_PHASES_FILE")
            .env_remove("SLOT_REMOTE_FALLBACK")
            .current_dir(repo)
            .stdin(std::process::Stdio::null());
        c
    }

    /// The records of the jobs this machine's daemon ended.
    fn jobs(&self) -> String {
        std::fs::read_to_string(self.hd.join("state/jobs.jsonl")).unwrap_or_default()
    }
}

/// A warm-up this machine's daemon handed to a node builds nowhere when a
/// lock file is out of date. A warm-up exists to warm the node's cache; on
/// this machine it would only add load, so it does not come back to this
/// machine's queue as a caller's job does. Its client on the node ends with
/// the line of the lock file and exit 2, the daemon ends the job with that
/// exit on the node's name, and the command ran on neither machine. The
/// lock file stays as it is.
#[test]
fn a_handed_warm_up_on_an_out_of_date_lock_file_builds_nowhere() {
    warm_up_builds_nowhere("warmed-nowhere", |built| {
        let command = format!("echo built > {}", built.display());
        vec!["sh".into(), "-c".into(), command]
    });
}

/// A warm-up whose own command is a cargo command without `--locked`, as
/// `warm = "cargo build"` names one, leaves the lock file as it is too. A
/// caller's cargo command may update it; nobody typed this one.
#[test]
fn a_handed_warm_up_by_a_cargo_command_leaves_an_out_of_date_lock_file() {
    warm_up_builds_nowhere("warmed-target", |built| {
        let dir = built.display().to_string();
        vec!["cargo".into(), "build".into(), "--target-dir".into(), dir]
    });
}

/// Hands a node the warm-up that `command` makes for a path named `word`,
/// which it would create, for a checkout whose lock file is out of date,
/// and holds it to have built nowhere and written nothing.
fn warm_up_builds_nowhere(word: &str, command: impl Fn(&Path) -> Vec<String>) {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (url, rev) = forge(&root);
    let repo = app_ahead_of_its_lock(&root, &url, &rev);
    let lock = repo.join("Cargo.lock");
    let before = std::fs::read(&lock).unwrap();
    let h = handing(&root);
    // A daemon warms only a repository that built on its machine lately:
    // one job that stays there by `--here`.
    let out = h
        .caller(&root, &repo, &["--here", "sh", "-c", "echo built >&2"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");

    let built = root.join(word);
    let command = command(&built);
    let mut args = vec!["run", "--warm", "--"];
    args.extend(command.iter().map(String::as_str));
    let out = h.caller(&root, &repo, &args).output().unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(said.contains("queued at low"), "{said}");
    let ended = || h.jobs().lines().any(|l| l.contains(word));
    assert!(
        node_view::until(ended),
        "no record of the warm-up: {}",
        h.jobs()
    );
    let jobs = h.jobs();
    let line = jobs.lines().find(|l| l.contains(word)).unwrap();
    let record: serde_json::Value = serde_json::from_str(line).unwrap();
    assert_eq!(record["exit"], 2, "{record}");
    assert_eq!(record["node"], "node-a", "{record}");
    assert_ne!(record["local_reason"], "sent back by a node", "{record}");
    assert!(!built.exists(), "the warm-up built: {record}");
    // The daemon sends the output as it came, in pieces of any length.
    let output: String = node_view::get(&h.hub.http, &format!("/api/jobs/{}/output", record["id"]))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| v["b"].as_str().map(String::from))
        .collect();
    assert!(
        output.contains("is out of date against its manifest")
            && output.contains("the job did not run"),
        "the job's output holds the line of the lock file: {output}"
    );
    assert!(!output.contains("queued here again"), "{output}");
    assert_eq!(std::fs::read(&lock).unwrap(), before, "{record}");
    assert_eq!(changed(&repo), "", "{record}");
    assert_eq!(sent(&root), "", "a call reached the node: {record}");
}

/// A job whose caller named no node, handed to a node by this machine's
/// daemon, comes back for an out-of-date lock file and runs here. The job's
/// own client ends with the exit of a remote start that failed; the daemon
/// queues the job again and says why it then runs on this machine. The lock
/// file stays as it is and nothing reaches the node. The job is a wrapper's
/// that never reads the lock file: here it runs as it would without a node.
#[test]
fn a_handed_job_on_an_out_of_date_lock_file_is_queued_here_again_and_runs() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (url, rev) = forge(&root);
    let repo = app_ahead_of_its_lock(&root, &url, &rev);
    let lock = repo.join("Cargo.lock");
    let before = std::fs::read(&lock).unwrap();
    let h = handing(&root);
    let hd = &h.hd;
    let word = "ran-here";
    let out = h
        .caller(&root, &repo, &["sh", "-c", &format!("echo {word} >&2")])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    let stale = stale_line(&err, &lock);
    assert!(
        stale.ends_with("; the tree is not synced to node-a"),
        "{err}"
    );
    let lines: Vec<&str> = err.lines().collect();
    let order = [
        at(&lines, |l| l == stale),
        at(&lines, |l| {
            l.starts_with("slot: node node-a did not run job ")
                && l.ends_with(" (exit 3); queued here again")
        }),
        at(&lines, |l| {
            l.starts_with("slot: job ") && l.ends_with(" runs on this machine: sent back by a node")
        }),
        at(&lines, |l| l == word),
    ];
    assert!(
        order.iter().all(Option::is_some) && order.is_sorted(),
        "the line of the lock file, the daemon's two lines, then the command's output \
         ({order:?}): {err}"
    );
    assert_eq!(std::fs::read(&lock).unwrap(), before, "{err}");
    assert_eq!(changed(&repo), "", "{err}");
    assert_eq!(sent(&root), "", "a call reached the node: {err}");
    let jobs = std::fs::read_to_string(hd.join("state/jobs.jsonl")).unwrap_or_default();
    let Some(line) = jobs.lines().find(|l| l.contains(word)) else {
        panic!("no record of the job: {jobs}");
    };
    let record: serde_json::Value = serde_json::from_str(line).unwrap();
    assert_eq!(record["local_reason"], "sent back by a node", "{record}");
    assert_eq!(record["node"], "local", "{record}");
    assert_eq!(record["exit"], 0, "{record}");
}

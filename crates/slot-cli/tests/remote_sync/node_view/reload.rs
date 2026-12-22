//! `systemctl --user reload slot` on this machine's daemon while a job its
//! client sent to a build node itself (`SLOT_HOST`) runs there: the daemon
//! shows that job and does not run it (`server/track.rs`). The new process
//! keeps the job's row with its id and its client's connection, the row
//! ends with the job's exit code, and the next reload keeps the ended row
//! (the job log holds none of it). The node is a daemon of the test's own
//! reached through a fake `ssh`; this machine's daemon has no cluster file,
//! so the client's row is its only row of the job.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use super::super::{SLOT, script};
use super::{Web, exited, get, serve, serve_with, until};

/// Writes `release` in the job's tree when dropped: a job of a failed test
/// ends instead of waiting for its bound.
struct Release(PathBuf);

impl Drop for Release {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, []);
    }
}

/// The job: makes `started` in its tree, waits for `release` there (at most
/// 60 s), then exits 7.
const JOB: &str = "touch started; i=0; \
                   while [ ! -e release ] && [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done; \
                   exit 7";

/// The job of command `argv` in the list `which` (`active` or `done`) of
/// `GET /api/state` of the daemon at `http`.
fn listed(http: &str, which: &str, argv: &[&str]) -> Vec<serde_json::Value> {
    let Some(body) = get(http, "/api/state") else {
        return Vec::new();
    };
    let st: serde_json::Value = serde_json::from_str(&body).unwrap();
    st[which]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|j| j["argv"] == serde_json::json!(argv))
        .collect()
}

/// The daemon's stderr.
fn log(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default()
}

/// A direct remote-mode client of `node` running `argv` in `tree`, shown on
/// the daemon in `hd`.
fn direct_client(root: &Path, hd: &Path, ssh: &Path, tree: &Path, argv: &[&str]) -> Child {
    Command::new(SLOT)
        .args(argv)
        .env_remove("SLOT_JOB")
        .env_remove("SLOT_NODE")
        .env_remove("SLOT_PLACED")
        .env_remove("SLOT_SPILLED")
        .env_remove("SLOT_PHASES_FILE")
        .env_remove("SLOT_NODE_WAIT")
        .env_remove("SLOT_SHIM_PID")
        .env_remove("CARGO_TARGET_DIR")
        .env("SLOT_SOCKET", hd.join("sock"))
        .env("SLOT_HOST", "node")
        .env("SLOT_SSH", ssh)
        .env("SLOT_REMOTE", SLOT)
        .env("SLOT_REMOTE_SAME_PATH", "1")
        .env("SLOT_REMOTE_SAME_PATH_ROOT", root)
        .env("SLOT_RETURN_SYNC", "0")
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("SLOT_CLUSTER_FILE", "off")
        .env("SLOT_UPLOAD_SLOTS", "0")
        .env("SLOT_UPLOAD_BWLIMIT", "0")
        .current_dir(tree)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn hup(w: &Web) {
    let ok = Command::new("kill")
        .args(["-HUP", &w.child.id().to_string()])
        .status()
        .unwrap()
        .success();
    assert!(ok, "kill -HUP {}", w.child.id());
}

#[test]
fn a_reload_keeps_a_direct_remote_job_that_runs_until_it_ends() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (nd, hd) = (root.join("node"), root.join("hub"));
    std::fs::create_dir_all(&nd).unwrap();
    std::fs::create_dir_all(&hd).unwrap();
    let node = serve_with(
        &nd,
        "off",
        &["--same-path-root", root.to_str().unwrap()],
        None,
    );
    let ssh = root.join("ssh");
    script(
        &ssh,
        &format!(
            "shift\nSSH_ORIGINAL_COMMAND=\"$*\" exec {SLOT} shell --socket {sock} --state-dir {state} --http {http} --same-path-root {root}",
            sock = nd.join("sock").display(),
            state = nd.join("state").display(),
            http = node.http,
            root = root.display(),
        ),
    );
    let hub = serve(&hd, "off");
    let tree = root.join("trees/a");
    std::fs::create_dir_all(&tree).unwrap();
    let _release = Release(tree.join("release"));
    let argv = ["sh", "-c", JOB];
    let mut c = direct_client(&root, &hd, &ssh, &tree, &argv);

    let running = || {
        listed(&hub.http, "active", &argv)
            .into_iter()
            .find(|j| j["state"] == "running")
    };
    assert!(
        until(|| tree.join("started").exists() && running().is_some()),
        "the job does not run on the node, shown here: {:?}\n{}",
        listed(&hub.http, "active", &argv),
        log(&hd)
    );
    let before = running().unwrap();
    let id = before["id"].as_i64().unwrap();
    assert_eq!(before["direct"], true, "{before}");

    hup(&hub);
    assert!(
        until(|| log(&hd).contains("took over")),
        "no handover:\n{}",
        log(&hd)
    );
    // The new process serves its web view a moment after it took over.
    let kept = || {
        listed(&hub.http, "active", &argv)
            .iter()
            .any(|j| j["id"] == id && j["state"] == "running")
    };
    assert!(
        until(kept),
        "job {id} is not running in the new process's list: {:?}\n{}",
        listed(&hub.http, "active", &argv),
        log(&hd)
    );
    assert!(
        log(&hd).contains(&format!("1 remote job(s) shown here ({id})"))
            && log(&hd).contains("1 remote job(s) shown here\n"),
        "the handover names the job and the new process took it:\n{}",
        log(&hd)
    );

    std::fs::write(tree.join("release"), []).unwrap();
    assert!(exited(&mut c), "the client did not end");
    let out = c.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(7), "{err}");
    // Its output is a pipe: the id the node's list shows is named once.
    assert_eq!(err.matches("slot: job 1 of node runs there").count(), 1);
    let ended = || {
        listed(&hub.http, "done", &argv)
            .into_iter()
            .find(|j| j["id"] == id)
    };
    assert!(
        until(|| ended().is_some()),
        "job {id} has no record among the ended jobs; active: {:?}\n{}",
        listed(&hub.http, "active", &argv),
        log(&hd)
    );
    let j = ended().unwrap();
    assert_eq!(j["state"], "failed", "{j}");
    assert_eq!(j["exit"], 7, "{j}");
    assert!(
        listed(&hub.http, "active", &argv).is_empty(),
        "{:?}",
        listed(&hub.http, "active", &argv)
    );
    assert_eq!(
        listed(&hub.http, "done", &argv).len(),
        1,
        "one record of the job: {:?}",
        listed(&hub.http, "done", &argv)
    );

    // The job log holds no row of a job this daemon only showed: the next
    // reload passes the ended row on too.
    hup(&hub);
    assert!(
        until(|| log(&hd).matches("took over").count() >= 2),
        "no second handover:\n{}",
        log(&hd)
    );
    assert!(
        until(|| ended().is_some_and(|j| j["exit"] == 7)),
        "job {id} lost its record at the second reload: {:?}\n{}",
        listed(&hub.http, "done", &argv),
        log(&hd)
    );
    assert!(!log(&hd).contains("not followed"), "{}", log(&hd));
}

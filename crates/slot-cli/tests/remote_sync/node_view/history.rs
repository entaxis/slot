//! `slot history reset` on a build node: the call goes over the node's ssh
//! line to its forced command, whose `history-reset` step has the node's
//! daemon drop the peak memory samples. The reset is a line of the node's
//! job log and holds across a restart of its daemon. The node is a daemon
//! of the test's own reached through a fake `ssh`; no endpoint daemon is
//! needed.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use super::super::{SLOT, script};
use super::{get, serve};

/// Bytes of the 59.2 GB a `task gate` of cir was expected to need.
const STALE: u64 = 59_200_000_000;

/// A job-log line of an ended run of `argv` in repository `repo` with peak
/// memory `peak`.
fn run_line(id: i64, repo: &str, argv: &[&str], peak: u64) -> String {
    serde_json::json!({
        "id": id, "argv": argv, "cwd": "/w", "repo": repo, "toolchain": "other",
        "remote": false, "tokens": 1, "state": "ok", "enqueued_ms": 1_000,
        "started_ms": 2_000, "ended_ms": 3_000, "exit": 0, "cpu_s": 1.0,
        "compile_server_cpu_s": 0.0, "peak_rss": peak, "node": "local",
    })
    .to_string()
}

/// `slot history reset ARGS` with the cluster file `cluster`, no node in
/// the environment and a local web address nothing answers on.
fn reset(cluster: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut c = Command::new(SLOT);
    c.args(["history", "reset"])
        .args(args)
        .env("SLOT_CLUSTER_FILE", cluster)
        .env("SLOT_HTTP", "127.0.0.1:9")
        .env_remove("SLOT_NODE")
        .env_remove("SLOT_JOB")
        .env_remove("SLOT_HOST")
        .env("CLAUDE_CODE_SESSION_ID", "sess-reset")
        .stdin(Stdio::null());
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().unwrap()
}

fn text(o: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

/// The `history_resets` of the node daemon's `GET /api/state`.
fn resets(http: &str) -> Vec<serde_json::Value> {
    let st: serde_json::Value = serde_json::from_str(&get(http, "/api/state").unwrap()).unwrap();
    st["history_resets"].as_array().cloned().unwrap_or_default()
}

#[test]
fn a_reset_reaches_a_nodes_daemon_and_holds_across_its_restart() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let nd = root.join("node");
    std::fs::create_dir_all(nd.join("state")).unwrap();
    let mut log = Vec::new();
    for i in 0..20 {
        log.push(run_line(2 * i + 1, "cir", &["task", "gate"], STALE));
        log.push(run_line(2 * i + 2, "cir", &["task", "test"], 2_000_000_000));
    }
    std::fs::write(nd.join("state/jobs.jsonl"), log.join("\n") + "\n").unwrap();
    let node = serve(&nd, "off");

    // The node daemon's web address is read from a file at each call: a
    // restart serves on another port, and the script is written once.
    let http_file = root.join("node-http");
    std::fs::write(&http_file, &node.http).unwrap();
    let ssh = root.join("ssh");
    let seen = root.join("ssh-lines");
    script(
        &ssh,
        &format!(
            "shift\necho \"$*\" >> {seen}\nSSH_ORIGINAL_COMMAND=\"$*\" exec {SLOT} shell --socket {sock} --state-dir {state} --http \"$(cat {http_file})\"",
            seen = seen.display(),
            sock = nd.join("sock").display(),
            state = nd.join("state").display(),
            http_file = http_file.display(),
        ),
    );
    // Read by `/bin/sh`, never executed by its path: a fork of another test
    // may hold the freshly written script open (ETXTBSY, #203).
    let cluster = root.join("cluster.toml");
    std::fs::write(
        &cluster,
        format!(
            "[remote.node-a]\nssh = \"/bin/sh {} node-a\"\nslot_path = \"{SLOT}\"\n",
            ssh.display()
        ),
    )
    .unwrap();

    // One command, the node named with --node.
    let o = reset(
        &cluster,
        &["--repo", "cir", "--node", "node-a", "--", "task", "gate"],
        &[],
    );
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{out}{err}");
    assert!(
        out.starts_with("node node-a")
            && out.contains("history reset of `task gate` in cir: 20 peak samples dropped"),
        "{out}"
    );
    assert!(
        std::fs::read_to_string(&seen)
            .unwrap()
            .contains(" history-reset '{\"repo\":\"cir\""),
        "the call went over the node's ssh line"
    );
    let line = std::fs::read_to_string(nd.join("state/jobs.jsonl"))
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .to_string();
    let rec: serde_json::Value = serde_json::from_str(&line).unwrap();
    let r = &rec["history_reset"];
    assert_eq!(
        (&r["repo"], &r["argv"], &r["samples"], &r["session"]),
        (
            &serde_json::json!("cir"),
            &serde_json::json!(["task", "gate"]),
            &serde_json::json!(20),
            &serde_json::json!("sess-reset")
        ),
        "the node's job log keeps who reset what: {line}"
    );
    assert!(
        r["client"].as_str().is_some_and(|c| c.contains(':')),
        "{line}"
    );
    assert!(r["at_ms"].as_i64().is_some_and(|t| t > 0), "{line}");

    // The whole repository, the node named by SLOT_NODE.
    let o = reset(&cluster, &["--repo", "cir"], &[("SLOT_NODE", "node-a")]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{out}{err}");
    assert!(
        out.contains("history reset of every command of cir: 20 peak samples of 1 command dropped"),
        "only `task test` was left: {out}"
    );
    let shown = resets(&node.http);
    assert_eq!(shown.len(), 2, "{shown:?}");
    assert!(shown[1]["argv"].is_null(), "{shown:?}");

    // A restart replays the log: the resets are shown and their samples
    // stay dropped, so a reset now finds nothing.
    drop(node);
    let node = serve(&nd, "off");
    assert_eq!(resets(&node.http).len(), 2, "after the restart");
    std::fs::write(&http_file, &node.http).unwrap();
    let o = reset(
        &cluster,
        &["--repo", "cir", "--node", "node-a", "--", "task", "gate"],
        &[],
    );
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{out}{err}");
    assert!(out.contains("nothing dropped"), "{out}");

    // `--node local` is this host's daemon, at its web address.
    let o = reset(
        &cluster,
        &["--repo", "cir", "--node", "local", "--", "task", "test"],
        &[("SLOT_HTTP", node.http.as_str()), ("SLOT_NODE", "node-a")],
    );
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{out}{err}");
    assert!(
        !out.starts_with("node ") && out.contains("`task test` in cir: no peak samples kept"),
        "{out}"
    );
    assert_eq!(resets(&node.http).len(), 4);

    // A node the file does not name is refused before anything is sent.
    let o = reset(&cluster, &["--repo", "cir", "--node", "node-b"], &[]);
    let (out, err) = text(&o);
    assert_ne!(o.status.code(), Some(0), "{out}");
    assert!(err.contains("no node node-b"), "{err}");
}

//! Placement over two nodes that both take one repository: a new job goes
//! to the node with room, a job queued on a node without room moves to one
//! with room before it starts, and a job its caller pinned to a node stays
//! there. Two node daemons and an endpoint of the test's own, each node
//! reached through a fake `ssh`; the trees keep their paths on the nodes.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::super::{SLOT, git, script};
use super::{ROUND, Web, get, rows, serve, serve_with, until, within};

/// The endpoint, its two nodes and what a client needs to reach them.
struct Pair {
    hub: Web,
    a: Web,
    b: Web,
    root: PathBuf,
    hd: PathBuf,
    ssh_a: PathBuf,
    ssh_b: PathBuf,
    cluster: PathBuf,
}

/// A node daemon in `root/<name>` with one slot, reached by the fake ssh
/// `root/ssh-<name>`.
fn node(root: &Path, name: &str) -> (Web, PathBuf) {
    let nd = root.join(name);
    std::fs::create_dir_all(&nd).unwrap();
    let web = serve_with(
        &nd,
        "off",
        &["--same-path-root", root.to_str().unwrap()],
        None,
    );
    let ssh = root.join(format!("ssh-{name}"));
    script(
        &ssh,
        &format!(
            "shift\nSSH_ORIGINAL_COMMAND=\"$*\" exec {SLOT} shell --socket {sock} --state-dir {state} --http {http} --same-path-root {root}",
            sock = nd.join("sock").display(),
            state = nd.join("state").display(),
            http = web.http,
            root = root.display(),
        ),
    );
    (web, ssh)
}

/// Two nodes, `node-a` and `node-b`, whose entries both list the
/// repository `r`, and an endpoint polling both.
fn pair(root: &Path) -> Pair {
    let (a, ssh_a) = node(root, "node-a");
    let (b, ssh_b) = node(root, "node-b");
    let hd = root.join("hub");
    std::fs::create_dir_all(&hd).unwrap();
    let cluster = root.join("cluster.toml");
    let entry = |name: &str, ssh: &Path| {
        format!(
            "[remote.{name}]\nssh = \"{} {name}\"\nslot_path = \"{SLOT}\"\n\
             deadline = \"2030-01-01T00:00:00Z\"\nrepositories = [\"r\"]\n",
            ssh.display()
        )
    };
    std::fs::write(&cluster, entry("node-a", &ssh_a) + &entry("node-b", &ssh_b)).unwrap();
    let hub = serve(&hd, cluster.to_str().unwrap());
    let p = Pair {
        hub,
        a,
        b,
        root: root.to_path_buf(),
        hd,
        ssh_a,
        ssh_b,
        cluster,
    };
    assert!(
        until(
            || node_row(&p, "node-a").is_some_and(|r| r["state"] == "Ready")
                && node_row(&p, "node-b").is_some_and(|r| r["state"] == "Ready")
        ),
        "the nodes did not answer a poll: {:?}",
        get(&p.hub.http, "/api/nodes")
    );
    p
}

/// The endpoint's row of node `name`.
fn node_row(p: &Pair, name: &str) -> Option<serde_json::Value> {
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(&get(&p.hub.http, "/api/nodes")?).ok()?;
    rows.into_iter().find(|r| r["node_id"] == name)
}

/// The repository `r` at `root/r` and a linked worktree of it at
/// `root/r-wt`: two trees of one repository.
fn trees(root: &Path) -> (PathBuf, PathBuf) {
    let r = root.join("r");
    std::fs::create_dir_all(&r).unwrap();
    git(&r, &["init", "-q"]);
    std::fs::write(r.join("file"), "x").unwrap();
    git(&r, &["add", "."]);
    git(&r, &["commit", "-qm", "x"]);
    let wt = root.join("r-wt");
    git(
        &r,
        &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
    );
    (r, wt)
}

/// Holds every job of the node at `http`: they wait for disk.
fn hold(http: &str) {
    let out = Command::new(SLOT)
        .args(["min-free-disk", "100000", "--http", http])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// `slot nodes route TREE` against the endpoint, as the host's wrapper runs
/// it: the assignments it prints.
fn route(p: &Pair, tree: &Path) -> Vec<(String, String)> {
    let out = Command::new(SLOT)
        .args(["nodes", "route"])
        .arg(tree)
        .env("SLOT_CLUSTER_FILE", &p.cluster)
        .env("SLOT_SOCKET", p.hd.join("sock"))
        .env("SLOT_HTTP", &p.hub.http)
        .env_remove("SLOT_NODE")
        .env_remove("SLOT_PLACED")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.starts_with("export "))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.trim_matches('\'').to_string()))
        .collect()
}

fn value<'a>(env: &'a [(String, String)], key: &str) -> &'a str {
    env.iter()
        .find(|(k, _)| k == key)
        .map_or("", |(_, v)| v.as_str())
}

/// `slot ARGV` in `tree`, a client of the endpoint, with `env`.
fn client(p: &Pair, tree: &Path, argv: &[&str], env: &[(String, String)]) -> Child {
    Command::new(SLOT)
        .args(argv)
        .env_remove("SLOT_JOB")
        .env_remove("SLOT_HOST")
        .env_remove("SLOT_NODE")
        .env_remove("SLOT_PLACED")
        .env_remove("SLOT_SPILLED")
        .env_remove("SLOT_PHASES_FILE")
        .env_remove("SLOT_NODE_WAIT")
        .env_remove("SLOT_SHIM_PID")
        .env_remove("SLOT_RETURN_SYNC")
        .env_remove("CARGO_TARGET_DIR")
        .env("SLOT_SOCKET", p.hd.join("sock"))
        .env("SLOT_REMOTE_SAME_PATH", "1")
        .env("SLOT_REMOTE_SAME_PATH_ROOT", &p.root)
        .env("XDG_CONFIG_HOME", p.root.join("config"))
        .env("SLOT_CLUSTER_FILE", "off")
        .env("SLOT_UPLOAD_SLOTS", "0")
        .env("SLOT_UPLOAD_BWLIMIT", "0")
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .current_dir(tree)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// The environment of a client its caller pinned to node `name`: its
/// `SLOT_HOST`, no route.
fn pinned(p: &Pair, name: &str) -> Vec<(String, String)> {
    let ssh = if name == "node-a" { &p.ssh_a } else { &p.ssh_b };
    vec![
        ("SLOT_HOST".into(), name.into()),
        ("SLOT_SSH".into(), ssh.to_string_lossy().into_owned()),
        ("SLOT_REMOTE".into(), SLOT.into()),
    ]
}

/// Whether the daemon at `http` ran a job of `argv` that ended well.
fn ran(http: &str, argv: &[&str]) -> bool {
    get(http, "/api/state").is_some_and(|b| {
        let st: serde_json::Value = serde_json::from_str(&b).unwrap();
        st["done"].as_array().is_some_and(|d| {
            d.iter()
                .any(|j| j["argv"] == serde_json::json!(argv) && j["state"] == "ok")
        })
    })
}

/// The exit code of `c` once it ended within `d`; `None` while it runs.
fn ended_within(c: &mut Child, d: Duration) -> Option<i32> {
    let deadline = Instant::now() + d;
    loop {
        if let Some(st) = c.try_wait().unwrap() {
            return st.code();
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Node A holds its queue (a job waits there) and node B is idle: a new job
/// of the repository both take starts on B. A job its caller pinned to A
/// stays on A, and the endpoint says why it waits while B has room.
#[test]
fn a_new_job_of_a_repository_two_nodes_take_starts_on_the_one_with_room() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (r, wt) = trees(&root);
    let p = pair(&root);
    hold(&p.a.http);
    let held = ["sh", "-c", "exec sleep 30", "pinned"];
    let mut blocker = client(&p, &r, &held, &pinned(&p, "node-a"));
    assert!(
        until(|| node_row(&p, "node-a").is_some_and(|r| r["queued_jobs"] == 1)),
        "node-a shows no queued job: {:?}",
        node_row(&p, "node-a")
    );

    let env = route(&p, &wt);
    assert_eq!(value(&env, "SLOT_NODE"), "node-b", "{env:?}");
    assert_eq!(value(&env, "SLOT_PLACED"), "node-b", "{env:?}");
    let argv = ["sh", "-c", "true", "new"];
    let mut c = client(&p, &wt, &argv, &env);
    assert_eq!(ended_within(&mut c, Duration::from_secs(20)), Some(0));
    assert!(ran(&p.b.http, &argv), "the new job did not run on node-b");
    assert!(!ran(&p.a.http, &argv), "the new job ran on node-a");

    // The pinned job keeps its node, and the endpoint says why.
    let why = || {
        rows(&p.hub.http, &held)
            .iter()
            .find(|j| !j["from_node"].as_bool().unwrap_or(false))
            .and_then(|j| j["wait_reason"].as_str().map(str::to_string))
            .unwrap_or_default()
    };
    assert!(
        within(ROUND, || why().contains("pinned")
            && why().contains("node-b")),
        "the pinned job's row: {:?}",
        rows(&p.hub.http, &held)
    );
    assert!(
        rows(&p.a.http, &held)
            .iter()
            .any(|j| j["state"] == "queued"),
        "the pinned job left node-a"
    );
    blocker.kill().unwrap();
    blocker.wait().unwrap();
}

/// A job routed to node A queues there while A holds its queue; once node
/// B has room, the job leaves A and runs on B within one round of the
/// endpoint's poll, and never ran on A.
#[test]
fn a_job_queued_on_a_node_without_room_moves_to_one_with_room_within_a_round() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (r, wt) = trees(&root);
    let p = pair(&root);
    hold(&p.a.http);
    // Node B's one slot is taken until the file `stop` exists.
    let stop = root.join("stop");
    let busy = [
        "sh",
        "-c",
        &format!("while [ ! -e {} ]; do sleep 0.1; done", stop.display()),
    ]
    .map(str::to_string);
    let busy: Vec<&str> = busy.iter().map(String::as_str).collect();
    let mut blocker = client(&p, &r, &busy, &pinned(&p, "node-b"));
    assert!(
        until(|| node_row(&p, "node-b").is_some_and(|r| r["slots_in_use"] == 1)),
        "node-b is not busy: {:?}",
        node_row(&p, "node-b")
    );

    let env = route(&p, &wt);
    assert_eq!(value(&env, "SLOT_NODE"), "node-a", "{env:?}");
    let argv = ["sh", "-c", "true", "moving"];
    let mut c = client(&p, &wt, &argv, &env);
    assert!(
        until(|| rows(&p.a.http, &argv)
            .iter()
            .any(|j| j["state"] == "queued")),
        "the job does not wait on node-a"
    );

    std::fs::write(&stop, "").unwrap();
    assert_eq!(ended_within(&mut blocker, Duration::from_secs(20)), Some(0));
    let free = Instant::now();
    assert_eq!(
        ended_within(&mut c, ROUND + Duration::from_secs(4)),
        Some(0),
        "the job did not run within a round of node-b's room"
    );
    assert!(free.elapsed() <= ROUND + Duration::from_secs(4));
    assert!(ran(&p.b.http, &argv), "the job did not run on node-b");
    assert!(!ran(&p.a.http, &argv), "the job ran on node-a");
    assert!(
        rows(&p.a.http, &argv).is_empty(),
        "the job is still listed on node-a"
    );
}

/// The ended jobs of command `argv` in `GET /api/state` of the daemon at
/// `http`.
fn done(http: &str, argv: &[&str]) -> Vec<serde_json::Value> {
    let Some(body) = get(http, "/api/state") else {
        return Vec::new();
    };
    let st: serde_json::Value = serde_json::from_str(&body).unwrap();
    st["done"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|j| j["argv"] == serde_json::json!(argv))
        .collect()
}

/// A job the route placed on a node uses CPU there: this machine's record
/// of it (not the node's row the endpoint shows beside it) has the CPU
/// seconds the node measured, not 0.
#[test]
fn a_node_jobs_record_here_has_the_cpu_seconds_it_used_there() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (_, wt) = trees(&root);
    let p = pair(&root);
    let argv = [
        "sh",
        "-c",
        "i=0; while [ $i -lt 300000 ]; do i=$((i+1)); done",
        "burn",
    ];
    let env = route(&p, &wt);
    let node = if value(&env, "SLOT_NODE") == "node-a" {
        &p.a
    } else {
        &p.b
    };
    let mut c = client(&p, &wt, &argv, &env);
    assert_eq!(ended_within(&mut c, Duration::from_secs(40)), Some(0));
    let cpu = |j: &serde_json::Value| j["cpu_s"].as_f64().unwrap_or(0.0);
    let there = done(&node.http, &argv);
    assert!(
        there.iter().any(|j| cpu(j) > 0.0),
        "the node measured no CPU: {there:?}"
    );
    let here: Vec<_> = done(&p.hub.http, &argv)
        .into_iter()
        .filter(|j| !j["from_node"].as_bool().unwrap_or(false))
        .collect();
    assert_eq!(here.len(), 1, "{here:?}");
    assert!(cpu(&here[0]) > 0.0, "this machine's record: {:?}", here[0]);
}

/// The newest build of a tree is on node B. A new job of that tree goes to
/// B while both nodes have the same room (by free share alone, A, first by
/// name), and while B's one slot is taken and its wait is short it still
/// waits on B, does not move to A, and the endpoint's row says why.
#[test]
fn a_job_stays_on_the_node_that_holds_its_trees_newest_build() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (r, wt) = trees(&root);
    let p = pair(&root);
    let first = ["sh", "-c", "true", "first"];
    let mut c = client(&p, &wt, &first, &pinned(&p, "node-b"));
    assert_eq!(ended_within(&mut c, Duration::from_secs(20)), Some(0));
    assert!(
        until(|| done(&p.hub.http, &first)
            .iter()
            .any(|j| j["from_node"] == true && j["node"] == "node-b")),
        "the endpoint does not show node-b's record of the first job"
    );

    let env = route(&p, &wt);
    assert_eq!(value(&env, "SLOT_NODE"), "node-b", "{env:?}");
    assert!(
        value(&env, "SLOT_PLACED_WHY").contains("newest build"),
        "{env:?}"
    );

    // Node B's one slot is taken until the file `stop` exists.
    let stop = root.join("stop");
    let busy = [
        "sh",
        "-c",
        &format!("while [ ! -e {} ]; do sleep 0.1; done", stop.display()),
    ]
    .map(str::to_string);
    let busy: Vec<&str> = busy.iter().map(String::as_str).collect();
    let mut blocker = client(&p, &r, &busy, &pinned(&p, "node-b"));
    assert!(
        until(|| node_row(&p, "node-b").is_some_and(|r| r["slots_in_use"] == 1)),
        "node-b is not busy: {:?}",
        node_row(&p, "node-b")
    );
    let env = route(&p, &wt);
    assert_eq!(value(&env, "SLOT_NODE"), "node-b", "{env:?}");
    assert!(value(&env, "SLOT_PLACED_WHY").contains("node-a"), "{env:?}");
    let argv = ["sh", "-c", "true", "stays"];
    let mut c = client(&p, &wt, &argv, &env);
    assert!(
        until(|| rows(&p.b.http, &argv)
            .iter()
            .any(|j| j["state"] == "queued")),
        "the job does not wait on node-b"
    );
    let why = || {
        rows(&p.hub.http, &argv)
            .iter()
            .find(|j| !j["from_node"].as_bool().unwrap_or(false))
            .and_then(|j| j["wait_reason"].as_str().map(str::to_string))
            .unwrap_or_default()
    };
    assert!(
        within(ROUND, || why().contains("newest build")),
        "the job's row: {:?}",
        rows(&p.hub.http, &argv)
    );
    assert_eq!(
        ended_within(&mut c, Duration::from_secs(2)),
        None,
        "the job left node-b's queue"
    );
    std::fs::write(&stop, "").unwrap();
    assert_eq!(ended_within(&mut blocker, Duration::from_secs(20)), Some(0));
    assert_eq!(ended_within(&mut c, Duration::from_secs(20)), Some(0));
    assert!(ran(&p.b.http, &argv), "the job did not run on node-b");
    assert!(!ran(&p.a.http, &argv), "the job ran on node-a");
}

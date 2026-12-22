//! What an endpoint shows of a remote node, through the node's forced
//! command: the node's own counts and machine facts in its row, and the
//! output of a node's job read on request. Two daemons of the test's own,
//! the node reached through a fake `ssh`. No network but the loopback.

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::{SLOT, repository, script};

mod history;
mod placement;
mod reload;

/// A daemon with its web view on a free loopback port and the cluster
/// file `cluster`. Its stderr goes to `daemon.log` in its directory.
pub(super) struct Web {
    child: Child,
    pub(super) http: String,
}

impl Drop for Web {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().to_string()
}

pub(super) fn serve(dir: &Path, cluster: &str) -> Web {
    serve_with(dir, cluster, &[], None)
}

/// [`serve`] with `args` added, and `bin` first on its `PATH`.
fn serve_with(dir: &Path, cluster: &str, args: &[&str], bin: Option<&Path>) -> Web {
    let http = free_port();
    let mut cmd = Command::new(SLOT);
    if let Some(bin) = bin {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut dirs = vec![bin.to_path_buf()];
        dirs.extend(std::env::split_paths(&path));
        cmd.env("PATH", std::env::join_paths(dirs).unwrap());
    }
    let log = std::fs::File::create(dir.join("daemon.log")).unwrap();
    let child = cmd
        .env("SLOT_CLUSTER_FILE", cluster)
        .args(["serve", "--http", &http, "--tokens", "1"])
        .args(["--cpu-quota", "false", "--call-headroom", "0"])
        .args(["--sccache-watch", "false"])
        .args(["--min-free-disk", "0", "--min-free-memory", "0"])
        .args(args)
        .arg("--socket")
        .arg(dir.join("sock"))
        .arg("--state-dir")
        .arg(dir.join("state"))
        .env_remove("SLOT_JOB")
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .unwrap();
    let w = Web { child, http };
    assert!(
        until(|| get(&w.http, "/api/state").is_some()),
        "daemon did not start"
    );
    w
}

/// The body of `GET path`, read to its end; none for an answer that is not
/// 200.
pub(super) fn get(addr: &str, path: &str) -> Option<String> {
    let mut s = TcpStream::connect(addr).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(20))).ok()?;
    write!(s, "GET {path} HTTP/1.0\r\nHost: {addr}\r\n\r\n").ok()?;
    let mut raw = String::new();
    s.read_to_string(&mut raw).ok()?;
    let (head, body) = raw.split_once("\r\n\r\n")?;
    head.starts_with("HTTP/1.1 200")
        .then(|| body.to_string())
        .or_else(|| head.starts_with("HTTP/1.0 200").then(|| body.to_string()))
}

pub(super) fn until(pred: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[test]
fn an_endpoint_shows_a_nodes_counts_and_the_output_of_its_job() {
    let t = tempfile::tempdir().unwrap();
    let (nd, hd) = (t.path().join("node"), t.path().join("hub"));
    std::fs::create_dir_all(&nd).unwrap();
    std::fs::create_dir_all(&hd).unwrap();
    let node = serve(&nd, "off");
    let ran = Command::new(SLOT)
        .args(["sh", "-c", "echo hello-from-node; exit 127"])
        .env("SLOT_SOCKET", nd.join("sock"))
        .env_remove("SLOT_JOB")
        .env_remove("SLOT_NODE")
        .env_remove("SLOT_PLACED")
        .env_remove("SLOT_HOST")
        .current_dir(&nd)
        .output()
        .unwrap();
    assert_eq!(ran.status.code(), Some(127));

    let ssh = t.path().join("ssh");
    script(
        &ssh,
        &format!(
            "shift\nSSH_ORIGINAL_COMMAND=\"$*\" exec {SLOT} shell --socket {sock} --state-dir {state} --http {http}",
            sock = nd.join("sock").display(),
            state = nd.join("state").display(),
            http = node.http,
        ),
    );
    let cluster = t.path().join("cluster.toml");
    std::fs::write(
        &cluster,
        format!(
            "[remote.node-a]\nssh = \"{} node-a\"\nslot_path = \"{SLOT}\"\ndeadline = \"2030-01-01T00:00:00Z\"\n",
            ssh.display()
        ),
    )
    .unwrap();
    let hub = serve(&hd, cluster.to_str().unwrap());

    let row = || -> Option<serde_json::Value> {
        let rows: Vec<serde_json::Value> =
            serde_json::from_str(&get(&hub.http, "/api/nodes")?).ok()?;
        rows.into_iter()
            .find(|r| r["node_id"] == "node-a" && r["state"] == "Ready")
    };
    assert!(until(|| row().is_some()), "the node did not answer a poll");
    let r = row().unwrap();
    assert_eq!(r["ended_hour"]["infra"], 1, "the node's own count: {r}");
    assert!(r["booted_at"].is_string(), "the node's boot: {r}");
    assert!(
        r["host_cpu_milli"].is_number(),
        "the node's whole host: {r}"
    );

    let out = get(&hub.http, "/api/jobs/1/output?node=node-a").expect("output of the node's job");
    assert!(out.contains("hello-from-node"), "{out}");
    assert!(out.contains("event: end"), "{out}");
    assert!(get(&hub.http, "/api/jobs/1/output?node=node-b").is_none());

    // The record of a finished job is read by its id from the logs.
    for (id, holds, code) in [("1", "hello-from-node", 0), ("2", "", 1)] {
        let show = Command::new(SLOT)
            .args(["history", "show", id, "--state-dir"])
            .arg(hd.join("state"))
            .output()
            .unwrap();
        assert_eq!(show.status.code(), Some(code), "{show:?}");
        assert!(String::from_utf8_lossy(&show.stdout).contains(holds));
    }
}

/// `slot status` and `slot nodes route` name the slot version a node's
/// daemon runs: its own build, from the row it answers, never the version
/// of the slot the `state` step ran, the binary installed at `slot_path`.
/// On 2026-12-17 an upgrade replaced that binary and queued the daemon's
/// restart; the daemon ran the old release and no view said so. Here the
/// step's own version is rewritten to `0.0.0-installed`, as on such a node.
#[test]
fn status_and_route_name_the_slot_version_a_nodes_daemon_runs() {
    let t = tempfile::tempdir().unwrap();
    let (nd, hd) = (t.path().join("node"), t.path().join("hub"));
    std::fs::create_dir_all(&nd).unwrap();
    std::fs::create_dir_all(&hd).unwrap();
    let node = serve(&nd, "off");
    let ssh = t.path().join("ssh");
    script(
        &ssh,
        &format!(
            "shift\nSSH_ORIGINAL_COMMAND=\"$*\" {SLOT} shell --socket {sock} --state-dir {state} --http {http} \
             | sed 's/\"slot_version\":\"[^\"]*\"/\"slot_version\":\"0.0.0-installed\"/'",
            sock = nd.join("sock").display(),
            state = nd.join("state").display(),
            http = node.http,
        ),
    );
    let cluster = t.path().join("cluster.toml");
    std::fs::write(
        &cluster,
        format!(
            "default_node = \"node-a\"\n\n[remote.node-a]\nssh = \"{} node-a\"\nslot_path = \"{SLOT}\"\n\
             deadline = \"2030-01-01T00:00:00Z\"\n",
            ssh.display()
        ),
    )
    .unwrap();
    let hub = serve(&hd, cluster.to_str().unwrap());
    let ready = || {
        get(&hub.http, "/api/nodes").is_some_and(|b| {
            serde_json::from_str::<Vec<serde_json::Value>>(&b).is_ok_and(|rows| {
                rows.iter()
                    .any(|r| r["node_id"] == "node-a" && r["state"] == "Ready")
            })
        })
    };
    assert!(until(ready), "the node did not answer a poll");
    let version = Command::new(SLOT).arg("--version").output().unwrap();
    let version = String::from_utf8_lossy(&version.stdout);
    let version = version.trim().strip_prefix("slot ").unwrap();

    let status = Command::new(SLOT)
        .args(["status", "--http", &hub.http])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    let status = String::from_utf8_lossy(&status.stdout);
    assert!(
        status.contains(&format!("\ndaemon: slot {version}\n")),
        "this machine's daemon: {status}"
    );
    assert!(
        status.contains(&format!(
            "\nnode node-a: daemon slot {version}, Ready, 0 running, 0 queued\n"
        )),
        "the node's daemon: {status}"
    );
    assert!(!status.contains("0.0.0-installed"), "{status}");

    let route = Command::new(SLOT)
        .args(["nodes", "route"])
        .arg(t.path())
        .env("SLOT_CLUSTER_FILE", &cluster)
        .env("SLOT_SOCKET", hd.join("sock"))
        .env("SLOT_HTTP", &hub.http)
        .env_remove("SLOT_NODE")
        .env_remove("SLOT_PLACED")
        .output()
        .unwrap();
    assert!(route.status.success(), "{route:?}");
    let route = String::from_utf8_lossy(&route.stdout);
    assert!(route.contains("SLOT_NODE=node-a\n"), "{route}");
    assert!(
        route
            .lines()
            .any(|l| l == format!("SLOT_NODE_VERSION={version}")),
        "{route}"
    );
    assert!(!route.contains("0.0.0-installed"), "{route}");
}

/// A client of the node's daemon in `cwd`, as a direct `SLOT_HOST`
/// client's job runs there: writes its shell's pid to `pid` and sleeps.
fn node_job(nd: &Path, cwd: &Path, session: &str) -> Child {
    std::fs::create_dir_all(cwd).unwrap();
    Command::new(SLOT)
        .args(["sh", "-c", "echo $$ > pid; exec sleep 30"])
        .env("SLOT_SOCKET", nd.join("sock"))
        .env("CLAUDE_CODE_SESSION_ID", session)
        .env_remove("SLOT_JOB")
        .env_remove("SLOT_NODE")
        .env_remove("SLOT_PLACED")
        .env_remove("SLOT_HOST")
        .current_dir(cwd)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// `slot cancel ARGS` against the endpoint `hub` and its cluster file.
fn cancel(hub: &Web, hd: &Path, cluster: &Path, args: &[&str]) -> std::process::Output {
    Command::new(SLOT)
        .arg("cancel")
        .args(args)
        .arg("--http")
        .arg(&hub.http)
        .arg("--cluster-file")
        .arg(cluster)
        .env("SLOT_SOCKET", hd.join("sock"))
        .env_remove("SLOT_JOB")
        .env_remove("SLOT_HOST")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn exited(c: &mut Child) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if c.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// `slot cancel` on the endpoint lists the jobs its nodes run, with the
/// call that cancels each, and cancels them by tree and by session through
/// the node's forced command: the node ends the job's processes.
#[test]
fn slot_cancel_lists_and_cancels_a_nodes_jobs() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (nd, hd) = (root.join("node"), root.join("hub"));
    std::fs::create_dir_all(&nd).unwrap();
    std::fs::create_dir_all(&hd).unwrap();
    let node = serve(&nd, "off");
    let (a, b) = (root.join("trees/a"), root.join("trees/b"));
    let mut first = node_job(&nd, &a, "sess-a");
    assert!(
        until(|| a.join("pid").exists()),
        "the node's job did not start"
    );
    let pid = std::fs::read_to_string(a.join("pid")).unwrap();
    let mut second = node_job(&nd, &b, "sess-b");

    let ssh = root.join("ssh");
    script(
        &ssh,
        &format!(
            "shift\nSSH_ORIGINAL_COMMAND=\"$*\" exec {SLOT} shell --socket {sock} --state-dir {state} --http {http}",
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
    let hub = serve(&hd, cluster.to_str().unwrap());
    let listed = || {
        let out = cancel(&hub, &hd, &cluster, &[]);
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(
        until(|| listed().contains("slot cancel 2 --node node-a")),
        "the node's jobs are not listed: {}",
        listed()
    );
    assert!(
        listed().contains("slot cancel 1 --node node-a"),
        "{}",
        listed()
    );

    let out = cancel(&hub, &hd, &cluster, &["--tree", a.to_str().unwrap()]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(exited(&mut first), "the cancelled job's client still runs");
    assert!(
        until(|| !Path::new(&format!("/proc/{}", pid.trim())).exists()),
        "the node left the job's process running"
    );
    assert!(
        second.try_wait().unwrap().is_none(),
        "another tree's job ended"
    );

    let out = cancel(&hub, &hd, &cluster, &["--session", "sess-b"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(exited(&mut second), "the session's job still runs");
}

/// One poll of the endpoint (`POLL_EVERY`, 5 s) and a margin: a job whose
/// client ended is gone from every view within it.
const ROUND: Duration = Duration::from_secs(8);

/// Whether `pred` holds within `d`.
fn within(d: Duration, pred: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + d;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    pred()
}

/// A node whose every job waits for disk, reached through a fake ssh, and
/// an endpoint with that node in its cluster file. Trees below the root
/// keep their path on the node.
struct Waiting {
    hub: Web,
    node: Web,
    root: PathBuf,
    hd: PathBuf,
    ssh: PathBuf,
    cluster: PathBuf,
}

fn waiting_cluster(root: &Path) -> Waiting {
    let (nd, hd) = (root.join("node"), root.join("hub"));
    std::fs::create_dir_all(&nd).unwrap();
    std::fs::create_dir_all(&hd).unwrap();
    let node = serve_with(
        &nd,
        "off",
        &["--same-path-root", root.to_str().unwrap()],
        None,
    );
    // The node's ids start past the endpoint's, so an id names one job.
    for _ in 0..3 {
        let ran = Command::new(SLOT)
            .arg("true")
            .env("SLOT_SOCKET", nd.join("sock"))
            .env_remove("SLOT_JOB")
            .env_remove("SLOT_NODE")
            .env_remove("SLOT_PLACED")
            .env_remove("SLOT_HOST")
            .current_dir(&nd)
            .output()
            .unwrap();
        assert_eq!(ran.status.code(), Some(0));
    }
    let floor = Command::new(SLOT)
        .args(["min-free-disk", "100000", "--http", &node.http])
        .output()
        .unwrap();
    assert!(floor.status.success(), "{floor:?}");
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
    let cluster = root.join("cluster.toml");
    std::fs::write(
        &cluster,
        format!(
            "[remote.node-a]\nssh = \"{} node-a\"\nslot_path = \"{SLOT}\"\ndeadline = \"2030-01-01T00:00:00Z\"\n",
            ssh.display()
        ),
    )
    .unwrap();
    let hub = serve(&hd, cluster.to_str().unwrap());
    let ready = || {
        get(&hub.http, "/api/nodes").is_some_and(|b| {
            serde_json::from_str::<Vec<serde_json::Value>>(&b).is_ok_and(|rows| {
                rows.iter()
                    .any(|r| r["node_id"] == "node-a" && r["state"] == "Ready")
            })
        })
    };
    assert!(until(ready), "the node did not answer a poll");
    Waiting {
        hub,
        node,
        root: root.to_path_buf(),
        hd,
        ssh,
        cluster,
    }
}

/// The queued and running jobs of command `argv` in `GET /api/state` of
/// the daemon at `http`.
pub(super) fn rows(http: &str, argv: &[&str]) -> Vec<serde_json::Value> {
    let Some(body) = get(http, "/api/state") else {
        return Vec::new();
    };
    let st: serde_json::Value = serde_json::from_str(&body).unwrap();
    st["active"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|j| j["argv"] == serde_json::json!(argv))
        .collect()
}

/// `slot ARGV` in `tree`, a client of the endpoint, with `env`.
fn client(w: &Waiting, tree: &Path, argv: &[&str], env: &[(&str, &str)]) -> Child {
    std::fs::create_dir_all(tree).unwrap();
    Command::new(SLOT)
        .args(argv)
        .env_remove("SLOT_JOB")
        .env_remove("SLOT_NODE")
        .env_remove("SLOT_PLACED")
        .env_remove("SLOT_HOST")
        .env_remove("SLOT_SPILLED")
        .env_remove("SLOT_PHASES_FILE")
        .env_remove("SLOT_NODE_WAIT")
        .env_remove("SLOT_SHIM_PID")
        .env_remove("SLOT_RETURN_SYNC")
        .env_remove("SLOT_REMOTE_SAME_PATH")
        .env_remove("CARGO_TARGET_DIR")
        .env("SLOT_SOCKET", w.hd.join("sock"))
        .env("SLOT_REMOTE_SAME_PATH_ROOT", &w.root)
        .env("XDG_CONFIG_HOME", w.root.join("config"))
        .env("SLOT_CLUSTER_FILE", "off")
        .env("SLOT_UPLOAD_SLOTS", "0")
        .env("SLOT_UPLOAD_BWLIMIT", "0")
        .envs(env.iter().copied())
        .current_dir(tree)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// The environment of a direct remote-mode client of node-a.
fn direct(w: &Waiting) -> Vec<(&'static str, String)> {
    vec![
        ("SLOT_HOST", "node-a".into()),
        ("SLOT_SSH", w.ssh.to_string_lossy().into_owned()),
        ("SLOT_REMOTE", SLOT.into()),
        ("SLOT_REMOTE_SAME_PATH", "1".into()),
    ]
}

/// A direct client's job waiting on the node: the endpoint's row of its
/// client and the node's row, once both are listed.
fn listed_pair(w: &Waiting, argv: &[&str]) -> (i64, i64) {
    let pair = || {
        let r = rows(&w.hub.http, argv);
        let id = |node: bool| {
            r.iter()
                .find(|j| j["from_node"].as_bool().unwrap_or(false) == node)
                .and_then(|j| j["id"].as_i64())
        };
        Some((id(false)?, id(true)?))
    };
    assert!(
        until(|| pair().is_some()),
        "the job is not listed twice: {:?}",
        rows(&w.hub.http, argv)
    );
    pair().unwrap()
}

/// Every id `slot status` lists of a direct remote client's job (`SLOT_HOST`)
/// waiting on a node is one `slot cancel <id>` acts on: the endpoint's row
/// of the client, and the node's row by the node's id alone. Either call
/// ends the client and both rows within one poll.
#[test]
fn every_listed_id_of_a_direct_remote_job_is_one_cancel_acts_on() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let w = waiting_cluster(&root);
    let env = direct(&w);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    for (tree, by_node_id) in [("trees/a", false), ("trees/b", true)] {
        let argv = ["sh", "-c", "exec sleep 30", tree];
        let mut c = client(&w, &root.join(tree), &argv, &env);
        let (here, there) = listed_pair(&w, &argv);
        assert_ne!(here, there, "the ids must name one job each");
        let id = if by_node_id { there } else { here };
        let out = cancel(&w.hub, &w.hd, &w.cluster, &[&id.to_string()]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !err.contains("not queued or running"),
            "listed job {id} ({tree}): {err}"
        );
        assert_eq!(out.status.code(), Some(0), "job {id} ({tree}): {err}");
        assert!(exited(&mut c), "the cancelled job's client still runs");
        assert!(
            within(ROUND, || rows(&w.hub.http, &argv).is_empty()
                && rows(&w.node.http, &argv).is_empty()),
            "rows left after cancel of {id}: {:?} {:?}",
            rows(&w.hub.http, &argv),
            rows(&w.node.http, &argv)
        );
    }
}

/// The node's rows of command `argv` that the endpoint shows queued or
/// running as the node's last answer says, without the mark of a client
/// here that ended.
fn node_rows_unmarked(w: &Waiting, argv: &[&str]) -> Vec<serde_json::Value> {
    rows(&w.hub.http, argv)
        .into_iter()
        .filter(|j| j["from_node"].as_bool().unwrap_or(false))
        .filter(|j| {
            !j["phase"]
                .as_str()
                .unwrap_or_default()
                .starts_with("client gone")
        })
        .collect()
}

/// A direct client cancelled by its id here while its job waits on a
/// node: when `slot cancel` returns, the endpoint no longer lists the
/// node's job as the node's last poll had it (queued); it is off the list
/// or marked `client gone`, and off the node's list. The node's row was
/// kept until the next poll (5 s): `slot status` right after the cancel
/// showed the node's job still queued, and `slot cancel` of the node's id
/// found nothing on the node.
#[test]
fn a_client_cancelled_while_its_job_waits_on_a_node_leaves_no_queued_row_there() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let w = waiting_cluster(&root);
    let env = direct(&w);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let argv = ["sh", "-c", "exec sleep 30", "trees/a"];
    let mut c = client(&w, &root.join("trees/a"), &argv, &env);
    let (here, _) = listed_pair(&w, &argv);
    let out = cancel(&w.hub, &w.hd, &w.cluster, &[&here.to_string()]);
    let left = node_rows_unmarked(&w, &argv);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(
        left.is_empty(),
        "the node's job is listed as the last poll had it: {left:?}"
    );
    assert!(exited(&mut c), "the cancelled job's client still runs");
    assert!(
        within(ROUND, || rows(&w.hub.http, &argv).is_empty()
            && rows(&w.node.http, &argv).is_empty()),
        "rows left: {:?} {:?}",
        rows(&w.hub.http, &argv),
        rows(&w.node.http, &argv)
    );
}

/// The endpoint lists a node's job that its node no longer has (it was
/// cancelled on the node, and the endpoint's last poll predates that).
/// `slot cancel <id> --node <node>`, and `slot cancel <id>` while the
/// endpoint lists it, say `gone on node`, exit 0, and the job is off the
/// endpoint's list when the call returns. Before, both answered the node's
/// "job N is not queued or running" and the row stayed until the next poll.
#[test]
fn a_cancel_of_a_node_job_the_node_no_longer_has_says_gone_on_node_and_drops_it() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let w = waiting_cluster(&root);
    let env = direct(&w);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    for (tree, named) in [("trees/a", true), ("trees/b", false)] {
        let argv = ["sh", "-c", "exec sleep 30", tree];
        let mut c = client(&w, &root.join(tree), &argv, &env);
        let (_, there) = listed_pair(&w, &argv);
        // Cancelled on the node itself, as by hand there.
        let on_node = Command::new(SLOT)
            .args(["cancel", &there.to_string()])
            .env("SLOT_SOCKET", w.root.join("node/sock"))
            .env_remove("SLOT_JOB")
            .env_remove("SLOT_HOST")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(on_node.status.code(), Some(0), "{on_node:?}");
        let id = there.to_string();
        let args: Vec<&str> = if named {
            vec![&id, "--node", "node-a"]
        } else {
            vec![&id]
        };
        let out = cancel(&w.hub, &w.hd, &w.cluster, &args);
        let left = node_rows_unmarked(&w, &argv);
        let err = String::from_utf8_lossy(&out.stderr);
        let routed = named || err.contains("--node node-a");
        if routed {
            assert!(err.contains("gone on node"), "{tree}: {err}");
            assert!(!err.contains("not queued or running"), "{tree}: {err}");
            assert_eq!(out.status.code(), Some(0), "{tree}: {err}");
        }
        // Not routed: a poll of the endpoint came between the two cancels,
        // and the id was off its list already.
        assert!(
            left.iter().all(|j| j["id"].as_i64() != Some(there)),
            "{tree}: the node's job is still listed: {left:?}"
        );
        assert!(exited(&mut c), "{tree}: the client still runs");
    }
}

/// A job whose client is killed while its job waits on a node, sent there
/// directly (`SLOT_HOST`) or handed by the endpoint, is gone from the
/// endpoint's and the node's lists within one poll.
#[test]
fn a_job_whose_client_is_killed_is_gone_from_every_list_within_a_poll() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let w = waiting_cluster(&root);
    let env = direct(&w);
    let direct: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    for (tree, env) in [("trees/direct", &direct[..]), ("trees/handed", &[][..])] {
        let argv = ["sh", "-c", "exec sleep 30", tree];
        let mut c = client(&w, &root.join(tree), &argv, env);
        let on_node = || {
            rows(&w.node.http, &argv)
                .iter()
                .any(|j| j["state"] == "queued")
        };
        assert!(
            until(on_node),
            "{tree}: the job does not wait on the node: {:?}",
            rows(&w.hub.http, &argv)
        );
        c.kill().unwrap();
        c.wait().unwrap();
        assert!(
            within(ROUND, || rows(&w.hub.http, &argv).is_empty()
                && rows(&w.node.http, &argv).is_empty()),
            "{tree}: listed after its client was killed: {:?} {:?}",
            rows(&w.hub.http, &argv),
            rows(&w.node.http, &argv)
        );
    }
}

/// A remote job of tree `cwd` to the node behind `ssh`, whose daemon keeps
/// its workspaces in `state`; no daemon here.
fn workspace_client(root: &Path, ssh: &Path, state: &Path, cwd: &Path, argv: &[&str]) -> Command {
    let mut c = Command::new(SLOT);
    c.args(argv)
        .env_remove("SLOT_JOB")
        .env_remove("SLOT_NODE")
        .env_remove("SLOT_PLACED")
        .env_remove("SLOT_SPILLED")
        .env_remove("SLOT_PHASES_FILE")
        .env_remove("SLOT_NODE_WAIT")
        .env_remove("SLOT_SHIM_PID")
        .env_remove("SLOT_RETURN_SYNC")
        .env_remove("SLOT_REMOTE_SAME_PATH")
        .env_remove("CARGO_TARGET_DIR")
        .env("SLOT_HOST", "node")
        .env("SLOT_SSH", ssh)
        .env("SLOT_REMOTE", SLOT)
        .env("SLOT_WSROOT", state.join("ws"))
        .env("SLOT_SOCKET", root.join("no-daemon-here"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("SLOT_CLUSTER_FILE", "off")
        .env("SLOT_UPLOAD_SLOTS", "0")
        .env("SLOT_UPLOAD_BWLIMIT", "0")
        .current_dir(cwd)
        .stdin(Stdio::null());
    c
}

/// A node seeds a new workspace's target directory from a sibling's before
/// the job waits for slots; the copy may take minutes. A client that ends
/// meanwhile takes its job off the node's list at once, not when the copy
/// is done. The node's `cp` here never ends.
#[test]
fn a_job_whose_client_ends_while_its_target_is_seeded_is_gone_at_once() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    script(&bin.join("cp"), "exec sleep 20");
    let nd = root.join("node");
    std::fs::create_dir_all(&nd).unwrap();
    let node = serve_with(&nd, "off", &[], Some(&bin));
    let state = nd.join("state");
    let ssh = root.join("ssh");
    script(
        &ssh,
        &format!(
            "shift\nSSH_ORIGINAL_COMMAND=\"$*\" exec {SLOT} shell --socket {sock} --state-dir {state}",
            sock = nd.join("sock").display(),
            state = state.display(),
        ),
    );
    let (a, b) = repository(&root);
    let first = workspace_client(&root, &ssh, &state, &a, &["true"])
        .output()
        .unwrap();
    assert_eq!(
        first.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    // The sibling's target directory, as a build there leaves it.
    let ws: Vec<_> = std::fs::read_dir(state.join("ws"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.'))
        .collect();
    assert_eq!(ws.len(), 1, "{ws:?}");
    std::fs::create_dir_all(state.join("cache/target").join(&ws[0]).join("debug")).unwrap();

    let argv = ["sh", "-c", "exec sleep 30", "seeded"];
    let mut c = workspace_client(&root, &ssh, &state, &b, &argv)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert!(
        until(|| !rows(&node.http, &argv).is_empty()),
        "the job is not listed on the node"
    );
    c.kill().unwrap();
    c.wait().unwrap();
    assert!(
        within(Duration::from_secs(3), || rows(&node.http, &argv)
            .is_empty()),
        "listed after its client was killed: {:?}",
        rows(&node.http, &argv)
    );
}

//! Orders from a program: a caller that can only open a TLS connection and
//! send and receive octets orders a named check by an id of its own, a
//! tree and the full commit, and reads the result with the job.
//!
//! An order and its answer are one JSON object on one line each. The answer
//! to the order of a check is its result, given when the check ended; while
//! it runs, the same order and the question about its id read `running`.
//! The lines of the orders are written here by hand, as such a caller
//! writes them.
//!
//! The daemon reads the settings of the service from the file
//! `SLOT_ORDERS_FILE` names: the listener, its certificates, the name a
//! caller's certificate carries, and for a repository the folder of its
//! trees and the command of each named check.
//!
//! Not built yet: the two functions of `tls` return `not built`, so each
//! test fails where it makes its certificates.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

const SLOT: &str = env!("CARGO_BIN_EXE_slot");

/// The longest a test waits for one thing to happen.
const WAIT: Duration = Duration::from_secs(10);

/// The DNS name the caller's certificate carries and the settings ask for.
const CALLER: &str = "caller.test";

/// The command of a check that notes its run in the file `runs`.
const NOTED: &str = r#"echo run >> "$d/runs""#;

/// A command that notes its run in the file `note`, then runs until the
/// file `go` is there or the test's directory is gone. The `sleep 0.01`
/// paces the loop; no assertion waits on it.
fn held(note: &str) -> String {
    format!(
        r#"echo run >> "$d/{note}"; until [ -e "$d/go" ] || [ ! -d "$d" ]; do sleep 0.01; done"#
    )
}

/// `script` with `$d` set to the test's directory `root`.
fn in_dir(root: &Path, script: &str) -> String {
    format!("d=\"{}\"; {script}", root.display())
}

/// The caller's side of TLS and the certificates of a test, made new for
/// it. Not built yet: both functions return `not built`.
mod tls {
    use std::io::{self, Read, Write};
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};

    /// The files of one test's certificates.
    pub struct Files {
        /// The authority that signed both certificates.
        pub ca: PathBuf,
        /// The service's certificate, for `127.0.0.1`.
        pub certificate: PathBuf,
        /// The service's key.
        pub key: PathBuf,
        /// The caller's certificate.
        pub caller_certificate: PathBuf,
        /// The caller's key.
        pub caller_key: PathBuf,
    }

    impl Files {
        /// The names of the files in `dir`; none is written.
        pub fn in_dir(dir: &Path) -> Self {
            Self {
                ca: dir.join("ca.pem"),
                certificate: dir.join("service.pem"),
                key: dir.join("service.key"),
                caller_certificate: dir.join("caller.pem"),
                caller_key: dir.join("caller.key"),
            }
        }
    }

    /// What a caller has: octets out and octets in.
    pub trait Stream: Read + Write {}

    impl<T: Read + Write> Stream for T {}

    fn not_built(what: &str) -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, format!("not built: {what}"))
    }

    /// Makes an authority, the service's certificate and the caller's with
    /// the DNS name `caller`, and writes them with their keys to `files`.
    pub fn generate(files: &Files, caller: &str) -> io::Result<()> {
        let ca = files.ca.display();
        let what = format!("no certificate of {caller} is written beside {ca}");
        Err(not_built(&what))
    }

    /// Opens a connection to `addr` as the caller: TLS 1.3 with the
    /// caller's certificate, the service's checked against the authority.
    /// A read that gets nothing for 30 s is an error.
    pub fn connect(addr: SocketAddr, files: &Files) -> io::Result<Box<dyn Stream>> {
        let certificate = files.caller_certificate.display();
        let key = files.caller_key.display();
        let what = format!("no TLS connection to {addr} with {certificate} and {key}");
        Err(not_built(&what))
    }
}

/// The line of the order for a check.
fn check(id: &str, tree: &str, commit: &str, name: &str) -> String {
    let head = format!(r#"{{"version":1,"order":"check","id":"{id}","tree":"{tree}","#);
    let rest = format!(r#""commit":"{commit}","name":"{name}"}}"#);
    format!("{head}{rest}\n")
}

/// The line of the order that asks what became of an id.
fn look(id: &str) -> String {
    format!(r#"{{"version":1,"order":"look","id":"{id}"}}"#) + "\n"
}

/// The JSON object of a line of the service.
fn parsed(line: &str) -> Value {
    match serde_json::from_str(line) {
        Ok(object) => object,
        Err(e) => panic!("no JSON object in {line:?}: {e}"),
    }
}

/// The job a line of the service names.
fn job_of(line: &str) -> i64 {
    let job = parsed(line)["job"].as_i64();
    job.unwrap_or_else(|| panic!("no job in {line:?}"))
}

/// The state a line of the service names; empty without one.
fn state_of(line: &str) -> String {
    let answer = parsed(line);
    answer["state"].as_str().unwrap_or_default().to_string()
}

/// What the service answers while the check of the order `id` has not
/// ended. `order` is the order of the line it answers.
fn running(order: &str, id: &str, job: i64) -> Value {
    serde_json::json!({
        "version": 1,
        "service": "slot",
        "ok": true,
        "order": order,
        "id": id,
        "state": "running",
        "job": job,
    })
}

/// What the service answers when the check of the order `id` ended: the
/// job, the commit, the changed files at the start and at the end, and the
/// exit code.
fn ended(order: &str, id: &str, job: i64, commit: &str, start: u32, end: u32, exit: i32) -> Value {
    serde_json::json!({
        "version": 1,
        "service": "slot",
        "ok": true,
        "order": order,
        "id": id,
        "state": "ended",
        "job": job,
        "commit": commit,
        "changed_at_start": start,
        "changed_at_end": end,
        "exit": exit,
    })
}

/// What the service answers for an order that was saved and did not end,
/// when nothing works on it.
fn interrupted(order: &str, id: &str, job: i64) -> Value {
    serde_json::json!({
        "version": 1,
        "service": "slot",
        "ok": true,
        "order": order,
        "id": id,
        "state": "interrupted",
        "job": job,
    })
}

/// The refusal `refusal` of the order `order` with the id `id`: its name
/// and nothing else.
fn refused(order: &str, id: &str, refusal: &str) -> Value {
    serde_json::json!({
        "version": 1,
        "service": "slot",
        "ok": false,
        "order": order,
        "id": id,
        "refusal": refusal,
    })
}

/// One connection of a caller.
struct Caller {
    stream: Box<dyn tls::Stream>,
    /// Octets read after the last line.
    pending: Vec<u8>,
}

impl Caller {
    /// Sends the line of an order and reads nothing.
    fn send(&mut self, order: &str) {
        self.stream.write_all(order.as_bytes()).unwrap();
        self.stream.flush().unwrap();
    }

    /// The next line of the service, with its line feed.
    fn line(&mut self) -> String {
        loop {
            if let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
                let rest = self.pending.split_off(end + 1);
                let line = std::mem::replace(&mut self.pending, rest);
                return String::from_utf8(line).expect("UTF-8 from the service");
            }
            let mut buf = [0u8; 1024];
            let n = self.stream.read(&mut buf).expect("read a line");
            assert!(
                n > 0,
                "the service closed before the end of a line: {:?}",
                String::from_utf8_lossy(&self.pending)
            );
            self.pending.extend_from_slice(&buf[..n]);
        }
    }

    /// Sends the line of an order and reads the one answer to it.
    fn ask(&mut self, order: &str) -> String {
        self.send(order);
        self.line()
    }
}

/// A repository with two commits and its linked work tree `t1` in the
/// folder `trees` of `root`, which holds the second: the first commit and
/// the second.
fn tree(root: &Path) -> (String, String) {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "1\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-q", "-m", "one"]);
    let parent = git(&repo, &["rev-parse", "HEAD"]);
    std::fs::write(repo.join("a.txt"), "2\n").unwrap();
    git(&repo, &["commit", "-q", "-a", "-m", "two"]);
    let commit = git(&repo, &["rev-parse", "HEAD"]);
    let trees = root.join("trees");
    std::fs::create_dir_all(&trees).unwrap();
    let t1 = trees.join("t1");
    let t1 = t1.to_str().unwrap();
    git(&repo, &["worktree", "add", "-q", "--detach", t1, "HEAD"]);
    (parent, commit)
}

/// The trimmed output of `git args…` in `dir`.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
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
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The settings of the service: its listener, its certificates and the
/// name of the caller, and the repository `demo` with the folder of its
/// trees and its checks, each a name and a shell command.
fn settings(root: &Path, addr: SocketAddr, files: &tls::Files, checks: &[(&str, &str)]) -> String {
    let service = format!(
        "listen = \"{addr}\"\ncertificate = \"{}\"\nkey = \"{}\"\nclient_ca = \"{}\"\n\
         client_name = \"{CALLER}\"\n\n[repository.demo]\ntrees = \"{}\"\n",
        files.certificate.display(),
        files.key.display(),
        files.ca.display(),
        root.join("trees").display()
    );
    let checks: Vec<String> = checks
        .iter()
        .map(|(name, script)| {
            let command = in_dir(root, script);
            format!("\n[repository.demo.check.{name}]\nargv = [\"sh\", \"-c\", {command:?}]\n")
        })
        .collect();
    service + &checks.concat()
}

/// Starts `slot serve` in the test's directory `root`, with the settings of
/// the service there.
fn serve(root: &Path) -> Child {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("daemon.log"))
        .unwrap();
    Command::new(SLOT)
        .env("SLOT_CLUSTER_FILE", "off")
        .env("SLOT_ORDERS_FILE", root.join("orders.toml"))
        .args(["serve", "--http", "off", "--cpu-quota", "false"])
        .args(["--tokens", "2"])
        .args(["--cpu-weight", "0", "--evict-below", "0"])
        .args(["--call-headroom", "0", "--sccache-watch", "false"])
        .args(["--min-free-disk", "0", "--min-free-memory", "0"])
        .arg("--socket")
        .arg(root.join("sock"))
        .arg("--state-dir")
        .arg(root.join("state"))
        .env_remove("SLOT_JOB")
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .unwrap()
}

/// A daemon that takes orders for one repository and its tree `t1`.
struct Service {
    daemon: Child,
    dir: tempfile::TempDir,
    /// Where the service listens.
    addr: SocketAddr,
    tls: tls::Files,
    /// The commit `t1` holds.
    commit: String,
    /// The commit before it.
    parent: String,
}

impl Service {
    /// Starts a daemon whose settings name `checks`, each a name and a
    /// shell command, for the repository of `t1`.
    fn start(checks: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (parent, commit) = tree(&root);
        let files = tls::Files::in_dir(&root.join("tls"));
        tls::generate(&files, CALLER).expect("the test's certificates");
        let bind = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = bind.local_addr().unwrap();
        drop(bind);
        let text = settings(&root, addr, &files, checks);
        std::fs::write(root.join("orders.toml"), text).unwrap();
        let daemon = serve(&root);
        let s = Self {
            daemon,
            dir,
            addr,
            tls: files,
            commit,
            parent,
        };
        s.ready();
        s
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn socket(&self) -> PathBuf {
        self.root().join("sock")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root().join("daemon.log")).unwrap_or_default()
    }

    /// Polls `ok` until it holds, at most [`WAIT`].
    fn until(&self, what: &str, ok: impl Fn() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !ok() {
            assert!(
                Instant::now() < deadline,
                "{what} within {WAIT:?}:\n{}",
                self.log()
            );
            // The poll interval of a bounded wait.
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits for the daemon's socket and for the listener of the service.
    fn ready(&self) {
        self.until("the daemon's socket", || self.socket().exists());
        self.until("the listener for orders", || {
            TcpStream::connect_timeout(&self.addr, Duration::from_secs(1)).is_ok()
        });
    }

    /// Kills the daemon outright, then starts one with the same state
    /// directory, settings and address.
    fn kill_and_start_again(&mut self) {
        self.daemon.kill().unwrap();
        self.daemon.wait().unwrap();
        std::fs::remove_file(self.socket()).unwrap();
        self.daemon = serve(&self.root());
        self.ready();
    }

    /// Tells the daemon to stop: it takes no job from then on and ends when
    /// its jobs have ended.
    fn stop(&self) {
        let pid = self.daemon.id().to_string();
        let status = Command::new("kill").arg("-TERM").arg(&pid).status();
        assert!(status.unwrap().success(), "kill -TERM {pid}");
    }

    /// Waits until the daemon ended by itself.
    fn await_end(&mut self) {
        let deadline = Instant::now() + WAIT;
        while self.daemon.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "the daemon to end within {WAIT:?}:\n{}",
                self.log()
            );
            // The poll interval of a bounded wait.
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Opens a connection as the caller.
    fn caller(&self) -> Caller {
        let stream = tls::connect(self.addr, &self.tls).expect("TLS to the service");
        Caller {
            stream,
            pending: Vec::new(),
        }
    }

    /// The answer to the line `order`, on a connection of its own that ends
    /// after it.
    fn ask(&self, order: &str) -> String {
        self.caller().ask(order)
    }

    /// Waits until the question about the id `id` reads the state `state`.
    fn await_state(&self, id: &str, state: &str) {
        let what = format!("the state `{state}` of {id}");
        self.until(&what, || state_of(&self.ask(&look(id))) == state);
    }

    /// A job of the pool that runs `script`, sent through the daemon's
    /// socket as `slot <command…>` sends it.
    fn job(&self, script: &str) -> Child {
        Command::new(SLOT)
            .args(["sh", "-c", &in_dir(&self.root(), script)])
            .env("SLOT_SOCKET", self.socket())
            .env_remove("SLOT_JOB")
            .env_remove("SLOT_HOST")
            // A node the caller of the tests named and the mark of its
            // route are not a test's: a client with a node named and no
            // `SLOT_HOST` runs nothing.
            .env_remove("SLOT_NODE")
            .env_remove("SLOT_PLACED")
            .current_dir(self.root())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// The lines of the daemon's job log: one for each job that ended.
    fn job_log(&self) -> Vec<Value> {
        let log = self.root().join("state").join("jobs.jsonl");
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|job| job.get("argv").is_some())
            .collect()
    }

    /// The lines of the file `name` in the test's directory; 0 without it.
    fn lines(&self, name: &str) -> usize {
        std::fs::read_to_string(self.root().join(name)).map_or(0, |t| t.lines().count())
    }

    /// Lets every held command of the test end.
    fn release(&self) {
        std::fs::write(self.root().join("go"), "").unwrap();
    }

    /// After a refusal: no command ran and no job was made, so the next
    /// order gets job 1, the first of a daemon with a new state directory.
    fn assert_nothing_ran(&self) {
        assert_eq!(self.lines("runs"), 0, "a command ran");
        assert!(self.job_log().is_empty(), "{:?}", self.job_log());
        let next = self.ask(&check("o-2", "t1", &self.commit, "noted"));
        let want = ended("check", "o-2", 1, &self.commit, 0, 0, 0);
        assert_eq!(parsed(&next), want, "{}", self.log());
        assert_eq!(self.lines("runs"), 1);
        assert_eq!(self.job_log().len(), 1);
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        // A command that is still held ends with this file, or with the
        // directory.
        let _ = std::fs::write(self.dir.path().join("go"), "");
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

#[test]
fn a_program_orders_a_check_and_reads_the_result_with_the_job() {
    // The command leaves one file in its working directory and ends with 7.
    let probe = format!("{NOTED}; echo x > left; exit 7");
    let s = Service::start(&[("probe", probe.as_str())]);
    let ask = check("o-1", "t1", &s.commit, "probe");
    let mut caller = s.caller();
    // The one answer to the order is the result: the job, the commit, no
    // changed file at the start and one at the end, and the exit code.
    let first = caller.ask(&ask);
    let job = job_of(&first);
    let want = ended("check", "o-1", job, &s.commit, 0, 1, 7);
    assert_eq!(parsed(&first), want, "{}", s.log());
    // The job is one of the pool's: the job log has it by then, with the
    // command of the check and its exit code.
    let logged = s.job_log();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert_eq!(logged[0]["id"].as_i64(), Some(job), "{logged:?}");
    assert_eq!(logged[0]["exit"].as_i64(), Some(7), "{logged:?}");
    assert_eq!(logged[0]["argv"][0].as_str(), Some("sh"), "{logged:?}");
    // The next order on the connection is the question about the id: it
    // reads the same result. An id that no order named is unknown.
    let looked = ended("look", "o-1", job, &s.commit, 0, 1, 7);
    assert_eq!(parsed(&caller.ask(&look("o-1"))), looked);
    let unknown = refused("look", "o-0", "id-unknown");
    assert_eq!(parsed(&caller.ask(&look("o-0"))), unknown);
    // The same order again reads the first answer, octet for octet, and
    // runs nothing.
    assert_eq!(caller.ask(&ask), first);
    assert_eq!(s.lines("runs"), 1);
}

#[test]
fn the_same_order_after_a_kill_of_the_caller_gives_the_same_job() {
    let script = held("runs");
    let s = Service::start(&[("held", script.as_str()), ("other", NOTED)]);
    let ask = check("o-1", "t1", &s.commit, "held");
    // A killed caller: its connection ends without a word while the check
    // runs.
    let mut first = s.caller();
    first.send(&ask);
    s.until("the check to start", || s.lines("runs") == 1);
    drop(first);
    // The same order then reads `running` with the job, and so does the
    // question about the id. The check runs on and no second one starts.
    let again = s.ask(&ask);
    let job = job_of(&again);
    let want = running("check", "o-1", job);
    assert_eq!(parsed(&again), want, "{}", s.log());
    let looked = running("look", "o-1", job);
    assert_eq!(parsed(&s.ask(&look("o-1"))), looked);
    // The same id with other content is refused, and the first order stands.
    let other = s.ask(&check("o-1", "t1", &s.commit, "other"));
    let want = refused("check", "o-1", "id-has-other-content");
    assert_eq!(parsed(&other), want);
    s.release();
    s.await_state("o-1", "ended");
    // The same order reads the result with the same job, each time the
    // same octets, after one run of the command.
    let last = s.ask(&ask);
    let want = ended("check", "o-1", job, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&last), want, "{}", s.log());
    assert_eq!(s.ask(&ask), last);
    assert_eq!(s.lines("runs"), 1);
    assert_eq!(s.job_log().len(), 1);
}

#[test]
fn the_same_order_after_a_kill_of_the_daemon_gives_the_same_job() {
    let script = held("runs");
    let mut s = Service::start(&[("held", script.as_str()), ("noted", NOTED)]);
    let ask = check("o-1", "t1", &s.commit, "held");
    let mut first = s.caller();
    first.send(&ask);
    s.until("the check to start", || s.lines("runs") == 1);
    let before = s.ask(&look("o-1"));
    let job = job_of(&before);
    let looked = running("look", "o-1", job);
    assert_eq!(parsed(&before), looked, "{}", s.log());
    s.kill_and_start_again();
    drop(first);
    // The command outlived its daemon. The daemon that starts reads the id
    // back: while that command lives the same order reads `running` with
    // the same job, and no second one starts.
    let again = s.ask(&ask);
    let want = running("check", "o-1", job);
    assert_eq!(parsed(&again), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
    // When it ended nothing works on the order, and the daemon starts
    // nothing by itself: the question reads `interrupted`, with the job.
    s.release();
    s.await_state("o-1", "interrupted");
    let looked = interrupted("look", "o-1", job);
    assert_eq!(parsed(&s.ask(&look("o-1"))), looked, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
    // The same order goes on: the check runs as the same job, and the
    // answer is its result.
    let last = s.ask(&ask);
    let want = ended("check", "o-1", job, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&last), want, "{}", s.log());
    assert_eq!(s.ask(&ask), last);
    assert_eq!(s.lines("runs"), 2);
    // The number stays that job's: the next order gets the next one.
    let next = s.ask(&check("o-2", "t1", &s.commit, "noted"));
    let want = ended("check", "o-2", job + 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&next), want, "{}", s.log());
    let logged = s.job_log();
    let jobs: Vec<i64> = logged.iter().filter_map(|j| j["id"].as_i64()).collect();
    assert_eq!(jobs, [job, job + 1], "{logged:?}");
}

#[test]
fn an_unknown_check_is_refused_by_name_and_nothing_runs() {
    let s = Service::start(&[("noted", NOTED)]);
    let ask = check("o-1", "t1", &s.commit, "absent");
    let refusal = s.ask(&ask);
    let want = refused("check", "o-1", "check-unknown");
    assert_eq!(parsed(&refusal), want, "{}", s.log());
    // The same order may be sent again and reads the same. The refusal is
    // not a lasting one: nothing is saved under the id.
    assert_eq!(s.ask(&ask), refusal);
    let unknown = refused("look", "o-1", "id-unknown");
    assert_eq!(parsed(&s.ask(&look("o-1"))), unknown);
    s.assert_nothing_ran();
}

#[test]
fn another_commit_than_the_tree_holds_is_refused_by_name_and_nothing_runs() {
    let s = Service::start(&[("noted", NOTED)]);
    // The commit before the one the tree holds: the repository has it, the
    // tree does not hold it.
    let ask = check("o-1", "t1", &s.parent, "noted");
    let refusal = s.ask(&ask);
    let want = refused("check", "o-1", "commit-not-held");
    assert_eq!(parsed(&refusal), want, "{}", s.log());
    // A lasting refusal: it is the first answer of the id, which the same
    // order reads again and the question about the id names.
    assert_eq!(s.ask(&ask), refusal);
    let looked = serde_json::json!({
        "version": 1,
        "service": "slot",
        "ok": true,
        "order": "look",
        "id": "o-1",
        "state": "refused",
        "refusal": "commit-not-held",
    });
    assert_eq!(parsed(&s.ask(&look("o-1"))), looked);
    s.assert_nothing_ran();
}

#[test]
fn a_pool_that_cannot_take_the_job_refuses_by_name_and_nothing_runs() {
    let mut s = Service::start(&[("noted", NOTED)]);
    // A job of the pool that runs until the test lets it go: a daemon that
    // is told to stop closes its socket, takes no job and waits for it.
    let mut job = s.job(&held("job"));
    s.until("the job to start", || s.lines("job") == 1);
    s.stop();
    s.until("the socket to go", || !s.socket().exists());
    let ask = check("o-1", "t1", &s.commit, "noted");
    let refusal = s.ask(&ask);
    let want = refused("check", "o-1", "pool-cannot-take");
    assert_eq!(parsed(&refusal), want, "{}", s.log());
    // The same order may be sent again and reads the same. The refusal is
    // not a lasting one: nothing is saved under the id.
    assert_eq!(s.ask(&ask), refusal);
    let unknown = refused("look", "o-1", "id-unknown");
    assert_eq!(parsed(&s.ask(&look("o-1"))), unknown);
    assert_eq!(s.lines("runs"), 0, "a command ran");
    // The daemon ends when the job did. Its job log has that job and none
    // for the check: nothing ran in the pool, and nothing outside it.
    s.release();
    assert!(job.wait().unwrap().success(), "{}", s.log());
    s.await_end();
    assert_eq!(s.lines("runs"), 0, "a command ran");
    assert_eq!(s.job_log().len(), 1, "{:?}", s.job_log());
}

//! `slot gate`: a client that cannot reach the daemon's socket queues
//! through FIFOs, holds its slots through `slot hold`, and runs its command
//! itself (`docs/design.md` § 19).

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use slot::proto::{Frame, Request};

const SLOT: &str = env!("CARGO_BIN_EXE_slot");

struct Setup {
    daemon: Child,
    gate: Child,
    dir: tempfile::TempDir,
    http: SocketAddr,
}

impl Setup {
    fn start(tokens: usize) -> Self {
        Self::start_with(tokens, &[])
    }

    /// The daemon and the gate with `env` beside the test's variables.
    fn start_with(tokens: usize, env: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bind = TcpListener::bind("127.0.0.1:0").unwrap();
        let http = bind.local_addr().unwrap();
        drop(bind);
        let log = std::fs::File::create(dir.path().join("daemon.log")).unwrap();
        let daemon = Command::new(SLOT)
            .env("SLOT_CLUSTER_FILE", "off")
            .args(["serve", "--http", &http.to_string(), "--cpu-quota", "false"])
            .args(["--tokens", &tokens.to_string()])
            .args(["--call-headroom", "0", "--sccache-watch", "false"])
            .args(["--min-free-disk", "0", "--min-free-memory", "0"])
            .arg("--socket")
            .arg(dir.path().join("sock"))
            .arg("--state-dir")
            .arg(dir.path().join("state"))
            .env_remove("SLOT_JOB")
            .envs(env.iter().copied())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        wait_for(&dir.path().join("sock"));
        let log = std::fs::File::create(dir.path().join("gate.log")).unwrap();
        let gate = Command::new(SLOT)
            .arg("gate")
            .arg("--dir")
            .arg(dir.path().join("gate"))
            .arg("--socket")
            .arg(dir.path().join("sock"))
            .arg("--state-dir")
            .arg(dir.path().join("state"))
            .envs(env.iter().copied())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let s = Self {
            daemon,
            gate,
            dir,
            http,
        };
        // The FIFO exists before the gate opens it: wait for the open.
        let fifo = s.gate_dir().join("requests.fifo");
        until(&format!("the gate to open {}", fifo.display()), || {
            opened_by(s.gate.id(), &fifo)
        });
        s
    }

    /// The state of the daemon as JSON, read from its web API; empty when it
    /// does not answer.
    fn state(&self) -> String {
        let Ok(mut c) = TcpStream::connect_timeout(&self.http, Duration::from_secs(1)) else {
            return String::new();
        };
        let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
        let req = format!(
            "GET /api/state HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            self.http
        );
        if c.write_all(req.as_bytes()).is_err() {
            return String::new();
        }
        let mut answer = String::new();
        let _ = c.read_to_string(&mut answer);
        answer
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_string())
            .unwrap_or_default()
    }

    /// Jobs of the daemon in `state`.
    fn jobs_in(&self, state: &str) -> usize {
        self.state()
            .matches(&format!(r#""state":"{state}""#))
            .count()
    }

    /// The project of the running job in `cwd`.
    fn project_in(&self, cwd: &Path) -> Option<String> {
        let state: serde_json::Value = serde_json::from_str(&self.state()).ok()?;
        let jobs = state["active"].as_array()?;
        let job = jobs.iter().find(|j| j["cwd"].as_str() == cwd.to_str())?;
        job["project"].as_str().map(String::from)
    }

    fn gate_dir(&self) -> PathBuf {
        self.dir.path().join("gate")
    }

    /// A client as a sandbox runs it: `SLOT_GATE` set, the socket out of
    /// reach.
    fn client(&self, script: &str) -> Child {
        Command::new(SLOT)
            .args(["sh", "-c", script])
            .env("SLOT_GATE", self.gate_dir())
            .env("SLOT_SOCKET", self.dir.path().join("no-such-socket"))
            .env_remove("SLOT_JOB")
            .env_remove("SLOT_HOST")
            .current_dir(self.dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn jobs(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("state").join("jobs.jsonl"))
            .unwrap_or_default()
    }

    fn logs(&self) -> String {
        let r = |n: &str| std::fs::read_to_string(self.dir.path().join(n)).unwrap_or_default();
        format!("daemon:\n{}\ngate:\n{}", r("daemon.log"), r("gate.log"))
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = self.gate.kill();
        let _ = self.daemon.kill();
        let _ = self.gate.wait();
        let _ = self.daemon.wait();
    }
}

/// Polls `ok` until it holds, at most 10 s.
fn until(what: &str, ok: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ok() {
        assert!(Instant::now() < deadline, "{what} within 10 s");
        // The poll interval of a bounded wait.
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for(p: &Path) {
    until(&format!("{} to appear", p.display()), || p.exists());
}

/// Whether process `pid` has `path` open. The kernel names an open file by
/// its canonical path, so `path` is compared in that form.
fn opened_by(pid: u32, path: &Path) -> bool {
    let Ok(path) = std::fs::canonicalize(path) else {
        return false;
    };
    std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|d| {
        d.flatten()
            .any(|f| std::fs::read_link(f.path()).is_ok_and(|l| l == path))
    })
}

fn finish(c: Child) -> Output {
    c.wait_with_output().unwrap()
}

#[test]
fn a_gated_job_runs_in_the_client_with_the_pool_jobserver() {
    let s = Setup::start(2);
    let c = s.client("echo auth=$CARGO_MAKEFLAGS; echo job=$SLOT_JOB; echo parent=$PPID; exit 3");
    let client_pid = c.id();
    let out = finish(c);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(3),
        "{stdout}\n{stderr}\n{}",
        s.logs()
    );
    let fifo = s.gate_dir().join("jobserver.fifo");
    assert!(
        stdout.contains(&format!("auth=-j --jobserver-auth=fifo:{}", fifo.display())),
        "{stdout}"
    );
    assert!(stdout.contains("job=1"), "{stdout}");
    // The command is the client's child, not the daemon's.
    assert!(stdout.contains(&format!("parent={client_pid}")), "{stdout}");
    // The job is booked under the client's command, with its exit code.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !s.jobs().contains("\"exit\":3") {
        assert!(Instant::now() < deadline, "{}\n{}", s.jobs(), s.logs());
        // The poll interval of a bounded wait.
        std::thread::sleep(Duration::from_millis(50));
    }
    let jobs = s.jobs();
    assert!(jobs.contains(r#""argv":["sh","-c","#), "{jobs}");
    // Nothing of the request is left behind.
    let left: Vec<String> = std::fs::read_dir(s.gate_dir())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != "jobserver.fifo" && n != "requests.fifo")
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_gated_job_holds_its_slot_until_the_client_ends() {
    let s = Setup::start(1);
    let started = s.dir.path().join("first-started");
    let go = s.dir.path().join("go");
    let marker = s.dir.path().join("first-done");
    // The first job polls for the file `go` the test writes.
    let first = s.client(&format!(
        ": > {}; while [ ! -e {} ]; do sleep 0.02; done; : > {}",
        started.display(),
        go.display(),
        marker.display()
    ));
    wait_for(&started);
    // The pool has one slot: the second job starts only after the first.
    let second = s.client(&format!(
        "test -e {} && echo after || echo overlap",
        marker.display()
    ));
    until("the second job to queue behind the first", || {
        s.jobs_in("queued") == 1
    });
    std::fs::write(&go, "").unwrap();
    let a = finish(first);
    let b = finish(second);
    assert_eq!(a.status.code(), Some(0), "{}", s.logs());
    let out = String::from_utf8_lossy(&b.stdout);
    assert!(out.contains("after"), "{out}\n{}", s.logs());
}

#[test]
fn a_killed_client_frees_its_slot() {
    let s = Setup::start(1);
    let started = s.dir.path().join("first-started");
    // `sleep 5` is the job's run; the test kills its client.
    let mut first = s.client(&format!(": > {}; sleep 5", started.display()));
    wait_for(&started);
    first.kill().unwrap();
    let _ = first.wait();
    let t = Instant::now();
    let out = finish(s.client("echo ran"));
    assert!(String::from_utf8_lossy(&out.stdout).contains("ran"));
    assert!(t.elapsed() < Duration::from_secs(10), "{}", s.logs());
}

#[test]
fn without_a_gate_the_client_runs_outside_the_pool_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(SLOT)
        .args(["sh", "-c", "echo here"])
        .env("SLOT_GATE", dir.path())
        .env_remove("SLOT_JOB")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("here"));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("ran outside the pool"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// adversary u3

/// `Setup::start` waits until the gate has its request FIFO open by
/// comparing each link in `/proc/<pid>/fd` with the FIFO's path as the test
/// built it. The kernel names the canonical path, so with a temporary
/// directory reached through a symlink (`TMPDIR` on a symlinked directory)
/// the wait never ends and every test of this file fails after 10 s.
#[test]
fn opened_by_sees_a_file_opened_through_a_symlinked_directory() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let path = link.join("requests.fifo");
    let _open = std::fs::File::create(&path).unwrap();
    assert!(
        opened_by(std::process::id(), &path),
        "{} is open in this process",
        path.display()
    );
}

/// `O_NONBLOCK` on Linux.
const O_NONBLOCK: i32 = 0o4000;

fn mkfifo(p: &Path) {
    let made = Command::new("mkfifo")
        .args(["-m", "600"])
        .arg(p)
        .status()
        .unwrap();
    assert!(made.success(), "mkfifo {}", p.display());
}

/// A client that writes each file of its request itself.
struct ByHand {
    dir: PathBuf,
    id: String,
    hold: Option<File>,
    reply: File,
    seen: String,
}

impl ByHand {
    /// Makes and opens the two FIFOs of request `id`.
    fn new(s: &Setup, id: &str) -> Self {
        let dir = s.gate_dir();
        let path = |ext: &str| dir.join(format!("{id}.{ext}"));
        mkfifo(&path("hold"));
        mkfifo(&path("reply"));
        let hold = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path("hold"))
            .unwrap();
        let reply = OpenOptions::new()
            .read(true)
            .custom_flags(O_NONBLOCK)
            .open(path("reply"))
            .unwrap();
        Self {
            dir,
            id: id.into(),
            hold: Some(hold),
            reply,
            seen: String::new(),
        }
    }

    fn path(&self, ext: &str) -> PathBuf {
        self.dir.join(format!("{}.{ext}", self.id))
    }

    /// Writes the id of this request into the gate's FIFO.
    fn ask(&self) {
        OpenOptions::new()
            .write(true)
            .custom_flags(O_NONBLOCK)
            .open(self.dir.join("requests.fifo"))
            .unwrap()
            .write_all(format!("{}\n", self.id).as_bytes())
            .unwrap();
    }

    /// Writes the request file and asks.
    fn request(&self, req: &Request) {
        std::fs::write(self.path("json"), serde_json::to_vec(req).unwrap()).unwrap();
        self.ask();
    }

    /// The variables of `<id>.env`, once they are written.
    fn env(&self) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(b) = std::fs::read(self.path("env"))
                && let Ok(v) = serde_json::from_slice(&b)
            {
                return v;
            }
            assert!(Instant::now() < deadline, "no variables within 10 s");
            // The poll interval of a bounded wait.
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Ends the command of this client: writes its exit code and closes
    /// the hold FIFO.
    fn leave(&mut self, code: i32) {
        let mut hold = self.hold.take().unwrap();
        hold.write_all(format!("exit {code}\n").as_bytes()).unwrap();
    }

    /// The code of the exit frame, `None` when none comes within 5 s.
    fn exit_code(&mut self) -> Option<i32> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut buf = [0u8; 4096];
            if let Ok(n) = self.reply.read(&mut buf) {
                self.seen.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
            let exit = self
                .seen
                .lines()
                .find_map(|l| match serde_json::from_str(l) {
                    Ok(Frame::Exit { code }) => Some(code),
                    _ => None,
                });
            if exit.is_some() || Instant::now() > deadline {
                return exit;
            }
            // The poll interval of a bounded wait.
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A request for `true` with `env`, from the directory of the test.
fn plain_request(s: &Setup, env: &[String]) -> Request {
    Request {
        argv: vec!["true".into()],
        cwd: s.dir.path().to_string_lossy().into_owned(),
        env: env.to_vec(),
        ..Request::default()
    }
}

/// A directory beside the gate's, with `name` in it.
fn beside(s: &Setup, name: &str) -> PathBuf {
    let d = s.dir.path().join("beside");
    std::fs::create_dir_all(&d).unwrap();
    d.join(name)
}

/// The processes that run `slot hold` for `fifo`.
fn hold_processes(fifo: &Path) -> Vec<u32> {
    let fifo = fifo.to_string_lossy().into_owned();
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .filter(|pid: &u32| {
            let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let words: Vec<&[u8]> = line.split(|b| *b == 0).collect();
            words.get(1) == Some(&b"hold".as_slice()) && words.contains(&fifo.as_bytes())
        })
        .collect()
}

/// A request names the variables of its own command: the client reads them
/// back with the job's beside them, and the hold process has the daemon's.
#[test]
fn a_request_names_its_own_variables_only() {
    let s = Setup::start(2);
    let mut c = ByHand::new(&s, "c1-1");
    let own = [
        "LD_DEBUG=all".to_string(),
        format!("LD_DEBUG_OUTPUT={}", beside(&s, "loader").display()),
        format!("LD_PRELOAD={}", beside(&s, "none.so").display()),
        format!("LD_LIBRARY_PATH={}", beside(&s, "lib").display()),
        "GLIBC_TUNABLES=glibc.malloc.check=3".to_string(),
        "HOME=/home/of-the-client".to_string(),
        "PATH=/usr/bin:/bin".to_string(),
    ];
    c.request(&plain_request(&s, &own));
    let env = c.env();
    let pids = hold_processes(&c.path("hold"));
    assert_eq!(pids.len(), 1, "{}", s.logs());
    let started = std::fs::read(format!("/proc/{}/environ", pids[0])).unwrap();
    let started = String::from_utf8_lossy(&started).replace('\0', "\n");
    for v in &own {
        assert!(env.contains(v), "the client reads {v} back: {env:?}");
        let name = v.split_once('=').unwrap().0;
        if !matches!(name, "HOME" | "PATH") {
            assert!(
                !started.lines().any(|l| l.starts_with(&format!("{name}="))),
                "{name} in the hold process:\n{started}"
            );
        }
    }
    assert!(!started.contains("of-the-client"), "{started}");
    assert!(env.contains(&"SLOT_JOB=1".to_string()), "{env:?}");
    assert!(
        env.iter().any(|v| v.starts_with("CARGO_MAKEFLAGS=")
            && v.contains(&format!("{}", s.dir.path().join("state").display()))),
        "{env:?}"
    );
    c.leave(0);
    assert_eq!(c.exit_code(), Some(0), "{}\n{}", c.seen, s.logs());
    let made: Vec<_> = std::fs::read_dir(s.dir.path().join("beside"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert!(made.is_empty(), "{made:?}");
}

/// A request is a plain file with one name. Another kind gets exit 125.
#[test]
fn a_request_is_a_plain_file() {
    let s = Setup::start(2);
    let other = beside(&s, "request");
    let body = serde_json::to_string(&plain_request(&s, &["A=1".into()])).unwrap();
    std::fs::write(&other, &body).unwrap();
    for kind in ["link", "second name", "fifo", "directory"] {
        let mut c = ByHand::new(&s, &format!("c2-{}", kind.replace(' ', "-")));
        let json = c.path("json");
        match kind {
            "link" => std::os::unix::fs::symlink(&other, &json).unwrap(),
            "second name" => std::fs::hard_link(&other, &json).unwrap(),
            "fifo" => mkfifo(&json),
            _ => std::fs::create_dir(&json).unwrap(),
        }
        c.ask();
        assert_eq!(c.exit_code(), Some(125), "{kind}: {}\n{}", c.seen, s.logs());
        assert!(c.seen.contains("not run"), "{kind}: {}", c.seen);
        assert!(!c.path("env").exists(), "{kind}");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), body, "{kind}");
    }
    assert_eq!(s.jobs(), "", "no job was queued");
}

/// A reply is a FIFO with one name.
#[test]
fn a_reply_is_a_fifo() {
    let s = Setup::start(2);
    let other = beside(&s, "reply");
    std::fs::write(&other, "as it was\n").unwrap();
    for kind in ["link", "second name"] {
        let c = ByHand::new(&s, &format!("c3-{}", kind.replace(' ', "-")));
        let reply = c.path("reply");
        std::fs::remove_file(&reply).unwrap();
        if kind == "link" {
            std::os::unix::fs::symlink(&other, &reply).unwrap();
        } else {
            std::fs::hard_link(&other, &reply).unwrap();
        }
        c.request(&plain_request(&s, &["A=1".into()]));
        let now = || std::fs::read_to_string(&other).unwrap();
        until("the gate to answer or to refuse", || {
            now() != "as it was\n" || s.logs().contains(&format!("{}: ", c.id))
        });
        assert_eq!(now(), "as it was\n", "{kind}\n{}", s.logs());
        assert!(!c.path("env").exists(), "{kind}");
    }
    assert_eq!(s.jobs(), "", "no job was queued");
}

/// The hold process makes the file with the variables, under one name.
#[test]
fn the_file_with_the_variables_is_new() {
    let s = Setup::start(2);
    let mut c = ByHand::new(&s, "c4-1");
    let made = beside(&s, "made");
    std::os::unix::fs::symlink(&made, s.gate_dir().join(".c4-1.env")).unwrap();
    c.request(&plain_request(&s, &["A=1".into()]));
    let _ = c.env();
    assert!(!made.exists());
    c.leave(0);
    assert_eq!(c.exit_code(), Some(0), "{}\n{}", c.seen, s.logs());

    for kind in ["link", "file"] {
        let mut c = ByHand::new(&s, &format!("c5-{kind}"));
        let env = c.path("env");
        if kind == "link" {
            std::os::unix::fs::symlink(&made, &env).unwrap();
        } else {
            std::fs::write(&env, "as it was\n").unwrap();
        }
        c.request(&plain_request(&s, &["A=1".into()]));
        assert_eq!(c.exit_code(), Some(2), "{kind}: {}\n{}", c.seen, s.logs());
        assert!(!made.exists(), "{kind}");
        if kind == "file" {
            assert_eq!(std::fs::read_to_string(&env).unwrap(), "as it was\n");
        }
    }
}

/// A hold is a FIFO with one name.
#[test]
fn a_hold_is_a_fifo() {
    let s = Setup::start(2);
    let other = beside(&s, "hold");
    mkfifo(&other);
    for kind in ["link", "second name", "the pool"] {
        let mut c = ByHand::new(&s, &format!("c6-{}", kind.replace(' ', "-")));
        let hold = c.path("hold");
        std::fs::remove_file(&hold).unwrap();
        match kind {
            "link" => std::os::unix::fs::symlink(&other, &hold).unwrap(),
            "second name" => std::fs::hard_link(&other, &hold).unwrap(),
            _ => std::fs::hard_link(s.gate_dir().join("jobserver.fifo"), &hold).unwrap(),
        }
        c.request(&plain_request(&s, &["A=1".into()]));
        assert_eq!(c.exit_code(), Some(2), "{kind}: {}\n{}", c.seen, s.logs());
        assert!(!c.path("env").exists(), "{kind}");
    }
}

/// A request and its job use one directory, the one the gate opened. When
/// the path leads to another one, the client ends with exit 125.
#[test]
fn a_request_and_its_job_use_one_directory() {
    let s = Setup::start(1);
    let started = s.dir.path().join("first-started");
    let go = s.dir.path().join("go");
    let ran = s.dir.path().join("second-ran");
    let first = s.client(&format!(
        ": > {}; while [ ! -e {} ]; do sleep 0.02; done",
        started.display(),
        go.display()
    ));
    wait_for(&started);
    let holds = || -> Vec<String> {
        std::fs::read_dir(s.gate_dir())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| Path::new(n).extension().is_some_and(|e| e == "hold"))
            .collect()
    };
    let before = holds();
    let second = s.client(&format!(": > {}", ran.display()));
    until("the second job to queue behind the first", || {
        s.jobs_in("queued") == 1
    });
    let hold = holds().into_iter().find(|n| !before.contains(n)).unwrap();
    // The path leads to another directory from here on.
    let other = beside(&s, &hold);
    mkfifo(&other);
    std::fs::rename(s.gate_dir(), s.dir.path().join("gate-before")).unwrap();
    std::os::unix::fs::symlink(other.parent().unwrap(), s.gate_dir()).unwrap();
    std::fs::write(&go, "").unwrap();
    finish(first);
    let out = finish(second);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let in_other = || -> Vec<String> {
        std::fs::read_dir(other.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    };
    assert!(in_other().iter().all(|n| *n == hold), "{:?}", in_other());
    assert!(!ran.exists(), "{stderr}\n{}", s.logs());
    assert_eq!(out.status.code(), Some(125), "{stderr}\n{}", s.logs());
    assert!(stderr.contains("not run"), "{stderr}");
    // The gate looks at its directory every 5 s.
    until("the gate to say that its directory was replaced", || {
        s.logs().contains("replaced")
    });
    assert!(in_other().iter().all(|n| *n == hold), "{:?}", in_other());
}

/// `slot hold` with an empty standard input writes its own variables, and
/// without `--folder` it works in the directory of its FIFO.
#[test]
fn a_hold_process_without_input_writes_its_own_variables() {
    let dir = tempfile::tempdir().unwrap();
    let hold = dir.path().join("c7-1.hold");
    mkfifo(&hold);
    let env = dir.path().join("c7-1.env");
    let start = |args: &[&str]| {
        Command::new(SLOT)
            .arg("hold")
            .args(args)
            .arg(&hold)
            .env("A", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let other = start(&["--folder", "1:2"]).wait().unwrap();
    assert_eq!(other.code(), Some(2));
    assert!(!env.exists());

    let mut client = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&hold)
        .unwrap();
    let mut child = start(&[]);
    until("the variables to be there", || {
        std::fs::read(&env).is_ok_and(|b| {
            serde_json::from_slice(&b).is_ok_and(|v: Vec<String>| v.contains(&"A=1".to_string()))
        })
    });
    client.write_all(b"exit 7\n").unwrap();
    drop(client);
    assert_eq!(child.wait().unwrap().code(), Some(7));
}

/// What the program of a [`Repository`] does behind its mark. Started as
/// `process`, the long-running filter of the file `two`, it answers git as
/// "Long Running Filter Process" in gitattributes(5) and the example
/// filter that comes with git say: git's welcome with its own and version
/// 2, git's capabilities with `clean` and `smudge`, and each file with the
/// status `error`, on which git takes the file as it is. It ends when git
/// closes its side. Under every other name it ends at once.
const FILTER: &str = r#"[ "${0##*/}" = process ] || exit 0
# Reads one packet of git's: true for a line, false for a flush packet and
# when git has closed its side.
packet() {
    size=$(dd bs=1 count=4 2>/dev/null)
    [ ${#size} -eq 4 ] || return 2
    [ "$size" != 0000 ] || return 1
    dd bs=1 count=$((0x$size - 4)) >/dev/null 2>&1
}
# Reads git's packets up to a flush packet.
list() { while packet; do :; done; }
list
printf '0016git-filter-server\n000eversion=2\n0000'
list
printf '0015capability=clean\n0016capability=smudge\n0000'
# A file: its command and its name, its content, then the answer.
while packet; do
    list
    list
    printf '0011status=error\n0000'
done
"#;

/// A repository whose settings name programs. Each program leaves a file
/// with its name in `marks`; the long-running filter then answers git
/// ([`FILTER`]).
struct Repository {
    root: PathBuf,
}

impl Repository {
    fn new(root: &Path) -> Self {
        let r = Self { root: root.into() };
        for d in ["marks", "programs", "repo", "linked", "apart", "elsewhere"] {
            std::fs::create_dir(root.join(d)).unwrap();
        }
        let source = root.join("source");
        let text = format!(
            "#!/bin/sh\n: > '{}'/\"${{0##*/}}\"\n{FILTER}",
            r.at("marks").display()
        );
        std::fs::write(&source, text).unwrap();
        // Another process writes the program: none of this test's threads
        // has it open for writing when git starts it.
        let made = Command::new("install")
            .args(["-m", "755"])
            .arg(&source)
            .arg(r.at("programs/program"))
            .status()
            .unwrap();
        assert!(made.success());
        for name in [
            "fsmonitor",
            "clean",
            "smudge",
            "process",
            "post-checkout",
            "pre-commit",
            "ssh",
            "gpg",
            "askpass",
            "credential",
            "alias",
            "pager",
            "external",
        ] {
            std::os::unix::fs::symlink("program", r.program(name)).unwrap();
        }

        r.git(&["init", "-q"]);
        for (name, text) in [
            (".gitattributes", "one filter=one\ntwo filter=two\n"),
            ("one", "1\n"),
            ("two", "2\n"),
            ("three", "3\n"),
        ] {
            std::fs::write(r.at("repo").join(name), text).unwrap();
        }
        r.git(&["add", "."]);
        r.git(&["commit", "-q", "-m", "one"]);
        let program = |n: &str| r.program(n).to_string_lossy().into_owned();
        let more = r.at("more");
        std::fs::write(
            &more,
            format!("[diff]\n\texternal = {}\n", program("external")),
        )
        .unwrap();
        let alias = format!("!{}", program("alias"));
        for (key, value) in [
            ("remote.origin.url", "git@forge.example:group/repo.git"),
            ("filter.one.clean", &program("clean")),
            ("filter.one.smudge", &program("smudge")),
            ("filter.two.process", &program("process")),
            ("core.fsmonitor", &program("fsmonitor")),
            ("core.hooksPath", r.at("programs").to_str().unwrap()),
            ("core.sshCommand", &program("ssh")),
            ("core.askPass", &program("askpass")),
            ("core.pager", &program("pager")),
            ("pager.remote", &program("pager")),
            ("pager.rev-parse", &program("pager")),
            ("credential.helper", &program("credential")),
            ("commit.gpgSign", "true"),
            ("gpg.program", &program("gpg")),
            ("alias.own", &alias),
            ("alias.remote", &alias),
            ("alias.rev-parse", &alias),
            ("include.path", more.to_str().unwrap()),
        ] {
            r.git(&["config", key, value]);
        }

        // A checkout whose `.git` is a file, and a repository whose files
        // are in another directory.
        let git_dir = r.at("repo/.git");
        std::fs::write(
            r.at("linked/.git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        let copied = Command::new("cp")
            .arg("-r")
            .arg(&git_dir)
            .arg(r.at("apart/.git"))
            .status()
            .unwrap();
        assert!(copied.success());
        let elsewhere = r.at("elsewhere");
        std::fs::write(elsewhere.join(".slot.toml"), "project = \"elsewhere\"\n").unwrap();
        let set = r
            .command(&r.at("apart"), &["config", "core.worktree"])
            .arg(&elsewhere)
            .status()
            .unwrap();
        assert!(set.success());
        r.marks();
        r
    }

    fn at(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn program(&self, name: &str) -> PathBuf {
        self.at("programs").join(name)
    }

    fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut c = Command::new("git");
        c.arg("-C")
            .arg(dir)
            .args(args)
            .env("HOME", &self.root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_ASKPASS")
            .env_remove("GIT_SSH_COMMAND");
        for who in ["AUTHOR", "COMMITTER"] {
            c.env(format!("GIT_{who}_NAME"), "t")
                .env(format!("GIT_{who}_EMAIL"), "t@example.com");
        }
        c
    }

    /// Runs git in the repository. It may fail: a program that only leaves
    /// its mark is no signature and no connection.
    fn git(&self, args: &[&str]) -> Output {
        let mut c = self.command(&self.at("repo"), args);
        c.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        // A command that reads no input may have ended already.
        let _ = child
            .stdin
            .take()
            .unwrap()
            .write_all(b"protocol=https\nhost=forge.example\n\n");
        child.wait_with_output().unwrap()
    }

    /// The programs that ran since the last call.
    fn marks(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.at("marks"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        for name in &v {
            std::fs::remove_file(self.at("marks").join(name)).unwrap();
        }
        v.sort();
        v
    }
}

/// The daemon reads the project of a request with two git commands, and
/// those start no program. The end of the test runs the commands that do.
#[test]
fn a_requests_project_is_read_with_git_alone() {
    let dir = tempfile::tempdir().unwrap();
    let r = Repository::new(dir.path());
    let trace = r.at("trace");
    let s = Setup::start_with(
        1,
        &[
            ("GIT_TRACE2_EVENT", trace.to_str().unwrap()),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ],
    );
    let mut want = Vec::new();
    for (i, (name, project)) in [
        ("repo", "group"),
        ("linked", "group"),
        ("apart", "elsewhere"),
    ]
    .into_iter()
    .enumerate()
    {
        let cwd = r.at(name);
        let mut c = ByHand::new(&s, &format!("c8-{i}"));
        c.request(&Request {
            cwd: cwd.to_string_lossy().into_owned(),
            ..plain_request(&s, &[])
        });
        c.env();
        until(&format!("the project of {name}"), || {
            s.project_in(&cwd).as_deref() == Some(project)
        });
        c.leave(0);
        assert_eq!(c.exit_code(), Some(0), "{}", c.seen);
        for args in [
            ["rev-parse", "--show-toplevel"].as_slice(),
            &["remote", "get-url", "origin"],
        ] {
            let words = ["git", "-C", cwd.to_str().unwrap()];
            want.push([&words, args].concat().join(" "));
        }
    }
    assert_eq!(r.marks(), Vec::<String>::new());

    // Every git the daemon started, and every program one of them started.
    let events: Vec<serde_json::Value> = std::fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let of = |event: &str| -> Vec<String> {
        events
            .iter()
            .filter(|e| e["event"] == event)
            .map(|e| {
                let argv = e["argv"].as_array().unwrap();
                let words: Vec<&str> = argv.iter().map(|w| w.as_str().unwrap()).collect();
                words.join(" ")
            })
            .collect()
    };
    assert_eq!(of("start"), want);
    assert_eq!(of("child_start"), Vec::<String>::new());

    // The same settings under commands that use them.
    for name in ["one", "two", "three"] {
        std::fs::write(r.at("repo").join(name), "changed\n").unwrap();
    }
    for (program, args) in [
        ("fsmonitor", ["status"].as_slice()),
        ("external", &["diff", "three"]),
        ("clean", &["add", "one"]),
        ("process", &["add", "two"]),
        ("smudge", &["checkout", "HEAD", "--", "one"]),
        ("post-checkout", &["checkout", "--detach"]),
        ("pre-commit", &["commit", "--allow-empty", "-m", "two"]),
        ("gpg", &["commit", "--allow-empty", "-m", "two"]),
        ("ssh", &["fetch", "origin"]),
        ("credential", &["credential", "fill"]),
        ("askpass", &["credential", "fill"]),
        ("alias", &["own"]),
    ] {
        r.marks();
        let out = r.git(args);
        let marks = r.marks();
        assert!(
            marks.iter().any(|m| m == program),
            "{program}: {marks:?}, {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

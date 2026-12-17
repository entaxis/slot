//! A client that gets a signal cancels its job and never sends it again,
//! whether the job was running or still queued. Also here, on the same
//! daemon harness: a warning of the daemon reaches the client's stderr, and
//! remote mode syncs to a stand-in build server (`remote_sync`).

mod remote_sync;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SLOT: &str = env!("CARGO_BIN_EXE_slot");

struct Daemon {
    child: Child,
    dir: tempfile::TempDir,
}

impl Daemon {
    fn start() -> Self {
        Self::start_with(&[])
    }

    /// A daemon with `args` added to `slot serve`.
    fn start_with(args: &[&std::ffi::OsStr]) -> Self {
        Self::start_env(args, &[])
    }

    /// [`Daemon::start_with`] with `env` added to the daemon's environment.
    /// It has no cluster file unless `env` names one.
    fn start_env(args: &[&std::ffi::OsStr], env: &[(&str, &std::ffi::OsStr)]) -> Self {
        Self::start_full(1, args, env)
    }

    /// [`Daemon::start_with`] with a pool of `tokens` slots, so that as many
    /// jobs run at once.
    fn start_tokens(tokens: usize, args: &[&std::ffi::OsStr]) -> Self {
        Self::start_full(tokens, args, &[])
    }

    /// [`Daemon::start_env`] with a pool of `tokens` slots.
    fn start_full(
        tokens: usize,
        args: &[&std::ffi::OsStr],
        env: &[(&str, &std::ffi::OsStr)],
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let child = Command::new(SLOT)
            // A job starts from its daemon's environment. When this test is
            // itself a job of a daemon that set the variable, the daemon
            // under test must not pass it on as its own.
            .env_remove("CARGO_NET_OFFLINE")
            .env("SLOT_CLUSTER_FILE", "off")
            .envs(env.iter().copied())
            .args(["serve", "--http", "off", "--cpu-quota", "false"])
            .args(["--tokens", &tokens.to_string()])
            .args(["--call-headroom", "0", "--sccache-watch", "false"])
            .args(["--min-free-disk", "0", "--min-free-memory", "0"])
            .arg("--socket")
            .arg(dir.path().join("sock"))
            .arg("--state-dir")
            .arg(dir.path().join("state"))
            .args(args)
            .env_remove("SLOT_JOB")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let d = Self { child, dir };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !d.socket().exists() {
            assert!(Instant::now() < deadline, "daemon did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        d
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("sock")
    }

    fn client(&self, args: &[&str]) -> Command {
        let mut c = Command::new(args[0]);
        c.args(&args[1..])
            .env("SLOT_SOCKET", self.socket())
            .env_remove("SLOT_JOB")
            .env_remove("SLOT_HOST")
            .current_dir(self.dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        c
    }

    /// Jobs in the log whose command is `argv`, once none is active.
    fn logged(&self, argv: &[&str]) -> usize {
        let log = self.dir.path().join("state/jobs.jsonl");
        let want = serde_like(argv);
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains(&want))
            .count()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `"argv":["a","b"]` as the job log writes it.
fn serde_like(argv: &[&str]) -> String {
    let quoted: Vec<String> = argv.iter().map(|a| format!("\"{a}\"")).collect();
    format!("\"argv\":[{}]", quoted.join(","))
}

fn has_timeout() -> bool {
    Command::new("timeout")
        .arg("--version")
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn wait_for(pred: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[test]
fn a_running_job_is_cancelled_once_on_sigterm() {
    if !has_timeout() {
        return;
    }
    let d = Daemon::start();
    let out = d
        .client(&["timeout", "2", SLOT, "sleep", "30"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(124));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("resubmitting"), "{err}");
    assert!(
        wait_for(|| d.logged(&["sleep", "30"]) == 1),
        "job not logged once"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(d.logged(&["sleep", "30"]), 1);
}

/// The client used to take the closed connection for a daemon upgrade and
/// send the job again; 0.5.1 did so for 18 of 60 queued jobs. Ten tries
/// with each signal make a pass on that code unlikely.
#[test]
fn a_queued_job_is_not_sent_again_on_a_signal() {
    if !has_timeout() {
        return;
    }
    let d = Daemon::start();
    let mut blocker = d.client(&[SLOT, "sleep", "60"]).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let mut tries = Vec::new();
    for i in 0..10 {
        for sig in ["TERM", "INT"] {
            let secs = format!("{}", 100 + tries.len());
            let out = d
                .client(&["timeout", "-s", sig, "0.3", SLOT, "sleep", &secs])
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(124), "try {i} SIG{sig}");
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(!err.contains("resubmitting"), "try {i} SIG{sig}: {err}");
            tries.push(secs);
        }
    }
    let _ = blocker.kill();
    let _ = blocker.wait();
    assert!(
        wait_for(|| d.logged(&["sleep", "60"]) == 1),
        "blocker not logged"
    );
    std::thread::sleep(Duration::from_millis(500));
    for secs in &tries {
        assert_eq!(d.logged(&["sleep", secs]), 1, "sleep {secs}");
    }
}

/// The daemon warns a rust job whose environment switches the compile cache
/// off: the client prints the line when the job starts, the job runs, and
/// its record in the job log carries the warning and the variable.
#[test]
fn a_rust_job_with_an_empty_rustc_wrapper_is_warned_on_stderr_and_in_the_log() {
    let d = Daemon::start();
    // `cargo` as a link to the shell: the rust toolchain matches the name.
    let cargo = d.dir.path().join("cargo");
    std::os::unix::fs::symlink("/bin/sh", &cargo).unwrap();
    let cargo = cargo.to_str().unwrap();
    let out = d
        .client(&[SLOT, cargo, "-c", "exit 0"])
        .env("RUSTC_WRAPPER", "")
        .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
        .env_remove("SCCACHE_SERVER_PORT")
        .env_remove("SCCACHE_DIR")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(
        err.lines()
            .filter(|l| l.starts_with("slot: warning: "))
            .collect::<Vec<_>>(),
        ["slot: warning: compile cache off: RUSTC_WRAPPER is empty"],
        "{err}"
    );
    let log = std::fs::read_to_string(d.dir.path().join("state/jobs.jsonl")).unwrap();
    let line = log.lines().last().unwrap();
    assert!(line.contains("\"toolchain\":\"rust\""), "{line}");
    assert!(
        line.contains("\"warnings\":[\"compile cache off: RUSTC_WRAPPER is empty\"]"),
        "{line}"
    );
    assert!(line.contains("\"RUSTC_WRAPPER\":\"\""), "{line}");
    assert!(!line.contains("SLOT_SOCKET"), "{line}");
}

/// `slot warm` in a checkout: with `warm = false` in its `.slot.toml` it
/// sends nothing; before a job of the repository built, the daemon starts
/// none; after one, it answers at once and runs the checkout's `warm`
/// command from the repository root as a warm-up at `low`.
#[test]
fn slot_warm_runs_the_warm_up_the_checkout_names() {
    let d = Daemon::start();
    let repo = d.dir.path().join("repo");
    let sub = repo.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let git = |args: &[&str]| {
        let st = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args([
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "x"]);
    let warm = |dir: &std::path::Path| {
        let out = d.client(&[SLOT, "warm"]).current_dir(dir).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(0), "{err}");
        err
    };

    std::fs::write(repo.join(".slot.toml"), "warm = false\n").unwrap();
    let err = warm(&sub);
    assert!(err.contains("switches the warm-up off"), "{err}");

    std::fs::write(repo.join(".slot.toml"), "warm = \"touch warmed\"\n").unwrap();
    let err = warm(&sub);
    assert!(err.contains("not warmed"), "no job of it built yet: {err}");

    let st = d
        .client(&[SLOT, "true"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert_eq!(st.code(), Some(0));
    let err = warm(&sub);
    assert!(err.contains("warm-up of"), "{err}");
    assert!(
        wait_for(|| d.logged(&["touch", "warmed"]) == 1),
        "warm-up not logged"
    );
    assert!(repo.join("warmed").exists(), "run from the repository root");
    let log = std::fs::read_to_string(d.dir.path().join("state/jobs.jsonl")).unwrap();
    let line = log.lines().last().unwrap();
    assert!(line.contains("\"warm\":true"), "{line}");
    assert!(line.contains("\"priority\":\"low\""), "{line}");
    assert!(line.contains("\"state\":\"ok\""), "{line}");
}

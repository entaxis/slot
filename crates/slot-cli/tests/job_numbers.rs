//! A job's number is given once in a state directory: the daemon writes the
//! highest number it gave to the file `last-job-id` there before the job
//! uses it, and a daemon that starts gives numbers above it.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const SLOT: &str = env!("CARGO_BIN_EXE_slot");

/// The longest the test waits for one thing to happen.
const WAIT: Duration = Duration::from_secs(10);

/// A process of the test, killed when the test lets go of it.
struct Process(Child);

impl Process {
    /// Kills the process and waits for its end.
    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }

    /// Waits until the process ended by itself, at most [`WAIT`].
    fn ended(&mut self, what: &str) -> ExitStatus {
        let mut status = None;
        until(what, || {
            status = self.0.try_wait().unwrap();
            status.is_some()
        });
        status.unwrap()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Starts `slot serve` with its socket and its state directory in `root`.
fn serve(root: &Path) -> Process {
    let daemon = Command::new(SLOT)
        .env("SLOT_CLUSTER_FILE", "off")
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
        .stderr(Stdio::null())
        .spawn();
    Process(daemon.unwrap())
}

/// Polls `ok` until it holds, at most [`WAIT`].
fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !ok() {
        assert!(Instant::now() < deadline, "{what} within {WAIT:?}");
        // The poll interval of a bounded wait.
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether the daemon takes a connection at `socket`: `bind` makes the file
/// of the socket, and `listen` is a call of its own after it.
fn listens(socket: &Path) -> bool {
    UnixStream::connect(socket).is_ok()
}

/// A job of the daemon in `root` that runs `script` with `$d` set to `root`.
fn job(root: &Path, script: &str) -> Process {
    let client = Command::new(SLOT)
        .args(["sh", "-c", &format!("d=\"{}\"; {script}", root.display())])
        .env("SLOT_SOCKET", root.join("sock"))
        .env_remove("SLOT_JOB")
        .env_remove("SLOT_HOST")
        // A node the caller of the tests named and the mark of its route
        // are not a test's: a client with a node named and no `SLOT_HOST`
        // runs nothing.
        .env_remove("SLOT_NODE")
        .env_remove("SLOT_PLACED")
        .current_dir(root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    Process(client.unwrap())
}

/// The trimmed text of the file `name` in `root`; empty without it.
fn text(root: &Path, name: &str) -> String {
    let text = std::fs::read_to_string(root.join(name)).unwrap_or_default();
    text.trim().to_string()
}

/// The numbers of the jobs in the daemon's job log: one for each job that
/// ended.
fn logged(root: &Path) -> Vec<i64> {
    text(root, "state/jobs.jsonl")
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|job| job["id"].as_i64())
        .collect()
}

#[test]
fn a_daemon_that_starts_gives_job_numbers_above_every_number_given_before() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let socket = root.join("sock");
    let mut daemon = serve(&root);
    until("the daemon's socket", || listens(&socket));
    // The first job writes its number and runs until the file `go` is
    // there or the test's directory is gone. The `sleep 0.01` paces the
    // loop; no assertion waits on it.
    let note = r#"echo "$SLOT_JOB" > "$d/first""#;
    let wait = r#"until [ -e "$d/go" ] || [ ! -d "$d" ]; do sleep 0.01; done"#;
    let mut first = job(&root, &format!("{note}; {wait}"));
    until("the first job to start", || {
        !text(&root, "first").is_empty()
    });
    assert_eq!(text(&root, "first"), "1");
    // The state directory has the number while the job runs, and the job
    // log has no line of it: the log gets a job when it ended.
    let kept: i64 = text(&root, "state/last-job-id").parse().unwrap();
    assert_eq!(kept, 1);
    daemon.kill();
    // The client of the first job ends here: one that had not read yet
    // that its job started would send the job to the next daemon.
    first.kill();
    assert!(logged(&root).is_empty(), "{:?}", logged(&root));
    std::fs::write(root.join("go"), "").unwrap();
    // The daemon that starts in the same state directory gives the next
    // job the next number.
    std::fs::remove_file(&socket).unwrap();
    let _daemon = serve(&root);
    until("the socket of the second daemon", || listens(&socket));
    let mut second = job(&root, r#"echo "$SLOT_JOB" > "$d/second""#);
    assert!(second.ended("the second job").success());
    assert_eq!(text(&root, "second"), "2");
    assert_eq!(logged(&root), [2]);
    let kept: i64 = text(&root, "state/last-job-id").parse().unwrap();
    assert_eq!(kept, 2);
}

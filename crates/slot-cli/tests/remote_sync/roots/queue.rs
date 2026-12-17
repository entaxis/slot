//! A root that a live job of this machine landed on the node with other
//! files holds back the job that would land its own files there: that job
//! waits in the queue, its row queued with the reason, and runs when the
//! path is free. Jobs that land the same files there do not wait for each
//! other, and a job queued first for a path goes first (`sync::Landing`).
//! Each blocking job holds its path until the test writes to its FIFO; a
//! queued job's ssh notes every call made before the job it waits for
//! ended.

use std::io::{BufRead as _, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};

use super::super::node_view::{rows, serve, until};
use super::super::{Daemon, SAME_PATH, SLOT, forced_ssh_with, remote_command};
use super::{node, with_branch_worktree};

/// The checkouts of [`with_branch_worktree`], its node, and the runtime
/// directory every client of the test shares, which holds the landing
/// registry.
struct Bench {
    root: PathBuf,
    a: PathBuf,
    specs: PathBuf,
    wt: PathBuf,
    d: Daemon,
    ssh: PathBuf,
    run: PathBuf,
}

impl Bench {
    fn new(root: &Path) -> Self {
        let (a, specs, wt) = with_branch_worktree(root);
        let (d, ssh) = node(root);
        let run = root.join("run");
        std::fs::create_dir_all(&run).unwrap();
        Self {
            root: root.to_path_buf(),
            a,
            specs,
            wt,
            d,
            ssh,
            run,
        }
    }

    /// `slot ARGV` in `a` through `ssh`, both outputs piped.
    fn spawn(&self, ssh: &Path, argv: &[&str]) -> Command {
        let env = [
            SAME_PATH,
            &[("XDG_RUNTIME_DIR", self.run.to_str().unwrap())],
        ]
        .concat();
        let mut c = remote_command(&self.d, ssh, &self.a, argv, &env);
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        c
    }

    /// A job (`slot ARGS sh -c …`) that prints `held` once it runs, then
    /// waits until the test writes to the FIFO `<root>/<name>`, then
    /// creates `<root>/<name>.ended`; started, and returned once it runs.
    fn holder(&self, args: &[&str], name: &str) -> Held {
        let gate = self.root.join(name);
        let made = Command::new("mkfifo").arg(&gate).status().unwrap();
        assert!(made.success(), "mkfifo {}", gate.display());
        let ended = self.root.join(format!("{name}.ended"));
        let script = format!(
            "echo held; read x < {}; touch {}",
            gate.display(),
            ended.display()
        );
        let argv = [args, &["sh", "-c", &script]].concat();
        let mut child = self.spawn(&self.ssh, &argv).spawn().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.contains("held") {
            line.clear();
            if out.read_line(&mut line).unwrap() == 0 {
                let mut err = String::new();
                child
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut err)
                    .unwrap();
                panic!("the blocking job ended before it ran: {err}");
            }
        }
        Held { child, gate, ended }
    }

    /// An ssh to the node that writes each call made while `ended` does
    /// not exist to `<dir>/early`, `dir` a directory of its own under the
    /// root: `(ssh, early)`.
    fn ssh_after(&self, dir: &str, ended: &Path) -> (PathBuf, PathBuf) {
        let dir = self.root.join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let early = dir.join("early");
        let ssh = forced_ssh_with(
            &dir,
            &self.d,
            &format!(
                "[ -e {} ] || echo \"$*\" >> {}",
                ended.display(),
                early.display()
            ),
            &format!("--same-path-root {}", self.root.display()),
        );
        (ssh, early)
    }
}

/// A started job that holds its path on the node until [`Held::release`].
struct Held {
    child: Child,
    gate: PathBuf,
    ended: PathBuf,
}

impl Held {
    /// Lets the job end; it exits 0.
    fn release(mut self) {
        std::fs::write(&self.gate, "go\n").unwrap();
        let mut err = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        let code = self.child.wait().unwrap().code();
        assert_eq!(code, Some(0), "the blocking job: {err}");
    }
}

/// The next line of `err` that starts with `slot: queued: `, reading past
/// the others; the call's whole stderr when it ends first.
fn queued_line(err: &mut BufReader<ChildStderr>) -> String {
    let mut seen = String::new();
    loop {
        let mut line = String::new();
        assert!(
            err.read_line(&mut line).unwrap() > 0,
            "the call ended without waiting: {seen}"
        );
        if line.starts_with("slot: queued: ") {
            return line.trim_end().to_string();
        }
        seen.push_str(&line);
    }
}

/// The exit code, stdout and the rest of stderr of `child`, whose stderr
/// the test reads through `err`.
fn finish(mut child: Child, mut err: BufReader<ChildStderr>) -> (Option<i32>, String, String) {
    let mut out = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    let mut rest = String::new();
    err.read_to_string(&mut rest).unwrap();
    (child.wait().unwrap().code(), out, rest)
}

/// What a queued job's ssh noted before the job it waited for ended.
fn early(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// A plain job holds `specs` on the node with its own files: a job that
/// would land the files of `wt-specs` there waits, queued on this
/// machine's daemon with the reason in `/api/state` and `slot status`,
/// sends nothing while it waits, and runs once the plain job ended.
#[test]
fn a_root_from_job_waits_while_a_plain_job_holds_the_path_then_runs() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let b = Bench::new(&root);
    let held = b.holder(&[], "plain");
    // The job's row is on a daemon of this machine with a web view.
    let here = root.join("here");
    std::fs::create_dir_all(&here).unwrap();
    let web = serve(&here, "off");
    let (ssh, early_calls) = b.ssh_after("late", &held.ended);
    let job = ["cat", "../specs/spec.txt"];
    let argv = [&["--root-from", "../specs=../wt-specs"][..], &job].concat();
    let mut child = b
        .spawn(&ssh, &argv)
        .env("SLOT_SOCKET", here.join("sock"))
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let why = format!(
        "root {} on node holds the files of {} for the job of pid {} on this machine",
        b.specs.display(),
        b.specs.display(),
        held.child.id()
    );
    assert_eq!(
        queued_line(&mut err),
        format!(
            "slot: queued: {why}; this job lands the files of {} there after it",
            b.wt.display()
        )
    );
    assert!(
        until(|| rows(&web.http, &job)
            .iter()
            .any(|r| r["state"] == "queued" && r["wait_reason"] == why.as_str())),
        "not queued with the reason: {:?}",
        rows(&web.http, &job)
    );
    let status = Command::new(SLOT)
        .args(["status", "--http", &web.http])
        .env_remove("SLOT_JOB")
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&status.stdout);
    assert!(shown.contains("queued for a root on node"), "{shown}");
    assert!(shown.contains(&format!("waiting: {why}")), "{shown}");
    assert_eq!(early(&early_calls), "", "sent while it waited");
    held.release();
    let (code, out, rest) = finish(child, err);
    assert_eq!(code, Some(0), "{rest}");
    assert_eq!(out, "the branch spec\n", "{rest}");
    assert_eq!(early(&early_calls), "", "sent before the plain job ended");
}

/// The reverse: while a `--root-from` job holds `specs` with the files of
/// `wt-specs`, a plain job of the tree waits and sends nothing until that
/// job ended.
#[test]
fn a_plain_job_waits_behind_a_running_root_from_job() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let b = Bench::new(&root);
    let held = b.holder(&["--root-from", "../specs=../wt-specs"], "replaced");
    let (ssh, early_calls) = b.ssh_after("late", &held.ended);
    let mut child = b.spawn(&ssh, &["echo", "ran"]).spawn().unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    assert_eq!(
        queued_line(&mut err),
        format!(
            "slot: queued: root {} on node holds the files of {} for the job of pid {} on this \
             machine; this job lands the files of {} there after it",
            b.specs.display(),
            b.wt.display(),
            held.child.id(),
            b.specs.display()
        )
    );
    held.release();
    let (code, out, rest) = finish(child, err);
    assert_eq!(code, Some(0), "{rest}");
    assert_eq!(out, "ran\n", "{rest}");
    assert_eq!(
        early(&early_calls),
        "",
        "sent while the --root-from job ran"
    );
}

/// Two jobs that land the same files at `specs` do not wait for each
/// other: the second syncs while the first still holds the path.
#[test]
fn jobs_that_land_the_same_files_do_not_wait_for_each_other() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let b = Bench::new(&root);
    let args = ["--root-from", "../specs=../wt-specs"];
    let held = b.holder(&args, "first");
    let argv = [&args[..], &["echo", "second"]].concat();
    let mut child = b.spawn(&b.ssh, &argv).spawn().unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let synced = format!("(root {}, files of {})", b.specs.display(), b.wt.display());
    let mut seen = String::new();
    while !seen.contains(&synced) {
        let mut line = String::new();
        assert!(err.read_line(&mut line).unwrap() > 0, "{seen}");
        assert!(!line.starts_with("slot: queued: "), "it waited: {line}");
        seen.push_str(&line);
    }
    held.release();
    let (code, out, rest) = finish(child, err);
    assert_eq!(code, Some(0), "{seen}{rest}");
    assert_eq!(out, "second\n", "{seen}{rest}");
}

/// No job is passed over: a plain job holds `specs`, a `--root-from` job
/// queues behind it, and a later plain job, whose files are those the path
/// holds, queues behind the `--root-from` job, which goes first; the later
/// job sends nothing until the `--root-from` job ended.
#[test]
fn a_job_queued_first_for_a_path_goes_before_later_jobs() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let b = Bench::new(&root);
    let plain = b.holder(&[], "plain");
    // The `--root-from` job, queued behind the plain one; it blocks too
    // once it runs.
    let gate = root.join("replaced");
    let made = Command::new("mkfifo").arg(&gate).status().unwrap();
    assert!(made.success());
    let ended = root.join("replaced.ended");
    let script = format!(
        "echo held; read x < {}; touch {}",
        gate.display(),
        ended.display()
    );
    let argv = [
        "--root-from",
        "../specs=../wt-specs",
        "sh",
        "-c",
        script.as_str(),
    ];
    let mut first = b.spawn(&b.ssh, &argv).spawn().unwrap();
    let mut first_err = BufReader::new(first.stderr.take().unwrap());
    let behind_plain = queued_line(&mut first_err);
    assert!(
        behind_plain.contains(&format!("for the job of pid {} ", plain.child.id())),
        "{behind_plain}"
    );
    // The later plain job queues behind the `--root-from` job, not beside
    // the plain one.
    let (ssh, early_calls) = b.ssh_after("late", &ended);
    let mut later = b.spawn(&ssh, &["echo", "later"]).spawn().unwrap();
    let mut later_err = BufReader::new(later.stderr.take().unwrap());
    let tail = format!(
        "; this job lands the files of {} there after it",
        b.specs.display()
    );
    assert_eq!(
        queued_line(&mut later_err),
        format!(
            "slot: queued: root {} on node goes first to the job of pid {} on this machine, \
             queued to land the files of {} there{tail}",
            b.specs.display(),
            first.id(),
            b.wt.display()
        )
    );
    plain.release();
    // The `--root-from` job runs; the later job still waits, now for it.
    let mut out = BufReader::new(first.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert_eq!(line, "held\n");
    assert_eq!(
        queued_line(&mut later_err),
        format!(
            "slot: queued: root {} on node holds the files of {} for the job of pid {} on this \
             machine{tail}",
            b.specs.display(),
            b.wt.display(),
            first.id()
        )
    );
    std::fs::write(&gate, "go\n").unwrap();
    let mut rest = String::new();
    first_err.read_to_string(&mut rest).unwrap();
    assert_eq!(first.wait().unwrap().code(), Some(0), "{rest}");
    let (code, out, rest) = finish(later, later_err);
    assert_eq!(code, Some(0), "{rest}");
    assert_eq!(out, "later\n", "{rest}");
    assert_eq!(
        early(&early_calls),
        "",
        "sent before the --root-from job ended"
    );
}

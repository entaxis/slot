//! A root that a live job of this machine landed on the node with other
//! files holds back the job that would land its own files there: that job
//! waits in the queue, its row queued with the reason, and runs when the
//! path is free. Jobs that land the same files there do not wait for each
//! other, and a job queued first for a path goes first (`sync::Landing`).
//! Each blocking job holds its path until the test writes to its FIFO; a
//! queued job's ssh notes every call made before the job it waits for
//! ended.
//!
//! That queue is the case of a node whose daemon binds no root. A daemon
//! with a tree view binds a replaced root at its path for the job alone,
//! from its replacement's copy at the replacement's own path: the root's
//! copy stays, and no job waits for another (the tests at the end).

use std::io::{BufRead as _, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::time::{Duration, Instant};

use super::super::node_view::{rows, serve, until};
use super::super::{Daemon, SAME_PATH, SLOT, forced_ssh_with, git, remote_command};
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

    /// [`Bench::new`] on a node whose daemon has a tree view, and so binds a
    /// replaced root for a job, with three slots; `None` with the reason
    /// printed where `bwrap` cannot make a mount namespace here.
    fn binding(root: &Path, test: &str) -> Option<Self> {
        let view = root.join("view");
        std::fs::create_dir_all(&view).unwrap();
        let probe = Command::new("bwrap")
            .args(["--dev-bind", "/", "/", "--tmpfs"])
            .arg(&view)
            .args(["--", "true"])
            .output();
        if !probe.is_ok_and(|o| o.status.success()) {
            eprintln!("{test}: skipped: bwrap cannot make a mount namespace here");
            return None;
        }
        let (a, specs, wt) = with_branch_worktree(root);
        let d = Daemon::start_tokens(
            3,
            &[
                "--same-path-root".as_ref(),
                root.as_os_str(),
                "--tree-view".as_ref(),
                view.as_os_str(),
            ],
        );
        let ssh = forced_ssh_with(
            root,
            &d,
            "",
            &format!("--same-path-root {}", root.display()),
        );
        let run = root.join("run");
        std::fs::create_dir_all(&run).unwrap();
        Some(Self {
            root: root.to_path_buf(),
            a,
            specs,
            wt,
            d,
            ssh,
            run,
        })
    }

    /// A second worktree of `specs`, `wt-other`, on a branch of its own
    /// whose `spec.txt` reads `the other spec`.
    fn other_worktree(&self) -> PathBuf {
        let wt = self.root.join("wt-other");
        git(
            &self.specs,
            &["worktree", "add", "-q", "-b", "other", wt.to_str().unwrap()],
        );
        std::fs::write(wt.join("spec.txt"), "the other spec\n").unwrap();
        git(&wt, &["commit", "-qam", "other"]);
        wt
    }

    /// A job (`slot ARGS sh -c …`) that prints what `../specs/spec.txt`
    /// reads, then `held`, waits until the test writes to the FIFO
    /// `<root>/<name>`, then prints the file again; started, and returned
    /// once it printed `held`.
    fn reader(&self, args: &[&str], name: &str) -> Reading {
        let gate = self.root.join(name);
        let made = Command::new("mkfifo").arg(&gate).status().unwrap();
        assert!(made.success(), "mkfifo {}", gate.display());
        let script = format!(
            "cat ../specs/spec.txt; echo held; read x < {}; cat ../specs/spec.txt",
            gate.display()
        );
        let argv = [args, &["sh", "-c", &script]].concat();
        let mut child = self.spawn(&self.ssh, &argv).spawn().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut first = String::new();
        while !first.ends_with("held\n") {
            if out.read_line(&mut first).unwrap() == 0 {
                let mut err = String::new();
                child
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut err)
                    .unwrap();
                panic!("the job ended before it ran: {first}{err}");
            }
        }
        Reading {
            child,
            gate,
            out,
            first,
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

/// A started [`Bench::reader`] job: what it printed before `held` came, and
/// the rest once [`Reading::release`] let it end.
struct Reading {
    child: Child,
    gate: PathBuf,
    out: BufReader<std::process::ChildStdout>,
    /// Its output up to and with `held`.
    first: String,
}

impl Reading {
    /// Lets the job end, checks that it exits 0, and returns its output
    /// after `held` and its stderr.
    fn release(mut self) -> (String, String) {
        std::fs::write(&self.gate, "go\n").unwrap();
        let mut rest = String::new();
        self.out.read_to_string(&mut rest).unwrap();
        let mut err = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        let code = self.child.wait().unwrap().code();
        assert_eq!(code, Some(0), "the held job: {err}");
        (rest, err)
    }
}

/// The output of `c`, a call that must end within 30 s; `None` when it is
/// still running then (it waits for another job), after it was killed.
fn ended_within(mut c: Command) -> Option<std::process::Output> {
    let mut child = c.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Some(child.wait_with_output().unwrap())
}

/// The next line of `err` that starts with `slot: queued: `, reading past
/// the others; the call's whole stderr when it ends first.
fn queued_line(err: &mut BufReader<ChildStderr>) -> String {
    queued_after(err).1
}

/// [`queued_line`], and the lines of `err` read before it.
fn queued_after(err: &mut BufReader<ChildStderr>) -> (String, String) {
    let mut seen = String::new();
    loop {
        let mut line = String::new();
        assert!(
            err.read_line(&mut line).unwrap() > 0,
            "the call ended without waiting: {seen}"
        );
        if line.starts_with("slot: queued: ") {
            return (seen, line.trim_end().to_string());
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

/// What a queued job's ssh noted before the job it waited for ended, but
/// for the question a `--root-from` job asks the node before it syncs,
/// whether its daemon binds the root (`slot proxy`, with no file sent):
/// `(sent, questions)`.
fn early(path: &Path) -> (String, usize) {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut sent = String::new();
    let mut asked = 0;
    for l in text.lines() {
        if l.ends_with(" proxy") {
            asked += 1;
        } else {
            sent.push_str(l);
            sent.push('\n');
        }
    }
    (sent, asked)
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
    // The node's daemon has no tree view and binds no root: the client
    // says so, and the files land at the root's own path after the wait.
    let (before, line) = queued_after(&mut err);
    assert!(
        before.contains(&format!(
            "slot: --root-from: root {} gets the files of {} at its own path on node, and \
             jobs that use it there wait for this one: node binds no root (this daemon runs \
             without a tree view",
            b.specs.display(),
            b.wt.display()
        )),
        "{before}"
    );
    assert_eq!(
        line,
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
    assert_eq!(
        early(&early_calls),
        (String::new(), 1),
        "sent while it waited"
    );
    held.release();
    let (code, out, rest) = finish(child, err);
    assert_eq!(code, Some(0), "{rest}");
    assert_eq!(out, "the branch spec\n", "{rest}");
    assert_eq!(
        early(&early_calls),
        (String::new(), 1),
        "sent before the plain job ended"
    );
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
        (String::new(), 0),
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
        (String::new(), 0),
        "sent before the --root-from job ended"
    );
}

/// The record line of the node's job whose command is `argv`.
fn record(d: &Daemon, argv: &[&str]) -> String {
    let want = super::super::super::serde_like(argv);
    assert!(
        super::super::super::wait_for(|| d.logged(argv) == 1),
        "no record of {argv:?} on the node"
    );
    std::fs::read_to_string(d.dir.path().join("state/jobs.jsonl"))
        .unwrap()
        .lines()
        .find(|l| l.contains(&want))
        .unwrap()
        .to_string()
}

/// On a node that binds a replaced root, a plain job and a `--root-from`
/// job of one tree run at once, in both orders, and neither waits for a
/// root: while the plain job runs, the `--root-from` job syncs the
/// worktree to its own path, sees its files at `../specs` and ends; the
/// node's copy of `specs` keeps its own files all along, and the plain job
/// still reads them when it goes on. The other way round, a plain job reads
/// `specs`' own files while a `--root-from` job runs, which still reads the
/// worktree's when it goes on. The record marks the root `bound`.
#[test]
fn a_root_from_job_and_a_plain_job_on_one_root_run_at_once_where_the_node_binds_it() {
    let test = "a_root_from_job_and_a_plain_job_on_one_root_run_at_once_where_the_node_binds_it";
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let Some(b) = Bench::binding(&root, test) else {
        return;
    };
    let replace = ["--root-from", "../specs=../wt-specs"];

    let plain = b.reader(&[], "plain");
    assert_eq!(plain.first, "the spec\nheld\n");
    let job = ["cat", "../specs/spec.txt"];
    let out = ended_within(b.spawn(&b.ssh, &[&replace[..], &job].concat()));
    let out = out.expect("the --root-from job waited for the plain job");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "the branch spec\n",
        "{err}"
    );
    assert!(!err.contains("slot: queued: "), "it waited: {err}");
    assert!(
        err.contains(&format!(
            "(root {}, files of {} at their own path, bound at the root's for this job)",
            b.specs.display(),
            b.wt.display()
        )),
        "{err}"
    );
    assert!(
        err.contains(&format!(
            "slot: root {} has the files of {} for this job alone",
            b.specs.display(),
            b.wt.display()
        )),
        "{err}"
    );
    // This test's node is this machine: the root's copy there kept its
    // own files, and the worktree's copy is at the worktree's path.
    assert_eq!(
        std::fs::read_to_string(b.specs.join("spec.txt")).unwrap(),
        "the spec\n"
    );
    let line = record(&b.d, &job);
    assert!(
        line.contains(&format!(
            "\"root_from\":[{{\"path\":\"{}\",\"from\":\"{}\",\"bound\":true}}]",
            b.specs.display(),
            b.wt.display()
        )),
        "{line}"
    );
    let (rest, err) = plain.release();
    assert_eq!(rest, "the spec\n", "{err}");

    let replaced = b.reader(&replace, "replaced");
    assert_eq!(replaced.first, "the branch spec\nheld\n");
    let job = ["cat", "../specs/./spec.txt"];
    let out = ended_within(b.spawn(&b.ssh, &job));
    let out = out.expect("the plain job waited for the --root-from job");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "the spec\n", "{err}");
    assert!(!err.contains("slot: queued: "), "it waited: {err}");
    let (rest, err) = replaced.release();
    assert_eq!(rest, "the branch spec\n", "{err}");
}

/// A cargo job in the node's tree view (its tree `a` and `specs` beside
/// each other) whose root `--root-from` binds reads the worktree's files at
/// the root's place in the view while a plain job runs, and its output
/// names the root by its own path. The cargo here is a script.
#[test]
fn in_a_tree_view_a_cargo_job_reads_a_bound_root_at_its_place() {
    let test = "in_a_tree_view_a_cargo_job_reads_a_bound_root_at_its_place";
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let Some(b) = Bench::binding(&root, test) else {
        return;
    };
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let cargo = bin.join("cargo");
    super::super::script(&cargo, "cat ../specs/spec.txt; cd ../specs && pwd");
    let plain = b.reader(&[], "plain");
    let call = [
        "--root-from",
        "../specs=../wt-specs",
        cargo.to_str().unwrap(),
        "locate",
    ];
    let out = ended_within(b.spawn(&b.ssh, &call));
    let out = out.expect("the --root-from job waited for the plain job");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("the branch spec\n{}\n", b.specs.display()),
        "{err}"
    );
    assert!(!err.contains("tree view not used"), "{err}");
    let line = record(&b.d, &[cargo.to_str().unwrap(), "locate"]);
    assert!(line.contains("\"view\":"), "{line}");
    assert!(line.contains("\"bound\":true"), "{line}");
    let (rest, err) = plain.release();
    assert_eq!(rest, "the spec\n", "{err}");
}

/// On a node that binds a replaced root, two `--root-from` jobs that give
/// one root the files of two worktrees run at once, and each reads its
/// own: the second ends while the first runs, and the first still reads
/// its worktree's files after it. Neither changes the node's copy of the
/// root.
#[test]
fn two_root_from_jobs_with_different_trees_run_at_once_each_with_its_own() {
    let test = "two_root_from_jobs_with_different_trees_run_at_once_each_with_its_own";
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let Some(b) = Bench::binding(&root, test) else {
        return;
    };
    let other = b.other_worktree();
    let first = b.reader(&["--root-from", "../specs=../wt-specs"], "first");
    assert_eq!(first.first, "the branch spec\nheld\n");
    let job = ["cat", "../specs/spec.txt"];
    let call = [&["--root-from", "../specs=../wt-other"][..], &job].concat();
    let out = ended_within(b.spawn(&b.ssh, &call));
    let out = out.expect("the second --root-from job waited for the first");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "the other spec\n",
        "{err}"
    );
    assert!(!err.contains("slot: queued: "), "it waited: {err}");
    let line = record(&b.d, &job);
    assert!(
        line.contains(&format!("\"from\":\"{}\",\"bound\":true", other.display())),
        "{line}"
    );
    let (rest, err) = first.release();
    assert_eq!(rest, "the branch spec\n", "{err}");
    assert_eq!(
        std::fs::read_to_string(b.specs.join("spec.txt")).unwrap(),
        "the spec\n"
    );
}

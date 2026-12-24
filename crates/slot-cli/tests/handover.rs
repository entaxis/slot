//! `systemctl --user reload slot` with jobs running: the daemon re-executes
//! at once and the new process keeps every running and queued job, its
//! output, its slots and its client (`docs/design.md` § 15.2).

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SLOT: &str = env!("CARGO_BIN_EXE_slot");
const O_NONBLOCK: i32 = 0o4000;
const MIN_LINES: usize = 20;

struct Daemon {
    child: Child,
    dir: tempfile::TempDir,
}

impl Daemon {
    fn start(tokens: usize, env: &[(&str, &str)]) -> Self {
        Self::start_with_http(tokens, env, "off")
    }

    fn start_with_http(tokens: usize, env: &[(&str, &str)], addr: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let log = std::fs::File::create(dir.path().join("daemon.log")).unwrap();
        let mut cmd = Command::new(SLOT);
        cmd.env("SLOT_CLUSTER_FILE", "off");
        cmd.args(["serve", "--http", addr, "--cpu-quota", "false"])
            .args(["--tokens", &tokens.to_string()])
            .args(["--cpu-weight", "0", "--evict-below", "0"])
            .args(["--call-headroom", "0", "--sccache-watch", "false"])
            .args(["--min-free-disk", "0", "--min-free-memory", "0"])
            .arg("--socket")
            .arg(dir.path().join("sock"))
            .arg("--state-dir")
            .arg(dir.path().join("state"))
            .env_remove("SLOT_JOB")
            .stdout(Stdio::null())
            .stderr(log);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = cmd.spawn().unwrap();
        let d = Self { child, dir };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !d.socket().exists() {
            assert!(
                Instant::now() < deadline,
                "daemon did not start: {}",
                d.log()
            );
            // The poll interval of a bounded wait.
            std::thread::sleep(Duration::from_millis(20));
        }
        d
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("sock")
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("daemon.log")).unwrap_or_default()
    }

    fn reload(&self) {
        nix_kill(self.child.id(), "HUP");
    }

    fn client(&self, script: &str) -> Child {
        Command::new(SLOT)
            .args(["sh", "-c", script])
            .env("SLOT_SOCKET", self.socket())
            .env_remove("SLOT_JOB")
            .env_remove("SLOT_HOST")
            // A node the caller of the tests named and the mark of its
            // route are not a test's, here and in every client below: a
            // client with a node named and no `SLOT_HOST` runs nothing.
            .env_remove("SLOT_NODE")
            .env_remove("SLOT_PLACED")
            .current_dir(self.dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Tokens in the FIFO: taken non-blocking and written back.
    fn free_tokens(&self) -> usize {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(O_NONBLOCK)
            .open(self.state().join("jobserver.fifo"))
            .unwrap();
        let mut buf = [0u8; 4096];
        let n = f.read(&mut buf).unwrap_or(0);
        f.write_all(&buf[..n]).unwrap();
        n
    }

    /// Child processes of the daemon: the jobs it started.
    fn children(&self) -> usize {
        let pid = self.child.id();
        std::fs::read_dir(format!("/proc/{pid}/task")).map_or(0, |d| {
            d.flatten()
                .map(|t| {
                    std::fs::read_to_string(t.path().join("children"))
                        .unwrap_or_default()
                        .split_whitespace()
                        .count()
                })
                .sum()
        })
    }

    /// Open sockets of the daemon: the listener, and two per client (its
    /// connection and the duplicate a handover passes on).
    fn sockets(&self) -> usize {
        let pid = self.child.id();
        std::fs::read_dir(format!("/proc/{pid}/fd")).map_or(0, |d| {
            d.flatten()
                .filter(|f| {
                    std::fs::read_link(f.path())
                        .is_ok_and(|l| l.to_string_lossy().starts_with("socket:"))
                })
                .count()
        })
    }

    /// Waits until `ok` holds; the condition, not a fixed sleep, so a
    /// loaded machine only makes the test slower.
    fn wait_until(&self, what: &str, within: Duration, ok: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + within;
        while !ok(self) {
            assert!(
                Instant::now() < deadline,
                "{what} within {within:?}:\n{}",
                self.log()
            );
            // The poll interval of a bounded wait.
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn logged(&self, needle: &str) -> Vec<(i64, i32)> {
        std::fs::read_to_string(self.state().join("jobs.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains(needle))
            .map(|l| (field(l, "\"id\":"), field(l, "\"exit\":") as i32))
            .collect()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn nix_kill(pid: u32, sig: &str) {
    let ok = Command::new("kill")
        .args([format!("-{sig}"), pid.to_string()])
        .status()
        .unwrap()
        .success();
    assert!(ok, "kill -{sig} {pid}");
}

fn field(line: &str, key: &str) -> i64 {
    let rest = &line[line.find(key).unwrap() + key.len()..];
    let end = rest.find([',', '}']).unwrap();
    rest[..end].trim().parse().unwrap()
}

/// A job that makes the file `<tag>started`, then prints a numbered line
/// every 10 ms until the file `release` exists in its directory and it
/// printed at least [`MIN_LINES`], then `<tag>end`, and exits `code`. It
/// runs through every reload the test sends before the release, so its
/// output crosses each handover. The `sleep 0.01` paces the output until
/// the release; no assertion waits on it.
fn counter(tag: &str, code: i32) -> String {
    format!(
        ": > {tag}started; i=0; while [ $i -lt {MIN_LINES} ] || [ ! -e release ]; do \
         echo {tag}$i; i=$((i+1)); [ -e release ] || sleep 0.01; done; echo {tag}end; \
         exit {code}"
    )
}

/// Counters that have started: the files `*started` in the directory.
fn started(d: &Daemon) -> usize {
    std::fs::read_dir(d.dir.path()).map_or(0, |dir| {
        dir.flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with("started"))
            .count()
    })
}

/// Whether `out` is a counter's whole output: `<tag>0` up to `<tag>n` with
/// no line lost or doubled, at least [`MIN_LINES`] of them, then `<tag>end`.
fn counted(tag: &str, out: &str) -> Result<usize, String> {
    let lines: Vec<&str> = out.lines().collect();
    let Some((last, numbered)) = lines.split_last() else {
        return Err("no output".into());
    };
    if *last != format!("{tag}end") || !out.ends_with('\n') {
        return Err(format!("does not end with {tag}end"));
    }
    for (i, l) in numbered.iter().enumerate() {
        if *l != format!("{tag}{i}") {
            return Err(format!("line {i} is {l:?}"));
        }
    }
    if numbered.len() < MIN_LINES {
        return Err(format!("{} lines, fewer than {MIN_LINES}", numbered.len()));
    }
    Ok(numbered.len())
}

/// Lets every counter of the test end.
fn release(d: &Daemon) {
    std::fs::write(d.dir.path().join("release"), []).unwrap();
}

fn wait_all(clients: Vec<(String, Child)>, within: Duration) -> Vec<(String, i32, String, String)> {
    let deadline = Instant::now() + within;
    let mut out = Vec::new();
    for (tag, mut c) in clients {
        loop {
            if c.try_wait().unwrap().is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "client {tag} did not end");
            // The poll interval of a bounded wait.
            std::thread::sleep(Duration::from_millis(50));
        }
        let o = c.wait_with_output().unwrap();
        out.push((
            tag,
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        ));
    }
    out
}

fn http_get(addr: SocketAddr, path: &str) -> Option<BufReader<TcpStream>> {
    // Each read may take this long on a loaded host; a slower answer is a
    // failed call, which the callers poll again or report.
    let timeout = Duration::from_secs(5);
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    if !line.starts_with("HTTP/1.1 200 ") {
        return None;
    }
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if line == "\r\n" {
            return Some(reader);
        }
    }
}

fn dashboard_ticks(addr: SocketAddr) -> Option<Vec<serde_json::Value>> {
    serde_json::from_reader(http_get(addr, "/api/history")?).ok()
}

fn dashboard_output_contains(addr: SocketAddr, id: i64, marker: &str) -> bool {
    http_get(addr, &format!("/api/jobs/{id}/output")).is_some_and(|reader| {
        reader
            .lines()
            .map_while(Result::ok)
            .any(|l| l.contains(marker))
    })
}

#[test]
fn chart_history_reads_persisted_cpu_and_queue_windows() {
    let bind = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = bind.local_addr().unwrap();
    drop(bind);
    let d = Daemon::start_with_http(2, &[], &addr.to_string());
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let first = serde_json::json!({"t":now-60_000,"host_cores":12.25,"waiting":4.2,"n":10});
    let second = serde_json::json!({"t":now-20_000,"host_cores":9.75,"waiting":1.5,"n":10});
    {
        let mut log = std::fs::File::create(d.state().join("census.jsonl")).unwrap();
        let too_old =
            serde_json::json!({"t":now-6*3_600_000-60_000,"host_cores":4.0,"waiting":1.0,"n":10});
        writeln!(log, "{too_old}\n{second}").unwrap();
        // An invalid line wider than the initial tail forces another read;
        // the complete in-range row before it must still be found.
        log.write_all(&vec![b'x'; 1 << 20]).unwrap();
        writeln!(log, "\n{{\"t\":{now},\"event\":\"tokens_restored\"}}").unwrap();
        writeln!(log, "{first}").unwrap();
        let unfinished = serde_json::json!({"t":now,"host_cores":8.0,"waiting":2.0,"n":10});
        write!(log, "{unfinished}").unwrap();
    }
    d.wait_until("chart history API", Duration::from_secs(2), |_| {
        http_get(addr, "/api/chart-history").is_some()
    });
    let samples: serde_json::Value =
        serde_json::from_reader(http_get(addr, "/api/chart-history").unwrap()).unwrap();
    assert_eq!(samples, serde_json::json!([first, second]));
}

#[test]
fn reload_keeps_dashboard_history_and_output() {
    let bind = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = bind.local_addr().unwrap();
    drop(bind);
    let d = Daemon::start_with_http(2, &[], &addr.to_string());
    let completed = d.client("echo finished-before-reload");
    let done = wait_all(vec![("finished".into(), completed)], Duration::from_secs(5));
    assert_eq!(done[0].1, 0);
    let finished_id = d.logged("echo finished-before-reload")[0].0;
    // The job polls for the file `release` the test writes, at most 25 s.
    let running = d.client(
        "echo running-before-reload; echo stderr-before-reload >&2; \
         i=0; while [ ! -e release ] && [ $i -lt 250 ]; do sleep 0.1; i=$((i+1)); done; \
         test -e release && echo running-after-reload",
    );
    let running_id = finished_id + 1;
    d.wait_until("original dashboard output", Duration::from_secs(6), |_| {
        dashboard_ticks(addr).is_some_and(|ticks| !ticks.is_empty())
            && dashboard_output_contains(addr, running_id, "running-before-reload")
            && dashboard_output_contains(addr, running_id, "stderr-before-reload")
    });
    let before = dashboard_ticks(addr).unwrap();
    assert_eq!(
        before.first().and_then(|t| t["type"].as_str()),
        Some("tick")
    );

    d.reload();
    d.wait_until("running job handed over", Duration::from_secs(6), |d| {
        d.log().contains("took over 1 running")
            && dashboard_ticks(addr).is_some_and(|after| after.starts_with(&before))
    });
    assert!(dashboard_output_contains(
        addr,
        finished_id,
        "finished-before-reload"
    ));
    assert!(dashboard_output_contains(
        addr,
        running_id,
        "running-before-reload"
    ));
    assert!(dashboard_output_contains(
        addr,
        running_id,
        "stderr-before-reload"
    ));

    std::fs::write(d.dir.path().join("release"), []).unwrap();
    let done = wait_all(vec![("running".into(), running)], Duration::from_secs(6));
    assert_eq!(done[0].1, 0);
    assert!(dashboard_output_contains(
        addr,
        running_id,
        "running-before-reload"
    ));
    assert!(dashboard_output_contains(
        addr,
        running_id,
        "running-after-reload"
    ));
}

#[test]
fn reloads_keep_running_and_queued_jobs_their_output_and_slots() {
    let d = Daemon::start(20, &[]);
    let pid = d.child.id();
    assert_eq!(d.free_tokens(), 20);
    let mut clients = Vec::new();
    for i in 0..40 {
        let tag = format!("j{i}-");
        clients.push((tag.clone(), d.client(&counter(&tag, 7))));
    }
    // A child of the daemon is counted from its fork; the daemon lists its
    // pid only once the spawn returned, and a reload before that ends in the
    // bounded hold. A counter that made its file runs its script.
    d.wait_until(
        "20 jobs running and 40 clients connected",
        Duration::from_secs(30),
        |d| d.children() == 20 && started(d) == 20 && d.sockets() > 40,
    );
    d.reload();
    d.wait_until("the first handover", Duration::from_secs(20), |d| {
        d.log().contains("took over")
    });
    d.reload();
    d.wait_until("the second handover", Duration::from_secs(20), |d| {
        d.log().matches("took over").count() >= 2
    });
    release(&d);
    let done = wait_all(clients, Duration::from_secs(40));
    let log = d.log();
    assert!(
        log.matches("handing ").count() >= 2,
        "two handovers expected:\n{log}"
    );
    // A client counted in `sockets()` may not be queued yet when the first
    // reload comes, so the count queued varies; what is handed over must be
    // what the next binary takes over, in each handover.
    let counts = |prefix: &str, nth: usize| {
        let (at, _) = log
            .match_indices(prefix)
            .nth(nth)
            .unwrap_or_else(|| panic!("{prefix} #{}:\n{log}", nth + 1));
        let n: Vec<usize> = log[at + prefix.len()..]
            .split_whitespace()
            .take(4)
            .filter_map(|w| w.parse().ok())
            .collect();
        (n[0], n[1])
    };
    let (running, queued) = counts("handing ", 0);
    assert_eq!((running, queued), counts("took over ", 0), "{log}");
    assert_eq!(running, 20, "{log}");
    assert!(queued > 0, "nothing queued at the first reload:\n{log}");
    // No job ends before the release, so the second handover carries every
    // running job and every queued one, also a queued job whose task in the
    // image that took it over had not run yet.
    let (running2, queued2) = counts("handing ", 1);
    assert_eq!((running2, queued2), counts("took over ", 1), "{log}");
    assert_eq!(running2, 20, "the second handover:\n{log}");
    assert!(queued2 >= queued, "the second handover:\n{log}");
    assert!(!log.contains("reconciled"), "tokens went missing:\n{log}");
    for (tag, code, out, err) in &done {
        assert_eq!(*code, 7, "client {tag}: {err}");
        if let Err(e) = counted(tag, out) {
            panic!("client {tag}: {e}:\n{out}\nstderr:\n{err}");
        }
    }
    assert_eq!(d.child.id(), pid);
    let jobs = d.logged("echo j");
    let ids: BTreeSet<i64> = jobs.iter().map(|(id, _)| *id).collect();
    assert_eq!(jobs.len(), 40, "jobs logged: {jobs:?}");
    assert_eq!(ids.len(), 40, "a job logged twice: {jobs:?}");
    assert!(jobs.iter().all(|(_, exit)| *exit == 7), "{jobs:?}");
    d.wait_until("every slot back", Duration::from_secs(10), |d| {
        d.free_tokens() == 20
    });
}

/// The count of queued jobs `slot status` shows, read from the daemon's
/// web address.
fn queued(addr: SocketAddr) -> usize {
    let o = Command::new(SLOT)
        .args(["status", "--http", &addr.to_string()])
        .output()
        .unwrap();
    let s = String::from_utf8_lossy(&o.stdout);
    s.lines()
        .next()
        .unwrap_or_default()
        .split(',')
        .find_map(|p| p.trim().strip_suffix(" queued")?.parse().ok())
        .unwrap_or(0)
}

#[test]
fn a_second_reload_right_after_a_handover_keeps_every_queued_job() {
    let bind = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = bind.local_addr().unwrap();
    drop(bind);
    let d = Daemon::start_with_http(
        4,
        &[("SLOT_TEST_ADOPT_DELAY_MS", "1500")],
        &addr.to_string(),
    );
    let mut clients = Vec::new();
    for i in 0..28 {
        let tag = format!("q{i}-");
        clients.push((tag.clone(), d.client(&counter(&tag, 5))));
    }
    d.wait_until("4 running and 24 queued", Duration::from_secs(30), |d| {
        d.children() == 4 && started(d) == 4 && queued(addr) == 24
    });
    d.reload();
    d.wait_until("the first handover", Duration::from_secs(20), |d| {
        d.log().contains("took over")
    });
    // No pause: the queued jobs' tasks in the new image may not have run.
    d.reload();
    d.wait_until("the second handover", Duration::from_secs(20), |d| {
        d.log().matches("took over").count() >= 2
    });
    let log = d.log();
    let counts = |prefix: &str, nth: usize| {
        let (at, _) = log
            .match_indices(prefix)
            .nth(nth)
            .unwrap_or_else(|| panic!("{prefix} #{}:\n{log}", nth + 1));
        let n: Vec<usize> = log[at + prefix.len()..]
            .split_whitespace()
            .take(4)
            .filter_map(|w| w.parse().ok())
            .collect();
        (n[0], n[1])
    };
    assert_eq!(counts("handing ", 0), (4, 24), "{log}");
    assert_eq!(
        counts("handing ", 1),
        (4, 24),
        "the second handover:\n{log}"
    );
    release(&d);
    let done = wait_all(clients, Duration::from_secs(40));
    for (tag, code, out, err) in &done {
        assert_eq!(*code, 5, "client {tag}: {err}");
        assert!(
            !err.contains("resubmitting"),
            "client {tag} resubmitted: {err}"
        );
        if let Err(e) = counted(tag, out) {
            panic!("client {tag}: {e}:\n{out}\nstderr:\n{err}");
        }
    }
    // Every job keeps the id it was queued with: 28 ids, the first 28.
    let ids: BTreeSet<i64> = d.logged("echo q").iter().map(|(id, _)| *id).collect();
    assert_eq!(ids.len(), 28, "{ids:?}");
    assert_eq!(ids.last().copied(), ids.first().map(|f| f + 27), "{ids:?}");
}

/// Requests that arrived before the reload and reach the job table after
/// the handover took it: `SLOT_TEST_ARRIVE_DELAY_MS` holds each for longer
/// than the handover takes, so on every run its job is in no table when the
/// image changes. The next image queues both and their clients end with
/// their jobs' exit codes. Before, the job was queued in the image that
/// ended and its client waited for good.
#[test]
fn a_request_that_finds_the_job_table_taken_runs_in_the_next_image() {
    let d = Daemon::start(2, &[("SLOT_TEST_ARRIVE_DELAY_MS", "60000")]);
    let before = d.sockets();
    let clients = vec![
        ("late".to_string(), d.client("echo one; exit 3")),
        ("later".to_string(), d.client("echo two; exit 4")),
    ];
    d.wait_until("two connections", Duration::from_secs(10), |d| {
        d.sockets() >= before + 4
    });
    d.reload();
    d.wait_until("the handover", Duration::from_secs(20), |d| {
        d.log().contains("took over")
    });
    let log = d.log();
    assert!(
        log.contains("handing 0 running and 2 queued job(s)"),
        "{log}"
    );
    let done = wait_all(clients, Duration::from_secs(20));
    let got: Vec<(i32, &str)> = done.iter().map(|(_, c, o, _)| (*c, o.as_str())).collect();
    assert_eq!(got, [(3, "one\n"), (4, "two\n")], "{log}");
    d.wait_until("both jobs logged", Duration::from_secs(10), |d| {
        d.logged("echo one").len() == 1 && d.logged("echo two").len() == 1
    });
}

#[test]
fn an_unreadable_handover_file_starts_a_plain_daemon() {
    let d = Daemon::start(2, &[("SLOT_HANDOVER", "/nonexistent/handover.json")]);
    assert!(d.log().contains("handover state unreadable"), "{}", d.log());
    release(&d);
    let done = wait_all(
        vec![("a-".into(), d.client(&counter("a-", 0)))],
        Duration::from_secs(10),
    );
    assert_eq!(done[0].1, 0, "{}", done[0].3);
    assert_eq!(counted("a-", &done[0].2), Ok(MIN_LINES));
    // The client ends on its exit frame, which may come before the daemon
    // wrote the job's slot back.
    d.wait_until("every slot back", Duration::from_secs(10), |d| {
        d.free_tokens() == 2
    });
}

#[test]
fn a_finished_job_logged_before_the_reload_is_not_logged_again() {
    let d = Daemon::start(2, &[]);
    let quick = d.client("echo quick");
    let done = wait_all(vec![("q".into(), quick)], Duration::from_secs(10));
    assert_eq!(done[0].1, 0);
    d.reload();
    d.wait_until("the new image", Duration::from_secs(10), |d| {
        d.log().contains("took over")
    });
    let again = wait_all(
        vec![("r".into(), d.client("echo after"))],
        Duration::from_secs(10),
    );
    assert_eq!(
        (again[0].1, again[0].2.as_str()),
        (0, "after\n"),
        "{}",
        again[0].3
    );
    assert_eq!(d.logged("echo quick").len(), 1);
    assert_eq!(d.free_tokens(), 2, "{}", d.log());
    assert!(!d.log().contains("reconciled"), "{}", d.log());
}

#[test]
fn a_burst_of_reloads_never_ends_the_daemon() {
    let mut d = Daemon::start(4, &[]);
    let pid = d.child.id();
    let mut clients = Vec::new();
    for i in 0..8 {
        let tag = format!("b{i}-");
        clients.push((tag.clone(), d.client(&counter(&tag, 3))));
    }
    d.wait_until("4 jobs running", Duration::from_secs(10), |d| {
        d.children() == 4 && started(d) == 4
    });
    for _ in 0..6 {
        d.reload();
        // Spaces the signals of the burst; nothing waits on it.
        std::thread::sleep(Duration::from_millis(30));
    }
    // A SIGHUP that comes while a handover runs makes the next image hand
    // over again, so the burst gives at least two.
    d.wait_until("two handovers", Duration::from_secs(10), |d| {
        d.log().matches("took over").count() >= 2
    });
    release(&d);
    let done = wait_all(clients, Duration::from_secs(10));
    let log = d.log();
    for (tag, code, out, err) in &done {
        assert_eq!(*code, 3, "client {tag}: {err}\n{log}");
        if let Err(e) = counted(tag, out) {
            panic!("client {tag}: {e}:\n{out}\n{log}");
        }
    }
    assert!(log.matches("handing ").count() >= 2, "{log}");
    assert!(
        d.child.try_wait().unwrap().is_none(),
        "the daemon ended:\n{log}"
    );
    assert_eq!(d.child.id(), pid);
    assert_eq!(d.logged("echo b").len(), 8, "{log}");
    d.wait_until("every slot back", Duration::from_secs(10), |d| {
        d.free_tokens() == 4
    });
}

/// A job handed over keeps its run-time limit and its start. It names 5 s
/// with `SLOT_TIMEOUT`, the daemon reloads 3 s into its run, and the image
/// that took it over ends it 5 s after the job started, not 5 s after the
/// reload.
#[test]
fn a_handed_over_job_keeps_its_run_time_limit_and_its_start() {
    let d = Daemon::start(2, &[]);
    // `sleep 30` runs past the limit; the daemon ends it.
    let client = Command::new(SLOT)
        .args(["sh", "-c", "echo limited; sleep 30"])
        .env("SLOT_SOCKET", d.socket())
        .env("SLOT_TIMEOUT", "5")
        .env_remove("SLOT_JOB")
        .env_remove("SLOT_HOST")
        .env_remove("SLOT_NODE")
        .env_remove("SLOT_PLACED")
        .current_dir(d.dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    d.wait_until("the job to run", Duration::from_secs(30), |d| {
        d.children() == 1
    });
    // Not a wait: places the reload 3 s into the job's run, before its 5 s
    // limit, which is what the test is about.
    std::thread::sleep(Duration::from_secs(3));
    let reload_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    d.reload();
    let done = wait_all(vec![("limited".into(), client)], Duration::from_secs(40));
    let log = d.log();
    assert!(log.contains("took over 1 running"), "{log}");
    let (_, code, out, err) = &done[0];
    assert_eq!(*code, 124, "{err}\n{log}");
    assert_eq!(out, "limited\n");
    assert!(err.contains("over its run-time limit of 5s"), "{err}");
    let jobs = std::fs::read_to_string(d.state().join("jobs.jsonl")).unwrap();
    let line = jobs.lines().last().unwrap();
    assert!(line.contains(r#""timed_out":true"#), "{line}");
    assert_eq!(field(line, "\"limit_s\":"), 5, "{line}");
    assert_eq!(field(line, "\"exit\":"), 124, "{line}");
    let (started, ended) = (field(line, "\"started_ms\":"), field(line, "\"ended_ms\":"));
    assert!(ended - started >= 5000, "ended early: {line}");
    assert!(
        ended < reload_ms + 5000,
        "the limit started again at the reload ({reload_ms}): {line}"
    );
    d.wait_until("every slot back", Duration::from_secs(10), |d| {
        d.free_tokens() == 2
    });
}

/// `slot job-parallel 3`, set through the command while a job runs, holds
/// across a reload. The image that took over names the bound in `slot
/// job-parallel` and `slot status` and starts a job with `CARGO_BUILD_JOBS`
/// and `MAKEFLAGS=-j` at 3 and without the pool's jobserver. The job that
/// started before the setting keeps the pool's jobserver through the reload
/// and ends as usual. `off` takes the value out of `limits.json` again.
#[test]
fn the_bound_per_job_holds_across_a_reload() {
    let bind = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = bind.local_addr().unwrap();
    drop(bind);
    let d = Daemon::start_with_http(2, &[], &addr.to_string());
    let slot = |args: &[&str]| {
        let o = Command::new(SLOT)
            .args(args)
            .args(["--http", &addr.to_string()])
            .env_remove("SLOT_JOB")
            .env_remove("SLOT_HOST")
            .env_remove("SLOT_NODE")
            .env_remove("SLOT_PLACED")
            .output()
            .unwrap();
        (
            o.status.code(),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    let limits = || std::fs::read_to_string(d.state().join("limits.json")).unwrap_or_default();
    let on = "at most 3 build processes per job; they take no slots of the pool\n";
    let off = "no limit per job: every build process takes a slot of the pool\n";
    let env = "echo jobs=${CARGO_BUILD_JOBS-unset} make=${MAKEFLAGS-unset} \
               cargo=${CARGO_MAKEFLAGS-unset}";
    d.wait_until("the web address", Duration::from_secs(10), |_| {
        http_get(addr, "/api/state").is_some()
    });
    let (code, out, err) = slot(&["job-parallel"]);
    assert_eq!((code, out.as_str()), (Some(0), off), "{err}");

    // The job polls for the file `release` the test writes, at most 30 s.
    let before = d.client(&format!(
        "{env}; i=0; while [ ! -e release ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; \
         test -e release"
    ));
    d.wait_until("the first job's output", Duration::from_secs(30), |_| {
        dashboard_output_contains(addr, 1, "jobs=unset")
    });
    let (code, out, err) = slot(&["job-parallel", "3"]);
    assert_eq!((code, out.as_str()), (Some(0), on), "{err}");
    assert!(limits().contains(r#""job_parallel":3"#), "{}", limits());
    let (code, _, err) = slot(&["job-parallel", "0"]);
    assert_eq!(code, Some(2), "0 is refused by the command: {err}");
    assert!(err.contains("at least 1"), "{err}");

    d.reload();
    d.wait_until("the job handed over", Duration::from_secs(10), |d| {
        d.log().contains("took over 1 running") && http_get(addr, "/api/state").is_some()
    });
    let (code, out, err) = slot(&["job-parallel"]);
    assert_eq!(
        (code, out.as_str()),
        (Some(0), on),
        "after the reload: {err}"
    );
    let (_, status, err) = slot(&["status"]);
    assert!(
        status.contains("at most 3 build processes per job, outside the pool's slots\n"),
        "{status}{err}"
    );
    let after = d.client(env);
    let done = wait_all(vec![("after".into(), after)], Duration::from_secs(20));
    assert_eq!(done[0].1, 0, "{}", done[0].3);
    assert_eq!(done[0].2, "jobs=3 make=-j3 cargo=unset\n");

    std::fs::write(d.dir.path().join("release"), "").unwrap();
    let done = wait_all(vec![("before".into(), before)], Duration::from_secs(20));
    let pool = format!(
        "-j --jobserver-auth=fifo:{}",
        d.state().join("jobserver.fifo").display()
    );
    assert_eq!(done[0].1, 0, "{}", done[0].3);
    assert_eq!(
        done[0].2,
        format!("jobs=unset make={pool} cargo={pool}\n"),
        "the job from before the setting"
    );

    let (code, out, err) = slot(&["job-parallel", "off"]);
    assert_eq!((code, out.as_str()), (Some(0), off), "{err}");
    assert!(!limits().contains("job_parallel"), "{}", limits());
    d.wait_until("every slot back", Duration::from_secs(10), |d| {
        d.free_tokens() == 2
    });
}

/// `slot cpu-limit` prints, sets and switches off the CPU limit of a live
/// daemon, refuses what is no mark and no floor, and the values hold across
/// a reload: they are in `limits.json`, which the new image reads. The mark
/// used is above any host's CPU count, so it holds no start here and the
/// test does not depend on what else the machine runs.
#[test]
fn the_cpu_limit_holds_across_a_reload() {
    let bind = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = bind.local_addr().unwrap();
    drop(bind);
    let d = Daemon::start_with_http(2, &[], &addr.to_string());
    let slot = |args: &[&str]| {
        let o = Command::new(SLOT)
            .args(args)
            .args(["--http", &addr.to_string()])
            .env_remove("SLOT_JOB")
            .env_remove("SLOT_HOST")
            .env_remove("SLOT_NODE")
            .env_remove("SLOT_PLACED")
            .output()
            .unwrap();
        (
            o.status.code(),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    let limits = || std::fs::read_to_string(d.state().join("limits.json")).unwrap_or_default();
    let off = "no CPU limit: a queued job starts whatever the host's CPUs do\n";
    let on = "the CPU limit of 4096.0 CPUs never holds a start: the host has ";
    d.wait_until("the web address", Duration::from_secs(10), |_| {
        http_get(addr, "/api/state").is_some()
    });
    let (code, out, err) = slot(&["cpu-limit"]);
    assert_eq!((code, out.as_str()), (Some(0), off), "{err}");

    for (args, exit, says) in [
        (&["cpu-limit", "0.5"][..], 2, "from 1"),
        (&["cpu-limit", "many"][..], 2, "is not a number of CPUs"),
        (&["cpu-limit", "4096", "--floor", "0"][..], 2, "at least 1"),
        (
            &["cpu-limit", "off", "--floor", "3"][..],
            1,
            "takes no --floor",
        ),
        (&["cpu-limit", "--floor", "3"][..], 1, "needs cpu_busy_max"),
    ] {
        let (code, out, err) = slot(args);
        assert_eq!(code, Some(exit), "{args:?}: {out}{err}");
        assert!(err.contains(says), "{args:?}: {err}");
        assert!(!limits().contains("cpu_busy"), "{args:?}: {}", limits());
    }

    // The job polls for the file `release` the test writes, at most 30 s.
    let before = d.client(
        "echo started; i=0; while [ ! -e release ] && [ $i -lt 600 ]; do sleep 0.05; \
         i=$((i+1)); done; test -e release",
    );
    d.wait_until("the first job's output", Duration::from_secs(30), |_| {
        dashboard_output_contains(addr, 1, "started")
    });
    let (code, out, err) = slot(&["cpu-limit", "4096", "--floor", "2"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(out.starts_with(on) && out.ends_with('\n'), "{out}");
    assert!(
        limits().contains(r#""cpu_busy_max":4096.0,"cpu_busy_floor":2"#),
        "{}",
        limits()
    );

    d.reload();
    d.wait_until("the job handed over", Duration::from_secs(10), |d| {
        d.log().contains("took over 1 running") && http_get(addr, "/api/state").is_some()
    });
    let (code, again, err) = slot(&["cpu-limit"]);
    assert_eq!(
        (code, again.as_str()),
        (Some(0), out.as_str()),
        "after the reload: {err}"
    );
    let (_, status, err) = slot(&["status"]);
    assert!(status.contains(on), "{status}{err}");
    // A read of the body can end early on a loaded host: read again until
    // the whole state came, at most 10 s.
    let whole = std::cell::RefCell::new(String::new());
    d.wait_until("the whole state", Duration::from_secs(10), |_| {
        let body = http_get(addr, "/api/state").map_or_else(String::new, |mut r| {
            let mut body = String::new();
            let _ = r.read_to_string(&mut body);
            body
        });
        let ok = serde_json::from_str::<serde_json::Value>(&body).is_ok();
        *whole.borrow_mut() = body;
        ok
    });
    let state = whole.into_inner();
    assert!(
        state.contains(r#""cpu_busy_max":4096.0,"cpu_busy_floor":2"#),
        "{state}"
    );
    let after = d.client("echo after");
    let done = wait_all(vec![("after".into(), after)], Duration::from_secs(20));
    assert_eq!(
        (done[0].1, done[0].2.as_str()),
        (0, "after\n"),
        "{}",
        done[0].3
    );

    let (code, out, err) = slot(&["cpu-limit", "off"]);
    assert_eq!((code, out.as_str()), (Some(0), off), "{err}");
    assert!(!limits().contains("cpu_busy"), "{}", limits());
    let (_, status, _) = slot(&["status"]);
    assert!(!status.contains("CPU limit"), "{status}");

    std::fs::write(d.dir.path().join("release"), "").unwrap();
    let done = wait_all(vec![("before".into(), before)], Duration::from_secs(20));
    assert_eq!(done[0].1, 0, "{}", done[0].3);
}

// adversary u4

/// The soft (`which = 3`) or hard (`which = 4`) open-file limit of `pid`,
/// read from `/proc/<pid>/limits` (`Max open files  <soft>  <hard>  files`).
fn nofile_of(pid: &str, which: usize) -> u64 {
    let t = std::fs::read_to_string(format!("/proc/{pid}/limits")).unwrap();
    let line = t.lines().find(|l| l.starts_with("Max open files")).unwrap();
    line.split_whitespace().nth(which).unwrap().parse().unwrap()
}

/// A daemon as [`Daemon::start`] starts it, with the soft open-file limit
/// `soft`, as systemd gives `slot.service` 1,024.
fn start_with_soft_nofile(soft: u64) -> Daemon {
    let dir = tempfile::tempdir().unwrap();
    let log = std::fs::File::create(dir.path().join("daemon.log")).unwrap();
    let child = Command::new("sh")
        .arg("-c")
        .arg(format!("ulimit -Sn {soft} && exec \"$0\" \"$@\""))
        .arg(SLOT)
        .env("SLOT_CLUSTER_FILE", "off")
        .args(["serve", "--http", "off", "--cpu-quota", "false"])
        .args(["--tokens", "4"])
        .args(["--cpu-weight", "0", "--evict-below", "0"])
        .args(["--call-headroom", "0", "--sccache-watch", "false"])
        .args(["--min-free-disk", "0", "--min-free-memory", "0"])
        .arg("--socket")
        .arg(dir.path().join("sock"))
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .env_remove("SLOT_JOB")
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .unwrap();
    let d = Daemon { child, dir };
    // The daemon takes a connection at its socket: `bind` makes the file of
    // the socket, and `listen` is a call of its own after it.
    d.wait_until("the daemon to start", Duration::from_secs(10), |d| {
        std::os::unix::net::UnixStream::connect(d.socket()).is_ok()
    });
    d
}

/// What a job prints for a client older than the open-file limit: the
/// request carries no `nofile`.
fn job_of_an_older_client(d: &Daemon, script: &str) -> String {
    let env: Vec<String> = std::env::vars()
        .filter(|(k, _)| k != "SLOT_JOB" && k != "SLOT_HOST")
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    let req = serde_json::json!({
        "argv": ["sh", "-c", script],
        "cwd": d.dir.path().to_str().unwrap(),
        "env": env,
    });
    let mut c = std::os::unix::net::UnixStream::connect(d.socket()).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    writeln!(c, "{req}").unwrap();
    let mut out = String::new();
    for line in BufReader::new(c.try_clone().unwrap()).lines() {
        let v: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        match v["t"].as_str() {
            Some("out") => out.push_str(v["b"].as_str().unwrap_or_default()),
            Some("exit") => break,
            _ => {}
        }
    }
    out
}

/// `slot sh -c <script>` from a caller whose soft open-file limit is `soft`.
fn caller_with_soft_nofile(d: &Daemon, soft: u64, script: &str) -> Child {
    Command::new("sh")
        .arg("-c")
        .arg(format!("ulimit -Sn {soft} && exec \"$0\" sh -c \"$1\""))
        .arg(SLOT)
        .arg(script)
        .env("SLOT_SOCKET", d.socket())
        .env_remove("SLOT_JOB")
        .env_remove("SLOT_HOST")
        .env_remove("SLOT_NODE")
        .env_remove("SLOT_PLACED")
        .current_dir(d.dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// The soft open-file limit of `pid`, `None` once it is gone.
fn soft_nofile_if_alive(pid: &str) -> Option<u64> {
    let t = std::fs::read_to_string(format!("/proc/{pid}/limits")).ok()?;
    let line = t.lines().find(|l| l.starts_with("Max open files"))?;
    line.split_whitespace().nth(3)?.parse().ok()
}

/// The pids of the daemon's children: the jobs it started.
fn job_pids(d: &Daemon) -> Vec<String> {
    let pid = d.child.id();
    std::fs::read_dir(format!("/proc/{pid}/task"))
        .map(|tasks| {
            tasks
                .flatten()
                .flat_map(|t| {
                    std::fs::read_to_string(t.path().join("children"))
                        .unwrap_or_default()
                        .split_whitespace()
                        .map(String::from)
                        .collect::<Vec<_>>()
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A daemon started with the soft limit 512, with a job running of a caller
/// whose soft limit is `high` (up to 8,192). Before the daemon started jobs
/// through `slot __exec`, it raised its own soft limit to `high` for that
/// job; now the job's process has `high` and the daemon keeps 512. Returns
/// the daemon, the caller and `high`.
fn daemon_raised_by_a_running_job() -> (Daemon, Child, u64) {
    let high = nofile_of("self", 4).min(8192);
    assert!(high > 1024, "the test needs a hard limit above 1024");
    let d = start_with_soft_nofile(512);
    let pid = d.child.id().to_string();
    assert_eq!(nofile_of(&pid, 3), 512);
    let caller = caller_with_soft_nofile(&d, high, "sleep 3; ulimit -Sn");
    d.wait_until(
        "the caller's job to run with the caller's soft limit",
        Duration::from_secs(20),
        |d| {
            job_pids(d)
                .iter()
                .any(|p| soft_nofile_if_alive(p) == Some(high))
        },
    );
    assert_eq!(
        nofile_of(&pid, 3),
        512,
        "the daemon keeps its own soft limit"
    );
    (d, caller, high)
}

/// Story acceptance 1: "`slot sh -c 'ulimit -Sn'` prints the caller's soft
/// limit". A caller whose limit is lower than the daemon's soft limit at
/// that moment (raised for another caller's job before) gets it by `prlimit`
/// after the spawn, and the job's first instructions run before that: the
/// job reads the daemon's raised limit. Five tries, each must print the
/// caller's.
#[test]
fn a_caller_with_a_lower_limit_than_the_daemons_reads_its_own_from_the_first_instruction() {
    const MID: u64 = 1024;
    let (d, caller, high) = daemon_raised_by_a_running_job();
    let mut seen = Vec::new();
    for _ in 0..5 {
        let c = caller_with_soft_nofile(&d, MID, "ulimit -Sn");
        let done = wait_all(vec![("mid".into(), c)], Duration::from_secs(20));
        assert_eq!(done[0].1, 0, "{}", done[0].3);
        seen.push(done[0].2.trim().to_string());
    }
    let done = wait_all(vec![("caller".into(), caller)], Duration::from_secs(20));
    assert_eq!(done[0].2, format!("{high}\n"), "{}", done[0].3);
    assert_eq!(
        seen,
        vec![MID.to_string(); 5],
        "a caller with the soft limit {MID} read the daemon's raised {high} in its job"
    );
}

/// `website/docs/reference/environment.md`: "A request without a limit (a
/// client older than this feature) runs with the limit the daemon had when
/// it started." Story acceptance 2: "a newer daemon runs a request without
/// it as today". A job of a client with a higher limit raises the daemon's
/// own soft limit, and a reload re-executes the daemon, which inherits the
/// raised limit: the new image reads that as its start limit. The job reads
/// its limit after a pause, after the daemon's `prlimit`.
#[test]
fn after_a_reload_a_request_without_a_limit_still_gets_the_daemons_start_limit() {
    const LOW: u64 = 512;
    let (d, caller, high) = daemon_raised_by_a_running_job();
    let before = job_of_an_older_client(&d, "sleep 0.5; ulimit -Sn");
    assert_eq!(before, format!("{LOW}\n"), "before the reload: {}", d.log());

    d.reload();
    d.wait_until("the job handed over", Duration::from_secs(20), |d| {
        d.log().contains("took over 1 running")
    });
    let after = job_of_an_older_client(&d, "sleep 0.5; ulimit -Sn");

    let done = wait_all(vec![("caller".into(), caller)], Duration::from_secs(20));
    assert_eq!(
        (done[0].1, done[0].2.clone()),
        (0, format!("{high}\n")),
        "the caller's job has the caller's limit: {}",
        done[0].3
    );
    assert_eq!(
        after,
        format!("{LOW}\n"),
        "after the reload a request without a limit gets the limit the daemon raised for \
         another job, not the one it started with"
    );
}

/// A caller whose soft limit is lower than the one the daemon started with
/// reads its own in the job's first instruction (the limit is lowered in
/// the job's process by `slot __exec` before the job's command runs).
#[test]
fn a_caller_with_a_lower_limit_than_the_daemons_start_limit_reads_its_own() {
    let high = nofile_of("self", 4).min(8192);
    assert!(high > 1024, "the test needs a hard limit above 1024");
    let d = start_with_soft_nofile(high);
    let c = caller_with_soft_nofile(&d, 1000, "ulimit -Sn");
    let done = wait_all(vec![("low".into(), c)], Duration::from_secs(20));
    assert_eq!(
        (done[0].1, done[0].2.as_str()),
        (0, "1000\n"),
        "{}",
        done[0].3
    );
}

/// A job started through `slot __exec` is the job's own process: the
/// daemon's child runs the job's argv in its own process group, its record
/// keeps that argv, and when its client goes the whole tree ends.
#[test]
fn a_job_started_with_its_callers_limit_is_its_own_process_and_ends_with_its_tree() {
    let script = "sleep 30 & echo $!; wait";
    let d = start_with_soft_nofile(2048);
    let mut c = caller_with_soft_nofile(&d, 1000, script);
    let mut out = BufReader::new(c.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    let grandchild = line.trim().to_string();
    assert!(!grandchild.is_empty(), "{}", d.log());

    // The daemon's children: the job, and what the daemon itself runs
    // (its samplers); none of them is `slot __exec` any more.
    let children: Vec<(String, Vec<u8>)> = job_pids(&d)
        .into_iter()
        .filter_map(|p| {
            let line = std::fs::read(format!("/proc/{p}/cmdline")).ok()?;
            Some((p, line))
        })
        .collect();
    let shown = |l: &[u8]| String::from_utf8_lossy(l).replace('\0', " ");
    assert!(
        children
            .iter()
            .all(|(_, l)| !l.windows(6).any(|w| w == b"__exec")),
        "{:?}",
        children.iter().map(|(_, l)| shown(l)).collect::<Vec<_>>()
    );
    let own = format!("sh\0-c\0{script}\0").into_bytes();
    let root = &children
        .iter()
        .find(|(_, l)| *l == own)
        .unwrap_or_else(|| {
            panic!(
                "no child of the daemon runs the job's own argv: {:?}",
                children.iter().map(|(_, l)| shown(l)).collect::<Vec<_>>()
            )
        })
        .0;
    let stat = std::fs::read_to_string(format!("/proc/{root}/stat")).unwrap();
    let after_comm = &stat[stat.rfind(')').unwrap() + 2..];
    let pgrp = after_comm.split_whitespace().nth(2).unwrap();
    assert_eq!(pgrp, root, "the job leads its own process group");
    assert_eq!(soft_nofile_if_alive(&grandchild), Some(1000));
    assert_eq!(nofile_of(&d.child.id().to_string(), 3), 2048);

    c.kill().unwrap();
    let _ = c.wait();
    let gone = |pid: &str| {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map_or(true, |s| s[s.rfind(')').unwrap() + 2..].starts_with('Z'))
    };
    d.wait_until("the job's tree to end", Duration::from_secs(20), |_| {
        gone(root) && gone(&grandchild)
    });
    d.wait_until("the job's record", Duration::from_secs(20), |d| {
        !d.logged("sleep 30").is_empty()
    });
    let log = std::fs::read_to_string(d.state().join("jobs.jsonl")).unwrap();
    let rec: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert_eq!(
        rec["argv"],
        serde_json::json!(["sh", "-c", script]),
        "{log}"
    );
}

// adversary u3

/// Jobs that end while a handover runs. `resume` puts each running job into
/// the table and starts its supervisor before it puts the next one in, so a
/// job that ended during the handover can be finished while jobs that still
/// hold slots are not in the table yet: the table is empty, `finish` runs
/// the idle reconcile, and the FIFO is filled up to the pool's size beside
/// the slots those jobs hold. The reload test lets its jobs end only after
/// both handovers, so no job ends during one there. Here every job ends as
/// the reload comes; no reconcile may move a token, in any round.
#[test]
fn jobs_that_end_during_a_handover_leave_the_slot_count_alone() {
    const JOBS: usize = 8;
    let d = Daemon::start(JOBS, &[]);
    // Four rounds: up to 6 s each at a load of 90 on 20 CPUs.
    for round in 0..4 {
        let mut clients = Vec::new();
        for i in 0..JOBS {
            let tag = format!("r{round}j{i}-");
            let script = format!(
                ": > {tag}started; while [ ! -e release{round} ]; do sleep 0.01; done; \
                 echo {tag}end"
            );
            clients.push((tag.clone(), d.client(&script)));
        }
        d.wait_until(
            "every job of the round running",
            Duration::from_secs(10),
            |d| started(d) == JOBS * (round + 1),
        );
        std::fs::write(d.dir.path().join(format!("release{round}")), []).unwrap();
        d.reload();
        d.wait_until("the round's handover", Duration::from_secs(20), |d| {
            d.log().matches("took over").count() > round
        });
        let done = wait_all(clients, Duration::from_secs(20));
        for (tag, code, out, err) in &done {
            assert_eq!(
                (*code, out.as_str()),
                (0, format!("{tag}end\n").as_str()),
                "{err}"
            );
        }
        d.wait_until("every slot back", Duration::from_secs(10), |d| {
            d.free_tokens() == JOBS
        });
        let log = d.log();
        assert!(
            !log.contains("reconciled"),
            "round {round}: a reconcile moved tokens while jobs held them:\n{log}"
        );
    }
}

//! A remote-mode client's job on this machine's daemon, from before the
//! client scans its tree to the job's end ([`crate::proto::Request::track`];
//! the daemon's side is `server/track.rs`).
//!
//! The client registers the job over the daemon's socket with the phase
//! [`SYNCING`], then sends a line each time the phase changes, and every
//! second while it syncs the bytes it and its rsync read so far. No daemon
//! here, or one that predates the step: no row, and the job runs as before.
//! A connection that breaks (the daemon reloaded) is opened again with the
//! next line, and the job registered anew.

use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use crate::proto::{Request, Track, TrackUpdate};

/// The phase of a client that scans and sends its tree.
pub const SYNCING: &str = "syncing";

/// Set by the daemon in the client of a job it handed to a node: that job's
/// id, so the job shows the client's phase.
pub const HANDED_JOB_ENV: &str = "SLOT_HANDED_JOB";

/// How often the bytes read are sent while the client syncs.
const EVERY: Duration = Duration::from_secs(1);

/// The phase of a job whose server does not answer: its daemon drains
/// (stopped or restarted), and the job is sent again when it answers. The
/// daemon holds the job by the wait reason [`crate::waits::NODE_DRAINING`]
/// for it and keeps its phase; a daemon before that shows it as the phase.
pub const NODE_DRAINING: &str = "waiting: node draining";

/// The phase the endpoint gives a node's queued or running job whose client
/// on this host ended while the node still lists it: the node drops such a
/// job when it sees the client's connection close, and the row leaves the
/// list with the node's next answer. `slot status` shows the job as `gone`.
pub const CLIENT_GONE: &str = "client gone";

/// The phase of a job sent to `host` and not started there yet.
pub fn queued_on(host: &str) -> String {
    format!("queued on {host}")
}

/// The phase of a job whose client waits before its sync to `host`: a
/// root of the job there holds other files for another job of this
/// machine, or goes to a job queued first ([`crate::waits::ROOT`]).
pub fn queued_for_root(host: &str) -> String {
    format!("queued for a root on {host}")
}

/// The id of the job this machine's daemon handed to a node, when this
/// process is its client.
pub fn handed_job() -> Option<i64> {
    crate::server::spill::handed()
        .then(|| std::env::var(HANDED_JOB_ENV).ok()?.parse().ok())
        .flatten()
}

enum Msg {
    Update(TrackUpdate),
    Stop,
}

/// The job's row on this machine's daemon while the client holds it.
pub struct Tracker {
    tx: Option<mpsc::Sender<Msg>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Tracker {
    /// No row.
    pub fn none() -> Self {
        Self {
            tx: None,
            thread: None,
        }
    }

    /// Registers the job of `req`, run in `cwd` on `host`, on the daemon
    /// at `socket`, with the phase [`SYNCING`]; `job` is the id of a job the
    /// daemon handed to a node, when this is its client.
    pub fn start(socket: &Path, req: &Request, cwd: &Path, host: &str, job: Option<i64>) -> Self {
        Self::start_movable(socket, req, cwd, host, job, None)
    }

    /// [`Tracker::start`] of a job whose client moves it to another node
    /// with room while it waits (`placed`, [`Track::movable`]), placed on
    /// `host` for the reason `placed` names ([`Track::placement`]).
    pub fn start_movable(
        socket: &Path,
        req: &Request,
        cwd: &Path,
        host: &str,
        job: Option<i64>,
        placed: Option<&str>,
    ) -> Self {
        let first = Request {
            argv: Vec::new(),
            cwd: cwd.to_string_lossy().into_owned(),
            session: req.session.clone(),
            repo: req.repo.clone(),
            checkout: req.checkout.clone(),
            client: req.client.clone(),
            priority: req.priority,
            warm: req.warm,
            track: Some(Track {
                argv: req.argv.clone(),
                host: host.to_string(),
                job,
                phase: SYNCING.into(),
                movable: placed.is_some(),
                placement: placed.unwrap_or_default().to_string(),
            }),
            ..Request::default()
        };
        let Some(conn) = register(socket, &first) else {
            return Self::none();
        };
        let (tx, rx) = mpsc::channel();
        let socket = socket.to_path_buf();
        let thread = std::thread::spawn(move || keep(conn, &socket, first, &rx));
        Self {
            tx: Some(tx),
            thread: Some(thread),
        }
    }

    fn send(&self, u: TrackUpdate) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Msg::Update(u));
        }
    }

    /// The client now does `phase`.
    pub fn phase(&self, phase: &str) {
        self.send(TrackUpdate {
            phase: phase.to_string(),
            ..TrackUpdate::default()
        });
    }

    /// The client waits before its sync to `host`; `why` names the root
    /// there and the job it waits for ([`queued_for_root`]).
    pub fn root_wait(&self, host: &str, why: &str) {
        self.send(TrackUpdate {
            phase: queued_for_root(host),
            root_wait: why.to_string(),
            ..TrackUpdate::default()
        });
    }

    /// The job moved to the build server `host`, for the reason `why`,
    /// where it is synced again.
    pub fn moved(&self, host: &str, why: &str) {
        self.send(TrackUpdate {
            phase: SYNCING.into(),
            host: host.to_string(),
            placement: why.to_string(),
            ..TrackUpdate::default()
        });
    }

    /// The server started the job.
    pub fn started(&self) {
        self.send(TrackUpdate {
            started: true,
            ..TrackUpdate::default()
        });
    }

    /// The job ended with `code`; the row ends.
    pub fn ended(self, code: i32) {
        self.ended_with(code, None);
    }

    /// The job ended with `code` after it used `used` on its server
    /// (CPU ms and peak resident bytes, [`crate::proto::Frame::Used`]);
    /// the row ends with them.
    pub fn ended_with(mut self, code: i32, used: Option<(u64, u64)>) {
        self.send(TrackUpdate {
            exit: Some(code),
            cpu_ms: used.map(|u| u.0),
            peak_rss: used.map(|u| u.1),
            ..TrackUpdate::default()
        });
        self.stop();
    }

    fn stop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Msg::Stop);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Tracker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A connection to the daemon at `socket` that took the request `first`.
fn register(socket: &Path, first: &Request) -> Option<UnixStream> {
    let mut c = UnixStream::connect(socket).ok()?;
    c.set_write_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut line = serde_json::to_vec(first).ok()?;
    line.push(b'\n');
    c.write_all(&line).ok()?;
    Some(c)
}

/// Writes `u` as one line to `c`.
fn write(c: &mut UnixStream, u: &TrackUpdate) -> bool {
    let Ok(mut line) = serde_json::to_vec(u) else {
        return true;
    };
    line.push(b'\n');
    c.write_all(&line).is_ok()
}

/// The thread that holds the connection: sends each update, the bytes read
/// every [`EVERY`] while the phase is [`SYNCING`], and opens the connection
/// again when a write fails.
fn keep(conn: UnixStream, socket: &Path, mut first: Request, rx: &mpsc::Receiver<Msg>) {
    let me = std::process::id();
    let base = crate::sync::tree_read_bytes(me).unwrap_or(0);
    let mut conn = Some(conn);
    let mut syncing = true;
    loop {
        let u = match rx.recv_timeout(EVERY) {
            Ok(Msg::Update(u)) => u,
            Ok(Msg::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) if syncing => TrackUpdate {
                phase: SYNCING.into(),
                read_bytes: crate::sync::tree_read_bytes(me).map(|n| n.saturating_sub(base)),
                ..TrackUpdate::default()
            },
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
        };
        if u.started || u.exit.is_some() || (!u.phase.is_empty() && u.phase != SYNCING) {
            syncing = false;
        }
        if let (Some(t), false) = (first.track.as_mut(), u.phase.is_empty()) {
            t.phase.clone_from(&u.phase);
        }
        if let (Some(t), false) = (first.track.as_mut(), u.host.is_empty()) {
            t.host.clone_from(&u.host);
            t.placement.clone_from(&u.placement);
        }
        if u.phase == SYNCING {
            syncing = true;
        }
        if u.started {
            // The rest of the job is its run there: a new row would show
            // it queued.
            first.track = None;
        }
        let sent = conn.as_mut().is_some_and(|c| write(c, &u));
        if !sent {
            // A row registered again starts in the phase the job is in; a
            // job that started registers no more.
            conn = None;
            if first.track.is_some() && u.exit.is_none() {
                conn = register(socket, &first);
            }
        }
    }
}

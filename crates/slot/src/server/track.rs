//! Remote jobs this daemon shows and does not run ([`Request::track`]).
//!
//! A remote-mode client scans and sends its tree before its job is queued
//! anywhere: in a tree of 3 GB that took minutes, and no view showed the
//! job. Such a client now opens a connection to this machine's daemon
//! before the scan and keeps it until the job ended. Its job is a row of
//! `active` from then on, `queued` with the phase `syncing`, then `queued
//! on <host>`, `running` once the server started it and an ended job of
//! `done` with its exit code. When the connection closes without an exit,
//! the row ends as cancelled; `slot cancel <id>` of the row ends its client
//! ([`Server::cancel_tracked`]). A job this daemon handed to a node is a
//! row already: its client names it ([`Track::job`]) and that row shows
//! the phase while the client syncs.
//!
//! The rows are not written to the job log: the server that ran the job
//! logs it. A handover (`systemctl --user reload slot`) passes every row on
//! with its client's connection and the bytes read from it and not acted
//! on, and the ended rows among the kept jobs ([`Server::hand_tracked`]);
//! the new process follows each connection from there
//! ([`Server::resume_tracked`]) and the client notices nothing. A row the
//! new process cannot follow is named on stderr and ends as cancelled
//! ([`not_followed`]). Releases up to 0.63.0 dropped the rows at a reload: a
//! client whose job had started never registered it again, so the job had
//! no record here.

use std::collections::{HashMap, VecDeque};
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tokio::io::{AsyncRead, AsyncReadExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedReadHalf;
use tokio::sync::{mpsc, oneshot};

use super::{Ctl, Done, Server, handover, now_ms};
use crate::proto::{Request, Track, TrackUpdate};
use crate::types::{Event, Job, JobState};
use crate::waits::Holding;

/// Bytes of a line a tracking client may send; a longer one is cut there.
const LINE_MAX: usize = 4096;

/// A tracking client's connection, for a handover ([`Server::hand_tracked`]).
pub(super) struct TrackConn {
    /// The row's id.
    id: i64,
    /// The client of a job this daemon handed to a node: its row is the
    /// job's entry in `active`.
    handed: bool,
    /// A duplicate of the socket, which outlives the reader across exec.
    fd: OwnedFd,
    /// Asks the reader for the bytes it read and did not act on; it acts on
    /// nothing afterwards.
    ctl: Ctl,
}

/// What became of a line of a tracking client, or of its connection's end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applied {
    /// The row goes on.
    Goes,
    /// The row ended, or this daemon follows its client no longer.
    Ended,
    /// A handover took the table: nothing was applied, the next process
    /// acts on it.
    HandedOver,
}

/// Why a row of its own ended when `slot cancel` ended its client.
const CANCELLED: &str = "cancelled by `slot cancel`";

/// The client of a row of its own, from its connection (`SO_PEERCRED`):
/// what `slot cancel` stops and who may.
#[derive(Debug, Clone, Copy)]
pub(super) struct Client {
    /// Its process id; `None` when unknown.
    pub pid: Option<i32>,
    /// Its user id; `None` when unknown.
    pub uid: Option<u32>,
    /// It moves its job to another node with room while the job waits
    /// ([`Track::movable`]).
    pub movable: bool,
}

/// The row of a tracked job of `req` with id `id`, queued at `now`.
fn row(id: i64, req: &Request, t: &Track, now: i64) -> Job {
    Job {
        id,
        argv: t.argv.clone(),
        cwd: req.cwd.clone(),
        repo: req.repo.clone(),
        checkout: req.checkout.clone(),
        project: String::new(),
        session: req.session.clone(),
        client: req.client.clone(),
        toolchain: crate::toolchain::for_argv(&t.argv, 1).name().to_string(),
        remote: true,
        tokens: 0,
        state: JobState::Queued,
        enqueued_ms: now,
        started_ms: 0,
        ended_ms: 0,
        exit: 0,
        cpu_s: 0.0,
        compile_server_cpu_s: 0.0,
        peak_rss: 0,
        wait_reason: String::new(),
        waits: Vec::new(),
        target_dir: String::new(),
        priority: req.priority.unwrap_or_default(),
        promoted: false,
        cache_env: None,
        warnings: Vec::new(),
        view: None,
        cache: None,
        limit_s: None,
        timed_out: false,
        predicted_ms: None,
        collected: 0,
        ahead: false,
        queue_class: None,
        share: None,
        share_used: None,
        lent_s: 0.0,
        admission: crate::shares::Mode::Slots,
        local_reason: String::new(),
        placement: crate::server::spill::first_line(&t.placement),
        node: t.host.clone(),
        from_node: false,
        sync_ms: None,
        sync_bytes: None,
        extra_trees: Vec::new(),
        root_paths: Vec::new(),
        root_from: Vec::new(),
        back_ms: None,
        compile_ms: None,
        test_ms: None,
        node_target_dir: None,
        seeded_from: None,
        width: None,
        warm: req.warm,
        cancel_reason: String::new(),
        sync_ignored: None,
        phase: t.phase.clone(),
        read_bytes: None,
        direct: true,
        needs: Vec::new(),
        repo_cpus: None,
        repo_fair_cpus: None,
    }
}

/// Applies `u` to `j` at `now`, `holding` the reason that holds it;
/// whether the job ended. A client that waits for its node's draining
/// daemon ([`crate::track::NODE_DRAINING`]) holds the job by the wait
/// reason [`crate::waits::NODE_DRAINING`], its phase still `queued on`;
/// one that waits for a root ([`TrackUpdate::root_wait`]) by its reason of
/// the kind [`crate::waits::ROOT`], in its phase; any other word of its
/// client ends that wait.
fn apply(j: &mut Job, holding: &mut Option<Holding>, u: &TrackUpdate, now: i64) -> bool {
    if u.phase == crate::track::NODE_DRAINING {
        let w = crate::waits::NODE_DRAINING;
        crate::waits::set(j, holding, w, w, now);
        return false;
    }
    if !u.root_wait.is_empty() && u.exit.is_none() && !u.started {
        let why = crate::server::spill::first_line(&u.root_wait);
        crate::waits::set(j, holding, crate::waits::ROOT, &why, now);
        if !u.phase.is_empty() {
            j.phase = crate::server::spill::first_line(&u.phase);
        }
        j.read_bytes = None;
        return false;
    }
    if u.exit.is_some() || u.started || !u.phase.is_empty() {
        crate::waits::clear(j, holding, now);
    }
    if let Some(code) = u.exit {
        j.ended_ms = now;
        if j.started_ms == 0 {
            j.started_ms = now;
        }
        j.exit = code;
        // What the job used on its server, as that server measured it.
        if let Some(ms) = u.cpu_ms {
            j.cpu_s = ms as f64 / 1000.0;
        }
        if let Some(rss) = u.peak_rss {
            j.peak_rss = rss;
        }
        j.state = if code == 0 {
            JobState::Ok
        } else {
            JobState::Failed
        };
        j.phase.clear();
        j.read_bytes = None;
        return true;
    }
    if u.started {
        j.state = JobState::Running;
        j.started_ms = now;
        j.phase.clear();
        j.read_bytes = None;
        return false;
    }
    if !u.phase.is_empty() {
        j.phase = crate::server::spill::first_line(&u.phase);
    }
    // The client moved its job to another build server.
    if !u.host.is_empty() {
        j.node = crate::server::spill::first_line(&u.host);
        j.placement = crate::server::spill::first_line(&u.placement);
    }
    j.read_bytes = u.read_bytes;
    false
}

/// Row `job`, which this process cannot follow for the reason `why`, ended
/// as cancelled at `now`; a line on stderr names it.
pub(super) fn not_followed(mut job: Job, why: &str, now: i64) -> Job {
    let mut argv = job.argv.join(" ");
    if argv.len() > 80 {
        let cut = (0..=80)
            .rev()
            .find(|&i| argv.is_char_boundary(i))
            .unwrap_or(0);
        argv.truncate(cut);
        argv.push('…');
    }
    eprintln!(
        "slot: handover: remote job {} on {} ({argv}) not followed: {why}; recorded as cancelled",
        job.id, job.node
    );
    job.state = JobState::Cancelled;
    job.exit = -1;
    job.ended_ms = now;
    job.cancel_reason = format!("not followed after a reload: {why}");
    job.phase.clear();
    job.read_bytes = None;
    job
}

/// What a handover that this process does not take passed on of the rows
/// (`handover::abandon`): each row of its own ended by [`not_followed`]
/// with `why`, and the ended rows.
pub(super) fn not_followed_all(state: &mut handover::State, why: &str) -> Vec<Job> {
    let now = now_ms();
    let mut ended: Vec<Job> = std::mem::take(&mut state.tracked)
        .into_iter()
        .filter_map(|t| t.job)
        .map(|j| not_followed(j, why, now))
        .collect();
    ended.append(&mut state.tracked_done);
    ended
}

/// Puts the ended rows `jobs` among the kept jobs `done` in the order they
/// ended, keeping the newest `keep`.
pub(super) fn put_ended(done: &mut VecDeque<Done>, jobs: Vec<Job>, keep: usize) {
    for job in jobs {
        let at = done.partition_point(|d| d.job.ended_ms <= job.ended_ms);
        done.insert(at, Done { job, out: None });
    }
    while done.len() > keep {
        done.pop_front();
    }
}

/// The reason that holds a row a handover passed on, from `now`: the old
/// process counted the time before into the row ([`Server::fold_holding`]).
fn held_again(job: &Job, now: i64) -> Option<Holding> {
    (job.wait_reason == crate::waits::NODE_DRAINING).then_some(Holding {
        kind: crate::waits::NODE_DRAINING,
        since_ms: now,
    })
}

/// The end of the next line in `buf` and where the line after it starts; a
/// line longer than [`LINE_MAX`] is cut there. `None` while no whole line
/// is read.
fn next_line(buf: &[u8]) -> Option<(usize, usize)> {
    match buf.iter().position(|&b| b == b'\n') {
        Some(n) if n <= LINE_MAX => Some((n, n + 1)),
        _ if buf.len() >= LINE_MAX => Some((LINE_MAX, LINE_MAX)),
        _ => None,
    }
}

impl Server {
    /// Shows the job of the tracking client of `req` until its connection
    /// `rd` closes; `dup` is a duplicate of the connection's socket, `peer`
    /// the client's process id, `uid` its user id.
    pub(super) async fn track(
        self: Arc<Self>,
        req: Request,
        rd: BufReader<OwnedReadHalf>,
        dup: OwnedFd,
        peer: Option<i32>,
        uid: Option<u32>,
    ) {
        let Some(t) = req.track.clone() else { return };
        let handed = t.job.is_some();
        let (ctl, ctl_rx) = mpsc::unbounded_channel();
        let key = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let id = {
            let mut g = self.inner.lock().expect("server lock");
            // The table went to the next process: this connection closes,
            // and the client registers its job there.
            if g.handing_over {
                return;
            }
            // Only the client of a handed job names it: its process is the job's.
            let id = if let Some(id) = t.job {
                let Some(l) = g
                    .active
                    .get_mut(&id)
                    .filter(|l| l.pid.is_some() && l.pid == peer)
                else {
                    return;
                };
                l.job.phase.clone_from(&t.phase);
                id
            } else {
                g.next_id += 1;
                let id = g.next_id;
                g.tracked.insert(id, row(id, &req, &t, now_ms()));
                g.tracked_clients.insert(
                    id,
                    Client {
                        pid: peer,
                        uid,
                        movable: t.movable,
                    },
                );
                id
            };
            // Under the server lock with the row: a handover that took the
            // table finds the connection of every row in it.
            self.tracking.lock().expect("tracking lock").insert(
                key,
                TrackConn {
                    id,
                    handed,
                    fd: dup,
                    ctl,
                },
            );
            id
        };
        self.publish_tracked(id, handed);
        self.follow(key, id, handed, rd, Vec::new(), None, ctl_rx)
            .await;
    }

    /// Acts on what the client of row `id` (`handed`: a row of `active`)
    /// sends on `rd`, after the bytes `buf` read before, until the row ends.
    /// `holding` is the reason that holds a row of its own; a handed job
    /// keeps its in its live entry. When a handover took the table, it acts
    /// on nothing more and answers the handover's request on `ctl` with the
    /// bytes it read and did not act on. `key` is its entry in `tracking`.
    #[allow(clippy::too_many_arguments)]
    async fn follow<R: AsyncRead + Unpin>(
        self: Arc<Self>,
        key: u64,
        id: i64,
        handed: bool,
        mut rd: R,
        mut buf: Vec<u8>,
        mut holding: Option<Holding>,
        mut ctl: mpsc::UnboundedReceiver<oneshot::Sender<Vec<u8>>>,
    ) {
        let mut chunk = [0u8; 1024];
        let mut eof = false;
        let mut passed = false;
        let mut ctl_open = true;
        loop {
            if !passed {
                match self.take_lines(id, handed, &mut buf, &mut holding) {
                    Applied::Ended => break,
                    Applied::HandedOver => passed = true,
                    Applied::Goes if eof => match self.close_tracked(id, handed, &mut holding) {
                        Applied::HandedOver => passed = true,
                        _ => break,
                    },
                    Applied::Goes => {}
                }
            }
            tokio::select! {
                biased;
                c = ctl.recv(), if ctl_open => match c {
                    Some(reply) => {
                        self.fold_holding(id, handed, &mut holding);
                        let _ = reply.send(std::mem::take(&mut buf));
                        // This process only hands over from here on.
                        std::future::pending::<()>().await;
                    }
                    None => ctl_open = false,
                },
                r = rd.read(&mut chunk), if !eof && !passed => match r {
                    Ok(0) | Err(_) => eof = true,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                },
                else => std::future::pending::<()>().await,
            }
        }
        if !handed {
            let mut g = self.inner.lock().expect("server lock");
            g.tracked_clients.remove(&id);
        }
        self.tracking.lock().expect("tracking lock").remove(&key);
    }

    /// Acts on each whole line in `buf` and takes it out, up to the line
    /// that ends the row or that a handover keeps.
    fn take_lines(
        &self,
        id: i64,
        handed: bool,
        buf: &mut Vec<u8>,
        holding: &mut Option<Holding>,
    ) -> Applied {
        while let Some((end, next)) = next_line(buf) {
            let applied = match serde_json::from_slice::<TrackUpdate>(&buf[..end]) {
                Ok(u) => self.update_tracked(id, handed, &u, holding),
                Err(_) => Applied::Goes,
            };
            if applied == Applied::HandedOver {
                return applied;
            }
            buf.drain(..next);
            if applied == Applied::Ended {
                return applied;
            }
        }
        Applied::Goes
    }

    /// Counts the reason that holds row `id` of its own into its record,
    /// for a handover: the next process holds it again from its first look
    /// ([`held_again`]).
    fn fold_holding(&self, id: i64, handed: bool, holding: &mut Option<Holding>) {
        if handed {
            return;
        }
        let mut g = self.inner.lock().expect("server lock");
        if let Some(j) = g.tracked.get_mut(&id) {
            crate::waits::count(j, holding, now_ms());
        }
    }

    /// For a handover, once it took the table: every row this daemon shows
    /// with its client's connection and the bytes read from it and not
    /// acted on, the ended rows among the kept jobs, and the connections'
    /// descriptors to keep open across exec. A row whose reader does not
    /// answer within 1 s is passed on without its connection.
    pub(super) async fn hand_tracked(&self) -> (Vec<handover::Tracked>, Vec<Job>, Vec<OwnedFd>) {
        let mut conns: Vec<(u64, i64, bool, OwnedFd, Ctl)> = {
            let t = self.tracking.lock().expect("tracking lock");
            t.iter()
                .filter_map(|(k, c)| {
                    let fd = c.fd.try_clone().ok()?;
                    Some((*k, c.id, c.handed, fd, c.ctl.clone()))
                })
                .collect()
        };
        // A row's newest connection wins.
        conns.sort_by_key(|c| c.0);
        let mut read: HashMap<i64, (bool, OwnedFd, Vec<u8>)> = HashMap::new();
        for (_, id, handed, fd, ctl) in conns {
            let (tx, rx) = oneshot::channel();
            if ctl.send(tx).is_err() {
                continue;
            }
            let Ok(Ok(unread)) = tokio::time::timeout(Duration::from_secs(1), rx).await else {
                continue;
            };
            read.insert(id, (handed, fd, unread));
        }
        let g = self.inner.lock().expect("server lock");
        let mut rows = Vec::new();
        let mut fds = Vec::new();
        for (id, job) in &g.tracked {
            let c = g.tracked_clients.get(id).copied();
            let conn = read.remove(id).filter(|(handed, ..)| !handed);
            let (fd, unread) = conn.map_or((None, Vec::new()), |(_, fd, unread)| {
                let n = handover::raw(&fd);
                fds.push(fd);
                (Some(n), unread)
            });
            rows.push(handover::Tracked {
                id: *id,
                job: Some(job.clone()),
                pid: c.and_then(|c| c.pid),
                uid: c.and_then(|c| c.uid),
                movable: c.is_some_and(|c| c.movable),
                fd,
                unread,
            });
        }
        for (id, (handed, fd, unread)) in read {
            if !handed || !g.active.contains_key(&id) {
                continue;
            }
            rows.push(handover::Tracked {
                id,
                job: None,
                pid: None,
                uid: None,
                movable: false,
                fd: Some(handover::raw(&fd)),
                unread,
            });
            fds.push(fd);
        }
        let ended = g
            .done
            .iter()
            .filter(|d| d.job.direct)
            .map(|d| d.job.clone())
            .collect();
        (rows, ended, fds)
    }

    /// Takes over the rows a handover passed on ([`Self::hand_tracked`]):
    /// each row of its own goes back into the table with its client, and
    /// each connection is followed again, from the bytes the old process
    /// read and did not act on. A row of its own whose connection did not
    /// come is named on stderr and ends as cancelled. Call after the
    /// running jobs are in the table. Returns the rows of its own followed.
    pub(super) fn resume_tracked(
        self: &Arc<Self>,
        h: &mut handover::Inherited,
        rows: Vec<handover::Tracked>,
    ) -> usize {
        let mut followed = 0;
        for r in rows {
            let conn = h.take(r.fd).and_then(|fd| {
                let dup = fd.try_clone().ok()?;
                let s = std::os::unix::net::UnixStream::from(fd);
                s.set_nonblocking(true).ok()?;
                Some((UnixStream::from_std(s).ok()?, dup))
            });
            let handed = r.job.is_none();
            let Some((stream, dup)) = conn else {
                if let Some(job) = r.job {
                    let why = "its client's connection did not come with the handover";
                    self.end_not_followed(not_followed(job, why, now_ms()));
                }
                continue;
            };
            let (ctl, ctl_rx) = mpsc::unbounded_channel();
            let key = self.next_conn.fetch_add(1, Ordering::Relaxed);
            let holding = {
                let mut g = self.inner.lock().expect("server lock");
                let holding = if let Some(job) = r.job {
                    let holding = held_again(&job, now_ms());
                    g.tracked.insert(r.id, job);
                    g.tracked_clients.insert(
                        r.id,
                        Client {
                            pid: r.pid,
                            uid: r.uid,
                            movable: r.movable,
                        },
                    );
                    followed += 1;
                    holding
                } else if g.active.contains_key(&r.id) {
                    None
                } else {
                    // Its job is not among the running ones: nothing to show.
                    continue;
                };
                self.tracking.lock().expect("tracking lock").insert(
                    key,
                    TrackConn {
                        id: r.id,
                        handed,
                        fd: dup,
                        ctl,
                    },
                );
                holding
            };
            self.publish_tracked(r.id, handed);
            let s = Arc::clone(self);
            tokio::spawn(s.follow(key, r.id, handed, stream, r.unread, holding, ctl_rx));
        }
        followed
    }

    /// Puts row `job`, ended by [`not_followed`], among the kept jobs.
    fn end_not_followed(&self, job: Job) {
        {
            let mut g = self.inner.lock().expect("server lock");
            let keep = self.cfg.keep_jobs;
            put_ended(&mut g.done, vec![job.clone()], keep);
        }
        self.send(&Event::Job { job });
    }

    /// `slot cancel <id>` from a client with user id `uid` of a row of its
    /// own: the job's process here is its remote-mode client, so the client
    /// gets SIGTERM, as from its terminal. It closes its connection to the
    /// node, whose daemon ends the job, and exits; the row ends as
    /// cancelled. Waits up to 10 s for the row to end, then polls the
    /// row's node once, so the list here shows what the node has.
    pub(super) async fn cancel_tracked(&self, id: i64, uid: Option<u32>) -> (i32, String) {
        let (pid, host) = {
            let mut g = self.inner.lock().expect("server lock");
            // A row that ended is not cancelled: its client only finishes.
            let Some(c) = g
                .tracked_clients
                .get(&id)
                .copied()
                .filter(|_| g.tracked.contains_key(&id))
            else {
                return (1, format!("slot: job {id} is not queued or running"));
            };
            if uid.is_none() || c.uid != uid {
                return (1, format!("slot: job {id} belongs to another user"));
            }
            let Some(pid) = c.pid else {
                return (
                    1,
                    format!("slot: job {id}: the process of its client is not known"),
                );
            };
            let host = g.tracked.get_mut(&id).map(|j| {
                j.cancel_reason = CANCELLED.into();
                j.node.clone()
            });
            (pid, host.unwrap_or_default())
        };
        let _ = kill(Pid::from_raw(pid), Signal::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if !self
                .inner
                .lock()
                .expect("server lock")
                .tracked
                .contains_key(&id)
            {
                // A node's row of the job shows the client gone until this
                // answer, or a later one, no longer lists it.
                if let Some(name) = self.remotes.node_of_host(&host) {
                    let _ = self.poll_node_now(&name).await;
                }
                return (0, format!("slot: job {id} cancelled"));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        (1, format!("slot: job {id} still stopping after 10s"))
    }

    /// Applies `u` to tracked job `id` (`handed`: a row of `active`);
    /// whether it ended. Nothing is applied once a handover took the table.
    fn update_tracked(
        &self,
        id: i64,
        handed: bool,
        u: &TrackUpdate,
        holding: &mut Option<Holding>,
    ) -> Applied {
        let now = now_ms();
        let job = {
            let mut g = self.inner.lock().expect("server lock");
            if g.handing_over {
                return Applied::HandedOver;
            }
            if handed {
                let Some(l) = g.active.get_mut(&id) else {
                    return Applied::Ended;
                };
                // The daemon runs and ends a handed job itself.
                if u.started || u.exit.is_some() {
                    crate::waits::clear(&mut l.job, &mut l.holding, now);
                    l.job.phase.clear();
                    l.job.read_bytes = None;
                } else {
                    apply(&mut l.job, &mut l.holding, u, now);
                }
                l.job.clone()
            } else {
                let Some(j) = g.tracked.get_mut(&id) else {
                    return Applied::Ended;
                };
                if apply(j, holding, u, now) {
                    let job = j.clone();
                    g.tracked.remove(&id);
                    g.done.push_back(Done {
                        job: job.clone(),
                        out: None,
                    });
                    while g.done.len() > self.cfg.keep_jobs {
                        g.done.pop_front();
                    }
                    job
                } else {
                    j.clone()
                }
            }
        };
        let ended = job.state.ended();
        self.send(&Event::Job { job });
        if ended || (handed && (u.started || u.exit.is_some())) {
            Applied::Ended
        } else {
            Applied::Goes
        }
    }

    /// The tracking connection of job `id` closed before its exit: a handed
    /// job's phase is cleared, a row of its own ends as cancelled. Once a
    /// handover took the table the next process sees the close instead.
    fn close_tracked(&self, id: i64, handed: bool, holding: &mut Option<Holding>) -> Applied {
        let now = now_ms();
        let job = {
            let mut g = self.inner.lock().expect("server lock");
            if g.handing_over {
                return Applied::HandedOver;
            }
            if handed {
                let Some(l) = g.active.get_mut(&id) else {
                    return Applied::Ended;
                };
                crate::waits::clear(&mut l.job, &mut l.holding, now);
                l.job.phase.clear();
                l.job.read_bytes = None;
                l.job.clone()
            } else {
                let Some(mut job) = g.tracked.remove(&id) else {
                    return Applied::Ended;
                };
                // A job cancelled while held keeps the hold in its record.
                crate::waits::count(&mut job, holding, now);
                job.state = JobState::Cancelled;
                job.exit = -1;
                job.ended_ms = now;
                // `slot cancel` names itself; else the client went away.
                if job.cancel_reason.is_empty() {
                    job.cancel_reason = if job.phase.is_empty() {
                        "its client ended".into()
                    } else {
                        format!("its client ended while {}", job.phase)
                    };
                }
                job.phase.clear();
                job.read_bytes = None;
                g.done.push_back(Done {
                    job: job.clone(),
                    out: None,
                });
                while g.done.len() > self.cfg.keep_jobs {
                    g.done.pop_front();
                }
                job
            }
        };
        if !handed {
            // Its node's row of the job is the node's last answer: the
            // client's end shows there now, not at the next poll.
            self.client_ended(job.id, &job.node, &job.cwd, &job.argv);
        }
        self.send(&Event::Job { job });
        Applied::Ended
    }

    /// Sends the event of tracked job `id`.
    fn publish_tracked(&self, id: i64, handed: bool) {
        if handed {
            self.publish(id);
            return;
        }
        let job = self
            .inner
            .lock()
            .expect("server lock")
            .tracked
            .get(&id)
            .cloned();
        if let Some(job) = job {
            self.send(&Event::Job { job });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tracked_job_runs_and_ends_with_its_code() {
        let req = Request {
            cwd: "/w/tree".into(),
            repo: "tree".into(),
            ..Request::default()
        };
        let t = Track {
            argv: vec!["cargo".into(), "test".into()],
            host: "build-1".into(),
            job: None,
            movable: true,
            placement: "holds the newest build of its tree".into(),
            phase: crate::track::SYNCING.into(),
        };
        let mut j = row(4, &req, &t, 100);
        assert_eq!(
            (j.state, j.phase.as_str(), j.direct),
            (JobState::Queued, "syncing", true)
        );
        assert_eq!(j.node, "build-1");
        assert_eq!(j.placement, "holds the newest build of its tree");
        let syncing = TrackUpdate {
            phase: crate::track::SYNCING.into(),
            read_bytes: Some(4096),
            ..TrackUpdate::default()
        };
        assert!(!apply(&mut j, &mut None, &syncing, 150));
        assert_eq!(j.read_bytes, Some(4096));
        let moved = TrackUpdate {
            phase: crate::track::SYNCING.into(),
            host: "build-2".into(),
            placement: "build-1 holds the newest build of its tree, but …".into(),
            ..TrackUpdate::default()
        };
        assert!(!apply(&mut j, &mut None, &moved, 160));
        assert_eq!(
            (j.node.as_str(), j.placement.as_str()),
            (
                "build-2",
                "build-1 holds the newest build of its tree, but …"
            )
        );
        let started = TrackUpdate {
            started: true,
            ..TrackUpdate::default()
        };
        assert!(!apply(&mut j, &mut None, &started, 200));
        assert_eq!(
            (j.state, j.started_ms, j.phase.as_str()),
            (JobState::Running, 200, "")
        );
        let exit = TrackUpdate {
            exit: Some(101),
            cpu_ms: Some(12_340),
            peak_rss: Some(1 << 28),
            ..TrackUpdate::default()
        };
        assert!(apply(&mut j, &mut None, &exit, 300));
        assert_eq!((j.state, j.exit, j.ended_ms), (JobState::Failed, 101, 300));
        // What the job used on its node, as the node measured it.
        assert!((j.cpu_s - 12.34).abs() < 1e-9, "{}", j.cpu_s);
        assert_eq!(j.peak_rss, 1 << 28);
    }

    /// A job whose node drains waits for it: its wait reason says so while
    /// it is queued on that node, and the time goes to its wait history
    /// each time it is sent again or starts.
    #[test]
    fn a_tracked_job_whose_node_drains_waits_for_it_and_keeps_the_time() {
        let req = Request {
            cwd: "/w/tree".into(),
            repo: "tree".into(),
            ..Request::default()
        };
        let queued = crate::track::queued_on("build-1");
        let t = Track {
            argv: vec!["cargo".into(), "test".into()],
            host: "build-1".into(),
            job: None,
            movable: false,
            placement: String::new(),
            phase: queued.clone(),
        };
        let mut j = row(4, &req, &t, 100);
        let mut holding = None;
        let draining = TrackUpdate {
            phase: crate::track::NODE_DRAINING.into(),
            ..TrackUpdate::default()
        };
        let again = TrackUpdate {
            phase: queued.clone(),
            ..TrackUpdate::default()
        };
        assert!(!apply(&mut j, &mut holding, &draining, 1_000));
        assert_eq!(
            (j.phase.as_str(), j.wait_reason.as_str()),
            (queued.as_str(), crate::waits::NODE_DRAINING)
        );
        assert!(!apply(&mut j, &mut holding, &again, 4_000));
        assert_eq!(
            (j.phase.as_str(), j.wait_reason.as_str()),
            (queued.as_str(), "")
        );
        let drained = |ms| {
            vec![crate::types::Wait {
                reason: crate::waits::NODE_DRAINING.into(),
                ms,
                text: crate::waits::NODE_DRAINING.into(),
            }]
        };
        assert_eq!(j.waits, drained(3_000));
        assert!(!apply(&mut j, &mut holding, &draining, 5_000));
        let started = TrackUpdate {
            started: true,
            ..TrackUpdate::default()
        };
        assert!(!apply(&mut j, &mut holding, &started, 6_500));
        assert_eq!((j.state, j.wait_reason.as_str()), (JobState::Running, ""));
        assert_eq!(j.waits, drained(4_500));
    }

    /// A job whose client waits for a root on its node is queued with the
    /// phase and the reason its client sends, the same line sent again
    /// changes nothing, and the time goes to its wait history under
    /// `root` once its client syncs.
    #[test]
    fn a_tracked_job_that_waits_for_a_root_is_queued_with_the_reason() {
        let req = Request {
            cwd: "/w/tree".into(),
            repo: "tree".into(),
            ..Request::default()
        };
        let t = Track {
            argv: vec!["task".into(), "check".into()],
            host: "build-1".into(),
            job: None,
            movable: false,
            placement: String::new(),
            phase: crate::track::SYNCING.into(),
        };
        let mut j = row(5, &req, &t, 100);
        let mut holding = None;
        let why = "root /w/cir on build-1 holds the files of /w/wt/cir for the job of pid 7 on \
                   this machine";
        let waits = TrackUpdate {
            phase: crate::track::queued_for_root("build-1"),
            root_wait: why.into(),
            ..TrackUpdate::default()
        };
        assert!(!apply(&mut j, &mut holding, &waits, 1_000));
        assert!(!apply(&mut j, &mut holding, &waits, 2_000));
        assert_eq!(
            (j.state, j.phase.as_str(), j.wait_reason.as_str()),
            (JobState::Queued, "queued for a root on build-1", why)
        );
        let syncing = TrackUpdate {
            phase: crate::track::SYNCING.into(),
            ..TrackUpdate::default()
        };
        assert!(!apply(&mut j, &mut holding, &syncing, 4_000));
        assert_eq!((j.phase.as_str(), j.wait_reason.as_str()), ("syncing", ""));
        assert_eq!(
            j.waits,
            vec![crate::types::Wait {
                reason: crate::waits::ROOT.into(),
                ms: 3_000,
                text: why.into(),
            }]
        );
    }

    /// A handover the new process does not take: each row of its own ends
    /// as cancelled with the reason, the ended rows stay, and a handed
    /// job's connection leaves no row of its own. Among the kept jobs the
    /// rows go where they ended, and only the newest are kept.
    #[test]
    fn rows_a_new_process_cannot_follow_end_as_cancelled_among_the_kept_jobs() {
        let req = Request {
            cwd: "/w/tree".into(),
            ..Request::default()
        };
        let t = Track {
            argv: vec!["cargo".into(), "build".into()],
            host: "build-1".into(),
            job: None,
            movable: false,
            placement: String::new(),
            phase: String::new(),
        };
        let mut running = row(7, &req, &t, 100);
        running.state = JobState::Running;
        let mut ended = row(5, &req, &t, 50);
        ended.state = JobState::Ok;
        ended.ended_ms = 90;
        let tracked = |id, job| handover::Tracked {
            id,
            job,
            pid: Some(1),
            uid: Some(1000),
            movable: false,
            fd: Some(12),
            unread: Vec::new(),
        };
        let mut state = handover::State {
            tracked: vec![tracked(7, Some(running)), tracked(3, None)],
            tracked_done: vec![ended],
            ..handover::State::default()
        };
        let rows = not_followed_all(&mut state, "a test");
        assert!(state.tracked.is_empty() && state.tracked_done.is_empty());
        let shown: Vec<_> = rows
            .iter()
            .map(|j| (j.id, j.state, j.exit, j.cancel_reason.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                (
                    7,
                    JobState::Cancelled,
                    -1,
                    "not followed after a reload: a test"
                ),
                (5, JobState::Ok, 0, "")
            ]
        );
        assert!(rows[0].ended_ms > 0);

        let logged = |id, ended_ms| Done {
            job: Job {
                ended_ms,
                ..row(id, &req, &t, 0)
            },
            out: None,
        };
        let mut done: VecDeque<Done> = [logged(1, 10), logged(2, 80), logged(4, 120)].into();
        put_ended(&mut done, rows, 3);
        let ids: Vec<i64> = done.iter().map(|d| d.job.id).collect();
        assert_eq!(ids, [5, 4, 7], "in the order they ended, the newest 3");
    }

    #[test]
    fn a_line_ends_at_its_newline_or_at_the_limit() {
        assert_eq!(next_line(b"{}\n{"), Some((2, 3)));
        assert_eq!(next_line(b"{\"phase\":"), None);
        let long = vec![b'x'; LINE_MAX + 10];
        assert_eq!(next_line(&long), Some((LINE_MAX, LINE_MAX)));
        let mut cut = vec![b'x'; LINE_MAX + 1];
        cut.push(b'\n');
        assert_eq!(next_line(&cut), Some((LINE_MAX, LINE_MAX)));
    }
}

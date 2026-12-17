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
//! logs it. They are not passed on at a handover: the connection closes,
//! and the client registers its job again.

use std::sync::Arc;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tokio::io::{AsyncBufReadExt, AsyncReadExt as _, BufReader};
use tokio::net::unix::OwnedReadHalf;

use super::{Done, Server, now_ms};
use crate::proto::{Request, Track, TrackUpdate};
use crate::types::{Event, Job, JobState};
use crate::waits::Holding;

/// Bytes of a line a tracking client may send.
const LINE_MAX: u64 = 4096;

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

impl Server {
    /// Shows the job of the tracking client of `req` until its connection
    /// `rd` closes; `peer` is the client's process id, `uid` its user id.
    pub(super) async fn track(
        self: Arc<Self>,
        req: Request,
        rd: BufReader<OwnedReadHalf>,
        peer: Option<i32>,
        uid: Option<u32>,
    ) {
        let Some(t) = req.track.clone() else { return };
        // Only the client of a handed job names it: its process is the job's.
        let id = if let Some(id) = t.job {
            let mut g = self.inner.lock().expect("server lock");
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
            let mut g = self.inner.lock().expect("server lock");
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
        self.publish_tracked(id, t.job.is_some());
        let mut lines = rd.take(LINE_MAX).lines();
        let mut ended = false;
        // The reason that holds a row of its own; a handed job keeps its in
        // its live entry.
        let mut holding = None;
        loop {
            let Ok(Some(line)) = lines.next_line().await else {
                break;
            };
            lines.get_mut().set_limit(LINE_MAX);
            let Ok(u) = serde_json::from_str::<TrackUpdate>(&line) else {
                continue;
            };
            ended = self.update_tracked(id, t.job.is_some(), &u, &mut holding);
            if ended {
                break;
            }
        }
        if !ended {
            self.close_tracked(id, t.job.is_some(), &mut holding);
        }
        if t.job.is_none() {
            let mut g = self.inner.lock().expect("server lock");
            g.tracked_clients.remove(&id);
        }
    }

    /// `slot cancel <id>` from a client with user id `uid` of a row of its
    /// own: the job's process here is its remote-mode client, so the client
    /// gets SIGTERM, as from its terminal. It closes its connection to the
    /// node, whose daemon ends the job, and exits; the row ends as
    /// cancelled. Waits up to 10 s for the row to end.
    pub(super) async fn cancel_tracked(&self, id: i64, uid: Option<u32>) -> (i32, String) {
        let pid = {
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
            if let Some(j) = g.tracked.get_mut(&id) {
                j.cancel_reason = CANCELLED.into();
            }
            pid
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
                return (0, format!("slot: job {id} cancelled"));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        (1, format!("slot: job {id} still stopping after 10s"))
    }

    /// Applies `u` to tracked job `id` (`handed`: a row of `active`);
    /// whether it ended.
    fn update_tracked(
        &self,
        id: i64,
        handed: bool,
        u: &TrackUpdate,
        holding: &mut Option<Holding>,
    ) -> bool {
        let now = now_ms();
        let job = {
            let mut g = self.inner.lock().expect("server lock");
            if handed {
                let Some(l) = g.active.get_mut(&id) else {
                    return true;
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
                    return true;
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
        ended || (handed && (u.started || u.exit.is_some()))
    }

    /// The tracking connection of job `id` closed before its exit: a handed
    /// job's phase is cleared, a row of its own ends as cancelled.
    fn close_tracked(&self, id: i64, handed: bool, holding: &mut Option<Holding>) {
        let now = now_ms();
        let job = {
            let mut g = self.inner.lock().expect("server lock");
            if handed {
                let Some(l) = g.active.get_mut(&id) else {
                    return;
                };
                crate::waits::clear(&mut l.job, &mut l.holding, now);
                l.job.phase.clear();
                l.job.read_bytes = None;
                l.job.clone()
            } else {
                let Some(mut job) = g.tracked.remove(&id) else {
                    return;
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
        self.send(&Event::Job { job });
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
}

//! Remote jobs this daemon shows and does not run ([`Request::track`]).
//!
//! A remote-mode client scans and sends its tree before its job is queued
//! anywhere: in a tree of 3 GB that took minutes, and no view showed the
//! job. Such a client now opens a connection to this machine's daemon
//! before the scan and keeps it until the job ended. Its job is a row of
//! `active` from then on, `queued` with the phase `syncing`, then `queued
//! on <host>`, `running` once the server started it and an ended job of
//! `done` with its exit code. When the connection closes without an exit,
//! the row ends as cancelled. A job this daemon handed to a node is a row
//! already: its client names it ([`Track::job`]) and that row shows the
//! phase while the client syncs.
//!
//! The rows are not written to the job log: the server that ran the job
//! logs it. They are not passed on at a handover: the connection closes,
//! and the client registers its job again.

use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncReadExt as _, BufReader};
use tokio::net::unix::OwnedReadHalf;

use super::{Done, Server, now_ms};
use crate::proto::{Request, Track, TrackUpdate};
use crate::types::{Event, Job, JobState};

/// Bytes of a line a tracking client may send.
const LINE_MAX: u64 = 4096;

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
        node: t.host.clone(),
        from_node: false,
        sync_ms: None,
        sync_bytes: None,
        extra_trees: Vec::new(),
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

/// Applies `u` to `j` at `now`; whether the job ended.
fn apply(j: &mut Job, u: &TrackUpdate, now: i64) -> bool {
    if let Some(code) = u.exit {
        j.ended_ms = now;
        if j.started_ms == 0 {
            j.started_ms = now;
        }
        j.exit = code;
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
    j.read_bytes = u.read_bytes;
    false
}

impl Server {
    /// Shows the job of the tracking client of `req` until its connection
    /// `rd` closes; `peer` is the client's process id.
    pub(super) async fn track(
        self: Arc<Self>,
        req: Request,
        rd: BufReader<OwnedReadHalf>,
        peer: Option<i32>,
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
            id
        };
        self.publish_tracked(id, t.job.is_some());
        let mut lines = rd.take(LINE_MAX).lines();
        let mut ended = false;
        loop {
            let Ok(Some(line)) = lines.next_line().await else {
                break;
            };
            lines.get_mut().set_limit(LINE_MAX);
            let Ok(u) = serde_json::from_str::<TrackUpdate>(&line) else {
                continue;
            };
            ended = self.update_tracked(id, t.job.is_some(), &u);
            if ended {
                break;
            }
        }
        if !ended {
            self.close_tracked(id, t.job.is_some());
        }
    }

    /// Applies `u` to tracked job `id` (`handed`: a row of `active`);
    /// whether it ended.
    fn update_tracked(&self, id: i64, handed: bool, u: &TrackUpdate) -> bool {
        let now = now_ms();
        let job = {
            let mut g = self.inner.lock().expect("server lock");
            if handed {
                let Some(l) = g.active.get_mut(&id) else {
                    return true;
                };
                // The daemon runs and ends a handed job itself.
                if u.started || u.exit.is_some() {
                    l.job.phase.clear();
                    l.job.read_bytes = None;
                } else {
                    apply(&mut l.job, u, now);
                }
                l.job.clone()
            } else {
                let Some(j) = g.tracked.get_mut(&id) else {
                    return true;
                };
                if apply(j, u, now) {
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
    fn close_tracked(&self, id: i64, handed: bool) {
        let job = {
            let mut g = self.inner.lock().expect("server lock");
            if handed {
                let Some(l) = g.active.get_mut(&id) else {
                    return;
                };
                l.job.phase.clear();
                l.job.read_bytes = None;
                l.job.clone()
            } else {
                let Some(mut job) = g.tracked.remove(&id) else {
                    return;
                };
                job.state = JobState::Cancelled;
                job.exit = -1;
                job.ended_ms = now_ms();
                job.cancel_reason = if job.phase.is_empty() {
                    "its client ended".into()
                } else {
                    format!("its client ended while {}", job.phase)
                };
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
            phase: crate::track::SYNCING.into(),
        };
        let mut j = row(4, &req, &t, 100);
        assert_eq!(
            (j.state, j.phase.as_str(), j.direct),
            (JobState::Queued, "syncing", true)
        );
        assert_eq!(j.node, "build-1");
        let syncing = TrackUpdate {
            phase: crate::track::SYNCING.into(),
            read_bytes: Some(4096),
            ..TrackUpdate::default()
        };
        assert!(!apply(&mut j, &syncing, 150));
        assert_eq!(j.read_bytes, Some(4096));
        let started = TrackUpdate {
            started: true,
            ..TrackUpdate::default()
        };
        assert!(!apply(&mut j, &started, 200));
        assert_eq!(
            (j.state, j.started_ms, j.phase.as_str()),
            (JobState::Running, 200, "")
        );
        let exit = TrackUpdate {
            exit: Some(101),
            ..TrackUpdate::default()
        };
        assert!(apply(&mut j, &exit, 300));
        assert_eq!((j.state, j.exit, j.ended_ms), (JobState::Failed, 101, 300));
    }
}

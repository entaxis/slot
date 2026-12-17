//! A job's wait history ([`Job::waits`]): what held it in the queue besides
//! slots, by kind of reason, and for how long. The daemon sets a queued
//! job's `wait_reason` only through [`set`], so each change of kind closes
//! the time the reason before held; the totals per kind add up because a
//! kind is a short key, not the reason's text with its numbers.

use crate::types::{Job, Wait};

/// The CPU limit (`slot cpu-limit`): the host is busier than the mark.
pub const HOST_BUSY: &str = "host busy";
/// Free space on a filesystem the job builds on is below the floor.
pub const DISK: &str = "disk";
/// Available memory is below what the job is expected to need.
pub const MEMORY: &str = "memory";
/// Another job builds in the job's cargo target directory.
pub const TARGET: &str = "target directory";
/// Admission by share (`slot admission shares`): no share free for it.
pub const SHARE: &str = "share";
/// The job's node does not answer while its daemon drains (stopped or
/// restarted); its client sends the job again when the node answers.
pub const NODE_DRAINING: &str = "node draining";
/// A root of a remote job on its node holds other files for another job of
/// the client's machine, or goes to a job queued first to land other files
/// there (`--root-from`); the client waits before its sync.
pub const ROOT: &str = "root";
/// A device the job needs (`slot --needs gpu`): every unit of it is held
/// by other jobs, or only a node has it and none has room.
pub const DEVICE: &str = "device";
/// What [`by_reason`] names the queue wait that no other reason held: the
/// job stood in the queue for slots.
pub const SLOTS: &str = "slots";

/// The reason that holds a queued job now: its kind and since when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Holding {
    /// The kind of reason, one of the constants of this module.
    pub kind: &'static str,
    /// When it began to hold, Unix milliseconds.
    pub since_ms: i64,
}

/// Sets `job.wait_reason` to `text`, a reason of kind `kind`, at `now_ms`;
/// an empty `text` says nothing but slots holds the job. When the kind
/// changes, the time the reason before held goes to its kind in
/// `job.waits` with its last text ([`count`]). Returns whether
/// `wait_reason` changed.
pub fn set(
    job: &mut Job,
    holding: &mut Option<Holding>,
    kind: &'static str,
    text: &str,
    now_ms: i64,
) -> bool {
    let kind = (!text.is_empty()).then_some(kind);
    if holding.map(|h| h.kind) != kind {
        count(job, holding, now_ms);
        *holding = kind.map(|kind| Holding {
            kind,
            since_ms: now_ms,
        });
    }
    if job.wait_reason == text {
        return false;
    }
    text.clone_into(&mut job.wait_reason);
    true
}

/// Clears `job.wait_reason` at `now_ms`, counting the reason that held.
pub fn clear(job: &mut Job, holding: &mut Option<Holding>, now_ms: i64) -> bool {
    set(job, holding, "", "", now_ms)
}

/// Adds the time the reason that holds the job (`holding`) held until
/// `now_ms` to its kind in `job.waits`, with the text of `wait_reason`, and
/// ends it; `wait_reason` stays as it is.
pub fn count(job: &mut Job, holding: &mut Option<Holding>, now_ms: i64) {
    let Some(h) = holding.take() else { return };
    let ms = u64::try_from(now_ms - h.since_ms).unwrap_or(0);
    match job.waits.iter_mut().find(|w| w.reason == h.kind) {
        Some(w) => {
            w.ms += ms;
            w.text.clone_from(&job.wait_reason);
        }
        None => job.waits.push(Wait {
            reason: h.kind.to_string(),
            ms,
            text: job.wait_reason.clone(),
        }),
    }
}

/// Seconds of `job`'s queue wait per kind of reason, `slots` for the rest
/// of `started_ms - enqueued_ms`; nothing for a job that never started.
pub fn by_reason(job: &Job) -> Vec<(String, f64)> {
    if job.started_ms <= 0 {
        return Vec::new();
    }
    let total = u64::try_from(job.started_ms - job.enqueued_ms).unwrap_or(0);
    let mut out: Vec<(String, f64)> = job
        .waits
        .iter()
        .map(|w| (w.reason.clone(), w.ms as f64 / 1000.0))
        .collect();
    let held: u64 = job.waits.iter().map(|w| w.ms).sum();
    let rest = total.saturating_sub(held);
    if rest > 0 {
        out.push((SLOTS.to_string(), rest as f64 / 1000.0));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> Job {
        serde_json::from_value(serde_json::json!({
            "id": 1, "argv": ["true"], "cwd": "/w", "repo": "r", "toolchain": "other",
            "remote": false, "tokens": 1, "state": "queued", "enqueued_ms": 1000,
            "started_ms": 0, "ended_ms": 0, "exit": 0, "cpu_s": 0.0,
            "compile_server_cpu_s": 0.0, "peak_rss": 0,
        }))
        .unwrap()
    }

    /// A reason whose text changes keeps one span; a change of kind closes
    /// it; a kind that holds again adds to its total and keeps the last text.
    #[test]
    fn each_kind_sums_the_time_it_held_and_keeps_its_last_text() {
        let mut j = job();
        let mut h = None;
        assert!(set(&mut j, &mut h, HOST_BUSY, "host busy: pool 18.4", 1000));
        assert!(set(&mut j, &mut h, HOST_BUSY, "host busy: pool 19.0", 1200));
        assert!(j.waits.is_empty(), "the span still holds");
        assert!(set(&mut j, &mut h, MEMORY, "1.0 GB available", 1500));
        assert!(clear(&mut j, &mut h, 1600));
        assert!(!clear(&mut j, &mut h, 1700));
        assert!(set(&mut j, &mut h, HOST_BUSY, "host busy: pool 17.5", 1800));
        clear(&mut j, &mut h, 2000);
        let got: Vec<(&str, u64, &str)> = j
            .waits
            .iter()
            .map(|w| (w.reason.as_str(), w.ms, w.text.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                (HOST_BUSY, 700, "host busy: pool 17.5"),
                (MEMORY, 100, "1.0 GB available"),
            ]
        );
        assert_eq!((j.wait_reason.as_str(), h), ("", None));
    }

    /// A job that ends while held counts the hold and keeps its reason.
    #[test]
    fn count_ends_the_hold_and_keeps_the_reason() {
        let mut j = job();
        let mut h = None;
        set(&mut j, &mut h, DISK, "builds need 25.0 GB", 1000);
        count(&mut j, &mut h, 1400);
        count(&mut j, &mut h, 1900);
        assert_eq!(j.wait_reason, "builds need 25.0 GB");
        assert_eq!((j.waits.len(), j.waits[0].ms), (1, 400));
    }

    /// The wait by reason adds up to the queue wait: the rest is `slots`.
    #[test]
    fn the_rest_of_the_queue_wait_is_for_slots() {
        let mut j = job();
        assert!(by_reason(&j).is_empty(), "a job that never started");
        let mut h = None;
        set(&mut j, &mut h, HOST_BUSY, "host busy", 1000);
        clear(&mut j, &mut h, 3000);
        j.started_ms = 3500;
        assert_eq!(
            by_reason(&j),
            [(HOST_BUSY.to_string(), 2.0), (SLOTS.to_string(), 0.5)]
        );
        j.started_ms = 3000;
        assert_eq!(by_reason(&j), [(HOST_BUSY.to_string(), 2.0)]);
    }
}

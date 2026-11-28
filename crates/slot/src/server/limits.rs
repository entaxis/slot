//! Headroom: the share of the CPU kept free for interactive work.
//!
//! A headroom of `h` percent lowers the number of circulating jobserver
//! tokens to `tokens * (100 - h) / 100` and, when the daemon runs in a systemd
//! user unit, sets `CPUQuota` on that unit to `(100 - h) * cores` percent. Every
//! job runs inside the unit's cgroup, so the quota is a hard cap on all of them
//! together, test binaries and compile servers started by a job included.
//! That is the `pool` base; on the `machine` base the quota follows the CPU
//! used outside the pool instead (`server::machine`).

use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

pub use crate::types::HeadroomBase;

/// Largest headroom accepted, percent.
pub const MAX_HEADROOM: u8 = 50;

/// File in the state directory that keeps the headroom across restarts.
pub const FILE: &str = "limits.json";

/// What is saved in [`FILE`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    /// Headroom, percent.
    pub headroom_percent: u8,
    /// Headroom during a call, percent, 0 = call mode off; `None` = the
    /// daemon's `--call-headroom`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_headroom_percent: Option<u8>,
    /// What the headroom is a share of; the pool in a file from before 0.16.
    #[serde(default)]
    pub base: HeadroomBase,
    /// Seconds a job may run before the daemon ends it (`slot run-limit`);
    /// `None`, and absent from the file: no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_limit_s: Option<u64>,
    /// The most a job may name with `slot --timeout`, seconds; `None`, and
    /// absent from the file: [`crate::run_limit::DEFAULT_MAX_S`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_limit_max_s: Option<u64>,
    /// Build processes one job may run at once (`slot job-parallel`);
    /// `None`, and absent from the file: no limit, jobs get the pool's
    /// jobserver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_parallel: Option<usize>,
    /// Busy CPUs of the host from which the start of a queued job is held
    /// (`slot cpu-limit`); `None`, and absent from the file: no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_busy_max: Option<f64>,
    /// Jobs that may always run under that limit; `None`, and absent from
    /// the file: [`crate::cpu_limit::DEFAULT_FLOOR`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_busy_floor: Option<usize>,
    /// CPU pressure of the host, percent, from which the start of a queued
    /// job is held as well (`slot cpu-limit --pressure`); `None`, and absent
    /// from the file: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_pressure_max: Option<f64>,
    /// How queued jobs are admitted (`slot admission`); `slots`, and absent
    /// from the file, until shares are named.
    #[serde(default, skip_serializing_if = "is_slots")]
    pub admission: crate::shares::Mode,
    /// Jobs that run whatever the share says; `None`, and absent from the
    /// file: [`crate::shares::DEFAULT_FLOOR`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_floor: Option<usize>,
    /// The most jobs that run at once by share; `None`, and absent from the
    /// file: [`crate::shares::DEFAULT_MAX`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_max: Option<usize>,
    /// CPU pressure over which only short jobs start by share; `None`, and
    /// absent from the file: [`crate::shares::DEFAULT_PRESSURE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_pressure_max: Option<f64>,
    /// The least the budget falls to by share, CPUs; `None`, and absent
    /// from the file: [`crate::shares::DEFAULT_MIN_FRACTION`] of the CPUs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_min_budget: Option<f64>,
    /// Free space below which eviction starts, GB, 0 = off (`slot
    /// evict-below`); `None`, and absent from the file: `--evict-below`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evict_below_gb: Option<f64>,
    /// The idle keep of eviction, seconds (`slot evict-below --idle`); `None`,
    /// and absent from the file: [`crate::evict::DEFAULT_MIN_IDLE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evict_idle_s: Option<u64>,
    /// The disk floor of builds, GB, 0 = the disk hold off (`slot
    /// min-free-disk`); `None`, and absent from the file: `--min-free-disk`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_free_disk_gb: Option<f64>,
    /// The light disk floor, GB (`slot min-free-disk --light`); `None`, and
    /// absent from the file: `--min-free-disk-light`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_free_disk_light_gb: Option<f64>,
}

// serde hands `skip_serializing_if` a reference.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_slots(m: &crate::shares::Mode) -> bool {
    *m == crate::shares::Mode::Slots
}

impl Saved {
    /// The disk floors saved here (`slot min-free-disk`).
    pub fn disk_floors(&self) -> crate::min_free_disk::Set {
        crate::min_free_disk::Set {
            min_free_disk_gb: self.min_free_disk_gb,
            min_free_disk_light_gb: self.min_free_disk_light_gb,
        }
    }

    /// The admission settings saved here.
    pub fn shares(&self) -> crate::shares::Settings {
        crate::shares::Settings::loaded(
            self.admission,
            self.share_floor,
            self.share_max,
            self.share_pressure_max,
        )
        .with_min_budget(self.share_min_budget)
    }
}

/// Reads the saved headroom; 0 when the file is missing or unreadable.
pub fn load(dir: &Path) -> Saved {
    std::fs::read_to_string(dir.join(FILE))
        .ok()
        .and_then(|s| serde_json::from_str::<Saved>(&s).ok())
        .map(|s| {
            let cpu = crate::cpu_limit::Limits::loaded(
                s.cpu_busy_max,
                s.cpu_busy_floor,
                s.cpu_pressure_max,
            );
            let shares = s.shares();
            Saved {
                headroom_percent: s.headroom_percent.min(MAX_HEADROOM),
                call_headroom_percent: s.call_headroom_percent.map(|c| c.min(MAX_HEADROOM)),
                base: s.base,
                run_limit_s: s.run_limit_s.filter(|&l| l > 0),
                run_limit_max_s: s.run_limit_max_s.filter(|&m| m > 0),
                job_parallel: s.job_parallel.filter(|&n| n > 0),
                cpu_busy_max: cpu.cpu_busy_max,
                cpu_busy_floor: cpu.cpu_busy_floor,
                cpu_pressure_max: cpu.cpu_pressure_max,
                admission: shares.mode,
                share_floor: shares.floor,
                share_max: shares.max,
                share_pressure_max: shares.pressure_max,
                share_min_budget: shares.min_budget,
                evict_below_gb: s
                    .evict_below_gb
                    .filter(|&g| crate::evict::below_refused(g).is_none()),
                evict_idle_s: s
                    .evict_idle_s
                    .filter(|&i| crate::evict::idle_refused(i).is_none()),
                min_free_disk_gb: s
                    .min_free_disk_gb
                    .filter(|&g| crate::min_free_disk::refused(g).is_none()),
                min_free_disk_light_gb: s
                    .min_free_disk_light_gb
                    .filter(|&g| crate::min_free_disk::refused(g).is_none()),
            }
        })
        .unwrap_or_default()
}

/// Writes the headroom.
pub fn save(dir: &Path, saved: Saved) -> std::io::Result<()> {
    let tmp = dir.join(format!("{FILE}.tmp"));
    std::fs::write(&tmp, serde_json::to_vec(&saved)?)?;
    std::fs::rename(tmp, dir.join(FILE))
}

/// Tokens that circulate with `headroom` percent kept free; at least 1.
pub fn effective_tokens(tokens: usize, headroom: u8) -> usize {
    let keep = 100 - usize::from(headroom.min(MAX_HEADROOM));
    ((tokens * keep + 50) / 100).max(1)
}

/// The `CPUQuota` percent for `headroom` on `cores` CPUs; `None` for no cap.
pub fn cpu_quota_percent(cores: u32, headroom: u8) -> Option<u32> {
    let h = u32::from(headroom.min(MAX_HEADROOM));
    (h > 0).then(|| (100 - h) * cores)
}

/// Sets or clears `CPUQuota` on `unit`. `Err` carries the reason.
pub fn apply_quota(unit: Option<&str>, quota: Option<u32>) -> Result<(), String> {
    let Some(unit) = unit else {
        return Err("not running in a systemd user unit".into());
    };
    let value = quota.map_or_else(|| "CPUQuota=".to_string(), |q| format!("CPUQuota={q}%"));
    let ok = Command::new("systemctl")
        .args(["--user", "set-property", "--runtime", unit, &value])
        .stdin(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if ok {
        Ok(())
    } else {
        Err(format!("systemctl set-property {unit} {value} failed"))
    }
}

/// Body of `PUT /api/limits`; a field left out is not changed.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct Request {
    /// Headroom, percent, 0 to [`MAX_HEADROOM`].
    #[serde(default)]
    pub headroom_percent: Option<u8>,
    /// Headroom during a call, percent, 0 to [`MAX_HEADROOM`]; 0 turns call
    /// mode off.
    #[serde(default)]
    pub call_headroom_percent: Option<u8>,
    /// What the headroom is a share of, `pool` or `machine`.
    #[serde(default)]
    pub headroom_base: Option<HeadroomBase>,
}

/// Call mode as `GET /api/limits` shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CallView {
    /// Whether a call holds the microphone or the camera now.
    pub active: bool,
    /// Applications seen capturing.
    pub apps: Vec<String>,
    /// Headroom before the call, which comes back after it.
    pub base_percent: u8,
    /// Whether the headroom was set by hand during this call, so it stays.
    pub manual: bool,
    /// Seconds until the headroom goes back, once no capture is seen.
    pub ends_in_s: Option<u64>,
    /// Why call detection does not run; empty when it does.
    pub note: String,
}

/// Answer of `GET` and `PUT /api/limits`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct View {
    /// Headroom, percent.
    pub headroom_percent: u8,
    /// `CPUQuota` set on the daemon's unit, percent; `None` when not capped.
    pub cpu_quota_percent: Option<u32>,
    /// Tokens that circulate.
    pub effective_tokens: usize,
    /// Pool size configured at start.
    pub tokens: usize,
    /// Whether the daemon runs in a systemd user unit, so the quota applies.
    pub systemd: bool,
    /// Why the quota is not applied; empty when it is.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// Headroom during a call, percent; 0 = call mode off. 0 from a daemon
    /// older than 0.5.0.
    #[serde(default)]
    pub call_headroom_percent: u8,
    /// Call mode now.
    #[serde(default)]
    pub call: CallView,
    /// What the headroom is a share of; `pool` from a daemon older than 0.16.
    #[serde(default)]
    pub headroom_base: HeadroomBase,
}

/// Whether a browser request from `origin` may change settings. A request
/// without `Origin` comes from a program such as curl or `slot headroom`.
/// A page served by the daemon itself sends its own origin.
pub fn origin_allowed(origin: Option<&str>, port: u16) -> bool {
    match origin {
        None => true,
        Some(o) => {
            o == format!("http://127.0.0.1:{port}") || o == format!("http://localhost:{port}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_and_quota_follow_headroom() {
        assert_eq!(effective_tokens(20, 0), 20);
        assert_eq!(effective_tokens(20, 25), 15);
        assert_eq!(effective_tokens(20, 30), 14);
        assert_eq!(effective_tokens(20, 50), 10);
        assert_eq!(effective_tokens(20, 90), 10, "capped at 50 %");
        assert_eq!(effective_tokens(1, 50), 1);
        assert_eq!(effective_tokens(3, 50), 2);
        assert_eq!(cpu_quota_percent(20, 0), None);
        assert_eq!(cpu_quota_percent(20, 30), Some(1400));
        assert_eq!(cpu_quota_percent(8, 50), Some(400));
    }

    #[test]
    fn headroom_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).headroom_percent, 0);
        save(
            dir.path(),
            Saved {
                headroom_percent: 35,
                call_headroom_percent: None,
                base: HeadroomBase::Pool,
                ..Saved::default()
            },
        )
        .unwrap();
        assert_eq!(load(dir.path()).headroom_percent, 35);
        assert_eq!(load(dir.path()).call_headroom_percent, None);
        save(
            dir.path(),
            Saved {
                headroom_percent: 20,
                call_headroom_percent: Some(0),
                base: HeadroomBase::Pool,
                ..Saved::default()
            },
        )
        .unwrap();
        assert_eq!(load(dir.path()).call_headroom_percent, Some(0));
        std::fs::write(dir.path().join(FILE), r#"{"headroom_percent":99}"#).unwrap();
        assert_eq!(load(dir.path()).headroom_percent, MAX_HEADROOM);
        std::fs::write(dir.path().join(FILE), "garbage").unwrap();
        assert_eq!(load(dir.path()).headroom_percent, 0);
    }

    #[test]
    fn the_base_survives_a_restart_and_defaults_to_the_pool() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE), r#"{"headroom_percent":30}"#).unwrap();
        assert_eq!(load(dir.path()).base, HeadroomBase::Pool);
        save(
            dir.path(),
            Saved {
                headroom_percent: 45,
                call_headroom_percent: None,
                base: HeadroomBase::Machine,
                ..Saved::default()
            },
        )
        .unwrap();
        let s = load(dir.path());
        assert_eq!((s.headroom_percent, s.base), (45, HeadroomBase::Machine));
        let r: Request = serde_json::from_str(r#"{"headroom_base":"machine"}"#).unwrap();
        assert_eq!(r.headroom_base, Some(HeadroomBase::Machine));
        assert!(serde_json::from_str::<Request>(r#"{"headroom_base":"host"}"#).is_err());
    }

    #[test]
    fn the_run_limit_is_kept_beside_the_headroom_and_an_older_file_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        std::fs::write(&file, r#"{"headroom_percent":30,"base":"machine"}"#).unwrap();
        let old = load(dir.path());
        assert_eq!((old.run_limit_s, old.run_limit_max_s), (None, None));
        assert_eq!(
            (old.headroom_percent, old.base),
            (30, HeadroomBase::Machine)
        );
        save(
            dir.path(),
            Saved {
                run_limit_s: Some(600),
                run_limit_max_s: Some(7200),
                ..old
            },
        )
        .unwrap();
        let s = load(dir.path());
        assert_eq!((s.run_limit_s, s.run_limit_max_s), (Some(600), Some(7200)));
        assert_eq!((s.headroom_percent, s.base), (30, HeadroomBase::Machine));
        save(
            dir.path(),
            Saved {
                run_limit_s: None,
                ..s
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains("run_limit_s"), "{text}");
        assert!(text.contains(r#""run_limit_max_s":7200"#), "{text}");
        std::fs::write(
            &file,
            r#"{"headroom_percent":0,"run_limit_s":0,"run_limit_max_s":0}"#,
        )
        .unwrap();
        let zero = load(dir.path());
        assert_eq!(
            (zero.run_limit_s, zero.run_limit_max_s),
            (None, None),
            "a 0 written by hand is no limit, not a limit of 0 s"
        );
    }

    #[test]
    fn the_bound_per_job_is_kept_beside_the_headroom_and_absent_when_off() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        let before = r#"{"headroom_percent":30,"base":"machine","run_limit_s":600}"#;
        std::fs::write(&file, before).unwrap();
        let old = load(dir.path());
        assert_eq!(old.job_parallel, None, "a file from before the setting");
        save(dir.path(), old).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            before,
            "off: the file is what a daemon without the setting writes"
        );
        save(
            dir.path(),
            Saved {
                job_parallel: Some(4),
                ..old
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains(r#""job_parallel":4"#), "{text}");
        let s = load(dir.path());
        assert_eq!(s.job_parallel, Some(4));
        assert_eq!(
            (s.headroom_percent, s.base, s.run_limit_s),
            (30, HeadroomBase::Machine, Some(600))
        );
        save(
            dir.path(),
            Saved {
                job_parallel: None,
                ..s
            },
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        std::fs::write(&file, r#"{"headroom_percent":0,"job_parallel":0}"#).unwrap();
        assert_eq!(
            load(dir.path()).job_parallel,
            None,
            "a 0 written by hand is no limit, not a bound of 0"
        );
    }

    #[test]
    fn the_eviction_mark_is_kept_beside_the_headroom_and_absent_when_unset() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        let before = r#"{"headroom_percent":30,"base":"machine","run_limit_s":600}"#;
        std::fs::write(&file, before).unwrap();
        let old = load(dir.path());
        assert_eq!(old.evict_below_gb, None, "a file from before the setting");
        save(dir.path(), old).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        for gb in [100.0, 0.0] {
            save(
                dir.path(),
                Saved {
                    evict_below_gb: Some(gb),
                    ..old
                },
            )
            .unwrap();
            let s = load(dir.path());
            assert_eq!(s.evict_below_gb, Some(gb), "0 is kept: eviction off");
            assert_eq!((s.headroom_percent, s.run_limit_s), (30, Some(600)));
        }
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.ends_with(r#","evict_below_gb":0.0}"#), "{text}");
        save(
            dir.path(),
            Saved {
                evict_below_gb: None,
                ..old
            },
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        for bad in ["-5", "1e9"] {
            std::fs::write(
                &file,
                format!(r#"{{"headroom_percent":0,"evict_below_gb":{bad}}}"#),
            )
            .unwrap();
            assert_eq!(load(dir.path()).evict_below_gb, None, "{bad} is dropped");
        }
    }

    /// `slot min-free-disk` keeps both disk floors beside the headroom: a
    /// file from before has none, a saved floor is read back by the daemon
    /// that starts next, an unset one is absent, and a bad value written by
    /// hand is dropped.
    #[test]
    fn the_disk_floors_are_kept_beside_the_headroom_and_bad_ones_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        let before = r#"{"headroom_percent":30,"base":"machine","run_limit_s":600}"#;
        std::fs::write(&file, before).unwrap();
        let old = load(dir.path());
        assert_eq!(
            (old.min_free_disk_gb, old.min_free_disk_light_gb),
            (None, None),
            "a file from before the setting"
        );
        save(dir.path(), old).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        for (build, light) in [
            (Some(10.0), Some(2.5)),
            (Some(0.0), None),
            (None, Some(0.0)),
        ] {
            save(
                dir.path(),
                Saved {
                    min_free_disk_gb: build,
                    min_free_disk_light_gb: light,
                    ..old
                },
            )
            .unwrap();
            let s = load(dir.path());
            assert_eq!(
                (s.min_free_disk_gb, s.min_free_disk_light_gb),
                (build, light)
            );
            assert_eq!((s.headroom_percent, s.run_limit_s), (30, Some(600)));
        }
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            text.ends_with(r#","min_free_disk_light_gb":0.0}"#)
                && !text.contains(r#""min_free_disk_gb""#),
            "{text}"
        );
        save(dir.path(), old).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        for bad in ["-5", "1e9", "\"9\""] {
            std::fs::write(
                &file,
                format!(
                    r#"{{"headroom_percent":30,"min_free_disk_gb":{bad},"min_free_disk_light_gb":{bad}}}"#
                ),
            )
            .unwrap();
            let s = load(dir.path());
            if bad.starts_with('"') {
                assert_eq!(s, Saved::default(), "a file that does not parse");
                continue;
            }
            assert_eq!(
                (
                    s.min_free_disk_gb,
                    s.min_free_disk_light_gb,
                    s.headroom_percent
                ),
                (None, None, 30),
                "{bad} is dropped, the rest kept"
            );
        }
    }

    #[test]
    fn the_idle_keep_is_kept_and_absent_when_unset() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        let before = r#"{"headroom_percent":30,"base":"pool","evict_below_gb":100.0}"#;
        std::fs::write(&file, before).unwrap();
        let old = load(dir.path());
        assert_eq!(old.evict_idle_s, None, "a file from before the setting");
        save(
            dir.path(),
            Saved {
                evict_idle_s: Some(1800),
                ..old
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.ends_with(r#","evict_idle_s":1800}"#), "{text}");
        let s = load(dir.path());
        assert_eq!(
            (s.evict_idle_s, s.evict_below_gb),
            (Some(1800), Some(100.0))
        );
        save(
            dir.path(),
            Saved {
                evict_idle_s: None,
                ..s
            },
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        for bad in ["0", "299", "604801"] {
            std::fs::write(&file, format!(r#"{{"evict_idle_s":{bad}}}"#)).unwrap();
            assert_eq!(load(dir.path()).evict_idle_s, None, "{bad} is dropped");
        }
    }

    #[test]
    fn only_the_daemons_own_page_may_change_settings() {
        assert!(origin_allowed(None, 7411));
        assert!(origin_allowed(Some("http://127.0.0.1:7411"), 7411));
        assert!(origin_allowed(Some("http://localhost:7411"), 7411));
        assert!(!origin_allowed(Some("http://127.0.0.1:8080"), 7411));
        assert!(!origin_allowed(Some("https://example.com"), 7411));
        assert!(!origin_allowed(Some("null"), 7411));
    }

    #[test]
    fn the_cpu_limit_is_kept_beside_the_headroom_and_absent_when_off() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        let before =
            r#"{"headroom_percent":30,"base":"machine","run_limit_s":600,"job_parallel":4}"#;
        std::fs::write(&file, before).unwrap();
        let old = load(dir.path());
        assert_eq!(
            (old.cpu_busy_max, old.cpu_busy_floor),
            (None, None),
            "a file from before the setting"
        );
        save(dir.path(), old).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            before,
            "off: the file is what a daemon without the setting writes"
        );
        save(
            dir.path(),
            Saved {
                cpu_busy_max: Some(17.0),
                cpu_busy_floor: Some(6),
                ..old
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            text.ends_with(r#","cpu_busy_max":17.0,"cpu_busy_floor":6}"#),
            "{text}"
        );
        let s = load(dir.path());
        assert_eq!((s.cpu_busy_max, s.cpu_busy_floor), (Some(17.0), Some(6)));
        assert_eq!(
            (s.headroom_percent, s.base, s.run_limit_s, s.job_parallel),
            (30, HeadroomBase::Machine, Some(600), Some(4))
        );
        save(
            dir.path(),
            Saved {
                cpu_busy_floor: None,
                ..s
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.ends_with(r#","cpu_busy_max":17.0}"#), "{text}");
        save(
            dir.path(),
            Saved {
                cpu_busy_max: None,
                cpu_busy_floor: None,
                ..s
            },
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        std::fs::write(
            &file,
            r#"{"headroom_percent":0,"cpu_busy_max":0.5,"cpu_busy_floor":3}"#,
        )
        .unwrap();
        let s = load(dir.path());
        assert_eq!(
            (s.cpu_busy_max, s.cpu_busy_floor),
            (None, None),
            "a mark under 1 written by hand is no limit, and no floor stays without a mark"
        );
        std::fs::write(
            &file,
            r#"{"headroom_percent":0,"cpu_busy_max":8,"cpu_busy_floor":0}"#,
        )
        .unwrap();
        let s = load(dir.path());
        assert_eq!((s.cpu_busy_max, s.cpu_busy_floor), (Some(8.0), None));
    }

    #[test]
    fn the_cpu_pressure_mark_is_kept_beside_the_cpu_limit_and_absent_when_off() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        let before =
            r#"{"headroom_percent":30,"base":"machine","cpu_busy_max":17.0,"cpu_busy_floor":6}"#;
        std::fs::write(&file, before).unwrap();
        let old = load(dir.path());
        assert_eq!(old.cpu_pressure_max, None, "a file from before the setting");
        save(dir.path(), old).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            before,
            "off: the file is what a daemon without the setting writes"
        );
        save(
            dir.path(),
            Saved {
                cpu_pressure_max: Some(80.0),
                ..old
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            text.ends_with(r#","cpu_busy_max":17.0,"cpu_busy_floor":6,"cpu_pressure_max":80.0}"#),
            "{text}"
        );
        let s = load(dir.path());
        assert_eq!(
            (s.cpu_busy_max, s.cpu_busy_floor, s.cpu_pressure_max),
            (Some(17.0), Some(6), Some(80.0))
        );
        save(
            dir.path(),
            Saved {
                cpu_pressure_max: None,
                ..s
            },
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        std::fs::write(&file, r#"{"headroom_percent":0,"cpu_pressure_max":80}"#).unwrap();
        assert_eq!(
            load(dir.path()).cpu_pressure_max,
            None,
            "no pressure mark stays without a CPU mark"
        );
        std::fs::write(
            &file,
            r#"{"headroom_percent":0,"cpu_busy_max":8,"cpu_pressure_max":0}"#,
        )
        .unwrap();
        assert_eq!(
            load(dir.path()).cpu_pressure_max,
            None,
            "a mark of 0 written by hand is no mark"
        );
    }

    #[test]
    fn the_admission_is_kept_beside_the_headroom_and_absent_while_by_slots() {
        use crate::shares::Mode;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        let before = r#"{"headroom_percent":10,"base":"pool","run_limit_s":600,"job_parallel":4}"#;
        std::fs::write(&file, before).unwrap();
        let old = load(dir.path());
        assert_eq!(old.shares(), crate::shares::Settings::default());
        save(dir.path(), old).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            before,
            "slots: the file is what a daemon without shares writes"
        );
        save(
            dir.path(),
            Saved {
                admission: Mode::Shares,
                share_floor: Some(2),
                share_max: Some(30),
                share_pressure_max: Some(45.0),
                ..old
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            text.ends_with(
                r#","admission":"shares","share_floor":2,"share_max":30,"share_pressure_max":45.0}"#
            ),
            "{text}"
        );
        let s = load(dir.path()).shares();
        assert_eq!(
            (s.mode, s.floor(), s.max(), s.pressure_max()),
            (Mode::Shares, 2, 30, 45.0)
        );
        std::fs::write(
            &file,
            r#"{"headroom_percent":0,"admission":"shares","share_floor":9,"share_max":3}"#,
        )
        .unwrap();
        let s = load(dir.path());
        assert_eq!(
            (s.admission, s.share_floor, s.share_max),
            (Mode::Shares, None, None),
            "a floor over the most written by hand drops both"
        );
    }
}

//! `slot history reset`: drops the peak memory samples that memory
//! admission expects a command's peak from ([`crate::admission::History`]),
//! for one command of a repository or for all of them.
//!
//! A job's expected peak is the 90th percentile of the last 20 runs of the
//! same command in the same repository. A change that makes the command
//! need far less memory leaves that figure high until 20 new runs push the
//! old ones out, and a job expected to need more than is free waits while
//! any other job runs: on a busy daemon the new runs never come. The reset
//! is the way out. The daemon drops the samples of the commands it names
//! and the same runs among their toolchain's samples, so the next estimate
//! is the toolchain's until 3 new runs, and estimates the queued and running
//! jobs of those commands again at once.
//!
//! The reset is a line of the job log, `{"history_reset": {…}}`, written
//! before anything is dropped. The daemon replays the log in order at start
//! and after a reload, so samples recorded before the reset stay dropped and
//! runs after it count. `slot status` shows the resets of the last 24 hours
//! with the client and session that asked. It is a call to the daemon's own
//! web address, or to a node's through its forced command (`history-reset`
//! step), never a field of a job's request: no client lowers the estimate
//! of its own job.

use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::admission::{COMMAND_RUNS, gb};

/// The daemon's route: `POST` a [`Request`], answered with an [`Answer`].
pub const PATH: &str = "/api/history-reset";

/// The forced command's step: `slot history-reset '<request as JSON>'`.
pub const STEP: &str = "history-reset";

/// Resets the daemon keeps for `slot status`.
pub const KEEP: usize = 20;

/// How long `slot status` shows a reset, ms.
pub const SHOWN_MS: i64 = 24 * 60 * 60 * 1000;

/// Bytes a repository name, a client or a session may have.
const MAX_NAME: usize = 255;

/// Bytes the words of a command may have together.
const MAX_ARGV: usize = 8192;

/// What a reset names, as `POST /api/history-reset` and the node's
/// `history-reset` step take it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// The repository, by the name `slot status` shows.
    pub repo: String,
    /// The command, as `slot status` shows it; absent for every command of
    /// the repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    /// Who asks: `host:pid` of the caller's parent, as a job's `client`.
    #[serde(default)]
    pub client: String,
    /// The caller's agent session, as a job's `session`.
    #[serde(default)]
    pub session: String,
}

impl Request {
    /// Why the request is refused; `Ok` when it names a repository and at
    /// most one command, in words a log line and a forced command carry.
    pub fn checked(&self) -> Result<(), String> {
        let name = |what: &str, v: &str| -> Result<(), String> {
            if v.len() > MAX_NAME || v.chars().any(char::is_control) {
                return Err(format!(
                    "slot: the {what} must be at most {MAX_NAME} bytes without control characters"
                ));
            }
            Ok(())
        };
        if self.repo.is_empty() || self.repo.contains('/') {
            return Err(format!(
                "slot: `{}` is not a repository name as `slot status` shows it",
                self.repo
            ));
        }
        name("repository name", &self.repo)?;
        name("client", &self.client)?;
        name("session", &self.session)?;
        if let Some(argv) = &self.argv {
            if argv.is_empty() || argv[0].is_empty() {
                return Err(
                    "slot: the command is empty: name one, or none for every command".into(),
                );
            }
            let len: usize = argv.iter().map(String::len).sum();
            if len > MAX_ARGV || argv.iter().any(|w| w.contains('\0')) {
                return Err(format!(
                    "slot: the command must be at most {MAX_ARGV} bytes without NUL"
                ));
            }
        }
        Ok(())
    }
}

/// One reset, as the job log keeps it and `slot status` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct Reset {
    /// When the daemon took it, Unix ms.
    #[ts(type = "number")]
    pub at_ms: i64,
    /// The repository.
    pub repo: String,
    /// The command; absent for every command of the repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub argv: Option<Vec<String>>,
    /// `host:pid` of the caller's parent.
    #[serde(default)]
    pub client: String,
    /// The caller's agent session.
    #[serde(default)]
    pub session: String,
    /// Peak samples dropped.
    #[serde(default)]
    pub samples: usize,
    /// Commands those samples were kept for.
    #[serde(default)]
    pub commands: usize,
    /// The same runs, dropped from their toolchains' samples.
    #[serde(default)]
    pub toolchain_samples: usize,
}

impl Reset {
    /// The commands it names: `` `task gate` in cir `` or `every command
    /// of cir`.
    pub fn what(&self) -> String {
        match &self.argv {
            Some(a) => format!("`{}` in {}", a.join(" "), self.repo),
            None => format!("every command of {}", self.repo),
        }
    }

    /// Who asked: `client ws:4242, session 9f…`.
    pub fn who(&self) -> String {
        let mut s = if self.client.is_empty() {
            "an unnamed client".to_string()
        } else {
            format!("client {}", self.client)
        };
        if !self.session.is_empty() {
            let _ = write!(s, ", session {}", self.session);
        }
        s
    }

    /// What was dropped: `20 peak samples (20 of them among the
    /// toolchain's)`.
    fn dropped(&self) -> String {
        if self.samples == 0 && self.toolchain_samples == 0 {
            return "no peak samples kept: nothing dropped".into();
        }
        let mut s = format!("{} peak {}", self.samples, plural(self.samples, "sample"));
        if self.argv.is_none() {
            let _ = write!(
                s,
                " of {} {}",
                self.commands,
                plural(self.commands, "command")
            );
        }
        s.push_str(" dropped");
        let _ = write!(
            s,
            ", and {} of their runs among the toolchain's",
            self.toolchain_samples
        );
        s
    }
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        word.to_string()
    } else {
        format!("{word}s")
    }
}

/// The job-log line of a reset. A reader that knows only job lines skips
/// it: it has no field of a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Line {
    /// The reset.
    pub history_reset: Reset,
}

/// A queued or running job of the commands, estimated again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Estimated {
    /// Job id on the daemon.
    pub id: i64,
    /// Whether it still waits to start.
    pub queued: bool,
    /// Its expected peak now, bytes.
    pub expected: u64,
    /// Where that comes from ([`crate::admission::Estimate::source`]).
    pub source: String,
}

/// What the daemon answers a reset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    /// The daemon's host name.
    pub host: String,
    /// The reset as the job log keeps it.
    pub reset: Reset,
    /// The queued and running jobs of the commands, estimated again.
    #[serde(default)]
    pub jobs: Vec<Estimated>,
}

impl Answer {
    /// The answer a node's `history-reset` step printed.
    pub fn read(json: &[u8]) -> Result<Self, String> {
        serde_json::from_slice(json).map_err(|e| e.to_string())
    }

    /// The lines `slot history reset` prints; `node` is the build node the
    /// call went to, as the host configuration names it.
    pub fn render(&self, node: Option<&str>) -> String {
        let on = match node {
            Some(n) if n != self.host => format!("node {n} ({})", self.host),
            Some(n) => format!("node {n}"),
            None => self.host.clone(),
        };
        let r = &self.reset;
        let mut out = format!("{on}: history reset of {}: {}\n", r.what(), r.dropped());
        if r.samples > 0 || r.toolchain_samples > 0 {
            let _ = writeln!(
                out,
                "until {COMMAND_RUNS} new runs its jobs expect the peak of their toolchain"
            );
        }
        for j in &self.jobs {
            let _ = writeln!(
                out,
                "job {} ({}) now expects about {} ({})",
                j.id,
                if j.queued { "queued" } else { "running" },
                gb(j.expected),
                j.source
            );
        }
        out
    }
}

/// The `slot status` lines of the resets `resets` shown at `now_ms`.
pub fn status_lines(resets: &[Reset], now_ms: i64) -> String {
    let mut out = String::new();
    for r in resets.iter().filter(|r| now_ms - r.at_ms < SHOWN_MS) {
        let _ = writeln!(
            out,
            "history reset {} ago: {}, {} (by {})",
            crate::status::secs(now_ms - r.at_ms),
            r.what(),
            r.dropped(),
            r.who()
        );
    }
    out
}

/// The word of the node's `history-reset` step for `req`: the request as
/// JSON in single quotes, each single quote in it written `\u0027`, so the
/// forced command takes it as one word whatever the command's words hold.
pub fn step_word(req: &Request) -> Result<String, String> {
    req.checked()?;
    let json = serde_json::to_string(req).map_err(|e| format!("slot: {e}"))?;
    Ok(format!("'{}'", json.replace('\'', "\\u0027")))
}

/// The request of a `history-reset` step's word, as the forced command
/// split it.
pub fn from_step(word: &str) -> Result<Request, String> {
    let req: Request =
        serde_json::from_str(word).map_err(|e| format!("`slot {STEP}` takes a request: {e}"))?;
    req.checked()?;
    Ok(req)
}

/// The repository a `--repo` value names: a path (one with a `/`, or `.`
/// or `..`) names the repository of the checkout it lies in, by the name a
/// job there gets; any other value is that name.
pub fn repo_of(value: &str) -> Result<String, String> {
    if !(value.contains('/') || value == "." || value == "..") {
        return Ok(value.to_string());
    }
    let path = Path::new(value);
    if !path.is_dir() {
        return Err(format!("slot: {value}: not a directory"));
    }
    match crate::client::git_tree(path) {
        (Some(name), _) => Ok(name),
        (None, _) => Err(format!(
            "slot: {value}: not in a git checkout, so no job there has a repository"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(repo: &str, argv: Option<&[&str]>) -> Request {
        Request {
            repo: repo.into(),
            argv: argv.map(|a| a.iter().map(|w| (*w).to_string()).collect()),
            client: "ws:42".into(),
            session: "s-1".into(),
        }
    }

    #[test]
    fn a_request_names_a_repository_and_at_most_one_command() {
        assert_eq!(req("cir", Some(&["task", "gate"])).checked(), Ok(()));
        assert_eq!(req("cir", None).checked(), Ok(()));
        for bad in [
            req("", None),
            req("a/b", None),
            req("c\nir", None),
            req("cir", Some(&[])),
            req("cir", Some(&["", "x"])),
            req("cir", Some(&["sh", "a\0b"])),
            Request {
                client: "x".repeat(MAX_NAME + 1),
                ..req("cir", None)
            },
        ] {
            assert!(bad.checked().is_err(), "{bad:?}");
        }
    }

    /// The step's word carries any command through the forced command's
    /// word splitting, quotes and shell characters included, and back.
    #[test]
    fn the_step_word_carries_any_command_to_the_node_and_back() {
        let r = req("cir", Some(&["sh", "-c", "echo 'a b' \"$HOME\" *; x=`y`"]));
        let word = step_word(&r).unwrap();
        let line = format!("slot {STEP} {word}");
        let words = crate::shell::split(&line).unwrap();
        assert_eq!(words.len(), 3, "{words:?}");
        assert_eq!(from_step(&words[2]), Ok(r));
        assert!(from_step("{}").is_err(), "no repository");
        assert!(
            from_step(r#"{"repo":"cir","cancel":1}"#).is_err(),
            "unknown field"
        );
        assert!(step_word(&req("", None)).is_err());
    }

    /// A reset line is no job and no amendment: readers of the job log
    /// that know only those skip it.
    #[test]
    fn a_reset_line_is_read_as_nothing_else() {
        let line = serde_json::to_string(&Line {
            history_reset: Reset {
                at_ms: 1,
                repo: "cir".into(),
                argv: Some(vec!["task".into(), "gate".into()]),
                client: String::new(),
                session: String::new(),
                samples: 20,
                commands: 1,
                toolchain_samples: 20,
            },
        })
        .unwrap();
        assert!(serde_json::from_str::<crate::types::Job>(&line).is_err());
        assert!(serde_json::from_str::<crate::phases::Amended>(&line).is_err());
        assert!(serde_json::from_str::<Line>(&line).is_ok());
    }

    #[test]
    fn the_answer_and_the_status_lines_name_what_who_and_when() {
        let reset = Reset {
            at_ms: 1_000,
            repo: "cir".into(),
            argv: Some(vec!["task".into(), "gate".into()]),
            client: "ws:42".into(),
            session: "s-1".into(),
            samples: 20,
            commands: 1,
            toolchain_samples: 31,
        };
        let a = Answer {
            host: "b1d".into(),
            reset: reset.clone(),
            jobs: vec![Estimated {
                id: 7,
                queued: true,
                expected: 3_500_000_000,
                source: "p90 of 169 runs of toolchain other".into(),
            }],
        };
        assert_eq!(
            a.render(Some("build-1d")),
            "node build-1d (b1d): history reset of `task gate` in cir: 20 peak samples dropped, \
             and 31 of their runs among the toolchain's\n\
             until 3 new runs its jobs expect the peak of their toolchain\n\
             job 7 (queued) now expects about 3.5 GB (p90 of 169 runs of toolchain other)\n"
        );
        let whole = Reset {
            argv: None,
            samples: 0,
            commands: 0,
            toolchain_samples: 0,
            client: String::new(),
            session: String::new(),
            ..reset.clone()
        };
        assert_eq!(
            Answer {
                host: "ws".into(),
                reset: whole.clone(),
                jobs: Vec::new()
            }
            .render(None),
            "ws: history reset of every command of cir: no peak samples kept: nothing dropped\n"
        );
        assert_eq!(
            status_lines(&[reset, whole.clone()], 61_000),
            "history reset 1m00s ago: `task gate` in cir, 20 peak samples dropped, \
             and 31 of their runs among the toolchain's (by client ws:42, session s-1)\n\
             history reset 1m00s ago: every command of cir, no peak samples kept: \
             nothing dropped (by an unnamed client)\n"
        );
        assert_eq!(
            status_lines(&[Reset { at_ms: 0, ..whole }], SHOWN_MS),
            "",
            "a day later"
        );
    }

    #[test]
    fn a_repository_is_a_name_or_the_checkout_of_a_path() {
        assert_eq!(repo_of("cir"), Ok("cir".into()));
        let d = tempfile::tempdir().unwrap();
        let top = d.path().join("cir");
        std::fs::create_dir_all(top.join("sub")).unwrap();
        let git = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(&top)
            .status()
            .unwrap();
        assert!(git.success());
        assert_eq!(repo_of(top.join("sub").to_str().unwrap()), Ok("cir".into()));
        assert!(repo_of(d.path().join("missing").to_str().unwrap()).is_err());
    }
}

//! A job whose caller named its node runs on that node or nowhere.
//!
//! A caller names a node with a `SLOT_NODE` of its own. `slot nodes route`
//! then answers with that node's `SLOT_HOST` and leaves `SLOT_PLACED`
//! empty; a node the route chose carries its name there
//! ([`crate::hostconfig::pinned_node`]). Only the caller's own name counts
//! here: a job the route placed keeps slot's routing.
//!
//! Up to 0.65.1 a client read `SLOT_NODE` for nothing. A job it kept from
//! its build node (a never-sync rule, a root a list refuses, a command
//! `.slot.toml` lists as local), a job a wrapper kept from its route (no
//! `SLOT_HOST` in the client's environment) and a job whose start on the
//! node failed under `SLOT_REMOTE_FALLBACK=local` all ran on this
//! machine's daemon, and no line of the job's output said so. Now the
//! client refuses such a job before it asks a daemon ([`verdict`],
//! [`refusal`], exit [`REFUSED_EXIT`]), and a start that fails on the named
//! node ends the job ([`not_started`]). `--here` is the caller's own word
//! for this machine: it wins over the name, and the job says so
//! ([`here_wins`]).

use crate::hostconfig;
use crate::server::spill;

/// The variable a caller names its node with.
pub const ENV: &str = "SLOT_NODE";

/// The exit of a job that is refused because it does not go to the node
/// its caller named. Nothing ran, as for an option slot refuses; it is not
/// the exit of a failed remote start, on which a daemon queues a job again.
pub const REFUSED_EXIT: i32 = 2;

/// What a client without a build node in its environment says: its
/// caller's wrapper kept the job from the route, or nothing read one.
pub const NO_ROUTE: &str = "SLOT_HOST is not set, so no route to a node was read (`eval \"$(slot \
                            nodes route)\"` reads it)";

/// The node the caller of this process named: its `SLOT_NODE`, unless a
/// route placed the job there (`SLOT_PLACED`).
pub fn of_env() -> Option<String> {
    let var = |k: &str| std::env::var(k).ok();
    hostconfig::pinned_node(var(ENV).as_deref(), var(hostconfig::PLACED_ENV).as_deref())
}

/// What a client knows of a job that does not go to a build node.
#[derive(Debug, Clone, Copy, Default)]
pub struct Kept<'a> {
    /// `--here`.
    pub here: bool,
    /// The reason in the request: a never-sync rule, a root a list refuses,
    /// a root `.slot.toml` names that is not there.
    pub reason: &'a str,
    /// `SLOT_LOCAL_REASON`: the reason of a wrapper that kept the job from
    /// its route.
    pub wrapper: &'a str,
    /// The entry of `.slot.toml` that lists the command as local.
    pub listed: Option<&'a str>,
    /// The devices the job needs.
    pub needs: &'a [String],
}

/// What becomes of a job that does not go to a build node although its
/// caller named one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The caller asked for this machine with `--here`: the job runs here.
    Here,
    /// The job runs nowhere, for this reason.
    Refused(String),
}

/// The verdict on the job of `k`. `--here` wins, as a flag of this client
/// and as the reason a wrapper passes on for the flag it took. Else the
/// reason is the most specific one the client has: the entry that lists
/// the command as local, the request's reason, the wrapper's, that the job
/// needs a device (this machine's daemon places such a job, with or
/// without a build node set), and last the one case left, a client
/// without a build node.
pub fn verdict(k: &Kept) -> Verdict {
    let wrapper = spill::first_line(k.wrapper);
    if k.here || wrapper == spill::HERE {
        return Verdict::Here;
    }
    let reason = spill::first_line(k.reason);
    Verdict::Refused(if let Some(entry) = k.listed {
        format!(
            "{} ({} lists `{entry}` as local)",
            spill::LOCAL_REQUESTED,
            crate::repo_config::FILE
        )
    } else if !reason.is_empty() {
        reason
    } else if !wrapper.is_empty() {
        wrapper
    } else if !k.needs.is_empty() {
        format!(
            "{}: this machine's daemon places a job that needs a device, where the device is",
            crate::devices::reason(k.needs)
        )
    } else {
        NO_ROUTE.into()
    })
}

/// The line, after `slot: `, of a job that does not go to a build node for
/// `why` although its caller named `node`: what it names, why the job does
/// not go, that nothing ran, and the two ways on.
pub fn refusal(node: &str, why: &str) -> String {
    format!(
        "{ENV} names {node}, and this job does not go to a node: {why}; the job did not run. It \
         goes to {node} once that no longer holds; without {ENV} slot routes it itself"
    )
}

/// The line, after `slot: `, of a job that runs here by `--here` although
/// its caller named `node`.
pub fn here_wins(node: &str) -> String {
    format!("--here keeps this job on this machine: {ENV}={node} is not used")
}

/// The line, after `slot: `, of a job whose start on `host` failed with
/// `why` and whose caller named `node`: it runs nowhere else, whatever
/// `SLOT_REMOTE_FALLBACK` says.
pub fn not_started(host: &str, why: &str, node: &str) -> String {
    format!(
        "remote build on {host} did not start ({why}); the job did not run: {ENV} names {node}, \
         so it runs nowhere else ({}=local does not apply). Run it again when {node} takes jobs; \
         without {ENV} slot routes it itself",
        crate::client::FALLBACK_ENV
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(k: &Kept) -> String {
        match verdict(k) {
            Verdict::Refused(why) => why,
            Verdict::Here => panic!("{k:?}: runs here"),
        }
    }

    /// `--here` keeps the job here whatever else holds, as a flag and as
    /// the reason a wrapper passes on for it.
    #[test]
    fn here_wins_over_every_reason() {
        let flag = Kept {
            here: true,
            reason: "never sync: /srv/work/customer-a",
            ..Kept::default()
        };
        assert_eq!(verdict(&flag), Verdict::Here);
        let passed_on = Kept {
            wrapper: spill::HERE,
            reason: "never sync: no allowed remote (/srv/work/notes)",
            ..Kept::default()
        };
        assert_eq!(verdict(&passed_on), Verdict::Here);
    }

    /// Each reason a client has, the most specific first.
    #[test]
    fn a_job_that_stays_is_refused_with_the_most_specific_reason() {
        let gpu = ["gpu".to_string()];
        let all = Kept {
            here: false,
            reason: spill::LOCAL_REQUESTED,
            wrapper: "cache rule",
            listed: Some("task e2e"),
            needs: &gpu,
        };
        assert_eq!(
            refused(&all),
            "local requested (.slot.toml lists `task e2e` as local)"
        );
        let never = Kept {
            reason: "never sync: /srv/work/customer-a\nsecond line",
            listed: None,
            ..all
        };
        assert_eq!(refused(&never), "never sync: /srv/work/customer-a");
        let wrapped = Kept {
            reason: "",
            ..never
        };
        assert_eq!(refused(&wrapped), "cache rule");
        let device = Kept {
            wrapper: "",
            ..wrapped
        };
        assert_eq!(
            refused(&device),
            "needs gpu: this machine's daemon places a job that needs a device, where the device \
             is"
        );
        let bare = Kept {
            needs: &[],
            ..device
        };
        assert_eq!(refused(&bare), NO_ROUTE);
    }

    /// The lines name the node, the reason and what lets the job run.
    #[test]
    fn the_lines_name_the_node_the_reason_and_the_way_on() {
        assert_eq!(
            refusal("build-9", "never sync: no allowed remote (/srv/work/notes)"),
            "SLOT_NODE names build-9, and this job does not go to a node: never sync: no allowed \
             remote (/srv/work/notes); the job did not run. It goes to build-9 once that no \
             longer holds; without SLOT_NODE slot routes it itself"
        );
        assert_eq!(
            here_wins("build-9"),
            "--here keeps this job on this machine: SLOT_NODE=build-9 is not used"
        );
        assert_eq!(
            not_started("build-9.example", "ssh: connect timed out", "build-9"),
            "remote build on build-9.example did not start (ssh: connect timed out); the job did \
             not run: SLOT_NODE names build-9, so it runs nowhere else \
             (SLOT_REMOTE_FALLBACK=local does not apply). Run it again when build-9 takes jobs; \
             without SLOT_NODE slot routes it itself"
        );
    }
}

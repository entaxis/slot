//! Where a job of a repository goes among the build nodes that take it.
//!
//! A repository is routed to one or more nodes of `cluster.toml` (the
//! entries whose `repositories` list it, else `default_node`); the default
//! node and every node without `spill = false` take its jobs too when no
//! routed node has room ([`crate::hostconfig::candidates`]). The daemon
//! feeds this module each candidate as the node's last answer shows it.
//!
//! - A job's tree (its repository and working tree) builds into a target
//!   directory of its own on each node, so the node that ran the tree's
//!   newest job holds its warm build ([`Affinity`]). A new job goes there
//!   while that node has room. Without room it still waits there unless
//!   its expected wait there is longer than what a cold build costs over a
//!   warm one ([`Affinity::extra_ms`]); then it goes where the rules below
//!   send it.
//! - Else a new job goes to the routed node with room that has the most
//!   free share (free slots over slots); with none, to the overflow node
//!   with room that has the most; with none either, to the open routed
//!   node with the most free share counting its queue, where it waits.
//! - A job queued on a node moves only while that node has no room, and
//!   only to a node with room it has not waited on: a job moves at most
//!   once per node, so two nodes never hand it back and forth. It never
//!   moves once it started. Queued on its tree's node, it moves only past
//!   the same threshold as a new job; queued elsewhere, it goes to its
//!   tree's node first when that one has room.

use std::cmp::Ordering;

use crate::types::{Checkout, Job, JobState};

/// The extra time of a cold build when the history shows none, ms: longer
/// than the cold library builds measured on the nodes (137 to 251 s), so a
/// job without history stays with its warm build rather than leave it.
pub const DEFAULT_EXTRA_MS: u64 = 300_000;

/// The run time of one job on a node whose history shows none, ms: what
/// one of its slots takes to free.
pub const DEFAULT_RUN_MS: u64 = 60_000;

/// One candidate node, as its last answer shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Seat {
    /// Node name.
    pub name: String,
    /// The repository is routed to it; else it takes the repository's
    /// jobs only when no routed node has room.
    pub routed: bool,
    /// It takes jobs now: Ready, before its deadline, not held.
    pub open: bool,
    /// Jobs it may still take: free slots less the jobs handed to it that
    /// its answer does not show yet; none while it has a queue.
    pub room: usize,
    /// Its slots in circulation.
    pub slots: u32,
    /// Its slots in use plus its queued jobs.
    pub load: u32,
    /// Its queued jobs.
    pub queued: u32,
    /// The median run time of the jobs it ran, ms ([`DEFAULT_RUN_MS`]
    /// without any).
    pub run_ms: u64,
}

impl Seat {
    /// Free slots over slots: the share of the node a new job finds free.
    pub fn free_share(&self) -> f64 {
        if self.slots == 0 {
            0.0
        } else {
            self.room as f64 / f64::from(self.slots)
        }
    }

    /// Slots less what runs and waits, over slots: how far a full node is
    /// from taking a job.
    fn queue_share(&self) -> f64 {
        if self.slots == 0 {
            f64::NEG_INFINITY
        } else {
            (f64::from(self.slots) - f64::from(self.load)) / f64::from(self.slots)
        }
    }

    /// How long a job waits here before it starts, ms: none while the node
    /// has room; else each job queued ahead of it, and the job itself,
    /// takes a median run spread over the slots. A job queued here
    /// (`queued_here`) is one of the queued jobs. A job that waited
    /// `waited_ms` already is expected to wait at least as long again.
    pub fn expected_wait_ms(&self, waited_ms: u64, queued_here: bool) -> u64 {
        if self.open && self.room > 0 {
            return 0;
        }
        let ahead = if queued_here {
            u64::from(self.queued.max(1))
        } else {
            u64::from(self.queued) + 1
        };
        let est = ahead.saturating_mul(self.run_ms) / u64::from(self.slots.max(1));
        est.max(waited_ms)
    }
}

/// The node that holds the newest build of a job's tree, and what leaving
/// it costs ([`affinity`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Affinity {
    /// The node of the tree's newest job that started.
    pub node: String,
    /// What a cold build costs over a warm one, ms: the median run of the
    /// tree's cold jobs less the median of its warm ones (the repository's
    /// when the tree has none), else [`DEFAULT_EXTRA_MS`]. A job leaves the
    /// node only when its expected wait there is longer.
    pub extra_ms: u64,
    /// `extra_ms` comes from cold runs in the history, not the default.
    pub measured: bool,
}

/// Why a job goes where [`for_new`] or [`for_queued`] sends it, or why it
/// stays ([`stays`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// A node it is routed to has room.
    Routed,
    /// No routed node has room; this node takes other repositories' jobs.
    Overflow,
    /// No node has room: it waits where the least waits ahead of it.
    Waits,
    /// The node holds the newest build of its tree and has room.
    Warm,
    /// No node has room: it waits on the node of its tree's newest build.
    WaitsWarm,
    /// The node holds the newest build of its tree and has no room; `other`
    /// has, but the expected wait here is not longer than the extra time
    /// of a cold build there.
    Stays {
        /// The node with room it does not go to.
        other: String,
        /// Its expected wait on this node, ms.
        wait_ms: u64,
        /// The extra time of a cold build, ms.
        extra_ms: u64,
    },
    /// The node `from` holds the newest build of its tree, but its
    /// expected wait there is longer than the extra time of a cold build
    /// here.
    Moved {
        /// The node of the tree's newest build.
        from: String,
        /// Its expected wait there, ms.
        wait_ms: u64,
        /// The extra time of a cold build, ms.
        extra_ms: u64,
    },
}

/// Milliseconds as whole seconds, rounded up.
fn secs(ms: u64) -> u64 {
    ms.div_ceil(1000)
}

impl Why {
    /// The words `slot status` and the client print.
    pub fn text(&self) -> String {
        match self {
            Self::Routed => "the most free share of the nodes the repository is routed to".into(),
            Self::Overflow => "no node the repository is routed to has room; this one does".into(),
            Self::Waits => "no node has room; the shortest queue of its nodes".into(),
            Self::Warm => "holds the newest build of its tree".into(),
            Self::WaitsWarm => {
                "no node has room; it waits where the newest build of its tree is".into()
            }
            Self::Stays {
                other,
                wait_ms,
                extra_ms,
            } => format!(
                "holds the newest build of its tree: expected wait {} s here, not more than the {} s a cold build on {other} costs over a warm one",
                secs(*wait_ms),
                secs(*extra_ms)
            ),
            Self::Moved {
                from,
                wait_ms,
                extra_ms,
            } => format!(
                "{from} holds the newest build of its tree, but its expected wait there, {} s, is more than the {} s a cold build here costs over a warm one",
                secs(*wait_ms),
                secs(*extra_ms)
            ),
        }
    }
}

/// The open seat of `seats` with room and the most free share, then the
/// most room, then the first name; `routed` picks the group.
fn best_with_room(seats: &[Seat], routed: bool) -> Option<&Seat> {
    seats
        .iter()
        .filter(|s| s.open && s.room > 0 && s.routed == routed)
        .max_by(|a, b| {
            a.free_share()
                .partial_cmp(&b.free_share())
                .unwrap_or(Ordering::Equal)
                .then(a.room.cmp(&b.room))
                .then(b.name.cmp(&a.name))
        })
}

/// The routed seat with room, else the overflow seat with room.
fn any_with_room(seats: &[Seat]) -> Option<(&Seat, Why)> {
    best_with_room(seats, true)
        .map(|s| (s, Why::Routed))
        .or_else(|| best_with_room(seats, false).map(|s| (s, Why::Overflow)))
}

/// The node a new job goes to, and why; `None` when no candidate is open
/// (the caller then takes the file's route). `aff` is the node of its
/// tree's newest build, when the history shows one.
pub fn for_new<'a>(seats: &'a [Seat], aff: Option<&Affinity>) -> Option<(&'a Seat, Why)> {
    let home = aff.and_then(|a| seats.iter().find(|s| s.name == a.node && s.open));
    if let (Some(home), Some(a)) = (home, aff) {
        if home.room > 0 {
            return Some((home, Why::Warm));
        }
        let Some((other, _)) = any_with_room(seats) else {
            return Some((home, Why::WaitsWarm));
        };
        let wait_ms = home.expected_wait_ms(0, false);
        return Some(if wait_ms > a.extra_ms {
            (
                other,
                Why::Moved {
                    from: home.name.clone(),
                    wait_ms,
                    extra_ms: a.extra_ms,
                },
            )
        } else {
            (
                home,
                Why::Stays {
                    other: other.name.clone(),
                    wait_ms,
                    extra_ms: a.extra_ms,
                },
            )
        });
    }
    if let Some(p) = any_with_room(seats) {
        return Some(p);
    }
    seats
        .iter()
        .filter(|s| s.open && s.routed)
        .max_by(|a, b| {
            a.queue_share()
                .partial_cmp(&b.queue_share())
                .unwrap_or(Ordering::Equal)
                .then(b.name.cmp(&a.name))
        })
        .map(|s| (s, Why::Waits))
}

/// What becomes of a job queued on `from` now.
enum Queued {
    /// It moves to the seat at this index.
    Move(usize, Why),
    /// It stays, though another node has room: it waits on its tree's node.
    Stay(Why),
    /// It stays: its node has room, or no node it has not waited on has.
    None,
}

fn queued(
    seats: &[Seat],
    from: &str,
    tried: &[String],
    aff: Option<&Affinity>,
    waited_ms: u64,
) -> Queued {
    if seats.iter().any(|s| s.name == from && s.open && s.room > 0) {
        return Queued::None;
    }
    let at = |name: &str| seats.iter().position(|s| s.name == name);
    let others: Vec<Seat> = seats
        .iter()
        .filter(|s| s.name != from && !tried.contains(&s.name))
        .cloned()
        .collect();
    if let Some(a) = aff
        && a.node != from
        && let Some(home) = others
            .iter()
            .find(|s| s.name == a.node && s.open && s.room > 0)
        && let Some(i) = at(&home.name)
    {
        return Queued::Move(i, Why::Warm);
    }
    let Some((pick, why)) = any_with_room(&others) else {
        return Queued::None;
    };
    let Some(i) = at(&pick.name) else {
        return Queued::None;
    };
    let home = aff
        .filter(|a| a.node == from)
        .and_then(|a| Some((a, seats.iter().find(|s| s.name == from)?)));
    let Some((a, home)) = home else {
        return Queued::Move(i, why);
    };
    let wait_ms = home.expected_wait_ms(waited_ms, true);
    if wait_ms > a.extra_ms {
        Queued::Move(
            i,
            Why::Moved {
                from: from.to_string(),
                wait_ms,
                extra_ms: a.extra_ms,
            },
        )
    } else {
        Queued::Stay(Why::Stays {
            other: pick.name.clone(),
            wait_ms,
            extra_ms: a.extra_ms,
        })
    }
}

/// The node a job queued on `from` moves to now, and why; `None` while it
/// stays: `from` has room, no node it has not waited on (`tried`) has, or
/// `from` holds its tree's newest build (`aff`) and the job's expected
/// wait there, having waited `waited_ms`, is not past the threshold.
pub fn for_queued<'a>(
    seats: &'a [Seat],
    from: &str,
    tried: &[String],
    aff: Option<&Affinity>,
    waited_ms: u64,
) -> Option<(&'a Seat, Why)> {
    match queued(seats, from, tried, aff, waited_ms) {
        Queued::Move(i, why) => Some((&seats[i], why)),
        Queued::Stay(_) | Queued::None => None,
    }
}

/// Why a job queued on `from` stays there while another node has room:
/// `from` holds its tree's newest build and its wait is short
/// ([`Why::Stays`]). `None` when it moves or no other node has room.
pub fn stays(
    seats: &[Seat],
    from: &str,
    tried: &[String],
    aff: Option<&Affinity>,
    waited_ms: u64,
) -> Option<Why> {
    match queued(seats, from, tried, aff, waited_ms) {
        Queued::Stay(why) => Some(why),
        Queued::Move(..) | Queued::None => None,
    }
}

/// The tree a job builds in, as its record names it: the repository's
/// main working tree, a linked working tree by name, or its directory
/// outside a checkout.
pub fn tree_key(checkout: Option<&Checkout>, cwd: &str) -> String {
    match checkout {
        Some(Checkout::Repository) => "repository".into(),
        Some(Checkout::Worktree { name }) => format!("worktree:{name}"),
        Some(Checkout::Directory) | None => format!("dir:{cwd}"),
    }
}

/// One job a node ran or runs, for [`affinity`] and [`median_run_ms`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// The node, by its name in `cluster.toml`.
    pub node: String,
    /// The repository.
    pub repo: String,
    /// The tree ([`tree_key`]).
    pub tree: String,
    /// When it started, Unix ms.
    pub started_ms: i64,
    /// How long it ran, ms, once it ended with an exit code.
    pub ran_ms: Option<u64>,
    /// What its target directory held when it queued: `Some(true)` a
    /// build of an earlier job, `Some(false)` none or a sibling's seed;
    /// `None` when the node did not say.
    pub warm: Option<bool>,
}

impl Run {
    /// The run of `job`, a record of node `node`; `None` for a job that
    /// did not start.
    pub fn of(job: &Job, node: &str) -> Option<Self> {
        (job.started_ms > 0).then(|| Self {
            node: node.to_string(),
            repo: job.repo.clone(),
            tree: tree_key(job.checkout.as_ref(), &job.cwd),
            started_ms: job.started_ms,
            ran_ms: matches!(job.state, JobState::Ok | JobState::Failed)
                .then(|| u64::try_from(job.ended_ms - job.started_ms).ok())
                .flatten(),
            warm: job
                .seeded_from
                .as_deref()
                .map(|s| s == crate::phases::SEED_KEPT),
        })
    }
}

/// The median of `v`; `None` when it is empty.
fn median(mut v: Vec<u64>) -> Option<u64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    Some(v[v.len() / 2])
}

/// The warm and the cold run times of the runs of `repo`: a run is warm
/// when its node said its target directory held a build, cold when it
/// said it held none; else warm when the tree's run before it ran on the
/// same node, cold when on another. The first run of a tree the node said
/// nothing of is neither. `tree` keeps one tree's runs only.
fn warm_and_cold(runs: &[Run], repo: &str, tree: Option<&str>) -> (Vec<u64>, Vec<u64>) {
    let mut mine: Vec<&Run> = runs
        .iter()
        .filter(|r| r.repo == repo && tree.is_none_or(|t| r.tree == t))
        .collect();
    mine.sort_by_key(|r| (r.tree.clone(), r.started_ms));
    let (mut warm, mut cold) = (Vec::new(), Vec::new());
    for (i, r) in mine.iter().enumerate() {
        let prev = i
            .checked_sub(1)
            .map(|p| mine[p])
            .filter(|p| p.tree == r.tree);
        let is_warm = r.warm.or_else(|| prev.map(|p| p.node == r.node));
        match (is_warm, r.ran_ms) {
            (Some(true), Some(ms)) => warm.push(ms),
            (Some(false), Some(ms)) => cold.push(ms),
            _ => {}
        }
    }
    (warm, cold)
}

/// The node of the newest build of tree `tree` of repository `repo` in
/// `runs`, and what leaving it costs; `None` when no job of the tree
/// started on a node.
pub fn affinity(runs: &[Run], repo: &str, tree: &str) -> Option<Affinity> {
    let newest = runs
        .iter()
        .filter(|r| r.repo == repo && r.tree == tree)
        .max_by_key(|r| r.started_ms)?;
    let (warm, cold) = warm_and_cold(runs, repo, Some(tree));
    let (warm, cold) = if cold.is_empty() {
        let (w, c) = warm_and_cold(runs, repo, None);
        (if warm.is_empty() { w } else { warm }, c)
    } else {
        (warm, cold)
    };
    let (extra_ms, measured) = match median(cold) {
        Some(c) => (c.saturating_sub(median(warm).unwrap_or(0)), true),
        None => (DEFAULT_EXTRA_MS, false),
    };
    Some(Affinity {
        node: newest.node.clone(),
        extra_ms,
        measured,
    })
}

/// The median run time of the jobs node `node` ran to an exit, ms;
/// [`DEFAULT_RUN_MS`] without any.
pub fn median_run_ms(runs: &[Run], node: &str) -> u64 {
    median(
        runs.iter()
            .filter(|r| r.node == node)
            .filter_map(|r| r.ran_ms)
            .collect(),
    )
    .unwrap_or(DEFAULT_RUN_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(name: &str, routed: bool, room: usize, slots: u32, load: u32) -> Seat {
        Seat {
            name: name.into(),
            routed,
            open: true,
            room,
            slots,
            load,
            queued: load.saturating_sub(slots),
            run_ms: DEFAULT_RUN_MS,
        }
    }

    fn name(p: Option<(&Seat, Why)>) -> Option<(&str, Why)> {
        p.map(|(s, w)| (s.name.as_str(), w))
    }

    fn home(node: &str, extra_ms: u64) -> Affinity {
        Affinity {
            node: node.into(),
            extra_ms,
            measured: true,
        }
    }

    /// The issue's case: two nodes that both take repository R, node A
    /// held (a job waits there, so it has no room) and node B idle. A new
    /// job of R goes to B; a job of R queued on A moves to B.
    #[test]
    fn a_new_job_goes_to_the_idle_node_and_a_queued_one_moves_there() {
        let seats = [seat("a", true, 0, 32, 33), seat("b", true, 32, 32, 0)];
        assert_eq!(name(for_new(&seats, None)), Some(("b", Why::Routed)));
        assert_eq!(
            name(for_queued(&seats, "a", &["a".into()], None, 0)),
            Some(("b", Why::Routed))
        );
    }

    #[test]
    fn of_two_routed_nodes_with_room_the_one_with_the_most_free_share_wins() {
        // 8 of 32 free is a quarter; 6 of 16 is more.
        let seats = [seat("a", true, 8, 32, 24), seat("b", true, 6, 16, 10)];
        assert_eq!(name(for_new(&seats, None)), Some(("b", Why::Routed)));
        let even = [seat("b", true, 4, 16, 12), seat("a", true, 4, 16, 12)];
        assert_eq!(
            name(for_new(&even, None)),
            Some(("a", Why::Routed)),
            "ties by name"
        );
    }

    #[test]
    fn a_routed_node_with_room_comes_before_an_overflow_node_with_more() {
        let seats = [
            seat("dev", true, 1, 32, 31),
            seat("default", false, 32, 32, 0),
        ];
        assert_eq!(name(for_new(&seats, None)), Some(("dev", Why::Routed)));
        let full = [
            seat("dev", true, 0, 32, 32),
            seat("default", false, 30, 32, 2),
        ];
        assert_eq!(name(for_new(&full, None)), Some(("default", Why::Overflow)));
        assert_eq!(
            name(for_queued(&full, "dev", &["dev".into()], None, 0)),
            Some(("default", Why::Overflow))
        );
    }

    #[test]
    fn with_no_room_anywhere_a_new_job_waits_on_the_routed_node_with_the_shortest_queue() {
        let seats = [
            seat("a", true, 0, 32, 40),
            seat("b", true, 0, 32, 34),
            seat("c", false, 0, 64, 0),
        ];
        assert_eq!(name(for_new(&seats, None)), Some(("b", Why::Waits)));
        let mut shut = seats.clone();
        for s in &mut shut {
            s.open = false;
        }
        assert_eq!(
            name(for_new(&shut, None)),
            None,
            "no open node: the file decides"
        );
        assert_eq!(
            name(for_new(&shut, Some(&home("a", 1)))),
            None,
            "nor its tree's node, closed"
        );
    }

    #[test]
    fn a_queued_job_stays_while_its_node_has_room_or_no_other_has() {
        let roomy = [seat("a", true, 2, 32, 30), seat("b", true, 32, 32, 0)];
        assert_eq!(name(for_queued(&roomy, "a", &[], None, 0)), None);
        let full = [seat("a", true, 0, 32, 33), seat("b", true, 0, 32, 32)];
        assert_eq!(name(for_queued(&full, "a", &[], None, 0)), None);
        let mut closed = [seat("a", true, 0, 32, 33), seat("b", true, 32, 32, 0)];
        closed[1].open = false;
        assert_eq!(name(for_queued(&closed, "a", &[], None, 0)), None);
    }

    /// A job moves at most once per node: once it waited on B, B is not a
    /// target again, whatever room it shows, so two nodes held at their
    /// mark with an empty queue never hand it back and forth.
    #[test]
    fn a_job_never_moves_back_to_a_node_it_waited_on() {
        let seats = [seat("a", true, 32, 32, 0), seat("b", true, 0, 32, 1)];
        let tried = ["a".to_string(), "b".to_string()];
        assert_eq!(name(for_queued(&seats, "b", &tried, None, 0)), None);
        assert_eq!(
            name(for_queued(&seats, "b", &tried, Some(&home("a", 1)), 0)),
            None,
            "not even to its tree's node"
        );
    }

    #[test]
    fn free_share_is_room_over_slots() {
        assert!((seat("a", true, 8, 32, 0).free_share() - 0.25).abs() < 1e-9);
        assert!(seat("a", true, 8, 0, 0).free_share().abs() < 1e-9);
    }

    /// A tree whose newest build is on A: a new job goes to A while A has
    /// room, also when B has more free share; while A is full it waits on
    /// A as long as its expected wait there is not more than the extra
    /// time of a cold build on B, and goes to B only past that.
    #[test]
    fn a_tree_with_a_warm_build_on_a_stays_on_a_until_its_wait_passes_the_threshold() {
        let extra = 200_000;
        let aff = home("a", extra);
        let roomy = [seat("a", true, 1, 32, 31), seat("b", true, 32, 32, 0)];
        assert_eq!(name(for_new(&roomy, Some(&aff))), Some(("a", Why::Warm)));
        assert_eq!(
            name(for_new(&roomy, None)),
            Some(("b", Why::Routed)),
            "without the history, the most free share"
        );

        // A is full with 31 queued: (31 + 1) runs of 200 s over 32 slots
        // is 200 s, not more than the threshold.
        let mut full = [seat("a", true, 0, 32, 63), seat("b", true, 32, 32, 0)];
        full[0].run_ms = 200_000;
        assert_eq!(full[0].expected_wait_ms(0, false), 200_000);
        assert_eq!(
            name(for_new(&full, Some(&aff))),
            Some((
                "a",
                Why::Stays {
                    other: "b".into(),
                    wait_ms: 200_000,
                    extra_ms: extra
                }
            ))
        );
        // One more queued: 206.25 s, past it.
        full[0].load += 1;
        full[0].queued += 1;
        assert_eq!(
            name(for_new(&full, Some(&aff))),
            Some((
                "b",
                Why::Moved {
                    from: "a".into(),
                    wait_ms: 206_250,
                    extra_ms: extra
                }
            ))
        );
        // No node has room: it waits on A.
        full[1].room = 0;
        assert_eq!(
            name(for_new(&full, Some(&aff))),
            Some(("a", Why::WaitsWarm))
        );
    }

    /// A job queued on its tree's node A, which has no room, stays there
    /// while B has room until its wait passes the threshold: by A's queue,
    /// or by the time it already waited.
    #[test]
    fn a_job_queued_on_its_trees_node_moves_only_past_the_threshold() {
        let aff = home("a", 120_000);
        let tried = ["a".to_string()];
        let mut seats = [seat("a", true, 0, 4, 6), seat("b", true, 4, 4, 0)];
        seats[0].run_ms = 100_000;
        // Two queued, itself one: 2 × 100 s over 4 slots is 50 s.
        assert_eq!(seats[0].expected_wait_ms(0, true), 50_000);
        assert_eq!(name(for_queued(&seats, "a", &tried, Some(&aff), 0)), None);
        assert_eq!(
            stays(&seats, "a", &tried, Some(&aff), 0),
            Some(Why::Stays {
                other: "b".into(),
                wait_ms: 50_000,
                extra_ms: 120_000
            })
        );
        assert!(
            stays(&seats, "a", &tried, Some(&aff), 0)
                .unwrap()
                .text()
                .contains("newest build")
        );
        // It waited 2 minutes: past the threshold, it moves.
        assert_eq!(
            name(for_queued(&seats, "a", &tried, Some(&aff), 120_001)),
            Some((
                "b",
                Why::Moved {
                    from: "a".into(),
                    wait_ms: 120_001,
                    extra_ms: 120_000
                }
            ))
        );
        assert_eq!(stays(&seats, "a", &tried, Some(&aff), 120_001), None);
        // Without the history it moves at once, as before.
        assert_eq!(
            name(for_queued(&seats, "a", &tried, None, 0)),
            Some(("b", Why::Routed))
        );
    }

    /// A job that waits on B while its tree's node A has room goes to A,
    /// not to a third node with more free share.
    #[test]
    fn a_job_queued_elsewhere_goes_to_its_trees_node_when_that_has_room() {
        let seats = [
            seat("a", true, 1, 32, 31),
            seat("b", true, 0, 32, 33),
            seat("c", true, 32, 32, 0),
        ];
        assert_eq!(
            name(for_queued(
                &seats,
                "b",
                &["b".into()],
                Some(&home("a", 1)),
                0
            )),
            Some(("a", Why::Warm))
        );
    }

    fn run(node: &str, tree: &str, started_ms: i64, ran_ms: u64, warm: Option<bool>) -> Run {
        Run {
            node: node.into(),
            repo: "r".into(),
            tree: tree.into(),
            started_ms,
            ran_ms: Some(ran_ms),
            warm,
        }
    }

    /// The node of the tree's newest job, and the extra time of a cold
    /// build from the tree's runs: by what the node said of its target
    /// directory, else by the node of the run before.
    #[test]
    fn the_affinity_of_a_tree_is_its_newest_node_and_its_cold_runs_cost() {
        let runs = [
            run("a", "t", 1, 240_000, None),
            run("a", "t", 2, 1_000, None),
            run("b", "t", 3, 200_000, None),
            run("b", "t", 4, 3_000, None),
            run("a", "t", 5, 250_000, Some(false)),
            run("a", "u", 9, 5_000, None),
        ];
        // Warm: 1 s and 3 s; cold: 200 s and 250 s. Medians 3 s and 250 s.
        assert_eq!(
            affinity(&runs, "r", "t"),
            Some(Affinity {
                node: "a".into(),
                extra_ms: 247_000,
                measured: true
            })
        );
        // Tree u has one run and no cold one: the repository's.
        assert_eq!(
            affinity(&runs, "r", "u"),
            Some(Affinity {
                node: "a".into(),
                extra_ms: 247_000,
                measured: true
            })
        );
        assert_eq!(affinity(&runs, "r", "none"), None);
        assert_eq!(
            affinity(&runs[..1], "r", "t"),
            Some(Affinity {
                node: "a".into(),
                extra_ms: DEFAULT_EXTRA_MS,
                measured: false
            }),
            "no cold run: the default"
        );
        assert_eq!(median_run_ms(&runs, "b"), 200_000);
        assert_eq!(median_run_ms(&runs, "c"), DEFAULT_RUN_MS);
    }

    #[test]
    fn a_tree_is_named_by_its_checkout() {
        assert_eq!(tree_key(Some(&Checkout::Repository), "/w/r"), "repository");
        assert_eq!(
            tree_key(Some(&Checkout::Worktree { name: "fix".into() }), "/w/x"),
            "worktree:fix"
        );
        assert_eq!(tree_key(None, "/w/d"), "dir:/w/d");
        assert_eq!(tree_key(Some(&Checkout::Directory), "/w/d"), "dir:/w/d");
    }
}

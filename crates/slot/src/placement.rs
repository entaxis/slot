//! Where a job of a repository goes among the build nodes that take it.
//!
//! A repository is routed to one or more nodes of `cluster.toml` (the
//! entries whose `repositories` list it, else `default_node`); the default
//! node and every node without `spill = false` take its jobs too when no
//! routed node has room ([`crate::hostconfig::candidates`]). The daemon
//! feeds this module each candidate as the node's last answer shows it.
//!
//! - A new job goes to the routed node with room that has the most free
//!   share (free slots over slots); with none, to the overflow node with
//!   room that has the most; with none either, to the open routed node
//!   with the most free share counting its queue, where it waits.
//! - A job queued on a node moves only while that node has no room, and
//!   only to a node with room it has not waited on: a job moves at most
//!   once per node, so two nodes never hand it back and forth. It never
//!   moves once it started.

use std::cmp::Ordering;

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
}

/// Why a job goes where [`for_new`] or [`for_queued`] sends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// A node it is routed to has room.
    Routed,
    /// No routed node has room; this node takes other repositories' jobs.
    Overflow,
    /// No node has room: it waits where the least waits ahead of it.
    Waits,
}

impl Why {
    /// The words `slot status` and the client print.
    pub fn text(self) -> &'static str {
        match self {
            Self::Routed => "the most free share of the nodes the repository is routed to",
            Self::Overflow => "no node the repository is routed to has room; this one does",
            Self::Waits => "no node has room; the shortest queue of its nodes",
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

/// The node a new job goes to, and why; `None` when no routed node is
/// open (the caller then takes the file's route).
pub fn for_new(seats: &[Seat]) -> Option<(&Seat, Why)> {
    if let Some(s) = best_with_room(seats, true) {
        return Some((s, Why::Routed));
    }
    if let Some(s) = best_with_room(seats, false) {
        return Some((s, Why::Overflow));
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

/// The node a job queued on `from` moves to now, and why; `None` while it
/// stays: `from` has room, or no node it has not waited on (`tried`) has.
pub fn for_queued<'a>(seats: &'a [Seat], from: &str, tried: &[String]) -> Option<(&'a Seat, Why)> {
    if seats.iter().any(|s| s.name == from && s.open && s.room > 0) {
        return None;
    }
    let others: Vec<Seat> = seats
        .iter()
        .filter(|s| s.name != from && !tried.contains(&s.name))
        .cloned()
        .collect();
    let (pick, why) = best_with_room(&others, true)
        .map(|s| (s, Why::Routed))
        .or_else(|| best_with_room(&others, false).map(|s| (s, Why::Overflow)))?;
    let at = seats.iter().position(|s| s.name == pick.name)?;
    Some((&seats[at], why))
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
        }
    }

    fn name(p: Option<(&Seat, Why)>) -> Option<(&str, Why)> {
        p.map(|(s, w)| (s.name.as_str(), w))
    }

    /// The issue's case: two nodes that both take repository R, node A
    /// held (a job waits there, so it has no room) and node B idle. A new
    /// job of R goes to B; a job of R queued on A moves to B.
    #[test]
    fn a_new_job_goes_to_the_idle_node_and_a_queued_one_moves_there() {
        let seats = [seat("a", true, 0, 32, 33), seat("b", true, 32, 32, 0)];
        assert_eq!(name(for_new(&seats)), Some(("b", Why::Routed)));
        assert_eq!(
            name(for_queued(&seats, "a", &["a".into()])),
            Some(("b", Why::Routed))
        );
    }

    #[test]
    fn of_two_routed_nodes_with_room_the_one_with_the_most_free_share_wins() {
        // 8 of 32 free is a quarter; 6 of 16 is more.
        let seats = [seat("a", true, 8, 32, 24), seat("b", true, 6, 16, 10)];
        assert_eq!(name(for_new(&seats)), Some(("b", Why::Routed)));
        let even = [seat("b", true, 4, 16, 12), seat("a", true, 4, 16, 12)];
        assert_eq!(
            name(for_new(&even)),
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
        assert_eq!(name(for_new(&seats)), Some(("dev", Why::Routed)));
        let full = [
            seat("dev", true, 0, 32, 32),
            seat("default", false, 30, 32, 2),
        ];
        assert_eq!(name(for_new(&full)), Some(("default", Why::Overflow)));
        assert_eq!(
            name(for_queued(&full, "dev", &["dev".into()])),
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
        assert_eq!(name(for_new(&seats)), Some(("b", Why::Waits)));
        let mut shut = seats.clone();
        for s in &mut shut {
            s.open = false;
        }
        assert_eq!(name(for_new(&shut)), None, "no open node: the file decides");
    }

    #[test]
    fn a_queued_job_stays_while_its_node_has_room_or_no_other_has() {
        let roomy = [seat("a", true, 2, 32, 30), seat("b", true, 32, 32, 0)];
        assert_eq!(name(for_queued(&roomy, "a", &[])), None);
        let full = [seat("a", true, 0, 32, 33), seat("b", true, 0, 32, 32)];
        assert_eq!(name(for_queued(&full, "a", &[])), None);
        let mut closed = [seat("a", true, 0, 32, 33), seat("b", true, 32, 32, 0)];
        closed[1].open = false;
        assert_eq!(name(for_queued(&closed, "a", &[])), None);
    }

    /// A job moves at most once per node: once it waited on B, B is not a
    /// target again, whatever room it shows, so two nodes held at their
    /// mark with an empty queue never hand it back and forth.
    #[test]
    fn a_job_never_moves_back_to_a_node_it_waited_on() {
        let seats = [seat("a", true, 32, 32, 0), seat("b", true, 0, 32, 1)];
        let tried = ["a".to_string(), "b".to_string()];
        assert_eq!(name(for_queued(&seats, "b", &tried)), None);
    }

    #[test]
    fn free_share_is_room_over_slots() {
        assert!((seat("a", true, 8, 32, 0).free_share() - 0.25).abs() < 1e-9);
        assert!(seat("a", true, 8, 0, 0).free_share().abs() < 1e-9);
    }
}

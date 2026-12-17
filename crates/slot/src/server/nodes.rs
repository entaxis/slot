//! Remote nodes of `cluster.toml`: the endpoint polls each every 5 s with
//! the read-only `state` step of `slot shell` and shows the node's row and
//! its jobs beside its own (`GET /api/nodes`, `GET /api/state`, job events).
//!
//! A node is Joining until its first answer, Ready while it answers (Draining
//! while its answer says its daemon drains: it is handed no job), and
//! Gone with reason Lost after three missed polls in a row; an answer
//! after that makes it Ready again. A poll that fails or takes longer than
//! 4 s is a miss; the node keeps the last row it sent. The first miss and
//! the Gone line in the log name how long the poll took, and the Gone line
//! how long the last answer took.
//!
//! The output of a node's job is read the same way, on request: the
//! read-only `output` step of `slot shell`, every 2 s from the next chunk
//! until the job ended ([`relay_output`]).
//!
//! A node's job that an answer shows ended for the first time is appended
//! to `node-jobs.jsonl` beside `jobs.jsonl` ([`Remotes::with_log`]), with
//! `node` set to the node's name and the id the node gave it, so `slot
//! usage` counts the jobs the nodes ran.
//!
//! The jobs shown of a node are its last answer's. When the client here of
//! a job on a node ends before the job (`slot cancel`, a signal, a killed
//! client), the node drops the job once it sees the client's connection
//! close, and the endpoint polls that node at once instead of at the next
//! round ([`Server::client_ended`]): until an answer no longer lists the
//! job, its row says [`crate::track::CLIENT_GONE`]. `slot cancel` of a
//! node's job asks for such a poll too ([`Server::look_on_node`]), so a
//! job its node no longer has leaves the list then.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead as _, Write as _};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use super::priority::Rule;
use super::{Server, now_ms};
use crate::hostconfig::RemoteNode;
use crate::types::{
    Event, GoneReason, Job, JobState, LOCAL_NODE, Node, NodeKind, NodeState, State,
};

/// Interval between two polls of one node.
pub const POLL_EVERY: Duration = Duration::from_secs(5);

/// The longest one poll may take.
pub const POLL_TIMEOUT: Duration = Duration::from_secs(4);

/// Missed polls in a row after which a node is Gone.
const MISSES_GONE: u32 = 3;

/// Finished jobs the `state` step reports, newest.
const DONE_SENT: usize = 30;

/// What the `state` step prints: the node daemon's own row and its jobs,
/// as its web API answers them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Answer {
    /// The slot version of the step: the slot installed at the node's
    /// `slot_path`, not the one its daemon runs (the daemon's own row
    /// names that).
    pub slot_version: String,
    /// The node daemon's clock, Unix milliseconds.
    pub now_ms: i64,
    /// The node daemon's local row of `GET /api/nodes`.
    pub node: Option<serde_json::Value>,
    /// Queued and running jobs.
    pub active: Vec<serde_json::Value>,
    /// Recently finished jobs, oldest first.
    pub done: Vec<serde_json::Value>,
    /// The node daemon's priority rules (`GET /api/priority`); `None`
    /// from a node that does not send them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules: Option<Vec<Rule>>,
}

/// The `state` step on the node: reads the node daemon's web address
/// `http` and prints one JSON object.
pub fn state_step(http: &str) -> Result<String> {
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(&crate::status::get(http, "/api/nodes")?).context("/api/nodes")?;
    let node = rows
        .into_iter()
        .find(|r| r.get("node_id").and_then(|v| v.as_str()) == Some(LOCAL_NODE));
    let mut st: serde_json::Value =
        serde_json::from_str(&crate::status::get(http, "/api/state")?).context("/api/state")?;
    let take =
        |st: &mut serde_json::Value, k: &str| match st.get_mut(k).map(serde_json::Value::take) {
            Some(serde_json::Value::Array(a)) => a,
            _ => Vec::new(),
        };
    let active = take(&mut st, "active");
    let mut done = take(&mut st, "done");
    done.drain(..done.len().saturating_sub(DONE_SENT));
    let a = Answer {
        slot_version: env!("SLOT_VERSION").to_string(),
        now_ms: st
            .get("now_ms")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0),
        node,
        active,
        done,
        rules: crate::status::priority(http, None).ok().map(|v| v.rules),
    };
    Ok(serde_json::to_string(&a)?)
}

/// One remote node as the endpoint knows it.
#[derive(Debug, Clone)]
pub(super) struct Entry {
    pub(super) conf: RemoteNode,
    pub(super) row: Node,
    misses: u32,
    pub(super) active: Vec<Job>,
    pub(super) done: Vec<Job>,
    /// Whether an answer came since the start.
    seen: bool,
    /// How long the poll of the last answer took.
    last_answer: Option<Duration>,
    /// When the daemon handed the node a local job, Unix ms; see
    /// [`super::spill`].
    pub(super) handed: Vec<i64>,
    /// The node daemon's priority rules at its last answer; `None` before
    /// one, or from a node that does not send them.
    rules: Option<Vec<Rule>>,
    /// The rules sent to it as `<pattern>=<level>`, so a rule the node
    /// does not take is not sent at every poll.
    sent: HashSet<String>,
    /// The ids of its queued or running jobs whose client on this host
    /// ended: each shows [`crate::track::CLIENT_GONE`] until an answer no
    /// longer lists it.
    orphans: HashSet<i64>,
}

impl Entry {
    /// Node `conf` before its first answer.
    fn joining(conf: RemoteNode, cluster: &str) -> Self {
        let mut row = Node {
            state: NodeState::Joining,
            ..Node::default()
        };
        configure(&mut row, &conf, cluster);
        Self {
            conf,
            row,
            misses: 0,
            active: Vec::new(),
            done: Vec::new(),
            seen: false,
            last_answer: None,
            handed: Vec::new(),
            rules: None,
            sent: HashSet::new(),
            orphans: HashSet::new(),
        }
    }

    /// Its queued and running jobs as the endpoint shows them: a job whose
    /// client here ended says so.
    fn shown(&self) -> impl Iterator<Item = Job> + '_ {
        self.active.iter().cloned().map(|mut j| {
            if self.orphans.contains(&j.id) {
                mark_client_gone(&mut j);
            }
            j
        })
    }
}

/// Marks node job `j`, whose client on this host ended, as
/// [`crate::track::CLIENT_GONE`] in its phase.
fn mark_client_gone(j: &mut Job) {
    j.phase = format!(
        "{}: its client on this host ended; {} still lists it",
        crate::track::CLIENT_GONE,
        j.node
    );
}

/// The log of the jobs the nodes ran.
#[derive(Debug, Default)]
struct NodeLog {
    /// `node-jobs.jsonl`; `None` logs nothing.
    path: Option<std::path::PathBuf>,
    /// The file, open to append, once a job was written.
    file: Option<std::fs::File>,
    /// Node, id and start of each job written that its node may list again.
    logged: HashSet<(String, i64, i64)>,
}

/// The remote nodes of the host configuration.
#[derive(Debug, Default)]
pub struct Remotes {
    pub(super) nodes: Mutex<Vec<Entry>>,
    /// The spill settings of the file.
    pub spill: crate::hostconfig::SpillConf,
    /// The file the nodes came from and its modification time when last read.
    file: Mutex<Option<(std::path::PathBuf, Option<std::time::SystemTime>)>>,
    /// Where the jobs the nodes ran are logged.
    log: Mutex<NodeLog>,
    /// The file's `default_node`, for placement ([`super::spill`]).
    pub(super) default_node: Mutex<Option<String>>,
    /// Held while a poll runs: an answer asked for earlier never replaces
    /// one asked for later.
    polling: tokio::sync::Mutex<()>,
    /// Starts the next round of polls at once ([`Server::node_poll`]).
    wake: tokio::sync::Notify,
}

impl Remotes {
    /// The nodes of `cluster.toml` at `path`, each Joining; none for no
    /// path or no file. A file that does not parse is reported and gives
    /// none.
    pub fn load(path: Option<&Path>, cluster: &str) -> Self {
        let reg = match path.map(crate::hostconfig::load_registry) {
            None => crate::hostconfig::Registry::default(),
            Some(Ok(r)) => r,
            Some(Err(e)) => {
                eprintln!("slot: cluster config: {e}");
                crate::hostconfig::Registry::default()
            }
        };
        let mut r = Self::new(reg.nodes, cluster);
        r.spill = reg.spill;
        r.default_node = Mutex::new(reg.default_node);
        r.file = Mutex::new(path.map(|p| (p.to_path_buf(), modified(p))));
        r
    }

    /// The directory of the cluster file, where the hold files of the
    /// nodes lie ([`crate::hostconfig::held`]); `None` without a file.
    pub(super) fn file_dir(&self) -> Option<std::path::PathBuf> {
        let g = self.file.lock().expect("file lock");
        g.as_ref()
            .and_then(|(p, _)| p.parent().map(Path::to_path_buf))
    }

    /// Reads the file again when it changed since the last read: takes each
    /// known node's new terms (ssh line, deadline, price, place, machine
    /// type, spill) into its entry and its row, adds a node new in the file
    /// (Joining) and drops a node taken out of it with its jobs. A file that
    /// does not parse is reported and changes nothing.
    pub fn reread(&self, cluster: &str) {
        let mut file = self.file.lock().expect("file lock");
        let Some((path, seen)) = file.as_mut() else {
            return;
        };
        let now = modified(path);
        if now == *seen {
            return;
        }
        *seen = now;
        let confs = match crate::hostconfig::load_registry(path) {
            Ok(reg) => {
                *self.default_node.lock().expect("default lock") = reg.default_node;
                reg.nodes
            }
            Err(e) => {
                eprintln!("slot: cluster config: {e}");
                return;
            }
        };
        let mut nodes = self.nodes.lock().expect("nodes lock");
        let mut old: Vec<Entry> = std::mem::take(&mut *nodes);
        for c in confs {
            if let Some(i) = old.iter().position(|e| e.conf.name == c.name) {
                let mut e = old.swap_remove(i);
                e.conf = c;
                configure(&mut e.row, &e.conf, cluster);
                nodes.push(e);
            } else {
                eprintln!("slot: node {}: added", c.name);
                nodes.push(Entry::joining(c, cluster));
            }
        }
        for e in old {
            eprintln!("slot: node {}: removed", e.conf.name);
        }
    }

    /// Appends each node job that ended to `path` (`node-jobs.jsonl`) once:
    /// the jobs already in the file are not written again, also after a
    /// restart. A file that cannot be opened is reported, and nothing is
    /// logged.
    #[must_use]
    pub fn with_log(self, path: &Path) -> Self {
        let mut logged = HashSet::new();
        if let Ok(f) = std::fs::File::open(path) {
            for line in std::io::BufReader::new(f).lines().map_while(Result::ok) {
                if let Ok(j) = serde_json::from_str::<Job>(&line) {
                    logged.insert((j.node, j.id, j.started_ms));
                }
            }
        }
        *self.log.lock().expect("log lock") = NodeLog {
            path: Some(path.to_path_buf()),
            file: None,
            logged,
        };
        self
    }

    /// Writes each job of `done` that ended and is not in the log yet, and
    /// keeps the keys of node `name` only for the jobs it still lists. The
    /// file is opened at the first job it gets.
    fn log_ended(&self, name: &str, done: &[Job]) {
        let mut g = self.log.lock().expect("log lock");
        let NodeLog { path, file, logged } = &mut *g;
        let Some(path) = path.as_deref() else {
            return;
        };
        for j in done.iter().filter(|j| j.ended_ms > 0) {
            if !logged.insert((name.to_string(), j.id, j.started_ms)) {
                continue;
            }
            if file.is_none() {
                *file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .inspect_err(|e| eprintln!("slot: {}: {e}", path.display()))
                    .ok();
            }
            if let Some(f) = file.as_mut()
                && let Ok(line) = serde_json::to_string(j)
                && let Err(e) = writeln!(f, "{line}")
            {
                eprintln!("slot: {}: {e}", path.display());
            }
        }
        let listed: HashSet<(i64, i64)> = done.iter().map(|j| (j.id, j.started_ms)).collect();
        logged.retain(|(n, id, start)| n != name || listed.contains(&(*id, *start)));
    }

    /// One poll of every node: rereads the file when it changed, asks each
    /// node at once, and returns the jobs that are new or changed.
    pub async fn poll(&self, cluster: &str, clock: fn() -> i64) -> Vec<Job> {
        self.reread(cluster);
        self.poll_nodes(None, cluster, clock)
            .await
            .into_iter()
            .flat_map(|(_, jobs)| jobs.unwrap_or_default())
            .collect()
    }

    /// Asks node `only`, or every node with `None`, at once: per node its
    /// name and the jobs that are new or changed, `None` for a node that
    /// did not answer. One poll runs at a time.
    async fn poll_nodes(
        &self,
        only: Option<&str>,
        cluster: &str,
        clock: fn() -> i64,
    ) -> Vec<(String, Option<Vec<Job>>)> {
        let _one = self.polling.lock().await;
        let asks: Vec<(String, Vec<String>)> = {
            let g = self.nodes.lock().expect("nodes lock");
            g.iter()
                .filter(|e| only.is_none_or(|n| e.conf.name == n))
                .map(|e| (e.conf.name.clone(), e.conf.state_command()))
                .collect()
        };
        let answers =
            futures_util::future::join_all(asks.into_iter().map(|(name, argv)| async move {
                let t0 = std::time::Instant::now();
                let outcome = ask(&argv, POLL_TIMEOUT).await;
                (name, outcome, t0.elapsed())
            }))
            .await;
        answers
            .into_iter()
            .map(|(name, outcome, took)| {
                let answered = outcome.is_ok();
                let jobs = self.record_timed(&name, outcome, Some(took), clock(), cluster);
                (name, answered.then_some(jobs))
            })
            .collect()
    }

    /// Polls node `name` at once, outside the round: the jobs that are new
    /// or changed. `Err` with why for a node the file does not name or that
    /// did not answer.
    pub async fn poll_one(
        &self,
        name: &str,
        cluster: &str,
        clock: fn() -> i64,
    ) -> Result<Vec<Job>, String> {
        match self.poll_nodes(Some(name), cluster, clock).await.pop() {
            None => Err(format!("no node {name}")),
            Some((_, None)) => Err(format!("node {name} did not answer")),
            Some((_, Some(jobs))) => Ok(jobs),
        }
    }

    /// Whether node `name`'s last answer lists job `id` queued or running;
    /// `None` for a node the file does not name.
    pub fn lists(&self, name: &str, id: i64) -> Option<bool> {
        let g = self.nodes.lock().expect("nodes lock");
        let e = g.iter().find(|e| e.conf.name == name)?;
        Some(
            e.active
                .iter()
                .any(|j| j.id == id && matches!(j.state, JobState::Queued | JobState::Running)),
        )
    }

    /// The client on this host of a job on node `name` in `cwd` running
    /// `argv` ended before the job: each such queued or running job of the
    /// node's last answer shows [`crate::track::CLIENT_GONE`] until an
    /// answer no longer lists it. Returns the rows it marked.
    pub fn client_ended(&self, name: &str, cwd: &str, argv: &[String]) -> Vec<Job> {
        let mut g = self.nodes.lock().expect("nodes lock");
        let Some(e) = g.iter_mut().find(|e| e.conf.name == name) else {
            return Vec::new();
        };
        let ids: Vec<i64> = e
            .active
            .iter()
            .filter(|j| {
                j.cwd == cwd
                    && j.argv == argv
                    && matches!(j.state, JobState::Queued | JobState::Running)
            })
            .map(|j| j.id)
            .collect();
        e.orphans.extend(&ids);
        e.shown().filter(|j| ids.contains(&j.id)).collect()
    }

    /// Starts the next round of polls at once.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// The nodes `confs`, each Joining.
    pub fn new(confs: Vec<RemoteNode>, cluster: &str) -> Self {
        let nodes = confs
            .into_iter()
            .map(|conf| Entry::joining(conf, cluster))
            .collect();
        Self {
            nodes: Mutex::new(nodes),
            spill: crate::hostconfig::SpillConf::default(),
            file: Mutex::new(None),
            log: Mutex::new(NodeLog::default()),
            default_node: Mutex::new(None),
            polling: tokio::sync::Mutex::new(()),
            wake: tokio::sync::Notify::new(),
        }
    }

    /// Whether no node can ever be polled: no node and no file to read
    /// one from.
    fn is_empty(&self) -> bool {
        self.file.lock().expect("file lock").is_none()
            && self.nodes.lock().expect("nodes lock").is_empty()
    }

    /// The `priority-rule` steps that bring each node's rules to `rules`,
    /// the endpoint's: a rule a node's last answer lacks, or holds at
    /// another level, unless it was sent to that node already. A node that
    /// sent no rules (before its first answer, or a node whose slot does
    /// not send them) gets none.
    pub fn rule_pushes(&self, rules: &[Rule]) -> Vec<Vec<String>> {
        let mut g = self.nodes.lock().expect("nodes lock");
        let mut out = Vec::new();
        for e in g.iter_mut() {
            let Some(have) = &e.rules else { continue };
            for r in rules.iter().filter(|r| !have.contains(r)) {
                if !e.sent.insert(format!("{}={}", r.pattern, r.level)) {
                    continue;
                }
                match e.conf.priority_command(&r.pattern, Some(r.level)) {
                    Ok(argv) => out.push(argv),
                    Err(why) => eprintln!("slot: node {}: rule not sent: {why}", e.conf.name),
                }
            }
        }
        out
    }

    /// The `priority-rule` steps that remove the rule for `pattern` from
    /// every node whose last answer has it, and forget that any rule for
    /// it was sent: the endpoint changed or removed it.
    pub fn rule_removed(&self, pattern: &str, removed: bool) -> Vec<Vec<String>> {
        let mut g = self.nodes.lock().expect("nodes lock");
        let mut out = Vec::new();
        for e in g.iter_mut() {
            e.sent
                .retain(|s| s.rsplit_once('=').is_none_or(|(p, _)| p != pattern));
            let has = e
                .rules
                .as_ref()
                .is_some_and(|rs| rs.iter().any(|r| r.pattern == pattern));
            if removed
                && has
                && let Ok(argv) = e.conf.priority_command(pattern, None)
            {
                out.push(argv);
            }
        }
        out
    }

    /// One row per remote node.
    pub fn rows(&self) -> Vec<Node> {
        let g = self.nodes.lock().expect("nodes lock");
        g.iter().map(|e| e.row.clone()).collect()
    }

    /// Adds the remote nodes' jobs to a state snapshot: active jobs of a
    /// node that is not Gone, and finished ones, oldest first.
    pub fn merge_jobs(&self, st: &mut State) {
        let g = self.nodes.lock().expect("nodes lock");
        for e in g.iter() {
            if e.row.state != NodeState::Gone {
                st.active.extend(e.shown());
            }
            st.done.extend(e.done.iter().cloned());
        }
        st.done.sort_by_key(|j| (j.ended_ms, j.id));
    }

    /// Takes a poll's outcome for node `name`: the jobs that are new or
    /// changed since the last answer (none on the first answer but the
    /// active ones).
    #[cfg(test)]
    fn record(
        &self,
        name: &str,
        outcome: Result<Answer, String>,
        now: i64,
        cluster: &str,
    ) -> Vec<Job> {
        self.record_timed(name, outcome, None, now, cluster)
    }

    /// [`Self::record`] of a poll that took `took`.
    fn record_timed(
        &self,
        name: &str,
        outcome: Result<Answer, String>,
        took: Option<Duration>,
        now: i64,
        cluster: &str,
    ) -> Vec<Job> {
        let mut nodes = self.nodes.lock().expect("nodes lock");
        let Some(e) = nodes.iter_mut().find(|e| e.conf.name == name) else {
            return Vec::new();
        };
        match outcome {
            Err(why) => {
                e.misses += 1;
                if let Some(line) = miss_line(&e.conf.name, &why, took, e.misses, e.last_answer) {
                    eprintln!("{line}");
                }
                if e.misses >= MISSES_GONE && e.row.state != NodeState::Gone {
                    e.row.state = NodeState::Gone;
                    e.row.gone_reason = Some(GoneReason::Lost);
                    e.row.left_at = Some(crate::types::rfc3339(now));
                    e.row.running_jobs = 0;
                    e.row.queued_jobs = 0;
                    e.row.slots_in_use = 0;
                }
                Vec::new()
            }
            Ok(a) => {
                e.rules = a.rules;
                // The row's slot version is the daemon's own build. The
                // answer's `slot_version` is the step's, the slot installed
                // at `slot_path`: an upgrade replaces it before the daemon
                // restarts, so it never stands in for the daemon's.
                let mut row: Node = a
                    .node
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                configure(&mut row, &e.conf, cluster);
                // A daemon that drains says so; any other answer is Ready.
                if row.state != NodeState::Draining {
                    row.state = NodeState::Ready;
                }
                if row.slots_in_use > row.slots {
                    eprintln!(
                        "slot: node {}: {} slots in use of {}; not taken",
                        e.conf.name, row.slots_in_use, row.slots
                    );
                    row.slots_in_use = e.row.slots_in_use.min(row.slots);
                }
                let name = e.conf.name.clone();
                let jobs = |v: Vec<serde_json::Value>| -> Vec<Job> {
                    v.into_iter()
                        .filter_map(|j| match serde_json::from_value::<Job>(j) {
                            Ok(j) => Some(j),
                            Err(err) => {
                                eprintln!("slot: node {name}: a job not read: {err}");
                                None
                            }
                        })
                        .map(|j| on_node(j, &name))
                        .collect()
                };
                let active = jobs(a.active);
                let done = jobs(a.done);
                self.log_ended(&name, &done);
                let before: HashMap<i64, JobState> = e
                    .active
                    .iter()
                    .chain(&e.done)
                    .map(|j| (j.id, j.state))
                    .collect();
                // A job whose client ended stays marked while the node lists it.
                e.orphans.retain(|id| {
                    active.iter().any(|j| {
                        j.id == *id && matches!(j.state, JobState::Queued | JobState::Running)
                    })
                });
                let changed = active
                    .iter()
                    .chain(&done)
                    .filter(|j| match before.get(&j.id) {
                        Some(s) => *s != j.state,
                        None => e.seen || active.iter().any(|a| a.id == j.id),
                    })
                    .cloned()
                    .map(|mut j| {
                        if e.orphans.contains(&j.id) && !j.state.ended() {
                            mark_client_gone(&mut j);
                        }
                        j
                    })
                    .collect();
                // A job handed or placed here stops counting against the
                // node's room once its answer shows a new job: the answer's
                // free slots count it from then on.
                let new = active
                    .iter()
                    .chain(&done)
                    .filter(|j| !before.contains_key(&j.id))
                    .count();
                if e.seen && new > 0 {
                    e.handed.sort_unstable();
                    e.handed.drain(..new.min(e.handed.len()));
                }
                e.row = row;
                e.misses = 0;
                e.last_answer = took;
                e.active = active;
                e.done = done;
                e.seen = true;
                changed
            }
        }
    }
}

/// The log line of the `misses`-th missed poll in a row of node `name`,
/// for the first miss and for the miss that makes the node Gone: how long
/// the missed poll took, and on Gone how long the last answer took against
/// [`POLL_TIMEOUT`], so a slow link is told apart from a node that is down.
fn miss_line(
    name: &str,
    why: &str,
    took: Option<Duration>,
    misses: u32,
    last_answer: Option<Duration>,
) -> Option<String> {
    let secs = |d: Duration| format!("{:.1} s", d.as_secs_f64());
    let after = took
        .map(|d| format!(" after {}", secs(d)))
        .unwrap_or_default();
    if misses == 1 {
        return Some(format!("slot: node {name}: poll missed{after} ({why})"));
    }
    if misses != MISSES_GONE {
        return None;
    }
    let last = last_answer.map_or_else(
        || "no answer since the start".to_string(),
        |d| format!("the last answer took {}", secs(d)),
    );
    let after = took
        .map(|d| format!(", the last after {}", secs(d)))
        .unwrap_or_default();
    Some(format!(
        "slot: node {name}: Gone after {MISSES_GONE} missed polls{after} ({why}); {last}, the poll timeout is {} s",
        POLL_TIMEOUT.as_secs()
    ))
}

/// Sets what the endpoint, not the node, says of a remote node.
fn configure(row: &mut Node, conf: &RemoteNode, cluster: &str) {
    let t = &conf.table;
    row.node_id.clone_from(&conf.name);
    row.cluster_id = cluster.to_string();
    row.kind = NodeKind::Remote;
    row.gone_reason = None;
    row.left_at = None;
    if t.deadline.is_some() {
        row.deadline.clone_from(&t.deadline);
    }
    if t.price_per_hour_cents.is_some() {
        row.price_per_hour_cents = t.price_per_hour_cents;
    }
    if t.location.is_some() {
        row.location.clone_from(&t.location);
    }
    if t.machine_type.is_some() {
        row.machine_type.clone_from(&t.machine_type);
    }
}

/// The modification time of `path`, if it can be read.
fn modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Adds `why` to the `wait_reason` of `j`.
fn note(j: &mut Job, why: &str) {
    if j.wait_reason.is_empty() {
        j.wait_reason = why.to_string();
    } else {
        j.wait_reason = format!("{}; {why}", j.wait_reason);
    }
}

/// A job of node `name` as the endpoint shows it: the id that node gave it,
/// the node named, and marked as a node's row, so `node` and `id` together
/// name it.
fn on_node(mut j: Job, name: &str) -> Job {
    j.node = name.to_string();
    j.from_node = true;
    j
}

/// Runs `argv` and parses its output as an [`Answer`], within `timeout`.
async fn ask(argv: &[String], timeout: Duration) -> Result<Answer, String> {
    ask_json(argv, timeout).await
}

/// The `output` step on the node: reads the node daemon's web address
/// `http` for the kept output of job `id` from chunk `from` on and prints
/// one JSON object.
pub fn output_step(http: &str, id: i64, from: u64) -> Result<String> {
    crate::status::get(http, &format!("/api/jobs/{id}/output-tail?from={from}"))
}

/// The longest one read of a node job's output may take.
pub const OUTPUT_TIMEOUT: Duration = Duration::from_secs(10);

/// Interval between two reads of a running node job's output.
pub const OUTPUT_EVERY: Duration = Duration::from_secs(2);

/// What the endpoint sends its page of a node job's output.
#[derive(Debug, Clone, PartialEq)]
pub enum Relay {
    /// A chunk of the output.
    Chunk(crate::types::Chunk),
    /// The end, with a message for the reader; empty when the job ended.
    End(String),
}

/// The output of job `id` of node `name`: reads it with `argv_for(from)`
/// (the node's `output` step from chunk `from` on) every `every` until the
/// job ended, and ends with the reason when a read fails.
pub fn relay_output(
    argv_for: impl Fn(u64) -> Vec<String> + Send + 'static,
    id: i64,
    name: String,
    every: Duration,
) -> impl futures_util::Stream<Item = Relay> + Send {
    use futures_util::StreamExt as _;
    struct At<F> {
        argv_for: F,
        from: u64,
        first: bool,
        done: bool,
    }
    let at = At {
        argv_for,
        from: 0,
        first: true,
        done: false,
    };
    futures_util::stream::unfold(at, move |mut at| {
        let name = name.clone();
        async move {
            if at.done {
                return None;
            }
            if !at.first {
                tokio::time::sleep(every).await;
            }
            at.first = false;
            let argv = (at.argv_for)(at.from);
            let out: Vec<Relay> =
                match ask_json::<crate::types::OutputTail>(&argv, OUTPUT_TIMEOUT).await {
                    Err(why) => {
                        at.done = true;
                        vec![Relay::End(format!(
                            "the output of job {id} on {name} was not read: {why}"
                        ))]
                    }
                    Ok(t) if !t.kept => {
                        at.done = true;
                        vec![Relay::End("output not kept for this job".into())]
                    }
                    Ok(t) => {
                        at.from = t.next.max(at.from);
                        let mut v: Vec<Relay> = t.chunks.into_iter().map(Relay::Chunk).collect();
                        if t.ended {
                            at.done = true;
                            v.push(Relay::End(String::new()));
                        }
                        v
                    }
                };
            Some((futures_util::stream::iter(out), at))
        }
    })
    .flatten()
}

impl Remotes {
    /// The table of node `name`; none for a node the file does not name.
    pub fn conf(&self, name: &str) -> Option<RemoteNode> {
        let g = self.nodes.lock().expect("nodes lock");
        g.iter()
            .find(|e| e.conf.name == name)
            .map(|e| e.conf.clone())
    }
}

/// Runs `argv` and parses its output as JSON, within `timeout`.
async fn ask_json<T: serde::de::DeserializeOwned>(
    argv: &[String],
    timeout: Duration,
) -> Result<T, String> {
    let out = run(argv, timeout).await?;
    serde_json::from_slice(&out).map_err(|e| format!("answer: {e}"))
}

/// Runs each `priority-rule` step of `steps` on its node in the
/// background, each within [`POLL_TIMEOUT`]; a step that fails is logged.
/// Outside a runtime nothing runs.
pub(super) fn send_rules(steps: Vec<Vec<String>>) {
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    for argv in steps {
        rt.spawn(async move {
            if let Err(why) = run(&argv, POLL_TIMEOUT).await {
                eprintln!("slot: `{}`: rule not taken: {why}", argv.join(" "));
            }
        });
    }
}

/// Runs `argv` within `timeout`; its output.
async fn run(argv: &[String], timeout: Duration) -> Result<Vec<u8>, String> {
    let (prog, args) = argv.split_first().ok_or("empty command")?;
    let child = tokio::process::Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("{prog}: {e}"))?;
    let out = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| format!("no answer within {} s", timeout.as_secs()))?
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "{}: {}",
            out.status,
            err.lines().last().unwrap_or("").trim()
        ));
    }
    Ok(out.stdout)
}

impl Server {
    /// The `GET /api/state` snapshot: the local pool's, with the remote
    /// nodes' jobs.
    pub fn state(&self) -> State {
        let mut st = self.local_state();
        self.remotes.merge_jobs(&mut st);
        self.note_room_elsewhere(&mut st);
        st
    }

    /// Names, in `wait_reason`, why a job waits on a node while another node
    /// that takes its repository has room: on the row of a direct client
    /// here, whether that client moves it or its caller pinned the node; on
    /// a node's own row that no client here shows, that no client here
    /// moves it.
    fn note_room_elsewhere(&self, st: &mut State) {
        let movable: HashMap<i64, bool> = {
            let g = self.inner.lock().expect("server lock");
            g.tracked_clients
                .iter()
                .map(|(id, c)| (*id, c.movable))
                .collect()
        };
        if movable.is_empty() && !st.active.iter().any(|j| j.from_node) {
            return;
        }
        let shown: HashSet<(String, Vec<String>)> = st
            .active
            .iter()
            .filter(|j| !j.from_node && movable.contains_key(&j.id))
            .map(|j| (j.cwd.clone(), j.argv.clone()))
            .collect();
        let now = now_ms();
        for j in st.active.iter_mut().filter(|j| {
            j.state == JobState::Queued && !j.phase.starts_with(crate::track::CLIENT_GONE)
        }) {
            let client = if j.from_node {
                if shown.contains(&(j.cwd.clone(), j.argv.clone())) {
                    continue;
                }
                None
            } else if j.phase.starts_with("queued on") {
                let Some(&m) = movable.get(&j.id) else {
                    continue;
                };
                Some(m)
            } else {
                continue;
            };
            let Some(on) = self.remotes.node_of_host(&j.node) else {
                continue;
            };
            let repo = (!j.repo.is_empty()).then_some(j.repo.as_str());
            let other = if client == Some(true) {
                match self.remotes.moves_or_stays(j, &on, now) {
                    Some(super::spill::Elsewhere::Moves(other)) => other,
                    Some(super::spill::Elsewhere::Stays(why)) => {
                        note(j, &format!("stays on {on}: {why}"));
                        continue;
                    }
                    None => continue,
                }
            } else {
                let Some(other) = self.remotes.room_elsewhere(repo, &on, now) else {
                    continue;
                };
                other
            };
            let why = match client {
                Some(true) => {
                    format!("{on} has no room; its client moves it to {other} at its next look")
                }
                Some(false) => format!(
                    "pinned to {on} while {other} has room: its caller named the node \
                     (SLOT_HOST or SLOT_NODE), or its client predates moving"
                ),
                None => format!(
                    "{other} has room; no client on this host moves this job \
                     (a nested job runs where its parent runs)"
                ),
            };
            note(j, &why);
        }
    }

    /// The `GET /api/nodes` answer: the local node, then each remote node.
    pub fn nodes(&self) -> Vec<Node> {
        let mut v = vec![self.local_node()];
        v.extend(self.remotes.rows());
        v
    }

    /// Polls every remote node every [`POLL_EVERY`], with the file read
    /// again when it changed; publishes each job of a node that is new or
    /// changed. Runs while there is a file, also one that names no node yet.
    pub(super) async fn node_poll(self: Arc<Self>) {
        if self.remotes.is_empty() {
            return;
        }
        let mut tick = tokio::time::interval(POLL_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                () = self.remotes.wake.notified() => tick.reset(),
            }
            for job in self.remotes.poll(&self.host, now_ms).await {
                self.send(&Event::Job { job });
            }
            let rules = self.priority.lock().expect("priority lock").rules.clone();
            send_rules(self.remotes.rule_pushes(&rules));
        }
    }

    /// The client here of job `id` on node or ssh host `node`, in `cwd`
    /// running `argv` (a row of its own of a direct client, or a job this
    /// daemon handed to the node), ended before the job: the node's rows of
    /// the same directory and command show [`crate::track::CLIENT_GONE`]
    /// unless another client here still has such a job there, and the next
    /// round of polls starts at once. The node drops the job when it sees
    /// the client's connection close; its answer then takes the row off the
    /// list.
    pub(super) fn client_ended(&self, id: i64, node: &str, cwd: &str, argv: &[String]) {
        let Some(name) = self.remotes.node_of_host(node) else {
            return;
        };
        let same = |o: &Job| {
            o.id != id
                && !o.state.ended()
                && o.cwd == cwd
                && o.argv == argv
                && self.remotes.node_of_host(&o.node).as_deref() == Some(name.as_str())
        };
        let other = {
            let g = self.inner.lock().expect("server lock");
            g.tracked.values().any(same) || g.active.values().any(|l| same(&l.job))
        };
        if !other {
            for job in self.remotes.client_ended(&name, cwd, argv) {
                self.send(&Event::Job { job });
            }
        }
        self.remotes.wake();
    }

    /// Polls node `name` at once and publishes what changed: its answer
    /// replaces the jobs shown of it. `Err` with why when there is no such
    /// node or it did not answer.
    pub(super) async fn poll_node_now(&self, name: &str) -> Result<(), String> {
        for job in self.remotes.poll_one(name, &self.host, now_ms).await? {
            self.send(&Event::Job { job });
        }
        Ok(())
    }

    /// `slot cancel` of job `id` of node `name` ran on the node: polls the
    /// node at once, so the list here is the node's, and answers whether
    /// the node still lists the job. Exit 0 when it lists it no longer
    /// (`gone on node`), 1 when it does, 2 for a node the file does not
    /// name, 3 when the node did not answer.
    pub(super) async fn look_on_node(&self, name: &str, id: i64) -> (i32, String) {
        if self.remotes.lists(name, id).is_none() {
            return (2, format!("slot: no node {name}"));
        }
        if let Err(why) = self.poll_node_now(name).await {
            return (3, format!("slot: job {id} on {name}: {why}"));
        }
        if self.remotes.lists(name, id) == Some(true) {
            (1, format!("slot: job {id} on {name}: still listed there"))
        } else {
            (
                0,
                format!("slot: job {id} on {name}: gone on node; it is off this host's list"),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hostconfig::parse;
    use crate::types::OutputTail;
    use futures_util::StreamExt as _;

    fn remotes(text: &str) -> Remotes {
        Remotes::new(parse(text).unwrap(), "endpoint")
    }

    fn job(id: i64, state: JobState) -> serde_json::Value {
        serde_json::json!({
            "id": id, "argv": ["cargo", "build"], "cwd": "/w", "repo": "repo-a",
            "toolchain": "cargo", "remote": false, "tokens": 4, "state": state,
            "enqueued_ms": 1, "started_ms": 2, "ended_ms": if state == JobState::Running { 0 } else { 3 },
            "exit": 0, "cpu_s": 0.0, "compile_server_cpu_s": 0.0, "peak_rss": 0, "target_dir": "", "node": "local",
        })
    }

    fn answer(active: Vec<serde_json::Value>, done: Vec<serde_json::Value>) -> Answer {
        Answer {
            slot_version: "9.9.9".into(),
            now_ms: 1,
            node: Some(serde_json::json!({
                "node_id": "local", "cluster_id": "node-host", "kind": "Local", "state": "Ready",
                "cpus": 64, "slots": 32, "slots_in_use": 4, "memory_gib": 128, "disk_gib": 900,
                "running_jobs": 1, "queued_jobs": 0, "slot_version": "9.9.9", "cpu_busy_milli": 3500,
            })),
            active,
            done,
            rules: None,
        }
    }

    const FILE: &str = "[remote.build-1]\nssh = \"ssh build-1\"\nprice_per_hour_cents = 250\ndeadline = \"2030-01-01T00:00:00Z\"\n";

    /// The phases of the queued and running node jobs a snapshot shows.
    fn shown_phases(r: &Remotes) -> Vec<(i64, String)> {
        let mut st = empty_state();
        r.merge_jobs(&mut st);
        st.active.into_iter().map(|j| (j.id, j.phase)).collect()
    }

    /// A node's job whose client here ended is shown as `client gone` while
    /// the node's answers list it, and leaves the list with the first
    /// answer that does not: the list is the node's, the mark only says
    /// what this host knows. Another job of the node keeps its row.
    #[test]
    fn a_node_job_whose_client_here_ended_shows_client_gone_until_its_node_drops_it() {
        let r = remotes(FILE);
        let mut other = job(8, JobState::Queued);
        other["cwd"] = "/w/other".into();
        let listed = || answer(vec![job(7, JobState::Queued), other.clone()], vec![]);
        r.record("build-1", Ok(listed()), 10, "endpoint");
        assert_eq!(r.lists("build-1", 7), Some(true));
        assert_eq!(r.lists("nowhere", 7), None);

        let argv = vec!["cargo".to_string(), "build".to_string()];
        let marked = r.client_ended("build-1", "/w", &argv);
        assert_eq!(marked.len(), 1, "{marked:?}");
        assert_eq!(marked[0].id, 7);
        assert!(
            marked[0].phase.starts_with(crate::track::CLIENT_GONE),
            "{marked:?}"
        );
        let gone = |phases: &[(i64, String)]| {
            phases
                .iter()
                .find(|(id, _)| *id == 7)
                .is_some_and(|(_, p)| p.starts_with(crate::track::CLIENT_GONE))
        };
        assert!(gone(&shown_phases(&r)), "{:?}", shown_phases(&r));

        // The node still lists it: still marked.
        r.record("build-1", Ok(listed()), 20, "endpoint");
        assert!(gone(&shown_phases(&r)), "{:?}", shown_phases(&r));
        assert_eq!(r.lists("build-1", 7), Some(true));

        // The node dropped it: off the list, its mark forgotten.
        let changed = r.record(
            "build-1",
            Ok(answer(
                vec![other.clone()],
                vec![job(7, JobState::Cancelled)],
            )),
            30,
            "endpoint",
        );
        assert_eq!(
            shown_phases(&r),
            vec![(8, String::new())],
            "only the other job is listed"
        );
        assert_eq!(r.lists("build-1", 7), Some(false));
        assert!(
            changed
                .iter()
                .any(|j| j.id == 7 && j.state == JobState::Cancelled && j.phase.is_empty()),
            "{changed:?}"
        );
        assert!(r.nodes.lock().unwrap()[0].orphans.is_empty());
    }

    #[test]
    fn a_node_joins_answers_and_is_gone_after_three_misses() {
        let r = remotes(FILE);
        let rows = r.rows();
        assert_eq!(rows[0].node_id, "build-1");
        assert_eq!(rows[0].kind, NodeKind::Remote);
        assert_eq!(rows[0].state, NodeState::Joining);
        assert_eq!(rows[0].price_per_hour_cents, Some(250));

        let changed = r.record(
            "build-1",
            Ok(answer(
                vec![job(7, JobState::Running)],
                vec![job(5, JobState::Ok)],
            )),
            10,
            "endpoint",
        );
        let row = &r.rows()[0];
        assert_eq!(
            (
                row.state,
                row.cpus,
                row.slots,
                row.slots_in_use,
                row.cpu_busy_milli
            ),
            (NodeState::Ready, 64, 32, 4, Some(3500))
        );
        assert_eq!(
            (row.node_id.as_str(), row.kind, row.cluster_id.as_str()),
            ("build-1", NodeKind::Remote, "endpoint")
        );
        assert_eq!(row.deadline.as_deref(), Some("2030-01-01T00:00:00Z"));
        // The first answer publishes the running job, not the old ones.
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].id, 7);
        assert_eq!(changed[0].node, "build-1");

        // The running job finished: published once.
        let changed = r.record(
            "build-1",
            Ok(answer(
                vec![],
                vec![job(5, JobState::Ok), job(7, JobState::Ok)],
            )),
            20,
            "endpoint",
        );
        assert_eq!(changed.iter().map(|j| j.id).collect::<Vec<_>>(), [7]);

        for n in 1..=3 {
            r.record("build-1", Err("timeout".into()), 30 + n, "endpoint");
        }
        let row = &r.rows()[0];
        assert_eq!(
            (row.state, row.gone_reason, row.cpus),
            (NodeState::Gone, Some(GoneReason::Lost), 64)
        );
        r.record("build-1", Ok(answer(vec![], vec![])), 40, "endpoint");
        assert_eq!(r.rows()[0].state, NodeState::Ready);
        assert_eq!(r.rows()[0].gone_reason, None);
    }

    /// A job handed or placed on a node holds a seat there only until the
    /// node's answer shows a new job: from then on its free slots count it,
    /// and a job that already ended leaves its seat free.
    #[test]
    fn a_handed_seat_is_freed_by_the_answer_that_shows_the_new_job() {
        let r = remotes(FILE);
        r.record(
            "build-1",
            Ok(answer(vec![], vec![job(5, JobState::Ok)])),
            10,
            "endpoint",
        );
        r.nodes.lock().unwrap()[0].handed = vec![100, 200];
        r.record(
            "build-1",
            Ok(answer(
                vec![],
                vec![job(5, JobState::Ok), job(6, JobState::Ok)],
            )),
            20,
            "endpoint",
        );
        assert_eq!(r.nodes.lock().unwrap()[0].handed, [200]);
        r.record(
            "build-1",
            Ok(answer(
                vec![],
                vec![job(5, JobState::Ok), job(6, JobState::Ok)],
            )),
            30,
            "endpoint",
        );
        assert_eq!(r.nodes.lock().unwrap()[0].handed, [200]);
    }

    /// A rule set on the endpoint reaches the queued jobs of its nodes: a
    /// node whose answer lacks it, or holds it at another level, is sent
    /// the `priority-rule` step once; a node that sends no rules is not.
    /// Removing the rule on the endpoint removes it from the nodes.
    #[test]
    fn a_node_that_lacks_a_rule_of_the_endpoint_is_sent_it() {
        use crate::types::Priority;
        let r = remotes(&format!("{FILE}[remote.build-2]\nssh = \"ssh build-2\"\n"));
        let rule = |pattern: &str, level| Rule {
            pattern: pattern.into(),
            level,
        };
        let endpoint = [rule("bulk", Priority::Low), rule("web-*", Priority::High)];
        assert_eq!(
            r.rule_pushes(&endpoint),
            Vec::<Vec<String>>::new(),
            "no answer yet"
        );
        let mut a = answer(vec![], vec![]);
        a.rules = Some(vec![rule("bulk", Priority::Normal)]);
        r.record("build-1", Ok(a), 10, "endpoint");
        // build-2 answers without rules: a slot that does not send them.
        r.record("build-2", Ok(answer(vec![], vec![])), 10, "endpoint");
        let step = |p: &str, l: &str| -> Vec<String> {
            ["ssh", "build-1", "slot", "priority-rule", p, l]
                .map(String::from)
                .to_vec()
        };
        assert_eq!(
            r.rule_pushes(&endpoint),
            [step("bulk", "low"), step("'web-*'", "high")]
        );
        assert_eq!(
            r.rule_pushes(&endpoint),
            Vec::<Vec<String>>::new(),
            "sent once, not at every poll"
        );
        let mut a = answer(vec![], vec![]);
        a.rules = Some(endpoint.to_vec());
        r.record("build-1", Ok(a), 20, "endpoint");
        assert_eq!(r.rule_removed("bulk", true), [step("bulk", "unset")]);
        assert_eq!(
            r.rule_pushes(&[rule("bulk", Priority::High)]),
            [step("bulk", "high")],
            "a changed rule is sent again"
        );
    }

    /// The slot version of a node's row is the one its daemon runs, from
    /// the daemon's own row, never the version of the `state` step: that
    /// is the slot installed at `slot_path`, which an upgrade replaces
    /// before the daemon restarts. A daemon that names none runs an
    /// unknown version.
    #[test]
    fn a_nodes_version_is_the_one_its_daemon_runs_not_the_installed_slot() {
        let r = remotes(FILE);
        let mut a = answer(vec![], vec![]);
        a.slot_version = "0.60.0".into();
        a.node.as_mut().unwrap()["slot_version"] = "0.56.1".into();
        r.record("build-1", Ok(a), 10, "endpoint");
        assert_eq!(r.rows()[0].slot_version, "0.56.1");
        let mut a = answer(vec![], vec![]);
        a.slot_version = "0.60.0".into();
        a.node
            .as_mut()
            .and_then(serde_json::Value::as_object_mut)
            .unwrap()
            .remove("slot_version");
        r.record("build-1", Ok(a), 20, "endpoint");
        assert_eq!(r.rows()[0].slot_version, "", "not the installed slot");
    }

    /// A node whose daemon drains is listed as draining, not Ready, and
    /// gets no job handed; the next answer of its new daemon makes it
    /// Ready again.
    #[test]
    fn a_draining_node_is_listed_as_draining_and_takes_no_job() {
        let r = remotes(FILE);
        let mut drains = answer(vec![job(7, JobState::Running)], vec![]);
        drains.node.as_mut().unwrap()["state"] = "Draining".into();
        r.record("build-1", Ok(drains), 10, "endpoint");
        assert_eq!(r.rows()[0].state, NodeState::Draining);
        assert_eq!(r.take(10, &[]), None, "no job to a node that drains");
        r.record("build-1", Ok(answer(vec![], vec![])), 20, "endpoint");
        assert_eq!(r.rows()[0].state, NodeState::Ready);
        assert!(r.take(20, &[]).is_some());
    }

    /// A missed poll and the Gone line name the time the poll took, the
    /// time the last answer took and the poll timeout, so a slow link is
    /// told apart from a node that is down.
    #[test]
    fn a_missed_poll_and_gone_name_the_measured_poll_time() {
        let s = |ms| Some(Duration::from_millis(ms));
        let first = miss_line("build-1", "no answer within 4 s", s(4_003), 1, s(3_620));
        assert_eq!(
            first.as_deref(),
            Some("slot: node build-1: poll missed after 4.0 s (no answer within 4 s)")
        );
        assert_eq!(miss_line("build-1", "x", s(10), 2, s(3_620)), None);
        let gone = miss_line("build-1", "no answer within 4 s", s(4_001), 3, s(3_620));
        assert_eq!(
            gone.as_deref(),
            Some(
                "slot: node build-1: Gone after 3 missed polls, the last after 4.0 s (no answer within 4 s); the last answer took 3.6 s, the poll timeout is 4 s"
            )
        );
        let never = miss_line("build-1", "255: refused", s(120), 3, None);
        assert!(
            never
                .as_deref()
                .is_some_and(|l| l.ends_with("no answer since the start, the poll timeout is 4 s")),
            "{never:?}"
        );
    }

    /// An answer records how long its poll took.
    #[test]
    fn an_answer_records_how_long_its_poll_took() {
        let r = remotes(FILE);
        r.record_timed(
            "build-1",
            Ok(answer(vec![], vec![])),
            Some(Duration::from_millis(3_620)),
            10,
            "endpoint",
        );
        let g = r.nodes.lock().unwrap();
        assert_eq!(g[0].last_answer, Some(Duration::from_millis(3_620)));
    }

    #[test]
    fn a_changed_lease_in_the_file_reaches_the_node_row_without_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cluster.toml");
        std::fs::write(&path, FILE).unwrap();
        let r = Remotes::load(Some(&path), "endpoint");
        assert_eq!(
            r.rows()[0].deadline.as_deref(),
            Some("2030-01-01T00:00:00Z")
        );
        std::fs::write(&path, FILE.replace("2030-01-01", "2031-02-03")).unwrap();
        let later = std::time::SystemTime::now() + Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later)
            .unwrap();
        r.reread("endpoint");
        assert_eq!(
            r.rows()[0].deadline.as_deref(),
            Some("2031-02-03T00:00:00Z")
        );
        r.record("build-1", Ok(answer(vec![], vec![])), 10, "endpoint");
        assert_eq!(
            r.rows()[0].deadline.as_deref(),
            Some("2031-02-03T00:00:00Z")
        );
    }

    /// A stub node in `dir`: a script named `name` that prints `answer`
    /// whatever its arguments; the ssh line `/bin/sh <stub> <name>` reaches
    /// it. The script is read by `/bin/sh`, never exec'd, so a descriptor
    /// another test's fork still holds on it cannot fail the poll with
    /// ETXTBSY.
    fn stub(dir: &Path, name: &str, answer: &Answer) -> String {
        let json = dir.join(format!("{name}.json"));
        std::fs::write(&json, serde_json::to_string(answer).unwrap()).unwrap();
        let script = dir.join(name);
        std::fs::write(&script, format!("exec cat {}\n", json.display())).unwrap();
        format!(
            "[remote.{name}]\nssh = \"/bin/sh {} {name}\"\n",
            script.display()
        )
    }

    /// Writes `text` to `path` with a modification time `secs` ahead, so
    /// a reread sees a change within the same second.
    fn rewrite(path: &Path, text: &str, secs: u64) {
        std::fs::write(path, text).unwrap();
        let later = std::time::SystemTime::now() + Duration::from_secs(secs);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(later)
            .unwrap();
    }

    fn empty_state() -> State {
        serde_json::from_value(serde_json::json!({
            "host": "h", "cores": 1, "tokens": 1, "free": 1, "active": [], "done": [],
            "now_ms": 1, "toolchains": [],
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn a_node_added_to_the_file_is_polled_and_one_taken_out_is_dropped_without_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cluster.toml");
        // The first node has no free slot: a job it could take goes nowhere.
        let mut full = answer(vec![], vec![]);
        full.node.as_mut().unwrap()["slots_in_use"] = 32.into();
        let first = stub(dir.path(), "build-1", &full);
        std::fs::write(&path, &first).unwrap();
        let r = Remotes::load(Some(&path), "endpoint");
        r.poll("endpoint", now_ms).await;
        assert_eq!(r.rows().len(), 1);
        assert_eq!(r.rows()[0].state, NodeState::Ready);

        let busy = answer(
            vec![job(7, JobState::Running), job(8, JobState::Running)],
            vec![],
        );
        let second = stub(dir.path(), "build-2", &busy) + "spill = false\n";
        rewrite(&path, &format!("{first}\n{second}"), 5);
        let published = r.poll("endpoint", now_ms).await;
        assert_eq!(
            r.rows()
                .iter()
                .map(|n| n.node_id.as_str())
                .collect::<Vec<_>>(),
            ["build-1", "build-2"]
        );
        let mut st = empty_state();
        r.merge_jobs(&mut st);
        assert_eq!(
            st.active
                .iter()
                .map(|j| (j.node.as_str(), j.id))
                .collect::<Vec<_>>(),
            [("build-2", 7), ("build-2", 8)]
        );
        assert_eq!(published.len(), 2, "{published:?}");
        // The second node has room, but takes no job of this host.
        assert!(!r.spills() || r.take(now_ms(), &[]).is_none());
        assert!(!r.has_room(now_ms(), &[]));

        rewrite(&path, &first, 10);
        r.poll("endpoint", now_ms).await;
        assert_eq!(
            r.rows()
                .iter()
                .map(|n| n.node_id.as_str())
                .collect::<Vec<_>>(),
            ["build-1"]
        );
        let mut st = empty_state();
        r.merge_jobs(&mut st);
        assert!(st.active.is_empty() && st.done.is_empty(), "{st:?}");
    }

    #[test]
    fn an_ended_node_job_is_logged_once_also_across_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("node-jobs.jsonl");
        let lines = || -> Vec<(String, i64, bool)> {
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .map(|l| {
                    let j: Job = serde_json::from_str(l).unwrap();
                    (j.node, j.id, j.from_node)
                })
                .collect()
        };
        let r = remotes(FILE).with_log(&log);
        r.record(
            "build-1",
            Ok(answer(
                vec![job(7, JobState::Running)],
                vec![job(5, JobState::Ok)],
            )),
            10,
            "endpoint",
        );
        assert_eq!(lines(), [("build-1".to_string(), 5, true)]);
        r.record(
            "build-1",
            Ok(answer(
                vec![],
                vec![job(5, JobState::Ok), job(7, JobState::Ok)],
            )),
            20,
            "endpoint",
        );
        r.record(
            "build-1",
            Ok(answer(
                vec![],
                vec![job(5, JobState::Ok), job(7, JobState::Ok)],
            )),
            30,
            "endpoint",
        );
        assert_eq!(
            lines(),
            [
                ("build-1".to_string(), 5, true),
                ("build-1".to_string(), 7, true)
            ]
        );
        // A restart reads the file: the jobs the node still lists are not
        // written again.
        let again = remotes(FILE).with_log(&log);
        again.record(
            "build-1",
            Ok(answer(
                vec![],
                vec![job(5, JobState::Ok), job(7, JobState::Ok)],
            )),
            40,
            "endpoint",
        );
        assert_eq!(lines().len(), 2);
    }

    #[test]
    fn a_node_job_keeps_the_id_its_node_gave_it() {
        let r = remotes(FILE);
        let changed = r.record(
            "build-1",
            Ok(answer(
                vec![job(7, JobState::Running)],
                vec![job(5, JobState::Ok)],
            )),
            10,
            "endpoint",
        );
        assert_eq!(
            changed
                .iter()
                .map(|j| (j.id, j.node.as_str(), j.from_node))
                .collect::<Vec<_>>(),
            [(7, "build-1", true)]
        );
        let mut st: State = serde_json::from_value(serde_json::json!({
            "host": "h", "cores": 1, "tokens": 1, "free": 1, "active": [], "done": [],
            "now_ms": 1, "toolchains": [],
        }))
        .unwrap();
        r.merge_jobs(&mut st);
        let ids: Vec<i64> = st.active.iter().chain(&st.done).map(|j| j.id).collect();
        assert_eq!(ids, [7, 5]);
        let text = serde_json::to_string(&st).unwrap();
        assert!(
            !text.contains("\"id\":-"),
            "a negative id in the state: {text}"
        );
    }

    #[test]
    fn state_gets_the_remote_jobs() {
        let r = remotes(FILE);
        r.record(
            "build-1",
            Ok(answer(
                vec![job(7, JobState::Running)],
                vec![job(5, JobState::Ok)],
            )),
            10,
            "endpoint",
        );
        let mut st: State = serde_json::from_value(serde_json::json!({
            "host": "h", "cores": 1, "tokens": 1, "free": 1, "active": [], "done": [],
            "now_ms": 1, "toolchains": [],
        }))
        .unwrap();
        r.merge_jobs(&mut st);
        assert_eq!(st.active.len(), 1);
        assert_eq!(st.active[0].node, "build-1");
        assert_eq!(st.done.len(), 1);
    }

    /// The node's own facts reach its row on the endpoint: its boot, the
    /// poweroff it has scheduled and its counts; the deadline stays the
    /// file's, so the page can compare the two.
    #[test]
    fn a_node_row_keeps_the_nodes_poweroff_boot_and_counts() {
        let r = remotes(FILE);
        let mut a = answer(vec![], vec![]);
        let row = a.node.as_mut().unwrap();
        row["booted_at"] = "2029-12-31T20:00:00Z".into();
        row["poweroff_at"] = "2029-12-31T23:00:00Z".into();
        row["deadline"] = "2000-01-01T00:00:00Z".into();
        row["ended_hour"] = serde_json::json!({"ok": 7566, "test": 3, "infra": 2});
        r.record("build-1", Ok(a), 10, "endpoint");
        let n = &r.rows()[0];
        assert_eq!(n.booted_at.as_deref(), Some("2029-12-31T20:00:00Z"));
        assert_eq!(n.poweroff_at.as_deref(), Some("2029-12-31T23:00:00Z"));
        assert_eq!(n.deadline.as_deref(), Some("2030-01-01T00:00:00Z"));
        let h = n.ended_hour.unwrap();
        assert_eq!((h.ok, h.test, h.timeout, h.infra), (7566, 3, 0, 2));
        assert!(n.devices.is_empty(), "an answer without devices has none");
        let mut with_gpu = answer(vec![], vec![]);
        with_gpu.node.as_mut().unwrap()["devices"] = serde_json::json!({"gpu": 1});
        r.record("build-1", Ok(with_gpu), 20, "endpoint");
        assert_eq!(crate::devices::render(&r.rows()[0].devices), "gpu=1");
    }

    #[test]
    fn more_slots_in_use_than_slots_is_not_taken() {
        let r = remotes(FILE);
        let mut a = answer(vec![], vec![]);
        a.node.as_mut().unwrap()["slots_in_use"] = 99.into();
        r.record("build-1", Ok(a), 10, "endpoint");
        assert_eq!(r.rows()[0].slots_in_use, 0);
    }

    fn chunk(b: &str) -> crate::types::Chunk {
        crate::types::Chunk {
            t: "out".into(),
            b: b.into(),
        }
    }

    async fn relayed(argv_for: impl Fn(u64) -> Vec<String> + Send + 'static) -> Vec<Relay> {
        relay_output(argv_for, 7, "build-1".into(), Duration::from_millis(10))
            .collect()
            .await
    }

    #[tokio::test]
    async fn a_node_job_output_is_relayed_until_it_ends() {
        let first = OutputTail {
            from: 0,
            next: 2,
            chunks: vec![chunk("a"), chunk("b")],
            ended: false,
            kept: true,
        };
        let second = OutputTail {
            from: 2,
            next: 3,
            chunks: vec![chunk("c")],
            ended: true,
            kept: true,
        };
        let got = relayed(move |from| {
            let t = if from == 0 { &first } else { &second };
            vec!["echo".into(), serde_json::to_string(t).unwrap()]
        })
        .await;
        assert_eq!(
            got,
            [
                Relay::Chunk(chunk("a")),
                Relay::Chunk(chunk("b")),
                Relay::Chunk(chunk("c")),
                Relay::End(String::new()),
            ]
        );
    }

    #[tokio::test]
    async fn output_a_node_does_not_give_ends_with_the_reason() {
        let got = relayed(|_| vec!["false".into()]).await;
        let [Relay::End(why)] = got.as_slice() else {
            panic!("{got:?}");
        };
        assert!(why.contains("job 7 on build-1"), "{why}");
        let dropped = OutputTail {
            ended: true,
            ..OutputTail::default()
        };
        let got =
            relayed(move |_| vec!["echo".into(), serde_json::to_string(&dropped).unwrap()]).await;
        assert_eq!(got, [Relay::End("output not kept for this job".into())]);
    }

    #[tokio::test]
    async fn a_poll_runs_the_command_and_times_out() {
        let ok = ask(
            &[
                "echo".into(),
                serde_json::to_string(&answer(vec![], vec![])).unwrap(),
            ],
            POLL_TIMEOUT,
        )
        .await;
        assert_eq!(ok.unwrap().slot_version, "9.9.9");
        let start = std::time::Instant::now();
        let slow = ask(&["sleep".into(), "5".into()], Duration::from_millis(300)).await;
        assert!(slow.unwrap_err().contains("no answer"));
        assert!(start.elapsed() < Duration::from_secs(2));
        let failed = ask(&["false".into()], POLL_TIMEOUT).await;
        assert!(failed.is_err());
    }
}

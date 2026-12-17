//! `slot cancel`: which queued and running jobs a call names, and how each
//! is stopped.
//!
//! A call names one job by its id as `slot status` lists it, a node's job
//! by the id that node gave it and the node (`--node`), or every job of a
//! tree (`--tree`) or of an agent session (`--session`). A call that names
//! none lists the jobs, each with the call that cancels it. The jobs are
//! the rows of the daemon's `GET /api/state`: its own jobs and the jobs its
//! nodes report.
//!
//! A job of this daemon, one it handed to a node included, is cancelled
//! through the daemon's socket: the daemon ends the job's process group,
//! and for a handed job that is the remote-mode client, whose connection to
//! the node closes, so the node ends its process group too. A node's job is
//! cancelled on the node: `slot cancel <id>` over the node's ssh line from
//! the host configuration file, the step its `slot shell` already admits;
//! the node daemon ends the job's process group. A node's row that is the
//! far end of a job this daemon handed it is left to that job. The row of
//! a client here that sent its job to a node itself (`direct`) is this
//! daemon's: the daemon ends that client, and so the node's job.
//!
//! The rows of a node are its last answer to the daemon's poll. After the
//! step on a node the daemon polls that node at once, so a job the node no
//! longer has (its client ended, or it was cancelled there) leaves the list
//! with the call: the call says `gone on node` and exits 0.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::client::{self, Settings};
use crate::types::{Job, JobState, LOCAL_NODE, State};

/// What one `slot cancel` names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selector {
    /// One job's id: this daemon's, or with `node` the node's.
    pub id: Option<i64>,
    /// The node of `id`, or the node whose jobs `tree` and `session` take.
    pub node: Option<String>,
    /// Every job whose directory is this one or lies below it.
    pub tree: Option<PathBuf>,
    /// Every job of this agent session.
    pub session: Option<String>,
}

impl Selector {
    /// Whether the call names no job: it lists them.
    pub fn lists(&self) -> bool {
        self.id.is_none() && self.tree.is_none() && self.session.is_none()
    }
}

/// One job to cancel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A job of this daemon, by its id.
    Here(i64),
    /// A job of a node, by the node's name and the id it gave the job.
    Node(String, i64),
}

impl Target {
    /// The job's target: a node's row names the node.
    fn of(j: &Job) -> Self {
        if j.from_node {
            Self::Node(j.node.clone(), j.id)
        } else {
            Self::Here(j.id)
        }
    }

    /// The call that cancels it.
    pub fn call(&self) -> String {
        match self {
            Self::Here(id) => format!("slot cancel {id}"),
            Self::Node(node, id) => format!("slot cancel {id} --node {node}"),
        }
    }
}

/// Whether job `j` runs or waits on node `node` (`local` for this
/// machine).
fn on_node(j: &Job, node: &str) -> bool {
    let here = j.node.is_empty() || j.node == LOCAL_NODE;
    if node == LOCAL_NODE {
        here
    } else {
        j.node == node
    }
}

/// Whether directory `dir` is `tree` or lies below it.
fn below(dir: &str, tree: &Path) -> bool {
    Path::new(dir).starts_with(tree)
}

/// Whether job `j` is one `sel` names (with no id).
fn matches(j: &Job, sel: &Selector) -> bool {
    sel.node.as_deref().is_none_or(|n| on_node(j, n))
        && sel.tree.as_deref().is_none_or(|t| below(&j.cwd, t))
        && sel
            .session
            .as_deref()
            .is_none_or(|s| !s.is_empty() && j.session == s)
}

/// The queued and running rows of `st`, without each node row that is the
/// far end of a job this daemon handed that node: the same node, directory
/// and command as a running handed job, one node row per handed job.
fn rows(st: &State) -> Vec<&Job> {
    let live: Vec<&Job> = st
        .active
        .iter()
        .filter(|j| matches!(j.state, JobState::Queued | JobState::Running))
        .collect();
    let mut far: Vec<usize> = Vec::new();
    for h in live
        .iter()
        .filter(|j| !j.from_node && j.state == JobState::Running && !on_node(j, LOCAL_NODE))
    {
        if let Some(i) = (0..live.len()).find(|i| {
            let j = live[*i];
            j.from_node
                && j.node == h.node
                && j.cwd == h.cwd
                && j.argv == h.argv
                && !far.contains(i)
        }) {
            far.push(i);
        }
    }
    live.into_iter()
        .enumerate()
        .filter(|(i, _)| !far.contains(i))
        .map(|(_, j)| j)
        .collect()
}

/// The jobs of `st` that `sel` names, in the order of `st`. With an id
/// and no node, this daemon's job of that id; with both, that node's.
pub fn select(st: &State, sel: &Selector) -> Vec<Target> {
    if let Some(id) = sel.id {
        return vec![match &sel.node {
            Some(n) if n != LOCAL_NODE => Target::Node(n.clone(), id),
            _ => Target::Here(id),
        }];
    }
    rows(st)
        .into_iter()
        .filter(|j| matches(j, sel))
        .map(Target::of)
        .collect()
}

/// The running handed job of this daemon whose far end on its node is `j`:
/// the same node, directory and command.
fn handed_for<'a>(st: &'a State, j: &Job) -> Option<&'a Job> {
    st.active.iter().find(|h| {
        !h.from_node
            && h.state == JobState::Running
            && !on_node(h, LOCAL_NODE)
            && h.node == j.node
            && h.cwd == j.cwd
            && h.argv == j.argv
    })
}

/// What `slot cancel <id>` without `--node` takes, as `slot status` lists
/// the jobs of `st`: this daemon's job of that id (a job a client here
/// sends to a node directly included); else the node's job that `slot
/// status` shows as `#<id> on <node>`, through the handed job here when it
/// is the far end of one. `Err` with the calls when several nodes list
/// the id. With none, this daemon's id: its answer says so.
pub fn by_id(st: &State, id: i64) -> Result<Target, Vec<Target>> {
    let live = |j: &&Job| matches!(j.state, JobState::Queued | JobState::Running);
    if st
        .active
        .iter()
        .filter(live)
        .any(|j| !j.from_node && j.id == id)
    {
        return Ok(Target::Here(id));
    }
    let mut theirs: Vec<Target> = Vec::new();
    for j in st
        .active
        .iter()
        .filter(live)
        .filter(|j| j.from_node && j.id == id)
    {
        let t = handed_for(st, j).map_or_else(|| Target::of(j), |h| Target::Here(h.id));
        if !theirs.contains(&t) {
            theirs.push(t);
        }
    }
    match theirs.len() {
        0 => Ok(Target::Here(id)),
        1 => Ok(theirs.remove(0)),
        _ => Err(theirs),
    }
}

/// The list a call that names no job prints: each queued or running job
/// `sel` takes as `slot status` shows it, and the call that cancels it.
pub fn render_list(st: &State, sel: &Selector) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for j in rows(st).into_iter().filter(|j| matches(j, sel)) {
        let _ = writeln!(
            out,
            "{}\n    {}",
            crate::status::line(j, st.now_ms),
            Target::of(j).call()
        );
    }
    if out.is_empty() {
        out.push_str("slot: no queued or running job\n");
    }
    out
}

/// Cancels job `id` on node `node` over its ssh line in the host
/// configuration file `cluster_file`: `slot cancel <id>` there. Then the
/// daemon at `socket` polls the node at once ([`client::look_on_node`]),
/// so its list is the node's. A step that failed for a job the node no
/// longer lists (its client ended, or it was cancelled there) says `gone on
/// node`, and the job is off the list here: exit 0. Otherwise the exit
/// code of the step with its lines, or 2 when the file names no such node.
pub fn on_a_node(node: &str, id: i64, cluster_file: &Path, socket: &Path) -> i32 {
    let nodes = match crate::hostconfig::load_all(cluster_file) {
        Ok((nodes, _)) => nodes,
        Err(e) => {
            eprintln!("slot: {e}");
            return 2;
        }
    };
    let Some(conf) = nodes.iter().find(|n| n.name == node) else {
        eprintln!("slot: {}: no node {node}", cluster_file.display());
        return 2;
    };
    let argv = conf.cancel_command(id);
    let Some((prog, rest)) = argv.split_first() else {
        eprintln!("slot: node {node}: empty ssh line");
        return 2;
    };
    let step = Command::new(prog)
        .args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped())
        .output();
    let (code, said) = match step {
        Ok(out) => (
            out.status.code().unwrap_or(1),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ),
        Err(e) => (3, format!("slot: node {node}: {prog}: {e}\n")),
    };
    let look = client::look_on_node(socket, node, id);
    match decide(code, look) {
        Decision::Gone(line) => {
            eprintln!("{line}");
            0
        }
        Decision::Step => {
            eprint!("{said}");
            code
        }
    }
}

/// What `slot cancel` of a node's job reports.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Decision {
    /// The step on the node failed for a job the node no longer lists:
    /// this line, and exit 0.
    Gone(String),
    /// The step's own lines and exit code.
    Step,
}

/// What a cancel step on a node that exited `code` reports, given the
/// daemon's answer `look` after its poll of the node (exit code and line;
/// `None` when no daemon answered).
fn decide(code: i32, look: Option<(i32, String)>) -> Decision {
    match look {
        Some((0, line)) if code != 0 => Decision::Gone(line),
        _ => Decision::Step,
    }
}

/// Cancels `t`: through this daemon's socket in `s`, or on its node.
pub fn one(t: &Target, s: &Settings, cluster_file: &Path) -> i32 {
    match t {
        Target::Here(id) => {
            let mut here = s.clone();
            here.host = None;
            client::cancel(*id, &here)
        }
        Target::Node(node, id) => on_a_node(node, *id, cluster_file, &s.socket),
    }
}

/// `slot cancel <id>` without `--node`: the job `slot status` lists with
/// that id ([`by_id`]); the daemon's when its list cannot be read.
fn one_id(id: i64, http: &str, cluster_file: &Path, s: &Settings) -> i32 {
    let Ok(st) = crate::status::fetch(http) else {
        return client::cancel(id, s);
    };
    match by_id(&st, id) {
        Ok(Target::Here(h)) if h == id => client::cancel(id, s),
        Ok(t) => {
            eprintln!("slot: job {id}: {}", t.call());
            one(&t, s, cluster_file)
        }
        Err(calls) => {
            eprintln!("slot: job {id} is listed by more than one node; name it:");
            for t in calls {
                eprintln!("    {}", t.call());
            }
            2
        }
    }
}

/// `slot cancel`: lists the jobs, or cancels the ones `sel` names. A call
/// with an id and no node takes the job `slot status` lists with that id
/// ([`by_id`]); with `SLOT_HOST` set it cancels the job of that id on that
/// host, as before nodes. Returns the exit code:
/// 0 when every job named was cancelled, the code of the last that was
/// not, 1 when the call named none.
pub fn run(sel: &Selector, http: &str, cluster_file: &Path, s: &Settings) -> i32 {
    if let (Some(id), None) = (sel.id, &sel.node) {
        if s.host.is_some() {
            return client::cancel(id, s);
        }
        return one_id(id, http, cluster_file, s);
    }
    let st = if sel.id.is_some() {
        State::default()
    } else {
        match crate::status::fetch(http) {
            Ok(st) => st,
            Err(e) => {
                eprintln!("slot: daemon unreachable ({e:#})");
                return 3;
            }
        }
    };
    if sel.lists() {
        print!("{}", render_list(&st, sel));
        return 0;
    }
    let targets = select(&st, sel);
    if targets.is_empty() {
        eprintln!("slot: no queued or running job matches");
        return 1;
    }
    let mut code = 0;
    for t in &targets {
        let c = one(t, s, cluster_file);
        if c != 0 {
            code = c;
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: i64, node: &str, from_node: bool, cwd: &str, session: &str) -> Job {
        serde_json::from_value(serde_json::json!({
            "id": id, "argv": ["cargo", "test"], "cwd": cwd, "repo": "r",
            "session": session, "toolchain": "rust", "remote": false, "tokens": 1,
            "state": "running", "enqueued_ms": 1000, "started_ms": 2000, "ended_ms": 0,
            "exit": 0, "cpu_s": 0.0, "compile_server_cpu_s": 0.0, "peak_rss": 0,
            "node": node, "from_node": from_node,
        }))
        .unwrap()
    }

    /// A local job, a job handed to node `n1` with its far end there, a
    /// job a client sent to `n1` directly, and a job of another tree there.
    fn state() -> State {
        let mut queued = job(5, "local", false, "/w/a/sub", "s1");
        queued.state = JobState::Queued;
        let mut done = job(6, "local", false, "/w/a", "s1");
        done.state = JobState::Ok;
        State {
            active: vec![
                job(4, "local", false, "/w/a", "s1"),
                queued,
                done,
                job(12, "n1", false, "/w/a", "s1"),
                job(7089, "n1", true, "/w/a", "s1"),
                job(7090, "n1", true, "/w/a/sub", "s2"),
                job(7091, "n1", true, "/w/b", "s1"),
                job(31, "n2", true, "/w/ab", "s1"),
            ],
            ..State::default()
        }
    }

    fn sel(tree: Option<&str>, session: Option<&str>, node: Option<&str>) -> Selector {
        Selector {
            id: None,
            node: node.map(Into::into),
            tree: tree.map(PathBuf::from),
            session: session.map(Into::into),
        }
    }

    #[test]
    fn a_tree_names_its_jobs_here_and_on_the_nodes_once_each() {
        let n = |node: &str, id| Target::Node(node.into(), id);
        assert_eq!(
            select(&state(), &sel(Some("/w/a"), None, None)),
            [
                Target::Here(4),
                Target::Here(5),
                Target::Here(12),
                n("n1", 7090),
            ],
            "the handed job 12 stands for its far end 7089; /w/ab is another tree"
        );
        assert_eq!(
            select(&state(), &sel(None, Some("s1"), None)),
            [
                Target::Here(4),
                Target::Here(5),
                Target::Here(12),
                n("n1", 7091),
                n("n2", 31),
            ]
        );
        assert_eq!(
            select(&state(), &sel(Some("/w/a"), Some("s2"), None)),
            [n("n1", 7090)]
        );
        assert_eq!(
            select(&state(), &sel(Some("/w"), None, Some("n1"))),
            [Target::Here(12), n("n1", 7090), n("n1", 7091)]
        );
        assert_eq!(
            select(&state(), &sel(Some("/w/a"), None, Some("local"))),
            [Target::Here(4), Target::Here(5)]
        );
        assert_eq!(select(&state(), &sel(None, Some(""), None)), []);
    }

    #[test]
    fn an_id_names_a_job_here_or_with_its_node_a_nodes_job() {
        let one = |node: Option<&str>| Selector {
            id: Some(7089),
            node: node.map(Into::into),
            ..Selector::default()
        };
        assert_eq!(select(&state(), &one(None)), [Target::Here(7089)]);
        assert_eq!(select(&state(), &one(Some("local"))), [Target::Here(7089)]);
        assert_eq!(
            select(&state(), &one(Some("n1"))),
            [Target::Node("n1".into(), 7089)]
        );
    }

    /// `slot cancel <id>` takes the job `slot status` lists with that id:
    /// this daemon's first, then a node's alone, a handed job's far end by
    /// the handed job; an id two nodes list names neither.
    #[test]
    fn an_id_alone_takes_the_job_status_lists_with_it() {
        let mut st = state();
        let mut direct = job(40, "n1", false, "/w/c", "s1");
        direct.state = JobState::Queued;
        direct.direct = true;
        st.active.push(direct);
        st.active.push(job(4, "n2", true, "/w/x", "s1"));
        st.active.push(job(77, "n1", true, "/w/y", "s1"));
        st.active.push(job(77, "n2", true, "/w/z", "s1"));
        assert_eq!(by_id(&st, 4), Ok(Target::Here(4)), "this daemon's first");
        assert_eq!(by_id(&st, 40), Ok(Target::Here(40)), "a direct job's row");
        assert_eq!(by_id(&st, 7090), Ok(Target::Node("n1".into(), 7090)));
        assert_eq!(
            by_id(&st, 7089),
            Ok(Target::Here(12)),
            "a handed job's far end"
        );
        assert_eq!(
            by_id(&st, 6),
            Ok(Target::Here(6)),
            "an ended job: the daemon answers"
        );
        assert_eq!(
            by_id(&st, 77),
            Err(vec![
                Target::Node("n1".into(), 77),
                Target::Node("n2".into(), 77)
            ])
        );
    }

    #[test]
    fn the_list_shows_every_job_with_the_call_that_cancels_it() {
        let out = render_list(&state(), &Selector::default());
        for call in [
            "slot cancel 4\n",
            "slot cancel 5\n",
            "slot cancel 12\n",
            "slot cancel 7090 --node n1\n",
            "slot cancel 7091 --node n1\n",
            "slot cancel 31 --node n2\n",
        ] {
            assert!(out.contains(call), "{call}: {out}");
        }
        assert!(!out.contains("slot cancel 6\n"), "an ended job: {out}");
        assert!(
            !out.contains("7089 --node"),
            "a handed job's far end: {out}"
        );
        assert!(out.contains("#7090 on n1 "), "{out}");
        assert_eq!(
            render_list(&State::default(), &Selector::default()),
            "slot: no queued or running job\n"
        );
    }

    /// A failed step on a node for a job its node no longer lists is `gone
    /// on node`; a step that cancelled, a job still listed, a node that
    /// did not answer and a daemon that predates the question keep the
    /// step's answer.
    #[test]
    fn a_failed_cancel_of_a_job_its_node_no_longer_lists_is_gone_on_node() {
        let gone = "slot: job 9979 on build-1d: gone on node".to_string();
        assert_eq!(decide(1, Some((0, gone.clone()))), Decision::Gone(gone));
        assert_eq!(decide(0, Some((0, String::new()))), Decision::Step);
        assert_eq!(decide(1, Some((1, String::new()))), Decision::Step);
        assert_eq!(decide(255, Some((3, String::new()))), Decision::Step);
        assert_eq!(
            decide(1, Some((2, "slot: empty command".into()))),
            Decision::Step
        );
        assert_eq!(decide(1, None), Decision::Step);
    }
}

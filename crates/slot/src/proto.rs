//! Wire format between `slot` and `slot serve`: newline-delimited JSON over a
//! unix socket, or over ssh stdio through `slot proxy`.

use serde::{Deserialize, Serialize};

/// The first and only message a client sends.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Request {
    /// Command and arguments.
    pub argv: Vec<String>,
    /// Absolute working directory (local mode).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    /// Environment as `KEY=VALUE`. With `hold_for` it is data: the daemon
    /// adds the job's own to it and writes the whole, as a JSON array, to
    /// the standard input of `argv`, which starts with the daemon's `PATH`,
    /// `HOME` and the like (`crate::gate::process_env`).
    #[serde(default)]
    pub env: Vec<String>,
    /// Set when the source was synced to the server's workspace root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<Workspace>,
    /// Agent session id, for grouping in the UI.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session: String,
    /// Repository name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repo: String,
    /// Git checkout identified by the client at submission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<crate::types::Checkout>,
    /// `host:pid` of the client's parent.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client: String,
    /// `slot cancel`: cancel this job instead of running `argv`. Only the
    /// user who submitted the job may. Daemons older than 0.5.1 answer
    /// "empty command".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel: Option<i64>,
    /// `slot --tokens N`: slots the job holds instead of the toolchain's
    /// count, capped at the slots in circulation. Daemons that predate it
    /// ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u32>,
    /// `slot --priority <level>`: the job's own queue level. A rule of the
    /// daemon's table for the repository wins over it. Daemons that predate
    /// it ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<crate::types::Priority>,
    /// `slot --timeout <duration>`: seconds the job may run before the
    /// daemon ends it, in place of the daemon's run-time limit; capped at
    /// the most a job may name (`slot run-limit`). Daemons that predate it
    /// ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_s: Option<u64>,
    /// Set by `slot gate` for a client in a sandbox: the command the
    /// client runs there. `argv` is then `slot hold <fifo>`, which keeps
    /// the job's slots while the sandboxed command runs, and starts in `/`
    /// with none of `env`. The daemon shows,
    /// counts and sizes the job by this command and starts `argv`. A daemon
    /// that predates it shows and sizes the job as `slot hold`, but still
    /// runs nothing but the hold process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_for: Option<Vec<String>>,
    /// The client's open-file limit. The daemon runs a local job with it,
    /// capped at its own hard limit ([`FileLimit::for_job`]); a request
    /// without it runs with the limit the daemon started with, and a
    /// daemon that predates it ignores it. Not sent in remote mode: the
    /// build server's limit applies there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nofile: Option<FileLimit>,
    /// A remote cargo job: before it queues, the daemon fetches the crates
    /// of the mirror's `Cargo.lock` once and runs it offline
    /// (`cargo_fetch.rs`); when the fetch fails it answers with a
    /// [`Frame::Fallback`], which only a client that sets this reads. A
    /// daemon that predates it ignores it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fetch_once: bool,
    /// Why the client sends the job to this machine's daemon when a remote
    /// node is configured, such as `sync failed: …` after a remote start
    /// failed. The daemon shows it as the job's `local_reason` and hands
    /// such a job to no node. A daemon that predates it ignores it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub local_reason: String,
    /// A remote request: milliseconds the client took to send the tree to
    /// this server; the job's record carries it as `sync_ms`. A daemon
    /// that predates it ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_ms: Option<u64>,
    /// A remote request: bytes that sync sent; the record's `sync_bytes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_bytes: Option<u64>,
    /// A remote request: the roots of the job's workspace the client
    /// synced after the first (`crate::roots`); the record's
    /// `extra_trees`. A daemon that predates it ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_trees: Vec<String>,
    /// A remote request: each root of `extra_trees`, in its order, by the
    /// path the job names it with on the client, through any symbolic link
    /// there (issue #234); empty when every root is named by its own path.
    /// A tree view places a root by it. A daemon that predates it ignores
    /// it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub root_paths: Vec<String>,
    /// A remote request: each root of `extra_trees` that got, for this
    /// job, the files of another directory on the client (`--root-from`);
    /// the record's `root_from`. A daemon that predates it ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub root_from: Vec<crate::types::RootFrom>,
    /// The roots the caller named with `--root`, absolute, links not
    /// resolved (issue #234): a daemon that hands the job to a node names
    /// them to the client it starts (`crate::server::spill::child_argv`). A
    /// daemon that predates it ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roots: Vec<String>,
    /// Adds what the client measured after the job ended to the record of
    /// an ended remote job, in place of running `argv`. A daemon that
    /// predates it answers "empty command".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amend: Option<Amend>,
    /// `slot warm`: a warm-up job after a merge to `main`. The daemon
    /// answers at once and runs it without the client, at `low`, cancelled
    /// when a job of a session waits for slots; it starts none when the
    /// repository built on it in no job of the last 24 hours, or when a
    /// warm-up of the repository is queued or running. A daemon that
    /// predates it runs `argv` as an ordinary job.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub warm: bool,
    /// `slot --needs <device>`: the devices the job needs (`gpu`), sorted.
    /// The daemon runs it only where each is: here when this host has it,
    /// else on a node that advertises it, and holds one unit of each while
    /// it runs ([`crate::devices`]). A daemon that predates it ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    /// A remote-mode client shows its job on this machine's daemon while it
    /// syncs, waits for and runs on a build server, in place of running
    /// `argv`, which is empty: a daemon that predates it answers "empty
    /// command", and the client goes on without a row. [`TrackUpdate`]
    /// lines follow on the connection; it ends with the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<Track>,
    /// `slot nodes route` and a client whose job the route placed: which
    /// build node a job of a repository goes to now, in place of running
    /// `argv`. The daemon answers a [`Frame::Placed`] and an exit; one that
    /// predates it answers "empty command", and the caller takes the
    /// file's route or keeps its node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<PlaceAsk>,
    /// `slot cancel` of a node's job, after the step on the node: this
    /// daemon polls that node at once, so its list is the node's, and
    /// answers whether the node still lists the job, in place of running
    /// `argv`. Exit 0: it no longer does (`gone on node`); 1: it does; 2:
    /// no such node; 3: the node did not answer. A daemon that predates it
    /// answers "empty command", and the caller keeps the step's answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look: Option<NodeJob>,
}

/// A job of a node, by the node's name and the id the node gave it
/// ([`Request::look`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NodeJob {
    /// Node name, as `cluster.toml` names it.
    pub node: String,
    /// The job's id on that node.
    pub id: i64,
}

/// A question for a node ([`Request::place`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PlaceAsk {
    /// The job's repository, by the name `slot status` shows; `None`
    /// outside a git checkout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// The node the job is queued on; `None` for a new job. With a node,
    /// the answer names another node only while that one has no room and
    /// the other has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Nodes the job waited on before: never an answer.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tried: Vec<String>,
    /// The job's checkout: with `repo`, its tree, whose newest build one
    /// node holds ([`crate::placement::Affinity`]). A daemon that predates
    /// it ignores it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkout: Option<crate::types::Checkout>,
    /// The job's directory: its tree outside a checkout.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    /// With `from`: how long the job has waited since its client started,
    /// ms. A job expects to wait at least as long again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waited_ms: Option<u64>,
}

/// The node a job goes to ([`Frame::Placed`]); an empty `node` is none.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Placed {
    /// Node name, as `cluster.toml` names it.
    pub node: String,
    /// `SLOT_HOST` of the node: the last word of its ssh line.
    pub host: String,
    /// `SLOT_SSH`: the words of its ssh line before the host.
    pub ssh: Vec<String>,
    /// `SLOT_REMOTE`: `slot` on the node.
    pub slot_path: String,
    /// Why it goes there.
    pub why: String,
}

/// The line a client writes on its open connection to take its job back
/// before it starts: the daemon answers [`Frame::Withdrawn`] while the job
/// waits, and nothing once it started. A daemon that predates it reads the
/// line as nothing.
pub const WITHDRAW: &str = "withdraw";

/// The job a remote-mode client shows ([`Request::track`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Track {
    /// The job's command.
    pub argv: Vec<String>,
    /// The build server's ssh host.
    pub host: String,
    /// The id of a job this daemon handed to a node, whose client this is:
    /// that job shows the phase, no row of its own is made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<i64>,
    /// The phase it starts in ([`crate::types::Job::phase`]).
    #[serde(default)]
    pub phase: String,
    /// The route placed the job, and its client moves it to another node
    /// with room while it waits; `false` for a node its caller pinned.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub movable: bool,
    /// Why the route placed the job on its node (`SLOT_PLACED_WHY`); the
    /// row's `placement`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub placement: String,
}

/// A line a tracking client sends after its [`Track`] request.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TrackUpdate {
    /// What the client does now ([`crate::types::Job::phase`]).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub phase: String,
    /// Bytes the client read so far while it syncs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_bytes: Option<u64>,
    /// The job started on the server.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub started: bool,
    /// The job ended with this code; the last line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    /// The job moved to the build server with this ssh host.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub host: String,
    /// With `host`: why it moved there; the row's `placement`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub placement: String,
    /// With `exit`: the CPU time the job used on its server, ms
    /// ([`Frame::Used`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_ms: Option<u64>,
    /// With `exit`: the job's peak resident memory there, bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peak_rss: Option<u64>,
    /// The client waits before its sync for a root of the job on its node
    /// ([`crate::track::Tracker::root_wait`]): the row's `wait_reason`, of
    /// the kind [`crate::waits::ROOT`], until the next line with a phase.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub root_wait: String,
}

/// What a client adds to the record of a remote job after it ended
/// ([`Request::amend`]).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Amend {
    /// The job's id on the server, from its `start` frame.
    pub id: i64,
    /// Milliseconds the products and `--fetch` paths took to come back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub back_ms: Option<u64>,
}

impl Request {
    /// The open-file limit the client asks for its job: none for a remote
    /// request, whose job runs with the build server's limit.
    pub fn job_nofile(&self) -> Option<FileLimit> {
        self.workspace.is_none().then_some(self.nofile).flatten()
    }
}

/// An open-file limit (`RLIMIT_NOFILE`, `ulimit -n`); `u64::MAX` is
/// unlimited.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileLimit {
    /// The soft limit, the one in force.
    #[serde(default)]
    pub soft: u64,
    /// The hard limit, the most the soft one may be raised to.
    #[serde(default)]
    pub hard: u64,
}

/// `unlimited` for `u64::MAX`, else the number.
fn limit_text(v: u64) -> String {
    if v == u64::MAX {
        "unlimited".into()
    } else {
        v.to_string()
    }
}

impl FileLimit {
    fn from_rlimit(r: rustix::process::Rlimit) -> Self {
        Self {
            soft: r.current.unwrap_or(u64::MAX),
            hard: r.maximum.unwrap_or(u64::MAX),
        }
    }

    fn rlimit(self) -> rustix::process::Rlimit {
        let v = |x: u64| (x != u64::MAX).then_some(x);
        rustix::process::Rlimit {
            current: v(self.soft),
            maximum: v(self.hard),
        }
    }

    /// This process's open-file limit.
    pub fn of_this_process() -> Self {
        Self::from_rlimit(rustix::process::getrlimit(
            rustix::process::Resource::Nofile,
        ))
    }

    /// Makes this the open-file limit of this process; its children
    /// inherit it from then on.
    pub fn set_for_this_process(self) -> std::io::Result<()> {
        rustix::process::setrlimit(rustix::process::Resource::Nofile, self.rlimit())
            .map_err(Into::into)
    }

    /// `SOFT:HARD`, `unlimited` for either: the value of `slot __exec
    /// --nofile`.
    pub fn arg(self) -> String {
        format!("{}:{}", limit_text(self.soft), limit_text(self.hard))
    }

    /// Reads [`FileLimit::arg`].
    pub fn parse(s: &str) -> Result<Self, String> {
        let one = |v: &str| match v {
            "unlimited" => Ok(u64::MAX),
            _ => v
                .parse::<u64>()
                .map_err(|_| format!("`{v}` is not a number of files or `unlimited`")),
        };
        let (soft, hard) = s
            .split_once(':')
            .ok_or_else(|| format!("`{s}` is not SOFT:HARD"))?;
        let l = Self {
            soft: one(soft)?,
            hard: one(hard)?,
        };
        if l.soft > l.hard {
            return Err(format!("`{s}`: the soft limit is above the hard limit"));
        }
        Ok(l)
    }

    /// `slot __exec`: makes this the open-file limit of this process, then
    /// executes `program` with `args` in its place, under the name `arg0`.
    /// The pid, the process group and the environment stay, so the daemon
    /// sees the job's own program from here on. Returns only when the
    /// program could not be executed: the code to exit with.
    pub fn exec(
        self,
        arg0: &std::ffi::OsStr,
        program: &std::ffi::OsStr,
        args: &[std::ffi::OsString],
    ) -> i32 {
        use std::os::unix::process::CommandExt as _;
        if let Err(e) = self.set_for_this_process() {
            eprintln!("slot: open-file limit {} not set: {e}", self.arg());
        }
        let e = std::process::Command::new(program)
            .arg0(arg0)
            .args(args)
            .exec();
        eprintln!("slot: {}: {e}", arg0.to_string_lossy());
        127
    }

    /// The limit a job of a caller with this limit gets from a daemon whose
    /// own hard limit is `daemon_hard`: the caller's, capped at
    /// `daemon_hard`. With the warning to print when the caller's soft limit
    /// is above it.
    pub fn for_job(self, daemon_hard: u64) -> (Self, Option<String>) {
        let hard = self.hard.min(daemon_hard);
        let soft = self.soft.min(hard);
        let warning = (self.soft > daemon_hard).then(|| {
            format!(
                "open files: the caller's limit is {}, the daemon's hard limit is {}: the job gets {}",
                limit_text(self.soft),
                limit_text(daemon_hard),
                limit_text(soft)
            )
        });
        (Self { soft, hard }, warning)
    }
}

/// A repository synced to the server.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Workspace {
    /// Stable id: hash of client host and repository root.
    pub id: String,
    /// Working directory relative to the repository root.
    pub rel_cwd: String,
    /// Repository root on the client, for path rewriting.
    pub client_root: String,
    /// Mirrored at `client_root` itself, not under the workspace root
    /// (`SLOT_REMOTE_SAME_PATH`); the server admits it only under a
    /// `--same-path-root`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub same_path: bool,
    /// A same-path job's target directory, the client's own absolute path
    /// (below a `--same-path-root`); empty keeps cargo's default there.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target_dir: String,
    /// `target_dir` is the directory cargo resolves by itself in this tree:
    /// the caller set no `CARGO_TARGET_DIR` and no cargo configuration
    /// names another. The server then exports no `CARGO_TARGET_DIR`, so
    /// the jobs of two trees carry the same `CARGO_*` variables, and it
    /// still records `target_dir`. `false` from a client older than this
    /// field: the variable is exported, as before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub target_default: bool,
    /// The client reads [`Frame::Start`]'s `view_target`. A daemon with a
    /// tree view (`crate::view`) runs a cargo job there only when this is
    /// set: such a job builds into a directory of its own, and a client
    /// older than this field would fetch its products from `target_dir`,
    /// which the job did not build. A daemon that predates it ignores it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reads_view_target: bool,
}

/// One server message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Frame {
    /// Standard output bytes.
    Out {
        /// Bytes as text; invalid UTF-8 is replaced.
        b: String,
    },
    /// Standard error bytes.
    Err {
        /// Bytes as text; invalid UTF-8 is replaced.
        b: String,
    },
    /// The job's process started. A client that loses the connection
    /// before this frame knows the command never ran. Clients older than
    /// 0.3.1 ignore it.
    Start {
        /// Job id.
        #[serde(default)]
        id: i64,
        /// For a synced workspace: the job's target directory on the server
        /// (`CARGO_TARGET_DIR`), where `slot --fetch target/…` reads from.
        /// Empty for local jobs and from daemons older than 0.8.0.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        target_dir: String,
        /// For a job in a tree view: where it built on the server,
        /// `crate::view::TARGET` in `target_dir`. Its output names
        /// `target_dir`; `slot --fetch target/…` and the products read from
        /// here. Empty for every other job and from an older daemon.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        view_target: String,
        /// For a synced cargo job: what its target directory held when it
        /// queued, the record's `seeded_from`. Absent for other jobs and
        /// from an older daemon.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seeded_from: Option<String>,
    },
    /// A message from the daemon for the client's stderr.
    Info {
        /// The message.
        msg: String,
    },
    /// The job ended.
    Exit {
        /// Exit code; 128 + signal for a signalled process.
        code: i32,
    },
    /// The job did not start on this server and goes back to the client,
    /// which runs it on its own machine's daemon. Sent only to a client
    /// whose request set `fetch_once`, after its fetch failed.
    Fallback {
        /// Why, for the client's stderr.
        msg: String,
    },
    /// The answer to [`Request::place`].
    Placed(Placed),
    /// What a job synced from another host used here, sent before its
    /// [`Frame::Exit`]: its client adds it to the record of the job on its
    /// own machine. A client that predates it skips the line.
    Used {
        /// CPU time of the job's tree plus compile-server work, ms.
        cpu_ms: u64,
        /// Highest sampled resident memory, bytes.
        peak_rss: u64,
    },
    /// The job left the queue on the client's [`WITHDRAW`] line before it
    /// started; the client sends it to another node.
    Withdrawn {
        /// Why, for the client's stderr.
        msg: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_from_an_older_client_has_no_job_tokens() {
        let r: Request = serde_json::from_str(r#"{"argv":["sh","build.sh"],"env":[]}"#).unwrap();
        assert_eq!(r.tokens, None);
        assert_eq!(r.checkout, None);
        let line = serde_json::to_string(&r).unwrap();
        assert!(!line.contains("tokens"), "{line}");
        let r = Request {
            tokens: Some(4),
            ..r
        };
        let back: Request = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back.tokens, Some(4));
    }

    /// A client older than `target_default` sends none: the server reads
    /// `false` and exports the target directory as before. A newer client
    /// sends the field only when it is true.
    #[test]
    fn a_workspace_from_an_older_client_names_no_default_target() {
        let old = r#"{"id":"a1","rel_cwd":".","client_root":"/w/r","same_path":true,"target_dir":"/w/r/target"}"#;
        let ws: Workspace = serde_json::from_str(old).unwrap();
        assert!(!ws.target_default);
        assert!(!ws.reads_view_target, "no tree view for an older client");
        assert_eq!(serde_json::to_string(&ws).unwrap(), old);
        let new = Workspace {
            target_default: true,
            ..ws
        };
        let line = serde_json::to_string(&new).unwrap();
        assert!(line.ends_with(r#","target_default":true}"#), "{line}");
        assert_eq!(serde_json::from_str::<Workspace>(&line).unwrap(), new);
    }

    #[test]
    fn a_request_from_an_older_client_has_no_priority() {
        use crate::types::Priority;
        let r: Request = serde_json::from_str(r#"{"argv":["sh","build.sh"],"env":[]}"#).unwrap();
        assert_eq!(r.priority, None);
        let line = serde_json::to_string(&r).unwrap();
        assert!(!line.contains("priority"), "{line}");
        let r = Request {
            priority: Some(Priority::Low),
            ..r
        };
        let line = serde_json::to_string(&r).unwrap();
        assert!(line.contains(r#""priority":"low""#), "{line}");
        let back: Request = serde_json::from_str(&line).unwrap();
        assert_eq!(back.priority, Some(Priority::Low));
    }

    #[test]
    fn a_request_from_an_older_client_names_no_time() {
        let r: Request = serde_json::from_str(r#"{"argv":["sh","build.sh"],"env":[]}"#).unwrap();
        assert_eq!(r.timeout_s, None);
        let line = serde_json::to_string(&r).unwrap();
        assert!(!line.contains("timeout_s"), "{line}");
        let r = Request {
            timeout_s: Some(1800),
            ..r
        };
        let line = serde_json::to_string(&r).unwrap();
        assert!(line.contains(r#""timeout_s":1800"#), "{line}");
        let back: Request = serde_json::from_str(&line).unwrap();
        assert_eq!(back.timeout_s, Some(1800));
    }

    #[test]
    fn a_request_from_an_older_client_names_no_open_file_limit() {
        let r: Request = serde_json::from_str(r#"{"argv":["sh","build.sh"],"env":[]}"#).unwrap();
        assert_eq!((r.nofile, r.job_nofile()), (None, None));
        let line = serde_json::to_string(&r).unwrap();
        assert!(!line.contains("nofile"), "{line}");
        let limit = FileLimit {
            soft: 4096,
            hard: 1_000_000,
        };
        let r = Request {
            nofile: Some(limit),
            ..r
        };
        let line = serde_json::to_string(&r).unwrap();
        assert!(
            line.contains(r#""nofile":{"soft":4096,"hard":1000000}"#),
            "{line}"
        );
        let back: Request = serde_json::from_str(&line).unwrap();
        assert_eq!(back.job_nofile(), Some(limit));
        let remote = Request {
            workspace: Some(Workspace::default()),
            ..back
        };
        assert_eq!(remote.job_nofile(), None, "remote: the server's limit");
    }

    #[test]
    fn a_job_gets_the_callers_limit_capped_at_the_daemons_hard_limit() {
        let l = |soft, hard| FileLimit { soft, hard };
        assert_eq!(
            l(1_000_000, 1_000_000).for_job(1_000_000),
            (l(1_000_000, 1_000_000), None)
        );
        assert_eq!(
            l(256, 4096).for_job(1_000_000),
            (l(256, 4096), None),
            "lower than the daemon's: the caller's"
        );
        let (job, warning) = l(2_000_000, 2_000_000).for_job(1_000_000);
        assert_eq!(job, l(1_000_000, 1_000_000));
        assert_eq!(
            warning.as_deref(),
            Some(
                "open files: the caller's limit is 2000000, the daemon's hard limit is 1000000: \
                 the job gets 1000000"
            )
        );
        let (job, warning) = l(u64::MAX, u64::MAX).for_job(524_288);
        assert_eq!(job, l(524_288, 524_288));
        assert!(warning.unwrap().contains("limit is unlimited,"));
        assert_eq!(
            l(8192, u64::MAX).for_job(u64::MAX),
            (l(8192, u64::MAX), None)
        );
    }

    #[test]
    fn the_exec_shim_reads_the_limit_it_is_given() {
        let l = |soft, hard| FileLimit { soft, hard };
        for limit in [l(256, 4096), l(1024, u64::MAX), l(u64::MAX, u64::MAX)] {
            assert_eq!(FileLimit::parse(&limit.arg()), Ok(limit));
        }
        assert_eq!(l(1024, u64::MAX).arg(), "1024:unlimited");
        for bad in ["1024", "a:b", "4096:256", ":1"] {
            assert!(FileLimit::parse(bad).is_err(), "{bad}");
        }
    }
}

//! The host configuration file, `cluster.toml` (`slot.hostconfig` of the
//! specification): the one registry of a host's build nodes. The daemon
//! reads it at start and again at each poll after it changed. Of its tables
//! this module uses `[remote.<name>]`, the remote nodes the daemon polls,
//! and the routing keys `repositories` and `default_node` that `slot nodes
//! route` reads; `[node]`, `[provider.*]` and `[template.*]` are accepted
//! and not yet used. The client reads `never_sync_file` (`never_sync.rs`)
//! and `allow_origins_file` (`allow_origins.rs`) from it. `slot nodes add`
//! and `remove` edit it in place ([`add`], [`remove`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// slot's configuration directory: `$XDG_CONFIG_HOME/slot`, else
/// `~/.config/slot`.
pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map_or_else(
            || {
                std::env::var_os("HOME")
                    .map_or_else(|| PathBuf::from("."), PathBuf::from)
                    .join(".config")
            },
            PathBuf::from,
        );
    base.join("slot")
}

/// Default path: `$XDG_CONFIG_HOME/slot/cluster.toml`, else
/// `~/.config/slot/cluster.toml`.
pub fn default_path() -> PathBuf {
    config_dir().join("cluster.toml")
}

/// The host configuration file a client reads: `SLOT_CLUSTER_FILE`, else
/// [`default_path`]; `None` for `off`.
pub fn client_path() -> Option<PathBuf> {
    match std::env::var_os("SLOT_CLUSTER_FILE").filter(|v| !v.is_empty()) {
        Some(v) if v == "off" => None,
        Some(v) => Some(PathBuf::from(v)),
        None => Some(default_path()),
    }
}

/// One `[remote.<name>]` table (`slot.hostconfig.RemoteNodeTable`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteNodeTable {
    /// The ssh command line that reaches the node, split into words
    /// without a shell.
    pub ssh: String,
    /// Path of `slot` on the node; `slot` when absent.
    #[serde(default)]
    pub slot_path: Option<String>,
    /// End of the node's lease, RFC 3339.
    #[serde(default)]
    pub deadline: Option<String>,
    /// Price per hour, cents.
    #[serde(default)]
    pub price_per_hour_cents: Option<u32>,
    /// Where the node runs.
    #[serde(default)]
    pub location: Option<String>,
    /// The node's machine type.
    #[serde(default)]
    pub machine_type: Option<String>,
    /// Whether the daemon hands queued local jobs that need no device to
    /// the node; `true` when absent. A job that needs a device the node
    /// advertises goes to it either way.
    #[serde(default)]
    pub spill: Option<bool>,
    /// Repositories whose jobs go to the node (`slot nodes route`), by the
    /// name `slot status` shows. A repository listed under several nodes
    /// goes to the one of them with the most free share ([`candidates`]).
    #[serde(default)]
    pub repositories: Vec<String>,
}

/// What the file says about handing local jobs to remote nodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpillConf {
    /// Seconds a job waits in the local queue before it may go to a node.
    pub after_s: u64,
    /// A job whose caller set no `SLOT_SYNC_IGNORED` syncs what git ignores
    /// too, when the daemon hands it to a node and when its caller took the
    /// node's route ([`node_env`]); `spill_sync_ignored`, true when absent.
    pub sync_ignored: bool,
}

impl Default for SpillConf {
    fn default() -> Self {
        Self {
            after_s: 0,
            sync_ignored: true,
        }
    }
}

/// The whole file (`slot.hostconfig.ClusterFile`). Every table is closed:
/// a key the shape does not declare is refused.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClusterFile {
    /// `[node.local]`.
    #[serde(default)]
    pub node: Option<toml::Table>,
    /// `[provider.<name>]`.
    #[serde(default)]
    pub provider: BTreeMap<String, toml::Table>,
    /// `[template.<name>]`.
    #[serde(default)]
    pub template: BTreeMap<String, toml::Table>,
    /// `[remote.<name>]`.
    #[serde(default)]
    pub remote: BTreeMap<String, RemoteNodeTable>,
    /// Seconds a job waits in the local queue before it may go to a
    /// remote node; 0 when absent.
    #[serde(default)]
    pub spill_after_s: Option<u64>,
    /// Whether a job this machine hands to a node, and a job of a caller
    /// that took a node's route (`slot nodes route`), syncs what git ignores
    /// when its caller set no `SLOT_SYNC_IGNORED`; true when absent.
    #[serde(default)]
    pub spill_sync_ignored: Option<bool>,
    /// The never-sync list of remote mode (`never_sync.rs`), an absolute
    /// path; `$XDG_CONFIG_HOME/slot/remote-deny` when absent.
    #[serde(default)]
    pub never_sync_file: Option<String>,
    /// The allow list of remote mode (`allow_origins.rs`), an absolute
    /// path; `$XDG_CONFIG_HOME/slot/remote-allow-origins` when absent.
    #[serde(default)]
    pub allow_origins_file: Option<String>,
    /// The node of every repository no `[remote.<name>]` entry lists.
    #[serde(default)]
    pub default_node: Option<String>,
}

/// A remote node of the file, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteNode {
    /// Node name.
    pub name: String,
    /// The ssh command, as words.
    pub ssh: Vec<String>,
    /// The table as written.
    pub table: RemoteNodeTable,
}

impl RemoteNode {
    /// The node's host, as a client names it in `SLOT_HOST`: the last word
    /// of its ssh line, when a command stands before it
    /// ([`assignments_why`]).
    pub fn host(&self) -> Option<&str> {
        let (host, ssh) = self.ssh.split_last()?;
        (!ssh.is_empty()).then_some(host.as_str())
    }

    /// The command that runs the `state` step on the node.
    pub fn state_command(&self) -> Vec<String> {
        let mut argv = self.ssh.clone();
        argv.push(
            self.table
                .slot_path
                .clone()
                .unwrap_or_else(|| "slot".to_string()),
        );
        argv.push("state".to_string());
        argv
    }

    /// The command that runs the `output` step on the node: the kept
    /// output of its job `id` from chunk `from` on.
    pub fn output_command(&self, id: i64, from: u64) -> Vec<String> {
        let mut argv = self.state_command();
        argv.pop();
        argv.extend(["output".to_string(), id.to_string(), from.to_string()]);
        argv
    }

    /// The command that runs the `priority-rule` step on the node: the
    /// rule for repositories `pattern` gets `level`, or with `None` is
    /// removed. An error for a pattern [`crate::shell`] would refuse.
    pub fn priority_command(
        &self,
        pattern: &str,
        level: Option<crate::types::Priority>,
    ) -> Result<Vec<String>, String> {
        if !crate::shell::rule_pattern(pattern) {
            return Err(format!("`{pattern}`: not a pattern a node takes"));
        }
        let mut argv = self.state_command();
        argv.pop();
        argv.push("priority-rule".to_string());
        // The node splits words as a shell does: a glob goes quoted.
        argv.push(if pattern.contains('*') {
            format!("'{pattern}'")
        } else {
            pattern.to_string()
        });
        argv.push(
            level
                .map_or("unset", crate::types::Priority::as_str)
                .to_string(),
        );
        Ok(argv)
    }

    /// The command that runs the `history-reset` step on the node: the
    /// request as one word the node's forced command takes
    /// ([`crate::history_reset::step_word`]). An error for a request the
    /// node would refuse.
    pub fn history_reset_command(
        &self,
        req: &crate::history_reset::Request,
    ) -> Result<Vec<String>, String> {
        let word = crate::history_reset::step_word(req)?;
        let mut argv = self.state_command();
        argv.pop();
        argv.extend([crate::history_reset::STEP.to_string(), word]);
        Ok(argv)
    }

    /// The command that runs the `cancel` step on the node for its job
    /// `id`: the node daemon ends the job as its client going away would.
    pub fn cancel_command(&self, id: i64) -> Vec<String> {
        let mut argv = self.state_command();
        argv.pop();
        argv.extend(["cancel".to_string(), id.to_string()]);
        argv
    }

    /// The command that runs the `forget` step on the node for `path`,
    /// quoted for the node's forced command, which splits words as a shell
    /// does: a path of letters, digits and `/._-` as it is, any other in
    /// single quotes. An error for a path with a single quote or a control
    /// character, which no quoting carries.
    pub fn forget_command(&self, path: &str) -> Result<Vec<String>, String> {
        if path.is_empty() || path.chars().any(|c| c == '\'' || c.is_control()) {
            return Err(format!(
                "`{path}`: a path with a quote or a control character cannot be sent"
            ));
        }
        let plain = path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c));
        let mut argv = self.state_command();
        argv.pop();
        argv.push("forget".to_string());
        argv.push(if plain {
            path.to_string()
        } else {
            format!("'{path}'")
        });
        Ok(argv)
    }
}

/// Parses the file's text into its remote nodes, in name order.
pub fn parse(text: &str) -> Result<Vec<RemoteNode>, String> {
    parse_all(text).map(|(nodes, _)| nodes)
}

/// Parses the file's text into its remote nodes, in name order, and its
/// spill settings.
pub fn parse_all(text: &str) -> Result<(Vec<RemoteNode>, SpillConf), String> {
    parse_registry(text).map(|r| (r.nodes, r.spill))
}

/// The file's build nodes and what routes a repository to one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Registry {
    /// The `[remote.<name>]` entries, in name order.
    pub nodes: Vec<RemoteNode>,
    /// The spill settings.
    pub spill: SpillConf,
    /// The node of every repository no entry lists.
    pub default_node: Option<String>,
}

/// Parses the file's text into its registry. A repository may be listed
/// under several nodes: its jobs go to the one of them with room
/// ([`candidates`]).
pub fn parse_registry(text: &str) -> Result<Registry, String> {
    let file: ClusterFile = toml::from_str(text).map_err(|e| e.to_string())?;
    let spill = SpillConf {
        after_s: file.spill_after_s.unwrap_or(0),
        sync_ignored: file.spill_sync_ignored.unwrap_or(true),
    };
    let mut out = Vec::new();
    for (name, table) in &file.remote {
        if name.is_empty() || name == crate::types::LOCAL_NODE {
            return Err(format!("[remote.{name}]: the name `{name}` is taken"));
        }
        let ssh =
            crate::shell::split(&table.ssh).map_err(|e| format!("[remote.{name}] ssh: {e}"))?;
        if ssh.is_empty() {
            return Err(format!("[remote.{name}] ssh: empty command"));
        }
        if let Some(d) = &table.deadline
            && time::OffsetDateTime::parse(d, &time::format_description::well_known::Rfc3339)
                .is_err()
        {
            return Err(format!("[remote.{name}] deadline: `{d}` is not RFC 3339"));
        }
        if table.repositories.iter().any(String::is_empty) {
            return Err(format!("[remote.{name}] repositories: an empty name"));
        }
        out.push(RemoteNode {
            name: name.clone(),
            ssh,
            table: table.clone(),
        });
    }
    Ok(Registry {
        nodes: out,
        spill,
        default_node: file.default_node,
    })
}

/// The node a job of repository `repo` goes to by the file alone: the
/// first entry whose `repositories` lists it, else `default_node`. `None`
/// is a directory outside a git checkout: it goes to `default_node`. The
/// daemon places a job on the node with the most free share of
/// [`candidates`]; this is the answer when no daemon answers.
pub fn route<'a>(reg: &'a Registry, repo: Option<&str>) -> Result<&'a RemoteNode, String> {
    let listed = repo.and_then(|r| {
        reg.nodes
            .iter()
            .find(|n| n.table.repositories.iter().any(|x| x == r))
    });
    if let Some(n) = listed {
        return Ok(n);
    }
    let Some(name) = reg.default_node.as_deref() else {
        return Err(match repo {
            Some(r) => {
                format!("no node for repository `{r}`: no entry lists it and no default_node")
            }
            None => "no node: not in a git checkout and no default_node".to_string(),
        });
    };
    reg.nodes
        .iter()
        .find(|n| n.name == name)
        .ok_or_else(|| format!("default_node `{name}` has no [remote.{name}] entry"))
}

/// The nodes a job of repository `repo` may go to, by the file: first the
/// routed ones, every entry whose `repositories` lists it (else the
/// `default_node`); then the ones that take other repositories' jobs when
/// those have no room, the `default_node` and every node without `spill =
/// false`. Each node once, in the file's name order within each group.
pub fn candidates<'a>(reg: &'a Registry, repo: Option<&str>) -> Candidates<'a> {
    let mut routed: Vec<&RemoteNode> = repo
        .map(|r| {
            reg.nodes
                .iter()
                .filter(|n| n.table.repositories.iter().any(|x| x == r))
                .collect()
        })
        .unwrap_or_default();
    let default = reg
        .default_node
        .as_deref()
        .and_then(|d| reg.nodes.iter().find(|n| n.name == d));
    if routed.is_empty() {
        routed.extend(default);
    }
    let overflow = reg
        .nodes
        .iter()
        .filter(|n| default.is_some_and(|d| d.name == n.name) || n.table.spill != Some(false))
        .filter(|n| !routed.iter().any(|r| r.name == n.name))
        .collect();
    Candidates { routed, overflow }
}

/// The nodes of [`candidates`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidates<'a> {
    /// The nodes the repository is routed to.
    pub routed: Vec<&'a RemoteNode>,
    /// The nodes that take its jobs when no routed node has room.
    pub overflow: Vec<&'a RemoteNode>,
}

/// `word` as one shell word: as it is when it needs no quotes, else in
/// single quotes.
fn sh_quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./:=@%+,".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// Set by `slot nodes route` to the node it placed the job on: a client
/// whose `SLOT_NODE` is that node may move its queued job to another node
/// with room. Empty for a node the caller pinned (its own `SLOT_NODE`).
pub const PLACED_ENV: &str = "SLOT_PLACED";

/// Set by `slot nodes route` beside [`PLACED_ENV`]: why the daemon placed
/// the job on that node ([`crate::placement::Why`]), shown on the job's row
/// as its `placement`. Empty when the file's route or the caller chose it.
pub const PLACED_WHY_ENV: &str = "SLOT_PLACED_WHY";

/// The mode a job runs in on a node of the registry, as the variable and
/// the value its client reads: at the path its tree has on this machine
/// (`SLOT_REMOTE_SAME_PATH=1`), so a path into the tree holds on both
/// machines and a build lands in the tree's own target directory. It is one
/// definition for both ways to a node ([`node_env`]): the daemon sets it for
/// the client of a job it hands over, and `slot nodes route` exports it.
///
/// Up to 0.65.2 the route named the node's host, ssh command and `slot`
/// and not the mode. The job of a caller that took the route itself (`eval
/// "$(slot nodes route)"`) was then mirrored under the node's workspace
/// root and got a target directory in the node's cache, while the same job
/// through the daemon ran at its own path, and no line of either said which
/// it was: the node writes the client's path for the mirror's in a job's
/// output.
pub const NODE_MODE: (&str, &str) = ("SLOT_REMOTE_SAME_PATH", "1");

/// What the client of a job reads to send the job to a node of the registry
/// and to run it there as every job of a node runs, as variables with their
/// values, in the order `slot nodes route` prints them: `SLOT_HOST` (`host`,
/// the last word of the node's ssh line), `SLOT_SSH` (`ssh`, the words
/// before it), `SLOT_REMOTE` (`remote`, `slot` on the node), the mode
/// ([`NODE_MODE`]) and, when the host's `spill_sync_ignored` is on
/// (`sync_ignored`) and the job's caller set no `SLOT_SYNC_IGNORED` of its
/// own (`callers`, the value in its environment), `SLOT_SYNC_IGNORED=1`:
/// the job's sync then sends what git ignores too.
///
/// It is the one list for both ways to a node. The daemon adds it to the
/// environment of the client of a job it hands over
/// ([`crate::server::spill::child_env`]), and `slot nodes route` prints and
/// exports it ([`assignments_why`]). So the job of a caller that took the
/// route (`eval "$(slot nodes route)"`) runs where a handed job runs and
/// sends what one sends, and a variable added here reaches both.
///
/// Up to 0.65.2 each way had its own list. The route's had no sync mode:
/// the job of a shell that had evaluated it read on the node what an
/// earlier sync had left of a file git ignores, or found none, while the
/// same job through the daemon read the file as it was here.
pub fn node_env(
    host: &str,
    ssh: &[String],
    remote: &str,
    sync_ignored: bool,
    callers: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut env = vec![
        ("SLOT_HOST", host.to_string()),
        ("SLOT_SSH", ssh.join(" ")),
        ("SLOT_REMOTE", remote.to_string()),
        (NODE_MODE.0, NODE_MODE.1.to_string()),
    ];
    if sync_ignored && callers.is_none() {
        env.push((crate::sync::SYNC_IGNORED_ENV, "1".to_string()));
    }
    env
}

/// What a client needs to send a job to `node`, as shell assignments for
/// `eval`: `SLOT_NODE` (the entry's name), the node's settings of a job's
/// client ([`node_env`]: `SLOT_HOST`, the last word of its ssh line,
/// `SLOT_SSH`, the words before it, `SLOT_REMOTE`, `slot` on the node, and
/// `SLOT_REMOTE_SAME_PATH=1`; no sync mode here, see [`assignments_why`]),
/// `SLOT_NODE_END` (its deadline, Unix seconds; empty without one, so a
/// value of an earlier `eval` is cleared), `SLOT_PLACED` (the node's name
/// when the route placed the job, empty when the caller pinned it),
/// `SLOT_PLACED_WHY` (why the daemon placed it there, empty without one),
/// `SLOT_NODE_VERSION` (empty here), then an `export` line of all but
/// `SLOT_NODE_VERSION`. Refused for an ssh line without a word before the
/// host, or with a word a client could not split again.
pub fn assignments(node: &RemoteNode, placed: bool) -> Result<String, String> {
    assignments_why(node, placed, "", "", false, None)
}

/// Set by `slot nodes route`: the slot version the node's daemon runs, its
/// own build as it answered this machine's daemon; empty without an answer.
/// Not exported: it says what the node runs and is no setting of a job.
pub const NODE_VERSION_ENV: &str = "SLOT_NODE_VERSION";

/// [`assignments`] with `why` as `SLOT_PLACED_WHY`, `version` as
/// [`NODE_VERSION_ENV`] and the host's sync mode: with `sync_ignored` (its
/// `spill_sync_ignored`) and no `SLOT_SYNC_IGNORED` of the caller's own
/// (`callers`), `SLOT_SYNC_IGNORED=1` is assigned and exported after the
/// mode, as the daemon sets it for a job it hands to the node; else the
/// variable is not named, and a caller's own value stays.
pub fn assignments_why(
    node: &RemoteNode,
    placed: bool,
    why: &str,
    version: &str,
    sync_ignored: bool,
    callers: Option<&str>,
) -> Result<String, String> {
    use std::fmt::Write as _;
    let name = &node.name;
    let (host, ssh) = node
        .ssh
        .split_last()
        .filter(|(_, ssh)| !ssh.is_empty())
        .ok_or_else(|| format!("[remote.{name}] ssh: no command before the host"))?;
    if let Some(w) = ssh.iter().find(|w| w.contains(char::is_whitespace)) {
        return Err(format!("[remote.{name}] ssh: the word `{w}` holds a space"));
    }
    let remote = node.table.slot_path.as_deref().unwrap_or("slot");
    let end = match &node.table.deadline {
        Some(d) => time::OffsetDateTime::parse(d, &time::format_description::well_known::Rfc3339)
            .map_err(|_| format!("[remote.{name}] deadline: `{d}` is not RFC 3339"))?
            .unix_timestamp()
            .to_string(),
        None => String::new(),
    };
    let mut out = String::new();
    let _ = writeln!(out, "SLOT_NODE={}", sh_quote(name));
    let env = node_env(host, ssh, remote, sync_ignored, callers);
    for (key, value) in &env {
        let _ = writeln!(out, "{key}={}", sh_quote(value));
    }
    let _ = writeln!(out, "SLOT_NODE_END={end}");
    let placed = if placed {
        sh_quote(name)
    } else {
        String::new()
    };
    let _ = writeln!(out, "{PLACED_ENV}={placed}");
    let why = if why.is_empty() {
        String::new()
    } else {
        sh_quote(why)
    };
    let _ = writeln!(out, "{PLACED_WHY_ENV}={why}");
    let version = if version.is_empty() {
        String::new()
    } else {
        sh_quote(version)
    };
    let _ = writeln!(out, "{NODE_VERSION_ENV}={version}");
    let names: Vec<&str> = env.iter().map(|(key, _)| *key).collect();
    let _ = writeln!(
        out,
        "export SLOT_NODE {} SLOT_NODE_END SLOT_PLACED SLOT_PLACED_WHY",
        names.join(" ")
    );
    Ok(out)
}

/// `slot nodes route` by the file's text alone: the assignments of the node
/// a job in `dir` goes to. The repository is the one `slot status` names:
/// the directory of the checkout's common git directory.
pub fn route_in(text: &str, dir: &Path) -> Result<String, String> {
    route_with(text, dir, None, None, |_| None, |_| String::new())
}

/// `slot nodes route`: the assignments of the node a job in `dir` goes to.
/// A node the caller pinned (`pin`, its own `SLOT_NODE`) is the answer as
/// it is, and the job is not marked placed: it never moves. Else the node
/// `place` names for the job's repository and tree (the daemon's
/// placement, by the nodes' last answers and records), with its reason,
/// when the file has it; else the file's route. `version` names the slot
/// version the chosen node's daemon runs ([`NODE_VERSION_ENV`]). The sync
/// mode is the file's `spill_sync_ignored` unless the caller has a
/// `SLOT_SYNC_IGNORED` of its own (`callers`), as for a job the daemon
/// hands to the node ([`node_env`]).
pub fn route_with(
    text: &str,
    dir: &Path,
    pin: Option<&str>,
    callers: Option<&str>,
    place: impl FnOnce(crate::proto::PlaceAsk) -> Option<crate::proto::Placed>,
    version: impl FnOnce(&str) -> String,
) -> Result<String, String> {
    let reg = parse_registry(text)?;
    let ignored = reg.spill.sync_ignored;
    if let Some(name) = pin {
        let node = reg
            .nodes
            .iter()
            .find(|n| n.name == name)
            .ok_or_else(|| format!("SLOT_NODE `{name}` has no [remote.{name}] entry"))?;
        return assignments_why(node, false, "", &version(&node.name), ignored, callers);
    }
    let (repo, checkout) = crate::client::git_tree(dir);
    let ask = crate::proto::PlaceAsk {
        repo: repo.clone(),
        checkout,
        cwd: dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let placed =
        place(ask).and_then(|p| Some((reg.nodes.iter().find(|n| n.name == p.node)?, p.why)));
    let (node, why) = match placed {
        Some((node, why)) => (node, why),
        None => (route(&reg, repo.as_deref())?, String::new()),
    };
    assignments_why(node, true, &why, &version(&node.name), ignored, callers)
}

/// The node a caller pinned: its `SLOT_NODE` when that is not the node an
/// earlier route placed the job on (`SLOT_PLACED`).
pub fn pinned_node(node: Option<&str>, placed: Option<&str>) -> Option<String> {
    let node = node.filter(|n| !n.is_empty())?;
    (placed != Some(node)).then(|| node.to_string())
}

/// `slot nodes list`: one line per registered node with its state in the
/// daemon's `rows` (`-` when the daemon did not answer or does not show
/// it yet), whether it takes queued local jobs, whether it is the default,
/// and its repositories.
pub fn render_list(reg: &Registry, rows: &[crate::types::Node]) -> String {
    use std::fmt::Write as _;
    if reg.nodes.is_empty() {
        return "no build node registered\n".to_string();
    }
    let mut out = format!(
        "{:<20} {:<8} {:<5} {:<7} {}\n",
        "node", "state", "spill", "default", "repositories"
    );
    for n in &reg.nodes {
        let state = rows
            .iter()
            .find(|r| r.node_id == n.name)
            .map_or_else(|| "-".to_string(), |r| format!("{:?}", r.state));
        let yes = |b: bool| if b { "yes" } else { "no" };
        let _ = writeln!(
            out,
            "{:<20} {:<8} {:<5} {:<7} {}",
            n.name,
            state,
            yes(n.table.spill != Some(false)),
            yes(reg.default_node.as_deref() == Some(n.name.as_str())),
            n.table.repositories.join(", ")
        );
    }
    if let Some(d) = &reg.default_node
        && !reg.nodes.iter().any(|n| &n.name == d)
    {
        let _ = writeln!(out, "default_node `{d}` has no [remote.{d}] entry");
    }
    out
}

/// Writes `text` to `path` in one step: a new file beside it, then a
/// rename, so a reader sees the old file or the new one.
pub fn write(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// A node `slot nodes add` writes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewNode {
    /// Node name.
    pub name: String,
    /// The ssh command line.
    pub ssh: String,
    /// Path of `slot` on the node.
    pub slot_path: Option<String>,
    /// End of the node's lease, RFC 3339.
    pub deadline: Option<String>,
    /// Price per hour, cents.
    pub price_per_hour_cents: Option<u32>,
    /// Whether the daemon hands queued local jobs to the node.
    pub spill: Option<bool>,
    /// Repositories routed to the node.
    pub repositories: Vec<String>,
    /// Whether the node becomes `default_node`.
    pub default: bool,
}

/// `text` parsed for an edit: refused unless it is a valid file.
fn editable(text: &str) -> Result<(Registry, toml_edit::DocumentMut), String> {
    let reg = parse_registry(text)?;
    let doc = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| e.to_string())?;
    Ok((reg, doc))
}

/// The `[remote]` table of `doc`, made when the file has none.
fn remote_table(doc: &mut toml_edit::DocumentMut) -> Result<&mut dyn toml_edit::TableLike, String> {
    if doc.get("remote").is_none() {
        let mut t = toml_edit::Table::new();
        t.set_implicit(true);
        doc.insert("remote", toml_edit::Item::Table(t));
    }
    doc.get_mut("remote")
        .and_then(toml_edit::Item::as_table_like_mut)
        .ok_or_else(|| "remote: not a table".to_string())
}

/// Takes out each node's `repositories = []`: a node without repositories
/// has no key.
fn drop_empty_repositories(remote: &mut dyn toml_edit::TableLike) {
    for (_, item) in remote.iter_mut() {
        if let Some(t) = item.as_table_like_mut()
            && t.get("repositories")
                .and_then(toml_edit::Item::as_array)
                .is_some_and(toml_edit::Array::is_empty)
        {
            t.remove("repositories");
        }
    }
}

/// `text` with the node `n` added as a `[remote.<name>]` entry at the end,
/// each repository of `n` taken out of the entry that listed it, and
/// `default_node` set when `n.default`. The rest of the text stays as it
/// was. Refused for a text that is not a valid file, a name that is taken
/// or not lower-case letters, digits and `-`, and an entry the file would
/// then refuse.
pub fn add(text: &str, n: &NewNode) -> Result<String, String> {
    let (reg, mut doc) = editable(text)?;
    let name = n.name.as_str();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(format!(
            "node name `{name}`: lower-case letters, digits and `-`"
        ));
    }
    if name == crate::types::LOCAL_NODE || reg.nodes.iter().any(|x| x.name == name) {
        return Err(format!("node `{name}` is already registered"));
    }
    let remote = remote_table(&mut doc)?;
    for (_, item) in remote.iter_mut() {
        if let Some(list) = item
            .as_table_like_mut()
            .and_then(|t| t.get_mut("repositories"))
            .and_then(toml_edit::Item::as_array_mut)
        {
            list.retain(|v| {
                v.as_str()
                    .is_none_or(|r| !n.repositories.iter().any(|x| x == r))
            });
        }
    }
    drop_empty_repositories(remote);
    let mut t = toml_edit::Table::new();
    t.insert("ssh", toml_edit::value(n.ssh.as_str()));
    if let Some(p) = &n.slot_path {
        t.insert("slot_path", toml_edit::value(p.as_str()));
    }
    if let Some(d) = &n.deadline {
        t.insert("deadline", toml_edit::value(d.as_str()));
    }
    if let Some(c) = n.price_per_hour_cents {
        t.insert("price_per_hour_cents", toml_edit::value(i64::from(c)));
    }
    if let Some(s) = n.spill {
        t.insert("spill", toml_edit::value(s));
    }
    if !n.repositories.is_empty() {
        let list: toml_edit::Array = n.repositories.iter().map(String::as_str).collect();
        t.insert("repositories", toml_edit::value(list));
    }
    remote.insert(name, toml_edit::Item::Table(t));
    if n.default {
        doc.insert("default_node", toml_edit::value(name));
    }
    let out = doc.to_string();
    parse_registry(&out)?;
    Ok(out)
}

/// `text` without the `[remote.<name>]` entry, and without `default_node`
/// when it named the node. Refused for a text that is not a valid file and
/// a name it has no entry for.
pub fn remove(text: &str, name: &str) -> Result<String, String> {
    let (reg, mut doc) = editable(text)?;
    if !reg.nodes.iter().any(|x| x.name == name) {
        return Err(format!("no node `{name}` is registered"));
    }
    let remote = remote_table(&mut doc)?;
    remote.remove(name);
    drop_empty_repositories(remote);
    if reg.default_node.as_deref() == Some(name) {
        doc.remove("default_node");
    }
    let out = doc.to_string();
    parse_registry(&out)?;
    Ok(out)
}

/// Reads the file at `path`: no file is no remote node.
pub fn load(path: &Path) -> Result<Vec<RemoteNode>, String> {
    load_all(path).map(|(nodes, _)| nodes)
}

/// Reads the file at `path` with its spill settings: no file is no
/// remote node.
pub fn load_all(path: &Path) -> Result<(Vec<RemoteNode>, SpillConf), String> {
    load_registry(path).map(|r| (r.nodes, r.spill))
}

/// Reads the file at `path` into its registry: no file is no remote node.
pub fn load_registry(path: &Path) -> Result<Registry, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_registry(&text).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Registry::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Whether node `name` is held by a hold file beside the cluster file in
/// `dir`: `node-hold` holds every node, `node-hold.<name>` the one. The
/// host's wrapper keeps the jobs of a held node waiting; placement sends
/// no job to it.
pub fn held(dir: &Path, name: &str) -> bool {
    dir.join("node-hold").exists() || dir.join(format!("node-hold.{name}")).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
[node.local]
cpu_percent = 50

[remote.build-1]
ssh = "ssh -o BatchMode=yes build-1.example"
slot_path = "/opt/slot/bin/slot"
deadline = "2030-01-01T12:00:00Z"
price_per_hour_cents = 250
location = "region-a"
machine_type = "64-vcpu"

[remote.build-2]
ssh = "ssh build-2.example"
"#;

    #[test]
    fn remote_tables_are_read_in_name_order() {
        let nodes = parse(EXAMPLE).unwrap();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].name, "build-1");
        assert_eq!(
            nodes[0].state_command(),
            [
                "ssh",
                "-o",
                "BatchMode=yes",
                "build-1.example",
                "/opt/slot/bin/slot",
                "state"
            ]
        );
        assert_eq!(nodes[0].table.price_per_hour_cents, Some(250));
        assert_eq!(
            nodes[1].state_command(),
            ["ssh", "build-2.example", "slot", "state"]
        );
        assert_eq!(
            nodes[1].output_command(7, 12),
            ["ssh", "build-2.example", "slot", "output", "7", "12"]
        );
        assert_eq!(
            nodes[1].cancel_command(7),
            ["ssh", "build-2.example", "slot", "cancel", "7"]
        );
        assert_eq!(
            nodes[1].forget_command("/srv/u/src/a-b_c.d"),
            Ok(vec![
                "ssh".to_string(),
                "build-2.example".into(),
                "slot".into(),
                "forget".into(),
                "/srv/u/src/a-b_c.d".into()
            ])
        );
        let quoted = nodes[1].forget_command("/srv/u/a b*").unwrap();
        assert_eq!(quoted.last().map(String::as_str), Some("'/srv/u/a b*'"));
        assert_eq!(
            crate::shell::split(&quoted[3..].join(" ")).unwrap(),
            ["forget", "/srv/u/a b*"],
            "the node's forced command reads the path back"
        );
        for bad in ["", "/srv/u/it's", "/srv/u/a\nb"] {
            assert!(nodes[1].forget_command(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_broken_table_is_refused_by_name() {
        for (bad, says) in [
            ("[remote.a]\nssh = \"ssh a\"\nsecret = \"x\"\n", "secret"),
            ("[remote.a]\n", "ssh"),
            ("[remote.a]\nssh = \"ssh a; id\"\n", "shell character"),
            ("[remote.a]\nssh = \"\"\n", "empty"),
            ("[remote.local]\nssh = \"ssh a\"\n", "taken"),
            (
                "[remote.a]\nssh = \"ssh a\"\ndeadline = \"soon\"\n",
                "RFC 3339",
            ),
            ("[other]\nx = 1\n", "other"),
        ] {
            let e = parse(bad).unwrap_err();
            assert!(e.contains(says), "{bad:?}: {e}");
        }
    }

    const ROUTED: &str = r#"# Build nodes of this host.
default_node = "build-1"

[remote.build-1]
ssh = "ssh -o BatchMode=yes build-1.example"
repositories = ["repo-a"]

# The second node: no hand-off.
[remote.build-2]
ssh = "ssh build-2.example"
slot_path = "/opt/slot/bin/slot"
deadline = "2030-01-01T12:00:00Z"
spill = false
repositories = ["repo-b", "repo-c"]
"#;

    #[test]
    fn a_repository_goes_to_the_node_that_lists_it_else_to_the_default() {
        let reg = parse_registry(ROUTED).unwrap();
        assert_eq!(reg.default_node.as_deref(), Some("build-1"));
        assert_eq!(reg.nodes[1].table.repositories, ["repo-b", "repo-c"]);
        assert_eq!(route(&reg, Some("repo-c")).unwrap().name, "build-2");
        assert_eq!(route(&reg, Some("repo-a")).unwrap().name, "build-1");
        assert_eq!(route(&reg, Some("other")).unwrap().name, "build-1");
        assert_eq!(route(&reg, None).unwrap().name, "build-1");
        assert_eq!(
            assignments(route(&reg, Some("repo-b")).unwrap(), true).unwrap(),
            "SLOT_NODE=build-2\nSLOT_HOST=build-2.example\nSLOT_SSH=ssh\nSLOT_REMOTE=/opt/slot/bin/slot\n\
             SLOT_REMOTE_SAME_PATH=1\n\
             SLOT_NODE_END=1893499200\nSLOT_PLACED=build-2\nSLOT_PLACED_WHY=\nSLOT_NODE_VERSION=\n\
             export SLOT_NODE SLOT_HOST SLOT_SSH SLOT_REMOTE SLOT_REMOTE_SAME_PATH SLOT_NODE_END SLOT_PLACED SLOT_PLACED_WHY\n"
        );
        assert_eq!(
            assignments(route(&reg, Some("repo-a")).unwrap(), false).unwrap(),
            "SLOT_NODE=build-1\nSLOT_HOST=build-1.example\nSLOT_SSH='ssh -o BatchMode=yes'\nSLOT_REMOTE=slot\n\
             SLOT_REMOTE_SAME_PATH=1\n\
             SLOT_NODE_END=\nSLOT_PLACED=\nSLOT_PLACED_WHY=\nSLOT_NODE_VERSION=\n\
             export SLOT_NODE SLOT_HOST SLOT_SSH SLOT_REMOTE SLOT_REMOTE_SAME_PATH SLOT_NODE_END SLOT_PLACED SLOT_PLACED_WHY\n",
            "a pinned node is not marked placed, and an earlier mark is cleared"
        );

        let no_default =
            parse_registry(&ROUTED.replace("default_node = \"build-1\"\n", "")).unwrap();
        assert!(route(&no_default, Some("other")).is_err());
        let missing = parse_registry(&ROUTED.replace("\"build-1\"", "\"build-9\"")).unwrap();
        let e = route(&missing, Some("other")).unwrap_err();
        assert!(e.contains("build-9"), "{e}");
    }

    /// A repository listed under two entries is routed to both; the file
    /// alone sends it to the first, the daemon to the one with room.
    #[test]
    fn a_repository_may_be_routed_to_several_nodes() {
        let twice = ROUTED.replace("[\"repo-b\", ", "[\"repo-a\", \"repo-b\", ");
        let reg = parse_registry(&twice).unwrap();
        assert_eq!(route(&reg, Some("repo-a")).unwrap().name, "build-1");
        let names = |v: &[&RemoteNode]| v.iter().map(|n| n.name.clone()).collect::<Vec<_>>();
        let c = candidates(&reg, Some("repo-a"));
        assert_eq!(names(&c.routed), ["build-1", "build-2"]);
        assert_eq!(c.overflow.len(), 0, "{:?}", names(&c.overflow));
    }

    /// The nodes that take a repository's jobs when its own have no room:
    /// the default node and every node without `spill = false`, never one
    /// it is routed to.
    #[test]
    fn the_default_node_and_the_nodes_that_spill_take_the_overflow() {
        let file = "default_node = \"build-1\"\n\
            [remote.build-1]\nssh = \"ssh build-1\"\nspill = false\n\
            [remote.build-2]\nssh = \"ssh build-2\"\nrepositories = [\"dev\"]\n\
            [remote.build-3]\nssh = \"ssh build-3\"\nspill = false\n";
        let reg = parse_registry(file).unwrap();
        let names = |v: &[&RemoteNode]| v.iter().map(|n| n.name.clone()).collect::<Vec<_>>();
        let dev = candidates(&reg, Some("dev"));
        assert_eq!(names(&dev.routed), ["build-2"]);
        assert_eq!(names(&dev.overflow), ["build-1"], "the default node");
        let other = candidates(&reg, Some("other"));
        assert_eq!(names(&other.routed), ["build-1"]);
        assert_eq!(names(&other.overflow), ["build-2"], "it spills");
        let none = candidates(&reg, None);
        assert_eq!(names(&none.routed), ["build-1"]);
        let bare = parse_registry(&file.replace("default_node = \"build-1\"\n", "")).unwrap();
        let c = candidates(&bare, Some("other"));
        assert_eq!(c.routed.len(), 0, "{:?}", names(&c.routed));
        assert_eq!(names(&c.overflow), ["build-2"]);
    }

    /// `slot nodes route` takes the daemon's placement when the file has
    /// that node, the file's route when the daemon names none, and a node
    /// the caller pinned as it is, not marked placed.
    #[test]
    fn route_takes_the_daemons_placement_and_keeps_a_pin() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path();
        let to = |node: &str| crate::proto::Placed {
            node: node.into(),
            why: "holds the newest build of its tree".into(),
            ..Default::default()
        };
        // The version of each node's daemon, as the daemon here last heard
        // it; build-1 has not answered.
        let runs = |name: &str| match name {
            "build-2" => "0.63.0+g31e76f1".to_string(),
            _ => String::new(),
        };
        let placed = route_with(
            ROUTED,
            dir,
            None,
            None,
            |ask| {
                assert_eq!(ask.repo, None, "not a checkout");
                assert_eq!(ask.cwd, dir.to_string_lossy(), "its tree is the directory");
                Some(to("build-2"))
            },
            runs,
        )
        .unwrap();
        assert!(placed.starts_with("SLOT_NODE=build-2\n"), "{placed}");
        assert!(placed.contains("\nSLOT_PLACED=build-2\n"), "{placed}");
        assert!(
            placed.contains("\nSLOT_PLACED_WHY='holds the newest build of its tree'\n"),
            "{placed}"
        );
        assert!(
            placed.contains("\nSLOT_NODE_VERSION=0.63.0+g31e76f1\nexport "),
            "the version of the node's daemon, before the export line: {placed}"
        );
        assert!(
            !placed.contains(" SLOT_NODE_VERSION"),
            "not exported: {placed}"
        );
        let unknown = route_with(ROUTED, dir, None, None, |_| Some(to("build-9")), runs).unwrap();
        assert!(unknown.starts_with("SLOT_NODE=build-1\n"), "{unknown}");
        assert!(unknown.contains("\nSLOT_PLACED=build-1\n"), "{unknown}");
        assert!(unknown.contains("\nSLOT_PLACED_WHY=\n"), "{unknown}");
        assert!(
            unknown.contains("\nSLOT_NODE_VERSION=\n"),
            "a node with no answer: empty, so an earlier value is cleared: {unknown}"
        );
        let pinned = route_with(
            ROUTED,
            dir,
            Some("build-2"),
            None,
            |_| panic!("a pinned job is not placed"),
            runs,
        )
        .unwrap();
        assert!(pinned.starts_with("SLOT_NODE=build-2\n"), "{pinned}");
        assert!(pinned.contains("\nSLOT_PLACED=\n"), "{pinned}");
        assert!(
            pinned.contains("\nSLOT_NODE_VERSION=0.63.0+g31e76f1\n"),
            "{pinned}"
        );
        assert!(route_with(ROUTED, dir, Some("build-9"), None, |_| None, runs).is_err());

        assert_eq!(pinned_node(Some("build-2"), None), Some("build-2".into()));
        assert_eq!(
            pinned_node(Some("build-2"), Some("build-1")),
            Some("build-2".into())
        );
        assert_eq!(
            pinned_node(Some("build-2"), Some("build-2")),
            None,
            "placed by a route"
        );
        assert_eq!(pinned_node(Some(""), None), None);
        assert_eq!(pinned_node(None, Some("build-2")), None);
    }

    /// `slot nodes route` in a checkout: a linked worktree of `repo-b` goes
    /// to the node that lists `repo-b`, another repository and a directory
    /// outside git to the default node, and nothing matches without one.
    #[test]
    fn route_in_a_checkout_names_the_repository_of_its_common_git_directory() {
        let t = tempfile::tempdir().unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        let b = t.path().join("repo-b");
        let other = t.path().join("other");
        let plain = t.path().join("plain");
        for d in [&b, &other, &plain] {
            std::fs::create_dir(d).unwrap();
        }
        git(&b, &["init", "-q"]);
        git(&other, &["init", "-q"]);
        git(
            &b,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "x",
            ],
        );
        let wt = t.path().join("wt-1");
        git(&b, &["worktree", "add", "-q", wt.to_str().unwrap()]);
        assert!(
            route_in(ROUTED, &wt)
                .unwrap()
                .starts_with("SLOT_NODE=build-2\nSLOT_HOST=build-2.example\n")
        );
        assert!(
            route_in(ROUTED, &other)
                .unwrap()
                .starts_with("SLOT_NODE=build-1\nSLOT_HOST=build-1.example\n")
        );
        assert!(
            route_in(ROUTED, &plain)
                .unwrap()
                .starts_with("SLOT_NODE=build-1\nSLOT_HOST=build-1.example\n")
        );
        let bare = ROUTED.replace("default_node = \"build-1\"\n", "");
        assert!(route_in(&bare, &other).unwrap_err().contains("`other`"));
        assert!(route_in("", &other).is_err());
    }

    /// The variables the assignments `route` export, each with its value
    /// without its shell quotes.
    fn exports(route: &str) -> BTreeMap<String, String> {
        let names: Vec<&str> = route
            .lines()
            .filter_map(|l| l.strip_prefix("export "))
            .flat_map(|names| names.split(' '))
            .collect();
        route
            .lines()
            .filter_map(|l| l.split_once('='))
            .filter(|(k, _)| names.contains(k))
            .map(|(k, v)| (k.to_string(), v.trim_matches('\'').to_string()))
            .collect()
    }

    /// A job of a shell that took the route (`eval "$(slot nodes route)"`)
    /// and a job the daemon hands to the node have one environment for the
    /// node: what the route exports is what the hand-off adds to its
    /// client's ([`crate::server::spill::child_env`]), no variable more and
    /// none less, for every node, whatever the host's `spill_sync_ignored`
    /// says and whether or not the caller has a `SLOT_SYNC_IGNORED` of its
    /// own. So the two run in one mode and send the same files: at the
    /// tree's own path (without the mode the route's job is mirrored under
    /// the node's workspace root and builds into the node's cache), and
    /// with what git ignores exactly when the host's key is on and the
    /// caller set nothing. Not compared: what the route says about itself
    /// (the node's name and deadline, the daemon's placement) and the mark
    /// of a daemon's client.
    #[test]
    fn the_route_exports_the_environment_the_hand_off_sets() {
        let t = tempfile::tempdir().unwrap();
        let own = ["SLOT_NODE", "SLOT_NODE_END", PLACED_ENV, PLACED_WHY_ENV];
        for key in [
            "",
            "spill_sync_ignored = true\n",
            "spill_sync_ignored = false\n",
        ] {
            let text = format!("{key}{ROUTED}");
            let reg = parse_registry(&text).unwrap();
            // Each node as a caller pinned it, and the one the file routes
            // a directory outside git to.
            let routes = reg
                .nodes
                .iter()
                .map(|n| (Some(n.name.as_str()), n))
                .chain([(None, route(&reg, None).unwrap())]);
            for (pin, node) in routes {
                let target = crate::server::spill::Target::of(node).unwrap();
                for callers in [None, Some("0"), Some("1")] {
                    let caller: Vec<String> = callers
                        .iter()
                        .map(|v| format!("SLOT_SYNC_IGNORED={v}"))
                        .collect();
                    let handed: BTreeMap<String, String> =
                        crate::server::spill::child_env(&caller, &target, reg.spill.sync_ignored)
                            .iter()
                            .filter(|e| !caller.contains(e))
                            .filter_map(|e| e.split_once('='))
                            .filter(|(k, _)| *k != crate::server::spill::SPILLED_ENV)
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                            .collect();
                    let route =
                        route_with(&text, t.path(), pin, callers, |_| None, |_| String::new())
                            .unwrap();
                    let mut routed = exports(&route);
                    routed.retain(|k, _| !own.contains(&k.as_str()));
                    let case = format!(
                        "{} (pinned: {}) with `{}` and the caller's own {callers:?}:\n{route}",
                        node.name,
                        pin.is_some(),
                        key.trim()
                    );
                    assert_eq!(routed, handed, "{case}");
                    assert_eq!(
                        routed.get("SLOT_REMOTE_SAME_PATH").map(String::as_str),
                        Some("1"),
                        "{case}"
                    );
                    assert_eq!(
                        routed.get("SLOT_SYNC_IGNORED").map(String::as_str),
                        (reg.spill.sync_ignored && callers.is_none()).then_some("1"),
                        "{case}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_list_names_each_node_with_its_state_spill_default_and_repositories() {
        let reg = parse_registry(ROUTED).unwrap();
        let rows = [crate::types::Node {
            node_id: "build-2".into(),
            state: crate::types::NodeState::Ready,
            ..crate::types::Node::default()
        }];
        let text = render_list(&reg, &rows);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        let words = |l: &str| l.split_whitespace().map(str::to_string).collect::<Vec<_>>();
        assert_eq!(words(lines[1]), ["build-1", "-", "yes", "yes", "repo-a"]);
        assert_eq!(
            words(lines[2]),
            ["build-2", "Ready", "no", "no", "repo-b,", "repo-c"]
        );
        assert_eq!(
            render_list(&Registry::default(), &[]),
            "no build node registered\n"
        );
    }

    #[test]
    fn adding_then_removing_a_node_leaves_the_file_as_it_was() {
        let added = add(
            ROUTED,
            &NewNode {
                name: "build-3".into(),
                ssh: "ssh build-3.example".into(),
                slot_path: Some("/usr/local/bin/slot".into()),
                deadline: Some("2030-02-01T00:00:00Z".into()),
                price_per_hour_cents: Some(120),
                spill: Some(false),
                repositories: vec!["repo-d".into()],
                default: false,
            },
        )
        .unwrap();
        assert!(
            added.starts_with("# Build nodes of this host.\n"),
            "{added}"
        );
        assert!(added.contains("# The second node: no hand-off."), "{added}");
        let reg = parse_registry(&added).unwrap();
        let n = reg.nodes.iter().find(|n| n.name == "build-3").unwrap();
        assert_eq!(n.table.repositories, ["repo-d"]);
        assert_eq!(n.table.spill, Some(false));
        assert_eq!(n.table.price_per_hour_cents, Some(120));
        assert_eq!(route(&reg, Some("repo-d")).unwrap().name, "build-3");
        assert_eq!(remove(&added, "build-3").unwrap(), ROUTED);

        // A default node added to a file without one, and taken out again.
        let bare = ROUTED.replace("default_node = \"build-1\"\n", "");
        let added = add(
            &bare,
            &NewNode {
                name: "build-3".into(),
                ssh: "ssh build-3.example".into(),
                default: true,
                ..NewNode::default()
            },
        )
        .unwrap();
        let reg = parse_registry(&added).unwrap();
        assert_eq!(reg.default_node.as_deref(), Some("build-3"));
        assert_eq!(remove(&added, "build-3").unwrap(), bare);
    }

    #[test]
    fn add_moves_a_repository_and_remove_clears_the_default() {
        let added = add(
            ROUTED,
            &NewNode {
                name: "build-3".into(),
                ssh: "ssh build-3.example".into(),
                repositories: vec!["repo-b".into()],
                ..NewNode::default()
            },
        )
        .unwrap();
        let reg = parse_registry(&added).unwrap();
        assert_eq!(route(&reg, Some("repo-b")).unwrap().name, "build-3");
        assert_eq!(reg.nodes[1].table.repositories, ["repo-c"]);
        // The only repository of a node moves: its key goes, not `[]`.
        let moved = add(
            ROUTED,
            &NewNode {
                name: "build-3".into(),
                ssh: "ssh build-3.example".into(),
                repositories: vec!["repo-a".into()],
                ..NewNode::default()
            },
        )
        .unwrap();
        assert!(!moved.contains("repositories = []"), "{moved}");
        assert_eq!(
            moved.matches("repositories").count(),
            2,
            "build-2 and build-3: {moved}"
        );
        let back = remove(&moved, "build-3").unwrap();
        assert_eq!(back, ROUTED.replace("repositories = [\"repo-a\"]\n", ""));

        let removed = remove(ROUTED, "build-1").unwrap();
        let reg = parse_registry(&removed).unwrap();
        assert_eq!(reg.default_node, None);
        assert_eq!(reg.nodes.len(), 1);
        assert!(remove(ROUTED, "build-9").unwrap_err().contains("build-9"));
        assert!(
            add(
                ROUTED,
                &NewNode {
                    name: "build-1".into(),
                    ssh: "ssh x".into(),
                    ..NewNode::default()
                }
            )
            .is_err()
        );
        assert!(
            add(
                ROUTED,
                &NewNode {
                    name: "local".into(),
                    ssh: "ssh x".into(),
                    ..NewNode::default()
                }
            )
            .is_err()
        );
        assert!(
            add(
                ROUTED,
                &NewNode {
                    name: "b".into(),
                    ssh: "ssh x; id".into(),
                    ..NewNode::default()
                }
            )
            .is_err()
        );
        assert!(
            add(
                "[remote.a\n",
                &NewNode {
                    name: "b".into(),
                    ssh: "ssh x".into(),
                    ..NewNode::default()
                }
            )
            .is_err()
        );
        assert!(remove("[remote.a\n", "a").is_err());
    }

    #[test]
    fn no_file_is_no_remote_node() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(load(&d.path().join("cluster.toml")), Ok(Vec::new()));
    }
}

//! Spill-over: the daemon hands a queued local job to a remote node of
//! `cluster.toml` that is Ready, before its deadline and has free slots
//! by its last answer. The job's process is then this binary as a
//! remote-mode client (`slot run -- <argv>`, with `SLOT_HOST`, `SLOT_SSH`
//! and `SLOT_REMOTE` of the node, in same-path mode): it syncs, runs the command on
//! the node and streams its output back, holding no local slot. A client
//! that ends with [`INFRA_EXIT`] puts the job back in the local queue,
//! once.

use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};

use super::nodes::Remotes;
use super::ring::Ring;
use super::{Server, installed_exe, now_ms};
use crate::hostconfig::RemoteNode;
use crate::placement::Seat;
use crate::proto::{Frame, Request};
use crate::run_limit;
use crate::types::{JobState, LOCAL_NODE, Node, NodeState};

/// The exit code of a remote-mode client whose sync or ssh failed, or
/// whose connection to the node was lost.
pub const INFRA_EXIT: i32 = 3;

/// Set in a spilled job's client: a remote start that fails exits
/// [`INFRA_EXIT`] instead of running on this machine's daemon, and a job
/// with it is never spilled.
pub const SPILLED_ENV: &str = "SLOT_SPILLED";

/// Whether this process is the client of a job this machine's daemon
/// handed to a node: the daemon set [`SPILLED_ENV`] and named the file it
/// reads the job's phases from ([`crate::phases::FILE_ENV`]). Only then
/// does a daemon wait for this client and queue the job here again when it
/// ends with [`INFRA_EXIT`]. A caller's environment that carries
/// [`SPILLED_ENV`] alone (a wrapper that wants no run here after a failed
/// start) has no such daemon.
pub fn handed() -> bool {
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    set(SPILLED_ENV) && set(crate::phases::FILE_ENV)
}

/// How often a queued job looks for a node with room.
pub const TICK: Duration = Duration::from_secs(1);

/// A job handed to a node counts against the node's free slots this long:
/// the node's answer shows it only after the sync, once it queued there.
pub const HANDED_MS: i64 = 15_000;

/// Remote mode with the same paths on the node as here: a handed job runs
/// in the directory it was submitted from, git tree or not. The variable of
/// the mode every job of a node runs in ([`crate::hostconfig::NODE_MODE`]),
/// which `slot nodes route` exports too.
pub const SAME_PATH_ENV: &str = crate::hostconfig::NODE_MODE.0;

/// A node a job goes to, as its client reaches it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Node name.
    pub name: String,
    /// The last word of the node's ssh line: `SLOT_HOST`.
    pub host: String,
    /// The words before it: `SLOT_SSH`.
    pub ssh: Vec<String>,
    /// `slot` on the node: `SLOT_REMOTE`.
    pub slot_path: String,
}

impl Target {
    /// The target of `conf`; `None` when its ssh line has no word before
    /// the host.
    pub fn of(conf: &RemoteNode) -> Option<Self> {
        let (host, ssh) = conf.ssh.split_last()?;
        if ssh.is_empty() || ssh.iter().any(|w| w.contains(char::is_whitespace)) {
            return None;
        }
        Some(Self {
            name: conf.name.clone(),
            host: host.clone(),
            ssh: ssh.to_vec(),
            slot_path: conf
                .table
                .slot_path
                .clone()
                .unwrap_or_else(|| "slot".into()),
        })
    }
}

fn get<'a>(env: &'a [String], key: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find_map(|e| e.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| v))
}

fn set(env: &[String], key: &str) -> bool {
    get(env, key).is_some_and(|v| !v.is_empty() && v != "0")
}

/// Set by a wrapper that keeps its job on this machine: the text is the
/// job's `local_reason`, and the job is never handed to a node.
pub const LOCAL_REASON_ENV: &str = "SLOT_LOCAL_REASON";

/// The reason of a job whose caller asked for this machine
/// (`SLOT_NO_REMOTE`, or a command `.slot.toml` lists as local).
pub const LOCAL_REQUESTED: &str = "local requested";

/// The reason of a job submitted with `slot --here`: it needs this host
/// (its credentials) while it runs.
pub const HERE: &str = "here: needs this host";

/// The reason of a job a node sent back with [`INFRA_EXIT`].
pub const SENT_BACK: &str = "sent back by a node";

/// The reason of a job that may go to a node but got slots here before
/// one took it.
pub const HERE_FIRST: &str = "slots free here first";

/// What job `id` is told when it starts on this machine with the
/// `local_reason` `reason`: one line ahead of anything its command prints,
/// as a job a node takes is told its node. Up to 0.65.1 the reason was in
/// the job's record and `slot status` alone, and the caller of a job that
/// was to run on a node saw no sign that it ran here.
pub fn runs_here(id: i64, reason: &str) -> String {
    format!("slot: job {id} runs on this machine: {reason}")
}

/// The longest reason kept from a request.
const REASON_MAX: usize = 200;

/// The first non-empty line of `text`, trimmed and cut at [`REASON_MAX`]
/// characters.
pub fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
        .chars()
        .take(REASON_MAX)
        .collect()
}

/// The reason the client named: the request's own, else `SLOT_LOCAL_REASON`.
fn named(req: &Request) -> String {
    let own = first_line(&req.local_reason);
    if own.is_empty() {
        first_line(get(&req.env, LOCAL_REASON_ENV).unwrap_or_default())
    } else {
        own
    }
}

/// Why the job of `req` stays here, or `None` when it may go to a node:
/// a nested job, one whose caller asked for this machine or named a
/// reason, and the ones that are no command of a caller here (a remote
/// client's, a gate's hold, one a node sent back). A reason the client
/// named comes before [`SPILLED_ENV`] of its environment: a client that
/// kept its job here for a deny list says more than the variable does.
pub fn refusal(req: &Request) -> Option<String> {
    if req.workspace.is_some() {
        return Some("remote job".into());
    }
    if req.hold_for.is_some() {
        return Some("gated job".into());
    }
    if set(&req.env, super::JOB_ENV) {
        return Some("nested job".into());
    }
    let named = named(req);
    if !named.is_empty() {
        return Some(named);
    }
    if set(&req.env, SPILLED_ENV) {
        return Some(SENT_BACK.into());
    }
    if set(&req.env, "SLOT_NO_REMOTE") {
        return Some(LOCAL_REQUESTED.into());
    }
    if under_home_cache(req) {
        return Some("cache rule".into());
    }
    None
}

/// The `local_reason` a new job of `req` carries: with a node that takes
/// jobs, why it stays here; without one only a reason its client named
/// (a remote start that failed, `SLOT_LOCAL_REASON`).
pub fn local_reason(req: &Request, spills: bool) -> String {
    if spills {
        refusal(req).unwrap_or_default()
    } else {
        named(req)
    }
}

/// Whether the job's working directory or an argument lies under the
/// caller's `$HOME/.cache` (session scratch): such jobs never leave this host.
fn under_home_cache(req: &Request) -> bool {
    let own = std::env::var("HOME").unwrap_or_default();
    let home = req
        .env
        .iter()
        .find_map(|e| e.strip_prefix("HOME="))
        .unwrap_or(own.as_str());
    if home.is_empty() {
        return false;
    }
    let cache = format!("{}/.cache/", home.trim_end_matches('/'));
    format!("{}/", req.cwd).starts_with(&cache) || req.argv.iter().any(|a| a.contains(&cache))
}

/// The spilled job's environment: the job's, with the node's `SLOT_HOST`,
/// `SLOT_SSH` and `SLOT_REMOTE`, same-path mode and [`SPILLED_ENV`]. A job
/// whose caller set no `SLOT_SYNC_IGNORED` gets `SLOT_SYNC_IGNORED=1` when
/// `sync_ignored` (the host's `spill_sync_ignored`): the node then reads
/// what git ignores here as a job of the node route does, not what an
/// earlier sync left in its mirror.
pub fn child_env(env: &[String], t: &Target, sync_ignored: bool) -> Vec<String> {
    let drop = [
        "SLOT_HOST",
        "SLOT_SSH",
        "SLOT_REMOTE",
        SAME_PATH_ENV,
        super::JOB_ENV,
    ];
    let mut out: Vec<String> = env
        .iter()
        .filter(|e| {
            let k = e.split_once('=').map_or(e.as_str(), |(k, _)| k);
            !drop.contains(&k) && k != SPILLED_ENV
        })
        .cloned()
        .collect();
    if sync_ignored && get(env, crate::sync::SYNC_IGNORED_ENV).is_none() {
        out.push(format!("{}=1", crate::sync::SYNC_IGNORED_ENV));
    }
    out.extend([
        format!("SLOT_HOST={}", t.host),
        format!("SLOT_SSH={}", t.ssh.join(" ")),
        format!("SLOT_REMOTE={}", t.slot_path),
        format!("{SAME_PATH_ENV}={}", crate::hostconfig::NODE_MODE.1),
        format!("{SPILLED_ENV}=1"),
    ]);
    out
}

/// Whether the sync of a job with environment `env` sends what git
/// ignores, as the client reads `SLOT_SYNC_IGNORED`.
pub fn sends_ignored(env: &[String]) -> bool {
    get(env, crate::sync::SYNC_IGNORED_ENV).is_some_and(|v| v != "0")
}

/// The spilled job's command: `exe run [--warm] [--timeout <s>] [--root
/// <path>]… [--needs <devices>] -- <argv>`. A warm-up stays one on the
/// node: that daemon runs it without the client, at its lowest level. The
/// roots the caller named go with the job; those of `.slot.toml` the client
/// reads again. The devices go too, so the node's daemon holds them.
pub fn child_argv(exe: &Path, req: &Request) -> Vec<String> {
    let mut v = vec![exe.to_string_lossy().into_owned(), "run".into()];
    if req.warm {
        v.push("--warm".into());
    }
    if let Some(t) = req.timeout_s {
        v.push("--timeout".into());
        v.push(t.to_string());
    }
    for r in &req.roots {
        v.push("--root".into());
        v.push(r.clone());
    }
    if !req.needs.is_empty() {
        v.push("--needs".into());
        v.push(req.needs.join(","));
    }
    v.push("--".into());
    v.extend(req.argv.iter().cloned());
    v
}

/// Jobs node `row` may still take at `now` (Unix ms): its free slots by
/// its last answer less the jobs `handed` to it within [`HANDED_MS`]; none
/// unless it is Ready, has no queue and is before its deadline.
pub fn room(row: &Node, handed: &[i64], now: i64) -> usize {
    if row.state != NodeState::Ready || row.queued_jobs > 0 {
        return 0;
    }
    if let Some(d) = &row.deadline {
        let ends = time::OffsetDateTime::parse(d, &time::format_description::well_known::Rfc3339)
            .map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64);
        if ends.is_ok_and(|e| e <= now) {
            return 0;
        }
    }
    let recent = handed.iter().filter(|&&t| now - t < HANDED_MS).count();
    (row.slots.saturating_sub(row.slots_in_use) as usize).saturating_sub(recent)
}

/// How a supervised job ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ran {
    /// It finished and its client was answered.
    Finished,
    /// Its node failed it with [`INFRA_EXIT`]: it waits here again.
    Requeue,
}

impl Server {
    /// Whether job `id` of `req` may go to a remote node; marks it so.
    pub(super) fn spill_eligible(&self, id: i64, req: &Request) -> bool {
        let ok = self.remotes.spills_for(&req.needs) && refusal(req).is_none();
        if ok && let Some(l) = self.inner.lock().expect("server lock").active.get_mut(&id) {
            l.spillable = true;
        }
        ok
    }

    /// Whether job `id` has waited long enough and no older job that may
    /// go waits for slots: the oldest goes first. A warm-up never holds a
    /// job of a session back, and goes only when no such job waits.
    pub(super) fn spill_due(&self, id: i64) -> bool {
        let g = self.inner.lock().expect("server lock");
        let Some(l) = g.active.get(&id) else {
            return false;
        };
        let after = i64::try_from(self.remotes.spill.after_s.saturating_mul(1000)).unwrap_or(0);
        l.spillable
            && l.job.state == JobState::Queued
            && now_ms() - l.job.enqueued_ms >= after
            && !g.active.values().any(|o| {
                o.job.id != id
                    && (o.job.id < id || l.job.warm)
                    && !o.job.warm
                    && o.spillable
                    && o.waiter.is_some()
                    && o.job.state == JobState::Queued
            })
    }

    /// A node for job `id`, which needs the devices `needs`, when it is due
    /// and one that has them has room: the node of the newest build of the
    /// job's tree when that one has room.
    pub(super) fn spill_pick(&self, id: i64, needs: &[String]) -> Option<Target> {
        if !self.spill_due(id) {
            return None;
        }
        let tree = {
            let g = self.inner.lock().expect("server lock");
            g.active.get(&id).map(|l| crate::proto::PlaceAsk {
                repo: (!l.job.repo.is_empty()).then(|| l.job.repo.clone()),
                checkout: l.job.checkout.clone(),
                cwd: l.job.cwd.clone(),
                ..crate::proto::PlaceAsk::default()
            })
        };
        self.remotes.take_for(now_ms(), needs, tree.as_ref())
    }

    /// Runs queued job `id` on node `t` as a remote-mode client of this
    /// binary. `None` when a handover took the job.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_spilled(
        self: &Arc<Self>,
        id: i64,
        req: &Request,
        cwd: &Path,
        t: Target,
        tx: &mpsc::UnboundedSender<Frame>,
        gone: watch::Receiver<bool>,
        out: &Arc<Ring>,
    ) -> Option<Ran> {
        let argv = child_argv(&installed_exe(), req);
        let env = child_env(&req.env, &t, self.remotes.spill.sync_ignored);
        let sync_ignored = sends_ignored(&env);
        let phases = self.phases_file(id);
        let _ = std::fs::remove_file(&phases);
        let spawned = Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(cwd)
            .env_clear()
            .envs(env.iter().filter_map(|e| e.split_once('=')))
            .env(crate::phases::FILE_ENV, &phases)
            .env(crate::track::HANDED_JOB_ENV, id.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                eprintln!("slot: job {id}: node {}: {e}", t.name);
                if let Some(l) = self.inner.lock().expect("server lock").active.get_mut(&id) {
                    l.spillable = false;
                    l.job.local_reason = first_line(&format!("node {} not started: {e}", t.name));
                }
                return Some(Ran::Requeue);
            }
        };
        let pid = i32::try_from(child.id()).ok()?;
        let pipes = [
            child.stdout.take().map(OwnedFd::from),
            child.stderr.take().map(OwnedFd::from),
        ];
        // The process is reaped by pid, like a local job's.
        drop(child);
        let pumps = self.start_pumps(pipes, tx, out, &[]);
        let limit_s = {
            let limits = self.run_limit.lock().expect("run limit lock");
            run_limit::job_limit(req.timeout_s, limits.run_limit_s, limits.max_s())
        };
        {
            let mut g = self.inner.lock().expect("server lock");
            if let Some(l) = g.active.get_mut(&id) {
                l.pid = Some(pid);
                l.held = 0;
                l.claimed = true;
                // It uses no CPU here: admission by share and the CPU
                // limit count it with nothing.
                l.share = 0.0;
                l.expect_cores = 0.0;
                l.waiter = None;
                l.req = None;
                l.pumps = pumps;
                l.job.started_ms = now_ms();
                l.job.limit_s = limit_s;
                l.job.state = JobState::Running;
                l.job.node.clone_from(&t.name);
                // It went: a reason it had to stay here no longer holds.
                l.job.local_reason.clear();
                l.job.sync_ignored = Some(sync_ignored);
                let at = l.job.started_ms;
                crate::waits::clear(&mut l.job, &mut l.holding, at);
            }
            let _ = tx.send(Frame::Info {
                msg: format!("slot: job {id} runs on node {}", t.name),
            });
            let _ = tx.send(Frame::Start {
                id,
                target_dir: String::new(),
                view_target: String::new(),
                seeded_from: None,
            });
        }
        self.publish(id);
        let left = gone.clone();
        let ran = self.supervise(id, pid, tx, gone, true).await?;
        // Its client here went, or `slot cancel` ended it: the node's row
        // shows that now, not at the next poll.
        if *left.borrow() {
            let cwd = cwd.to_string_lossy();
            self.client_ended(id, &t.name, &cwd, &req.argv);
        }
        if ran == Ran::Requeue {
            let _ = std::fs::remove_file(&phases);
            out.unmark_tests();
            {
                let mut g = self.inner.lock().expect("server lock");
                if let Some(l) = g.active.get_mut(&id) {
                    l.pid = None;
                    l.exited = None;
                    l.claimed = false;
                    l.spillable = false;
                    l.req = Some(req.clone());
                    l.pumps.clear();
                    l.job.started_ms = 0;
                    l.job.limit_s = None;
                    l.job.state = JobState::Queued;
                    l.job.node = LOCAL_NODE.to_string();
                    l.job.local_reason = SENT_BACK.to_string();
                }
            }
            let _ = tx.send(Frame::Info {
                msg: format!(
                    "slot: node {} did not run job {id} (exit {INFRA_EXIT}); queued here again",
                    t.name
                ),
            });
            self.publish(id);
        }
        Some(ran)
    }
}

impl Remotes {
    /// Whether a node that takes a job of `needs` ([`takes`]) and has every
    /// device of `needs` has room at `now`.
    pub fn has_room(&self, now: i64, needs: &[String]) -> bool {
        let g = self.nodes.lock().expect("nodes lock");
        g.iter()
            .filter(|e| takes(e, needs))
            .filter(|e| crate::devices::covers(&e.row.devices, needs))
            .any(|e| room(&e.row, &e.handed, now) > 0)
    }

    /// Whether any node takes spilled jobs that need no device.
    pub fn spills(&self) -> bool {
        self.spills_for(&[])
    }

    /// Whether any node takes a queued local job that needs the devices
    /// `needs` ([`takes`]), whether or not it has them.
    pub fn spills_for(&self, needs: &[String]) -> bool {
        let g = self.nodes.lock().expect("nodes lock");
        g.iter().any(|e| takes(e, needs))
    }

    /// Whether a node that takes a job of `needs` ([`takes`]) advertises
    /// every device of `needs`; with `joining`, a node that has not answered
    /// yet counts too, since its devices are not known yet.
    pub fn with_devices(&self, needs: &[String], joining: bool) -> bool {
        let g = self.nodes.lock().expect("nodes lock");
        g.iter()
            .filter(|e| takes(e, needs))
            .any(|e| match e.row.state {
                NodeState::Joining => joining,
                NodeState::Gone => false,
                _ => crate::devices::covers(&e.row.devices, needs),
            })
    }

    /// Takes a place for one job that needs the devices `needs` on the node
    /// with the most room that has them, and counts it handed.
    pub fn take(&self, now: i64, needs: &[String]) -> Option<Target> {
        self.take_for(now, needs, None)
    }

    /// [`Self::take`] for a job of the tree `tree` names (its repository,
    /// checkout and directory): the node of the tree's newest build when
    /// that one has room, else the one with the most room.
    pub fn take_for(
        &self,
        now: i64,
        needs: &[String],
        tree: Option<&crate::proto::PlaceAsk>,
    ) -> Option<Target> {
        let mut g = self.nodes.lock().expect("nodes lock");
        let home = tree
            .and_then(|t| tree_affinity(&runs(&g), t))
            .map(|a| a.node);
        let best = g
            .iter_mut()
            .filter(|e| takes(e, needs))
            .filter(|e| crate::devices::covers(&e.row.devices, needs))
            .filter_map(|e| {
                e.handed.retain(|&t| now - t < HANDED_MS);
                let n = room(&e.row, &e.handed, now);
                (n > 0).then_some((n, e))
            })
            .max_by_key(|(n, e)| (home.as_deref() == Some(e.conf.name.as_str()), *n))?
            .1;
        let t = Target::of(&best.conf)?;
        best.handed.push(now);
        Some(t)
    }

    /// The cluster file's directory and `default_node`, read before the
    /// nodes lock is taken: a reread takes the file lock, then the nodes
    /// lock.
    fn outside(&self) -> Outside {
        Outside {
            dir: self.file_dir(),
            default_node: self.default_node.lock().expect("default lock").clone(),
        }
    }

    /// Where a job of `ask.repo` goes now ([`crate::placement`]): for a new
    /// job the node of its tree's newest build, else the node with the most
    /// free share; for one queued on `ask.from` another node with room while
    /// that one has none and the job's tree does not keep it there, or none
    /// (an empty `node`) while it stays. A node it goes to with room counts
    /// the job handed, so a burst of jobs does not all see the same room.
    pub fn place(&self, ask: &crate::proto::PlaceAsk, now: i64) -> crate::proto::Placed {
        let out = self.outside();
        let mut g = self.nodes.lock().expect("nodes lock");
        let runs = runs(&g);
        let aff = tree_affinity(&runs, ask);
        let seats = seats(&mut g, &out, ask.repo.as_deref(), now, &runs);
        let pick = match ask.from.as_deref() {
            None => crate::placement::for_new(&seats, aff.as_ref()),
            Some(from) => crate::placement::for_queued(
                &seats,
                from,
                &ask.tried,
                aff.as_ref(),
                ask.waited_ms.unwrap_or(0),
            ),
        };
        let Some((seat, why)) = pick else {
            return crate::proto::Placed::default();
        };
        let Some(e) = g.iter_mut().find(|e| e.conf.name == seat.name) else {
            return crate::proto::Placed::default();
        };
        let Some(t) = Target::of(&e.conf) else {
            return crate::proto::Placed::default();
        };
        if seat.room > 0 {
            e.handed.push(now);
        }
        crate::proto::Placed {
            node: t.name,
            host: t.host,
            ssh: t.ssh,
            slot_path: t.slot_path,
            why: why.text(),
        }
    }

    /// For a job of `repo` queued on node `on`: another candidate node that
    /// has room at `now`, while `on` has none.
    pub fn room_elsewhere(&self, repo: Option<&str>, on: &str, now: i64) -> Option<String> {
        let out = self.outside();
        let mut g = self.nodes.lock().expect("nodes lock");
        let runs = runs(&g);
        let seats = seats(&mut g, &out, repo, now, &runs);
        crate::placement::for_queued(&seats, on, &[], None, 0).map(|(s, _)| s.name.clone())
    }

    /// For job `job`, queued on node `on` by a client that moves it: the
    /// node it moves to at its client's next look, or why it stays on `on`
    /// while another node has room (`on` holds the newest build of its
    /// tree, [`crate::placement::stays`]); `None` when no other node has
    /// room.
    pub fn moves_or_stays(&self, job: &crate::types::Job, on: &str, now: i64) -> Option<Elsewhere> {
        let out = self.outside();
        let mut g = self.nodes.lock().expect("nodes lock");
        let runs = runs(&g);
        let ask = crate::proto::PlaceAsk {
            repo: (!job.repo.is_empty()).then(|| job.repo.clone()),
            checkout: job.checkout.clone(),
            cwd: job.cwd.clone(),
            ..crate::proto::PlaceAsk::default()
        };
        let aff = tree_affinity(&runs, &ask);
        let seats = seats(&mut g, &out, ask.repo.as_deref(), now, &runs);
        let tried = [on.to_string()];
        let waited = u64::try_from(now - job.enqueued_ms).unwrap_or(0);
        if let Some((s, _)) = crate::placement::for_queued(&seats, on, &tried, aff.as_ref(), waited)
        {
            return Some(Elsewhere::Moves(s.name.clone()));
        }
        crate::placement::stays(&seats, on, &tried, aff.as_ref(), waited)
            .map(|w| Elsewhere::Stays(w.text()))
    }

    /// The name of the node whose ssh host is `host`, or whose name it is.
    pub fn node_of_host(&self, host: &str) -> Option<String> {
        let g = self.nodes.lock().expect("nodes lock");
        g.iter()
            .find(|e| e.conf.name == host)
            .or_else(|| {
                g.iter()
                    .find(|e| Target::of(&e.conf).is_some_and(|t| t.host == host))
            })
            .map(|e| e.conf.name.clone())
    }
}

/// A queued job's other node ([`Remotes::moves_or_stays`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Elsewhere {
    /// Its client moves it to this node at its next look.
    Moves(String),
    /// It stays where it waits, for this reason.
    Stays(String),
}

/// Whether node `e` takes a queued local job that needs the devices
/// `needs`: a node with `spill = false` takes only a job that needs a
/// device (a bench node), every other node any job. Whether it has the
/// devices is the caller's check.
fn takes(e: &super::nodes::Entry, needs: &[String]) -> bool {
    e.conf.table.spill != Some(false) || !needs.is_empty()
}

/// Every job the nodes ran or run, as their last answers show them.
fn runs(g: &[super::nodes::Entry]) -> Vec<crate::placement::Run> {
    g.iter()
        .flat_map(|e| {
            e.active
                .iter()
                .chain(&e.done)
                .filter_map(|j| crate::placement::Run::of(j, &e.conf.name))
        })
        .collect()
}

/// The node of the newest build of the tree of a job `ask` names (its
/// repository, checkout and directory), in `runs`; `None` without a
/// repository or a tree, or when no job of the tree ran on a node.
fn tree_affinity(
    runs: &[crate::placement::Run],
    ask: &crate::proto::PlaceAsk,
) -> Option<crate::placement::Affinity> {
    let repo = ask.repo.as_deref().filter(|r| !r.is_empty())?;
    if ask.checkout.is_none() && ask.cwd.is_empty() {
        return None;
    }
    let tree = crate::placement::tree_key(ask.checkout.as_ref(), &ask.cwd);
    crate::placement::affinity(runs, repo, &tree)
}

/// What placement reads from outside the nodes lock ([`Remotes::outside`]).
struct Outside {
    /// The directory of the cluster file, where the hold files lie.
    dir: Option<std::path::PathBuf>,
    /// The file's `default_node`.
    default_node: Option<String>,
}

/// The candidates of repository `repo` as their last answers show them at
/// `now` ([`crate::placement::Seat`]), routed ones first, each with the
/// median run of its jobs in `runs`; a node is open while Ready, before its
/// deadline, reachable and not held by a hold file beside the cluster file.
fn seats(
    g: &mut [super::nodes::Entry],
    out: &Outside,
    repo: Option<&str>,
    now: i64,
    runs: &[crate::placement::Run],
) -> Vec<Seat> {
    let reg = crate::hostconfig::Registry {
        nodes: g.iter().map(|e| e.conf.clone()).collect(),
        spill: crate::hostconfig::SpillConf::default(),
        default_node: out.default_node.clone(),
    };
    let c = crate::hostconfig::candidates(&reg, repo);
    let groups = [(true, &c.routed), (false, &c.overflow)];
    let mut seats = Vec::new();
    for (routed, nodes) in groups {
        for n in nodes {
            let Some(e) = g.iter_mut().find(|e| e.conf.name == n.name) else {
                continue;
            };
            e.handed.retain(|&t| now - t < HANDED_MS);
            let held = out
                .dir
                .as_deref()
                .is_some_and(|d| crate::hostconfig::held(d, &n.name));
            let open = e.row.state == NodeState::Ready
                && Target::of(&e.conf).is_some()
                && !held
                && room_before_deadline(&e.row, now);
            seats.push(Seat {
                name: n.name.clone(),
                routed,
                open,
                room: if open {
                    room(&e.row, &e.handed, now)
                } else {
                    0
                },
                slots: e.row.slots,
                load: e.row.slots_in_use.saturating_add(e.row.queued_jobs),
                queued: e.row.queued_jobs,
                run_ms: crate::placement::median_run_ms(runs, &n.name),
            });
        }
    }
    seats
}

/// Whether `row` is before its deadline at `now`; a row without one, or
/// with one that does not parse, is.
fn room_before_deadline(row: &Node, now: i64) -> bool {
    let Some(d) = &row.deadline else {
        return true;
    };
    time::OffsetDateTime::parse(d, &time::format_description::well_known::Rfc3339)
        .map_or(true, |t| {
            (t.unix_timestamp_nanos() / 1_000_000) as i64 > now
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hostconfig::parse;

    fn req(argv: &[&str]) -> Request {
        Request {
            argv: argv.iter().map(|s| (*s).to_string()).collect(),
            cwd: "/w/repo".into(),
            env: vec!["PATH=/usr/bin".into(), "HOME=/w".into()],
            repo: "repo".into(),
            ..Request::default()
        }
    }

    fn why(r: &Request) -> Option<String> {
        refusal(r)
    }

    #[test]
    fn every_job_a_caller_here_submitted_may_go() {
        for argv in [
            &["cargo", "build", "--release"][..],
            &["cargo", "test", "--no-run", "--message-format=json"],
            &["npx", "vitest", "run", "/etc/hosts"],
            &["task", "check"],
        ] {
            assert_eq!(why(&req(argv)), None, "{argv:?}");
        }
    }

    #[test]
    fn nested_local_and_foreign_jobs_stay_here() {
        let base = req(&["cargo", "build"]);
        let with_env = |kv: &str| {
            let mut r = base.clone();
            r.env.push(kv.into());
            r
        };
        assert_eq!(why(&with_env("SLOT_JOB=4")), Some("nested job".into()));
        assert_eq!(why(&with_env("SLOT_SPILLED=1")), Some(SENT_BACK.into()));
        assert_eq!(
            why(&with_env("SLOT_NO_REMOTE=1")),
            Some(LOCAL_REQUESTED.into())
        );
        assert_eq!(why(&with_env("SLOT_NO_REMOTE=0")), None);
        let mut r = base.clone();
        r.cwd = "/w/.cache/scratch/s1/copy".into();
        assert_eq!(why(&r), Some("cache rule".into()));
        let mut r = base.clone();
        r.argv = vec!["sh".into(), "/w/.cache/scratch/s1/run.sh".into()];
        assert_eq!(why(&r), Some("cache rule".into()));
        let mut r = base.clone();
        r.cwd = "/w/work/repo".into();
        assert_eq!(why(&r), None);
        let mut r = base.clone();
        r.hold_for = Some(vec!["cargo".into()]);
        assert_eq!(why(&r), Some("gated job".into()));
        let mut r = base.clone();
        r.workspace = Some(crate::proto::Workspace::default());
        assert_eq!(why(&r), Some("remote job".into()));
    }

    #[test]
    fn a_named_reason_keeps_the_job_here_and_is_its_local_reason() {
        let base = req(&["cargo", "build"]);
        let mut wrapped = base.clone();
        wrapped.env.push("SLOT_LOCAL_REASON=cache rule".into());
        wrapped.env.push("SLOT_NO_REMOTE=1".into());
        assert_eq!(why(&wrapped), Some("cache rule".into()));
        let mut generic = base.clone();
        generic
            .env
            .push("SLOT_LOCAL_REASON=  needs the GPU here\nsecond line".into());
        assert_eq!(why(&generic), Some("needs the GPU here".into()));
        let mut empty = base.clone();
        empty.env.push("SLOT_LOCAL_REASON=".into());
        assert_eq!(why(&empty), None);
        let mut failed = base.clone();
        failed.local_reason = "sync failed: rsync exited 12\ndetail".into();
        assert_eq!(why(&failed), Some("sync failed: rsync exited 12".into()));
        // The request's own reason wins over the environment's; a nested
        // job is named as one whatever it inherited.
        failed.env.push("SLOT_LOCAL_REASON=other".into());
        assert_eq!(why(&failed), Some("sync failed: rsync exited 12".into()));
        failed.env.push("SLOT_JOB=3".into());
        assert_eq!(why(&failed), Some("nested job".into()));
        let mut long = base.clone();
        long.local_reason = "x".repeat(500);
        assert_eq!(why(&long).map(|s| s.len()), Some(REASON_MAX));

        // Without a node that takes jobs only a named reason is kept.
        let mut no_remote = base.clone();
        no_remote.env.push("SLOT_NO_REMOTE=1".into());
        assert_eq!(local_reason(&no_remote, true), LOCAL_REQUESTED);
        assert_eq!(local_reason(&no_remote, false), "");
        assert_eq!(local_reason(&generic, false), "needs the GPU here");
        assert_eq!(local_reason(&base, true), "");
    }

    /// A job a deny list kept here was sent back by no node, whatever its
    /// caller's environment says: the reason its client named is its
    /// record's, from the request or from `SLOT_LOCAL_REASON`.
    #[test]
    fn a_named_reason_comes_before_spilled_of_the_environment() {
        let mut r = req(&["cargo", "build"]);
        r.env.push("SLOT_SPILLED=1".into());
        assert_eq!(why(&r), Some(SENT_BACK.into()));
        let mut wrapped = r.clone();
        wrapped.env.push("SLOT_LOCAL_REASON=cache rule".into());
        assert_eq!(why(&wrapped), Some("cache rule".into()));
        r.local_reason = "git dependency denied: git+https://h/o/r?tag=v1".into();
        assert_eq!(why(&r), Some(r.local_reason.clone()));
        assert_eq!(local_reason(&r, true), r.local_reason);
        assert_eq!(local_reason(&r, false), r.local_reason);
        // A nested job is named as one whatever it inherited.
        r.env.push("SLOT_JOB=3".into());
        assert_eq!(why(&r), Some("nested job".into()));
    }

    const FILE: &str = "spill_after_s = 5\n\
        [remote.node-1]\nssh = \"ssh -o BatchMode=yes node-1\"\nslot_path = \"/opt/slot\"\n\
        [remote.node-2]\nssh = \"ssh node-2\"\nspill = false\n";

    fn ready(r: &Remotes, at: usize, slots: u32, in_use: u32) {
        let mut g = r.nodes.lock().unwrap();
        let row = &mut g[at].row;
        row.state = NodeState::Ready;
        row.slots = slots;
        row.slots_in_use = in_use;
    }

    #[test]
    fn a_node_takes_no_more_jobs_than_its_free_slots() {
        let (nodes, spill) = crate::hostconfig::parse_all(FILE).unwrap();
        assert_eq!(spill.after_s, 5);
        let r = Remotes::new(nodes, "endpoint");
        assert!(r.spills());
        // Joining: no answer yet, no room.
        assert_eq!(r.take(1_000, &[]), None);
        ready(&r, 0, 4, 1);
        ready(&r, 1, 64, 0);
        let mut got = Vec::new();
        while let Some(t) = r.take(1_000, &[]) {
            got.push(t);
        }
        // node-2 has `spill = false`; node-1 has 3 free slots.
        assert_eq!(got.len(), 3);
        assert_eq!(
            got[0],
            Target {
                name: "node-1".into(),
                host: "node-1".into(),
                ssh: vec!["ssh".into(), "-o".into(), "BatchMode=yes".into()],
                slot_path: "/opt/slot".into(),
            }
        );
        // The handed jobs stop counting once the node's answers show them.
        assert!(r.take(1_000 + HANDED_MS, &[]).is_some());
    }

    /// A job that needs a GPU goes only to a node whose answer advertises
    /// one: never to a node without it, however much room that node has,
    /// and to none while the one with a GPU is full. A job that needs
    /// nothing goes to either.
    #[test]
    fn a_job_that_needs_a_gpu_is_never_handed_to_a_node_without_one() {
        let file = "[remote.plain]\nssh = \"ssh plain\"\n\
            [remote.gpu-1]\nssh = \"ssh gpu-1\"\n";
        let (nodes, _) = crate::hostconfig::parse_all(file).unwrap();
        let r = Remotes::new(nodes, "endpoint");
        let at = |name: &str| {
            let g = r.nodes.lock().unwrap();
            g.iter().position(|e| e.conf.name == name).unwrap()
        };
        let (plain, gpu_1) = (at("plain"), at("gpu-1"));
        let gpu = vec!["gpu".to_string()];
        assert!(r.with_devices(&gpu, true), "a joining node may have one");
        assert!(!r.with_devices(&gpu, false));
        ready(&r, plain, 64, 0);
        assert_eq!(r.take(1_000, &gpu), None, "no node advertises a GPU");
        assert!(!r.has_room(1_000, &gpu));
        ready(&r, gpu_1, 2, 0);
        assert!(
            !r.with_devices(&gpu, true),
            "both answered, neither has one"
        );
        r.nodes.lock().unwrap()[gpu_1].row.devices = crate::devices::parse("gpu").unwrap();
        assert!(r.with_devices(&gpu, false));
        let mut got = Vec::new();
        while let Some(t) = r.take(1_000, &gpu) {
            got.push(t.name);
        }
        assert_eq!(
            got,
            ["gpu-1", "gpu-1"],
            "only the node with a GPU, while it has room"
        );
        assert!(!r.has_room(1_000, &gpu), "the GPU node is full");
        assert!(r.has_room(1_000, &[]));
        assert_eq!(r.take(1_000, &[]).map(|t| t.name).as_deref(), Some("plain"));
    }

    /// A bench node has `spill = false` and the device `bench`: a job that
    /// needs `bench` goes to it, a job that needs nothing never does, not
    /// even while the node that spills is full, and a job that needs a
    /// device it lacks does not either.
    #[test]
    fn a_node_with_spill_false_takes_only_the_jobs_that_need_its_device() {
        let file = "[remote.plain]\nssh = \"ssh plain\"\n\
            [remote.bench-1]\nssh = \"ssh bench-1\"\nspill = false\n";
        let (nodes, _) = crate::hostconfig::parse_all(file).unwrap();
        let r = Remotes::new(nodes, "endpoint");
        let at = |name: &str| {
            let g = r.nodes.lock().unwrap();
            g.iter().position(|e| e.conf.name == name).unwrap()
        };
        let (plain, bench_1) = (at("plain"), at("bench-1"));
        let bench = vec!["bench".to_string()];
        let gpu = vec!["gpu".to_string()];
        assert!(r.with_devices(&bench, true), "a joining node may have it");
        ready(&r, plain, 1, 0);
        ready(&r, bench_1, 8, 0);
        r.nodes.lock().unwrap()[bench_1].row.devices = crate::devices::parse("bench=1").unwrap();
        assert!(r.with_devices(&bench, false));
        assert!(r.spills_for(&bench));
        assert!(r.has_room(1_000, &bench));
        assert_eq!(
            r.take(1_000, &bench).map(|t| t.name).as_deref(),
            Some("bench-1")
        );
        assert!(!r.with_devices(&gpu, false));
        assert_eq!(r.take(1_000, &gpu), None, "bench-1 has no GPU");
        let mut got = Vec::new();
        while let Some(t) = r.take(1_000, &[]) {
            got.push(t.name);
        }
        assert_eq!(
            got,
            ["plain"],
            "a job that needs nothing never goes to bench-1"
        );
        assert!(!r.has_room(1_000, &[]), "plain is full, bench-1 has room");
    }

    /// With the bench node the only node, a job that needs nothing has no
    /// node to go to.
    #[test]
    fn a_job_that_needs_nothing_never_goes_to_a_node_with_spill_false() {
        let file = "[remote.bench-1]\nssh = \"ssh bench-1\"\nspill = false\n";
        let (nodes, _) = crate::hostconfig::parse_all(file).unwrap();
        let r = Remotes::new(nodes, "endpoint");
        ready(&r, 0, 8, 0);
        r.nodes.lock().unwrap()[0].row.devices = crate::devices::parse("bench=1").unwrap();
        assert!(!r.spills());
        assert!(!r.spills_for(&[]));
        assert!(r.spills_for(&["bench".to_string()]));
        assert!(!r.has_room(1_000, &[]));
        assert_eq!(r.take(1_000, &[]), None);
    }

    /// Two nodes that both take repository `r`: node A held at its mark (a
    /// job waits there) and node B idle. A new job of `r` goes to B, and a
    /// job of `r` queued on A moves to B; once B's room is taken by the
    /// jobs placed there, the next waits where it is.
    #[test]
    fn a_job_of_a_repository_two_nodes_take_goes_to_the_one_with_room() {
        let file = "[remote.a]\nssh = \"ssh a\"\nrepositories = [\"r\"]\n\
            [remote.b]\nssh = \"ssh b\"\nrepositories = [\"r\"]\n";
        let (nodes, _) = crate::hostconfig::parse_all(file).unwrap();
        let r = Remotes::new(nodes, "endpoint");
        ready(&r, 0, 32, 0);
        r.nodes.lock().unwrap()[0].row.queued_jobs = 1;
        ready(&r, 1, 2, 0);
        let ask = |from: Option<&str>| crate::proto::PlaceAsk {
            repo: Some("r".into()),
            from: from.map(str::to_string),
            tried: from.map(str::to_string).into_iter().collect(),
            ..crate::proto::PlaceAsk::default()
        };
        let new = r.place(&ask(None), 1_000);
        assert_eq!(new.node, "b", "{new:?}");
        assert_eq!(
            (new.host.as_str(), new.ssh.as_slice()),
            ("b", &["ssh".to_string()][..])
        );
        assert_eq!(r.place(&ask(Some("a")), 1_000).node, "b");
        // B's two slots are counted taken: the next stays on A.
        assert_eq!(r.place(&ask(Some("a")), 1_000).node, "");
        assert_eq!(r.room_elsewhere(Some("r"), "a", 1_000), None);
        assert_eq!(
            r.room_elsewhere(Some("r"), "a", 1_000 + HANDED_MS)
                .as_deref(),
            Some("b")
        );
        // A repository neither node lists, and no default node: both take
        // it only because they spill.
        assert_eq!(
            r.place(&crate::proto::PlaceAsk::default(), 1_000 + HANDED_MS)
                .node,
            "b"
        );
        assert_eq!(r.node_of_host("b").as_deref(), Some("b"));
    }

    /// A record of a node's job of tree `wt` of repository `r` that ran
    /// from `started_ms` to `ended_ms`.
    fn ran(started_ms: i64, ended_ms: i64) -> crate::types::Job {
        serde_json::from_value(serde_json::json!({
            "id": 7, "argv": ["cargo", "test"], "cwd": "/w/wt", "repo": "r",
            "checkout": {"kind": "worktree", "name": "wt"},
            "toolchain": "rust", "remote": true, "tokens": 1, "state": "ok",
            "enqueued_ms": started_ms, "started_ms": started_ms, "ended_ms": ended_ms,
            "exit": 0, "cpu_s": 1.0, "compile_server_cpu_s": 0.0, "peak_rss": 0
        }))
        .unwrap()
    }

    /// Two nodes take repository `r`, and tree `wt` last built on B. A new
    /// job of the tree goes to B although A has more free share; with B
    /// full it still goes to B while B's expected wait is short, and a job
    /// queued there stays and says why; once B's wait passes the extra time
    /// of a cold build (300 s without cold runs), it goes to A.
    #[test]
    fn a_job_goes_to_the_node_that_holds_its_trees_newest_build() {
        let file = "[remote.a]\nssh = \"ssh a\"\nrepositories = [\"r\"]\n\
            [remote.b]\nssh = \"ssh b\"\nrepositories = [\"r\"]\n";
        let (nodes, _) = crate::hostconfig::parse_all(file).unwrap();
        let r = Remotes::new(nodes, "endpoint");
        ready(&r, 0, 32, 0);
        ready(&r, 1, 4, 0);
        r.nodes.lock().unwrap()[1].done = vec![ran(10, 2_010)];
        let ask = crate::proto::PlaceAsk {
            repo: Some("r".into()),
            checkout: Some(crate::types::Checkout::Worktree { name: "wt".into() }),
            cwd: "/w/wt".into(),
            ..crate::proto::PlaceAsk::default()
        };
        let new = r.place(&ask, 1_000);
        assert_eq!(new.node, "b", "{new:?}");
        assert!(new.why.contains("newest build"), "{new:?}");
        let other = crate::proto::PlaceAsk {
            checkout: Some(crate::types::Checkout::Worktree { name: "x".into() }),
            ..ask.clone()
        };
        assert_eq!(
            r.place(&other, 1_000).node,
            "a",
            "another tree: the most free share"
        );

        // B is full: one run of 2 s over 4 slots, 0.5 s of wait.
        let later = 1_000 + HANDED_MS;
        ready(&r, 1, 4, 4);
        let full = r.place(&ask, later);
        assert_eq!(full.node, "b", "{full:?}");
        assert!(full.why.contains("expected wait 1 s"), "{full:?}");
        let mut queued = ran(0, 0);
        queued.state = crate::types::JobState::Queued;
        queued.started_ms = 0;
        queued.enqueued_ms = later - 10_000;
        match r.moves_or_stays(&queued, "b", later) {
            Some(Elsewhere::Stays(why)) => assert!(why.contains("newest build"), "{why}"),
            other => panic!("{other:?}"),
        }
        let from_b = crate::proto::PlaceAsk {
            from: Some("b".into()),
            tried: vec!["b".into()],
            waited_ms: Some(10_000),
            ..ask.clone()
        };
        assert_eq!(r.place(&from_b, later).node, "", "it stays on b");

        // 999 queued on B: 1,000 runs of 2 s over 4 slots is 500 s.
        r.nodes.lock().unwrap()[1].row.queued_jobs = 999;
        let moved = r.place(&ask, later);
        assert_eq!(moved.node, "a", "{moved:?}");
        assert!(
            moved.why.starts_with("b holds the newest build"),
            "{moved:?}"
        );
        assert_eq!(r.place(&from_b, later).node, "a", "it moves past 300 s");
        assert_eq!(
            r.moves_or_stays(&queued, "b", later),
            Some(Elsewhere::Moves("a".into()))
        );
    }

    /// A job this machine hands to a node goes to its tree's node when that
    /// one has room, also when another has more.
    #[test]
    fn a_handed_job_goes_to_its_trees_node_when_that_has_room() {
        let file = "[remote.a]\nssh = \"ssh a\"\n[remote.b]\nssh = \"ssh b\"\n";
        let (nodes, _) = crate::hostconfig::parse_all(file).unwrap();
        let r = Remotes::new(nodes, "endpoint");
        ready(&r, 0, 32, 0);
        ready(&r, 1, 4, 3);
        r.nodes.lock().unwrap()[1].done = vec![ran(10, 2_010)];
        let tree = crate::proto::PlaceAsk {
            repo: Some("r".into()),
            checkout: Some(crate::types::Checkout::Worktree { name: "wt".into() }),
            cwd: "/w/wt".into(),
            ..crate::proto::PlaceAsk::default()
        };
        assert_eq!(r.take_for(1_000, &[], Some(&tree)).unwrap().name, "b");
        assert_eq!(
            r.take_for(1_000, &[], Some(&tree)).unwrap().name,
            "a",
            "b's one free slot is taken"
        );
        assert_eq!(r.take(1_000, &[]).unwrap().name, "a");
    }

    /// A node held by a hold file beside the cluster file, past its
    /// deadline or not Ready gets no job.
    #[test]
    fn a_held_or_ended_node_gets_no_job() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("cluster.toml");
        std::fs::write(
            &path,
            "default_node = \"a\"\n[remote.a]\nssh = \"ssh a\"\n[remote.b]\nssh = \"ssh b\"\n",
        )
        .unwrap();
        let r = Remotes::load(Some(&path), "endpoint");
        ready(&r, 0, 4, 4);
        ready(&r, 1, 4, 0);
        let any = crate::proto::PlaceAsk::default();
        assert_eq!(
            r.place(&any, 1_000).node,
            "b",
            "a is full, b takes the overflow"
        );
        std::fs::write(d.path().join("node-hold.b"), "").unwrap();
        assert_eq!(
            r.place(&any, 1_000).node,
            "a",
            "b held: the default node, full"
        );
        std::fs::remove_file(d.path().join("node-hold.b")).unwrap();
        r.nodes.lock().unwrap()[1].row.deadline = Some("1970-01-01T00:00:01Z".into());
        assert_eq!(r.place(&any, 1_000 + HANDED_MS).node, "a");
        r.nodes.lock().unwrap()[0].row.state = NodeState::Gone;
        assert_eq!(r.place(&any, 1_000 + HANDED_MS).node, "", "no open node");
    }

    #[test]
    fn no_room_past_the_deadline_or_with_a_queue() {
        let mut row = Node {
            state: NodeState::Ready,
            slots: 8,
            ..Node::default()
        };
        assert_eq!(room(&row, &[], 0), 8);
        assert_eq!(room(&row, &[0, 1], 2), 6);
        row.deadline = Some("1970-01-01T00:00:10Z".into());
        assert_eq!(room(&row, &[], 9_999), 8);
        assert_eq!(room(&row, &[], 10_000), 0);
        row.deadline = None;
        row.queued_jobs = 1;
        assert_eq!(room(&row, &[], 0), 0);
        row.queued_jobs = 0;
        row.state = NodeState::Gone;
        assert_eq!(room(&row, &[], 0), 0);
        let nodes = parse("[remote.n]\nssh = \"node-only\"\n").unwrap();
        assert_eq!(Target::of(&nodes[0]), None);
    }

    #[test]
    fn a_handed_job_sends_what_git_ignores_unless_its_caller_said_0() {
        let t = Target {
            name: "node-1".into(),
            host: "node-1".into(),
            ssh: vec!["ssh".into()],
            slot_path: "slot".into(),
        };
        // A caller that is not the node route (a script calling the real
        // binary) set nothing: the host's default sends ignored files.
        let plain = child_env(&["PATH=/usr/bin".into()], &t, true);
        assert!(
            plain.iter().any(|e| e == "SLOT_SYNC_IGNORED=1"),
            "{plain:?}"
        );
        assert!(sends_ignored(&plain));
        // The caller's 0 keeps every .gitignore applied.
        let kept = child_env(&["SLOT_SYNC_IGNORED=0".into()], &t, true);
        assert_eq!(
            kept.iter()
                .filter(|e| e.starts_with("SLOT_SYNC_IGNORED="))
                .collect::<Vec<_>>(),
            ["SLOT_SYNC_IGNORED=0"]
        );
        assert!(!sends_ignored(&kept));
        // `spill_sync_ignored = false` on the host: the caller decides.
        let off = child_env(&["PATH=/usr/bin".into()], &t, false);
        assert!(!sends_ignored(&off), "{off:?}");
        let asked = child_env(&["SLOT_SYNC_IGNORED=1".into()], &t, false);
        assert!(sends_ignored(&asked));
    }

    #[test]
    fn the_host_file_names_the_sync_mode_of_handed_jobs() {
        let on = crate::hostconfig::parse_registry("").unwrap();
        assert!(on.spill.sync_ignored);
        let off = crate::hostconfig::parse_registry("spill_sync_ignored = false\n").unwrap();
        assert!(!off.spill.sync_ignored);
    }

    #[test]
    fn the_client_gets_the_node_and_the_command() {
        let t = Target {
            name: "node-1".into(),
            host: "node-1".into(),
            ssh: vec!["ssh".into(), "-p".into(), "2222".into()],
            slot_path: "slot".into(),
        };
        let env = child_env(
            &[
                "PATH=/usr/bin".into(),
                "SLOT_HOST=old".into(),
                "SLOT_REMOTE_SAME_PATH=0".into(),
                "SLOT_JOB=9".into(),
            ],
            &t,
            false,
        );
        assert_eq!(
            env,
            [
                "PATH=/usr/bin",
                "SLOT_HOST=node-1",
                "SLOT_SSH=ssh -p 2222",
                "SLOT_REMOTE=slot",
                "SLOT_REMOTE_SAME_PATH=1",
                "SLOT_SPILLED=1"
            ]
        );
        let mut r = req(&["cargo", "build"]);
        r.timeout_s = Some(600);
        assert_eq!(
            child_argv(Path::new("/usr/bin/slot"), &r),
            [
                "/usr/bin/slot",
                "run",
                "--timeout",
                "600",
                "--",
                "cargo",
                "build"
            ]
        );
        let mut rooted = req(&["cargo", "test"]);
        rooted.roots = vec!["/w/c".into(), "/w/d".into()];
        assert_eq!(
            child_argv(Path::new("/usr/bin/slot"), &rooted),
            [
                "/usr/bin/slot",
                "run",
                "--root",
                "/w/c",
                "--root",
                "/w/d",
                "--",
                "cargo",
                "test"
            ],
            "the roots named on the command line go with the job"
        );
        let mut g = req(&["cargo", "test"]);
        g.needs = vec!["gpu".into()];
        assert_eq!(
            child_argv(Path::new("/usr/bin/slot"), &g),
            [
                "/usr/bin/slot",
                "run",
                "--needs",
                "gpu",
                "--",
                "cargo",
                "test"
            ],
            "the node's daemon holds the device too"
        );
        let mut w = req(&["cargo", "test", "--no-run"]);
        w.warm = true;
        assert_eq!(
            child_argv(Path::new("/usr/bin/slot"), &w),
            [
                "/usr/bin/slot",
                "run",
                "--warm",
                "--",
                "cargo",
                "test",
                "--no-run"
            ],
            "a warm-up stays one on the node"
        );
    }
}

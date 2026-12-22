//! The client side of `slot <command…>`.
//!
//! Local mode talks to the daemon on this machine through its unix socket.
//! Remote mode (`SLOT_HOST` set) rsyncs the repository to the server and
//! talks to the daemon through `ssh $SLOT_HOST slot proxy`. When no daemon
//! answers, the call waits for one and then exits without running the
//! command, unless `SLOT_LOCAL_FALLBACK` asks it to run here. A job sent to
//! a server whose daemon does not answer is sent again until it does, for
//! up to `SLOT_NODE_WAIT` ([`NodeWait`]).

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use std::fmt::Write as _;

use anyhow::{Context as _, Result, anyhow};
use sha2::{Digest, Sha256};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

use crate::artifacts;
use crate::never_sync;
use crate::paths;
use crate::proto::{Frame, Request, Workspace};
use crate::repo_config::{self, RepoConfig};
use crate::return_sync;
use crate::same_path;
use crate::sync;
use crate::toolchain;
use crate::types::Checkout;

/// How long a queued job waits for an upgrading daemon to come back.
pub const UPGRADE_WAIT: Duration = Duration::from_secs(600);

/// Interval between connection attempts while the daemon upgrades.
const UPGRADE_POLL: Duration = Duration::from_millis(500);

/// The signal that ended this client (SIGINT, SIGTERM or SIGHUP), 0 while none.
static SIGNALLED: AtomicI32 = AtomicI32::new(0);

/// Closes the current connection to the daemon, so it cancels the job.
type Closer = Box<dyn FnMut() + Send>;
static CLOSER: Mutex<Option<Closer>> = Mutex::new(None);

/// The signal that ended this client, if one did.
fn signalled() -> Option<i32> {
    match SIGNALLED.load(Ordering::SeqCst) {
        0 => None,
        s => Some(s),
    }
}

/// Installs, once per process, the thread that handles SIGINT, SIGTERM and
/// SIGHUP: it records the signal, then closes the current connection (the
/// daemon cancels the job), then exits with 128 + signal. The record comes
/// first, so the main thread, which sees the connection close, never takes
/// that for a daemon upgrade and never sends the job again.
fn handle_signals() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let Ok(mut signals) = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP]) else {
            return;
        };
        std::thread::spawn(move || {
            if let Some(sig) = signals.forever().next() {
                SIGNALLED.store(sig, Ordering::SeqCst);
                if let Some(close) = CLOSER.lock().ok().as_mut().and_then(|c| c.as_mut()) {
                    close();
                }
                std::process::exit(128 + sig);
            }
        });
    });
}

/// Client settings, read from `SLOT_*` variables.
#[derive(Debug, Clone, Default)]
// Each flag is a switch of its own that the client reads alone.
#[allow(clippy::struct_excessive_bools)]
pub struct Settings {
    /// Remote ssh host; `None` = local daemon.
    pub host: Option<String>,
    /// ssh command and options.
    pub ssh: Vec<String>,
    /// Remote workspace root.
    pub ws_root: String,
    /// slot executable on the remote host.
    pub remote_slot: String,
    /// Extra variable names forwarded to a remote host.
    pub extra_env: HashSet<String>,
    /// Local daemon socket.
    pub socket: PathBuf,
    /// `--fetch` paths, relative to the repository root, copied back from
    /// the server after a remote job exits 0.
    pub fetch: Vec<String>,
    /// `--tokens N` or `SLOT_TOKENS`: slots the job holds in place of its
    /// toolchain's count; the daemon caps it.
    pub tokens: Option<u32>,
    /// `--priority <level>` or `SLOT_PRIORITY`: the job's own queue level;
    /// a rule of the daemon's table for the repository wins over it.
    pub priority: Option<crate::types::Priority>,
    /// `--timeout <duration>` or `SLOT_TIMEOUT`: seconds the job may run in
    /// place of the daemon's run-time limit; the daemon caps it.
    pub timeout: Option<u64>,
    /// `SLOT_LOCAL_FALLBACK` set and not `0`: with no daemon answering, run
    /// the command here, outside the pool, in place of exiting with
    /// [`NOT_RUN`].
    pub fallback: bool,
    /// `SLOT_SYNC_STALL` and `SLOT_SYNC_LIMIT`: when a remote sync is
    /// killed and the job runs on this machine's daemon instead;
    /// `SLOT_UPLOAD_BWLIMIT` and `SLOT_UPLOAD_SLOTS`: the cap of an upload
    /// and how many run at once.
    pub sync: sync::Bounds,
    /// `SLOT_REMOTE_SAME_PATH` set and not `0`: the server mirrors the
    /// tree at its absolute path here, and the job runs there.
    pub same_path: bool,
    /// `--here`: the job goes to this machine's daemon whatever `SLOT_HOST`
    /// says, and carries the reason [`crate::server::spill::HERE`], so the
    /// daemon never hands it to a node.
    pub here: bool,
    /// `slot warm`, or `slot run --warm` from a daemon that hands a warm-up
    /// to a node: the daemon answers at once and runs the job without the
    /// client, at its lowest level ([`Request::warm`]).
    pub warm: bool,
    /// `SLOT_NO_PRODUCTS` set and not `0`: a remote cargo job's products
    /// do not come back ([`artifacts::NO_PRODUCTS_ENV`]).
    pub no_products: bool,
    /// `SLOT_NODE_WAIT`: how long a job waits for a server whose daemon
    /// does not answer, and how often it is sent again. No wait for a job
    /// this machine's daemon handed to a node (`SLOT_SPILLED` with
    /// `SLOT_PHASES_FILE`); a wrapper's `SLOT_SPILLED` alone waits.
    pub node_wait: NodeWait,
    /// `SLOT_RETURN_SYNC`, and `SLOT_SHIM_PID` of a host wrapper: whether a
    /// remote job's changes to its tree come back ([`return_sync::wanted`]).
    pub return_sync: bool,
    /// `--root`: roots of the job's workspace beside the repository of the
    /// working directory, as named (`crate::roots`).
    pub roots: Vec<PathBuf>,
    /// `--root-from PATH=DIR`: roots that get, for this job, the files of
    /// another directory, as named (`crate::roots::replaced`).
    pub root_from: Vec<String>,
    /// `--needs`: the devices the job needs, as named; the job then goes to
    /// this machine's daemon, which places it, whatever `SLOT_HOST` says,
    /// unless this client runs a job that daemon handed to a node
    /// ([`Settings::handed`]).
    pub needs: Vec<String>,
    /// This process is the client of a job this machine's daemon handed to
    /// a node ([`crate::server::spill::handed`]).
    pub handed: bool,
}

/// Names how long a job sent to a server waits for the server's daemon.
pub const NODE_WAIT_ENV: &str = "SLOT_NODE_WAIT";

/// The wait without [`NODE_WAIT_ENV`]: longer than the longest time a
/// daemon that was told to stop lets its jobs run (30 minutes).
pub const DEFAULT_NODE_WAIT: Duration = Duration::from_secs(35 * 60);

/// How often a job is sent again to a server whose daemon does not answer.
const NODE_POLL: Duration = Duration::from_secs(5);

/// What a job sent to a server does while the server's daemon does not
/// answer: a daemon that was told to stop removes its socket and lets its
/// jobs end before it starts again, and a reloading one drops the jobs it
/// has not started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeWait {
    /// How long the job is sent again before the call ends as a remote
    /// build that did not start; zero = the first lost connection ends
    /// the call.
    pub bound: Duration,
    /// The time between two sends.
    pub poll: Duration,
}

impl Default for NodeWait {
    fn default() -> Self {
        Self {
            bound: DEFAULT_NODE_WAIT,
            poll: NODE_POLL,
        }
    }
}

/// A duration from variable `name`, or `default` with a line on stderr when
/// it does not parse.
fn duration_var(name: &str, default: Duration) -> Duration {
    duration_of(name, std::env::var(name).ok().as_deref(), default)
}

/// [`duration_var`] of the variable's value.
fn duration_of(name: &str, value: Option<&str>, default: Duration) -> Duration {
    match value.filter(|v| !v.is_empty()) {
        None => default,
        Some(v) => crate::run_limit::parse_duration(v).map_or_else(
            |e| {
                eprintln!("slot: {name}: {e}; using {} s", default.as_secs());
                default
            },
            Duration::from_secs,
        ),
    }
}

/// The bound of [`NodeWait`] from the value of [`NODE_WAIT_ENV`]: a
/// duration as the other settings take it, and `0` for no wait. A job this
/// machine's daemon handed to a node (`handed`,
/// [`crate::server::spill::handed`]) does not wait, whatever the
/// value: its client ends with [`crate::server::spill::INFRA_EXIT`] and the
/// daemon queues the job here again, and a wait would count as the job's
/// run time here.
fn node_wait_of(value: Option<&str>, handed: bool) -> Duration {
    if handed {
        return Duration::ZERO;
    }
    match value {
        Some("0" | "0s" | "0m" | "0h") => Duration::ZERO,
        v => duration_of(NODE_WAIT_ENV, v, DEFAULT_NODE_WAIT),
    }
}

impl Settings {
    /// Reads `SLOT_HOST`, `SLOT_SSH`, `SLOT_WSROOT`, `SLOT_REMOTE`,
    /// `SLOT_ENV`, `SLOT_SOCKET`, `SLOT_LOCAL_FALLBACK`, `SLOT_SYNC_STALL`,
    /// `SLOT_SYNC_LIMIT`, `SLOT_REMOTE_SAME_PATH`, `SLOT_NO_PRODUCTS`,
    /// `SLOT_NODE_WAIT`, `SLOT_RETURN_SYNC` and `SLOT_SHIM_PID`.
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let ssh = var("SLOT_SSH").map_or_else(
            || {
                let runtime =
                    paths::runtime_dir().map_or_else(|| ".".into(), |d| d.display().to_string());
                [
                    "ssh",
                    "-o",
                    "ControlMaster=auto",
                    "-o",
                    "ControlPersist=10m",
                    "-o",
                    &format!("ControlPath={runtime}/slot-ssh-%C"),
                    "-o",
                    "ConnectTimeout=3",
                ]
                .iter()
                .map(|s| (*s).to_string())
                .collect()
            },
            |s| s.split_whitespace().map(String::from).collect(),
        );
        Self {
            host: var("SLOT_HOST"),
            ssh,
            ws_root: var("SLOT_WSROOT").unwrap_or_else(|| paths::DEFAULT_REMOTE_WSROOT.into()),
            remote_slot: var("SLOT_REMOTE").unwrap_or_else(|| "slot".into()),
            extra_env: var("SLOT_ENV")
                .map(|s| {
                    s.split(',')
                        .map(|x| x.trim().to_string())
                        .filter(|x| !x.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            socket: var("SLOT_SOCKET").map_or_else(paths::default_socket, PathBuf::from),
            fetch: Vec::new(),
            tokens: None,
            priority: None,
            timeout: None,
            fallback: var("SLOT_LOCAL_FALLBACK").is_some_and(|v| v != "0"),
            same_path: var("SLOT_REMOTE_SAME_PATH").is_some_and(|v| v != "0"),
            here: false,
            warm: false,
            no_products: var(artifacts::NO_PRODUCTS_ENV).is_some_and(|v| v != "0"),
            sync: sync::Bounds {
                stall: duration_var("SLOT_SYNC_STALL", sync::DEFAULT_STALL),
                limit: duration_var("SLOT_SYNC_LIMIT", sync::DEFAULT_LIMIT),
                bwlimit: sync::count_of(var(sync::BWLIMIT_ENV).as_deref(), sync::DEFAULT_BWLIMIT),
                upload_slots: sync::count_of(
                    var(sync::UPLOAD_SLOTS_ENV).as_deref(),
                    sync::DEFAULT_UPLOAD_SLOTS,
                ),
                send_ignored: var(sync::SYNC_IGNORED_ENV).is_some_and(|v| v != "0"),
            },
            node_wait: NodeWait {
                // Only the daemon's own client of a handed job skips the
                // wait: `SLOT_SPILLED` alone is a wrapper's, whose job has
                // no daemon to queue it again.
                bound: node_wait_of(
                    var(NODE_WAIT_ENV).as_deref(),
                    crate::server::spill::handed(),
                ),
                poll: NODE_POLL,
            },
            return_sync: return_sync::wanted(
                var(return_sync::ENV).as_deref(),
                var(return_sync::WRAPPER_ENV).as_deref(),
            ),
            roots: Vec::new(),
            root_from: Vec::new(),
            needs: Vec::new(),
            handed: crate::server::spill::handed(),
        }
    }
}

impl Settings {
    /// These settings with the node of `p` in place of the build server
    /// (`SLOT_HOST`, `SLOT_SSH`, `SLOT_REMOTE`): a job that moved there.
    #[must_use]
    pub fn moved_to(&self, p: &crate::proto::Placed) -> Self {
        let mut s = self.clone();
        s.host = Some(p.host.clone());
        if !p.ssh.is_empty() {
            s.ssh.clone_from(&p.ssh);
        }
        if !p.slot_path.is_empty() {
            s.remote_slot.clone_from(&p.slot_path);
        }
        s
    }
}

/// Runs `argv` through the daemon and returns the exit code to use.
pub fn run(argv: &[String], s: &Settings) -> i32 {
    if nested() {
        // A `cargo install --git` inside a job (the PATH shim sends it
        // here) fetches with the job's checkout's own git settings, never
        // the account's, and says whose. It builds into no target
        // directory the job's environment names (`install_git`, "No target
        // directory"): the daemon's for the outer job, or the caller's.
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        if crate::install_git::names_git(argv) {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            if let Some(here) = crate::install_git::here_env(argv, git_info(&cwd).0.as_deref()) {
                eprintln!("{}", here.line);
                cmd.envs(here.env);
            }
            for var in crate::install_git::TARGET_VARS {
                cmd.env_remove(var);
            }
        }
        return run_command(&mut cmd, &argv[0]);
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let CheckoutInfo {
        top,
        git_dirs,
        repo,
        checkout,
    } = checkout_info(&cwd);
    // The roots named with `--root`: one that is not there ends the call.
    let named = match crate::roots::named(&cwd, &s.roots) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("slot: {e}");
            return 2;
        }
    };
    // The roots `--root-from` replaces for this job: an entry that does not
    // name two directories ends the call.
    let replaced = match crate::roots::replaced(&cwd, top.as_deref().unwrap_or(&cwd), &s.root_from)
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("slot: {e}");
            return 2;
        }
    };
    let mut req = new_request(argv, s, repo, checkout);
    // The devices `--needs` names and those `.slot.toml` names for the
    // command; a name that is no device ends the call.
    let listed_needs = top
        .as_deref()
        .map(|t| needs_listed(t, argv))
        .unwrap_or_default();
    req.needs = match crate::devices::parse_needs(&[req.needs.clone(), listed_needs].concat()) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("slot: {e}");
            return 2;
        }
    };
    // Each root by the path the job names it with as well as the directory
    // it resolves to: a link on that path is made on a node (issue #234).
    // A daemon that hands the job to a node names the `--root` ones as the
    // caller did, links not resolved.
    let named_roots = crate::roots::names(
        top.as_deref(),
        &cwd,
        &s.roots,
        &node_vars(argv, s),
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
        same_path_root().as_deref(),
        &never_sync::denied,
        &replaced,
    );
    req.roots = s
        .roots
        .iter()
        .map(|g| {
            never_sync::lexical(&cwd.join(g))
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    // The never-sync list holds whatever `SLOT_HOST` says: its reason also
    // keeps the daemon from handing the job to a node. So does a git
    // dependency of the checkout on a deny list, and, when the host has an
    // allow list, a tree none of whose remotes it names.
    let never = never_sync::of_job(&never_sync::Job {
        cwd: &cwd,
        top: top.as_deref(),
        git_dirs: &git_dirs,
        argv,
    })
    .or_else(|| crate::git_deps::of_job(top.as_deref(), &cwd))
    .or_else(|| crate::install_git::of_job(argv, top.as_deref(), &cwd))
    .or_else(|| crate::allow_origins::of_job(top.as_deref(), &cwd));
    // The other roots of the workspace pass the same rules: one that is
    // refused keeps the job here; one `.slot.toml` names that is missing
    // ends a remote job (`remote`), and a local one names it so no node
    // takes it.
    let declared = match &never {
        None => crate::roots::check(
            top.as_deref(),
            top.as_deref().unwrap_or(&cwd),
            &named,
            same_path_root().as_deref(),
            &node_vars(argv, s),
            std::env::var_os("HOME").map(PathBuf::from).as_deref(),
            &replaced,
        ),
        Some(_) => Ok(Vec::new()),
    };
    let never = never.or_else(|| match &declared {
        Err(crate::roots::Problem::Refused(why)) => Some(why.clone()),
        _ => None,
    });
    if let Some(reason) = &never {
        req.local_reason.clone_from(reason);
    } else if let Err(crate::roots::Problem::Missing(why)) = &declared
        && req.local_reason.is_empty()
    {
        req.local_reason.clone_from(why);
    }
    // A replaced root exists only on a node: a job that would run here
    // does not run.
    if !replaced.is_empty() {
        let here = if crate::gate::dir_from_env().is_some() {
            Some("it runs in a gate's sandbox".to_string())
        } else if let Some(reason) = &never {
            Some(reason.clone())
        } else if s.host.is_none() {
            Some("no build node: SLOT_HOST is not set".into())
        } else if s.here {
            Some("--here".into())
        } else {
            None
        };
        if let Some(why) = here {
            eprintln!("slot: {}", replaced_here(&why));
            return 2;
        }
    }
    if let Some(dir) = crate::gate::dir_from_env() {
        local_fields(&mut req, &cwd);
        return crate::gate::submit(&dir, &req);
    }
    // The node the caller named with a `SLOT_NODE` of its own
    // (`named_node`). The client a daemon started for a node of its choice,
    // a handed job's or a warm-up's, has none.
    let pinned = if s.handed || s.warm {
        None
    } else {
        crate::named_node::of_env()
    };
    let mut listed = None;
    let host = if never.is_some() {
        None
    } else {
        remote_host(&mut req, s, || {
            listed = listed_local(top.as_deref(), argv);
            listed.is_some()
        })
    };
    // A job that does not go to the node its caller named runs nowhere:
    // one line with the reason, before a daemon is asked. `--here` is the
    // caller's own word for this machine and wins, said in one line.
    if host.is_none()
        && let Some(node) = &pinned
    {
        let wrapper = std::env::var(crate::server::spill::LOCAL_REASON_ENV).unwrap_or_default();
        let kept = crate::named_node::Kept {
            here: s.here,
            reason: &req.local_reason,
            wrapper: &wrapper,
            listed: listed.as_deref(),
            needs: &req.needs,
        };
        match crate::named_node::verdict(&kept) {
            crate::named_node::Verdict::Here => {
                eprintln!("slot: {}", crate::named_node::here_wins(node));
            }
            crate::named_node::Verdict::Refused(why) => {
                eprintln!("slot: {}", crate::named_node::refusal(node, &why));
                return crate::named_node::REFUSED_EXIT;
            }
        }
    }
    // The job goes to the build server of `SLOT_HOST`. With a node named,
    // that is the named node's machine by the registry (its host, its ssh
    // command and its `slot`), or the job runs nowhere: an environment
    // that held a route before the caller named the node would send the
    // job to another machine under that name.
    if let (Some(node), Some(host)) = (&pinned, host) {
        let file = crate::hostconfig::client_path();
        let route = crate::named_node::Route {
            host,
            ssh: &s.ssh,
            remote: &s.remote_slot,
        };
        let other = crate::named_node::other_host(
            node,
            route,
            file.as_deref(),
            crate::hostconfig::load_registry,
        );
        if let Some(why) = other {
            eprintln!(
                "slot: {}",
                crate::named_node::host_refusal(node, host, &why)
            );
            return crate::named_node::REFUSED_EXIT;
        }
    }
    if let (Some(reason), Some(host), false) = (&never, &s.host, s.here) {
        // Only the daemon that handed the job to the node queues it here
        // again. With `SPILLED_ENV` from a caller's environment alone, the
        // exit would be a job that ran nowhere.
        if crate::server::spill::handed() {
            eprintln!("slot: {reason}: the tree is not synced to {host}");
            return crate::server::spill::INFRA_EXIT;
        }
        eprintln!("slot: {reason}: the tree is not synced to {host}; running on this machine");
    }
    if let Some(entry) = &listed {
        eprintln!(
            "slot: {} lists `{entry}` as local: running on this machine",
            repo_config::FILE
        );
    }
    if host.is_none() && !replaced.is_empty() {
        let why = if req.local_reason.is_empty() {
            format!("it needs {}", req.needs.join(", "))
        } else {
            req.local_reason.clone()
        };
        eprintln!("slot: {}", replaced_here(&why));
        return 2;
    }
    if let Some(host) = host {
        // A root that lies in another root goes with that root's sync, not
        // its own: said once, so its own rules are not taken to apply.
        if declared.is_ok() {
            for h in crate::roots::held_of(
                top.as_deref(),
                top.as_deref().unwrap_or(&cwd),
                &named,
                &node_vars(argv, s),
                std::env::var_os("HOME").map(PathBuf::from).as_deref(),
                &replaced,
            ) {
                eprintln!("{}", h.line());
            }
        }
        let wanted = if s.warm {
            // A warm-up builds for the node: nothing comes back.
            None
        } else {
            artifacts::plan(argv)
        };
        // With `SLOT_NO_PRODUCTS` the command runs as written, and the plan
        // only says when to print that nothing came back.
        let (plan, skipped) = if s.no_products {
            (None, wanted)
        } else {
            (wanted, None)
        };
        if let Some(p) = &plan {
            req.argv.clone_from(&p.argv);
        }
        req.fetch_once = crate::cargo_fetch::applies(argv);
        // A same-path job outside any git checkout mirrors its working
        // directory as the tree.
        let top = top.or_else(|| keeps_path(s, &cwd).then(|| cwd.clone()));
        // What a go command builds into the tree comes back like a cargo
        // job's products, and `SLOT_NO_PRODUCTS` turns it off the same way.
        let go = top
            .as_deref()
            .filter(|_| !s.warm)
            .and_then(|top| artifacts::go_output(argv)?.product(&cwd, top, keeps_path(s, top)));
        let (go, go_skipped) = if s.no_products {
            (None, go)
        } else {
            (go, None)
        };
        let mut go_before = None;
        // Each root of the workspace: what its sync sent, and the root on
        // the node before the job. The return sync compares both with what
        // the job left.
        let mut back_before = Vec::new();
        let mut sent_files: Vec<SentRoot> = Vec::new();
        // What the job lands on the node, claimed from before its first
        // sync to its end (`sync::Landing`).
        let mut landing: Option<sync::Landing> = None;
        // The tree is synced once; the request is sent until the server's
        // daemon answers, each time with a collector of its own.
        let mut collector = None;
        // While this job runs on the node, from its start frame to the end
        // of what comes back, a sync of one of its roots by another job
        // deletes there only what is gone here. Not while the job waits for
        // a daemon that does not answer or is queued there, nor when it runs
        // here.
        let mut tree_jobs: Option<Vec<sync::TreeJob>> = None;
        let register = |roots: &[SentRoot]| {
            let dir = sync::tree_jobs_dir();
            roots
                .iter()
                .filter_map(|r| sync::TreeJob::register(dir.as_deref()?, &r.at))
                .collect::<Vec<_>>()
        };
        // A job the route placed moves to another node with room while it
        // waits on one without; a node its caller pinned keeps it.
        let mut mover = Mover::of(s, &req, &cwd);
        // Shown on this machine's daemon from before the scan of the tree to
        // the job's end (`track`).
        let placed_why = std::env::var(crate::hostconfig::PLACED_WHY_ENV).unwrap_or_default();
        let track = crate::track::Tracker::start_movable(
            &s.socket,
            &req,
            &cwd,
            host,
            crate::track::handed_job(),
            mover.as_ref().map(|_| placed_why.as_str()),
        );
        // What a move starts again from: the request before its first sync,
        // and the settings of the node it goes to.
        let base = req.clone();
        let mut cur = s.clone();
        cur.host = Some(host.clone());
        let sent = loop {
            let s = &cur;
            let host = s.host.as_deref().unwrap_or_default();
            let sent = remote(
                host,
                top.as_deref(),
                &cwd,
                &declared,
                &named_roots,
                &replaced,
                &mut landing,
                &track,
                &mut req,
                s,
            )
            .and_then(|files| {
                track.phase(&crate::track::queued_on(host));
                sent_files = files;
                if s.return_sync && !s.warm {
                    for r in &sent_files {
                        let tree = mirror_path(&r.at, &req, s);
                        let node = artifacts::Source {
                            host,
                            ssh: &s.ssh,
                            target: &tree,
                        };
                        back_before.push(return_sync::list(&node, &s.sync));
                    }
                }
                // After the sync, which may delete below the path, and before
                // the job: what the path holds on the node without this job.
                if let (Some(g), Some(top)) = (&go, top.as_deref()) {
                    let tree = mirror_path(top, &req, s);
                    let src = artifacts::Source {
                        host,
                        ssh: &s.ssh,
                        target: &tree,
                    };
                    go_before = Some(artifacts::list(&src, &g.rel, &s.sync));
                }
                send_waiting(
                    host,
                    s.node_wait,
                    |again| proxy(host, s, again),
                    |c| {
                        collector = plan.as_ref().map(|p| artifacts::Collector::new(p.strip));
                        // Registered at the start frame: the job then runs there.
                        talk_with(
                            c,
                            &req,
                            collector.as_mut(),
                            &mut || {
                                if tree_jobs.is_none() {
                                    tree_jobs = Some(register(&sent_files));
                                    track.started();
                                    // A handed job has its line, with the
                                    // id here, from the daemon.
                                    if !s.handed {
                                        let id = JOB_ID.load(Ordering::SeqCst);
                                        eprintln!("slot: job {id} of {host} runs there");
                                    }
                                }
                            },
                            mover.as_ref(),
                        )
                    },
                    &mut |waits| {
                        if waits {
                            track.phase(crate::track::NODE_DRAINING);
                        } else {
                            track.phase(&crate::track::queued_on(host));
                        }
                    },
                    &mut std::io::stderr(),
                )
            });
            // Its node took the job back before it started: it goes to the
            // node with room, synced there from the start.
            if matches!(sent, Ok(Ended::Withdrawn))
                && let Some(next) = mover.as_mut().and_then(Mover::take)
            {
                eprintln!(
                    "slot: job moves from {host} to node {}: {}",
                    next.node, next.why
                );
                track.moved(&next.host, &next.why);
                cur = cur.moved_to(&next);
                req = base.clone();
                go_before = None;
                back_before.clear();
                sent_files.clear();
                collector = None;
                continue;
            }
            break sent;
        };
        let s = &cur;
        let host = s.host.as_deref().unwrap_or_default();
        let why = match sent {
            Ok(Ended::Fallback(msg)) => msg,
            Ok(ended) => {
                let ran = matches!(ended, Ended::Exit(_));
                let mut code = ended.code();
                let job_code = code;
                let back = Instant::now();
                let mut came_back = false;
                if let (Some(p), Some(col), Some(top)) = (&plan, &collector, top.as_deref())
                    && ran
                    && (code == 0 || p.when == artifacts::When::AnyExit)
                {
                    came_back = true;
                    code = products_back(host, top, &cwd, s, col, code);
                }
                if let (Some(g), Some(before), Some(top)) = (&go, &go_before, top.as_deref())
                    && ran
                    && code == 0
                {
                    came_back = true;
                    let tree = mirror_path(top, &req, s);
                    let src = artifacts::Source {
                        host,
                        ssh: &s.ssh,
                        target: &tree,
                    };
                    code = go_back(&src, top, s, g, before);
                }
                // A job that exits 3 may not have run: its roots are left as
                // they are.
                if !back_before.is_empty() && ran && job_code != crate::server::spill::INFRA_EXIT {
                    came_back = true;
                    for (r, before) in sent_files.iter().zip(&back_before) {
                        let tree = mirror_path(&r.at, &req, s);
                        let node = artifacts::Source {
                            host,
                            ssh: &s.ssh,
                            target: &tree,
                        };
                        return_sync::back(&node, &r.from, before, &r.sent, &s.sync);
                    }
                }
                let skipped = skipped
                    .as_ref()
                    .is_some_and(|p| code == 0 || p.when == artifacts::When::AnyExit)
                    || (go_skipped.is_some() && code == 0);
                if skipped && ran {
                    eprintln!(
                        "slot: artifacts not fetched: {} is set",
                        artifacts::NO_PRODUCTS_ENV
                    );
                }
                code = match top.as_deref() {
                    Some(top) if req.workspace.is_some() && code == 0 && !s.fetch.is_empty() => {
                        came_back = true;
                        fetch(host, top, &mirror_path(top, &req, s), &job_target(), s)
                    }
                    _ => code,
                };
                let back_ms = came_back.then(|| millis(back.elapsed()));
                record_phases(host, s, &req, argv, back_ms);
                track.ended_with(code, job_used());
                return code;
            }
            // A lock file the fetch here may not update is out of date: a
            // caller's job runs nowhere. Not on this machine's daemon,
            // whatever `SLOT_REMOTE_FALLBACK` says. The client of a job this
            // machine's daemon handed to a node says the same line and ends
            // as a remote start that failed, so that daemon queues the job
            // here again: its caller named no node, the lock file is as it
            // was, and here the job runs as it would without a node. Not a
            // warm-up that daemon handed on: it exists to warm the node's
            // cache, and on this machine it would only add load. It ends as
            // a caller's job does and builds nowhere.
            Err(e) if e.is::<crate::git_deps::StaleLock>() => {
                drop(tree_jobs);
                drop(landing);
                drop(track);
                if s.handed && !s.warm {
                    eprintln!("slot: {e}; the tree is not synced to {host}");
                    return crate::server::spill::INFRA_EXIT;
                }
                eprintln!("slot: {e}; the job did not run");
                return crate::git_deps::STALE_LOCK_EXIT;
            }
            Err(e) => format!("{e:#}"),
        };
        // The job did not run on the node: it names no tree there, and its
        // row there ends.
        drop(tree_jobs);
        drop(landing);
        drop(track);
        // A job whose caller named its node runs on that node or nowhere:
        // not on this machine's daemon, whatever `SLOT_REMOTE_FALLBACK`
        // says. The exit is the one of a remote start that failed.
        if let Some(node) = &pinned {
            eprintln!("slot: {}", crate::named_node::not_started(host, &why, node));
            return crate::server::spill::INFRA_EXIT;
        }
        // A job the daemon handed to a node goes back to the daemon's queue.
        if std::env::var_os(crate::server::spill::SPILLED_ENV).is_some_and(|v| !v.is_empty()) {
            eprintln!("slot: remote build on {host} did not start ({why})");
            return crate::server::spill::INFRA_EXIT;
        }
        // A job sent to a server runs here only when the caller asks for it,
        // and never one whose roots `--root-from` replaces.
        if !replaced.is_empty() {
            eprintln!(
                "slot: remote build on {host} did not start ({why}); the job did not run (--root-from: a replaced root exists only on a node)"
            );
            return crate::server::spill::INFRA_EXIT;
        }
        if !local_fallback() {
            eprintln!(
                "slot: remote build on {host} did not start ({why}); the job did not run (set {FALLBACK_ENV}=local to run it on this machine's daemon instead)"
            );
            return crate::server::spill::INFRA_EXIT;
        }
        eprintln!(
            "slot: remote build on {host} did not start ({why}); running it on this machine's daemon"
        );
        here_after_remote(&mut req, argv, &why);
        local_fields(&mut req, &cwd);
        return submit_local(&s.socket, &req, &Waits::of(s));
    }
    local_fields(&mut req, &cwd);
    past_the_node_route(&mut req, s);
    submit_local(&s.socket, &req, &Waits::of(s))
}

/// The line that ends a job whose roots `--root-from` replaces when it would
/// run on this machine, for `why`: the replacement exists only on a node.
fn replaced_here(why: &str) -> String {
    format!(
        "--root-from replaces a root only on a build node in same-path mode, and this job would \
         run on this machine ({why}); the job did not run"
    )
}

/// One root a remote job synced ([`remote`]).
struct SentRoot {
    /// The root's path: where it is on the node in same-path mode, the job's
    /// tree's mirror otherwise.
    at: PathBuf,
    /// The directory here its files came from: `at`, but for a root the job
    /// replaced (`--root-from`). What the job changes there comes back here.
    from: PathBuf,
    /// What its sync sent.
    sent: return_sync::Sent,
}

/// `req`, a job that needs a device and goes to this machine's daemon
/// although `SLOT_HOST` is set ([`remote_host`]), without the
/// [`crate::server::spill::SPILLED_ENV`] a node-mode wrapper sets beside
/// `SLOT_HOST`: that marker is of the node route the job does not take, and
/// the daemon would read it as a job a node sent back and place it nowhere.
fn past_the_node_route(req: &mut Request, s: &Settings) {
    if req.needs.is_empty() || s.host.is_none() || s.handed {
        return;
    }
    let marker = format!("{}=", crate::server::spill::SPILLED_ENV);
    req.env.retain(|e| !e.starts_with(&marker));
}

/// `req`, made the request of job `argv` on this machine's daemon after
/// its remote start failed with `why`: nothing of the node's run stays in
/// it (its workspace, sync, the roots it synced and the paths it names
/// them by).
fn here_after_remote(req: &mut Request, argv: &[String], why: &str) {
    req.argv = argv.to_vec();
    req.workspace = None;
    req.fetch_once = false;
    req.sync_ms = None;
    req.sync_bytes = None;
    req.extra_trees.clear();
    req.root_paths.clear();
    req.root_from.clear();
    req.local_reason = sync_failed(why);
}

/// Names the one value, `local`, that lets a remote job that cannot start
/// run on this machine's daemon instead.
pub const FALLBACK_ENV: &str = "SLOT_REMOTE_FALLBACK";

/// Whether `SLOT_REMOTE_FALLBACK=local` is set.
fn local_fallback() -> bool {
    std::env::var(FALLBACK_ENV).is_ok_and(|v| v.trim() == "local")
}

/// The request for `argv` before its route is known. With `--here` it
/// carries the reason [`crate::server::spill::HERE`], so the daemon never
/// hands the job to a node.
fn new_request(
    argv: &[String],
    s: &Settings,
    repo: Option<String>,
    checkout: Option<Checkout>,
) -> Request {
    Request {
        argv: argv.to_vec(),
        session: std::env::var("CLAUDE_CODE_SESSION_ID").unwrap_or_default(),
        client: client_id(),
        repo: repo.unwrap_or_default(),
        checkout,
        tokens: s.tokens,
        priority: s.priority,
        timeout_s: s.timeout,
        warm: s.warm,
        needs: s.needs.clone(),
        local_reason: if s.here {
            crate::server::spill::HERE.into()
        } else {
            String::new()
        },
        ..Request::default()
    }
}

/// The build server the job goes to, or `None` when it stays on this
/// machine's daemon: no `SLOT_HOST`, `--here`, or a command `.slot.toml`
/// lists as local (`listed`, asked only when a host is set and `--here` is
/// not), which also names the job's reason, or a job that needs a device
/// ([`Request::needs`]) unless this client runs one the daemon handed on.
fn remote_host<'a>(
    req: &mut Request,
    s: &'a Settings,
    listed: impl FnOnce() -> bool,
) -> Option<&'a String> {
    let host = s.host.as_ref()?;
    if s.here {
        return None;
    }
    // A job that needs a device goes to this machine's daemon, which runs it
    // where the device is; its own client of a handed job goes to the node.
    if !req.needs.is_empty() && !s.handed {
        return None;
    }
    if listed() {
        req.local_reason = crate::server::spill::LOCAL_REQUESTED.into();
        return None;
    }
    Some(host)
}

/// The `local_reason` of a job whose remote start failed with `why`:
/// `sync failed: ` and the first line of the error; a git dependency's
/// denial as it is.
pub fn sync_failed(why: &str) -> String {
    let first = crate::server::spill::first_line(why);
    if first.starts_with(crate::git_deps::REASON_PREFIX) {
        first
    } else if first.is_empty() {
        "sync failed".into()
    } else {
        format!("sync failed: {first}")
    }
}

/// What only a daemon on this machine uses: the working directory, the whole
/// environment and this process's open-file limit, which the job gets. A
/// remote request has a filtered environment instead and no limit: the
/// build server's applies.
fn local_fields(req: &mut Request, cwd: &Path) {
    req.cwd = cwd.to_string_lossy().into_owned();
    req.env = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
    // A `cargo install --git` here fetches with the checkout's own git
    // settings, never the account's, and says whose (`install_git::here_env`).
    if crate::install_git::names_git(&req.argv)
        && let Some(here) = crate::install_git::here_env(&req.argv, git_info(cwd).0.as_deref())
    {
        eprintln!("{}", here.line);
        crate::install_git::with_vars(&mut req.env, &here.env);
    }
    req.nofile = Some(crate::proto::FileLimit::of_this_process());
}

/// The job's target directory on the server, from its `start` frame.
static JOB_TARGET: Mutex<String> = Mutex::new(String::new());

/// Where a job in a tree view built on the server, from its `start` frame;
/// empty for every other job.
static JOB_VIEW_TARGET: Mutex<String> = Mutex::new(String::new());

/// Where the job's products are on the server: where it built in a tree
/// view, else its target directory. Its output names the target directory
/// either way.
fn built_in() -> String {
    let view = JOB_VIEW_TARGET
        .lock()
        .map(|t| t.clone())
        .unwrap_or_default();
    if view.is_empty() {
        JOB_TARGET.lock().map(|t| t.clone()).unwrap_or_default()
    } else {
        view
    }
}

/// The job's target directory on the server and where the job built in
/// it, from its `start` frame: what `slot --fetch` reads
/// ([`fetch_source`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobTarget {
    /// The target directory, which the job's output names; empty when the
    /// server reported none.
    pub dir: String,
    /// Where the job built: [`crate::view::TARGET`] in `dir` for a job in a
    /// tree view, else `dir` ([`built_in`]).
    pub built: String,
}

/// The [`JobTarget`] of the job that ran.
fn job_target() -> JobTarget {
    JobTarget {
        dir: JOB_TARGET.lock().map(|t| t.clone()).unwrap_or_default(),
        built: built_in(),
    }
}

/// The job's id on the server, from its `start` frame; 0 before it.
static JOB_ID: AtomicI64 = AtomicI64::new(0);

/// What the job's target directory on the server held when it queued, from
/// its `start` frame.
static JOB_SEED: Mutex<Option<String>> = Mutex::new(None);

/// What the job used on the server, CPU ms and peak resident bytes, from
/// its `used` frame.
static JOB_USED: Mutex<Option<(u64, u64)>> = Mutex::new(None);

/// What the job used on the server, from its `used` frame.
fn job_used() -> Option<(u64, u64)> {
    JOB_USED.lock().ok().and_then(|u| *u)
}

/// Where `slot --fetch <path>` reads `path` on the server: where the job
/// built (`job.built`) for `target` and `target/…`, under the workspace
/// mirror for anything else. A path of the mirror in the job's target
/// directory, which a same-path job's tree names by its own path (`sub/target`
/// of a crate built with `--manifest-path sub/Cargo.toml`), is read where
/// the job built in it too: in a tree view that is `.slot-view` there, and
/// nothing is at the path itself. `Err` with the reason when the path
/// cannot be fetched.
pub fn fetch_source(path: &str, mirror: &str, job: &JobTarget) -> Result<String, String> {
    let p = Path::new(path);
    if path.is_empty() || p.is_absolute() {
        return Err(format!(
            "`{path}`: name a path relative to the repository root"
        ));
    }
    if p.components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(format!("`{path}`: `.` and `..` are not allowed"));
    }
    let mut parts = p.components();
    let first = parts
        .next()
        .map(|c| c.as_os_str().to_string_lossy().into_owned());
    let under = |dir: &str, rest: &Path| {
        if rest.as_os_str().is_empty() {
            dir.to_string()
        } else {
            format!("{dir}/{}", rest.display())
        }
    };
    if first.as_deref() == Some("target") {
        if job.built.is_empty() {
            return Err(format!(
                "`{path}`: the server did not report its target directory (slot 0.8.0 or later needed there)"
            ));
        }
        return Ok(under(&job.built, parts.as_path()));
    }
    let at = format!("{mirror}/{path}");
    if !job.dir.is_empty()
        && job.built != job.dir
        && let Ok(rest) = Path::new(&at).strip_prefix(&job.dir)
    {
        return Ok(under(&job.built, rest));
    }
    Ok(at)
}

/// Same-path mode is on and `top` lies under the same-path root
/// (`SLOT_REMOTE_SAME_PATH_ROOT`, by default this home; `same_path::applies`);
/// any other tree goes to the workspace root.
fn keeps_path(s: &Settings, top: &Path) -> bool {
    s.same_path && same_path::applies(top, same_path_root().as_deref())
}

/// The variables of this process that a job of `argv` takes to a node
/// ([`toolchain::remote_env`]): what its toolchain admits and `SLOT_ENV`
/// names, without the ones that look like a credential. A `trees` entry
/// of `.slot.toml` expands with these, so the tree synced is the one the
/// job reads there.
fn node_vars(argv: &[String], s: &Settings) -> std::collections::HashMap<String, String> {
    let tc = toolchain::for_argv(argv, 1);
    let (sent, _) = toolchain::remote_env(
        std::env::vars(),
        |k| tc.client_env(k),
        |k| s.extra_env.contains(k),
    );
    sent.into_iter()
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            Some((k.to_string(), v.to_string()))
        })
        .collect()
}

/// `SLOT_REMOTE_SAME_PATH_ROOT`, by default this home.
fn same_path_root() -> Option<PathBuf> {
    std::env::var_os("SLOT_REMOTE_SAME_PATH_ROOT")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// The tree of job `req` on the server: `top` itself for a tree that keeps
/// its path there, else its mirror under the workspace root.
fn mirror_path(top: &Path, req: &Request, s: &Settings) -> String {
    if keeps_path(s, top) {
        top.to_string_lossy().into_owned()
    } else {
        let id = req.workspace.as_ref().map_or("", |w| w.id.as_str());
        format!("{}/{id}", s.ws_root)
    }
}

/// Copies every `--fetch` path back from `host`, where the job's tree is
/// `mirror`, into the repository at `top`. An entry that is there already
/// takes the node's content and type: `--force` lets rsync remove a local
/// directory that is not empty where the node has a file or a link. Local
/// entries the node lacks stay. A file fetched under `target/` removes the
/// local copies it supersedes ([`artifacts::prune_fetched`]). A path in
/// the job's target directory is read where the job built there
/// (`job`, [`fetch_source`]); a target directory fetched as a whole gets
/// that directory's content. A path missing on the node is named with the
/// place it was read. Returns 0, or 1 after printing which path failed.
fn fetch(host: &str, top: &Path, mirror: &str, job: &JobTarget, s: &Settings) -> i32 {
    let mut code = 0;
    for path in &s.fetch {
        let src = match fetch_source(path, mirror, job) {
            Ok(src) => src,
            Err(e) => {
                eprintln!("slot: fetch {e}");
                code = 1;
                continue;
            }
        };
        let dst = top.join(path);
        let parent = dst.parent().unwrap_or(top);
        // rsync names what it copies into a directory by the source's name.
        // A target directory read from where the job built has another
        // (`.slot-view`, the node's cache): its content goes to `dst`.
        let (from, into) = if Path::new(&src).file_name() == dst.file_name() {
            (src.clone(), parent)
        } else {
            (format!("{src}/"), dst.as_path())
        };
        let st = Command::new("rsync")
            .args(["-a", "--mkpath", "--force", "-e"])
            .arg(s.ssh.join(" "))
            .arg(format!("{host}:{from}"))
            .arg(format!("{}/", into.display()))
            .status();
        match st {
            Ok(st) if st.success() => {
                let pruned = artifacts::prune_fetched(top, path);
                eprintln!("slot: fetched {path}{}", pruned.suffix());
            }
            Ok(st) if st.code() == Some(artifacts::RSYNC_PARTIAL) => {
                eprintln!(
                    "slot: fetch `{path}`: {host}:{src} is missing or unreadable (rsync exited with {st})"
                );
                code = 1;
            }
            Ok(st) => {
                eprintln!("slot: fetch `{path}` from {host}:{src}: rsync exited with {st}");
                code = 1;
            }
            Err(e) => {
                eprintln!("slot: fetch `{path}`: rsync: {e}");
                code = 1;
            }
        }
    }
    code
}

/// Copies the products `col` collected from the job's target directory on
/// `host`, from where the job built there ([`built_in`]), into the local
/// target directory, removes the local files they
/// supersede ([`artifacts::prune`]) and prints one line. Returns
/// `code`, or 1 when the copy failed after a job that exited 0: the caller
/// would run a stale binary.
fn products_back(
    host: &str,
    top: &Path,
    cwd: &Path,
    s: &Settings,
    col: &artifacts::Collector,
    code: i32,
) -> i32 {
    let target_dir = JOB_TARGET.lock().map(|t| t.clone()).unwrap_or_default();
    if target_dir.is_empty() {
        eprintln!(
            "slot: artifacts not fetched: the server did not report its target directory (slot 0.8.0 or later needed there)"
        );
        return code;
    }
    let rels: Vec<String> = col
        .paths()
        .iter()
        .filter_map(|p| artifacts::relative(p, &target_dir))
        .collect();
    if rels.is_empty() {
        return code;
    }
    // A same-path job built into the client's own target directory, at the
    // same path on the server.
    let local = if keeps_path(s, top) {
        PathBuf::from(&target_dir)
    } else {
        artifacts::local_target(cwd, top, std::env::var("CARGO_TARGET_DIR").ok().as_deref())
    };
    let built = built_in();
    let src = artifacts::Source {
        host,
        ssh: &s.ssh,
        target: &built,
    };
    match artifacts::fetch(&src, &rels, &local, &s.sync) {
        Ok(mut f) => {
            f.pruned = artifacts::prune(&local, &rels);
            eprintln!("{}", f.line());
            code
        }
        Err(e) => {
            eprintln!("slot: artifacts not fetched: {e:#}");
            if code == 0 { 1 } else { code }
        }
    }
}

/// Copies what a go job that exited 0 built at `g` from its tree on the
/// server (`src`) to the same path in the tree at `top`, with the transfer
/// of a cargo job's products ([`artifacts::fetch`]), and prints its line.
/// A path that was a directory `before` the job, or that `-o` names as one,
/// is listed again and only the files the job wrote come back
/// ([`artifacts::written`]); any other path is the one file. Only a
/// directory needs the listing before the job: when it failed for a path
/// `-o` does not name as one, the path is listed after the job, and copied
/// as the one file when it is no directory. Returns 0, or 1 when a listing
/// or the copy failed: the caller would run a stale binary.
fn go_back(
    src: &artifacts::Source<'_>,
    top: &Path,
    s: &Settings,
    g: &artifacts::GoProduct,
    before: &artifacts::Listing,
) -> i32 {
    use artifacts::Listing;
    let failed = |why: &str| {
        eprintln!("slot: artifacts not fetched: {}: {why}", g.shown());
        1
    };
    let had = match before {
        Listing::Failed(why) if g.dir => return failed(why),
        Listing::Failed(why) => match artifacts::list(src, &g.rel, &s.sync) {
            Listing::Absent => None,
            Listing::Dir(_) => return failed(why),
            Listing::Failed(again) => return failed(&again),
        },
        Listing::Dir(had) => Some(had.as_slice()),
        Listing::Absent => g.dir.then_some(&[][..]),
    };
    let written = match had {
        None => None,
        Some(had) => match artifacts::list(src, &g.rel, &s.sync) {
            Listing::Failed(why) => return failed(&why),
            Listing::Absent => Some(Vec::new()),
            Listing::Dir(now) => Some(artifacts::written(had, &now)),
        },
    };
    let (dir, names) = g.split(written);
    if names.is_empty() {
        return 0;
    }
    // Into the directory as this machine resolves it: rsync would replace
    // a symlink on the way with a directory.
    let local = top.join(&dir);
    let local = match std::fs::create_dir_all(&local).and_then(|()| local.canonicalize()) {
        Ok(l) => l,
        Err(e) => return failed(&format!("{}: {e}", local.display())),
    };
    let base = src.target.trim_end_matches('/');
    let base = if dir.is_empty() {
        base.to_string()
    } else {
        format!("{base}/{dir}")
    };
    let src = artifacts::Source {
        target: &base,
        ..*src
    };
    match artifacts::fetch(&src, &names, &local, &s.sync) {
        Ok(f) => {
            eprintln!("{}", f.line());
            0
        }
        Err(e) => failed(&format!("{e:#}")),
    }
}

/// How long the client waits for a server to take what it measured.
const AMEND_WAIT: Duration = Duration::from_secs(10);

/// Adds what this client measured of remote job `req` (command `argv`) to
/// the job's records: the time its products and fetches took to come back
/// (`back_ms`) to the record on `host`, whose request carried the sync; and
/// every phase to the file [`crate::phases::FILE_ENV`] names, which the
/// daemon that handed the job to `host` adds to its own record.
fn record_phases(host: &str, s: &Settings, req: &Request, argv: &[String], back_ms: Option<u64>) {
    let id = JOB_ID.load(Ordering::SeqCst);
    if back_ms.is_some() && id > 0 {
        amend(host, s, crate::proto::Amend { id, back_ms });
    }
    let Some(path) = std::env::var_os(crate::phases::FILE_ENV).filter(|v| !v.is_empty()) else {
        return;
    };
    let cargo = toolchain::for_argv(argv, 1).name() == "rust";
    let target = JOB_TARGET.lock().map(|t| t.clone()).unwrap_or_default();
    let report = crate::phases::Report {
        sync_ms: req.sync_ms,
        sync_bytes: req.sync_bytes,
        extra_trees: req.extra_trees.clone(),
        root_from: req.root_from.clone(),
        back_ms,
        node_target_dir: (cargo && !target.is_empty()).then_some(target),
        seeded_from: if cargo {
            JOB_SEED.lock().ok().and_then(|s| s.clone())
        } else {
            None
        },
        cpu_ms: job_used().map(|u| u.0),
        peak_rss: job_used().map(|u| u.1),
    };
    if let Err(e) = report.write(Path::new(&path)) {
        eprintln!("slot: job phases not written: {e}");
    }
}

/// Sends `a` to the daemon on `host` and waits up to [`AMEND_WAIT`] for its
/// answer, printing nothing: a daemon that predates it answers "empty
/// command", which is no concern of the caller.
fn amend(host: &str, s: &Settings, a: crate::proto::Amend) {
    let req = Request {
        amend: Some(a),
        ..Request::default()
    };
    let Ok(Conn {
        reader,
        mut writer,
        mut closer,
        ..
    }) = proxy(host, s, false)
    else {
        return;
    };
    let Ok(mut line) = serde_json::to_vec(&req) else {
        return;
    };
    line.push(b'\n');
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if writer
            .write_all(&line)
            .and_then(|()| writer.flush())
            .is_ok()
        {
            drop(writer);
            for l in BufReader::new(reader).lines() {
                let Ok(l) = l else { break };
                if matches!(serde_json::from_str(&l), Ok(Frame::Exit { .. })) {
                    break;
                }
            }
        }
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(AMEND_WAIT);
    closer();
}

/// The entry of the repository's `.slot.toml` that lists `argv` under
/// `local`, so it runs on this machine's daemon although `SLOT_HOST` is
/// set; the caller says so, or refuses the job for it (`named_node`). A
/// `.slot.toml` that does not parse is reported and ignored.
fn listed_local(top: Option<&Path>, argv: &[String]) -> Option<String> {
    match RepoConfig::load(top?) {
        Ok(c) => c.local_match(argv).map(str::to_string),
        Err(e) => {
            eprintln!("slot: {e}; ignored");
            None
        }
    }
}

/// The devices `.slot.toml` at `top` names for `argv` (`[needs]`); none
/// when the file names none or does not parse (said on stderr).
fn needs_listed(top: &Path, argv: &[String]) -> Vec<String> {
    match RepoConfig::load(top) {
        Ok(c) => c.needs_for(argv),
        Err(e) => {
            eprintln!("slot: {e}; ignored");
            Vec::new()
        }
    }
}

/// `slot warm`: after a merge to `main`, asks the daemon to build the tests
/// of the checkout that holds the working directory, at its lowest level,
/// and returns without waiting for the build. The command is the checkout's
/// `.slot.toml` `warm` entry, else [`repo_config::DEFAULT_WARM`]; `warm =
/// false` sends nothing. The daemon's answer says whether it started one.
pub fn warm(s: &Settings) -> i32 {
    if nested() {
        eprintln!("slot: no warm-up from inside a job");
        return 2;
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let Some(top) = checkout_info(&cwd).top else {
        eprintln!("slot: {} is in no git checkout: no warm-up", cwd.display());
        return 2;
    };
    let config = match RepoConfig::load(&top) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("slot: {e}");
            return 2;
        }
    };
    let Some(argv) = config.warm_argv() else {
        eprintln!("slot: {} switches the warm-up off", repo_config::FILE);
        return 0;
    };
    // From the repository root: the warm-up builds the whole workspace.
    if let Err(e) = std::env::set_current_dir(&top) {
        eprintln!("slot: {}: {e}", top.display());
        return 2;
    }
    let mut s = s.clone();
    s.warm = true;
    s.priority = Some(crate::types::Priority::Low);
    s.fetch.clear();
    run(&argv, &s)
}

/// `slot cancel <id>`: asks the daemon to cancel job `id`. With `SLOT_HOST`
/// set, runs `slot cancel` on that host over ssh.
pub fn cancel(id: i64, s: &Settings) -> i32 {
    if let Some(host) = &s.host {
        let Some((ssh, args)) = s.ssh.split_first() else {
            eprintln!("slot: SLOT_SSH is empty");
            return 2;
        };
        return match Command::new(ssh)
            .args(args)
            .arg(host)
            .arg(&s.remote_slot)
            .arg("cancel")
            .arg(id.to_string())
            .status()
        {
            Ok(st) => st.code().unwrap_or(1),
            Err(e) => {
                eprintln!("slot: {ssh}: {e}");
                3
            }
        };
    }
    let req = Request {
        cancel: Some(id),
        ..Request::default()
    };
    match local(&s.socket) {
        Ok(c) => talk(c, &req).code(),
        Err(e) => {
            eprintln!("slot: daemon unreachable ({e:#})");
            3
        }
    }
}

/// How long a call waits for a daemon whose socket does not answer, as
/// during a restart, before it gives up.
pub const DAEMON_WAIT: Duration = Duration::from_secs(60);

/// Exit code of a call whose command did not run: no daemon answered.
pub const NOT_RUN: i32 = 125;

/// What a call does while the daemon does not answer.
#[derive(Debug, Clone, Copy)]
pub struct Waits {
    /// How long a new call waits for the socket.
    pub absent: Duration,
    /// How long a job dropped by an upgrading daemon waits for it.
    pub upgrade: Duration,
    /// `SLOT_LOCAL_FALLBACK`: run the command here, outside the pool, when
    /// the daemon does not answer, in place of exiting with [`NOT_RUN`].
    pub fallback: bool,
}

impl Waits {
    /// The waits of a call from the command line.
    pub fn of(s: &Settings) -> Self {
        Self {
            absent: DAEMON_WAIT,
            upgrade: UPGRADE_WAIT,
            fallback: s.fallback,
        }
    }
}

/// Why no connection came within a wait.
enum Gone {
    /// The client got this signal.
    Signal(i32),
    /// The wait ended; the last error.
    Timeout(anyhow::Error),
}

/// Connects to `socket`, trying again until `wait` has passed.
fn connect_within(socket: &Path, wait: Duration) -> Result<Conn, Gone> {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(sig) = signalled() {
            return Err(Gone::Signal(sig));
        }
        match local(socket) {
            Ok(c) => return Ok(c),
            Err(_) if Instant::now() < deadline => std::thread::sleep(UPGRADE_POLL),
            Err(e) => return Err(Gone::Timeout(e)),
        }
    }
}

/// The end of a call no daemon answered within `wait`: run here with the
/// opt-in, else not at all.
fn unanswered(req: &Request, w: &Waits, wait: Duration, e: &anyhow::Error) -> i32 {
    if w.fallback {
        eprintln!(
            "slot: daemon not answering after {}s ({e:#}), ran locally (SLOT_LOCAL_FALLBACK)",
            wait.as_secs()
        );
        return run_local(&req.argv);
    }
    eprintln!(
        "slot: no daemon answered within {}s ({e:#}); the command did not run. \
         `slot --local …` or SLOT_LOCAL_FALLBACK=1 runs it outside the pool",
        wait.as_secs()
    );
    NOT_RUN
}

/// Runs `req` through the daemon at `socket`. With no daemon answering, the
/// call waits for the socket for up to `w.absent`, then exits with
/// [`NOT_RUN`] without running the command, unless `w.fallback` is set:
/// then it runs here at once, outside the pool. An upgrading daemon drops
/// the connections of jobs it has not started and re-executes; such a job
/// is sent again, once, as soon as the socket is back, for up to
/// `w.upgrade`. A job whose process had started is not sent again, nor one
/// whose client got a signal: the signal cancelled it.
pub fn submit_local(socket: &Path, req: &Request, w: &Waits) -> i32 {
    let conn = match local(socket) {
        Ok(c) => c,
        Err(e) if w.fallback => {
            eprintln!("slot: daemon unreachable ({e:#}), ran locally (SLOT_LOCAL_FALLBACK)");
            return run_local(&req.argv);
        }
        Err(e) => {
            eprintln!(
                "slot: daemon unreachable ({e:#}); waiting up to {}s for it",
                w.absent.as_secs()
            );
            match connect_within(socket, w.absent) {
                Ok(c) => c,
                Err(Gone::Signal(sig)) => return 128 + sig,
                Err(Gone::Timeout(e)) => return unanswered(req, w, w.absent, &e),
            }
        }
    };
    match talk(conn, req) {
        Ended::Lost { started: false } => {}
        ended => return ended.code(),
    }
    if let Some(sig) = signalled() {
        return 128 + sig;
    }
    eprintln!("slot: daemon upgrading, resubmitting job");
    match connect_within(socket, w.upgrade) {
        Ok(c) => talk(c, req).code(),
        Err(Gone::Signal(sig)) => 128 + sig,
        Err(Gone::Timeout(e)) => unanswered(req, w, w.upgrade, &e),
    }
}

/// Whether this client runs inside a slot job. Such a call runs directly:
/// it inherits the outer job's jobserver, so it shares the pool without
/// queueing a second job that could wait on slots its parent holds.
pub fn nested() -> bool {
    std::env::var_os(crate::server::JOB_ENV).is_some_and(|v| !v.is_empty())
}

/// The variable that makes the PATH shim (`contrib/slot-shim`) run `cargo`,
/// `go` and the rest directly instead of through slot.
pub const SHIM_OFF_ENV: &str = "SLOT_SHIM_OFF";

/// `slot --local`: runs `argv` here, without the daemon, and the commands
/// it starts too. With [`SHIM_OFF_ENV`] set the PATH shim in front of
/// `cargo` and `go` runs them directly; without it, `slot --local cargo
/// build` ran the shim's `slot run -- cargo build`, which went to the
/// daemon, or synced to the build node `SLOT_HOST` names and ran there.
pub fn run_requested_local(argv: &[String]) -> i32 {
    run_command(
        Command::new(&argv[0])
            .args(&argv[1..])
            .env(SHIM_OFF_ENV, "1"),
        &argv[0],
    )
}

/// Runs `argv` here, without the daemon.
pub fn run_local(argv: &[String]) -> i32 {
    run_command(Command::new(&argv[0]).args(&argv[1..]), &argv[0])
}

fn run_command(cmd: &mut Command, program: &str) -> i32 {
    match cmd.status() {
        Ok(st) => st.code().unwrap_or_else(|| 128 + st.signal().unwrap_or(0)),
        Err(e) => {
            eprintln!("slot: {program}: {e}");
            127
        }
    }
}

fn hostname() -> String {
    nix::unistd::gethostname()
        .ok()
        .and_then(|h| h.into_string().ok())
        .unwrap_or_default()
}

/// `host:pid` of this process's parent: who a job or a call came from.
pub fn client_id() -> String {
    format!("{}:{}", hostname(), nix::unistd::getppid())
}

/// Repository root and name of the git checkout containing `cwd`. A linked
/// worktree reports its main repository's name.
pub fn git_info(cwd: &Path) -> (Option<PathBuf>, Option<String>) {
    let info = checkout_info(cwd);
    (info.top, info.repo)
}

/// The repository name and checkout of the git checkout containing `cwd`,
/// as a job there names them.
pub fn git_tree(cwd: &Path) -> (Option<String>, Option<Checkout>) {
    let info = checkout_info(cwd);
    (info.repo, info.checkout)
}

#[derive(Default)]
struct CheckoutInfo {
    top: Option<PathBuf>,
    /// The git directory and the common one (they differ in a linked
    /// worktree).
    git_dirs: Vec<PathBuf>,
    repo: Option<String>,
    checkout: Option<Checkout>,
}

fn checkout_info(cwd: &Path) -> CheckoutInfo {
    let Ok(out) = Command::new("git")
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(cwd)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-dir",
            "--git-common-dir",
        ])
        .output()
    else {
        return CheckoutInfo::default();
    };
    if !out.status.success() {
        // Git also exits 128 for a broken checkout or permission problem.
        let outside = out
            .stderr
            .starts_with(b"fatal: not a git repository (or any of the parent directories)")
            || out
                .stderr
                .starts_with(b"fatal: not a git repository (or any parent up to mount point ");
        return CheckoutInfo {
            checkout: outside.then_some(Checkout::Directory),
            ..CheckoutInfo::default()
        };
    }
    let mut paths = out
        .stdout
        .split(|byte| *byte == b'\n')
        .map(OsStr::from_bytes)
        .map(Path::new);
    let (Some(top), Some(git_dir), Some(common)) = (paths.next(), paths.next(), paths.next())
    else {
        return CheckoutInfo::default();
    };
    let name = if common.file_name().is_some_and(|n| n == ".git") {
        common.parent().and_then(Path::file_name)
    } else {
        common.file_name()
    };
    let repo = name.map(|n| n.to_string_lossy().trim_end_matches(".git").to_string());
    let checkout = if git_dir == common {
        Some(Checkout::Repository)
    } else {
        top.file_name().map(|name| Checkout::Worktree {
            name: name.to_string_lossy().into_owned(),
        })
    };
    CheckoutInfo {
        top: Some(top.to_path_buf()),
        git_dirs: vec![git_dir.to_path_buf(), common.to_path_buf()],
        repo,
        checkout,
    }
}

/// Workspace id for a repository root on this host.
pub fn workspace_id(top: &Path) -> String {
    let digest = Sha256::digest(format!("{}:{}", hostname(), top.display()).as_bytes());
    digest.iter().take(8).fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// A connection to the daemon, split into halves.
pub struct Conn {
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    closer: Box<dyn FnMut() + Send>,
    /// For a connection an ssh process carries: how that process ended,
    /// asked after the reader ended. `None` for a socket.
    status: Option<SshStatus>,
}

/// The exit status of a connection's ssh, or `None` when a signal ended
/// it or it did not end.
type SshStatus = Box<dyn FnOnce() -> Option<i32> + Send>;

/// The exit status ssh keeps for a failure of its own (no connection, no
/// login); any other is the status of the command it ran on the server.
const SSH_FAILED: i32 = 255;

/// How long an ssh whose output ended gets to exit before it is killed.
const SSH_EXIT_WAIT: Duration = Duration::from_secs(2);

fn local(socket: &Path) -> Result<Conn> {
    let c = UnixStream::connect(socket).with_context(|| format!("connect {}", socket.display()))?;
    c.set_write_timeout(Some(Duration::from_secs(2)))?;
    let reader = c.try_clone()?;
    let writer = c.try_clone()?;
    Ok(Conn {
        reader: Box::new(reader),
        writer: Box::new(writer),
        closer: Box::new(move || {
            let _ = c.shutdown(std::net::Shutdown::Both);
        }),
        status: None,
    })
}

/// Asks this machine's daemon at `socket` where a job goes
/// ([`Request::place`]): the node, or `None` when it names none, does not
/// answer within 2 s, or predates the question.
pub fn ask_place(socket: &Path, ask: crate::proto::PlaceAsk) -> Option<crate::proto::Placed> {
    let mut c = UnixStream::connect(socket).ok()?;
    c.set_write_timeout(Some(Duration::from_secs(2))).ok()?;
    c.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let req = Request {
        place: Some(ask),
        ..Request::default()
    };
    let mut line = serde_json::to_vec(&req).ok()?;
    line.push(b'\n');
    c.write_all(&line).ok()?;
    for l in BufReader::new(c).lines() {
        match serde_json::from_str::<Frame>(&l.ok()?) {
            Ok(Frame::Placed(p)) if !p.node.is_empty() => return Some(p),
            Ok(Frame::Exit { .. } | Frame::Placed(_)) => return None,
            _ => {}
        }
    }
    None
}

/// Asks this machine's daemon at `socket` to poll node `node` at once and
/// whether it still lists job `id` ([`Request::look`]): the exit code and
/// the daemon's line, `None` when no daemon answers within 15 s (the poll
/// may wait for one in flight, each up to 4 s).
pub fn look_on_node(socket: &Path, node: &str, id: i64) -> Option<(i32, String)> {
    let mut c = UnixStream::connect(socket).ok()?;
    c.set_write_timeout(Some(Duration::from_secs(2))).ok()?;
    c.set_read_timeout(Some(Duration::from_secs(15))).ok()?;
    let req = Request {
        look: Some(crate::proto::NodeJob {
            node: node.to_string(),
            id,
        }),
        ..Request::default()
    };
    let mut line = serde_json::to_vec(&req).ok()?;
    line.push(b'\n');
    c.write_all(&line).ok()?;
    let mut said = String::new();
    for l in BufReader::new(c).lines() {
        match serde_json::from_str::<Frame>(&l.ok()?) {
            Ok(Frame::Info { msg }) => said = msg,
            Ok(Frame::Exit { code }) => return Some((code, said)),
            _ => {}
        }
    }
    None
}

/// The node `slot nodes route` placed this job on: `SLOT_PLACED` when it
/// is the `SLOT_NODE` of the job. A node the caller pinned has no mark.
fn placed_node() -> Option<String> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let placed = var(crate::hostconfig::PLACED_ENV)?;
    (var("SLOT_NODE").as_deref() == Some(placed.as_str())).then_some(placed)
}

/// Moves a job the route placed while it waits on a node without room: it
/// asks this machine's daemon every [`crate::server::spill::TICK`] for a
/// node with room it has not waited on, and on an answer takes the job
/// back from its node ([`crate::proto::WITHDRAW`]) to send it there.
#[derive(Debug, Clone)]
pub struct Mover {
    socket: PathBuf,
    repo: Option<String>,
    /// The job's checkout and directory: its tree.
    checkout: Option<Checkout>,
    cwd: String,
    /// When the client started: the job has waited since.
    since: Instant,
    /// The node the job waits on now.
    from: String,
    /// The nodes it waited on, this one counted.
    tried: Vec<String>,
    /// The node the daemon named last, while the job waits for its answer.
    next: Arc<Mutex<Option<crate::proto::Placed>>>,
}

impl Mover {
    /// The mover of a job of `req` in `cwd` the route placed on its node,
    /// sent to it by `s`; `None` for a job its caller pinned, one this
    /// machine's daemon handed to a node, and a warm-up.
    fn of(s: &Settings, req: &Request, cwd: &Path) -> Option<Self> {
        if s.handed || s.warm {
            return None;
        }
        let from = placed_node()?;
        Some(Self {
            socket: s.socket.clone(),
            repo: (!req.repo.is_empty()).then(|| req.repo.clone()),
            checkout: req.checkout.clone(),
            cwd: cwd.to_string_lossy().into_owned(),
            since: Instant::now(),
            tried: vec![from.clone()],
            from,
            next: Arc::new(Mutex::new(None)),
        })
    }

    /// Where the job goes now, when another node has room and the job's
    /// tree does not keep it where it waits.
    fn look(&self) -> Option<crate::proto::Placed> {
        ask_place(
            &self.socket,
            crate::proto::PlaceAsk {
                repo: self.repo.clone(),
                from: Some(self.from.clone()),
                tried: self.tried.clone(),
                checkout: self.checkout.clone(),
                cwd: self.cwd.clone(),
                waited_ms: Some(millis(self.since.elapsed())),
            },
        )
    }

    /// The node to send the job to after its node withdrew it; the mover
    /// then waits on that node.
    fn take(&mut self) -> Option<crate::proto::Placed> {
        let p = self.next.lock().ok()?.take()?;
        self.from.clone_from(&p.node);
        if !self.tried.contains(&p.node) {
            self.tried.push(p.node.clone());
        }
        Some(p)
    }

    /// The job started where it is: it does not move.
    fn stay(&self) {
        if let Ok(mut n) = self.next.lock() {
            *n = None;
        }
    }
}

/// The thread that looks for a better node while a job waits: every
/// [`crate::server::spill::TICK`] until `stop`, and on an answer writes the
/// withdraw line to `writer`.
fn watch_room(
    mover: Mover,
    writer: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let stopped = || stop.load(Ordering::SeqCst);
        loop {
            let until = Instant::now() + crate::server::spill::TICK;
            while Instant::now() < until {
                if stopped() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let Some(p) = mover.look() else { continue };
            if stopped() {
                return;
            }
            if let Ok(mut n) = mover.next.lock() {
                *n = Some(p);
            }
            let line = format!("{}\n", crate::proto::WITHDRAW);
            if let Ok(mut w) = writer.lock()
                && let Some(w) = w.as_mut()
            {
                let _ = w.write_all(line.as_bytes()).and_then(|()| w.flush());
            }
        }
    })
}

/// Syncs what a same-path job needs beside the roots of its workspace,
/// whose first is the tree at `top` and the rest `others`: the git
/// directories of every root, and the working directory when the tree's
/// sync left it out. A failed sync of either is the caller's error: the job
/// does not start on the node. With a git directory not synced, git in the
/// job would read the node's older copy, or one half written (#226); that
/// includes a wait for another sync of it that ends first.
fn same_path_extras(
    top: &Path,
    cwd: &Path,
    excludes: &[&str],
    others: &[PathBuf],
    r: &sync::Remote<'_>,
    s: &Settings,
) -> Result<()> {
    use same_path::{Extra, Kind};
    let mut git_dirs = same_path::git_dirs(top);
    for root in others {
        for g in same_path::git_dirs(root) {
            if !git_dirs.contains(&g) {
                git_dirs.push(g);
            }
        }
    }
    for path in git_dirs {
        let e = Extra {
            path,
            kind: Kind::Git,
        };
        sync::sync_extra(&e, r, &s.sync, sync::Delete::All)
            .with_context(|| format!("git directory {} not synced", e.path.display()))?;
    }
    let jobs = sync::tree_jobs_dir();
    sync::sync_cwd(top, cwd, excludes, r, &s.sync, jobs.as_deref())
        .with_context(|| format!("sync of the working directory {}", cwd.display()))?;
    Ok(())
}

/// How often a job queued for a root asks the landing registry again.
const LANDING_POLL: Duration = Duration::from_millis(500);

/// How often a queued job sends its row the reason again, so that a
/// daemon that reloaded shows it again.
const LANDING_RESEND: Duration = Duration::from_secs(5);

/// Claims `trees` on `host` in the landing registry `dir`
/// ([`sync::Landing::claim`]), waiting in its queue while another live job
/// of this machine has landed other files at one of their paths or is
/// queued first to: the job's row `track` is queued with the reason
/// ([`crate::waits::ROOT`]) and `err` gets one line each time the reason
/// changes. No bound: the job waits as for a slot; a signal ends the
/// client, and its place with it. A registry that cannot be written claims
/// nothing.
fn land(
    dir: &Path,
    host: &str,
    trees: &[sync::Lands],
    track: &crate::track::Tracker,
    err: &mut dyn Write,
) -> Option<sync::Landing> {
    let mut queued = None;
    let mut told = String::new();
    let mut sent = Instant::now();
    loop {
        match sync::Landing::claim(dir, host, trees, &mut queued) {
            Ok(held) => {
                if !told.is_empty() {
                    track.phase(crate::track::SYNCING);
                }
                return held;
            }
            Err(b) => {
                let why = b.reason();
                if why != told {
                    let _ = writeln!(
                        err,
                        "slot: queued: {why}; this job lands the files of {} there after it",
                        b.mine.display()
                    );
                    let _ = err.flush();
                    track.root_wait(host, &why);
                    told = why;
                    sent = Instant::now();
                } else if sent.elapsed() >= LANDING_RESEND {
                    track.root_wait(host, &why);
                    sent = Instant::now();
                }
                std::thread::sleep(LANDING_POLL);
            }
        }
    }
}

/// Syncs the roots of the job's workspace to `host`: the tree at `top`
/// first, then the others (`others`, checked by [`crate::roots::check`]),
/// each by the same sync ([`sync::sync`]), and makes `req` the request of a
/// job that runs in the first there; each root with the files its sync
/// sent, the first first. In same-path mode the links on the paths the job
/// names its roots by (`names`) are made there after the syncs, and the
/// request names each root also by that path (issue #234). A root in
/// `replaced` gets the files of its source at its own path
/// ([`sync::sync_from`]) and none of its git directories; the request names
/// it in `root_from`. Before the first sync the trees it lands are claimed
/// in `landing` for the job's life, the job queued until they are free
/// ([`land`]); `track` is its row. The connection is the caller's
/// ([`proxy`]).
#[allow(clippy::too_many_arguments)]
fn remote(
    host: &str,
    top: Option<&Path>,
    cwd: &Path,
    others: &Result<Vec<PathBuf>, crate::roots::Problem>,
    names: &crate::roots::Names,
    replaced: &[crate::roots::Replaced],
    landing: &mut Option<sync::Landing>,
    track: &crate::track::Tracker,
    req: &mut Request,
    s: &Settings,
) -> Result<Vec<SentRoot>> {
    let top = top.ok_or_else(|| anyhow!("remote mode needs a git repository"))?;
    if let Some(why) = same_path::tree_refusal(top, same_path_root().as_deref()) {
        return Err(anyhow!(why));
    }
    let extra = match others {
        Ok(roots) => roots.as_slice(),
        Err(crate::roots::Problem::Missing(why) | crate::roots::Problem::Refused(why)) => {
            return Err(anyhow!("{why}"));
        }
    };
    let id = workspace_id(top);
    let same_path = keeps_path(s, top);
    if !same_path && !extra.is_empty() {
        return Err(anyhow!(
            "the job's workspace has {} roots, which keep their paths only in same-path mode ({}=1); nothing is synced",
            extra.len() + 1,
            crate::server::spill::SAME_PATH_ENV
        ));
    }
    // The directory each root's files come from: its own, but for a root
    // `--root-from` replaces.
    let from = |r: &Path| crate::roots::source(r, replaced).to_path_buf();
    // What lands where on the node, claimed before the first sync and for
    // the job's life: while another live job of this machine has landed
    // other files at one of these paths, or is queued first to, this job
    // waits.
    *landing = None;
    if same_path {
        let trees: Vec<sync::Lands> = std::iter::once(top)
            .chain(extra.iter().map(PathBuf::as_path))
            .map(|r| sync::Lands {
                at: r.to_path_buf(),
                from: from(r),
            })
            .collect();
        let claimed = match sync::landing_dir() {
            Some(dir) => land(&dir, host, &trees, track, &mut std::io::stderr()),
            None => None,
        };
        if claimed.is_none() && !replaced.is_empty() {
            return Err(anyhow!(
                "--root-from: the landing registry of this machine cannot be written, so no \
                 other job is known to be safe from the replaced files; nothing is synced"
            ));
        }
        *landing = claimed;
    }
    let rel = cwd
        .strip_prefix(top)
        .unwrap_or(Path::new(""))
        .to_string_lossy()
        .into_owned();
    let tc = toolchain::for_argv(&req.argv, 1);
    let target = sync::Remote {
        host,
        ssh: &s.ssh,
        ws_root: &s.ws_root,
        remote_slot: &s.remote_slot,
        same_path,
    };
    // The git dependencies the lock files of every root name, from this
    // machine's cargo git database: the node has no way to their sources.
    // Before the trees: the fetch here may update a lock file of the job's
    // own tree for the caller's cargo command, which the sync then sends.
    // It writes no file of another root, and none for a wrapper's or a
    // `--locked` job: a lock file that is out of date there ends the job
    // (`StaleLock`, which the caller of this function takes out of the
    // error). A source that cannot reach the node keeps the job here. The
    // lists are read again: what is copied is checked as it is copied.
    // The other roots come first and the job's own tree last: a job that
    // ends for a root's lock file has then written nothing of its own
    // tree, whose lock file is the only one this step may update.
    let lists = crate::git_deps::lists()
        .map_err(|e| anyhow!("{}list unreadable ({e})", crate::git_deps::REASON_PREFIX))?;
    let sources: Vec<PathBuf> = extra.iter().map(|r| from(r)).collect();
    let roots = sources
        .iter()
        .map(|r| (r.as_path(), r.as_path(), false))
        .chain(std::iter::once((top, cwd, true)));
    for (root, dir, own) in roots {
        // A warm-up writes no lock file of the checkout it builds.
        let own = own && !s.warm;
        match crate::git_deps::carry(root, dir, own, &req.argv, &lists, &target, &s.sync) {
            Ok(Some(line)) => eprintln!("{line}"),
            Ok(None) => {}
            Err(crate::git_deps::Stop::NotSent(why)) => return Err(anyhow!("{why}")),
            Err(crate::git_deps::Stop::Stale(stale)) => return Err(anyhow::Error::new(stale)),
        }
    }
    // What a `cargo install --git` fetches: the repository it names and the
    // sources of that repository's lock file, from here too.
    if let Some(line) = crate::install_git::carry(top, cwd, &req.argv, &lists, &target, &s.sync)
        .map_err(|e| anyhow!("{e}"))?
    {
        eprintln!("{line}");
    }
    let t0 = Instant::now();
    let jobs = sync::tree_jobs_dir();
    let synced = sync::sync(
        top,
        &id,
        tc.sync_excludes(),
        &target,
        &s.sync,
        jobs.as_deref(),
    )?;
    eprintln!("{}", synced.line(host));
    let mut bytes = synced.bytes;
    let mut sent = vec![SentRoot {
        at: top.to_path_buf(),
        from: top.to_path_buf(),
        sent: synced.sent,
    }];
    // Every other root goes by the same sync, to its own path: a replaced
    // one with the files of its source.
    for root in extra {
        let src = from(root);
        let synced = sync::sync_from(
            &src,
            root,
            &workspace_id(root),
            tc.sync_excludes(),
            &target,
            &s.sync,
            jobs.as_deref(),
        )
        .with_context(|| format!("sync of the root {}", root.display()))?;
        if src == *root {
            eprintln!("{} (root {})", synced.line(host), root.display());
        } else {
            eprintln!(
                "{} (root {}, files of {})",
                synced.line(host),
                root.display(),
                src.display()
            );
        }
        bytes = bytes.zip(synced.bytes).map(|(a, b)| a + b);
        sent.push(SentRoot {
            at: root.clone(),
            from: src,
            sent: synced.sent,
        });
    }
    // Where the job builds, for the record, eviction and the products; and
    // whether cargo finds that directory by itself, so the server need not
    // export it.
    let job_target = if same_path {
        // A replaced root's git directories stay here: the node keeps the
        // git directory of the checkout at its path.
        let own: Vec<PathBuf> = extra.iter().filter(|r| from(r) == **r).cloned().collect();
        same_path_extras(top, cwd, tc.sync_excludes(), &own, &target, s)?;
        // A root named through a link: the node gets the link, so the
        // path resolves there to the root's synced copy as it does here.
        // Only for roots whose resolved directory a sync sent: the job's
        // tree, another root, or a directory in one. A root whose chain
        // leaves the same-path root, has a link on a never-sync list, or
        // resolved elsewhere when its links were read gets none of them.
        let synced = |r: &Path| r.starts_with(top) || extra.iter().any(|e| r.starts_with(e));
        let made = names.accepted(synced);
        for (path, why) in &made.refused {
            eprintln!(
                "slot: links of root {} not made on {host}: {why}",
                path.display()
            );
        }
        for l in &made.links {
            sync::make_link(l, &target, &s.sync).with_context(|| {
                format!(
                    "link {} -> {} not made",
                    l.path.display(),
                    l.target.display()
                )
            })?;
            eprintln!(
                "slot: link {} -> {} made on {host}",
                l.path.display(),
                l.target.display()
            );
        }
        req.extra_trees = extra
            .iter()
            .map(|t| t.to_string_lossy().into_owned())
            .collect();
        req.root_paths = extra
            .iter()
            .map(|t| names.path_of(t).to_string_lossy().into_owned())
            .collect();
        if req.root_paths == req.extra_trees {
            req.root_paths.clear();
        }
        req.root_from = extra
            .iter()
            .filter_map(|r| replaced.iter().find(|x| x.path == *r))
            .map(|x| crate::types::RootFrom {
                path: x.path.to_string_lossy().into_owned(),
                from: x.from.to_string_lossy().into_owned(),
            })
            .collect();
        same_path::target_dir(
            &req.argv,
            cwd,
            top,
            std::env::var("CARGO_TARGET_DIR").ok().as_deref(),
        )
    } else {
        None
    };
    let target_default = job_target.as_ref().is_some_and(|t| t.default);
    let target_dir = job_target
        .map(|t| t.dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    req.sync_ms = Some(millis(t0.elapsed()));
    req.sync_bytes = bytes;
    let (vars, held) = toolchain::remote_env(
        std::env::vars(),
        |k| tc.client_env(k),
        |k| s.extra_env.contains(k),
    );
    req.env.extend(vars);
    // The tree's git state as it is here: no node's copy holds one a job
    // can trust (a mirror has no `.git`; a same-path tree has the git
    // directory of its last sync that ended well).
    crate::git_state::set(&mut req.env, top);
    // Each other root's too, numbered in the order of `extra_trees`.
    let git_roots: Vec<crate::git_state::Root> = extra
        .iter()
        .map(|r| crate::git_state::Root {
            at: r.clone(),
            from: from(r),
        })
        .collect();
    crate::git_state::set_roots(&mut req.env, &git_roots);
    if !held.is_empty() {
        eprintln!(
            "slot: not sent to {host}, the names look like a credential: {}",
            held.join(", ")
        );
    }
    req.workspace = Some(Workspace {
        id,
        rel_cwd: rel,
        client_root: top.to_string_lossy().into_owned(),
        same_path,
        target_dir,
        target_default,
        reads_view_target: true,
    });
    Ok(sent)
}

/// Whole milliseconds of `d`.
fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// A connection to the daemon on `host` through `ssh host slot proxy`.
/// With `quiet`, what ssh and the server's step write to stderr is dropped:
/// a job that is sent again says why once, not every time.
fn proxy(host: &str, s: &Settings, quiet: bool) -> Result<Conn> {
    let mut child: Child = Command::new(&s.ssh[0])
        .args(&s.ssh[1..])
        .arg(host)
        .arg(&s.remote_slot)
        .arg("proxy")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(if quiet {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .spawn()
        .context("ssh")?;
    let writer = child.stdin.take().ok_or_else(|| anyhow!("ssh stdin"))?;
    let reader = child.stdout.take().ok_or_else(|| anyhow!("ssh stdout"))?;
    let child = Arc::new(Mutex::new(child));
    let ended = Arc::clone(&child);
    Ok(Conn {
        reader: Box::new(reader),
        writer: Box::new(writer),
        closer: Box::new(move || {
            if let Ok(mut c) = child.lock() {
                let _ = c.kill();
            }
        }),
        status: Some(Box::new(move || exit_status(&ended))),
    })
}

/// The exit status of `ssh`, whose output ended: it gets [`SSH_EXIT_WAIT`]
/// to exit and is killed after that. The lock is held for one look at a
/// time: the signal thread takes it to kill the process.
fn exit_status(ssh: &Mutex<Child>) -> Option<i32> {
    let deadline = Instant::now() + SSH_EXIT_WAIT;
    loop {
        {
            let mut c = ssh.lock().ok()?;
            match c.try_wait() {
                Ok(Some(st)) => return st.code(),
                Ok(None) if Instant::now() < deadline => {}
                _ => {
                    let _ = c.kill();
                    let _ = c.wait();
                    return None;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Sends a job to the daemon on `host`: `connect` opens a connection (its
/// argument says whether the job is being sent again), `talk` holds the
/// conversation. A conversation the daemon did not answer (the connection
/// closed before the job's process started, or the request could not be
/// written) is held again every `w.poll`, with one line on `err`, until
/// one gets past that point or `w.bound` has passed: then the error names
/// the wait, and the job did not start. Not sent again: a job whose
/// process had started, one whose client got a signal, and one whose ssh
/// failed by itself ([`SSH_FAILED`]): the server was not reached, which is
/// not a daemon that restarts. `waiting` is told when the job starts to
/// wait (`true`) and each time it is sent again (`false`).
fn send_waiting(
    host: &str,
    w: NodeWait,
    mut connect: impl FnMut(bool) -> Result<Conn>,
    mut talk: impl FnMut(Conn) -> Ended,
    waiting: &mut dyn FnMut(bool),
    err: &mut dyn Write,
) -> Result<Ended> {
    let t0 = Instant::now();
    let mut again = false;
    loop {
        let mut conn = connect(again)?;
        let status = conn.status.take();
        let ended = talk(conn);
        let unanswered = matches!(ended, Ended::Lost { started: false } | Ended::Unsent(_));
        if !unanswered || w.bound.is_zero() || signalled().is_some() {
            return Ok(ended);
        }
        if status.and_then(|ssh| ssh()) == Some(SSH_FAILED) {
            if again {
                let _ = writeln!(err, "slot: ssh to {host} failed while the job waited");
            }
            return Ok(ended);
        }
        let left = w.bound.saturating_sub(t0.elapsed());
        if left.is_zero() {
            return Err(anyhow!(
                "its daemon did not answer within {}",
                crate::run_limit::text(w.bound.as_secs())
            ));
        }
        if !again {
            let _ = writeln!(
                err,
                "slot: waiting for {host}: its daemon does not answer (a restart or a drain); the job is sent again when it answers"
            );
            let _ = err.flush();
        }
        again = true;
        waiting(true);
        // A conversation that sent nothing installed no signal thread.
        handle_signals();
        if let Some(sig) = pause(w.poll.min(left)) {
            return Ok(Ended::Signalled(sig));
        }
        waiting(false);
    }
}

/// Sleeps for `d`, or until this client gets a signal: then the signal.
fn pause(d: Duration) -> Option<i32> {
    let until = Instant::now() + d;
    loop {
        if let Some(sig) = signalled() {
            return Some(sig);
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

/// How a conversation with the daemon ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ended {
    /// The job's exit code.
    Exit(i32),
    /// The request could not be written to the connection, for this
    /// reason; the daemon did not get it.
    Unsent(String),
    /// The connection closed without an exit frame. `started` is whether
    /// the job's process had started (a start, output or error frame came).
    Lost { started: bool },
    /// The client got this signal; the job was cancelled.
    Signalled(i32),
    /// The server sent the job back without starting it, for this reason.
    Fallback(String),
    /// The server took the job back before it started, on the client's
    /// withdraw line: it goes to another node.
    Withdrawn,
}

impl Ended {
    /// The exit code for the caller; a lost connection and a request that
    /// was not sent are reported here.
    fn code(self) -> i32 {
        match self {
            Self::Exit(code) => code,
            Self::Signalled(sig) => 128 + sig,
            Self::Unsent(why) => {
                eprintln!("slot: send: {why}");
                3
            }
            Self::Lost { .. } => {
                eprintln!("slot: connection to daemon lost");
                3
            }
            Self::Fallback(msg) => {
                eprintln!("slot: the job did not start: {msg}");
                3
            }
            Self::Withdrawn => {
                eprintln!("slot: the job did not start: withdrawn from its node");
                3
            }
        }
    }
}

fn talk(conn: Conn, req: &Request) -> Ended {
    talk_with(conn, req, None, &mut || {}, None)
}

/// Stops a [`watch_room`] thread when dropped.
struct Watching(
    Arc<std::sync::atomic::AtomicBool>,
    Option<std::thread::JoinHandle<()>>,
);

impl Drop for Watching {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
        if let Some(t) = self.1.take() {
            let _ = t.join();
        }
    }
}

/// Talks to the daemon; the job's stdout goes through `collector` when
/// given, and `on_start` runs at the daemon's start frame. With `mover`,
/// a job that waits there is taken back when another node has room
/// ([`Ended::Withdrawn`]).
fn talk_with(
    conn: Conn,
    req: &Request,
    mut collector: Option<&mut artifacts::Collector>,
    on_start: &mut dyn FnMut(),
    mover: Option<&Mover>,
) -> Ended {
    let Conn {
        reader,
        mut writer,
        closer,
        ..
    } = conn;
    let mut line = match serde_json::to_vec(req) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("slot: {e}");
            return Ended::Exit(3);
        }
    };
    line.push(b'\n');
    if let Err(e) = writer.write_all(&line).and_then(|()| writer.flush()) {
        return Ended::Unsent(e.to_string());
    }
    // The writer stays open until the job ends: closing it tells the daemon
    // the client is gone, and the daemon cancels the job.
    let writer = Arc::new(Mutex::new(Some(writer)));
    let close_writer = || {
        if let Ok(mut w) = writer.lock() {
            w.take();
        }
    };
    if let Ok(mut c) = CLOSER.lock() {
        *c = Some(closer);
    }
    handle_signals();
    if let Some(sig) = signalled() {
        return Ended::Signalled(sig);
    }
    let mut watching = mover.map(|m| {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let t = watch_room(m.clone(), Arc::clone(&writer), Arc::clone(&stop));
        Watching(stop, Some(t))
    });
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let mut started = false;
    for l in BufReader::new(reader).lines() {
        let Ok(l) = l else { break };
        match serde_json::from_str::<Frame>(&l) {
            Ok(Frame::Withdrawn { msg }) if !started => {
                drop(watching.take());
                close_writer();
                eprintln!("{msg}");
                return Ended::Withdrawn;
            }
            Ok(Frame::Out { b }) => {
                started = true;
                match collector.as_deref_mut() {
                    Some(c) => {
                        write_out(&mut stdout, &c.push(b.as_bytes()));
                    }
                    None => {
                        write_out(&mut stdout, b.as_bytes());
                    }
                }
                let _ = stdout.flush();
            }
            Ok(Frame::Err { b }) => {
                started = true;
                write_out(&mut stderr, b.as_bytes());
            }
            Ok(Frame::Start {
                id,
                target_dir,
                view_target,
                seeded_from,
            }) => {
                started = true;
                // It started where it is: it no longer moves. The look in
                // flight ends by itself; a withdraw line it still writes
                // does nothing to a job that started.
                if let Some(w) = &watching {
                    w.0.store(true, Ordering::SeqCst);
                }
                if let Some(m) = mover {
                    m.stay();
                }
                JOB_ID.store(id, Ordering::SeqCst);
                on_start();
                if let Ok(mut t) = JOB_TARGET.lock() {
                    *t = target_dir;
                }
                if let Ok(mut t) = JOB_VIEW_TARGET.lock() {
                    *t = view_target;
                }
                if let Ok(mut s) = JOB_SEED.lock() {
                    *s = seeded_from;
                }
            }
            Ok(Frame::Info { msg }) => eprintln!("{msg}"),
            Ok(Frame::Used { cpu_ms, peak_rss }) => {
                if let Ok(mut u) = JOB_USED.lock() {
                    *u = Some((cpu_ms, peak_rss));
                }
            }
            Ok(Frame::Exit { code }) => {
                close_writer();
                if let Some(c) = collector.as_deref_mut() {
                    write_out(&mut stdout, &c.finish());
                    let _ = stdout.flush();
                }
                return Ended::Exit(code);
            }
            Ok(Frame::Fallback { msg }) if !started => {
                close_writer();
                return Ended::Fallback(msg);
            }
            Ok(Frame::Fallback { .. } | Frame::Withdrawn { .. } | Frame::Placed(_)) | Err(_) => {}
        }
    }
    if let Some(c) = collector {
        write_out(&mut stdout, &c.finish());
        let _ = stdout.flush();
    }
    if let Some(sig) = signalled() {
        return Ended::Signalled(sig);
    }
    Ended::Lost { started }
}

/// Writes all of `buf`, also to a pipe that another process sharing it made
/// non-blocking (a test runner or bundler in the same pipeline): on
/// `WouldBlock` it waits briefly and writes the rest. `write_all` gives up
/// there, and the rest of the block was lost while later lines arrived.
fn write_fully<W: Write>(w: &mut W, mut buf: &[u8]) -> std::io::Result<()> {
    while !buf.is_empty() {
        match w.write(buf) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// [`write_fully`], then a flush that also waits out `WouldBlock`.
fn write_out<W: Write>(w: &mut W, buf: &[u8]) {
    if write_fully(w, buf).is_err() {
        return;
    }
    loop {
        match w.flush() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review of PR #235, F7: a job that falls back to this machine after
    /// its remote start failed keeps neither the roots it synced nor the
    /// paths it names them by.
    #[test]
    fn a_job_that_falls_back_here_carries_nothing_of_its_node_run() {
        let mut req = Request {
            argv: vec![
                "cargo".into(),
                "build".into(),
                "--message-format=json".into(),
            ],
            workspace: Some(crate::proto::Workspace::default()),
            sync_ms: Some(5),
            sync_bytes: Some(7),
            extra_trees: vec!["/w/elsewhere/core".into()],
            root_paths: vec!["/w/core".into()],
            ..Request::default()
        };
        let argv = ["cargo".to_string(), "build".to_string()];
        here_after_remote(&mut req, &argv, "sync failed");
        assert_eq!(req.argv, argv);
        assert_eq!(req.workspace, None);
        assert_eq!((req.sync_ms, req.sync_bytes), (None, None));
        assert_eq!(req.extra_trees, Vec::<String>::new());
        assert_eq!(req.root_paths, Vec::<String>::new());
        assert_ne!(req.local_reason, "");
    }

    /// A pipe another process made non-blocking: takes at most 3 bytes per
    /// call and answers every second call with `WouldBlock`.
    struct Choppy {
        got: Vec<u8>,
        calls: usize,
    }

    impl Write for Choppy {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.calls += 1;
            if self.calls.is_multiple_of(2) {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            let n = buf.len().min(3);
            self.got.extend_from_slice(&buf[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn output_to_a_non_blocking_pipe_arrives_whole() {
        let text = b"test lease::renews ... ok\nSummary [ 1.2s] 40 tests run: 40 passed\n";
        let mut w = Choppy {
            got: Vec::new(),
            calls: 0,
        };
        write_fully(&mut w, text).unwrap();
        assert_eq!(w.got, text);
    }
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    #[test]
    fn here_names_its_reason_on_the_request() {
        let argv = vec!["git".to_string(), "fetch".to_string()];
        let here = Settings {
            here: true,
            ..Settings::default()
        };
        let req = new_request(&argv, &here, None, None);
        assert_eq!(req.local_reason, "here: needs this host");
        assert_eq!(
            crate::server::spill::local_reason(&req, false),
            "here: needs this host"
        );
        assert_eq!(
            crate::server::spill::refusal(&req).as_deref(),
            Some("here: needs this host")
        );
        let plain = new_request(&argv, &Settings::default(), None, None);
        assert_eq!(plain.local_reason, "");
    }

    /// A job that needs a device goes to this machine's daemon whatever
    /// `SLOT_HOST` says, without a reason of its own, so that daemon may
    /// still hand it to a node that has the device. The client of a job the
    /// daemon handed to a node goes there.
    #[test]
    fn a_job_that_needs_a_device_goes_to_the_daemon_that_places_it() {
        let argv = vec!["cargo".to_string(), "test".to_string()];
        let gpu = Settings {
            host: Some("build-1".into()),
            needs: vec!["gpu".into()],
            ..Settings::default()
        };
        let mut req = new_request(&argv, &gpu, None, None);
        assert_eq!(req.needs, ["gpu"]);
        assert_eq!(remote_host(&mut req, &gpu, || false), None);
        assert_eq!(req.local_reason, "", "the daemon may still hand it on");
        assert_eq!(crate::server::spill::refusal(&req), None);
        let handed = Settings {
            handed: true,
            ..gpu.clone()
        };
        let mut req = new_request(&argv, &handed, None, None);
        assert_eq!(
            remote_host(&mut req, &handed, || false).map(String::as_str),
            Some("build-1")
        );
    }

    /// A wrapper that routes its jobs to a node sets `SLOT_SPILLED` beside
    /// `SLOT_HOST` (no run here after a failed start). A job that needs a
    /// device goes past that route to this machine's daemon, and the marker
    /// must not reach it: the daemon would read it as a job a node sent back
    /// and refuse it with "no build node that takes jobs has it". A job
    /// without a device keeps it.
    #[test]
    fn a_device_job_past_the_node_route_does_not_carry_its_marker() {
        let argv = vec!["true".to_string()];
        let routed = Settings {
            host: Some("build-1".into()),
            needs: vec!["bench".into()],
            ..Settings::default()
        };
        let mut req = new_request(&argv, &routed, None, None);
        assert_eq!(remote_host(&mut req, &routed, || false), None);
        req.env = vec!["SLOT_SPILLED=1".into(), "SLOT_HOST=build-1".into()];
        past_the_node_route(&mut req, &routed);
        assert_eq!(crate::server::spill::refusal(&req), None);
        assert_eq!(req.env, ["SLOT_HOST=build-1"]);
        let plain = Settings {
            needs: Vec::new(),
            ..routed.clone()
        };
        let mut req = new_request(&argv, &plain, None, None);
        req.env = vec!["SLOT_SPILLED=1".into()];
        past_the_node_route(&mut req, &plain);
        assert_eq!(req.env, ["SLOT_SPILLED=1"]);
        let handed = Settings {
            handed: true,
            ..routed.clone()
        };
        let mut req = new_request(&argv, &handed, None, None);
        req.env = vec!["SLOT_SPILLED=1".into()];
        past_the_node_route(&mut req, &handed);
        assert_eq!(req.env, ["SLOT_SPILLED=1"]);
    }

    #[test]
    fn here_skips_remote_mode() {
        let argv = vec!["git".to_string(), "push".to_string()];
        let remote = Settings {
            host: Some("build-1".into()),
            ..Settings::default()
        };
        let here = Settings {
            here: true,
            ..remote.clone()
        };
        let mut req = new_request(&argv, &here, None, None);
        let asked = std::cell::Cell::new(false);
        let to = remote_host(&mut req, &here, || {
            asked.set(true);
            true
        });
        assert_eq!(to, None);
        assert!(!asked.get(), ".slot.toml is not read with --here");
        assert_eq!(req.local_reason, "here: needs this host");

        let mut req = new_request(&argv, &remote, None, None);
        assert_eq!(
            remote_host(&mut req, &remote, || false).map(String::as_str),
            Some("build-1")
        );
        assert_eq!(req.local_reason, "");
        assert_eq!(remote_host(&mut req, &remote, || true), None);
        assert_eq!(req.local_reason, "local requested");

        let mut req = new_request(&argv, &Settings::default(), None, None);
        assert_eq!(remote_host(&mut req, &Settings::default(), || true), None);
        assert_eq!(req.local_reason, "");
    }

    #[test]
    fn a_failed_remote_start_names_its_first_error_line() {
        assert_eq!(
            sync_failed("rsync: connection unexpectedly closed\ncode 12"),
            "sync failed: rsync: connection unexpectedly closed"
        );
        assert_eq!(
            sync_failed("\n  ssh: timeout  \n"),
            "sync failed: ssh: timeout"
        );
        assert_eq!(sync_failed(""), "sync failed");
    }

    /// A job that built in its target directory itself.
    fn built_at(dir: &str) -> JobTarget {
        JobTarget {
            dir: dir.into(),
            built: dir.into(),
        }
    }

    #[test]
    fn fetch_source_maps_target_to_the_job_target_dir() {
        let t = "/srv/cache/target/abc";
        let j = built_at(t);
        let m = "ws/abc";
        assert_eq!(
            fetch_source("target/debug/ess", m, &j),
            Ok("/srv/cache/target/abc/debug/ess".into())
        );
        assert_eq!(fetch_source("target", m, &j), Ok(t.into()));
        assert_eq!(
            fetch_source("bin/tool", m, &j),
            Ok("ws/abc/bin/tool".into())
        );
        assert_eq!(
            fetch_source("targets/x", m, &j),
            Ok("ws/abc/targets/x".into())
        );
        for bad in ["", "/etc/passwd", "../x", "target/../../x", "./x"] {
            assert!(fetch_source(bad, m, &j).is_err(), "{bad}");
        }
        let old = fetch_source("target/debug/ess", m, &JobTarget::default()).unwrap_err();
        assert!(old.contains("0.8.0"), "{old}");
    }

    /// A same-path job of a nested crate (`--manifest-path sub/Cargo.toml`)
    /// in a tree view built in `.slot-view` of `sub/target`: every path in
    /// that target directory is read there, the directory itself too, and
    /// any other path of the tree at its own place. At the real path the
    /// job built in `sub/target` itself, where the path is read.
    #[test]
    fn fetch_source_reads_a_nested_target_dir_where_the_job_built() {
        let m = "/work/spec";
        let view = JobTarget {
            dir: "/work/spec/sub/target".into(),
            built: "/work/spec/sub/target/.slot-view".into(),
        };
        let at = |p: &str, j: &JobTarget| fetch_source(p, m, j).unwrap();
        assert_eq!(
            at("sub/target/release/spec-lsp", &view),
            "/work/spec/sub/target/.slot-view/release/spec-lsp"
        );
        assert_eq!(at("sub/target", &view), view.built);
        assert_eq!(
            at("target/release/spec-lsp", &view),
            "/work/spec/sub/target/.slot-view/release/spec-lsp"
        );
        for other in ["sub/targets/x", "sub/src/main.rs", "other/target/x"] {
            assert_eq!(at(other, &view), format!("{m}/{other}"), "{other}");
        }
        let real = built_at("/work/spec/sub/target");
        assert_eq!(
            at("sub/target/release/spec-lsp", &real),
            "/work/spec/sub/target/release/spec-lsp"
        );
        // A mirror's job builds in the node's cache, which no path of the
        // mirror names.
        let cache = JobTarget {
            dir: "/srv/cache/target/abc".into(),
            built: "/srv/cache/target/abc/.slot-view".into(),
        };
        assert_eq!(
            fetch_source("sub/target/debug/x", "ws/abc", &cache),
            Ok("ws/abc/sub/target/debug/x".into())
        );
    }

    /// `slot --fetch sub/target` after a job in a tree view: the content
    /// of `.slot-view` lands in `sub/target`, not in `sub/.slot-view`. A
    /// path the job did not build fails and names where it was read.
    #[test]
    fn a_fetched_target_dir_gets_the_content_of_where_the_job_built() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let home = root.join("node");
        let built = home.join("ws/abc/sub/target/.slot-view");
        std::fs::create_dir_all(built.join("debug")).unwrap();
        std::fs::write(built.join("debug/tool"), "tool").unwrap();
        let script = root.join("ssh.sh");
        std::fs::write(
            &script,
            "home=$1; shift 2; cd \"$home\" || exit 1\nexec \"$@\"\n",
        )
        .unwrap();
        let top = root.join("tree");
        let job = JobTarget {
            dir: "ws/abc/sub/target".into(),
            built: "ws/abc/sub/target/.slot-view".into(),
        };
        let mut s = Settings {
            ssh: vec![
                "sh".into(),
                script.display().to_string(),
                home.display().to_string(),
            ],
            fetch: vec!["sub/target".into()],
            ..Settings::default()
        };
        assert_eq!(fetch("node", &top, "ws/abc", &job, &s), 0);
        assert_eq!(
            std::fs::read_to_string(top.join("sub/target/debug/tool")).unwrap(),
            "tool"
        );
        assert!(!top.join("sub/.slot-view").exists());
        assert!(!top.join("sub/target/.slot-view").exists());
        s.fetch = vec!["sub/target/debug/none".into()];
        assert_eq!(fetch("node", &top, "ws/abc", &job, &s), 1);
    }

    /// `slot --fetch run` over a local `run/` from an earlier fetch: every
    /// entry takes the node's content and type, a non-empty local directory
    /// that is a link or a file on the node included (rsync refused those
    /// with "cannot delete non-empty directory", exit 23).
    #[test]
    fn a_fetched_directory_replaces_local_entries_of_another_type() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let home = root.join("node");
        let run = home.join("ws/abc/run");
        std::fs::create_dir_all(run.join("2")).unwrap();
        std::fs::create_dir_all(run.join("was-file")).unwrap();
        std::fs::write(run.join("2/out"), "two").unwrap();
        std::fs::write(run.join("was-file/x"), "dir now").unwrap();
        std::fs::write(run.join("was-dir"), "file now").unwrap();
        std::fs::write(run.join("same"), "new content").unwrap();
        std::os::unix::fs::symlink("2", run.join("fresh")).unwrap();
        let script = root.join("ssh.sh");
        std::fs::write(
            &script,
            "home=$1; shift 2; cd \"$home\" || exit 1\nexec \"$@\"\n",
        )
        .unwrap();
        let top = root.join("tree");
        let local = top.join("run");
        for d in ["fresh", "was-dir", "1"] {
            std::fs::create_dir_all(local.join(d)).unwrap();
            std::fs::write(local.join(d).join("old"), "old").unwrap();
        }
        std::fs::write(local.join("was-file"), "old").unwrap();
        std::fs::write(local.join("same"), "old").unwrap();
        let s = Settings {
            ssh: vec![
                "sh".into(),
                script.display().to_string(),
                home.display().to_string(),
            ],
            fetch: vec!["run".into()],
            ..Settings::default()
        };
        assert_eq!(fetch("node", &top, "ws/abc", &JobTarget::default(), &s), 0);
        assert_eq!(
            std::fs::read_link(local.join("fresh")).unwrap(),
            Path::new("2")
        );
        assert_eq!(
            std::fs::read_to_string(local.join("fresh/out")).unwrap(),
            "two"
        );
        assert_eq!(
            std::fs::read_to_string(local.join("was-dir")).unwrap(),
            "file now"
        );
        assert_eq!(
            std::fs::read_to_string(local.join("was-file/x")).unwrap(),
            "dir now"
        );
        assert_eq!(
            std::fs::read_to_string(local.join("same")).unwrap(),
            "new content"
        );
        assert!(
            local.join("1/old").is_file(),
            "a local entry the node lacks stays"
        );
    }

    /// A fake daemon: for each script, accepts one connection, reads the
    /// request, reports it, writes the script's frames and closes. Between
    /// connections the socket is gone for `gap`, as during a re-exec.
    fn fake_daemon(
        socket: PathBuf,
        scripts: Vec<Vec<Frame>>,
        gap: Duration,
    ) -> mpsc::Receiver<Request> {
        let (tx, rx) = mpsc::channel();
        let l = UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let mut l = Some(l);
            for (i, frames) in scripts.into_iter().enumerate() {
                if i > 0 {
                    std::thread::sleep(gap);
                    l = Some(UnixListener::bind(&socket).unwrap());
                }
                let (c, _) = l.as_ref().unwrap().accept().unwrap();
                let mut line = String::new();
                BufReader::new(&c).read_line(&mut line).unwrap();
                tx.send(serde_json::from_str(&line).unwrap()).unwrap();
                let mut w = &c;
                for f in frames {
                    let mut b = serde_json::to_vec(&f).unwrap();
                    b.push(b'\n');
                    w.write_all(&b).unwrap();
                }
                drop(l.take());
                let _ = std::fs::remove_file(&socket);
                drop(c);
            }
        });
        rx
    }

    fn request() -> Request {
        Request {
            argv: vec!["cargo".into(), "check".into()],
            cwd: "/w".into(),
            ..Request::default()
        }
    }

    /// No wait for an absent daemon, `upgrade` for an upgrading one, no
    /// local run.
    fn waits(upgrade: Duration) -> Waits {
        Waits {
            absent: Duration::ZERO,
            upgrade,
            fallback: false,
        }
    }

    fn git_setup(cwd: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgSign=false",
                "-c",
                "user.name=Slot Test",
                "-c",
                "user.email=slot@example.invalid",
                "-c",
                "protocol.file.allow=always",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn checkout_identity_follows_git_from_inside_a_subdirectory() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap().join("main-repo");
        let outside = dir.path().join("scratch/.sdc/impl-gate");
        let inside = repo.join(".sdc/impl-gate");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&inside).unwrap();
        git_setup(&repo, &["init", "-q"]);

        let info = checkout_info(&outside);
        assert!(matches!(info.checkout, Some(Checkout::Directory)));
        assert_eq!(git_info(&outside), (None, None));

        assert!(matches!(
            checkout_info(&inside).checkout,
            Some(Checkout::Repository)
        ));
        assert_eq!(git_info(&inside), (Some(repo), Some("main-repo".into())));
    }

    #[test]
    fn detached_linked_checkout_keeps_the_common_repository_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = root.join("main-repo");
        let linked = root.join("linked-checkout");
        std::fs::create_dir(&repo).unwrap();
        git_setup(&repo, &["init", "-q"]);
        git_setup(&repo, &["commit", "--allow-empty", "-qm", "initial"]);
        git_setup(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().unwrap(),
            ],
        );
        let cwd = linked.join("nested");
        std::fs::create_dir(&cwd).unwrap();

        assert!(matches!(
            checkout_info(&cwd).checkout,
            Some(Checkout::Worktree { name }) if name == "linked-checkout"
        ));
        assert_eq!(git_info(&cwd), (Some(linked), Some("main-repo".into())));
    }

    #[test]
    fn a_submodule_is_a_repository_with_its_own_git_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = root.join("main-repo");
        let source = root.join("component-repo");
        std::fs::create_dir(&repo).unwrap();
        std::fs::create_dir(&source).unwrap();
        git_setup(&source, &["init", "-q"]);
        git_setup(&source, &["commit", "--allow-empty", "-qm", "initial"]);
        git_setup(&repo, &["init", "-q"]);
        git_setup(
            &repo,
            &[
                "submodule",
                "add",
                "-q",
                source.to_str().unwrap(),
                "vendor/component",
            ],
        );
        let submodule = repo.join("vendor/component");
        let cwd = submodule.join("nested");
        std::fs::create_dir(&cwd).unwrap();

        assert!(matches!(
            checkout_info(&cwd).checkout,
            Some(Checkout::Repository)
        ));
        assert_eq!(git_info(&cwd), (Some(submodule), Some("component".into())));
    }

    #[test]
    fn a_broken_git_directory_has_unknown_identity() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".git"), "gitdir: missing\n").unwrap();

        assert!(checkout_info(dir.path()).checkout.is_none());
        assert_eq!(git_info(dir.path()), (None, None));
    }

    #[test]
    fn a_job_dropped_while_queued_is_resubmitted_once() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s");
        let queued = Frame::Info {
            msg: "slot: job 1 queued".into(),
        };
        let rx = fake_daemon(
            socket.clone(),
            vec![
                vec![queued],
                vec![
                    Frame::Start {
                        id: 1,
                        target_dir: String::new(),
                        view_target: String::new(),
                        seeded_from: None,
                    },
                    Frame::Exit { code: 7 },
                ],
            ],
            Duration::from_millis(800),
        );
        let t0 = Instant::now();
        assert_eq!(
            submit_local(&socket, &request(), &waits(Duration::from_secs(10))),
            7
        );
        assert!(t0.elapsed() >= Duration::from_millis(800));
        assert_eq!(rx.recv().unwrap(), request());
        assert_eq!(rx.recv().unwrap(), request(), "the same request again");
    }

    #[test]
    fn a_started_job_is_not_resubmitted() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s");
        let rx = fake_daemon(
            socket.clone(),
            vec![
                vec![Frame::Start {
                    id: 1,
                    target_dir: String::new(),
                    view_target: String::new(),
                    seeded_from: None,
                }],
                vec![Frame::Exit { code: 0 }],
            ],
            Duration::from_millis(100),
        );
        assert_eq!(
            submit_local(&socket, &request(), &waits(Duration::from_secs(10))),
            3
        );
        assert_eq!(rx.recv().unwrap(), request());
        assert!(
            rx.recv_timeout(Duration::from_millis(500)).is_err(),
            "no second submission"
        );
    }

    #[test]
    fn output_from_an_older_daemon_counts_as_started() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s");
        let rx = fake_daemon(
            socket.clone(),
            vec![vec![Frame::Out { b: String::new() }]],
            Duration::ZERO,
        );
        assert_eq!(
            submit_local(&socket, &request(), &waits(Duration::from_millis(600))),
            3
        );
        assert_eq!(rx.recv().unwrap(), request());
    }

    fn touch(marker: &Path) -> Request {
        Request {
            argv: vec!["touch".into(), marker.to_string_lossy().into_owned()],
            ..Request::default()
        }
    }

    #[test]
    fn with_no_daemon_the_command_does_not_run_and_the_call_fails() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let w = Waits {
            absent: Duration::from_millis(300),
            ..waits(Duration::from_secs(10))
        };
        let t0 = Instant::now();
        assert_eq!(
            submit_local(&dir.path().join("none.sock"), &touch(&marker), &w),
            NOT_RUN
        );
        assert!(t0.elapsed() >= Duration::from_millis(300), "it waited");
        assert!(!marker.exists(), "the command ran outside the pool");
    }

    #[test]
    fn with_the_opt_in_and_no_daemon_the_command_runs_here() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let w = Waits {
            fallback: true,
            ..waits(Duration::from_secs(10))
        };
        assert_eq!(
            submit_local(&dir.path().join("none.sock"), &touch(&marker), &w),
            0
        );
        assert!(marker.exists());
    }

    #[test]
    fn a_daemon_that_comes_back_within_the_wait_runs_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s");
        let (tx, rx) = mpsc::channel();
        let s = socket.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            let frames = vec![
                Frame::Start {
                    id: 1,
                    target_dir: String::new(),
                    view_target: String::new(),
                    seeded_from: None,
                },
                Frame::Exit { code: 5 },
            ];
            tx.send(fake_daemon(s, vec![frames], Duration::ZERO))
                .unwrap();
        });
        let w = Waits {
            absent: Duration::from_secs(10),
            ..waits(Duration::from_secs(10))
        };
        assert_eq!(submit_local(&socket, &request(), &w), 5);
        assert_eq!(rx.recv().unwrap().recv().unwrap(), request());
    }

    #[test]
    fn a_job_whose_daemon_does_not_come_back_from_an_upgrade_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s");
        let marker = dir.path().join("ran");
        let queued = Frame::Info {
            msg: "slot: job 1 queued".into(),
        };
        let _rx = fake_daemon(socket.clone(), vec![vec![queued]], Duration::ZERO);
        assert_eq!(
            submit_local(&socket, &touch(&marker), &waits(Duration::from_millis(400))),
            NOT_RUN
        );
        assert!(!marker.exists(), "the command ran outside the pool");
    }

    #[test]
    fn a_local_request_carries_the_callers_open_file_limit() {
        let mut req = request();
        assert_eq!(req.nofile, None);
        local_fields(&mut req, Path::new("/w/sub"));
        assert_eq!(req.cwd, "/w/sub");
        assert_eq!(req.nofile, Some(crate::proto::FileLimit::of_this_process()));
        let line = serde_json::to_string(&req).unwrap();
        assert!(line.contains(r#""nofile":{"soft":"#), "{line}");
    }

    /// What one connection of [`Node`] does with the request it gets.
    enum Answer {
        /// Takes the request, answers with these frames and closes; its
        /// ssh ends with this status.
        Frames(Vec<Frame>, Option<i32>),
        /// Takes no byte: the write fails.
        Refuses,
    }

    /// A writer that keeps what it gets, or fails.
    struct Taken(Option<Arc<Mutex<Vec<String>>>>);

    impl Write for Taken {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let Some(got) = &self.0 else {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            };
            got.lock()
                .unwrap()
                .push(String::from_utf8_lossy(buf).into_owned());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A stand-in for a server reached through ssh: one answer per
    /// connection, in order, and the last one for every connection after.
    struct Node {
        answers: Vec<Answer>,
        /// The `again` argument of each connection.
        connects: Vec<bool>,
        /// What each connection got written.
        got: Arc<Mutex<Vec<String>>>,
    }

    impl Node {
        fn new(answers: Vec<Answer>) -> Self {
            Self {
                answers,
                connects: Vec::new(),
                got: Arc::default(),
            }
        }

        fn connect(&mut self, again: bool) -> Conn {
            let n = self.connects.len().min(self.answers.len() - 1);
            self.connects.push(again);
            let (text, writer, status) = match &self.answers[n] {
                Answer::Frames(frames, status) => {
                    let mut text = Vec::new();
                    for f in frames {
                        text.extend(serde_json::to_vec(f).unwrap());
                        text.push(b'\n');
                    }
                    (text, Taken(Some(self.got.clone())), *status)
                }
                Answer::Refuses => (Vec::new(), Taken(None), Some(1)),
            };
            Conn {
                reader: Box::new(std::io::Cursor::new(text)),
                writer: Box::new(writer),
                closer: Box::new(|| {}),
                status: Some(Box::new(move || status)),
            }
        }

        /// The requests the connections got, one line each.
        fn requests(&self) -> Vec<Request> {
            self.got
                .lock()
                .unwrap()
                .iter()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }
    }

    /// Sends [`request`] to `node` as a job of host `node-1`; returns how
    /// it ended and what the caller read on stderr.
    fn sent_to(node: &mut Node, w: NodeWait) -> (Result<Ended, String>, String) {
        let (ended, err, _) = sent_to_told(node, w);
        (ended, err)
    }

    /// [`sent_to`], with what the client was told of its wait, in order.
    fn sent_to_told(node: &mut Node, w: NodeWait) -> (Result<Ended, String>, String, Vec<bool>) {
        let mut err = Vec::new();
        let mut told = Vec::new();
        let req = request();
        let ended = send_waiting(
            "node-1",
            w,
            |again| Ok(node.connect(again)),
            |c| talk(c, &req),
            &mut |waits| told.push(waits),
            &mut err,
        );
        (
            ended.map_err(|e| format!("{e:#}")),
            String::from_utf8(err).unwrap(),
            told,
        )
    }

    /// A wait of `bound_ms` with a send every 20 ms.
    fn node_wait(bound_ms: u64) -> NodeWait {
        NodeWait {
            bound: Duration::from_millis(bound_ms),
            poll: Duration::from_millis(20),
        }
    }

    const WAITING: &str = "slot: waiting for node-1: its daemon does not answer (a restart or a drain); the job is sent again when it answers\n";

    fn started() -> Frame {
        Frame::Start {
            id: 1,
            target_dir: String::new(),
            view_target: String::new(),
            seeded_from: None,
        }
    }

    #[test]
    fn a_job_whose_nodes_daemon_does_not_answer_is_sent_again_until_it_does() {
        let queued = Frame::Info {
            msg: "slot: job 1 queued".into(),
        };
        let mut node = Node::new(vec![
            // The server's step found no socket: a daemon that drains.
            Answer::Frames(vec![], Some(3)),
            // ssh was gone before the request was written.
            Answer::Refuses,
            // A reloading daemon dropped the job it had queued.
            Answer::Frames(vec![queued], Some(0)),
            Answer::Frames(vec![started(), Frame::Exit { code: 7 }], Some(0)),
        ]);
        let t0 = Instant::now();
        let (ended, err) = sent_to(&mut node, node_wait(10_000));
        assert_eq!(ended, Ok(Ended::Exit(7)), "{err}");
        assert_eq!(err, WAITING, "one line, however often the job is sent");
        assert_eq!(
            node.connects,
            [false, true, true, true],
            "every connection after the first says the job is sent again"
        );
        assert_eq!(
            node.requests(),
            [request(), request(), request()],
            "the same request each time"
        );
        assert!(
            t0.elapsed() >= Duration::from_millis(60),
            "a poll between two sends"
        );
    }

    /// The job's row says it waits for a node that drains while it waits,
    /// and `queued on` again each time it is sent; a job sent once is
    /// told nothing.
    #[test]
    fn a_job_waiting_for_a_draining_node_is_told_so() {
        let mut node = Node::new(vec![
            Answer::Frames(vec![], Some(3)),
            Answer::Frames(vec![], Some(3)),
            Answer::Frames(vec![started(), Frame::Exit { code: 0 }], Some(0)),
        ]);
        let (ended, _, told) = sent_to_told(&mut node, node_wait(10_000));
        assert_eq!(ended, Ok(Ended::Exit(0)));
        assert_eq!(told, [true, false, true, false]);

        let mut node = Node::new(vec![Answer::Frames(vec![started()], Some(0))]);
        let (_, _, told) = sent_to_told(&mut node, node_wait(10_000));
        assert_eq!(told, Vec::<bool>::new());
    }

    #[test]
    fn at_the_bound_a_job_whose_nodes_daemon_does_not_answer_did_not_start() {
        let mut node = Node::new(vec![Answer::Frames(vec![], Some(3))]);
        let t0 = Instant::now();
        let (ended, err) = sent_to(&mut node, node_wait(90));
        let why = ended.unwrap_err();
        assert!(
            why.starts_with("its daemon did not answer within "),
            "{why}"
        );
        assert_eq!(err, WAITING);
        assert!(t0.elapsed() >= Duration::from_millis(90));
        assert!(
            node.connects.len() >= 2 && node.connects.len() <= 6,
            "sent every poll up to the bound: {:?}",
            node.connects
        );
        let secs = NodeWait {
            bound: Duration::from_secs(1),
            poll: Duration::from_secs(1),
        };
        let (ended, _) = sent_to(&mut node, secs);
        assert_eq!(
            ended,
            Err("its daemon did not answer within 1s".into()),
            "the bound as the settings write it"
        );
    }

    #[test]
    fn a_job_whose_ssh_failed_is_not_sent_again() {
        let mut node = Node::new(vec![Answer::Frames(vec![], Some(SSH_FAILED))]);
        let (ended, err) = sent_to(&mut node, node_wait(10_000));
        assert_eq!(ended, Ok(Ended::Lost { started: false }));
        assert_eq!(err, "", "no wait for a server that was not reached");
        assert_eq!(node.connects, [false]);
    }

    #[test]
    fn a_job_that_started_on_a_node_is_not_sent_again() {
        let mut node = Node::new(vec![Answer::Frames(vec![started()], Some(0))]);
        let (ended, err) = sent_to(&mut node, node_wait(10_000));
        assert_eq!(ended, Ok(Ended::Lost { started: true }));
        assert_eq!(err, "");
        assert_eq!(node.connects, [false], "its process may have run");
    }

    #[test]
    fn with_a_node_wait_of_zero_a_lost_job_ends_at_once() {
        let mut node = Node::new(vec![Answer::Frames(vec![], Some(3))]);
        let (ended, err) = sent_to(&mut node, node_wait(0));
        assert_eq!(ended, Ok(Ended::Lost { started: false }));
        assert_eq!(err, "");
        assert_eq!(node.connects, [false]);

        let mut node = Node::new(vec![Answer::Refuses]);
        let (ended, _) = sent_to(&mut node, node_wait(0));
        assert_eq!(ended, Ok(Ended::Unsent("broken pipe".into())));
        assert_eq!(node.connects, [false]);
    }

    #[test]
    fn the_node_wait_is_35_minutes_unless_the_variable_names_another() {
        assert_eq!(node_wait_of(None, false), Duration::from_secs(35 * 60));
        assert_eq!(Settings::default().node_wait, NodeWait::default());
        assert_eq!(NodeWait::default().bound, DEFAULT_NODE_WAIT);
        assert_eq!(NodeWait::default().poll, Duration::from_secs(5));
        assert_eq!(node_wait_of(Some("90"), false), Duration::from_secs(90));
        assert_eq!(node_wait_of(Some("10m"), false), Duration::from_secs(600));
        for zero in ["0", "0s", "0m", "0h"] {
            assert_eq!(node_wait_of(Some(zero), false), Duration::ZERO, "{zero}");
        }
        assert_eq!(
            node_wait_of(Some("soon"), false),
            DEFAULT_NODE_WAIT,
            "a value that is no duration"
        );
    }

    /// A job this machine's daemon handed to a node has that daemon's own
    /// rule: its client ends with the exit code that puts the job back in
    /// the daemon's queue, at once, whatever the variable names.
    #[test]
    fn a_job_a_daemon_handed_to_a_node_does_not_wait_for_the_nodes_daemon() {
        assert_eq!(node_wait_of(None, true), Duration::ZERO);
        let w = NodeWait {
            bound: node_wait_of(Some("30s"), true),
            poll: Duration::from_millis(20),
        };
        let mut node = Node::new(vec![
            Answer::Frames(vec![], Some(3)),
            Answer::Frames(vec![started(), Frame::Exit { code: 0 }], Some(0)),
        ]);
        let (ended, err) = sent_to(&mut node, w);
        assert_eq!(err, "", "no wait");
        assert_eq!(node.connects, [false], "not sent again");
        assert_eq!(ended, Ok(Ended::Lost { started: false }));
        assert_eq!(
            ended.map(Ended::code),
            Ok(crate::server::spill::INFRA_EXIT),
            "the daemon queues it here again"
        );
    }
}

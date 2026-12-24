//! `slot serve`: queues jobs on the jobserver pool, runs them, streams output
//! to the client and publishes live state to the web UI.

pub mod cache;
pub mod handover;
mod http;
pub mod limits;
pub mod machine;
mod metrics;
pub mod nodes;
mod orders;
pub mod priority;
mod ring;
pub mod spill;
mod tally;
mod track;
mod upgrade;
mod warm;

use tally::Tally;

use spill::Ran;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::SocketAddr;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, bail};
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::signal::{Signal, killpg};
use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid, waitpid};
use nix::unistd::Pid;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader as TokioBufReader,
};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::admission;
use crate::call;
use crate::census;
use crate::cpu_limit;
use crate::job_parallel;
use crate::jobserver::{self, Pool, WaiterHandle};
use crate::policy;
use crate::procstat::{self, Proc, Snapshot, Tracker};
use crate::proto::{Frame, Request};
use crate::rewrite::Rewriter;
use crate::run_limit;
use crate::sandbox::First;
use crate::toolchain::{self, Context};
use crate::types::{
    Event, HeadroomBase, HostCensus, Job, JobState, LOCAL_NODE, LiveJob, Node, NodeKind, NodeState,
    Priority, SccacheWatch, State, Unit,
};

pub use ring::Ring;

/// The async runtime the daemon runs on.
pub type Runtime = tokio::runtime::Runtime;

/// A multi-threaded runtime for [`Server::run`].
pub fn runtime() -> Result<Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

/// Daemon configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Unix socket clients connect to.
    pub socket: PathBuf,
    /// Web UI address; `None` disables it.
    pub http: Option<SocketAddr>,
    /// Pool size.
    pub tokens: usize,
    /// Tokens a go job holds.
    pub go_tokens: usize,
    /// Whether a headroom also sets `CPUQuota` on the daemon's systemd unit.
    pub cpu_quota: bool,
    /// Default thread count of test runners in a job (`RUST_TEST_THREADS`,
    /// `NEXTEST_TEST_THREADS`, `GOMAXPROCS`) when the caller sets none. A
    /// remote job gets its width instead ([`crate::width`]).
    pub test_threads: usize,
    /// Jobserver FIFO and job log.
    pub state_dir: PathBuf,
    /// Where remote clients sync workspaces.
    pub ws_root: PathBuf,
    /// Target dirs and caches for synced workspaces.
    pub cache_root: PathBuf,
    /// systemd `MemoryMax` per job; `None` = off.
    pub memory_max: Option<String>,
    /// Finished jobs kept in memory.
    pub keep_jobs: usize,
    /// systemd `CPUWeight` for jobs; `None` = leave unset.
    pub cpu_weight: Option<u16>,
    /// Call mode: headroom while a call holds the microphone or the camera,
    /// percent; 0 = off. A value saved through `PUT /api/limits` wins.
    pub call_headroom: u8,
    /// Time without capture after which a call counts as ended.
    pub call_off_after: Duration,
    /// Applications whose capture is not a call (level meters, mixers).
    pub call_ignore: Vec<String>,
    /// Watch sccache servers: give back jobserver tokens they lost, and
    /// log their counters once a minute.
    pub sccache_watch: bool,
    /// Free memory and disk a job needs before it may start; 0 turns one off.
    pub admission: admission::Limits,
    /// Longest time an upgrade stops admission while jobs run; zero never stops it.
    pub upgrade_hold: Duration,
    /// A queued job that waited longer than this is ordered as `high`;
    /// zero never promotes. A delay saved through `PUT /api/priority` wins.
    pub promote_after: Duration,
    /// A queued job may be passed by later jobs (one predicted to run a few
    /// seconds, one that fits in slots a larger request collected) only
    /// until it has waited this long; zero: nobody passes, the queue is
    /// served by level, then arrival.
    pub pass_for: Duration,
    /// The clock a queued job's wait is measured by for that, ms since the
    /// epoch: [`now_ms`] outside tests.
    pub clock: fn() -> i64,
    /// How often a job that waits for its target directory looks at it
    /// again: [`TARGET_POLL`] outside tests.
    pub target_poll: Duration,
    /// How long after its start a job counts as about to take cargo's lock
    /// on its target directory: [`TARGET_SETTLE`] outside tests.
    pub target_settle: Duration,
    /// How long a job waits for its slots before its client is told its
    /// place in the queue; each later note comes after twice the wait
    /// before, at most [`QUEUE_NOTE_MAX`]. Zero: no note. [`QUEUE_NOTE`]
    /// outside tests.
    pub queue_note: Duration,
    /// How often the token watch looks for lost and surplus jobserver
    /// tokens: [`TOKEN_WATCH`] outside tests.
    pub token_watch: Duration,
    /// How often a job held for disk, memory or the host's CPUs looks
    /// again: [`RESOURCE_POLL`] outside tests.
    pub resource_poll: Duration,
    /// The host's busy CPUs, in parts, for the CPU limit (`slot
    /// cpu-limit`). `None` reads the census sampler's figure, as everywhere
    /// outside tests.
    pub cpu_busy: Option<fn() -> Option<cpu_limit::Parts>>,
    /// CPUs of the host; `None` counts them, as everywhere outside tests.
    pub host_cpus: Option<u32>,
    /// The longest a job is held for the host's CPUs:
    /// [`cpu_limit::HOLD_MAX`] outside tests.
    pub cpu_hold_max: Duration,
    /// After a job started on that bound, how long the next job held as
    /// long must wait: [`cpu_limit::STARTING_MS`] outside tests, so held
    /// jobs that reach the bound together start one by one.
    pub cpu_bound_gap: Duration,
    /// CPU pressure of the host (`some avg10`, percent), for the brake of
    /// admission by share. `None` reads the census sampler's, as everywhere
    /// outside tests.
    pub cpu_pressure: Option<fn() -> f64>,
    /// Bytes the synced workspaces (source mirror and target directory)
    /// may take together before the least recently used idle ones are
    /// deleted; 0 = no budget (the disk floor still evicts).
    pub cache_budget: u64,
    /// A synced workspace no job and no sync used for this long is deleted
    /// (`--cache-idle`); zero keeps every workspace until the budget or the
    /// disk floor needs its space.
    pub cache_idle: Duration,
    /// How often the daemon looks at the synced workspaces without a job
    /// starting: [`CACHE_POLL`] outside tests.
    pub cache_poll: Duration,
    /// How a new workspace's target directory is copied from its sibling
    /// (`--seed-copy`).
    pub seed_copy: cache::SeedCopy,
    /// Eviction of local target directories under a disk floor.
    pub evict: crate::evict::Settings,
    /// Free bytes on the filesystem of a path, for the disk hold and
    /// eviction. `None` asks the filesystem, as everywhere outside tests.
    pub disk_free: Option<fn(&Path) -> Option<u64>>,
    /// The program that understands `slot __exec`, for a job whose
    /// open-file limit is not the daemon's: `/proc/self/exe` (the daemon's
    /// own image, also once the file was replaced) outside tests. `None`
    /// runs every job with the daemon's limit.
    pub exec_shim: Option<PathBuf>,
    /// On reload, hand running and queued jobs to the new binary instead of
    /// waiting for an idle pool (`handover`); the bounded hold is the fallback.
    pub handover: bool,
    /// Run every job in this sandbox (`slot serve --sandbox`); `None` runs
    /// jobs as the daemon's user with its whole filesystem.
    pub sandbox: Option<crate::sandbox::Sandbox>,
    /// Run each synced cargo job in this tree view (`slot serve --tree-view`):
    /// its tree and target directory at one path per repository. `None`
    /// runs them at their own paths.
    pub tree_view: Option<crate::view::TreeView>,
    /// The slot binary, which runs `slot __cache-count` for a job in the
    /// tree view: the job's record then has the compile cache's counts of
    /// its own compiles (`crate::cache_count`). `None` counts nothing.
    pub cache_counter: Option<PathBuf>,
    /// The host configuration file (`cluster.toml`) whose remote nodes the
    /// daemon polls; `None` polls none.
    pub cluster_file: Option<PathBuf>,
    /// The settings file of the order service (`orders.toml`,
    /// [`crate::orders`]); `None`, or a file that is not there, takes no
    /// order.
    pub orders_file: Option<PathBuf>,
    /// Directories under which a remote client may mirror its tree at its
    /// own absolute path (`--same-path-root`); empty refuses such jobs.
    pub same_path_roots: Vec<PathBuf>,
    /// The devices of this host and their units (`--devices`, else
    /// [`crate::devices::detect`]): a job that needs one runs here only
    /// while a unit is free, and one this host lacks goes to a node that
    /// has it or is refused.
    pub devices: crate::devices::Devices,
}

/// systemd slice the scopes of jobs under `--memory-max` run in; the
/// headroom's CPU quota is set on it too.
pub const JOB_SLICE: &str = "slot.slice";

/// How often a job that waits for disk or memory looks again.
pub const RESOURCE_POLL: Duration = Duration::from_secs(2);

/// How often the daemon looks at the synced workspaces of remote clients
/// for one idle past `--cache-idle` or over `--cache-budget`, without a job
/// starting.
pub const CACHE_POLL: Duration = Duration::from_secs(60);

/// How often a job that waits for its cargo target directory looks at the
/// directory's lock again, at the gate and in the queue for slots.
pub const TARGET_POLL: Duration = Duration::from_secs(1);

/// A cargo job that started this recently counts as about to compile: cargo
/// reads its configuration and resolves the workspace before it takes the
/// lock on the build directory, so the lock is not held yet.
pub const TARGET_SETTLE: Duration = Duration::from_secs(3);

/// The first note of a queued job's place, after this long in the queue.
pub const QUEUE_NOTE: Duration = Duration::from_secs(60);

/// The longest gap between two notes of a queued job's place.
pub const QUEUE_NOTE_MAX: Duration = Duration::from_secs(600);

/// Jobs that started this recently count as still growing towards their
/// expected peak memory.
const STARTING_MS: i64 = 30_000;

/// Interval between two call probes.
const CALL_PROBE: Duration = Duration::from_secs(5);

/// Interval between two readings of the sccache counters.
const CACHE_STATS_EVERY: Duration = Duration::from_secs(60);

/// The systemd user unit this process runs in, from `/proc/self/cgroup`.
fn own_unit() -> Option<String> {
    let s = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = s.lines().find_map(|l| l.strip_prefix("0::"))?;
    if !path.contains("/user@") {
        return None;
    }
    let last = path.rsplit('/').next()?;
    let ext = Path::new(last).extension().and_then(|e| e.to_str());
    matches!(ext, Some("service" | "scope")).then(|| last.to_string())
}

/// Sets `CPUWeight` on the daemon's own unit so every job, which inherits
/// the cgroup, yields CPU to interactive applications.
fn apply_cpu_weight(weight: u16) -> String {
    let Some(unit) = own_unit() else {
        return "cpu weight not applied: not running in a systemd user unit".into();
    };
    let ok = Command::new("systemctl")
        .args(["--user", "set-property", "--runtime", &unit])
        .arg(format!("CPUWeight={weight}"))
        .stdin(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if ok {
        format!("cpu weight {weight} on {unit}")
    } else {
        format!("cpu weight not applied: systemctl set-property {unit} failed")
    }
}

/// Environment variable that tags every job with its id. Compile servers
/// such as sccache run the compiler outside the job's process tree but pass
/// the client's environment on, so the tag attributes that CPU to the job.
pub const JOB_ENV: &str = "SLOT_JOB";

/// The `cancel_reason` of a job its client took back before it started,
/// to send it to another node ([`crate::proto::WITHDRAW`]).
pub const WITHDRAWN: &str = "withdrawn: placed on another node";

/// Process names of compile servers whose children are attributed by tag.
pub const COMPILE_SERVERS: &[&str] = &["sccache"];

/// Samples averaged into one census log line (one per second).
const CENSUS_WINDOW: u32 = 10;

/// Ticks kept for `GET /api/history` (one per second).
const HISTORY_TICKS: usize = 900;

/// Work units per job sent in each tick.
const MAX_UNITS: usize = 12;

const OUTPUT_KEEP: usize = 256 << 10;
const DONE_OUTPUT_KEEP: usize = 50;

/// How often [`Server::token_watch`] looks for lost and surplus jobserver
/// tokens.
pub const TOKEN_WATCH: Duration = Duration::from_secs(15);

/// What the token watch keeps from its last pass.
#[derive(Debug, Default)]
struct TokenMemo {
    /// The shortfall of the last pass, when it saw one and wrote nothing back.
    short: Option<usize>,
    /// The surplus of the last pass, when it saw one and took nothing out.
    surplus: Option<usize>,
}

// Each flag is a fact of its own that the queue and the sampler read alone.
#[allow(clippy::struct_excessive_bools)]
struct Live {
    job: Job,
    pid: Option<i32>,
    held: usize,
    tracker: Tracker,
    out: Arc<Ring>,
    cores: f64,
    rss: u64,
    procs: usize,
    /// Peak memory the job is expected to reach, from earlier runs, and
    /// what that comes from; `slot history reset` estimates it again.
    expect: admission::Estimate,
    /// CPUs the job is expected to use while it runs, from earlier runs.
    expect_cores: f64,
    /// The job's CPUs over the last seconds, as the sampler saw them.
    recent: cpu_limit::Recent,
    /// Queued and weighed against the CPU limit: held for the host's CPUs
    /// ([`Server::resources_ready`]), or let through after such a hold and
    /// not started yet. The held jobs behind it count it, so they start in
    /// the queue's order.
    cpu_wait: bool,
    /// When the job was first held for the host's CPUs, Unix ms.
    cpu_wait_since: Option<i64>,
    /// The reason that holds it in the queue now, counted into
    /// `job.waits` when it stops holding ([`crate::waits`]).
    holding: Option<crate::waits::Holding>,
    /// How `slot cancel` stops the job.
    stop: Option<Stop>,
    /// The request, while queued: a handover queues it again.
    req: Option<Request>,
    /// The queued request's tokens, which a handover takes back.
    waiter: Option<WaiterHandle>,
    /// Output pump threads of the running job.
    pumps: Vec<std::thread::JoinHandle<PumpEnd>>,
    /// Path rewrites of a remote job, `(from, to)`: the server workspace
    /// path, and in a tree view the view's paths first.
    rewrite: Vec<(String, String)>,
    /// Exit code and CPU seconds once reaped.
    exited: Option<handover::Exited>,
    /// The first process of the job's sandbox, held from before the job's
    /// command started ([`crate::sandbox::First`]). `None` for a job that
    /// runs in no sandbox.
    first: Option<Arc<First>>,
    /// The client connection.
    conn: Option<u64>,
    /// Queued and at the gate of its cargo target directory
    /// ([`Server::target_ready`]): from its first look until it stands in
    /// the queue for slots.
    target_wait: bool,
    /// Set to `true` when the job ran past its run-time limit
    /// ([`Server::end_overdue`]); [`Server::supervise`] then ends it.
    overdue: watch::Sender<bool>,
    /// The share of the CPUs it asks for by share ([`crate::shares`]).
    share: f64,
    /// It claimed its start: with admission by share it holds no slot, so
    /// `held` does not tell a job that is about to start from a queued one.
    claimed: bool,
    /// It looked at the devices it needs here ([`Server::device_ready`]):
    /// until it claims its start it stands in their line, and the jobs
    /// served after it that need them wait behind it ([`device_verdict`]).
    device_line: bool,
    /// It may go to a remote node ([`spill`]) and has not been there.
    spillable: bool,
    /// The target directory its environment names (`CARGO_TARGET_DIR`,
    /// [`crate::evict::env_target`]), whatever its toolchain: eviction
    /// keeps it. For a job that arrived with a workspace, the one the
    /// daemon gives it ([`Server::job_target`]).
    env_target: Option<PathBuf>,
}

impl Live {
    /// Whether the job runs, or claimed its start and has no process yet.
    fn started(&self) -> bool {
        self.pid.is_some() || self.held > 0 || self.claimed
    }
}

/// What stands between a queued cargo job and its target directory: the
/// other jobs that compile into the same one.
#[derive(Debug, Default, PartialEq, Eq)]
struct TargetUse {
    /// The target directory.
    dir: PathBuf,
    /// A job that holds slots and has no process yet, or started less than
    /// the settle time ago: about to take cargo's lock.
    starting: Option<i64>,
    /// A job that has run for longer: it holds the lock while it compiles.
    running: Option<i64>,
    /// A queued job that is served first (higher level, else older) and
    /// waits for the directory too or stands in the queue for slots.
    ahead: Option<i64>,
}

/// Whether `l` is a local cargo job that compiles, and the target directory
/// it compiles into.
fn build_dir(l: &Live) -> Option<&str> {
    (!l.job.target_dir.is_empty() && crate::cargo_lock::compiles(&l.job.argv))
        .then_some(l.job.target_dir.as_str())
}

/// A job of the table as the devices of this host see it
/// ([`device_verdict`]).
#[derive(Debug, Clone, Copy)]
struct DeviceSeat<'a> {
    id: i64,
    priority: Priority,
    needs: &'a [String],
    /// It claimed its start here: it holds a unit of each device it needs.
    holds: bool,
    /// It stands in the line for its devices here: it looked at them and
    /// has not claimed its start ([`Live::device_line`]).
    waits: bool,
}

/// The jobs of `active` that need a device and are on this host (a job
/// handed to a node holds none here and waits for none here).
fn device_seats(active: &BTreeMap<i64, Live>) -> impl Iterator<Item = DeviceSeat<'_>> {
    active
        .iter()
        .filter(|(_, l)| !l.job.needs.is_empty() && matches!(l.job.node.as_str(), "" | LOCAL_NODE))
        .map(|(o, l)| DeviceSeat {
            id: *o,
            priority: l.job.priority,
            needs: &l.job.needs,
            holds: l.claimed,
            waits: l.device_line && !l.claimed,
        })
}

/// Why job `me` (its level and id), which needs the devices `needs`, may not
/// start on this host with the devices `have` ([`crate::devices::wait`]):
/// the units are held by the seats that claimed their start, or the units
/// left go to the seats in the line that are served first (higher level,
/// else older). So the jobs that wait for a device get it in the order of
/// the queue, whichever of them looks first after a unit came free (#193).
fn device_verdict<'a>(
    seats: impl IntoIterator<Item = DeviceSeat<'a>>,
    have: &crate::devices::Devices,
    me: (Priority, i64),
    needs: &[String],
) -> Option<String> {
    let mut holders: Vec<(i64, &[String])> = Vec::new();
    let mut ahead: Vec<(i64, &[String])> = Vec::new();
    for s in seats {
        if s.id == me.1 {
            continue;
        }
        if s.holds {
            holders.push((s.id, s.needs));
        } else if s.waits && (s.priority, s.id) < me {
            ahead.push((s.id, s.needs));
        }
    }
    crate::devices::wait(needs, have, &holders, &ahead)
}

/// [`device_verdict`] of job `id` over the table `active`.
fn device_wait(
    active: &BTreeMap<i64, Live>,
    have: &crate::devices::Devices,
    id: i64,
    needs: &[String],
) -> Option<String> {
    let priority = active.get(&id).map_or(Priority::Normal, |l| l.job.priority);
    device_verdict(device_seats(active), have, (priority, id), needs)
}

/// How the wait of a job for the devices it needs ended
/// ([`Server::device_ready`]).
#[derive(Debug, PartialEq, Eq)]
enum DeviceReady {
    /// A unit of each is free here.
    Here,
    /// A node that has them took the job: it goes there.
    Node(spill::Target),
    /// The client went away.
    Gone,
    /// This host lacks one and the job may not go to a node: the text says so.
    Nowhere(String),
}

/// The jobs in `active` that compile into the target directory of job `id`;
/// `None` when `id` is not a local cargo job that compiles. Of several jobs
/// of one kind it names the one with the lowest id (`ahead`: the one served
/// first).
fn target_use(active: &BTreeMap<i64, Live>, id: i64, now: i64, settle: i64) -> Option<TargetUse> {
    let me = active.get(&id)?;
    let dir = build_dir(me)?;
    let mut u = TargetUse {
        dir: PathBuf::from(dir),
        ..TargetUse::default()
    };
    let mut ahead = (me.job.priority, id);
    for (other, l) in active {
        if *other == id || build_dir(l) != Some(dir) {
            continue;
        }
        if l.pid.is_some() {
            let slot = if now - l.job.started_ms < settle {
                &mut u.starting
            } else {
                &mut u.running
            };
            slot.get_or_insert(*other);
        } else if l.started() {
            u.starting.get_or_insert(*other);
        } else if (l.target_wait || l.waiter.is_some()) && (l.job.priority, *other) < ahead {
            ahead = (l.job.priority, *other);
            u.ahead = Some(*other);
        }
    }
    Some(u)
}

/// A pump thread's end: its stream, and the pipe when it stopped for a
/// handover before the end of the stream.
type PumpEnd = (&'static str, Option<OwnedFd>);

/// A client connection, for a handover.
struct ConnEntry {
    /// A duplicate of the socket, which outlives the tokio halves across exec.
    fd: OwnedFd,
    uid: Option<u32>,
    /// Asks the writer for its unsent bytes; it writes nothing afterwards.
    ctl: Ctl,
    /// The request this connection brought, while its job is not in the
    /// table yet and nothing answered it: a handover in that time passes the
    /// request on, and the next image queues it.
    asked: Option<Box<Request>>,
}

/// How long a handover waits for a connection it accepted to send its
/// request.
const ARRIVING: Duration = Duration::from_secs(1);

/// Sends a client writer a request for its unsent bytes.
type Ctl = mpsc::UnboundedSender<oneshot::Sender<Vec<u8>>>;

/// The job record was not finished: a handover took it.
#[derive(Debug)]
struct HandedOver;

/// The submitter of a job and the means to stop it.
#[derive(Clone)]
struct Stop {
    /// User id of the client that submitted the job; `None` when unknown.
    uid: Option<u32>,
    /// Set to `true` to cancel, as when the client goes away.
    gone: Arc<watch::Sender<bool>>,
    /// The submitting client's frames.
    frames: mpsc::UnboundedSender<Frame>,
}

struct Done {
    job: Job,
    out: Option<Arc<Ring>>,
}

enum Output {
    NoJob,
    Dropped,
    Kept(Arc<Ring>),
}

struct Inner {
    next_id: i64,
    /// The file of the state directory that holds `next_id`
    /// ([`LAST_JOB_ID`]).
    numbers: File,
    active: BTreeMap<i64, Live>,
    done: VecDeque<Done>,
    /// Jobs this node ended over the last 25 hours, from the whole job log.
    tally: Tally,
    log: File,
    tag_cache: HashMap<i32, i64>,
    sys_prev: (u64, u64),
    sys_cpu: f64,
    job_cores: f64,
    metrics: metrics::Metrics,
    census: census::Census,
    window: census::Window,
    census_log: File,
    titles: HashMap<String, String>,
    title_pending: HashSet<String>,
    last_census: HostCensus,
    /// The host's busy CPUs over the last seconds, in parts, for the CPU
    /// limit.
    host_busy: cpu_limit::RecentParts,
    /// When the jobs that got a width started, for [`crate::width`].
    starts: crate::width::Starts,
    /// When a job last started on the CPU hold's bound, Unix ms.
    cpu_bound_ms: i64,
    controller: policy::Controller,
    /// Peak memory of finished jobs, for admission.
    memory: admission::History,
    /// The last `slot history reset` calls, oldest first, from the job log.
    resets: VecDeque<crate::history_reset::Reset>,
    /// Set once a handover took the job table: nothing finishes, reaps,
    /// starts or answers a client after it in this process.
    handing_over: bool,
    /// Queued jobs a handover passed on that `run_job` has not put in
    /// `active` yet, with their connection: a handover in that time passes
    /// them on again with their id and place.
    resuming: BTreeMap<i64, (handover::Queued, Option<u64>)>,
    /// Remote jobs whose clients show them here and that it does not run
    /// ([`track`]), by id.
    tracked: BTreeMap<i64, Job>,
    /// The client of each row of `tracked`, for `slot cancel`.
    tracked_clients: BTreeMap<i64, track::Client>,
    /// Local target directories jobs built into: repository and last build,
    /// Unix milliseconds. Eviction only ever deletes one of these.
    targets: HashMap<PathBuf, (String, i64)>,
    /// Working directories of the jobs of the log and when a job last ran
    /// in each, Unix ms: eviction keeps the target directories in the tree
    /// of one used in the last hour ([`crate::evict::TREE_KEEP`]).
    ran_in: HashMap<PathBuf, i64>,
    /// Repositories and when a job of each last started here, Unix ms,
    /// warm-ups left out: a merge warms only a repository that built here
    /// in the last [`warm::WITHIN_MS`].
    built: HashMap<String, i64>,
    /// Machine base: the cgroup readings and their averages.
    machine: machine::Monitor,
    /// Machine base: the numbers of the last tick.
    machine_shown: machine::Shown,
    /// Admission by share: the CPUs the running jobs may use together.
    budget: crate::shares::Budget,
    /// Admission by share: the figures of the last look.
    share_view: crate::shares::View,
    /// Admission by share: when it last looked, Unix ms.
    share_last_ms: Option<i64>,
    /// CPU pressure of the host at the last census sample, percent.
    psi_cpu: f64,
}

impl Inner {
    /// Gives the next job number, written to the state directory before a
    /// job uses it: the daemon that starts next gives numbers above it,
    /// whether this one ended or was killed.
    fn give_id(&mut self) -> i64 {
        self.next_id += 1;
        write_last_id(&self.numbers, self.next_id);
        self.next_id
    }
}

/// The file of the state directory with the highest job number given.
const LAST_JOB_ID: &str = "last-job-id";

/// How long the daemon waits before it takes a connection again, after one
/// it had no room for.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);

/// Whether `accept` failed for lack of open files, of memory or of watches
/// of the daemon's user (`ENOSPC`, the limit
/// `fs.epoll.max_user_watches`), which ends when a connection or a job
/// does.
fn no_room(e: &std::io::Error) -> bool {
    use nix::errno::Errno::{EMFILE, ENFILE, ENOBUFS, ENOMEM, ENOSPC};
    let room = [EMFILE, ENFILE, ENOBUFS, ENOMEM, ENOSPC];
    room.iter().any(|no| e.raw_os_error() == Some(*no as i32))
}

/// What the journal says became of the connection of an `accept` that
/// failed with `e` for lack of room ([`no_room`]). `accept` takes a
/// connection from the socket and then registers it with the daemon's
/// poller. Without a free file the first step fails, and the connection
/// waits at the socket until the daemon takes it. Without a free watch the
/// second fails: the connection is taken, and it is closed when the error
/// returns, so its client reads the end of the connection and a `slot`
/// client sends its job again. Without memory either step may have failed.
fn after_no_room(e: &std::io::Error) -> &'static str {
    use nix::errno::Errno::{ENOMEM, ENOSPC};
    match e.raw_os_error() {
        Some(no) if no == ENOSPC as i32 => "the connection is closed",
        Some(no) if no == ENOMEM as i32 => "the connection waits or is closed",
        _ => "the connection waits",
    }
}

/// The longest pause between two looks at the processes a job left.
const LEFT_PAUSE: Duration = Duration::from_millis(50);

/// How long [`end_left`] waits before the daemon's log says that it waits.
const LEFT_SAID: Duration = Duration::from_secs(10);

/// Ends what the job `job` in a sandbox left behind it, and returns when it
/// has ended. Called when the job's own process has ended, or is to end
/// with its group because its sandbox did not start ([`unstarted`]), and is
/// not reaped yet: it leads the process group `group`, and until it is
/// reaped that number names its group and no other.
///
/// `first` is the first process of the sandbox's pid namespace, held by a
/// handle from before the job's command started
/// ([`crate::sandbox::First`]): the handle names that process in whatever
/// session or process group it is. It gets SIGKILL through the handle. The
/// kernel ends every process of a pid namespace before the first process of
/// the namespace has ended. So when the handle says that its process has
/// ended, no process of the sandbox is left.
///
/// Beside it, every other process of the group that has not ended is taken
/// by its open directory in `/proc` ([`procstat::Held`]), the group gets
/// SIGKILL, and the taken processes are waited for too. A handover passes
/// the handle on with its job; a job that came without one ends by its
/// group alone.
///
/// With `asked` the daemon asked the group to end, for a cancel or the
/// run-time limit, and sends both signals itself when its grace is over:
/// then the processes are waited for here and not signalled.
///
/// The wait has no bound. After [`LEFT_SAID`] the daemon's log names the
/// job once.
fn end_left(job: i64, group: i32, first: Option<&First>, asked: &AtomicBool) {
    let left = procstat::group_members(group);
    if !asked.load(Ordering::Relaxed) {
        let _ = killpg(Pid::from_raw(group), Signal::SIGKILL);
        if let Some(first) = first {
            first.kill();
        }
    }
    let begun = Instant::now();
    let mut said = false;
    let mut pause = Duration::from_millis(1);
    loop {
        let first = first.filter(|first| !first.ended());
        if first.is_none() && left.iter().all(procstat::Held::ended) {
            return;
        }
        if !said && begun.elapsed() >= LEFT_SAID {
            said = true;
            eprintln!(
                "slot: job {job}: what it left in its sandbox has not ended after {} s; the \
                 job ends when it has",
                LEFT_SAID.as_secs()
            );
        }
        // The pause is over at once when the first process ends.
        if let Some(first) = first {
            first.ended_within(pause);
        } else {
            std::thread::sleep(pause);
        }
        pause = (pause * 2).min(LEFT_PAUSE);
    }
}

/// Ends the process `child` of the job `job`, whose sandbox did not start:
/// its process group gets SIGKILL, every other process of the group has
/// ended ([`end_left`]), and then the process is reaped. So when the job is
/// finished, no process of that start has a file of the job open: none
/// holds the lock of an order, which is the job's standard input. Returns
/// what the process wrote to its standard error by then, behind a line feed.
fn unstarted(job: i64, mut child: std::process::Child) -> String {
    end_left(job, child.id() as i32, None, &AtomicBool::new(false));
    let _ = child.wait();
    let mut said = Vec::new();
    if let Some(err) = child.stderr.take() {
        let mut err = File::from(OwnedFd::from(err));
        if unblocked(&err) {
            let _ = err.read_to_end(&mut said);
        }
    }
    let said = String::from_utf8_lossy(&said);
    let said = said.trim_end();
    if said.is_empty() {
        String::new()
    } else {
        format!("\n{said}")
    }
}

/// The highest job number written to `path`; 0 without one.
fn read_last_id(path: &Path) -> i64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// Writes `id` as the highest job number given: 20 digits and a line feed
/// in one write at the start of the file, so the file holds the old number
/// or the new one whenever the daemon ends.
fn write_last_id(file: &File, id: i64) {
    use std::os::unix::fs::FileExt as _;
    if let Err(e) = file.write_all_at(format!("{id:020}\n").as_bytes(), 0) {
        eprintln!("slot: {LAST_JOB_ID}: {e}");
    }
}

/// The daemon.
pub struct Server {
    cfg: Config,
    pool: Arc<Pool>,
    inner: Mutex<Inner>,
    events: broadcast::Sender<String>,
    history: Mutex<VecDeque<String>>,
    host: String,
    cores: u32,
    headroom: Mutex<Headroom>,
    /// True while an upgrade holds admission: no job is admitted.
    upgrading: watch::Sender<bool>,
    /// A pending upgrade and its admission hold.
    upgrade: Mutex<upgrade::Plan>,
    sccache: Mutex<SccacheWatch>,
    /// Open client connections.
    conns: Mutex<HashMap<u64, ConnEntry>>,
    /// Held by each accepted connection until its request is read and it is
    /// in `conns`, or it was answered.
    arriving: Arc<()>,
    /// Open connections of tracking clients ([`track`]), for a handover.
    /// Locked after `inner` when both are held.
    tracking: Mutex<HashMap<u64, track::TrackConn>>,
    next_conn: AtomicU64,
    /// Tells every output pump to stop between two reads.
    pause_pumps: Arc<AtomicBool>,
    /// What a handover passed to this process, until `run` takes it.
    inherited: Mutex<Option<handover::Inherited>>,
    /// Lost jobserver tokens written back since start.
    restored: AtomicU64,
    /// Passes of the token watch since start.
    watch_passes: AtomicU64,
    /// Surplus jobserver tokens taken out since start.
    removed: AtomicU64,
    /// Tokens that neither a job nor a live holder of the FIFO accounts
    /// for, as the token watch saw them last, and since when (Unix
    /// milliseconds; 0 while there are none).
    unaccounted: AtomicU64,
    unaccounted_since: AtomicI64,
    /// Remote nodes of the host configuration.
    remotes: nodes::Remotes,
    /// What eviction of target directories did last.
    evict: Mutex<crate::evict::Report>,
    /// Target directories being deleted now: their jobs wait.
    evicting: Mutex<HashSet<PathBuf>>,
    /// Woken by a job held for disk, so eviction looks at once
    /// ([`Server::evict_watch`]).
    evict_wake: tokio::sync::Notify,
    /// Woken by `slot evict-below`, so eviction looks at once at the new
    /// mark.
    evict_set: tokio::sync::Notify,
    /// The eviction mark set with `slot evict-below`, GB, as saved in
    /// `limits.json`; `None` = `--evict-below`.
    evict_below: Mutex<Option<f64>>,
    /// The idle keep set with `slot evict-below --idle`, seconds, as saved
    /// in `limits.json`; `None` = [`crate::evict::Settings::min_idle`] of
    /// the config.
    evict_idle: Mutex<Option<u64>>,
    /// The disk floors set with `slot min-free-disk`, as saved in
    /// `limits.json`; unset ones are the serve options
    /// ([`Server::admission_limits`]).
    disk_floors: Mutex<crate::min_free_disk::Set>,
    /// Target directories whose removal failed, with the time (Unix
    /// milliseconds): eviction leaves them out for
    /// [`crate::evict::FAILED_KEEP`], so a pass plans the next ones.
    evict_failed: Mutex<HashMap<PathBuf, i64>>,
    /// The daemon's cgroup v2 path, from `/proc/self/cgroup`.
    own_cgroup: Option<String>,
    /// The daemon's user id, which names its login sessions' cgroups.
    uid: u32,
    /// Held while a `CPUQuota` is set, so two settings never cross.
    quota_lock: tokio::sync::Mutex<()>,
    /// The priority rules and the promotion delay set at run time, as
    /// saved in `priority.json`.
    priority: Mutex<priority::Table>,
    /// The run-time limit and the most a job may name, as saved in
    /// `limits.json`.
    run_limit: Mutex<run_limit::Limits>,
    /// Build processes one job may run at once (`slot job-parallel`), as
    /// saved in `limits.json`; `None` = no limit, jobs get the pool's
    /// jobserver.
    job_parallel: Mutex<Option<usize>>,
    /// The mark and the floor of the CPU limit (`slot cpu-limit`), as saved
    /// in `limits.json`.
    cpu_limit: Mutex<cpu_limit::Limits>,
    /// How queued jobs are admitted, with the bounds and the pressure mark
    /// of admission by share (`slot admission`), as saved in `limits.json`.
    shares: Mutex<crate::shares::Settings>,
    /// When this process started, Unix ms.
    born_ms: i64,
    /// Set once the daemon drains (`systemctl --user stop` or `restart`): its
    /// socket is gone and its own node row says `Draining`.
    draining: AtomicBool,
    /// Repositories with a warm-up queued or running in this process,
    /// from the word of the merge to the job's end.
    warming: Mutex<HashSet<String>>,
    /// The order service ([`crate::orders`]); `None` without its settings
    /// file.
    orders: Option<Arc<orders::Orders>>,
}

/// Root of the cgroup v2 hierarchy.
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// The headroom in force, whether its CPU quota is applied, and call mode.
#[derive(Debug, Clone, Default)]
struct Headroom {
    percent: u8,
    quota: Option<u32>,
    note: String,
    /// What the headroom is a share of.
    base: HeadroomBase,
    /// Machine base: the quota last set, CPUs, and when.
    machine_applied: Option<(f64, Instant)>,
    /// Headroom during a call; 0 = call mode off.
    call_percent: u8,
    /// `call_percent` as saved through the API; `None` = the daemon default.
    call_saved: Option<u8>,
    /// The headroom last saved, which a restart starts from.
    saved_percent: u8,
    call: call::Tracker,
    call_note: String,
}

/// Slots a job takes. The client's `--tokens` replaces the toolchain's
/// count and is capped at `limit`, the tokens in circulation, so the job
/// can always start; the toolchain's count is capped at the pool `size`
/// (the jobserver caps a request at the limit when it queues).
fn job_tokens(toolchain: usize, requested: Option<u32>, size: usize, limit: usize) -> usize {
    match requested {
        Some(n) => (n as usize).clamp(1, limit.max(1)),
        None => toolchain.clamp(1, size),
    }
}

impl Headroom {
    /// Records the outcome of setting `quota`.
    fn record_quota(&mut self, quota: Option<u32>, applied: Result<(), String>) {
        match applied {
            Ok(()) => {
                self.quota = quota;
                self.note = String::new();
            }
            Err(e) => {
                self.quota = None;
                self.note = e;
            }
        }
    }
}

/// Milliseconds since the epoch.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

impl Server {
    /// Creates the state directory, the jobserver and loads history.
    pub fn new(cfg: Config) -> Result<Arc<Self>> {
        Self::with_inherited(cfg, None)
    }

    /// Like [`Server::new`], taking over what a handover passed on
    /// ([`handover::take_inherited`]): the jobserver FIFO is adopted, not
    /// recreated, and `run` resumes the jobs.
    pub fn with_inherited(
        cfg: Config,
        mut inherited: Option<handover::Inherited>,
    ) -> Result<Arc<Self>> {
        std::fs::create_dir_all(&cfg.state_dir)
            .with_context(|| format!("create {}", cfg.state_dir.display()))?;
        std::fs::set_permissions(&cfg.state_dir, std::fs::Permissions::from_mode(0o700))?;
        let fifo = cfg.state_dir.join("jobserver.fifo");
        let saved = limits::load(&cfg.state_dir);
        let priority_table = priority::load(&cfg.state_dir);
        let adopted = inherited.as_mut().and_then(|h| {
            if h.state.pool.size != cfg.tokens {
                eprintln!(
                    "slot: handover pool has {} tokens, this daemon {}: not adopting it",
                    h.state.pool.size, cfg.tokens
                );
                return None;
            }
            let held = h.take(Some(h.state.fifo));
            match Pool::adopt(&fifo, h.state.pool, held) {
                Ok(p) => Some(p),
                Err(e) => {
                    eprintln!("slot: handover: {e:#}");
                    None
                }
            }
        });
        // Ended rows of remote jobs this daemon showed: the job log holds none.
        let mut shown_ended = Vec::new();
        let pool = if let Some(p) = adopted {
            p
        } else {
            if let Some(mut h) = inherited.take() {
                shown_ended =
                    track::not_followed_all(&mut h.state, "this process did not take the handover");
                handover::abandon(h);
            }
            Pool::new(&fifo, cfg.tokens)?
        };
        pool.set_limit(limits::effective_tokens(cfg.tokens, saved.headroom_percent));
        let log_path = cfg.state_dir.join("jobs.jsonl");
        let mut done = VecDeque::new();
        let mut next_id = 0;
        let mut memory = admission::History::default();
        let mut resets = VecDeque::new();
        let mut targets = HashMap::new();
        let mut ran_in = HashMap::new();
        let mut built = HashMap::new();
        let mut tally = Tally::default();
        let started = (cfg.clock)();
        if let Ok(f) = File::open(&log_path) {
            for line in BufReader::new(f).lines().map_while(Result::ok) {
                if let Ok(job) = serde_json::from_str::<Job>(&line) {
                    next_id = next_id.max(job.id);
                    memory.record(&job);
                    record_target(&mut targets, &job, &cfg.cache_root);
                    record_ran(&mut ran_in, &job);
                    warm::record_built(&mut built, &job);
                    tally.record(&job, started);
                    done.push_back(Done { job, out: None });
                    if done.len() > cfg.keep_jobs {
                        done.pop_front();
                    }
                } else if let Ok(a) = serde_json::from_str::<crate::phases::Amended>(&line)
                    && let Some(d) = done.iter_mut().rev().find(|d| d.job.id == a.amend)
                {
                    a.apply(&mut d.job);
                } else if let Ok(l) = serde_json::from_str::<crate::history_reset::Line>(&line) {
                    // In its place: the samples before it stay dropped,
                    // the runs after it count.
                    let r = l.history_reset;
                    memory.reset_peaks(&r.repo, r.argv.as_deref());
                    resets.push_back(r);
                    if resets.len() > crate::history_reset::KEEP {
                        resets.pop_front();
                    }
                }
            }
        }
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .with_context(|| format!("open {}", log_path.display()))?;
        let census_path = cfg.state_dir.join("census.jsonl");
        let census_log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&census_path)
            .with_context(|| format!("open {}", census_path.display()))?;
        let (events, _) = broadcast::channel(1024);
        let host = nix::unistd::gethostname()
            .ok()
            .and_then(|h| h.into_string().ok())
            .unwrap_or_default();
        if let Some(h) = &mut inherited {
            shown_ended.append(&mut h.state.tracked_done);
        }
        track::put_ended(&mut done, shown_ended, cfg.keep_jobs);
        let mut history = VecDeque::new();
        if let Some(h) = &mut inherited {
            next_id = next_id.max(h.state.next_id);
            history = std::mem::take(&mut h.state.history);
            history.drain(..history.len().saturating_sub(HISTORY_TICKS));
            for d in done.iter_mut().rev().take(DONE_OUTPUT_KEEP) {
                if let Some(tail) = h.state.done_output.remove(&d.job.id) {
                    let ring = Arc::new(Ring::from_tail(OUTPUT_KEEP, tail));
                    ring.close();
                    d.out = Some(ring);
                }
            }
            h.state.done_output.clear();
        }
        // The order service, when a settings file names it: the rows of its
        // ids keep the job number of each check.
        let orders = orders::Orders::load(&cfg);
        next_id = next_id.max(orders.as_ref().map_or(0, |o| o.highest_job()));
        // Above every number a daemon gave before: the job log has only the
        // jobs that ended.
        let numbers_path = cfg.state_dir.join(LAST_JOB_ID);
        next_id = next_id.max(read_last_id(&numbers_path));
        let numbers = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&numbers_path)
            .with_context(|| format!("open {}", numbers_path.display()))?;
        write_last_id(&numbers, next_id);
        let cores = cfg
            .host_cpus
            .unwrap_or_else(|| procstat::host_cpus() as u32);
        let pool_size = cfg.tokens;
        let call_headroom = cfg.call_headroom;
        let sccache_watch = cfg.sccache_watch;
        let upgrade_hold = cfg.upgrade_hold;
        let evict_settings = cfg.evict;
        let remotes = nodes::Remotes::load(cfg.cluster_file.as_deref(), &host)
            .with_log(&cfg.state_dir.join("node-jobs.jsonl"));
        let server = Arc::new(Self {
            cfg,
            pool,
            inner: Mutex::new(Inner {
                next_id,
                numbers,
                active: BTreeMap::new(),
                done,
                tally,
                log,
                tag_cache: HashMap::new(),
                sys_prev: (0, 0),
                sys_cpu: 0.0,
                job_cores: 0.0,
                metrics: metrics::Metrics::default(),
                census: census::Census::default(),
                window: census::Window::default(),
                census_log,
                titles: HashMap::new(),
                title_pending: HashSet::new(),
                last_census: HostCensus::default(),
                host_busy: cpu_limit::RecentParts::default(),
                starts: crate::width::Starts::default(),
                cpu_bound_ms: 0,
                controller: policy::Controller::new(policy::Settings::new(
                    cores as usize,
                    pool_size,
                )),
                memory,
                resets,
                handing_over: false,
                resuming: BTreeMap::new(),
                tracked: BTreeMap::new(),
                tracked_clients: BTreeMap::new(),
                targets,
                ran_in,
                built,
                machine: machine::Monitor::default(),
                machine_shown: machine::Shown::default(),
                budget: crate::shares::Budget::new(cores, f64::from(cores)),
                share_view: crate::shares::View::default(),
                share_last_ms: None,
                psi_cpu: 0.0,
            }),
            events,
            history: Mutex::new(history),
            host,
            cores,
            headroom: Mutex::new(Headroom {
                percent: saved.headroom_percent,
                saved_percent: saved.headroom_percent,
                call_percent: saved
                    .call_headroom_percent
                    .unwrap_or(call_headroom)
                    .min(limits::MAX_HEADROOM),
                call_saved: saved.call_headroom_percent,
                base: saved.base,
                ..Headroom::default()
            }),
            upgrading: watch::Sender::new(false),
            upgrade: Mutex::new(upgrade::Plan::new(upgrade_hold)),
            sccache: Mutex::new(SccacheWatch {
                enabled: sccache_watch,
                ..SccacheWatch::default()
            }),
            conns: Mutex::new(HashMap::new()),
            arriving: Arc::new(()),
            tracking: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(1),
            pause_pumps: Arc::new(AtomicBool::new(false)),
            inherited: Mutex::new(inherited),
            restored: AtomicU64::new(0),
            watch_passes: AtomicU64::new(0),
            removed: AtomicU64::new(0),
            unaccounted: AtomicU64::new(0),
            unaccounted_since: AtomicI64::new(0),
            remotes,
            evict: Mutex::new(crate::evict::Report {
                floor: crate::evict::below(saved.evict_below_gb, evict_settings.floor),
                dry_run: evict_settings.dry_run,
                ..crate::evict::Report::default()
            }),
            evicting: Mutex::new(HashSet::new()),
            evict_wake: tokio::sync::Notify::new(),
            evict_set: tokio::sync::Notify::new(),
            evict_below: Mutex::new(saved.evict_below_gb),
            evict_idle: Mutex::new(saved.evict_idle_s),
            disk_floors: Mutex::new(saved.disk_floors()),
            evict_failed: Mutex::new(HashMap::new()),
            own_cgroup: std::fs::read_to_string("/proc/self/cgroup")
                .ok()
                .and_then(|s| machine::own_cgroup(&s)),
            uid: nix::unistd::getuid().as_raw(),
            quota_lock: tokio::sync::Mutex::new(()),
            priority: Mutex::new(priority_table),
            run_limit: Mutex::new(run_limit::Limits {
                run_limit_s: saved.run_limit_s,
                run_limit_max_s: saved.run_limit_max_s,
            }),
            job_parallel: Mutex::new(saved.job_parallel),
            cpu_limit: Mutex::new(cpu_limit::Limits::loaded(
                saved.cpu_busy_max,
                saved.cpu_busy_floor,
                saved.cpu_pressure_max,
            )),
            shares: Mutex::new(saved.shares()),
            born_ms: now_ms(),
            draining: AtomicBool::new(false),
            warming: Mutex::new(HashSet::new()),
            orders,
        });
        server.apply_saved_admission();
        Ok(server)
    }

    /// Stops admitting jobs: queued ones stay queued, new ones queue. Set
    /// when an upgrade is requested, so the running jobs can end and the
    /// daemon re-executes; the queued clients resubmit to the new process.
    pub(crate) fn hold_admission(&self) {
        self.upgrading.send_replace(true);
    }

    /// Admits jobs again after a hold that ran out.
    fn open_admission(&self) {
        self.upgrading.send_replace(false);
    }

    /// The longest predicted time left of the running jobs; `None` when one
    /// has no prediction or has run past it.
    fn predicted_remaining(&self) -> Option<Duration> {
        let g = self.inner.lock().expect("server lock");
        let now = now_ms();
        let mut longest = 0u64;
        for l in g.active.values() {
            if !l.started() {
                continue;
            }
            let expected = g.memory.expected_runtime(&l.job.repo, &l.job.argv)?;
            let elapsed = if l.job.started_ms > 0 {
                (now - l.job.started_ms).max(0) as u64
            } else {
                0
            };
            if elapsed >= expected {
                return None;
            }
            longest = longest.max(expected - elapsed);
        }
        Some(Duration::from_millis(longest))
    }

    /// Carries out an upgrade step; `true` when it is time to re-execute.
    fn upgrade_step(&self, step: upgrade::Step) -> bool {
        match step {
            upgrade::Step::Reexec => return true,
            upgrade::Step::Hold => {
                self.hold_admission();
                eprintln!(
                    "slot: upgrade pending; admitting no new job for up to {}s",
                    self.cfg.upgrade_hold.as_secs()
                );
            }
            upgrade::Step::Release => {
                let running = {
                    let g = self.inner.lock().expect("server lock");
                    g.active.values().filter(|l| l.pid.is_some()).count()
                };
                self.open_admission();
                eprintln!(
                    "slot: upgrade pending; {running} job(s) still running after {}s, admitting jobs \
                     again; holding again once they are expected to end within {}s or none runs",
                    self.cfg.upgrade_hold.as_secs(),
                    self.cfg.upgrade_hold.as_secs()
                );
            }
            upgrade::Step::Wait => {}
        }
        false
    }

    /// Waits until admission is open; false when the client went away first.
    async fn admission_open(&self, gone: watch::Receiver<bool>) -> bool {
        let mut open = self.upgrading.subscribe();
        tokio::select! {
            r = open.wait_for(|held| !held) => r.is_ok(),
            () = client_gone(gone) => false,
        }
    }

    /// Whether no job holds slots or runs a process, and no order waits
    /// for its answer to be saved: the moment to re-execute.
    fn nothing_running(&self) -> bool {
        let g = self.inner.lock().expect("server lock");
        let ending = self.orders.as_ref().is_some_and(|o| o.ending() > 0);
        !ending && g.active.values().all(|l| !l.started())
    }

    /// The jobserver pool.
    pub fn pool(&self) -> &Arc<Pool> {
        &self.pool
    }

    /// Serves until the listener fails.
    pub async fn run(self: Arc<Self>) -> Result<()> {
        let inherited = self.inherited.lock().expect("inherited lock").take();
        let (listener, inherited) = if let Some(mut h) = inherited {
            let fd = h.take(Some(h.state.listener));
            if let Some(Ok(l)) = fd.map(|fd| {
                let l = std::os::unix::net::UnixListener::from(fd);
                l.set_nonblocking(true)?;
                UnixListener::from_std(l)
            }) {
                (l, Some(h))
            } else {
                eprintln!("slot: handover: listening socket not inherited, binding anew");
                (self.bind()?, Some(h))
            }
        } else {
            (self.bind()?, None)
        };
        let mut reload_now = false;
        if let Some(h) = inherited {
            reload_now = h.state.reload;
            self.resume(h);
        }
        tokio::spawn(Arc::clone(&self).sampler());
        if let Some(orders) = &self.orders {
            tokio::spawn(orders::serve(Arc::clone(&self), Arc::clone(orders)));
        }
        if let Some(addr) = self.cfg.http {
            let s = Arc::clone(&self);
            tokio::spawn(async move {
                if let Err(e) = http::serve(s, addr).await {
                    eprintln!("slot: http: {e:#}");
                }
            });
        }
        if let Some(w) = self.cfg.cpu_weight {
            let msg = tokio::task::spawn_blocking(move || apply_cpu_weight(w))
                .await
                .unwrap_or_default();
            eprintln!("slot: {msg}");
        }
        tokio::spawn(Arc::clone(&self).call_watch());
        tokio::spawn(Arc::clone(&self).token_watch());
        tokio::spawn(Arc::clone(&self).priority_watch());
        tokio::spawn(Arc::clone(&self).run_limit_watch());
        tokio::spawn(Arc::clone(&self).node_poll());
        // Always: `slot evict-below` may turn eviction on at run time.
        tokio::spawn(Arc::clone(&self).evict_watch());
        tokio::spawn(Arc::clone(&self).cache_watch());
        if self.cfg.sccache_watch {
            tokio::spawn(Arc::clone(&self).sccache_watch());
            tokio::spawn(Arc::clone(&self).cache_stats_watch());
        }
        let h = self.headroom_percent();
        if h > 0 {
            let v = self.apply_headroom(h, false).await;
            eprintln!(
                "slot: headroom {h}% of the {}: {} of {} tokens, cpu quota {}",
                v.headroom_base.as_str(),
                v.effective_tokens,
                v.tokens,
                v.cpu_quota_percent
                    .map_or_else(|| format!("not applied ({})", v.note), |q| format!("{q}%"))
            );
        }
        eprintln!(
            "slot: socket {}, http {}, {} tokens, fifo {}",
            self.cfg.socket.display(),
            self.cfg
                .http
                .map_or_else(|| "off".to_string(), |a| a.to_string()),
            self.cfg.tokens,
            self.pool.path().display()
        );
        let mut term = signal(SignalKind::terminate())?;
        let mut hup = signal(SignalKind::hangup())?;
        // A SIGHUP that came while this image started, or while the old one
        // handed over, is acted on now.
        reload_now |= handover::take_hup();
        let mut idle_check = tokio::time::interval(Duration::from_millis(500));
        let mut upgrade = false;
        // Whether the last `accept` failed for lack of room.
        let mut full = false;
        loop {
            let reload = tokio::select! {
                r = listener.accept() => {
                    match r {
                        Ok((stream, _)) => {
                            full = false;
                            let s = Arc::clone(&self);
                            let arriving = Arc::clone(&self.arriving);
                            tokio::spawn(async move { s.handle(stream, arriving).await });
                        }
                        // The connection waits at the socket, or it was taken
                        // and is closed (`after_no_room`). The daemon takes
                        // the next one after a pause.
                        Err(e) if no_room(&e) => {
                            if !full {
                                eprintln!("slot: accept: {e}; {}", after_no_room(&e));
                            }
                            full = true;
                            tokio::time::sleep(ACCEPT_PAUSE).await;
                        }
                        Err(e) => return Err(e.into()),
                    }
                    false
                }
                _ = term.recv() => break,
                _ = hup.recv() => true,
                () = std::future::ready(()), if reload_now => true,
                _ = idle_check.tick(), if upgrade => {
                    let idle = self.nothing_running();
                    let remaining = if idle { None } else { self.predicted_remaining() };
                    let step = self
                        .upgrade
                        .lock()
                        .expect("upgrade lock")
                        .step(Instant::now(), idle, remaining);
                    if self.upgrade_step(step) {
                        drop(listener);
                        return Err(self.reexec());
                    }
                    false
                }
            };
            if reload {
                reload_now = false;
                handover::take_hup();
                if self.cfg.handover {
                    match self.hand_over(&listener).await {
                        Ok(never) => match never {},
                        Err(Abort::Fatal(e)) => return Err(e),
                        Err(Abort::Retry(why)) => {
                            eprintln!(
                                "slot: handover not possible ({why}); using the bounded hold"
                            );
                        }
                    }
                }
                upgrade = true;
                eprintln!("slot: upgrade requested; re-executing once no job runs");
                let idle = self.nothing_running();
                let step = self
                    .upgrade
                    .lock()
                    .expect("upgrade lock")
                    .request(Instant::now(), idle);
                if self.upgrade_step(step) {
                    drop(listener);
                    return Err(self.reexec());
                }
            }
        }
        self.drain(listener).await;
        Ok(())
    }

    /// Replaces this process with the binary now installed at our path,
    /// same pid and arguments. Called only while no job runs, so the new
    /// process starts with a full pool and reloads history from the job log.
    /// Queued jobs are dropped with their connections; their clients
    /// resubmit. Returns only on failure.
    fn reexec(&self) -> anyhow::Error {
        let exe = installed_exe();
        let args: Vec<String> = std::env::args().skip(1).collect();
        let _ = std::fs::remove_file(&self.cfg.socket);
        let _ = handover::ignore_hup();
        // Without a handover the rows of remote jobs shown here go: a
        // client whose job started does not register it again.
        let shown: Vec<String> = {
            let g = self.inner.lock().expect("server lock");
            g.tracked.keys().map(ToString::to_string).collect()
        };
        if !shown.is_empty() {
            eprintln!(
                "slot: re-executing without a handover drops {} remote job(s) shown here ({}); \
                 their nodes keep their records",
                shown.len(),
                shown.join(", ")
            );
        }
        eprintln!("slot: idle, re-executing {}", exe.display());
        let err = Command::new(&exe)
            .args(&args)
            .env_remove(handover::ENV)
            .exec();
        anyhow!("re-exec {}: {err}", exe.display())
    }

    fn bind(&self) -> Result<UnixListener> {
        let _ = std::fs::remove_file(&self.cfg.socket);
        let listener = UnixListener::bind(&self.cfg.socket)
            .with_context(|| format!("bind {}", self.cfg.socket.display()))?;
        std::fs::set_permissions(&self.cfg.socket, std::fs::Permissions::from_mode(0o600))?;
        Ok(listener)
    }

    /// Re-executes the installed binary now and hands it every running and
    /// queued job (`docs/design.md` § 15.2). `Retry` when nothing was
    /// changed for good and the bounded hold can take over; `Fatal` when the
    /// job table was already given up and only exiting is left.
    async fn hand_over(
        self: &Arc<Self>,
        listener: &UnixListener,
    ) -> Result<std::convert::Infallible, Abort> {
        let exe = installed_exe();
        let check = exe.clone();
        let ok = tokio::task::spawn_blocking(move || handover::supports(&check))
            .await
            .unwrap_or(false);
        if !ok {
            return Err(Abort::Retry(format!(
                "{} is older than {}.{}.{} or does not run",
                exe.display(),
                handover::SINCE.0,
                handover::SINCE.1,
                handover::SINCE.2
            )));
        }
        // An order whose check ended has its answer saved by this process:
        // the next one would find the row without it.
        if let Some(orders) = self.orders.as_ref().filter(|o| o.ending() > 0) {
            eprintln!("slot: reload: the answer of an order is saved first");
            let saved = tokio::time::timeout(ANSWER_WAIT, orders.answered()).await;
            if saved.is_err() {
                let s = ANSWER_WAIT.as_secs();
                return Err(Abort::Retry(format!(
                    "the answer of an order was not saved within {s} s"
                )));
            }
        }
        let started = Instant::now();
        let was_held = *self.upgrading.borrow();
        self.hold_admission();
        let undo = |why: String| {
            self.pool.resume();
            if !was_held {
                self.open_admission();
            }
            Abort::Retry(why)
        };
        let pool = Arc::clone(&self.pool);
        let paused = tokio::task::spawn_blocking(move || pool.pause(Duration::from_secs(2)))
            .await
            .unwrap_or(false);
        if !paused {
            return Err(undo("the jobserver reader did not stop within 2 s".into()));
        }
        // No connection is accepted while this runs; one accepted before it
        // gets this long to send its request, which `conns` then holds.
        let deadline = Instant::now() + ARRIVING;
        while Arc::strong_count(&self.arriving) > 1 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Jobs granted their slots before admission stopped are starting:
        // wait until each has its process, at most 2 s. A check of an order
        // that ended meanwhile has its answer saved in that time too.
        let deadline = Instant::now() + Duration::from_secs(2);
        let taken = loop {
            let ending = {
                let mut g = self.inner.lock().expect("server lock");
                let ending = self.orders.as_ref().is_some_and(|o| o.ending() > 0);
                let starting = g.active.values().any(|l| l.started() && l.pid.is_none());
                if !ending && !starting {
                    g.handing_over = true;
                    break self.take_table(&mut g);
                }
                ending
            };
            if Instant::now() >= deadline {
                return Err(undo(if ending {
                    "the answer of an order was not saved within 2 s".into()
                } else {
                    "a job that got its slots did not start within 2 s".into()
                }));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        // From here on this process only hands over.
        self.pause_pumps.store(true, Ordering::SeqCst);
        let Table {
            mut running,
            queued,
            pumps,
            mut next_id,
            done_output,
            firsts,
        } = taken;
        let ends = tokio::task::spawn_blocking(move || {
            pumps
                .into_iter()
                .map(|hs| {
                    hs.into_iter()
                        .filter_map(|h| h.join().ok())
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| Abort::Fatal(anyhow!("join output pumps: {e}")))?;
        // The handles of the first processes of the jobs' sandboxes go over
        // with the ends of the jobs' output.
        let mut keep: Vec<OwnedFd> = firsts;
        for ((r, _, ring), ends) in running.iter_mut().zip(ends) {
            r.output = ring.snapshot();
            r.output_octets = ring.octets();
            for (t, fd) in ends {
                let n = fd.as_ref().map(handover::raw);
                if t == "out" {
                    r.stdout = n;
                } else {
                    r.stderr = n;
                }
                keep.extend(fd);
            }
        }
        // The requests that found the table taken: they go over as queued
        // jobs after the ones that had an id.
        let mut late: Vec<(u64, Request)> = Vec::new();
        let conns: Vec<(u64, OwnedFd, Option<u32>, Ctl)> = {
            let mut g = self.conns.lock().expect("conns lock");
            g.iter_mut()
                .filter_map(|(id, c)| {
                    let fd = c.fd.try_clone().ok()?;
                    late.extend(c.asked.take().map(|r| (*id, *r)));
                    Some((*id, fd, c.uid, c.ctl.clone()))
                })
                .collect()
        };
        late.sort_unstable_by_key(|(id, _)| *id);
        let mut state = handover::State {
            version: handover::VERSION,
            listener: handover::raw(listener),
            fifo: handover::raw(self.pool.file()),
            pool: self.pool.state(),
            next_id,
            done_output: done_output
                .into_iter()
                .map(|(id, ring)| (id, ring.snapshot()))
                .collect(),
            ..handover::State::default()
        };
        let mut index: HashMap<u64, usize> = HashMap::new();
        for (id, fd, uid, ctl) in conns {
            let (tx, rx) = oneshot::channel();
            if ctl.send(tx).is_err() {
                continue;
            }
            let Ok(Ok(pending)) = tokio::time::timeout(Duration::from_secs(1), rx).await else {
                continue;
            };
            index.insert(id, state.conns.len());
            state.conns.push(handover::Conn {
                fd: handover::raw(&fd),
                uid,
                pending,
            });
            keep.push(fd);
        }
        for (r, conn, _) in &mut running {
            r.conn = conn.and_then(|c| index.get(&c).copied());
        }
        state.running = running.into_iter().map(|(r, _, _)| r).collect();
        state.queued = queued
            .into_iter()
            .map(|(mut q, conn)| {
                q.conn = conn.and_then(|c| index.get(&c).copied());
                q
            })
            .collect();
        for (conn, req) in late {
            let Some(conn) = index.get(&conn).copied() else {
                // Its client is gone.
                continue;
            };
            next_id += 1;
            state.queued.push(handover::Queued {
                id: next_id,
                enqueued_ms: now_ms(),
                req,
                conn: Some(conn),
                waits: Vec::new(),
            });
        }
        state.next_id = next_id;
        // The remote jobs this daemon shows, with their clients' connections.
        let (tracked, tracked_done, tracked_fds) = self.hand_tracked().await;
        state.tracked = tracked;
        state.tracked_done = tracked_done;
        keep.extend(tracked_fds);
        let fatal = |e: anyhow::Error| Abort::Fatal(e);
        handover::keep_on_exec(listener.as_fd()).map_err(fatal)?;
        handover::keep_on_exec(self.pool.file().as_fd()).map_err(fatal)?;
        for fd in &keep {
            handover::keep_on_exec(fd.as_fd()).map_err(fatal)?;
        }
        handover::ignore_hup().map_err(fatal)?;
        state.reload = handover::take_hup();
        let mut history = self.history.lock().expect("history lock");
        state.history = std::mem::take(&mut *history);
        let path = handover::write(&self.cfg.state_dir, &state).map_err(fatal)?;
        // The ids are named here: a new process that cannot read the state
        // can name none.
        let shown: Vec<String> = state
            .tracked
            .iter()
            .filter(|t| t.job.is_some())
            .map(|t| t.id.to_string())
            .collect();
        eprintln!(
            "slot: handing {} running and {} queued job(s), {} remote job(s) shown here{} and {} \
             connection(s) to {} after {} ms",
            state.running.len(),
            state.queued.len(),
            shown.len(),
            if shown.is_empty() {
                String::new()
            } else {
                format!(" ({})", shown.join(", "))
            },
            state.conns.len(),
            exe.display(),
            started.elapsed().as_millis()
        );
        let args: Vec<String> = std::env::args().skip(1).collect();
        let err = Command::new(&exe)
            .args(&args)
            .env(handover::ENV, &path)
            .exec();
        drop(history);
        Err(Abort::Fatal(anyhow!("re-exec {}: {err}", exe.display())))
    }

    /// Takes the job table for a handover, under the server lock: running
    /// jobs with their pumps, queued jobs with their requests. Tokens that
    /// queued requests gathered go back to the FIFO.
    fn take_table(&self, g: &mut Inner) -> Table {
        let mut t = Table {
            next_id: g.next_id,
            done_output: g
                .done
                .iter()
                .rev()
                .take(DONE_OUTPUT_KEEP)
                .filter_map(|d| Some((d.job.id, Arc::clone(d.out.as_ref()?))))
                .collect(),
            ..Table::default()
        };
        for (id, l) in &mut g.active {
            if let Some(pid) = l.pid {
                t.pumps.push(std::mem::take(&mut l.pumps));
                // The handle of the first process of the job's sandbox goes
                // over as a second descriptor of it: this process keeps its
                // own until it is replaced.
                let first = match l.first.as_deref().map(First::duplicate) {
                    Some(Ok(fd)) => Some(fd),
                    Some(Err(e)) => {
                        eprintln!(
                            "slot: handover: job {id}: no second handle of its sandbox ({e}); \
                             the next process ends the job by its process group"
                        );
                        None
                    }
                    None => None,
                };
                let first_fd = first.as_ref().map(handover::raw);
                t.firsts.extend(first);
                t.running.push((
                    handover::Running {
                        job: l.job.clone(),
                        pid,
                        held: l.held,
                        stdout: None,
                        stderr: None,
                        rewrite: l.rewrite.last().cloned().unwrap_or_default(),
                        rewrite_view: l.rewrite[..l.rewrite.len().saturating_sub(1)].to_vec(),
                        output: Vec::new(),
                        output_octets: 0,
                        exited: l.exited,
                        conn: None,
                        tests_at: l.out.tests_at(),
                        env_target: l.env_target.clone(),
                        first: first_fd,
                    },
                    l.conn,
                    Arc::clone(&l.out),
                ));
            } else {
                if let Some(w) = l.waiter.take() {
                    self.pool.release(w.take());
                }
                if let Some(req) = l.req.clone() {
                    // What held it so far goes with it; the next process
                    // counts on from its own first look.
                    crate::waits::count(&mut l.job, &mut l.holding, now_ms());
                    t.queued.push((
                        handover::Queued {
                            id: *id,
                            enqueued_ms: l.job.enqueued_ms,
                            req,
                            conn: None,
                            waits: l.job.waits.clone(),
                        },
                        l.conn,
                    ));
                }
            }
        }
        // Queued jobs the last handover passed on whose task has not put
        // them in `active` yet.
        t.queued
            .extend(std::mem::take(&mut g.resuming).into_values());
        t.queued.sort_by_key(|(q, _)| q.id);
        t
    }

    /// Takes over what a handover passed on: client connections, running
    /// jobs (their pumps restart, their pid is reaped here), the remote jobs
    /// shown here with their clients' connections ([`track`]) and queued
    /// jobs.
    fn resume(self: &Arc<Self>, mut h: handover::Inherited) {
        let state = std::mem::take(&mut h.state);
        let mut conns: Vec<Option<Attached>> = Vec::new();
        for c in state.conns {
            let a = h.take(Some(c.fd)).and_then(|fd| {
                let dup = fd.try_clone().ok()?;
                let s = std::os::unix::net::UnixStream::from(fd);
                s.set_nonblocking(true).ok()?;
                let s = UnixStream::from_std(s).ok()?;
                let (rd, wr) = s.into_split();
                Some(self.attach(rd, wr, dup, c.uid, c.pending, None))
            });
            conns.push(a);
        }
        let n_running = state.running.len();
        // Before a supervisor starts: the id of an order whose check runs
        // is held until this process saved its result.
        if let Some(orders) = &self.orders {
            let jobs: Vec<i64> = state.running.iter().map(|r| r.job.id).collect();
            orders.adopt(&jobs);
        }
        let snap = Snapshot::scan();
        // Every running job goes into the table before any supervisor starts
        // and before the first client is accepted. A job that ended during
        // the handover is finished as soon as its supervisor runs; with a
        // job still missing from the table, that finish would find no job
        // holding slots and the idle reconcile would fill the FIFO beside
        // the slots the missing jobs hold.
        let mut adopted = Vec::with_capacity(n_running);
        for r in state.running {
            let conn = r.conn.and_then(|i| conns.get_mut(i).and_then(Option::take));
            let out = h.take(r.stdout);
            let err = h.take(r.stderr);
            // The handle of the first process of the job's sandbox, as the
            // process before this one held it.
            let first = h.take(r.first).map(First::adopted);
            let (id, pid) = (r.job.id, r.pid);
            let (tx, gone, keep) = self.adopt_running(r, out, err, first, conn.as_ref(), &snap);
            adopted.push((id, pid, tx, gone, keep, conn));
        }
        for (id, pid, tx, gone, keep, conn) in adopted {
            let s = Arc::clone(self);
            tokio::spawn(async move {
                let _keep = keep;
                let done = s.supervise(id, pid, &tx, gone, false).await;
                drop(tx);
                s.end_conn(conn, done.is_some()).await;
            });
        }
        // After the running jobs: the client of a job handed to a node
        // shows its phase in that job's entry.
        let n_tracked = self.resume_tracked(&mut h, state.tracked);
        // The running jobs are in the table: admission by share counts them
        // (by their whole share, no figure yet) before a queued job is let in.
        self.apply_saved_admission();
        let n_queued = state.queued.len();
        let mut queued = Vec::with_capacity(n_queued);
        {
            // Every queued job with a client is in `resuming` before any
            // task runs and before "took over" is said: a reload that comes
            // before a task put its job in `active` passes the job on again.
            let mut g = self.inner.lock().expect("server lock");
            for q in state.queued {
                let conn = q.conn.and_then(|i| conns.get_mut(i).and_then(Option::take));
                if let Some(a) = &conn {
                    g.resuming.insert(q.id, (q.clone(), Some(a.id)));
                }
                queued.push((q, conn));
            }
        }
        for (q, conn) in queued {
            let s = Arc::clone(self);
            tokio::spawn(async move { s.adopt_queued(q, conn).await });
        }
        // Connections of jobs that had ended: send what was left, then close.
        for a in conns.into_iter().flatten() {
            let Attached { id, writer, tx, .. } = a;
            drop(tx);
            let s = Arc::clone(self);
            tokio::spawn(async move {
                let _ = writer.await;
                s.conns.lock().expect("conns lock").remove(&id);
            });
        }
        eprintln!(
            "slot: took over {n_running} running and {n_queued} queued job(s), {n_tracked} remote \
             job(s) shown here"
        );
    }

    /// Puts a job a handover passed on into the table and restarts its
    /// pumps. `first` is the handle of the first process of its sandbox,
    /// when the handover passed one on. Returns the frame sender, the gone
    /// signal and, for a job whose client is gone, the signal's sender to
    /// keep alive.
    fn adopt_running(
        &self,
        mut r: handover::Running,
        out: Option<OwnedFd>,
        err: Option<OwnedFd>,
        first: Option<First>,
        conn: Option<&Attached>,
        snap: &Snapshot,
    ) -> (
        mpsc::UnboundedSender<Frame>,
        watch::Receiver<bool>,
        Option<Arc<watch::Sender<bool>>>,
    ) {
        let id = r.job.id;
        let (tx, gone, stop, keep) = if let Some(a) = conn {
            (a.tx.clone(), a.gone_rx.clone(), Some(a.stop()), None)
        } else {
            let (tx, _rx) = mpsc::unbounded_channel();
            let (g, rx) = watch::channel(false);
            let g = Arc::new(g);
            // Only the daemon stops it: a warm-up a job of a session
            // preempts. No user may `slot cancel` it.
            let stop = Stop {
                uid: None,
                gone: Arc::clone(&g),
                frames: tx.clone(),
            };
            (tx, rx, Some(stop), Some(g))
        };
        let ring = Arc::new(Ring::from_tail(OUTPUT_KEEP, r.output));
        // What the process before read of the job's output, beyond the
        // end it kept.
        ring.counted(r.output_octets);
        if let Some(at) = r.tests_at {
            ring.mark_tests(at);
        }
        let mut rewrite = std::mem::take(&mut r.rewrite_view);
        rewrite.push(std::mem::take(&mut r.rewrite));
        let pumps = self.start_pumps([out, err], &tx, &ring, &rewrite);
        {
            let mut g = self.inner.lock().expect("server lock");
            let expect = g
                .memory
                .estimate(&r.job.repo, &r.job.argv, &r.job.toolchain);
            let expect_cores = self.expected_cores(&g.memory, &r.job.repo, &r.job.argv);
            let mut tracker = Tracker::default();
            tracker.sample(snap, r.pid, &[], 0.0);
            g.active.insert(
                id,
                Live {
                    // The record carries the share it asked for by share;
                    // by slots it asked for its slots.
                    share: r.job.share.unwrap_or(f64::from(r.job.tokens.max(1))),
                    claimed: true,
                    spillable: false,
                    device_line: false,
                    env_target: r
                        .env_target
                        .or_else(|| crate::evict::pid_env_target(r.pid, Path::new(&r.job.cwd))),
                    job: r.job,
                    pid: Some(r.pid),
                    held: r.held,
                    tracker,
                    out: ring,
                    cores: 0.0,
                    rss: 0,
                    procs: 0,
                    expect,
                    expect_cores,
                    recent: cpu_limit::Recent::default(),
                    cpu_wait: false,
                    cpu_wait_since: None,
                    holding: None,
                    stop,
                    req: None,
                    waiter: None,
                    pumps,
                    rewrite,
                    exited: r.exited,
                    first: first.map(Arc::new),
                    conn: conn.map(|a| a.id),
                    target_wait: false,
                    // The job record carries its limit and its start: the
                    // watch counts on from there.
                    overdue: watch::Sender::new(false),
                },
            );
        }
        self.publish(id);
        (tx, gone, keep)
    }

    async fn adopt_queued(self: Arc<Self>, q: handover::Queued, conn: Option<Attached>) {
        let Some(a) = conn else {
            // Nobody waits for it any more.
            return;
        };
        let stop = a.stop();
        let id = q.id;
        // A test seam: `SLOT_TEST_ADOPT_DELAY_MS` in the daemon's environment
        // holds each task this long before `run_job`, so a test can reload
        // while the jobs are outside `active`.
        if let Some(ms) = std::env::var("SLOT_TEST_ADOPT_DELAY_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        let done = self
            .run_job(
                q.req,
                a.tx.clone(),
                a.gone_rx.clone(),
                Some(stop),
                Some(a.id),
                Some((q.id, q.enqueued_ms, q.waits)),
            )
            .await;
        // A job answered before it reached `active` (a refused request).
        if done.is_some() {
            self.inner.lock().expect("server lock").resuming.remove(&id);
        }
        self.end_conn(Some(a), done.is_some()).await;
    }

    /// Ends a connection after its job: waits for the writer to send the
    /// exit frame and forgets the connection. When a handover took the job,
    /// waits for the re-exec instead.
    async fn end_conn(&self, a: Option<Attached>, done: bool) {
        if !done {
            std::future::pending::<()>().await;
        }
        if let Some(a) = a {
            let id = a.id;
            drop(a.tx);
            let _ = a.writer.await;
            self.conns.lock().expect("conns lock").remove(&id);
        }
    }

    /// Registers a client connection: a reader that notices the client
    /// leave, a writer that sends `pending` and then frames. `asked` is the
    /// request it brought ([`ConnEntry::asked`]).
    fn attach<R>(
        self: &Arc<Self>,
        rd: R,
        wr: OwnedWriteHalf,
        dup: OwnedFd,
        uid: Option<u32>,
        pending: Vec<u8>,
        asked: Option<Box<Request>>,
    ) -> Attached
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        let id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let (gone_tx, gone_rx) = watch::channel(false);
        let gone_tx = Arc::new(gone_tx);
        let reader_gone = Arc::clone(&gone_tx);
        let (tx, rx) = mpsc::unbounded_channel::<Frame>();
        let reader_tx = tx.clone();
        let s = Arc::clone(self);
        tokio::spawn(async move {
            let mut rd = rd;
            let mut sink = [0u8; 256];
            // What the client writes after its request: a `withdraw` line
            // takes its job back while it waits. Longer lines are cut.
            let mut line = Vec::new();
            loop {
                let n = rd.read(&mut sink).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                for &b in &sink[..n] {
                    if b != b'\n' {
                        if line.len() < 64 {
                            line.push(b);
                        }
                        continue;
                    }
                    if line.trim_ascii() == crate::proto::WITHDRAW.as_bytes() {
                        s.withdraw(id, &reader_tx, &reader_gone);
                    }
                    line.clear();
                }
            }
            reader_gone.send_replace(true);
        });
        let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
        let writer = tokio::spawn(client_writer(wr, rx, ctl_rx, pending));
        self.conns.lock().expect("conns lock").insert(
            id,
            ConnEntry {
                fd: dup,
                uid,
                ctl: ctl_tx,
                asked,
            },
        );
        Attached {
            id,
            uid,
            tx,
            gone_tx,
            gone_rx,
            writer,
        }
    }

    /// The client of connection `conn` wrote [`crate::proto::WITHDRAW`]:
    /// its job leaves the queue when it waits and has not claimed its start,
    /// with [`Frame::Withdrawn`] to the client before the job ends as
    /// cancelled. Under the server lock, as a claim is: a job that claimed
    /// its start runs, and the line does nothing.
    fn withdraw(&self, conn: u64, tx: &mpsc::UnboundedSender<Frame>, gone: &watch::Sender<bool>) {
        let mut g = self.inner.lock().expect("server lock");
        if g.handing_over {
            return;
        }
        let Some(l) = g.active.values_mut().find(|l| l.conn == Some(conn)) else {
            return;
        };
        if l.job.state != JobState::Queued || l.started() {
            return;
        }
        l.job.cancel_reason = WITHDRAWN.into();
        let _ = tx.send(Frame::Withdrawn {
            msg: format!("slot: job {} withdrawn before it started", l.job.id),
        });
        gone.send_replace(true);
    }

    /// Starts one pump thread per open pipe.
    fn start_pumps(
        &self,
        fds: [Option<OwnedFd>; 2],
        tx: &mpsc::UnboundedSender<Frame>,
        out: &Arc<Ring>,
        rewrite: &[(String, String)],
    ) -> Vec<std::thread::JoinHandle<PumpEnd>> {
        fds.into_iter()
            .zip(["out", "err"])
            .filter_map(|(fd, t)| fd.map(|fd| (fd, t)))
            .map(|(fd, t)| {
                let tx = tx.clone();
                let out = Arc::clone(out);
                let rewrite = rewrite.to_vec();
                let pause = Arc::clone(&self.pause_pumps);
                std::thread::spawn(move || pump(fd, t, &rewrite, &tx, &out, &pause, polled))
            })
            .collect()
    }

    /// Stops taking jobs and waits for running and queued ones to end, and
    /// for the answer of each order that is carried out to be saved.
    /// Clients that connect meanwhile find no socket and run locally.
    async fn drain(&self, listener: UnixListener) {
        self.draining.store(true, Ordering::SeqCst);
        drop(listener);
        let _ = std::fs::remove_file(&self.cfg.socket);
        let mut last = usize::MAX;
        loop {
            let n = self.inner.lock().expect("server lock").active.len();
            // An order whose check ended has its answer saved first.
            let unanswered = self.orders.as_ref().map_or(0, |o| o.unanswered());
            let n = n.max(unanswered);
            if n == 0 {
                eprintln!("slot: drained, exiting");
                return;
            }
            if n != last {
                eprintln!("slot: draining, {n} job(s) still running or queued");
                last = n;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// The request of connection `conn` has its answer or its job is in the
    /// table: a handover no longer passes it on ([`ConnEntry::asked`]).
    /// Under the server lock, so a handover that takes the table finds the
    /// job in one of the two places.
    fn settled(&self, _held: &Inner, conn: Option<u64>) {
        let mut conns = self.conns.lock().expect("conns lock");
        if let Some(c) = conn.and_then(|id| conns.get_mut(&id)) {
            c.asked = None;
        }
    }

    /// `arriving`: [`Server::arriving`].
    async fn handle(self: Arc<Self>, stream: UnixStream, arriving: Arc<()>) {
        let cred = stream.peer_cred().ok();
        let uid = cred.map(|c| c.uid());
        let Ok(dup) = stream.as_fd().try_clone_to_owned() else {
            return;
        };
        let (rd, mut wr) = stream.into_split();
        let mut rd = TokioBufReader::new(rd);
        let mut line = String::new();
        if rd.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let Ok(req) = serde_json::from_str::<Request>(&line) else {
            return;
        };
        if req.track.is_some() {
            drop(wr);
            drop(arriving);
            return self
                .track(req, rd, dup, cred.and_then(|c| c.pid()), uid)
                .await;
        }
        if let Some(ask) = &req.place {
            let placed = self.remotes.place(ask, now_ms());
            let mut out = Vec::new();
            for f in [Frame::Placed(placed), Frame::Exit { code: 0 }] {
                if let Ok(b) = serde_json::to_vec(&f) {
                    out.extend(b);
                    out.push(b'\n');
                }
            }
            let _ = wr.write_all(&out).await;
            let _ = wr.shutdown().await;
            return;
        }
        let short = match (req.cancel, req.amend, &req.look) {
            (Some(id), _, _) => Some(self.cancel(id, uid).await),
            (None, Some(a), _) => Some(self.amend(a)),
            (None, None, Some(j)) => Some(self.look_on_node(&j.node, j.id).await),
            (None, None, None) if req.warm => Some(self.warm(&req, uid)),
            (None, None, None) => None,
        };
        if let Some((code, msg)) = short {
            let mut out = Vec::new();
            let info = (!msg.is_empty()).then_some(Frame::Info { msg });
            for f in info.into_iter().chain([Frame::Exit { code }]) {
                if let Ok(b) = serde_json::to_vec(&f) {
                    out.extend(b);
                    out.push(b'\n');
                }
            }
            let _ = wr.write_all(&out).await;
            let _ = wr.shutdown().await;
            return;
        }
        let asked = Some(Box::new(req.clone()));
        let a = self.attach(rd, wr, dup, uid, Vec::new(), asked);
        drop(arriving);
        // A test seam: `SLOT_TEST_ARRIVE_DELAY_MS` in the daemon's
        // environment holds a request this long before `run_job`, so a test
        // can reload while its job is in no table.
        if let Some(ms) = std::env::var("SLOT_TEST_ARRIVE_DELAY_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        let stop = a.stop();
        let done = self
            .run_job(
                req,
                a.tx.clone(),
                a.gone_rx.clone(),
                Some(stop),
                Some(a.id),
                None,
            )
            .await;
        self.end_conn(Some(a), done.is_some()).await;
    }

    /// Fetch once (`cargo_fetch.rs`) for a cargo job of workspace `id` that
    /// runs in `cwd`; `Err` with why the job goes back to the client. The
    /// job's environment is not changed.
    async fn fetch_once(
        &self,
        id: &str,
        root: &Path,
        cwd: &Path,
        argv: &[String],
        env: &[String],
        tx: &mpsc::UnboundedSender<Frame>,
    ) -> Result<(), String> {
        use crate::cargo_fetch::{Check, Outcome, cargo_of, ensure, label, locked};
        let ws_root = self.cfg.ws_root.clone();
        let root = root.to_path_buf();
        let id = id.to_string();
        let cwd = cwd.to_path_buf();
        let cargo = cargo_of(argv);
        let locked = locked(argv);
        let what = label(locked);
        let env = env.to_vec();
        let out = tokio::task::spawn_blocking(move || {
            ensure(&Check {
                ws_root: &ws_root,
                root: &root,
                id: &id,
                cwd: &cwd,
                cargo,
                env: &env,
                locked,
                limit: crate::cargo_fetch::LIMIT,
            })
        })
        .await
        .map_err(|e| format!("{what} failed: {e}"))??;
        if let Outcome::Fetched(t) = out {
            let _ = tx.send(Frame::Info {
                msg: format!(
                    "slot: new Cargo.lock on this mirror: {what} took {:.1} s",
                    t.as_secs_f64()
                ),
            });
        }
        Ok(())
    }

    /// Sends a client its last frames unless a handover took the table;
    /// `None` then. Frames sent under the server lock are in the writer's
    /// queue before a handover flushes it.
    fn reply(
        &self,
        conn: Option<u64>,
        tx: &mpsc::UnboundedSender<Frame>,
        code: i32,
        msg: Option<String>,
    ) -> Option<()> {
        let g = self.inner.lock().expect("server lock");
        if g.handing_over {
            return None;
        }
        self.settled(&g, conn);
        if let Some(msg) = msg {
            let _ = tx.send(Frame::Info { msg });
        }
        let _ = tx.send(Frame::Exit { code });
        Some(())
    }

    /// The job's environment before the toolchain adds to it.
    fn base_env(req: &Request) -> Vec<String> {
        if req.workspace.is_none() {
            return req.env.clone();
        }
        // Remote clients send only allowlisted variables; PATH, HOME and
        // the toolchain installs are the server's own. The git state is
        // the client's tree's or none, never the server's own.
        std::env::vars()
            .filter(|(k, _)| k != handover::ENV && !crate::git_state::is_named(k))
            .map(|(k, v)| format!("{k}={v}"))
            .chain(req.env.iter().cloned())
            .collect()
    }

    /// Where the client of job `id`, handed to a node, writes what it
    /// measured ([`crate::phases::FILE_ENV`]).
    fn phases_file(&self, id: i64) -> PathBuf {
        self.cfg.state_dir.join(format!("phases-{id}.json"))
    }

    /// Where `slot __cache-count` leaves the counts of job `id`.
    fn cache_count_file(&self, id: i64) -> PathBuf {
        self.cfg.state_dir.join(format!("cache-{id}.json"))
    }

    /// Adds what a client measured after its remote job ended to the job's
    /// record: in the kept jobs and as an [`crate::phases::Amended`] line of
    /// the job log. Only an ended remote job whose record has no back time
    /// yet takes it. `(exit code, message)`.
    fn amend(&self, a: crate::proto::Amend) -> (i32, String) {
        let job = {
            let mut g = self.inner.lock().expect("server lock");
            let Some(d) = g.done.iter_mut().rev().find(|d| d.job.id == a.id) else {
                return (1, format!("slot: job {} is not among the ended jobs", a.id));
            };
            if !d.job.remote || d.job.back_ms.is_some() {
                return (1, format!("slot: job {} takes no back time", a.id));
            }
            let line = crate::phases::Amended {
                amend: a.id,
                back_ms: a.back_ms,
            };
            line.apply(&mut d.job);
            let job = d.job.clone();
            if let Ok(mut b) = serde_json::to_vec(&line) {
                b.push(b'\n');
                let _ = g.log.write_all(&b);
            }
            job
        };
        self.send(&Event::Job { job });
        (0, String::new())
    }

    /// `slot cancel <id>` from a client with user id `uid`: stops a queued
    /// or running job the same way as its client going away (a running job's
    /// process group gets SIGTERM, then SIGKILL after 5 s). Waits up to 10 s
    /// for the job to end. A remote job a client here shows and this daemon
    /// does not run is stopped by ending that client ([`Self::cancel_tracked`]).
    async fn cancel(&self, id: i64, uid: Option<u32>) -> (i32, String) {
        let stop = {
            let g = self.inner.lock().expect("server lock");
            match g.active.get(&id).map(|l| &l.stop) {
                None => None,
                Some(Some(s)) if uid.is_some() && s.uid == uid => Some(s.clone()),
                Some(_) => return (1, format!("slot: job {id} belongs to another user")),
            }
        };
        let Some(stop) = stop else {
            return self.cancel_tracked(id, uid).await;
        };
        let _ = stop.frames.send(Frame::Info {
            msg: format!("slot: job {id} cancelled by `slot cancel`"),
        });
        stop.gone.send_replace(true);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if !self
                .inner
                .lock()
                .expect("server lock")
                .active
                .contains_key(&id)
            {
                return (0, format!("slot: job {id} cancelled"));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        (1, format!("slot: job {id} still stopping after 10s"))
    }

    /// Where workspace `ws` is mirrored: `<ws-root>/<id>`, or for a
    /// same-path mirror the client's own root, which must lie below a
    /// `--same-path-root`.
    fn tree(&self, ws: &crate::proto::Workspace) -> Result<PathBuf> {
        if !ws.same_path {
            return Ok(self.cfg.ws_root.join(&ws.id));
        }
        let root = Path::new(&ws.client_root);
        if self.below_same_path_root(root) {
            return Ok(root.to_path_buf());
        }
        bail!(
            "same-path mirror `{}` is not below a --same-path-root of this server",
            ws.client_root
        )
    }

    /// Whether `p` is absolute, without `.` or `..`, and below one of the
    /// `--same-path-root` directories.
    fn below_same_path_root(&self, p: &Path) -> bool {
        crate::same_path::plain(p)
            && self
                .cfg
                .same_path_roots
                .iter()
                .any(|r| p.starts_with(r) && p != r)
    }

    /// A same-path job's own target directory (`Workspace::target_dir`),
    /// which must lie below a `--same-path-root`; `None` when it names none.
    fn same_path_target(&self, ws: &crate::proto::Workspace) -> Result<Option<PathBuf>> {
        if !ws.same_path || ws.target_dir.is_empty() {
            return Ok(None);
        }
        let t = Path::new(&ws.target_dir);
        if self.below_same_path_root(t) {
            return Ok(Some(t.to_path_buf()));
        }
        bail!(
            "target directory `{}` is not below a --same-path-root of this server",
            ws.target_dir
        )
    }

    /// Where the job of workspace `ws` builds: `<cache>/target/<id>`, or a
    /// same-path job's own target directory (else `target` in its tree).
    fn job_target(&self, ws: &crate::proto::Workspace) -> PathBuf {
        if ws.same_path {
            if let Ok(Some(t)) = self.same_path_target(ws) {
                return t;
            }
            if let Ok(t) = self.tree(ws) {
                return t.join("target");
            }
        }
        self.cfg.cache_root.join("target").join(&ws.id)
    }

    fn resolve(&self, req: &Request) -> Result<(PathBuf, String, String)> {
        let Some(ws) = &req.workspace else {
            let cwd = PathBuf::from(&req.cwd);
            if !cwd.is_absolute() {
                bail!("cwd must be absolute");
            }
            return Ok((cwd, String::new(), String::new()));
        };
        if ws.id.is_empty() || ws.id.contains(['/', '.']) {
            bail!("bad workspace id");
        }
        let root = self.tree(ws)?;
        self.same_path_target(ws)?;
        let mut cwd = root.clone();
        for c in Path::new(&ws.rel_cwd).components() {
            match c {
                Component::Normal(p) => cwd.push(p),
                Component::ParentDir if cwd != root => {
                    cwd.pop();
                }
                _ => {}
            }
        }
        Ok((
            cwd,
            root.to_string_lossy().into_owned(),
            ws.client_root.clone(),
        ))
    }

    /// Queues, runs and supervises one job. `resume` keeps the id, queue
    /// time and wait history of a job a handover passed on. `None` when a handover took the
    /// job: the client is answered by the next process.
    async fn run_job(
        self: &Arc<Self>,
        req: Request,
        tx: mpsc::UnboundedSender<Frame>,
        gone: watch::Receiver<bool>,
        stop: Option<Stop>,
        conn: Option<u64>,
        resume: Option<(i64, i64, Vec<crate::types::Wait>)>,
    ) -> Option<()> {
        if req.argv.is_empty() {
            return self.reply(conn, &tx, 2, Some("slot: empty command".into()));
        }
        let (cwd, from, to) = match self.resolve(&req) {
            Ok(v) => v,
            Err(e) => return self.reply(conn, &tx, 2, Some(format!("slot: {e}"))),
        };
        // A mistyped subcommand (`slot cancle 12`) would otherwise wait in
        // the queue for slots and fail only when it starts.
        let base = Self::base_env(&req);
        let gated = req.hold_for.is_some();
        let own = gated.then(crate::gate::process_env);
        if !req.argv[0].contains('/')
            && let Err(e) = look_path(&req.argv[0], own.as_ref().unwrap_or(&base))
        {
            return self.reply(conn, &tx, 127, Some(format!("slot: {e}; not queued")));
        }
        // A job that needs a device this host lacks runs only on a node that
        // has it; with none that may, it would fail wherever it ran.
        if let Some(msg) = self.no_place(&req) {
            return self.reply(conn, &tx, 2, Some(msg));
        }
        // The job gets no `CARGO_NET_OFFLINE` after its fetch: a compile
        // cache keys every `CARGO_*` variable, and cargo inside a generic
        // job, which gets no fetch, would then share no entry with it.
        if req.fetch_once
            && let Some(ws) = req.workspace.as_ref()
            && crate::cargo_fetch::applies(&req.argv)
            && let Err(msg) = self
                .fetch_once(&ws.id, &PathBuf::from(&from), &cwd, &req.argv, &base, &tx)
                .await
        {
            let g = self.inner.lock().expect("server lock");
            if g.handing_over {
                return None;
            }
            self.settled(&g, conn);
            let _ = tx.send(Frame::Fallback { msg });
            return Some(());
        }
        // A gated job is shown, counted and sized by the command its client
        // runs in a sandbox; the daemon starts only `req.argv`, the hold.
        let shown = req
            .hold_for
            .clone()
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| req.argv.clone());
        let tc = toolchain::for_argv(&shown, self.cfg.go_tokens);
        let limit = self.pool.limit();
        let tokens = job_tokens(tc.tokens(), req.tokens, self.pool.size(), limit);
        // By share a job asks for at most the budget as it is now: a share
        // over it would never fit the free share.
        let share_cap = self.share_ask_cap();
        if self.shares_on() {
            if let Some(n) = req.tokens.filter(|&n| f64::from(n) > share_cap) {
                let _ = tx.send(Frame::Info {
                    msg: format!(
                        "slot: --tokens {n} capped at a share of {share_cap:.1} CPUs, the budget"
                    ),
                });
            }
        } else if let Some(n) = req.tokens.filter(|&n| n as usize > limit) {
            let _ = tx.send(Frame::Info {
                msg: format!("slot: --tokens {n} capped at {limit}, the slots in circulation"),
            });
        }
        // Said once: a job a handover queues again was told by the old image.
        if resume.is_none() {
            let limits = *self.run_limit.lock().expect("run limit lock");
            let max = limits.max_s();
            if let Some(asked) = req.timeout_s.filter(|&t| t > max) {
                let _ = tx.send(Frame::Info {
                    msg: run_limit::capped_message(asked, max),
                });
            }
            // The limit as of now; the job's own is fixed when it starts.
            let limit = run_limit::job_limit(req.timeout_s, limits.run_limit_s, max);
            if let Some(msg) = run_limit::wrapped_message(limit, &shown, max) {
                let _ = tx.send(Frame::Info { msg });
            }
        }
        let target_dir = (tc.name() == "rust" && req.workspace.is_none())
            .then(|| crate::evict::target_dir(&shown, &req.env, &cwd))
            .flatten();
        // What the job's environment says about the compile cache. The
        // toolchain adds none of these variables, so `base` has them as the
        // job gets them.
        let cache_env = (tc.name() == "rust").then(|| crate::sccache::cache_env(&base));
        let mut warnings = cache_env
            .as_ref()
            .map(crate::sccache::cache_warnings)
            .unwrap_or_default();
        let project = crate::project::cached(&cwd).unwrap_or_default();
        let local_reason = self.local_reason_of(&req);
        let out = Arc::new(Ring::new(OUTPUT_KEEP));
        let (id, share) = {
            let mut g = self.inner.lock().expect("server lock");
            // A handover that took the table took this job from `resuming`,
            // or takes its request from its connection: the next process
            // runs it. Queued here it would end with this image.
            if g.handing_over {
                return None;
            }
            self.settled(&g, conn);
            let (id, enqueued_ms, waits) = if let Some(r) = resume {
                g.resuming.remove(&r.0);
                r
            } else {
                (g.give_id(), now_ms(), Vec::new())
            };
            let expect = g.memory.estimate(&req.repo, &shown, tc.name());
            let expect_cores = self.expected_cores(&g.memory, &req.repo, &shown);
            let (priority, promoted) =
                self.level_of(&req.repo, req.priority, enqueued_ms, req.warm);
            let predicted_ms = g.memory.expected_runtime(&req.repo, &shown);
            // A client that names slots asks for that share: one of 0.21.0
            // and older knows no other way to ask.
            let share = crate::shares::share_for(
                req.tokens,
                g.memory.predicted_share(&req.repo, &shown, now_ms()),
                share_cap,
            );
            let job = Job {
                id,
                argv: shown.clone(),
                cwd: cwd.to_string_lossy().into_owned(),
                repo: req.repo.clone(),
                checkout: req.checkout.clone(),
                project: project.clone(),
                session: req.session.clone(),
                client: req.client.clone(),
                toolchain: tc.name().to_string(),
                remote: req.workspace.is_some(),
                tokens: tokens as u32,
                state: JobState::Queued,
                enqueued_ms,
                started_ms: 0,
                ended_ms: 0,
                exit: 0,
                cpu_s: 0.0,
                compile_server_cpu_s: 0.0,
                peak_rss: 0,
                wait_reason: String::new(),
                waits,
                local_reason,
                placement: String::new(),
                target_dir: target_dir
                    .as_ref()
                    .map(|t| t.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                priority,
                promoted,
                cache_env,
                warnings: warnings.clone(),
                view: None,
                cache: None,
                limit_s: None,
                timed_out: false,
                predicted_ms,
                collected: 0,
                ahead: false,
                queue_class: None,
                repo_cpus: None,
                repo_fair_cpus: None,
                share: self.shares_on().then_some(round2(share)),
                share_used: None,
                lent_s: 0.0,
                admission: crate::shares::Mode::Slots,
                node: LOCAL_NODE.to_string(),
                from_node: false,
                sync_ms: req.workspace.as_ref().and(req.sync_ms),
                sync_bytes: req.workspace.as_ref().and(req.sync_bytes),
                extra_trees: of_workspace(&req, &req.extra_trees),
                root_paths: of_workspace(&req, &req.root_paths),
                root_from: of_workspace(&req, &req.root_from),
                back_ms: None,
                compile_ms: None,
                test_ms: None,
                node_target_dir: None,
                seeded_from: None,
                width: None,
                warm: req.warm,
                cancel_reason: String::new(),
                sync_ignored: None,
                needs: req.needs.clone(),
                phase: String::new(),
                read_bytes: None,
                direct: false,
            };
            g.active.insert(
                id,
                Live {
                    job,
                    pid: None,
                    held: 0,
                    tracker: Tracker::default(),
                    out: Arc::clone(&out),
                    cores: 0.0,
                    rss: 0,
                    procs: 0,
                    expect,
                    expect_cores,
                    recent: cpu_limit::Recent::default(),
                    cpu_wait: false,
                    cpu_wait_since: None,
                    holding: None,
                    stop,
                    req: Some(req.clone()),
                    waiter: None,
                    pumps: Vec::new(),
                    rewrite: vec![(from.clone(), to.clone())],
                    exited: None,
                    first: None,
                    conn,
                    target_wait: false,
                    overdue: watch::Sender::new(false),
                    share,
                    claimed: false,
                    spillable: false,
                    device_line: false,
                    // A job that arrived with a workspace builds where the
                    // daemon says, whatever its client's environment names.
                    env_target: match &req.workspace {
                        Some(ws) => Some(self.job_target(ws)),
                        None => crate::evict::env_target(&req.env, &cwd),
                    },
                },
            );
            (id, share)
        };
        if crate::project::cached(&cwd).is_none() {
            // git runs off the request path: a job is queued without waiting for it.
            let s = Arc::clone(self);
            let dir = cwd.clone();
            std::thread::spawn(move || {
                let p = crate::project::resolve(&dir);
                if let Some(l) = s.inner.lock().expect("server lock").active.get_mut(&id) {
                    l.job.project = p;
                }
            });
        }
        self.publish(id);
        let cancelled = End {
            state: JobState::Cancelled,
            code: -1,
            cpu: None,
            client_code: 130,
            msg: None,
            note_wait: false,
        };
        if let Some(ws) = &req.workspace {
            // What the job's target directory holds before it is seeded.
            let target = self.job_target(ws);
            let held = crate::phases::has_entries(&target);
            // A seed copy may take minutes: a client that goes away
            // meanwhile ends its job at once, and the copy, into a
            // directory of its own that it renames when done, runs on.
            let seeded = tokio::select! {
                s = self.prepare_cache(&ws.id, &req.repo, &target, &tx) => s,
                () = client_gone(gone.clone()) => return self.finish(id, &tx, cancelled).ok(),
            };
            if tc.name() == "rust"
                && let Some(l) = self.inner.lock().expect("server lock").active.get_mut(&id)
            {
                l.job.node_target_dir = Some(target.to_string_lossy().into_owned());
                l.job.seeded_from = Some(crate::phases::seeded_from(seeded, held));
            }
        }

        let ahead = self.pool.waiting_before(self.queued_level(id));
        if let Some(room) = self.pool.shares() {
            if ahead > 0 || room.free < share || room.running >= room.max {
                let _ = tx.send(Frame::Info {
                    msg: format!(
                        "slot: job {id} queued for a share of {share:.1} CPUs: {:.1} free, \
                         {ahead} request(s) ahead",
                        room.free.max(0.0)
                    ),
                });
            }
        } else {
            let free = self.pool.free();
            if ahead > 0 || free < tokens {
                let _ = tx.send(Frame::Info {
                    msg: format!(
                        "slot: job {id} queued for {tokens} slot(s): {free} free, {ahead} request(s) ahead"
                    ),
                });
            }
        }
        let mut disks = vec![cwd.clone()];
        if let Some(t) = toolchain::get(&req.env, "CARGO_TARGET_DIR").filter(|t| !t.is_empty()) {
            disks.push(cwd.join(t));
        }
        if let Some(t) = &target_dir
            && !self.target_free(t, &tx, gone.clone()).await
        {
            return self.finish(id, &tx, cancelled).ok();
        }
        // Whether the job compiles into a cargo target directory, which
        // another job may be compiling into.
        let shares_target = target_dir.is_some() && crate::cargo_lock::compiles(&shown);
        let mut told_target = false;
        // Whether the job may go to a remote node of the cluster file.
        let mut may_spill = self.spill_eligible(id, &req);
        let mut told_device = false;
        let held = loop {
            if may_spill && let Some(t) = self.spill_pick(id, &req.needs) {
                match self
                    .run_spilled(id, &req, &cwd, t, &tx, gone.clone(), &out)
                    .await?
                {
                    Ran::Requeue => {
                        may_spill = false;
                        continue;
                    }
                    Ran::Finished => return Some(()),
                }
            }
            if !req.needs.is_empty() {
                match self
                    .device_ready(
                        id,
                        &req.needs,
                        may_spill,
                        &tx,
                        gone.clone(),
                        &mut told_device,
                    )
                    .await
                {
                    DeviceReady::Here => {}
                    DeviceReady::Node(t) => match self
                        .run_spilled(id, &req, &cwd, t, &tx, gone.clone(), &out)
                        .await?
                    {
                        Ran::Requeue => {
                            may_spill = false;
                            continue;
                        }
                        Ran::Finished => return Some(()),
                    },
                    DeviceReady::Gone => return self.finish(id, &tx, cancelled).ok(),
                    DeviceReady::Nowhere(msg) => {
                        let end = End {
                            state: JobState::Failed,
                            code: 2,
                            cpu: None,
                            client_code: 2,
                            msg: Some(msg),
                            note_wait: false,
                        };
                        return self.finish(id, &tx, end).ok();
                    }
                }
            }
            if !self.admission_open(gone.clone()).await {
                return self.finish(id, &tx, cancelled).ok();
            }
            if !self.resources_ready(id, &disks, &tx, gone.clone()).await {
                return self.finish(id, &tx, cancelled).ok();
            }
            if shares_target
                && !self
                    .target_ready(id, &tx, gone.clone(), &mut told_target)
                    .await
            {
                return self.finish(id, &tx, cancelled).ok();
            }
            // Queued under the server lock, so a re-rank sees the waiter.
            // The job's id is its arrival: after a wait outside the queue
            // it stands where its age puts it. Its place inside its level
            // comes from its predicted run time and its wait.
            let mut waiter = {
                let mut g = self.inner.lock().expect("server lock");
                let (level, place) = g
                    .active
                    .get(&id)
                    .map_or((Priority::Normal, jobserver::Place::default()), |l| {
                        (l.job.priority, self.place_of(&l.job))
                    });
                // What it asks for by share; by slots the pool reads only
                // `tokens`.
                let ask = jobserver::Ask {
                    share,
                    brief: predicted_short(g.active.get(&id).and_then(|l| l.job.predicted_ms)),
                };
                let w = self.pool.acquire_share(
                    tokens,
                    level,
                    u64::try_from(id).unwrap_or(0),
                    place,
                    ask,
                );
                if let Some(l) = g.active.get_mut(&id) {
                    l.waiter = Some(w.handle());
                    l.target_wait = false;
                }
                w
            };
            // While it waits for slots it keeps looking at its target
            // directory: once another job compiles there, or one that is
            // served before it queues for the directory, it leaves the
            // queue, so it gathers no slot it could not use.
            // A job of a session that still waits for its slots a moment
            // after it queued cancels the running warm-ups.
            let preempt_at = tokio::time::Instant::now() + warm::PREEMPT_AFTER;
            let mut preempted = req.warm;
            // The client hears nothing more until the job starts: it is told
            // its place now and then, so a long wait does not look hung.
            let queued_at = tokio::time::Instant::now();
            let mut note_gap = self.cfg.queue_note;
            let mut note_at = queued_at + note_gap;
            let in_use = loop {
                tokio::select! {
                    () = waiter.ready() => break false,
                    () = tokio::time::sleep_until(note_at), if !note_gap.is_zero() => {
                        if let Some(msg) = self.queue_note(id, &waiter, queued_at.elapsed()) {
                            let _ = tx.send(Frame::Info { msg });
                        }
                        note_gap = (note_gap * 2).min(QUEUE_NOTE_MAX.max(self.cfg.queue_note));
                        note_at += note_gap;
                    }
                    () = client_gone(gone.clone()) => {
                        if self.pool.cancel(&waiter) {
                            self.pool.release(waiter.take_held());
                        }
                        return self.finish(id, &tx, cancelled).ok();
                    }
                    () = tokio::time::sleep_until(preempt_at), if !preempted => {
                        preempted = true;
                        self.preempt_warm(id);
                    }
                    () = tokio::time::sleep(self.cfg.target_poll), if shares_target => {
                        if self.target_wait(id, false).is_some() {
                            break true;
                        }
                    }
                    // A node has room for it: it leaves the queue and goes.
                    () = tokio::time::sleep(spill::TICK), if may_spill => {
                        if self.spill_due(id) && self.remotes.has_room(now_ms(), &req.needs) {
                            break true;
                        }
                    }
                }
            };
            if in_use {
                if self.pool.cancel(&waiter) {
                    self.pool.release(waiter.take_held());
                }
                self.left_queue(id);
                continue;
            }
            // Memory may have gone while the job waited for slots: give
            // them back and wait for memory first. The same for its target
            // directory.
            if self.short_of(id, &disks).is_some() || self.target_wait(id, false).is_some() {
                self.pool.release(waiter.take_held());
                self.left_queue(id);
                continue;
            }
            // Claim the slots under the server lock: an upgrade requested
            // meanwhile (hold or handover) sends them back and the job waits
            // with the others; a handover sees the claim and waits for the
            // process. Under the same lock a job sees the claim of another
            // job of its target directory, and one served before it that
            // has its slots and no claim yet: of two that got slots at the
            // same moment the first in the queue starts and the other waits.
            // The CPU limit is weighed under that lock too: of the jobs
            // held for the host's CPUs only as many claim as the figure
            // admits, each counting the ones that claimed before it.
            let cpu_limits = self.cpu_limits();
            let claimed = {
                let mut g = self.inner.lock().expect("server lock");
                let settle = self.cfg.target_settle.as_millis() as i64;
                let taken = target_use(&g.active, id, now_ms(), settle)
                    .is_some_and(|u| u.starting.is_some() || u.ahead.is_some());
                let cpu = self.cpu_verdict(&g, cpu_limits, id, now_ms());
                let cpu_held = matches!(cpu, cpu_limit::Verdict::Held(_));
                // Of two jobs that need the last unit of a device, the one
                // served first takes it: the other sees it in the line, or
                // holding the unit once it claimed under this lock.
                let device_held = !req.needs.is_empty()
                    && device_wait(&g.active, &self.cfg.devices, id, &req.needs).is_some();
                // A client that went away, or took its job back
                // ([`Self::withdraw`]), under this lock: the job never
                // starts.
                let left = *gone.borrow();
                if *self.upgrading.borrow()
                    || g.handing_over
                    || taken
                    || cpu_held
                    || device_held
                    || left
                {
                    if let Some(l) = g.active.get_mut(&id) {
                        l.waiter = None;
                    }
                    None
                } else {
                    let n = waiter.take_held();
                    let ahead = waiter.ahead();
                    if cpu == cpu_limit::Verdict::Overdue {
                        g.cpu_bound_ms = now_ms();
                    }
                    g.active.get_mut(&id).map(|l| {
                        l.held = n;
                        l.claimed = true;
                        // Only admission by share grants a request no
                        // token; by slots every request takes one or more.
                        if n == 0 {
                            l.job.admission = crate::shares::Mode::Shares;
                        }
                        // By share the job waited in the queue with a
                        // reason; by slots it has none here.
                        crate::waits::clear(&mut l.job, &mut l.holding, now_ms());
                        if l.spillable && l.job.local_reason.is_empty() {
                            l.job.local_reason = spill::HERE_FIRST.into();
                        }
                        l.waiter = None;
                        l.cpu_wait = false;
                        l.job.collected = 0;
                        l.job.ahead |= ahead;
                        l.job.queue_class = None;
                        (n, cpu)
                    })
                }
            };
            match claimed {
                Some((n, cpu)) => {
                    match cpu {
                        cpu_limit::Verdict::Overdue => self.cpu_hold_ran_out(id, &tx),
                        cpu_limit::Verdict::Short(ms) => self.cpu_hold_passed(id, ms, &tx),
                        cpu_limit::Verdict::Free | cpu_limit::Verdict::Held(_) => {}
                    }
                    break n;
                }
                None => {
                    self.pool.release(waiter.take_held());
                }
            }
        };

        // A job synced from another host runs on this machine as a node:
        // its width follows the free cores. A local job keeps the
        // workstation rule (`test_threads`, the pool's jobserver).
        let width = req.workspace.is_some().then(|| self.job_width(id));
        let ctx = Context {
            jobserver_auth: self.pool.auth(),
            held,
            free_tokens: self.pool.free(),
            test_threads: self.cfg.test_threads,
            width,
            cache_dir: if req.workspace.is_some() {
                self.cfg.cache_root.to_string_lossy().into_owned()
            } else {
                String::new()
            },
            workspace_id: req
                .workspace
                .as_ref()
                .map(|w| w.id.clone())
                .unwrap_or_default(),
        };
        let mut env = tc.env(&ctx, base);
        // The git state the client sent is its tree's, which runs here at
        // `from`: a checkout nested in it tells its own state from that one
        // by this directory.
        if req.workspace.is_some() {
            crate::git_state::set_toplevel(&mut env, Path::new(&from));
        }
        // A same-path job builds where the client would, so the paths cargo
        // prints hold on both machines. Where cargo resolves that directory
        // by itself (`target_default`) the job is not told: a compile cache
        // keys every `CARGO_*` variable, and this one differs per tree. The
        // record, eviction and the `start` frame name the directory either
        // way (`job_target`). Nor does it get `CARGO_BUILD_TARGET_DIR`: the
        // daemon's own, in a remote job's base, would move the build.
        if let Some(ws) = req.workspace.as_ref().filter(|w| w.same_path) {
            env = match self.same_path_target(ws) {
                Ok(Some(t)) if !ws.target_default => {
                    toolchain::set(env, "CARGO_TARGET_DIR", &t.to_string_lossy())
                }
                _ => toolchain::unset(env, &["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]),
            };
        }
        // The bound in force at the start is the job's, like its run-time
        // limit: a later `slot job-parallel` changes the jobs that start
        // after it. With a bound the job gets no pool jobserver. A job with
        // a width raises a lower bound to it; without a bound its compilers
        // draw from the pool's jobserver, which no width narrows.
        let own =
            job_parallel::for_job(*self.job_parallel.lock().expect("job parallel lock"), held)
                .map(|p| width.map_or(p, |w| w.max(p)));
        if let Some(w) = width {
            env = toolchain::set(env, crate::width::ENV, &w.to_string());
        }
        if let Some(p) = own {
            env = toolchain::own_jobserver(env, p);
        }
        env.push(format!("{JOB_ENV}={id}"));
        // A gated job's variables are data for its client. The process
        // started here, and every program it is started through, has the
        // daemon's own.
        let mut data = None;
        if gated {
            if self.cfg.sandbox.is_some() {
                env = crate::sandbox::Sandbox::env(env);
            }
            let mut own = crate::gate::process_env();
            own.push(format!("{JOB_ENV}={id}"));
            data = Some(std::mem::replace(&mut env, own));
        }

        let mut argv = req.argv.clone();
        // A `cargo install --git` builds into no target directory of the
        // tree, a view or a sandbox, and none its environment names
        // (`install_git`, "No target directory").
        let install = crate::install_git::names_git(&req.argv);
        let failed = |msg: String| End {
            state: JobState::Failed,
            code: 127,
            cpu: None,
            client_code: 127,
            msg: Some(msg),
            note_wait: false,
        };
        // The start of the job's sandbox, until its first process is held.
        let mut start = None;
        // Inside the memory scope: `systemd-run` needs the user bus, which
        // the sandbox hides.
        if let Some(sandbox) = &self.cfg.sandbox {
            env = crate::sandbox::Sandbox::env(env);
            let workspace = req.workspace.as_ref().and_then(|w| self.tree(w).ok());
            // The check of an order writes its copy of the commit and no
            // directory above it: the order service runs it there, and the
            // copy is its tree whatever holds the daemon's state directory.
            let of_order = self.orders.as_ref().is_some_and(|o| o.runs(id));
            let tree = if of_order {
                Some(cwd.as_path())
            } else {
                workspace.as_deref()
            };
            let target_dir = match &req.workspace {
                // The hold process of a gated job builds nothing.
                _ if install || gated => None,
                Some(w) => Some(self.job_target(w)),
                None => crate::evict::target_dir(&shown, &env, &cwd),
            };
            let job = crate::sandbox::Job {
                cwd: &cwd,
                workspace: tree,
                target_dir,
                env: &env,
                ws_root: &self.cfg.ws_root,
                cache_root: &self.cfg.cache_root,
                socket: &self.cfg.socket,
                fifo: self.pool.path(),
            };
            // A link on the way to a path the job writes in its checkout,
            // its target directory or a cache named there: the job ends
            // before the daemon makes anything for it, and no sandbox
            // starts.
            if let Some(why) = sandbox.refusal(&job) {
                return self.finish(id, &tx, failed(why)).ok();
            }
            sandbox.prepare(&job);
            // The daemon holds the first process of the sandbox before the
            // job's command starts: `bwrap` names it on one pipe and waits
            // at another, and the line in front of it opens both for it.
            let held = match crate::sandbox::Start::new() {
                Ok(held) => held,
                Err(e) => {
                    let msg = format!("slot: the pipes of the job's sandbox: {e}");
                    return self.finish(id, &tx, failed(msg)).ok();
                }
            };
            argv = held.launch(sandbox.wrap(&job, argv));
            start = Some(held);
        }
        // A synced cargo job in a tree view (`--tree-view`, `crate::view`):
        // every tree of its repository builds at the same two paths, so the
        // compile cache serves one tree what another compiled. Inside the
        // memory scope, like the sandbox. The other roots of its workspace
        // are in the view beside the tree, as on the client; a job with a
        // root the view has no place for runs at its real path, where its
        // roots are, and is told why. So does the job of a client that
        // would fetch its products from the tree's target directory: in the
        // view it builds into one of its own (`view::TARGET`), apart from
        // the jobs at the real path, so neither runs a binary the other
        // compiled with its paths.
        let mut view_rewrite = Vec::new();
        let mut job_view = None;
        let mut view_note = None;
        let mut view_target = String::new();
        if let (Some(view), Some(ws)) = (&self.cfg.tree_view, &req.workspace)
            && tc.name() == "rust"
            && let Ok(tree) = self.tree(ws)
        {
            // Each root at the path the job names it by on the client
            // (issue #234): the client made the links on it here, so it
            // resolves to the root's synced copy.
            let named = if req.root_paths.len() == req.extra_trees.len() {
                &req.root_paths
            } else {
                &req.extra_trees
            };
            let others: Vec<PathBuf> = named.iter().map(PathBuf::from).collect();
            let placed = if ws.reads_view_target {
                view.roots(&req.repo, Path::new(&ws.client_root), &others)
            } else {
                Err(
                    "the client predates the view's own target directory and would fetch \
                     the job's products from the tree's"
                        .to_string(),
                )
            };
            match placed {
                Ok(roots) => {
                    let target = self.job_target(ws);
                    let out = self.cache_count_file(id);
                    let _ = std::fs::remove_file(&out);
                    let job = crate::view::Job {
                        repo: &req.repo,
                        tree: &tree,
                        target: &target,
                        cwd: &cwd,
                        client: &ws.client_root,
                        roots: &roots,
                        count: self
                            .cfg
                            .cache_counter
                            .as_deref()
                            .map(|exe| crate::view::Count { exe, out: &out }),
                    };
                    let w = view.wrap(&job, env, argv);
                    argv = w.argv;
                    env = w.env;
                    view_rewrite = w.rewrite;
                    job_view = Some(w.view);
                    view_target = w.target.to_string_lossy().into_owned();
                }
                Err(why) => {
                    let note = format!("tree view not used: {why}; the job runs at its real path");
                    warnings.push(note.clone());
                    view_note = Some(note);
                }
            }
        }
        // After every step that names a target directory: the toolchain's
        // for a synced workspace, a same-path job's own, the view's.
        env = crate::install_git::without_target(&req.argv, env);
        if let Some(mem) = &self.cfg.memory_max {
            // The check of an order has the variables its settings name and
            // no other of the daemon. `systemd-run --user` finds the user
            // bus by two more: it gets the daemon's, and the command behind
            // it starts without them.
            let of_order = self.orders.as_ref().is_some_and(|o| o.runs(id));
            let lent = if of_order {
                lend_bus(&mut env)
            } else {
                Vec::new()
            };
            let mut wrap: Vec<String> = [
                "systemd-run",
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--slice",
                JOB_SLICE,
                "-p",
            ]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
            wrap.push(format!("MemoryMax={mem}"));
            if let Some(w) = self.cfg.cpu_weight {
                wrap.push("-p".into());
                wrap.push(format!("CPUWeight={w}"));
            }
            wrap.push("--".into());
            if !lent.is_empty() {
                let unset = format!("unset {}; exec \"$@\"", lent.join(" "));
                wrap.extend(["/bin/sh".into(), "-c".into(), unset, "sh".into()]);
            }
            wrap.extend(argv);
            argv = wrap;
        }
        let program = match look_path(&argv[0], &env) {
            Ok(p) => p,
            Err(e) => return self.finish(id, &tx, failed(format!("slot: {e}"))).ok(),
        };
        // A job whose open-file limit is not the daemon's starts as `slot
        // __exec`, which sets the limit in the job's own process and then
        // executes the program in its place: the job has the limit from its
        // first instruction, and nothing runs between fork and exec here.
        let nofile = job_file_limit(&req, &tx);
        let input = match data.as_deref().map(crate::gate::as_input) {
            // The command of an order's check holds the lock file of its
            // order as its standard input. A lock that cannot be handed to
            // it fails the start.
            None => match self.orders.as_ref().and_then(|o| o.input(id)) {
                Some(Ok(lock)) => Stdio::from(lock),
                Some(Err(e)) => {
                    let msg = format!("slot: the lock of the order: {e}");
                    return self.finish(id, &tx, failed(msg)).ok();
                }
                None => Stdio::null(),
            },
            Some(Ok(f)) => Stdio::from(f),
            Some(Err(e)) => {
                let msg = format!("slot: the job's variables: {e:#}");
                return self.finish(id, &tx, failed(msg)).ok();
            }
        };
        let mut cmd = if let (Some(limit), Some(shim)) = (nofile, &self.cfg.exec_shim) {
            let mut c = Command::new(shim);
            c.arg0("slot")
                .arg("__exec")
                .arg("--nofile")
                .arg(limit.arg())
                .arg("--arg0")
                .arg(&argv[0])
                .arg("--")
                .arg(&program)
                .args(&argv[1..]);
            c
        } else {
            let mut c = Command::new(&program);
            c.arg0(&argv[0]).args(&argv[1..]);
            c
        };
        cmd.current_dir(if gated { Path::new("/") } else { &cwd })
            .env_clear()
            .envs(env.iter().filter_map(|e| e.split_once('=')))
            .stdin(input)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        // Why the job runs on this machine and on no node, with the reason
        // of its record as it is now (one it got at its claim or when a
        // node sent it back included). Not for a job another machine's
        // client synced here: for its caller this machine is the node.
        if req.workspace.is_none() {
            let reason = {
                let g = self.inner.lock().expect("server lock");
                g.active
                    .get(&id)
                    .map(|l| l.job.local_reason.clone())
                    .unwrap_or_default()
            };
            if !reason.is_empty() {
                let _ = tx.send(Frame::Info {
                    msg: spill::runs_here(id, &reason),
                });
            }
        }
        // Sent as the job starts, ahead of anything the command prints. An
        // `info` frame, so a client of any version prints it.
        for w in &warnings {
            let _ = tx.send(Frame::Info {
                msg: format!("slot: warning: {w}"),
            });
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return self
                    .finish(id, &tx, failed(format!("slot: {}: {e}", argv[0])))
                    .ok();
            }
        };
        // With it goes the daemon's end of the job's standard input.
        drop(cmd);
        let pid = child.id() as i32;
        // A job in a sandbox: the first process of the sandbox is held, and
        // then its command starts. Before that the job has no process in
        // the table, so a handover waits for it. A sandbox that is not held
        // has ended with its process group, and the job has no result.
        let mut first = None;
        if let Some(start) = start {
            let hold = tokio::task::spawn_blocking(move || start.hold(pid));
            tokio::pin!(hold);
            let held = tokio::select! {
                held = &mut hold => held,
                // The client went, or `slot cancel` ended the job, while
                // its sandbox started: the start ends with the group.
                () = client_gone(gone.clone()) => {
                    let _ = killpg(Pid::from_raw(pid), Signal::SIGKILL);
                    hold.await
                }
            };
            let held = held.unwrap_or_else(|e| Err(format!("no thread to hold it on: {e}")));
            match held {
                Ok(held) => first = Some(Arc::new(held)),
                Err(why) => {
                    let ended = tokio::task::spawn_blocking(move || unstarted(id, child));
                    let said = ended.await.unwrap_or_default();
                    let msg = format!("slot: job {id}: the sandbox did not start: {why}{said}");
                    return self.finish(id, &tx, failed(msg)).ok();
                }
            }
        }
        let pipes = [
            child.stdout.take().map(OwnedFd::from),
            child.stderr.take().map(OwnedFd::from),
        ];
        // The process is reaped by pid (`reap`), here or after a handover.
        drop(child);
        let target_dir = req.workspace.as_ref().map_or_else(String::new, |w| {
            self.job_target(w).to_string_lossy().into_owned()
        });
        // With fixed paths a synced workspace's job names its tree by the
        // fixed path; its output is rewritten from there.
        let from = match &self.cfg.sandbox {
            Some(s) if s.fixed() && req.workspace.is_some() => {
                crate::sandbox::FIXED_SRC.to_string()
            }
            _ => from,
        };
        let mut rewrite = view_rewrite;
        rewrite.push((from, to));
        let pumps = self.start_pumps(pipes, &tx, &out, &rewrite);
        // The limit in force at the start is the job's: a later `slot
        // run-limit` changes the jobs that start after it.
        let limit_s = {
            let limits = self.run_limit.lock().expect("run limit lock");
            run_limit::job_limit(req.timeout_s, limits.run_limit_s, limits.max_s())
        };
        {
            let mut g = self.inner.lock().expect("server lock");
            let mut seeded_from = None;
            if let Some(l) = g.active.get_mut(&id) {
                l.pid = Some(pid);
                l.first = first;
                l.job.started_ms = now_ms();
                l.job.limit_s = limit_s;
                l.job.state = JobState::Running;
                l.tracker.sample(&Snapshot::scan(), pid, &[], 0.0);
                l.req = None;
                l.pumps = pumps;
                l.rewrite = rewrite;
                l.job.view = job_view;
                l.job.warnings.extend(view_note);
                seeded_from.clone_from(&l.job.seeded_from);
            }
            let _ = tx.send(Frame::Start {
                id,
                target_dir,
                view_target,
                seeded_from,
            });
        }
        self.publish(id);
        let done = self.supervise(id, pid, &tx, gone, false).await.map(drop);
        if done.is_some()
            && let Some(ws) = &req.workspace
        {
            let cache = self.cache();
            let ws = ws.id.clone();
            // A warm-up that built leaves its target directory the most
            // recently used of the repository: the one a new workspace is
            // seeded from.
            let warmed = req.warm && self.ended_ok(id);
            let repo = req.repo.clone();
            tokio::task::spawn_blocking(move || {
                cache.record_size(&ws);
                if warmed {
                    cache.touch(&ws, &repo, None, now_ms());
                }
            });
        }
        done
    }

    /// Waits for job `id`'s process `pid` (or kills its group, and the first
    /// process of its sandbox, when the client goes away), lets its output
    /// drain and finishes it. `None` when a handover took the job first.
    async fn supervise(
        self: &Arc<Self>,
        id: i64,
        pid: i32,
        tx: &mpsc::UnboundedSender<Frame>,
        gone: watch::Receiver<bool>,
        requeue: bool,
    ) -> Option<Ran> {
        let s = Arc::clone(self);
        // Whether this daemon asked the job's process group to end.
        let asked = Arc::new(AtomicBool::new(false));
        let told = Arc::clone(&asked);
        let wait = tokio::task::spawn_blocking(move || s.reap(id, pid, &told));
        tokio::pin!(wait);
        let (overdue, first) = {
            let g = self.inner.lock().expect("server lock");
            let l = g.active.get(&id);
            let first = l.and_then(|l| l.first.clone());
            (l.map(|l| l.overdue.subscribe()), first)
        };
        let mut cancelled = false;
        // A job past its run-time limit ends the way a cancelled one does.
        let stopped = tokio::select! {
            r = &mut wait => Some(r),
            () = client_gone(gone.clone()) => {
                cancelled = true;
                None
            }
            () = past_limit(overdue) => None,
        };
        let result = if let Some(r) = stopped {
            r
        } else {
            asked.store(true, Ordering::Relaxed);
            let _ = killpg(Pid::from_raw(pid), Signal::SIGTERM);
            if let Ok(r) = tokio::time::timeout(Duration::from_secs(5), &mut wait).await {
                r
            } else {
                let _ = killpg(Pid::from_raw(pid), Signal::SIGKILL);
                // The first process of the job's sandbox, in whatever
                // process group it is.
                if let Some(first) = &first {
                    first.kill();
                }
                wait.await
            }
        };
        let exited = result.ok().flatten()?;
        // A grandchild that keeps a pipe open would block forever: give the
        // readers 2 s after the job's main process exits.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let drained = {
                let g = self.inner.lock().expect("server lock");
                g.active
                    .get(&id)
                    .is_none_or(|l| l.pumps.iter().all(std::thread::JoinHandle::is_finished))
            };
            if drained || Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Read from the job record, not from the branch taken above: an
        // image that took the job over reaps what the old one signalled.
        let timed_out = {
            let g = self.inner.lock().expect("server lock");
            g.active
                .get(&id)
                .filter(|l| l.job.timed_out)
                .map(|l| (now_ms() - l.job.started_ms, l.job.limit_s.unwrap_or(0)))
        };
        let end = if let Some((ran_ms, limit)) = timed_out {
            let max = self.run_limit.lock().expect("run limit lock").max_s();
            End {
                state: JobState::Failed,
                code: run_limit::EXIT,
                cpu: exited.cpu,
                client_code: run_limit::EXIT,
                msg: Some(run_limit::ended_message(id, ran_ms, limit, max)),
                note_wait: false,
            }
        } else if cancelled {
            End {
                state: JobState::Cancelled,
                code: -1,
                cpu: exited.cpu,
                client_code: 130,
                msg: None,
                note_wait: false,
            }
        } else if requeue && exited.code == spill::INFRA_EXIT {
            return Some(Ran::Requeue);
        } else {
            End {
                state: if exited.code == 0 {
                    JobState::Ok
                } else {
                    JobState::Failed
                },
                code: exited.code,
                cpu: exited.cpu,
                client_code: exited.code,
                msg: None,
                note_wait: true,
            }
        };
        self.finish(id, tx, end).ok().map(|()| Ran::Finished)
    }

    /// Waits for job `id`'s process to exit, reads its CPU time while it is
    /// still a zombie, then reaps it, unless a handover took the table:
    /// then the zombie stays for the next process. A job a handover found
    /// reaped already gets its recorded exit. Under a sandbox, what the job
    /// left has ended before it is reaped ([`end_left`]); `asked` says
    /// whether this daemon asked the job's process group to end.
    fn reap(&self, id: i64, pid: i32, asked: &AtomicBool) -> Option<handover::Exited> {
        if let Some(e) = self
            .inner
            .lock()
            .expect("server lock")
            .active
            .get(&id)
            .and_then(|l| l.exited)
        {
            return Some(e);
        }
        let p = Pid::from_raw(pid);
        while let Err(nix::errno::Errno::EINTR) =
            waitid(Id::Pid(p), WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT)
        {}
        let cpu = procstat::total_cpu_seconds(pid);
        // What a job in a sandbox left behind it ends with the job, and has
        // ended before the job is reaped and finished. A daemon whose jobs
        // a handover took signals none of them: the next one finds the
        // job's process ended, and does it.
        let (handed_over, first) = {
            let g = self.inner.lock().expect("server lock");
            let first = g.active.get(&id).and_then(|l| l.first.clone());
            (g.handing_over, first)
        };
        if self.cfg.sandbox.is_some() && !handed_over {
            end_left(id, pid, first.as_deref(), asked);
        }
        let mut g = self.inner.lock().expect("server lock");
        if g.handing_over {
            return None;
        }
        let code = loop {
            match waitpid(p, None) {
                Ok(WaitStatus::Exited(_, c)) => break c,
                Ok(WaitStatus::Signaled(_, s, _)) => break 128 + s as i32,
                Err(nix::errno::Errno::EINTR) => {}
                _ => break 127,
            }
        };
        let e = handover::Exited { code, cpu };
        if let Some(l) = g.active.get_mut(&id) {
            l.exited = Some(e);
        }
        Some(e)
    }

    /// Workspace ids a queued or running job uses: whose tree holds its
    /// working directory, another root of its workspace, the link it names
    /// that root by or its target directory.
    fn busy_workspaces(&self) -> HashSet<String> {
        let ws_root = &self.cfg.ws_root;
        let mut used: Vec<PathBuf> = Vec::new();
        for l in self.inner.lock().expect("server lock").active.values() {
            if l.job.remote {
                let roots = l.job.extra_trees.iter().chain(&l.job.root_paths);
                used.extend(roots.chain([&l.job.cwd]).map(PathBuf::from));
                used.extend(l.env_target.clone());
            }
        }
        let mirrors = used
            .iter()
            .filter_map(|p| p.strip_prefix(ws_root).ok()?.iter().next())
            .map(|id| id.to_string_lossy().into_owned());
        let linked = crate::mirror::links(ws_root)
            .into_iter()
            .filter(|(_, tree)| used.iter().any(|p| p.starts_with(tree)))
            .map(|(id, _)| id);
        mirrors.chain(linked).collect()
    }

    /// The target directories and source mirrors of synced workspaces.
    fn cache(&self) -> cache::Cache {
        cache::Cache::new(&self.cfg.cache_root, &self.cfg.ws_root)
            .with_roots(&self.cfg.same_path_roots)
    }

    /// What a pass over the synced workspaces deletes for now: the budget,
    /// the disk floor in force and the idle age.
    fn cache_limits(&self) -> cache::Limits {
        let idle = i64::try_from(self.cfg.cache_idle.as_millis()).unwrap_or(i64::MAX);
        cache::Limits {
            budget: self.cfg.cache_budget,
            min_free: self.admission_limits().min_free_disk,
            idle_before_ms: if idle == 0 {
                0
            } else {
                now_ms().saturating_sub(idle)
            },
        }
    }

    /// One pass over the synced workspaces ([`cache::Cache::evict`]),
    /// keeping those with a queued or running job and those a process
    /// uses; `before` runs first in the same blocking task. Records what it
    /// deleted for `slot status` and returns its lines, which the journal
    /// gets.
    async fn evict_workspaces<T: Send + 'static>(
        &self,
        before: impl FnOnce(&cache::Cache) -> T + Send + 'static,
    ) -> Option<(Vec<String>, T)> {
        let cache = self.cache();
        let busy = self.busy_workspaces();
        let limits = self.cache_limits();
        let disk_free = self.cfg.disk_free.unwrap_or(admission::disk_free);
        let (gone, (count, bytes), t) = tokio::task::spawn_blocking(move || {
            let t = before(&cache);
            // `/proc` is read once, and only when a workspace is a candidate.
            let mut scanned: Option<crate::evict::InUse> = None;
            let gone = cache.evict(
                limits,
                &busy,
                |p| {
                    scanned
                        .get_or_insert_with(crate::evict::InUse::scan)
                        .why(p)
                        .is_some()
                },
                disk_free,
            );
            (gone, cache.total(), t)
        })
        .await
        .ok()?;
        let now = now_ms();
        let lines: Vec<String> = gone
            .iter()
            .map(|e| workspace_line(e, limits, self.cfg.cache_idle, now))
            .collect();
        for l in &lines {
            eprintln!("{l}");
        }
        let mut r = self.evict.lock().expect("evict lock");
        r.workspaces = u32::try_from(count).unwrap_or(u32::MAX);
        r.workspace_bytes = bytes;
        r.workspace_budget = limits.budget;
        r.workspace_idle_s = self.cfg.cache_idle.as_secs();
        let deleted: Vec<crate::evict::Eviction> = gone
            .iter()
            .map(|e| crate::evict::Eviction {
                path: e
                    .tree
                    .as_ref()
                    .map_or_else(|| e.id.clone(), |t| t.to_string_lossy().into_owned()),
                bytes: e.bytes,
                last_ms: e.last_used_ms,
                action: e.failed.as_ref().map_or_else(
                    || format!("deleted: {}", why_text(e.why)),
                    |f| format!("failed: {f}"),
                ),
            })
            .collect();
        r.workspace_deleted_bytes += gone
            .iter()
            .filter(|e| e.failed.is_none())
            .map(|e| e.bytes)
            .sum::<u64>();
        if !deleted.is_empty() {
            r.workspace_last = deleted;
        }
        Some((lines, t))
    }

    /// Every [`Config::cache_poll`], a pass over the synced workspaces of
    /// remote clients without a job starting: one idle past `--cache-idle`
    /// goes, and more while they take more than `--cache-budget` or the
    /// disk is under its floor.
    async fn cache_watch(self: Arc<Self>) {
        let mut tick = tokio::time::interval(self.cfg.cache_poll);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let _ = self.evict_workspaces(|_| ()).await;
        }
    }

    /// Before a remote job of workspace `ws` (repository `repo`, building
    /// into `target`) queues: records the use, deletes least recently used
    /// workspaces that are idle, over the budget or under the disk floor,
    /// and seeds a new workspace's target directory by a copy
    /// (`--seed-copy`). Says what it did on the job's stderr and in the
    /// journal. Returns the workspace it seeded from, if it did.
    async fn prepare_cache(
        &self,
        ws: &str,
        repo: &str,
        target: &Path,
        tx: &mpsc::UnboundedSender<Frame>,
    ) -> Option<String> {
        let busy = self.busy_workspaces();
        let (ws, repo) = (ws.to_string(), repo.to_string());
        let target = target.to_path_buf();
        // A same-path job builds at its tree's own path; another tree's target
        // carries freshness records and build-script output made for that
        // tree, which cargo may take as fresh here. Such a job is not seeded.
        let same_path = !self.cfg.same_path_roots.is_empty();
        let how = self.cfg.seed_copy;
        let (gone, (ws, repo, cache)) = self
            .evict_workspaces(move |cache| {
                cache.touch(&ws, &repo, Some(&target), now_ms());
                (ws, repo, cache.clone())
            })
            .await?;
        let Ok(seeded) = tokio::task::spawn_blocking(move || {
            if same_path {
                Err("same-path workspace".to_string())
            } else {
                cache.seed(&ws, &repo, &busy, how)
            }
        })
        .await
        else {
            return None;
        };
        for msg in gone {
            let _ = tx.send(Frame::Info { msg });
        }
        match seeded {
            Ok(s) => {
                let msg = format!(
                    "slot: target directory seeded from workspace {} by a copy in {:.1}s; \
                     {} source file(s) differ from its sources and build again",
                    s.from,
                    s.took.as_secs_f64(),
                    s.differ
                );
                eprintln!("{msg}");
                let _ = tx.send(Frame::Info { msg });
                Some(s.from)
            }
            Err(e) => {
                if e.starts_with("no reflink copy") || e.starts_with("no copy") {
                    eprintln!("slot: target directory not seeded: {e}");
                }
                None
            }
        }
    }

    /// Why job `id` may not start now: its filesystems (`disks`) are short
    /// of space, memory is short and another job runs, or the host is
    /// busier than the mark of `slot cpu-limit`. `(kind, text)`.
    fn short_of(&self, id: i64, disks: &[PathBuf]) -> Option<(&'static str, String)> {
        let limits = self.admission_limits();
        let disk_free = self.cfg.disk_free.unwrap_or(admission::disk_free);
        let free: Vec<(String, u64)> = disks
            .iter()
            .filter_map(|p| disk_free(p).map(|f| (p.display().to_string(), f)))
            .collect();
        // A job whose last runs compiled nothing waits at the light floor.
        let light = {
            let g = self.inner.lock().expect("server lock");
            g.active
                .get(&id)
                .is_some_and(|l| g.memory.compiles_nothing(&l.job.repo, &l.job.argv))
        };
        if let Some(r) = admission::disk_wait(&free, limits, light) {
            // Eviction starts where the disk hold starts: its mark is at
            // least the disk floor in force.
            self.evict_wake.notify_one();
            return Some(("disk", r));
        }
        if let Some(r) = self.short_of_memory(id) {
            return Some(("memory", r));
        }
        let cpu = self.cpu_limits();
        cpu.cpu_busy_max?;
        let g = self.inner.lock().expect("server lock");
        match self.cpu_verdict(&g, cpu, id, now_ms()) {
            cpu_limit::Verdict::Held(text) => Some(("cpu", text)),
            cpu_limit::Verdict::Free
            | cpu_limit::Verdict::Overdue
            | cpu_limit::Verdict::Short(_) => None,
        }
    }

    /// Why job `id` may not start now as far as memory goes: it is short
    /// and another job runs.
    fn short_of_memory(&self, id: i64) -> Option<String> {
        let limits = self.admission_limits();
        if limits.min_free_memory == 0 {
            return None;
        }
        let available = admission::mem_available()?;
        let now = now_ms();
        let (expected, source, reserved, others) = {
            let g = self.inner.lock().expect("server lock");
            let (expected, source) = g.active.get(&id).map_or((0, String::new()), |l| {
                (
                    l.expect.bytes,
                    l.expect.source(&l.job.repo, &l.job.argv, &l.job.toolchain),
                )
            });
            let mut reserved = 0;
            let mut others = false;
            for (other, l) in &g.active {
                if *other == id || l.pid.is_none() {
                    continue;
                }
                others = true;
                if now - l.job.started_ms < STARTING_MS {
                    reserved += l.expect.bytes.saturating_sub(l.rss);
                }
            }
            (expected, source, reserved, others)
        };
        admission::memory_wait(available, reserved, expected, &source, limits, others)
    }

    /// Waits until job `id` may start as far as disk, memory and the host's
    /// CPUs go ([`Server::short_of`]), telling
    /// the client why it waits; false when the client went away first.
    async fn resources_ready(
        &self,
        id: i64,
        disks: &[PathBuf],
        tx: &mpsc::UnboundedSender<Frame>,
        gone: watch::Receiver<bool>,
    ) -> bool {
        let mut told = "";
        loop {
            let short = self.short_of(id, disks);
            let reason = short.as_ref().map(|(_, r)| r.clone()).unwrap_or_default();
            let cpu = short.as_ref().is_some_and(|(kind, _)| *kind == "cpu");
            let wait_kind = match short.as_ref().map(|(kind, _)| *kind) {
                Some("disk") => crate::waits::DISK,
                Some("memory") => crate::waits::MEMORY,
                _ => crate::waits::HOST_BUSY,
            };
            let now = now_ms();
            let (changed, first_cpu) = {
                let mut g = self.inner.lock().expect("server lock");
                g.active.get_mut(&id).map_or((false, false), |l| {
                    let c = crate::waits::set(&mut l.job, &mut l.holding, wait_kind, &reason, now);
                    // Let through after a hold, it stays weighed until it
                    // claims its slots; held for something else, it is not.
                    l.cpu_wait = cpu || (l.cpu_wait && short.is_none());
                    // Held for disk or memory, the time does not count
                    // towards the CPU hold's bound: its clock starts again.
                    if short.is_some() && !cpu {
                        l.cpu_wait_since = None;
                    }
                    let first = cpu && l.cpu_wait_since.is_none();
                    if first {
                        l.cpu_wait_since = Some(now);
                    }
                    (c, first)
                })
            };
            if changed {
                self.publish(id);
            }
            if first_cpu {
                self.census_event(&serde_json::json!({
                    "t": now,
                    "event": "cpu_hold",
                    "job": id,
                    "reason": reason,
                }));
            }
            let Some((kind, text)) = short else {
                return true;
            };
            if kind != told {
                let _ = tx.send(Frame::Info {
                    msg: format!("slot: job {id} waiting: {text}"),
                });
                eprintln!("slot: job {id} waiting: {text}");
                told = kind;
            }
            tokio::select! {
                () = tokio::time::sleep(self.cfg.resource_poll) => {}
                () = client_gone(gone.clone()) => return false,
            }
        }
    }

    /// Why job `id` may not start now as far as its cargo target directory
    /// goes: another job of the pool compiles into it, so cargo would only
    /// block on the build directory's lock and the job would hold its slots
    /// idle. That is a job about to compile ([`TargetUse::starting`]) or a
    /// running one while the lock is held ([`crate::cargo_lock::held`]):
    /// cargo gives the lock back before it runs tests, and from then on the
    /// directory is free. A queued job of the same directory that is served
    /// before it goes first too ([`TargetUse::ahead`]), so the builds of one
    /// directory start by level, then age, and only the first of them
    /// stands in the queue for slots. `at_gate` marks the job as at the
    /// gate. `None` for a job that is not a local cargo build, or with
    /// nothing in its way.
    fn target_wait(&self, id: i64, at_gate: bool) -> Option<String> {
        let settle = self.cfg.target_settle.as_millis() as i64;
        let u = {
            let mut g = self.inner.lock().expect("server lock");
            if at_gate && let Some(l) = g.active.get_mut(&id) {
                l.target_wait = true;
            }
            target_use(&g.active, id, now_ms(), settle)?
        };
        // The lock is read outside the server lock: it is file I/O.
        let user = u
            .starting
            .or_else(|| u.running.filter(|_| crate::cargo_lock::held(&u.dir)));
        if let Some(job) = user {
            return Some(format!("target directory in use by job {job}"));
        }
        u.ahead
            .map(|job| format!("target directory goes to job {job} first"))
    }

    /// Job `id` left the queue for slots without starting.
    fn left_queue(&self, id: i64) {
        let mut g = self.inner.lock().expect("server lock");
        if let Some(l) = g.active.get_mut(&id) {
            l.waiter = None;
        }
    }

    /// Waits until no other job compiles into the cargo target directory of
    /// job `id` ([`Server::target_wait`]), outside the queue for slots, so
    /// the jobs behind it start meanwhile. Tells the client once why it
    /// waits (`told`); false when the client went away first.
    async fn target_ready(
        &self,
        id: i64,
        tx: &mpsc::UnboundedSender<Frame>,
        gone: watch::Receiver<bool>,
        told: &mut bool,
    ) -> bool {
        loop {
            let wait = self.target_wait(id, true);
            let reason = wait.clone().unwrap_or_default();
            let changed = {
                let mut g = self.inner.lock().expect("server lock");
                g.active.get_mut(&id).is_some_and(|l| {
                    let c = crate::waits::set(
                        &mut l.job,
                        &mut l.holding,
                        crate::waits::TARGET,
                        &reason,
                        now_ms(),
                    );
                    // It waits outside the queue: the jobs held for the
                    // host's CPUs behind it do not wait for it.
                    l.cpu_wait &= wait.is_none();
                    c
                })
            };
            if changed {
                self.publish(id);
            }
            let Some(text) = wait else {
                return true;
            };
            if !*told {
                let _ = tx.send(Frame::Info {
                    msg: format!("slot: job {id} waiting: {text}"),
                });
                eprintln!("slot: job {id} waiting: {text}");
                *told = true;
            }
            tokio::select! {
                () = tokio::time::sleep(self.cfg.target_poll) => {}
                () = client_gone(gone.clone()) => return false,
            }
        }
    }

    /// Why `req` cannot run anywhere, for the client: it needs a device this
    /// host lacks, and it may not go to a node (a remote client's job, one
    /// kept here for a reason) or no node that takes jobs has the device or
    /// may have it (one that has not answered yet). `None` when it has a
    /// place.
    fn no_place(&self, req: &Request) -> Option<String> {
        if req.needs.is_empty() {
            return None;
        }
        let lacks = crate::devices::missing(&req.needs, &self.cfg.devices);
        if lacks.is_empty() {
            return None;
        }
        let may_go = spill::refusal(req).is_none() && self.remotes.with_devices(&req.needs, true);
        (!may_go).then(|| {
            format!(
                "slot: the job {}: this host has no {} (slot serve --devices: {}) and no build \
                 node that takes jobs has it; not queued",
                crate::devices::reason(&req.needs),
                lacks.join(", "),
                crate::devices::render(&self.cfg.devices),
            )
        })
    }

    /// The `local_reason` of a new job of `req`: why it stays here
    /// ([`spill::local_reason`]), else, for a job that needs a device no
    /// node advertises while nodes take jobs, `needs <device>`.
    fn local_reason_of(&self, req: &Request) -> String {
        let spills = self.remotes.spills_for(&req.needs);
        let r = spill::local_reason(req, spills);
        if r.is_empty()
            && spills
            && !req.needs.is_empty()
            && !self.remotes.with_devices(&req.needs, false)
        {
            return crate::devices::reason(&req.needs);
        }
        r
    }

    /// Waits until job `id`, which needs the devices `needs`, may start here
    /// as far as they go ([`device_wait`]), outside the queue for slots, so
    /// the jobs behind it start meanwhile. From its first look it stands in
    /// the line for them ([`Live::device_line`]), so a unit that comes free
    /// goes to the job served first. A job that may go to a node
    /// (`may_spill`) leaves the wait with a place on one that has the devices
    /// and room.
    /// Tells the client once why it waits (`told`).
    async fn device_ready(
        &self,
        id: i64,
        needs: &[String],
        may_spill: bool,
        tx: &mpsc::UnboundedSender<Frame>,
        gone: watch::Receiver<bool>,
        told: &mut bool,
    ) -> DeviceReady {
        let lacks = !crate::devices::covers(&self.cfg.devices, needs);
        if lacks && !may_spill {
            return DeviceReady::Nowhere(format!(
                "slot: job {id} {}: this host has none and it may not go to a build node; not run",
                crate::devices::reason(needs)
            ));
        }
        loop {
            // It takes its place in the line under the same lock as it
            // looks, so of two jobs that look the one served after the
            // other sees it.
            let wait = {
                let mut g = self.inner.lock().expect("server lock");
                if let Some(l) = g.active.get_mut(&id) {
                    l.device_line = true;
                }
                device_wait(&g.active, &self.cfg.devices, id, needs)
            };
            let reason = match &wait {
                Some(w) if lacks => format!("{w}; waiting for a build node with it"),
                Some(w) => w.clone(),
                None => String::new(),
            };
            let changed = {
                let mut g = self.inner.lock().expect("server lock");
                g.active.get_mut(&id).is_some_and(|l| {
                    // It waits outside the queue: the jobs held for the
                    // host's CPUs behind it do not wait for it.
                    l.cpu_wait &= wait.is_none();
                    crate::waits::set(
                        &mut l.job,
                        &mut l.holding,
                        crate::waits::DEVICE,
                        &reason,
                        now_ms(),
                    )
                })
            };
            if changed {
                self.publish(id);
            }
            if wait.is_none() {
                return DeviceReady::Here;
            }
            if may_spill && let Some(t) = self.spill_pick(id, needs) {
                return DeviceReady::Node(t);
            }
            if !*told {
                let _ = tx.send(Frame::Info {
                    msg: format!("slot: job {id} waiting: {reason}"),
                });
                eprintln!("slot: job {id} waiting: {reason}");
                *told = true;
            }
            tokio::select! {
                () = tokio::time::sleep(self.cfg.target_poll) => {}
                () = client_gone(gone.clone()) => return DeviceReady::Gone,
            }
        }
    }

    /// Finishes job `id`: logs it, returns its slots and answers its client,
    /// all under the server lock, so a handover sees the job either before
    /// or after, never half. `Err` when a handover took the table.
    fn finish(
        &self,
        id: i64,
        tx: &mpsc::UnboundedSender<Frame>,
        end: End,
    ) -> Result<(), HandedOver> {
        let client_code = end.client_code;
        let (job, idle, order) = {
            let mut g = self.inner.lock().expect("server lock");
            if g.handing_over {
                return Err(HandedOver);
            }
            let Some(mut live) = g.active.remove(&id) else {
                return Ok(());
            };
            if let Some(w) = live.waiter.take() {
                self.pool.release(w.take());
            }
            for h in std::mem::take(&mut live.pumps) {
                if h.is_finished() {
                    let _ = h.join();
                }
            }
            live.job.state = end.state;
            live.job.exit = end.code;
            live.job.ended_ms = now_ms();
            // A job that ends while held keeps its reason and the time.
            let at = live.job.ended_ms;
            crate::waits::count(&mut live.job, &mut live.holding, at);
            if live.job.started_ms > 0 && crate::phases::runs_tests(&live.job.argv) {
                (live.job.compile_ms, live.job.test_ms) = crate::phases::split(
                    live.job.started_ms,
                    live.out.tests_at(),
                    live.job.ended_ms,
                );
            }
            live.job.cpu_s = live.job.compile_server_cpu_s + end.cpu.unwrap_or(0.0);
            if live.job.view.is_some() {
                live.job.cache = crate::cache_count::take(&self.cache_count_file(id));
            }
            // A job handed to a node: what its client measured, and what
            // the job used there added to what its client used here.
            if !matches!(live.job.node.as_str(), "" | LOCAL_NODE) && !live.job.from_node {
                let path = self.phases_file(id);
                if let Some(r) = crate::phases::Report::read(&path) {
                    r.apply(&mut live.job);
                }
                let _ = std::fs::remove_file(&path);
            }
            let ran_ms = live.job.ended_ms - live.job.started_ms;
            if live.job.share.is_some() && live.job.started_ms > 0 && ran_ms > 0 {
                live.job.share_used = Some(round2(live.job.cpu_s * 1000.0 / ran_ms as f64));
            }
            // The budget of admission by share moves on how much slower
            // than their best the jobs that ended ran.
            if self.shares_on()
                && live.job.started_ms > 0
                && matches!(end.state, JobState::Ok | JobState::Failed)
                && let Some(s) = crate::shares::slowdown(
                    ran_ms,
                    g.memory.best_runtime(&live.job.repo, &live.job.argv),
                )
            {
                g.budget.finished(s);
            }
            let job = live.job.clone();
            g.metrics.record(&job);
            // A job that ran on a node says nothing of this machine.
            if job.node == LOCAL_NODE {
                g.memory.record(&job);
            }
            record_target(&mut g.targets, &job, &self.cfg.cache_root);
            record_ran(&mut g.ran_in, &job);
            warm::record_built(&mut g.built, &job);
            g.tally.record(&job, job.ended_ms);
            if let Ok(mut line) = serde_json::to_vec(&job) {
                line.push(b'\n');
                let _ = g.log.write_all(&line);
            }
            g.done.push_back(Done {
                job: job.clone(),
                out: Some(Arc::clone(&live.out)),
            });
            while g.done.len() > self.cfg.keep_jobs {
                g.done.pop_front();
            }
            let n = g.done.len();
            for d in g.done.iter_mut().take(n.saturating_sub(DONE_OUTPUT_KEEP)) {
                d.out = None;
            }
            live.out.close();
            self.pool.release(live.held);
            let wait = job.started_ms - job.enqueued_ms;
            let msg = end.msg.or_else(|| {
                (end.note_wait && job.started_ms > 0 && wait >= 2000).then(|| {
                    format!(
                        "slot: job {} waited {}s for a build slot, ran {}s",
                        job.id,
                        wait / 1000,
                        (job.ended_ms - job.started_ms) / 1000
                    )
                })
            });
            if let Some(msg) = msg {
                let _ = tx.send(Frame::Info { msg });
            }
            // A job synced from another host: its client records there
            // what it used here.
            if job.remote {
                let _ = tx.send(Frame::Used {
                    cpu_ms: (job.cpu_s * 1000.0).round() as u64,
                    peak_rss: job.peak_rss,
                });
            }
            let _ = tx.send(Frame::Exit {
                code: end.client_code,
            });
            // After the job log has the job: the result of an order's check
            // names a job that is there. Before the table is given back: a
            // reload or a stop then sees an order whose answer is not saved.
            // A job that ended before its command started is said as such:
            // its order has no result.
            let orders = self.orders.as_ref();
            let started = job.started_ms > 0;
            let order = orders.and_then(|o| o.job_ended(id, client_code, started));
            // Of a check an earlier daemon made, the order has the end of
            // the output that this ring took over and went on to keep.
            let order = order.map(|order| (order, (live.out.snapshot(), live.out.octets())));
            (job, g.active.is_empty(), order)
        };
        if let (Some(orders), Some((order, said))) = (&self.orders, order) {
            orders.save_adopted(order, id, client_code, said);
        }
        self.send(&Event::Job { job });
        if idle {
            let n = self.pool.reconcile();
            if n != 0 {
                eprintln!("slot: jobserver reconciled by {n:+} tokens");
            }
        }
        Ok(())
    }

    fn publish(&self, id: i64) {
        let job = {
            let g = self.inner.lock().expect("server lock");
            g.active.get(&id).map(|l| l.job.clone())
        };
        if let Some(job) = job {
            self.send(&Event::Job { job });
        }
    }

    fn send(&self, e: &Event) {
        if let Ok(s) = serde_json::to_string(e) {
            if matches!(e, Event::Tick { .. }) {
                let mut h = self.history.lock().expect("history lock");
                h.push_back(s.clone());
                while h.len() > HISTORY_TICKS {
                    h.pop_front();
                }
            }
            let _ = self.events.send(s);
        }
    }

    /// The last ticks as one JSON array, oldest first (`GET /api/history`).
    pub fn history_json(&self) -> String {
        let h = self.history.lock().expect("history lock");
        let mut out = String::with_capacity(h.iter().map(String::len).sum::<usize>() + h.len() + 2);
        out.push('[');
        for (i, t) in h.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(t);
        }
        out.push(']');
        out
    }

    /// Reads `/proc` once a second: the census, the jobs' CPU and the machine quota.
    async fn sampler(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        let mut scans = ScanInterval(Instant::now());
        // The census counts no CPU time in its first sample: it has no
        // earlier reading to compare with.
        let mut primed = false;
        loop {
            tick.tick().await;
            let (base, percent) = {
                let h = self.headroom.lock().expect("headroom lock");
                (h.base, h.percent)
            };
            // The cgroup tree is read only while the machine base is in force.
            let own = (base == HeadroomBase::Machine && percent > 0)
                .then(|| self.own_cgroup.clone())
                .flatten();
            let uid = self.uid;
            let Ok((at, snap, sys, cgroups)) = tokio::task::spawn_blocking(move || {
                (
                    Instant::now(),
                    Snapshot::scan(),
                    procstat::system_cpu(),
                    own.map(|o| machine::read(Path::new(CGROUP_ROOT), uid, &o)),
                )
            })
            .await
            else {
                continue;
            };
            let dt = scans.next(at);
            let mut new_ids = Vec::new();
            let mut machine_quota = None;
            let share_changed: Vec<i64>;
            let event = {
                let mut g = self.inner.lock().expect("server lock");
                let (pb, pt) = g.sys_prev;
                if pt > 0 && sys.1 > pt {
                    g.sys_cpu = (sys.0 - pb) as f64 / (sys.1 - pt) as f64;
                }
                g.sys_prev = sys;
                if let Some(r) = cgroups {
                    let busy = g.sys_cpu * f64::from(self.cores);
                    if let Some(now) = g.machine.sample(&r, busy, dt) {
                        g.machine_shown = machine::shown(now, self.cores, percent);
                        machine_quota = Some(g.machine_shown.quota);
                    }
                } else {
                    g.machine = machine::Monitor::default();
                    g.machine_shown = machine::Shown::default();
                }
                let extra = compile_server_work(&mut g, &snap);
                let mut jobs = Vec::new();
                let mut total = 0.0;
                for (id, l) in &mut g.active {
                    let Some(pid) = l.pid else { continue };
                    let s =
                        l.tracker
                            .sample(&snap, pid, extra.get(id).map_or(&[], Vec::as_slice), dt);
                    l.cores = s.cores;
                    l.recent.push(s.cores, now_ms());
                    l.rss = s.rss;
                    l.procs = s.procs;
                    l.job.peak_rss = l.job.peak_rss.max(s.rss);
                    l.job.compile_server_cpu_s += s.extra_ticks as f64 / procstat::CLK_TCK;
                    total += s.cores;
                    jobs.push(LiveJob {
                        id: *id,
                        cores: s.cores,
                        rss: s.rss,
                        procs: s.procs as u32,
                        units: s
                            .units
                            .iter()
                            .take(MAX_UNITS)
                            .map(|u| Unit {
                                kind: u.activity.kind.to_string(),
                                name: u.activity.name.clone(),
                                cores: u.cores,
                                secs: u.secs,
                            })
                            .collect(),
                        units_seen: s.units_seen as u32,
                    });
                }
                g.job_cores = total;
                let mut managed: HashSet<i32> = HashSet::new();
                for l in g.active.values() {
                    if let Some(pid) = l.pid {
                        managed.extend(snap.tree(pid).iter().map(|p| p.pid));
                    }
                }
                for procs in extra.values() {
                    managed.extend(procs.iter().map(|p| p.pid));
                }
                // The compile cache servers outside every job; their
                // compilers that carry a job's tag are in `managed` and
                // count for the pool, not twice.
                let cache = census::compile_cache_pids(&snap, COMPILE_SERVERS, &managed);
                let sample = g.census.sample(&snap, &managed, &cache, dt);
                if primed {
                    g.host_busy.push(sample.parts(), now_ms());
                }
                primed = true;
                let used = self.pool.limit().saturating_sub(self.pool.free());
                let waiting = self.pool.waiting();
                g.window.add(now_ms(), &sample, used, waiting);
                if g.window.len() >= CENSUS_WINDOW {
                    let line = g.window.flush();
                    if let Ok(mut b) = serde_json::to_vec(&line) {
                        b.push(b'\n');
                        let _ = g.census_log.write_all(&b);
                    }
                }
                for id in sample.sessions.keys() {
                    if !id.is_empty()
                        && !g.titles.contains_key(id)
                        && g.title_pending.insert(id.clone())
                    {
                        new_ids.push(id.clone());
                    }
                }
                let mut census = census::view(&sample, &g.titles);
                census.recommended_tokens = g.controller.step(&census) as u32;
                census.unmanaged_smoothed = g.controller.unmanaged();
                g.window.recommend(census.recommended_tokens);
                g.last_census = census.clone();
                g.psi_cpu = sample.pressure.cpu;
                // Admission by share looks once a tick, with this sample.
                share_changed = self.share_step(&mut g, now_ms());
                let shares = self.shares_on().then_some(g.share_view);
                let m = g.machine_shown.clone();
                // Read before the literal: its guard would live to the end of
                // it, and `headroom_percent` and `call_apps` lock again.
                let quota = self.headroom.lock().expect("headroom lock").quota;
                Event::Tick {
                    shares,
                    cpu_quota_percent: quota,
                    headroom_base: base,
                    busy_cores: m.busy,
                    target_cores: m.target,
                    outside_cores: m.outside,
                    outside: m.owners,
                    quota_floor: m.floor,
                    over_target: m.over,
                    t: now_ms(),
                    tokens: self.cfg.tokens as u32,
                    limit: self.pool.limit() as u32,
                    headroom_percent: u32::from(self.headroom_percent()),
                    call_apps: self.call_apps(),
                    free: self.pool.free() as u32,
                    waiting: self.pool.waiting() as u32,
                    sys_cpu: g.sys_cpu,
                    job_cores: total,
                    jobs,
                    census,
                    upgrade: self
                        .upgrade
                        .lock()
                        .expect("upgrade lock")
                        .describe(Instant::now()),
                }
            };
            self.send(&event);
            for id in share_changed {
                self.publish(id);
            }
            if let Some(q) = machine_quota {
                self.plan_machine_quota(q);
            }
            for id in new_ids {
                let s = Arc::clone(&self);
                tokio::task::spawn_blocking(move || {
                    let title = census::session_title(&id);
                    let mut g = s.inner.lock().expect("server lock");
                    g.title_pending.remove(&id);
                    g.titles.insert(id, title);
                });
            }
        }
    }

    /// The `GET /metrics` exposition text.
    pub fn metrics_text(&self) -> String {
        let g = self.inner.lock().expect("server lock");
        let mut gauges = metrics::Gauges {
            tokens: self.cfg.tokens,
            free: self.pool.free(),
            waiting: self.pool.waiting(),
            restored: self.restored.load(Ordering::Relaxed),
            unaccounted: self.unaccounted.load(Ordering::Relaxed),
            job_cores: g.job_cores,
            sys_cpu: g.sys_cpu,
            census: g.last_census.clone(),
            ..metrics::Gauges::default()
        };
        for tc in toolchain::names() {
            gauges.queued.insert(tc.to_string(), 0);
            gauges.running.insert(tc.to_string(), 0);
        }
        for l in g.active.values() {
            let map = if l.job.state == JobState::Queued {
                &mut gauges.queued
            } else {
                &mut gauges.running
            };
            *map.entry(l.job.toolchain.clone()).or_default() += 1;
        }
        g.metrics.render(&gauges)
    }

    fn headroom_percent(&self) -> u8 {
        self.headroom.lock().expect("headroom lock").percent
    }

    /// The `GET /api/limits` answer.
    pub fn limits(&self) -> limits::View {
        let h = self.headroom.lock().expect("headroom lock").clone();
        let now = Instant::now();
        limits::View {
            headroom_percent: h.percent,
            cpu_quota_percent: h.quota,
            effective_tokens: self.pool.limit(),
            tokens: self.cfg.tokens,
            systemd: own_unit().is_some(),
            note: h.note,
            call_headroom_percent: h.call_percent,
            call: limits::CallView {
                active: h.call.active(),
                apps: h.call.apps().to_vec(),
                base_percent: if h.call.active() {
                    h.call.base()
                } else {
                    h.percent
                },
                manual: h.call.is_manual(),
                ends_in_s: h.call.ends_in(now, self.cfg.call_off_after),
                note: h.call_note,
            },
            headroom_base: h.base,
        }
    }

    /// Applications in a call while call mode is on; empty otherwise.
    fn call_apps(&self) -> Vec<String> {
        let h = self.headroom.lock().expect("headroom lock");
        if h.call.active() {
            h.call.apps().to_vec()
        } else {
            Vec::new()
        }
    }

    /// Sets the headroom by hand (`slot headroom`, the UI slider): saved, and
    /// during a call it stays when the call ends.
    pub async fn set_headroom(self: Arc<Self>, percent: u8) -> limits::View {
        self.headroom.lock().expect("headroom lock").call.manual();
        self.apply_headroom(percent, true).await
    }

    /// Applies a `PUT /api/limits` body: the base first, then the call
    /// headroom, then the headroom.
    pub async fn update_limits(self: Arc<Self>, req: limits::Request) -> limits::View {
        if let Some(b) = req.headroom_base {
            let changed = {
                let mut h = self.headroom.lock().expect("headroom lock");
                std::mem::replace(&mut h.base, b) != b
            };
            self.save_limits();
            if changed && req.headroom_percent.is_none() {
                let p = self.headroom_percent();
                self.apply_headroom(p, false).await;
            }
        }
        if let Some(c) = req.call_headroom_percent {
            let c = c.min(limits::MAX_HEADROOM);
            let action = {
                let mut h = self.headroom.lock().expect("headroom lock");
                h.call_percent = c;
                h.call_saved = Some(c);
                h.call.retarget(c)
            };
            self.save_limits();
            match action {
                call::Action::Raise(p) => {
                    self.apply_headroom(p, false).await;
                }
                call::Action::Restore(p) => {
                    self.apply_headroom(p, true).await;
                }
                call::Action::Keep => {}
            }
        }
        match req.headroom_percent {
            Some(p) => Arc::clone(&self).set_headroom(p).await,
            None => self.limits(),
        }
    }

    fn save_limits(&self) {
        let run_limit = *self.run_limit.lock().expect("run limit lock");
        let job_parallel = *self.job_parallel.lock().expect("job parallel lock");
        let cpu = self.cpu_limits();
        let shares = *self.shares.lock().expect("shares lock");
        let floors = *self.disk_floors.lock().expect("disk floors lock");
        let saved = {
            let h = self.headroom.lock().expect("headroom lock");
            limits::Saved {
                headroom_percent: h.saved_percent,
                call_headroom_percent: h.call_saved,
                base: h.base,
                run_limit_s: run_limit.run_limit_s,
                run_limit_max_s: run_limit.run_limit_max_s,
                job_parallel,
                cpu_busy_max: cpu.cpu_busy_max,
                cpu_busy_floor: cpu.cpu_busy_floor,
                cpu_pressure_max: cpu.cpu_pressure_max,
                admission: shares.mode,
                share_floor: shares.floor,
                share_max: shares.max,
                share_pressure_max: shares.pressure_max,
                share_min_budget: shares.min_budget,
                evict_below_gb: *self.evict_below.lock().expect("evict below lock"),
                evict_idle_s: *self.evict_idle.lock().expect("evict idle lock"),
                min_free_disk_gb: floors.min_free_disk_gb,
                min_free_disk_light_gb: floors.min_free_disk_light_gb,
            }
        };
        if let Err(e) = limits::save(&self.cfg.state_dir, saved) {
            eprintln!("slot: save {}: {e}", limits::FILE);
        }
    }

    /// The level a queued job of `repo` that asked for `own` and queued at
    /// `enqueued_ms` is ordered by now, and whether it was promoted. A
    /// warm-up is `low` whatever a rule says, and never promoted.
    fn level_of(
        &self,
        repo: &str,
        own: Option<Priority>,
        enqueued_ms: i64,
        warm: bool,
    ) -> (Priority, bool) {
        if warm {
            return (Priority::Low, false);
        }
        let now = (self.cfg.clock)();
        let waited = Duration::from_millis(u64::try_from(now - enqueued_ms).unwrap_or(0));
        let table = self.priority.lock().expect("priority lock");
        let promote_after = table.promote_after(self.cfg.promote_after);
        priority::level(&table.rules, repo, own, waited, promote_after)
    }

    /// The place inside its level of queued job `job`: whether later jobs
    /// of its level may still pass it (it has waited less than
    /// `--pass-for` since `enqueued_ms`), and whether it is short
    /// (`predicted_ms`). A job the pool already serves as one that may no
    /// longer be passed (`queue_class` 0) stays so: the wait is read on a
    /// wall clock, which can step back.
    fn place_of(&self, job: &Job) -> jobserver::Place {
        if job.queue_class == Some(0) {
            return jobserver::Place::default();
        }
        let now = (self.cfg.clock)();
        let waited = Duration::from_millis(u64::try_from(now - job.enqueued_ms).unwrap_or(0));
        priority::place(job.predicted_ms, waited, self.cfg.pass_for)
    }

    /// The note that job `id`, queued for `waited`, stands at its place in
    /// the queue; `None` once its request left the queue.
    fn queue_note(&self, id: i64, waiter: &jobserver::Waiter, waited: Duration) -> Option<String> {
        let (place, queued) = self.pool.place(waiter)?;
        let s = waited.as_secs();
        let free = match self.pool.shares() {
            Some(room) => format!("{:.1} CPUs free", room.free.max(0.0)),
            None => format!("{} slot(s) free", self.pool.free()),
        };
        Some(format!(
            "slot: job {id} still queued after {}m {:02}s: place {place} of {queued}, {free}",
            s / 60,
            s % 60
        ))
    }

    /// The level job `id` is queued at.
    fn queued_level(&self, id: i64) -> Priority {
        let g = self.inner.lock().expect("server lock");
        g.active
            .get(&id)
            .map_or(Priority::Normal, |l| l.job.priority)
    }

    /// Recomputes the level and the place of every queued job from the
    /// rules, its prediction and its wait, and reorders the pool's queue to
    /// match: the place changes without any event once a job has waited
    /// `--pass-for`. Then takes the slots each queued job has collected and
    /// whether it was moved ahead into its record.
    /// A queued job of a repository over its fair share of the CPUs
    /// ([`priority::over_share`]) stands behind the others of its level.
    fn rerank(&self) {
        let changed: Vec<i64> = {
            let mut g = self.inner.lock().expect("server lock");
            let uses: Vec<priority::JobUse<'_>> = g
                .active
                .values()
                .filter(|l| matches!(l.job.state, JobState::Queued | JobState::Running))
                .map(|l| priority::JobUse {
                    repo: &l.job.repo,
                    queued: l.job.state == JobState::Queued,
                    cores: l.cores,
                })
                .collect();
            let over = priority::over_share(&uses, f64::from(self.cores));
            drop(uses);
            let queued: Vec<(i64, String, Option<Priority>, i64, bool)> = g
                .active
                .values()
                .filter(|l| l.job.state == JobState::Queued)
                .map(|l| {
                    (
                        l.job.id,
                        l.job.repo.clone(),
                        l.req.as_ref().and_then(|r| r.priority),
                        l.job.enqueued_ms,
                        l.job.warm,
                    )
                })
                .collect();
            let mut changed = Vec::new();
            for (id, repo, own, enqueued_ms, warm) in queued {
                let (level, promoted) = self.level_of(&repo, own, enqueued_ms, warm);
                let Some(l) = g.active.get_mut(&id) else {
                    continue;
                };
                let share = over.get(&repo);
                if let Some(w) = &l.waiter {
                    let place = jobserver::Place {
                        behind: share.is_some(),
                        ..self.place_of(&l.job)
                    };
                    self.pool.set_place(w, level, place);
                }
                let (collected, ahead, class) = Self::queue_marks(l);
                let round = |x: f64| (x * 10.0).round() / 10.0;
                let repo_cpus = share.map(|s| round(s.used));
                let repo_fair_cpus = share.map(|s| round(s.fair));
                if (
                    l.job.priority,
                    l.job.promoted,
                    l.job.collected,
                    l.job.ahead,
                    l.job.queue_class,
                    l.job.repo_cpus,
                    l.job.repo_fair_cpus,
                ) != (
                    level,
                    promoted,
                    collected,
                    ahead,
                    class,
                    repo_cpus,
                    repo_fair_cpus,
                ) {
                    l.job.repo_cpus = repo_cpus;
                    l.job.repo_fair_cpus = repo_fair_cpus;
                    l.job.priority = level;
                    l.job.promoted = promoted;
                    l.job.collected = collected;
                    l.job.ahead = ahead;
                    l.job.queue_class = class;
                    changed.push(id);
                }
            }
            changed
        };
        for id in changed {
            self.publish(id);
        }
    }

    /// The slots a queued job has collected in the pool's queue, whether it
    /// was moved ahead there, and its class there. A job that waits outside
    /// the queue (for memory, disk or its target directory) collects none
    /// and keeps the class it had.
    fn queue_marks(l: &Live) -> (u32, bool, Option<u8>) {
        match &l.waiter {
            Some(w) => (
                u32::try_from(w.held()).unwrap_or(u32::MAX),
                l.job.ahead || w.ahead(),
                Some(w.class()),
            ),
            None => (0, l.job.ahead, l.job.queue_class),
        }
    }

    /// Every second: promotes queued jobs that waited past the promotion
    /// delay, makes those that waited `--pass-for` unpassable, and shows
    /// the slots queued jobs collected.
    async fn priority_watch(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.rerank();
        }
    }

    /// The priority rules and the promotion delay in force, as
    /// `GET /api/priority` answers.
    pub fn priority_view(&self) -> priority::View {
        let table = self.priority.lock().expect("priority lock");
        priority::View {
            rules: table.rules.clone(),
            promote_after_s: table.promote_after(self.cfg.promote_after).as_secs(),
        }
    }

    /// Sets or removes a priority rule (`slot priority set|unset`), sets the
    /// promotion delay (`slot priority promote-after`), saves both and
    /// re-ranks the queued jobs.
    pub fn set_priority(&self, req: &priority::Request) -> Result<priority::View, String> {
        if let Some(why) = req.refused() {
            return Err(why.into());
        }
        let saved = {
            let mut table = self.priority.lock().expect("priority lock");
            let mut changed = false;
            if let Some(pattern) = &req.pattern {
                changed |= priority::set(&mut table.rules, pattern.trim(), req.level);
            }
            if let Some(to) = req.promote_after_s {
                changed |= table.set_promote_after(to);
            }
            changed.then(|| table.clone())
        };
        if let Some(table) = saved {
            if let Err(e) = priority::save(&self.cfg.state_dir, &table) {
                eprintln!("slot: save {}: {e}", priority::FILE);
            }
            self.rerank();
            // The nodes take the change at once, not at the next poll.
            if let Some(pattern) = req.pattern.as_deref().map(str::trim) {
                nodes::send_rules(self.remotes.rule_removed(pattern, req.level.is_none()));
            }
            nodes::send_rules(self.remotes.rule_pushes(&table.rules));
        }
        Ok(self.priority_view())
    }

    /// The run-time limit and the most a job may name, as
    /// `GET /api/run-limit` answers.
    pub fn run_limit_view(&self) -> run_limit::View {
        self.run_limit.lock().expect("run limit lock").view()
    }

    /// Sets the run-time limit, the most a job may name, or both (`slot
    /// run-limit`) and saves them. Jobs that start afterwards get the new
    /// limit; a running job keeps the one it started with.
    pub fn set_run_limit(&self, req: &run_limit::Request) -> Result<run_limit::View, String> {
        let view = {
            let mut limits = self.run_limit.lock().expect("run limit lock");
            *limits = limits.changed(req)?;
            limits.view()
        };
        self.save_limits();
        Ok(view)
    }

    /// The limit on build processes per job, as `GET /api/job-parallel`
    /// answers.
    pub fn job_parallel_view(&self) -> job_parallel::View {
        job_parallel::View {
            job_parallel: *self.job_parallel.lock().expect("job parallel lock"),
        }
    }

    /// Sets or clears the limit on build processes per job (`slot
    /// job-parallel`) and saves it. Jobs that start afterwards get the new
    /// environment; a running job keeps the one it started with.
    pub fn set_job_parallel(
        &self,
        req: &job_parallel::Request,
    ) -> Result<job_parallel::View, String> {
        let to = req.setting()?;
        *self.job_parallel.lock().expect("job parallel lock") = to;
        self.save_limits();
        Ok(self.job_parallel_view())
    }

    /// The eviction mark and the idle keep in force and where they come
    /// from, as `GET /api/evict-below` answers.
    pub fn evict_below_view(&self) -> crate::evict::BelowView {
        crate::evict::BelowView::of(
            *self.evict_below.lock().expect("evict below lock"),
            self.cfg.evict.floor,
            self.admission_limits().min_free_disk,
        )
        .with_idle(
            *self.evict_idle.lock().expect("evict idle lock"),
            self.cfg.evict.min_idle,
        )
    }

    /// Sets or forgets the eviction mark and the idle keep (`slot
    /// evict-below`), the ones the request names, saves them and makes
    /// eviction look at once.
    pub fn set_evict_below(
        &self,
        req: &crate::evict::BelowRequest,
    ) -> Result<crate::evict::BelowView, String> {
        let req = req.checked()?;
        if let Some(to) = req.evict_below_gb {
            *self.evict_below.lock().expect("evict below lock") = to;
        }
        if let Some(to) = req.evict_idle_s {
            *self.evict_idle.lock().expect("evict idle lock") = to;
        }
        self.save_limits();
        self.evict_set.notify_one();
        Ok(self.evict_below_view())
    }

    /// The admission limits in force: the serve options with the disk
    /// floors `slot min-free-disk` set. Read at every admission decision
    /// and eviction look, so a new floor needs no reload.
    fn admission_limits(&self) -> admission::Limits {
        self.disk_floors
            .lock()
            .expect("disk floors lock")
            .in_force(self.cfg.admission)
    }

    /// The disk floors in force and where they come from, as `GET
    /// /api/min-free-disk` answers.
    pub fn min_free_disk_view(&self) -> crate::min_free_disk::View {
        crate::min_free_disk::View::of(
            *self.disk_floors.lock().expect("disk floors lock"),
            self.cfg.admission,
        )
    }

    /// Sets or forgets the disk floors (`slot min-free-disk`), the ones the
    /// request names, and saves them. A held job looks again at its next
    /// poll; eviction looks at once, since its mark follows the floor.
    pub fn set_min_free_disk(
        &self,
        req: &crate::min_free_disk::Request,
    ) -> Result<crate::min_free_disk::View, String> {
        let req = req.checked()?;
        {
            let mut floors = self.disk_floors.lock().expect("disk floors lock");
            *floors = floors.apply(req);
        }
        self.save_limits();
        self.evict_set.notify_one();
        Ok(self.min_free_disk_view())
    }

    /// `slot history reset` (`POST /api/history-reset`): drops the peak
    /// memory samples of the commands `req` names
    /// ([`admission::History::reset_peaks`]) and estimates their queued and
    /// running jobs again. The reset is written to the job log first, which
    /// the next start and reload replay; when that write fails nothing is
    /// dropped, since a restart would undo it.
    pub fn reset_history(
        &self,
        req: &crate::history_reset::Request,
    ) -> Result<crate::history_reset::Answer, String> {
        use crate::history_reset::{Answer, Estimated, KEEP, Line, Reset};
        req.checked()?;
        let argv = req.argv.as_deref();
        let mut g = self.inner.lock().expect("server lock");
        let would = g.memory.peak_samples(&req.repo, argv);
        let reset = Reset {
            at_ms: now_ms(),
            repo: req.repo.clone(),
            argv: req.argv.clone(),
            client: req.client.clone(),
            session: req.session.clone(),
            samples: would.samples,
            commands: would.commands,
            toolchain_samples: would.toolchain_samples,
        };
        let mut line = serde_json::to_vec(&Line {
            history_reset: reset.clone(),
        })
        .map_err(|e| format!("slot: {e}"))?;
        line.push(b'\n');
        g.log.write_all(&line).map_err(|e| {
            format!("slot: the job log could not keep the reset ({e}); nothing was dropped")
        })?;
        let inner = &mut *g;
        inner.memory.reset_peaks(&req.repo, argv);
        let mut jobs = Vec::new();
        for (id, l) in &mut inner.active {
            if l.job.repo != req.repo || argv.is_some_and(|a| a != l.job.argv.as_slice()) {
                continue;
            }
            l.expect = inner
                .memory
                .estimate(&l.job.repo, &l.job.argv, &l.job.toolchain);
            jobs.push(Estimated {
                id: *id,
                queued: l.job.state == JobState::Queued,
                expected: l.expect.bytes,
                source: l.expect.source(&l.job.repo, &l.job.argv, &l.job.toolchain),
            });
        }
        inner.resets.push_back(reset.clone());
        if inner.resets.len() > KEEP {
            inner.resets.pop_front();
        }
        drop(g);
        eprintln!(
            "slot: history reset of {}: {} peak samples of {} commands and {} toolchain samples dropped, by {}",
            reset.what(),
            reset.samples,
            reset.commands,
            reset.toolchain_samples,
            reset.who()
        );
        Ok(Answer {
            host: self.host.clone(),
            reset,
            jobs,
        })
    }

    /// The mark and the floor of the CPU limit in force.
    fn cpu_limits(&self) -> cpu_limit::Limits {
        *self.cpu_limit.lock().expect("cpu limit lock")
    }

    /// The CPU limit, the host's busy CPUs and the jobs held for them, as
    /// `GET /api/cpu-limit` answers.
    pub fn cpu_limit_view(&self) -> cpu_limit::View {
        let limits = self.cpu_limits();
        let g = self.inner.lock().expect("server lock");
        let parts = match self.cpu_figure(&g, now_ms()) {
            cpu_limit::Figure::Busy(p) => Some(p),
            cpu_limit::Figure::Pending | cpu_limit::Figure::Unknown => None,
        };
        let held = g
            .active
            .values()
            .filter(|l| l.cpu_wait && !l.job.wait_reason.is_empty())
            .count();
        limits.view(self.cores, parts, held, Some(self.cpu_pressure(&g)))
    }

    /// CPU pressure of the host (`some avg10`, percent) as the census
    /// sampler last read it, or [`Config::cpu_pressure`] in tests.
    fn cpu_pressure(&self, g: &Inner) -> f64 {
        self.cfg.cpu_pressure.map_or(g.psi_cpu, |read| read())
    }

    /// Sets the CPU mark, the floor or the pressure mark, or switches the
    /// CPU limit off (`slot cpu-limit`), and saves them. A queued job is
    /// weighed against the new values the next time it looks
    /// ([`Config::resource_poll`]).
    pub fn set_cpu_limit(&self, req: &cpu_limit::Request) -> Result<cpu_limit::View, String> {
        {
            let mut limits = self.cpu_limit.lock().expect("cpu limit lock");
            *limits = limits.changed(req)?;
        }
        self.save_limits();
        Ok(self.cpu_limit_view())
    }

    /// Whether admission is by share.
    fn shares_on(&self) -> bool {
        self.shares.lock().expect("shares lock").mode == crate::shares::Mode::Shares
    }

    /// The most the budget of admission by share may reach: the pool's CPU
    /// quota where one is set, else the host's CPUs less the headroom.
    fn share_cap(&self) -> f64 {
        let (percent, quota) = {
            let h = self.headroom.lock().expect("headroom lock");
            (h.percent.min(limits::MAX_HEADROOM), h.quota)
        };
        let cores = f64::from(self.cores);
        let by_headroom = cores * f64::from(100 - percent) / 100.0;
        quota
            .map_or(by_headroom, |q| (f64::from(q) / 100.0).min(cores))
            .max(crate::shares::MIN_BUDGET)
    }

    /// Tokens that circulate with `percent` headroom: the pool less the
    /// headroom, and by share no more than the budget's CPUs. By share the
    /// build processes inside jobs are then bound to one per running job
    /// (each job's implicit token, which is in no FIFO) plus the budget's
    /// tokens.
    fn circulating(&self, percent: u8) -> usize {
        let by_headroom = limits::effective_tokens(self.cfg.tokens, percent);
        if !self.shares_on() {
            return by_headroom;
        }
        let budget = self.inner.lock().expect("server lock").budget.value();
        by_headroom.min(budget_tokens(budget))
    }

    /// The most share a job may ask for now: by share the budget as it is
    /// and the slots in circulation, never over [`Server::share_cap`].
    fn share_ask_cap(&self) -> f64 {
        let cap = self.share_cap();
        if !self.shares_on() {
            return cap;
        }
        let budget = self.inner.lock().expect("server lock").budget.value();
        cap.min(budget)
            .min(self.pool.limit() as f64)
            .max(crate::shares::MIN_SHARE)
    }

    /// The `GET /api/admission` answer.
    pub fn admission_view(&self) -> crate::shares::View {
        let settings = *self.shares.lock().expect("shares lock");
        let g = self.inner.lock().expect("server lock");
        if settings.mode == crate::shares::Mode::Shares
            && g.share_view.admission == crate::shares::Mode::Shares
        {
            crate::shares::View {
                floor: settings.floor(),
                max: settings.max(),
                pressure_max: settings.pressure_max(),
                ..g.share_view
            }
        } else {
            settings.view(self.cores)
        }
    }

    /// Puts the saved admission in force at once: the budget from the
    /// cap, and by share the pool's room and the FIFO's tokens, so no job
    /// is admitted by slots before the sampler's first look. Called when
    /// the daemon starts and once a handover's running jobs are in the
    /// table.
    fn apply_saved_admission(&self) {
        let changed = {
            let mut g = self.inner.lock().expect("server lock");
            if g.share_last_ms.is_none() {
                g.budget = crate::shares::Budget::new(self.cores, self.share_cap());
            }
            if !self.shares_on() {
                return;
            }
            self.share_step(&mut g, now_ms())
        };
        for id in changed {
            self.publish(id);
        }
    }

    /// Switches admission between slots and shares, or sets its bounds or
    /// its pressure mark (`slot admission`), saves them and looks at once.
    /// Switching to shares starts the budget anew.
    pub fn set_admission(
        &self,
        req: &crate::shares::Request,
    ) -> Result<crate::shares::View, String> {
        let switched_on = {
            let mut s = self.shares.lock().expect("shares lock");
            let next = s.changed(req)?;
            let on =
                s.mode == crate::shares::Mode::Slots && next.mode == crate::shares::Mode::Shares;
            *s = next;
            on
        };
        self.save_limits();
        let changed = {
            let mut g = self.inner.lock().expect("server lock");
            if switched_on {
                g.budget = crate::shares::Budget::new(self.cores, self.share_cap());
            }
            self.share_step(&mut g, now_ms())
        };
        for id in changed {
            self.publish(id);
        }
        Ok(self.admission_view())
    }

    /// The busy CPUs of the pool and the compile cache over the last
    /// `n` samples, as admission by share reads them.
    fn cpu_figure_last(&self, g: &Inner, now: i64, n: usize) -> cpu_limit::Figure {
        if let Some(read) = self.cfg.cpu_busy {
            return read().map_or(cpu_limit::Figure::Unknown, cpu_limit::Figure::Busy);
        }
        match g.host_busy.mean_last(now, n) {
            Some(parts) => cpu_limit::Figure::Busy(parts),
            None => cpu_limit::Figure::Unknown,
        }
    }

    /// Admission by share, once a tick and after a change of its settings.
    ///
    /// By share: moves the budget, computes the free share from the census
    /// and the jobs ([`crate::shares::room`]), hands it to the pool, sets
    /// the tokens in circulation to the budget and tells each job queued
    /// in the pool why it waits; a running job's used share and what it
    /// lent go into its record. By slots: hands the queue back to the
    /// pool's tokens once. Called under the server lock (`g`). Returns the
    /// jobs whose record changed.
    fn share_step(&self, g: &mut Inner, now: i64) -> Vec<i64> {
        use crate::shares::{self, Mode};
        let settings = *self.shares.lock().expect("shares lock");
        let mut changed = Vec::new();
        if settings.mode == Mode::Slots {
            // A job that started by share holds no slot. Until it ends one
            // token for it stays held back, so the pool does not run its
            // whole FIFO beside it.
            let owed = g
                .active
                .values()
                .filter(|l| l.started() && l.held == 0 && l.job.admission == Mode::Shares)
                .count();
            self.pool.set_owed(owed);
            if self.pool.shares().is_some() {
                self.pool.set_shares(None);
                self.pool
                    .set_limit(self.circulating(self.headroom_percent()));
                for (id, l) in &mut g.active {
                    // A job in the pool's queue has no reason of its own
                    // by slots.
                    let queued = l.waiter.is_some() && !l.job.wait_reason.is_empty();
                    if queued {
                        crate::waits::clear(&mut l.job, &mut l.holding, now);
                    }
                    // A job that started by share keeps its share: it is
                    // counted and charged by share until it ends.
                    let by_share = l.started() && l.job.admission == Mode::Shares;
                    let dropped = !by_share && l.job.share.take().is_some();
                    if dropped {
                        l.job.share_used = None;
                    }
                    if dropped || queued {
                        changed.push(*id);
                    }
                }
            }
            g.share_view = settings.view(self.cores);
            g.share_last_ms = None;
            return changed;
        }
        self.pool.set_owed(0);
        let cap = self.share_cap();
        // The budget falls no lower than the setting, nor than the CPUs
        // the floor's jobs (the oldest running ones) asked for.
        let mut started: Vec<(i64, f64)> = g
            .active
            .iter()
            .filter(|(_, l)| l.started())
            .map(|(id, l)| (*id, l.share))
            .collect();
        started.sort_by_key(|s| s.0);
        let floor_cpus: f64 = started.iter().take(settings.floor()).map(|s| s.1).sum();
        let lower = settings.min_budget(self.cores).max(floor_cpus);
        let budget = g.budget.step(now, cap, lower);
        // Without a figure (the first look after a start or a reload, a
        // sampler late by more than its staleness) every running job
        // counts with its whole share, as one that just started.
        let (busy, known) = match self.cpu_figure_last(g, now, shares::WINDOW_S) {
            cpu_limit::Figure::Busy(p) => (p.counted(), true),
            cpu_limit::Figure::Pending | cpu_limit::Figure::Unknown => (0.0, false),
        };
        let dt = g
            .share_last_ms
            .map_or(0.0, |t| (now - t).max(0) as f64 / 1000.0);
        g.share_last_ms = Some(now);
        let mut jobs = Vec::new();
        for (id, l) in &mut g.active {
            let share = round2(l.share);
            if l.job.share != Some(share) {
                l.job.share = Some(share);
                changed.push(*id);
            }
            if l.started() && !known {
                jobs.push(shares::Running {
                    share: l.share,
                    shown: 0.0,
                    young: true,
                    idle: false,
                });
            } else if l.started() {
                let shown = l.recent.share(shares::WINDOW_S);
                let idle =
                    l.pid.is_some() && l.recent.idle(shares::IDLE_SAMPLES, shares::IDLE_CORES);
                let young = l.pid.is_none() || now - l.job.started_ms < shares::START_MS;
                if l.pid.is_some() {
                    l.job.share_used = Some(round2(shown));
                }
                if idle {
                    l.job.lent_s += (l.share - shown).max(0.0) * dt;
                }
                jobs.push(shares::Running {
                    share: l.share,
                    shown,
                    young,
                    idle,
                });
            } else if l.waiter.as_ref().is_some_and(WaiterHandle::granted) {
                // Let through by the pool, not claimed yet.
                jobs.push(shares::Running {
                    share: l.share,
                    shown: 0.0,
                    young: true,
                    idle: false,
                });
            }
        }
        let room = shares::room(budget, busy, &jobs);
        let pressure = self.cpu_pressure(g);
        let braking = pressure > settings.pressure_max();
        self.pool.set_shares(Some(jobserver::ShareRoom {
            free: room.free,
            running: jobs.len(),
            floor: settings.floor(),
            max: settings.max(),
            brake: braking,
        }));
        // The FIFO's tokens bound the build processes inside the jobs:
        // as many as the budget has CPUs.
        let limit = limits::effective_tokens(self.cfg.tokens, self.headroom_percent())
            .min(budget_tokens(budget));
        if self.pool.limit() != limit {
            self.pool.set_limit(limit);
        }
        let left = self.pool.shares().unwrap_or_default();
        g.share_view = shares::View {
            admission: Mode::Shares,
            floor: settings.floor(),
            max: settings.max(),
            pressure_max: settings.pressure_max(),
            cpus: self.cores,
            budget,
            cap,
            min_budget: lower.min(cap),
            free: room.free,
            busy,
            starting: room.starting,
            running: left.running,
            idle: room.idle,
            lent: room.lent,
            pressure,
            braking,
        };
        for (id, l) in &mut g.active {
            let Some(w) = &l.waiter else { continue };
            if w.granted() {
                continue;
            }
            let reason = share_wait(
                l.share,
                predicted_short(l.job.predicted_ms),
                &left,
                &g.share_view,
            );
            if crate::waits::set(
                &mut l.job,
                &mut l.holding,
                crate::waits::SHARE,
                &reason,
                now,
            ) {
                changed.push(*id);
            }
        }
        changed.sort_unstable();
        changed.dedup();
        changed
    }

    /// CPUs a job of `repo` that runs `argv` is expected to use: what its
    /// earlier runs used, at most the host's CPUs; 1 without history.
    fn expected_cores(&self, history: &admission::History, repo: &str, argv: &[String]) -> f64 {
        history
            .expected_cores(repo, argv)
            .unwrap_or(cpu_limit::DEFAULT_CORES)
            .min(f64::from(self.cores))
    }

    /// The width of remote job `id` as it starts ([`crate::width`]),
    /// written into its record: the host's free CPUs by the CPU limit's
    /// figure (the last system sample while it has none), split over the
    /// jobs that got a width in the last seconds. Under the server lock, so
    /// two jobs that start at once count each other.
    fn job_width(&self, id: i64) -> usize {
        let now = now_ms();
        let cores = f64::from(self.cores);
        let mut g = self.inner.lock().expect("server lock");
        let busy = match self.cpu_figure(&g, now) {
            cpu_limit::Figure::Busy(parts) => parts.host(),
            cpu_limit::Figure::Pending | cpu_limit::Figure::Unknown => g.sys_cpu * cores,
        };
        let recent = g.starts.record(now);
        let w = crate::width::width(self.cores, cores - busy, recent);
        if let Some(l) = g.active.get_mut(&id) {
            l.job.width = u32::try_from(w).ok();
        }
        w
    }

    /// The host's busy CPUs as the CPU limit reads them: the mean of the
    /// census sampler's last samples, in the parts pool, compile cache and
    /// outside ([`census::Sample::parts`]). No scan of its own.
    fn cpu_figure(&self, g: &Inner, now: i64) -> cpu_limit::Figure {
        if let Some(read) = self.cfg.cpu_busy {
            return read().map_or(cpu_limit::Figure::Unknown, cpu_limit::Figure::Busy);
        }
        match g.host_busy.mean(now) {
            Some(parts) => cpu_limit::Figure::Busy(parts),
            None if now - self.born_ms < cpu_limit::GRACE_MS => cpu_limit::Figure::Pending,
            None => cpu_limit::Figure::Unknown,
        }
    }

    /// Whether the CPU limit holds queued job `id` now. Called under the
    /// server lock (`g`), so the jobs that claimed their slots a moment ago
    /// are counted.
    fn cpu_verdict(
        &self,
        g: &Inner,
        limits: cpu_limit::Limits,
        id: i64,
        now: i64,
    ) -> cpu_limit::Verdict {
        if limits.cpu_busy_max.is_none() {
            return cpu_limit::Verdict::Free;
        }
        let Some(me) = g.active.get(&id) else {
            return cpu_limit::Verdict::Free;
        };
        let mut load = cpu_limit::Load {
            figure: self.cpu_figure(g, now),
            cpus: self.cores,
            running: 0,
            starting: 0.0,
            ahead: 0.0,
            held_ms: me.cpu_wait_since.map(|since| now - since),
            pressure: self.cpu_pressure(g),
        };
        let window = g.host_busy.len();
        let mine = (me.job.priority, id);
        for (other, l) in &g.active {
            if *other == id {
                continue;
            }
            if l.started() {
                load.running += 1;
                if l.pid.is_none() || now - l.job.started_ms < cpu_limit::STARTING_MS {
                    load.starting += (l.expect_cores - l.recent.share(window)).max(0.0);
                }
            } else if l.cpu_wait && (l.job.priority, *other) < mine {
                load.ahead += l.expect_cores;
            }
        }
        let v = cpu_limit::verdict(limits, &load, self.cfg.cpu_hold_max);
        // A job predicted short is not held: it would add little load for
        // a short time.
        if v != cpu_limit::Verdict::Free
            && let Some(ms) = me.job.predicted_ms.filter(|&ms| ms <= cpu_limit::PASS_MS)
        {
            return cpu_limit::Verdict::Short(ms);
        }
        // Jobs that reach the bound together start one by one.
        let gap = i64::try_from(self.cfg.cpu_bound_gap.as_millis()).unwrap_or(i64::MAX);
        if v == cpu_limit::Verdict::Overdue && now - g.cpu_bound_ms < gap {
            return cpu_limit::Verdict::Held(format!(
                "host busy: held as long as a job is; one such job starts every {} s",
                (gap + 999) / 1000
            ));
        }
        v
    }

    /// Job `id` starts although the host is busier than the mark: it was
    /// held for the host's CPUs as long as a job is ([`Config::cpu_hold_max`]).
    fn cpu_hold_ran_out(&self, id: i64, tx: &mpsc::UnboundedSender<Frame>) {
        let now = now_ms();
        let held_ms = {
            let g = self.inner.lock().expect("server lock");
            g.active
                .get(&id)
                .and_then(|l| l.cpu_wait_since)
                .map_or(0, |since| now - since)
        };
        let msg = format!(
            "slot: job {id} was held {} for the host's CPUs, as long as a job is: it starts",
            run_limit::text(u64::try_from(held_ms / 1000).unwrap_or(0))
        );
        eprintln!("{msg}");
        let _ = tx.send(Frame::Info { msg });
        self.census_event(&serde_json::json!({
            "t": now,
            "event": "cpu_hold_bound",
            "job": id,
            "held_ms": held_ms,
        }));
    }

    /// Job `id` starts although the host is busier than the mark: its
    /// command is predicted to run `predicted_ms`, at most
    /// [`cpu_limit::PASS_MS`].
    fn cpu_hold_passed(&self, id: i64, predicted_ms: u64, tx: &mpsc::UnboundedSender<Frame>) {
        let msg = format!(
            "slot: job {id} is predicted to run {} s: it is not held for the host's CPUs",
            predicted_ms.div_ceil(1000)
        );
        let _ = tx.send(Frame::Info { msg });
        self.census_event(&serde_json::json!({
            "t": now_ms(),
            "event": "cpu_hold_short",
            "job": id,
            "predicted_ms": predicted_ms,
        }));
    }

    /// Marks every running job that ran past its limit as timed out and
    /// tells its supervisor, which ends it as `slot cancel` would: SIGTERM
    /// to the process group, SIGKILL 5 s later.
    fn end_overdue(&self) {
        let now = now_ms();
        let mut g = self.inner.lock().expect("server lock");
        if g.handing_over {
            return;
        }
        for l in g.active.values_mut() {
            let Some(limit) = l.job.limit_s else { continue };
            // Not a job that ended or is being cancelled already.
            if l.pid.is_none()
                || l.exited.is_some()
                || *l.overdue.borrow()
                || l.stop.as_ref().is_some_and(|s| *s.gone.borrow())
            {
                continue;
            }
            let limit_ms = i64::try_from(limit.saturating_mul(1000)).unwrap_or(i64::MAX);
            if now - l.job.started_ms >= limit_ms {
                l.job.timed_out = true;
                l.overdue.send_replace(true);
            }
        }
    }

    /// Every second: ends the running jobs that ran past their run-time
    /// limit.
    async fn run_limit_watch(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.end_overdue();
        }
    }

    /// Every 15 s, writes back jobserver tokens that a process took and
    /// never returned (a compiler killed by a cancel or a `timeout`), and
    /// takes out tokens beyond the pool size. The idle-time reconcile
    /// cannot do either on a pool that is never idle.
    ///
    /// The rule (`docs/design.md` § 21): never write back a token a live
    /// process may hold. See [`Server::token_pass`].
    async fn token_watch(self: Arc<Self>) {
        let mut tick = tokio::time::interval(self.cfg.token_watch);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut memo = TokenMemo::default();
        loop {
            tick.tick().await;
            self.token_pass(&mut memo).await;
            self.watch_passes.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Slots granted to running jobs, and with them the tokens the pool
    /// cannot place and those beyond its size. Read under the server lock,
    /// so a job that ends is counted either with its slots or without.
    fn token_count(&self) -> (usize, usize, usize) {
        let g = self.inner.lock().expect("server lock");
        let granted: usize = g.active.values().map(|l| l.held).sum();
        (
            granted,
            self.pool.missing(granted),
            self.pool.surplus(granted),
        )
    }

    /// Records the tokens that neither a job nor a live holder accounts
    /// for, and since when there are any.
    fn set_unaccounted(&self, n: usize) {
        self.unaccounted.store(n as u64, Ordering::Relaxed);
        if n == 0 {
            self.unaccounted_since.store(0, Ordering::Relaxed);
        } else {
            let _ = self.unaccounted_since.compare_exchange(
                0,
                now_ms(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
    }

    fn census_event(&self, line: &serde_json::Value) {
        let mut g = self.inner.lock().expect("server lock");
        if let Ok(mut b) = serde_json::to_vec(line) {
            b.push(b'\n');
            let _ = g.census_log.write_all(&b);
        }
    }

    /// One pass of [`Server::token_watch`].
    ///
    /// Lost tokens: the tokens the pool cannot place (not in the FIFO, not
    /// held back, not granted to a job, not gathered by a queued request)
    /// are with live processes that have the FIFO open, or lost. Each live
    /// holder counts for the most it can hold ([`jobserver::Holder::may_hold`]:
    /// an upper bound, so a slow holder and a holder whose children are
    /// clients of a compile server keep theirs); what is missing beyond
    /// that sum is the shortfall. The unplaced count is read before and
    /// after the walk over `/proc` and the smaller one counts, so a token
    /// given back meanwhile is not missing. The pass writes back the
    /// smaller of two shortfalls of passes in a row, so a token the reader
    /// thread is booking at that moment is not taken for lost.
    ///
    /// Surplus tokens: more tokens placed than the pool has, whatever live
    /// holders hold besides. The pass takes out the smaller of two such
    /// counts in a row.
    async fn token_pass(&self, memo: &mut TokenMemo) {
        let (granted, missing, surplus) = self.token_count();
        let take = memo.surplus.map_or(0, |prev| prev.min(surplus));
        memo.surplus = (surplus > 0 && take == 0).then_some(surplus);
        if take > 0 {
            self.pool.remove(take);
            self.removed.fetch_add(take as u64, Ordering::Relaxed);
            eprintln!(
                "slot: {take} jobserver token(s) more than the pool's {} were in circulation \
                 ({granted} granted to jobs): took them out",
                self.cfg.tokens
            );
            self.census_event(&serde_json::json!({
                "t": now_ms(),
                "event": "tokens_removed",
                "tokens": take,
                "granted": granted,
            }));
        }
        if missing == 0 {
            memo.short = None;
            self.set_unaccounted(0);
            return;
        }
        let path = self.pool.path().to_path_buf();
        let Ok(Some(holders)) =
            tokio::task::spawn_blocking(move || jobserver::holders(&path, std::process::id()))
                .await
        else {
            // Nothing is known about who holds tokens: no count, no action.
            memo.short = None;
            return;
        };
        let bound: usize = holders.iter().map(jobserver::Holder::may_hold).sum();
        let (granted, after, _) = self.token_count();
        let short = missing.min(after).saturating_sub(bound);
        let n = memo.short.map_or(0, |prev| prev.min(short));
        memo.short = (short > 0 && n == 0).then_some(short);
        self.set_unaccounted(short - n);
        if n == 0 {
            return;
        }
        self.pool.restore(n);
        self.restored.fetch_add(n as u64, Ordering::Relaxed);
        eprintln!(
            "slot: {n} jobserver token(s) were lost ({granted} granted to jobs, {} live \
             process(es) with the FIFO open hold at most {bound}, {} waiting): wrote them back",
            holders.len(),
            self.pool.waiting()
        );
        self.census_event(&serde_json::json!({
            "t": now_ms(),
            "event": "tokens_restored",
            "tokens": n,
            "granted": granted,
            "holders": holders.len(),
            "bound": bound,
        }));
    }

    /// Every 5 s, gives back the jobserver tokens an sccache server lost
    /// (see [`crate::sccache`]). Each refill goes to the journal and to the
    /// census log.
    async fn sccache_watch(self: Arc<Self>) {
        let dog = Arc::new(Mutex::new(crate::sccache::Watchdog::new(
            self.cores as usize,
        )));
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let d = Arc::clone(&dog);
            let Ok(pass) = tokio::task::spawn_blocking(move || {
                let snap = Snapshot::scan();
                d.lock().expect("watchdog lock").pass(&snap)
            })
            .await
            else {
                continue;
            };
            let now = now_ms();
            {
                let mut w = self.sccache.lock().expect("sccache lock");
                w.servers = pass.servers as u32;
                w.short = pass.short as u32;
                for r in &pass.refills {
                    w.refills += 1;
                    w.tokens += r.tokens as u32;
                    w.last_refill_ms = now;
                }
            }
            for r in &pass.refills {
                eprintln!(
                    "slot: sccache server {} (port {}) had no free token for 60 s with {} compile(s) \
                     running and {} client(s): wrote {} token(s) back",
                    r.pid, r.port, r.running, r.clients, r.tokens
                );
                let line = serde_json::json!({
                    "t": now,
                    "event": "sccache_refill",
                    "pid": r.pid,
                    "port": r.port,
                    "tokens": r.tokens,
                    "running": r.running,
                    "clients": r.clients,
                });
                let mut g = self.inner.lock().expect("server lock");
                if let Ok(mut b) = serde_json::to_vec(&line) {
                    b.push(b'\n');
                    let _ = g.census_log.write_all(&b);
                }
            }
        }
    }

    /// Once a minute, appends the counters of every running sccache server
    /// of this user to `cache.jsonl` in the state directory, one line each
    /// ([`crate::sccache::StatsLog`]). The file only grows, like the census
    /// log. A server that cannot be read is named once in the journal and
    /// skipped.
    async fn cache_stats_watch(self: Arc<Self>) {
        let path = self.cfg.state_dir.join("cache.jsonl");
        let mut file = match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!(
                    "slot: {}: {e}; sccache counters are not recorded",
                    path.display()
                );
                return;
            }
        };
        let log = Arc::new(Mutex::new(crate::sccache::StatsLog::continuing(&path)));
        let mut tick = tokio::time::interval(CACHE_STATS_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let l = Arc::clone(&log);
            let Ok(pass) = tokio::task::spawn_blocking(move || {
                let snap = Snapshot::scan();
                l.lock().expect("stats lock").pass(&snap, now_ms())
            })
            .await
            else {
                continue;
            };
            for e in &pass.errors {
                eprintln!("{e}");
            }
            let mut lines = Vec::new();
            for r in &pass.records {
                if let Ok(b) = serde_json::to_vec(r) {
                    lines.extend(b);
                    lines.push(b'\n');
                }
            }
            if !lines.is_empty() {
                let _ = file.write_all(&lines);
            }
        }
    }

    /// Waits while eviction deletes target directory `t`; false when the
    /// client went away first.
    async fn target_free(
        &self,
        t: &Path,
        tx: &mpsc::UnboundedSender<Frame>,
        gone: watch::Receiver<bool>,
    ) -> bool {
        let mut told = false;
        while self.evicting.lock().expect("evicting lock").contains(t) {
            if !told {
                let _ = tx.send(Frame::Info {
                    msg: format!(
                        "slot: waiting: {} is being deleted to free disk space",
                        t.display()
                    ),
                });
                told = true;
            }
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(500)) => {}
                () = client_gone(gone.clone()) => return false,
            }
        }
        true
    }

    /// Every 60 s, when the filesystem of a target directory jobs built into
    /// has less free space than the mark, deletes the least recently built
    /// ones until it has the mark plus the margin; in a dry run it only
    /// says which. The mark is the larger of `--evict-below` (or the mark
    /// `slot evict-below` set, read at every look) and the disk floor in
    /// force (`--min-free-disk` or `slot min-free-disk`, read at every look;
    /// [`crate::evict::mark`]), so eviction runs whenever the disk hold holds
    /// builds. A job held for disk wakes the watch at once when its
    /// last look found enough free space or deleted something; a look that
    /// found too little and could delete nothing waits for the minute. A
    /// new mark always wakes it. See [`crate::evict`].
    async fn evict_watch(self: Arc<Self>) {
        let flag = self.cfg.evict.dry_run;
        let disk_free = self.cfg.disk_free.unwrap_or(admission::disk_free);
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_said = Vec::new();
        let mut wake = true;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                () = self.evict_wake.notified(), if wake => {}
                () = self.evict_set.notified() => {}
            }
            let below = crate::evict::below(
                *self.evict_below.lock().expect("evict below lock"),
                self.cfg.evict.floor,
            );
            let floor = crate::evict::mark(below, self.admission_limits().min_free_disk);
            let raised_from = if floor > below { below } else { 0 };
            if floor == 0 {
                let mut r = self.evict.lock().expect("evict lock");
                r.floor = 0;
                r.raised_from = 0;
                wake = true;
                continue;
            }
            let s = crate::evict::Settings {
                floor,
                dry_run: crate::evict::dry_run(&self.cfg.state_dir, flag),
                min_idle: crate::evict::min_idle(
                    *self.evict_idle.lock().expect("evict idle lock"),
                    self.cfg.evict.min_idle,
                ),
                ..self.cfg.evict
            };
            // A directory whose removal failed in the last hour is left
            // out like a busy one, so the pass plans the next ones.
            let failed: Vec<PathBuf> = {
                let keep = i64::try_from(crate::evict::FAILED_KEEP.as_millis()).unwrap_or(i64::MAX);
                let now = now_ms();
                let mut f = self.evict_failed.lock().expect("evict failed lock");
                f.retain(|_, at| now - *at < keep);
                f.keys().cloned().collect()
            };
            let (seen, busy_dirs, busy_cwds) = {
                let g = self.inner.lock().expect("server lock");
                let dirs: HashSet<PathBuf> = g
                    .active
                    .values()
                    .filter(|l| !l.job.target_dir.is_empty())
                    .map(|l| PathBuf::from(&l.job.target_dir))
                    .chain(g.active.values().filter_map(|l| l.env_target.clone()))
                    .chain(failed)
                    .collect();
                // The trees of queued and running jobs, and of every job
                // that ran in the last hour: the steps of one long task
                // keep their target directories between them.
                let cwds: HashSet<PathBuf> = g
                    .active
                    .values()
                    .filter(|l| !l.job.cwd.is_empty())
                    .map(|l| PathBuf::from(&l.job.cwd))
                    .chain(crate::evict::ran_recently(&g.ran_in, now_ms()))
                    .collect();
                (g.targets.clone(), dirs, cwds)
            };
            let known = seen.len() as u32;
            let Ok((lowest, planned)) = tokio::task::spawn_blocking(move || {
                evict_pass_with(&seen, &busy_dirs, &busy_cwds, now_ms(), s, disk_free)
            })
            .await
            else {
                continue;
            };
            let free = lowest.unwrap_or(0);
            let mut done = Vec::new();
            for (c, bytes) in planned {
                let action = if s.dry_run {
                    "would delete".to_string()
                } else {
                    self.evict_one(&c, s.min_idle).await
                };
                if action.starts_with("failed") {
                    eprintln!(
                        "slot: disk: eviction leaves {} out for {}: its removal failed",
                        c.path.display(),
                        crate::run_limit::text(crate::evict::FAILED_KEEP.as_secs())
                    );
                    self.evict_failed
                        .lock()
                        .expect("evict failed lock")
                        .insert(c.path.clone(), now_ms());
                }
                done.push(crate::evict::Eviction {
                    path: c.path.to_string_lossy().into_owned(),
                    bytes,
                    last_ms: c.last_ms,
                    action,
                });
            }
            let said: Vec<(String, String)> = done
                .iter()
                .map(|e| (e.path.clone(), e.action.clone()))
                .collect();
            if !done.is_empty() && (said != last_said || !s.dry_run) {
                if s.dry_run {
                    eprintln!(
                        "slot: {}",
                        crate::evict::off_summary(free, s.floor, raised_from, &done)
                    );
                }
                for e in &done {
                    eprintln!(
                        "slot: disk: {} free, under {}: {} {} ({}, last built {} ago)",
                        admission::gb(free),
                        crate::evict::mark_text(s.floor, raised_from),
                        e.action,
                        e.path,
                        admission::gb(e.bytes),
                        crate::status::secs(now_ms() - e.last_ms)
                    );
                }
            }
            last_said = said;
            let freed: u64 = done
                .iter()
                .filter(|e| e.action == "deleted" || e.action == "discard-cache")
                .map(|e| e.bytes)
                .sum();
            wake = lowest.is_none_or(|f| f >= s.floor) || freed > 0;
            let mut r = self.evict.lock().expect("evict lock");
            r.floor = s.floor;
            r.raised_from = raised_from;
            r.known = known;
            r.dry_run = s.dry_run;
            r.free = free;
            r.unmeasured = lowest.is_none();
            r.checked_ms = now_ms();
            if !done.is_empty() || free >= s.floor {
                r.deleted_bytes += freed;
                r.last = done;
            }
        }
    }

    /// Deletes one target directory unless a job that builds into it or
    /// runs in its checkout started meanwhile, or it was built on disk
    /// within the idle keep `min_idle`; returns what happened.
    async fn evict_one(&self, c: &crate::evict::Candidate, min_idle: Duration) -> String {
        {
            let g = self.inner.lock().expect("server lock");
            let busy = g.active.values().any(|l| {
                crate::evict::job_keeps(
                    &c.path,
                    Path::new(&l.job.target_dir),
                    Path::new(&l.job.cwd),
                ) || l
                    .env_target
                    .as_deref()
                    .is_some_and(|t| crate::evict::holds_target(&c.path, t))
            }) || crate::evict::ran_recently(&g.ran_in, now_ms())
                .iter()
                .any(|cwd| crate::evict::job_keeps(&c.path, Path::new(""), cwd));
            if busy {
                return "kept: a job started".into();
            }
            self.evicting
                .lock()
                .expect("evicting lock")
                .insert(c.path.clone());
        }
        let path = c.path.clone();
        // Read the build on disk once more: a cargo that a script job runs
        // may have built there since the pass planned it.
        let r = tokio::task::spawn_blocking(move || {
            let disk = crate::evict::built_on_disk_ms(&path);
            if let Some(why) = crate::evict::built_on_disk_keeps(disk, now_ms(), min_idle) {
                return Ok(format!("kept: {why}"));
            }
            crate::evict::remove(&path).map(String::from)
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        self.evicting.lock().expect("evicting lock").remove(&c.path);
        r.unwrap_or_else(|e| format!("failed: {e}"))
    }

    /// Watches for calls and moves the headroom: up when one starts, back
    /// [`Config::call_off_after`] after the last capture.
    async fn call_watch(self: Arc<Self>) {
        let have_pw = tokio::task::spawn_blocking(|| {
            Command::new("pw-dump")
                .arg("--version")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
        .await
        .unwrap_or(false);
        if !have_pw {
            self.headroom.lock().expect("headroom lock").call_note =
                "pw-dump not found: only camera use is seen".into();
        }
        let mut tick = tokio::time::interval(CALL_PROBE);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let percent = self.headroom.lock().expect("headroom lock").call_percent;
            if percent == 0 {
                continue;
            }
            let ignore = self.cfg.call_ignore.clone();
            let apps = tokio::task::spawn_blocking(move || call::probe(&ignore))
                .await
                .unwrap_or_default();
            let (action, current, seen) = {
                let mut h = self.headroom.lock().expect("headroom lock");
                let current = h.percent;
                let action = h.call.observe(
                    Instant::now(),
                    apps,
                    current,
                    percent,
                    self.cfg.call_off_after,
                );
                (action, current, h.call.apps().join(", "))
            };
            match action {
                call::Action::Raise(p) => {
                    eprintln!("slot: call started ({seen}): headroom {current}% -> {p}%");
                    self.apply_headroom(p, false).await;
                }
                call::Action::Restore(p) => {
                    eprintln!("slot: call ended: headroom {current}% -> {p}%");
                    self.apply_headroom(p, true).await;
                }
                call::Action::Keep => {}
            }
        }
    }

    /// Sets the headroom: lowers the circulating tokens, saves it when
    /// `persist`, and sets `CPUQuota` on the daemon's unit when there is one:
    /// `(100 − h) × cores` percent on the pool base, the target less the
    /// smoothed CPU used outside the pool on the machine base.
    async fn apply_headroom(self: &Arc<Self>, percent: u8, persist: bool) -> limits::View {
        let percent = percent.min(limits::MAX_HEADROOM);
        self.pool.set_limit(self.circulating(percent));
        if persist {
            self.headroom.lock().expect("headroom lock").saved_percent = percent;
            self.save_limits();
        }
        let _serial = self.quota_lock.lock().await;
        let base = self.headroom.lock().expect("headroom lock").base;
        let machine_q = (base == HeadroomBase::Machine && percent > 0).then(|| {
            let outside = self
                .inner
                .lock()
                .expect("server lock")
                .machine
                .outside()
                .unwrap_or(0.0);
            machine::quota(machine::target_cores(self.cores, percent), outside).cores
        });
        let quota = match machine_q {
            Some(q) => Some(machine::quota_percent(q)),
            None => limits::cpu_quota_percent(self.cores, percent),
        };
        let applied = self.set_quota(quota).await;
        {
            let mut h = self.headroom.lock().expect("headroom lock");
            h.percent = percent;
            h.machine_applied = machine_q.map(|q| (q, Instant::now()));
            h.record_quota(quota, applied);
        }
        self.limits()
    }

    /// Sets or clears `CPUQuota` on the daemon's unit, and on [`JOB_SLICE`]
    /// when jobs run there.
    async fn set_quota(&self, quota: Option<u32>) -> Result<(), String> {
        if !self.cfg.cpu_quota {
            return Err("cpu quota disabled (--cpu-quota false)".into());
        }
        let slice = self.cfg.memory_max.is_some();
        tokio::task::spawn_blocking(move || {
            let unit = own_unit();
            limits::apply_quota(unit.as_deref(), quota)?;
            // Jobs under --memory-max run in scopes in JOB_SLICE, outside
            // the daemon's unit: the same quota covers them there.
            if slice && unit.is_some() {
                limits::apply_quota(Some(JOB_SLICE), quota)?;
            }
            Ok(())
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
    }

    /// Machine base, each tick: sets the quota `q` CPUs when it moved by
    /// [`machine::MIN_STEP_CORES`] and [`machine::MIN_APPLY_GAP`] passed since
    /// the last one, so `systemctl` runs at most every 10 s.
    fn plan_machine_quota(self: &Arc<Self>, q: f64) {
        if !self.cfg.cpu_quota {
            return;
        }
        let now = Instant::now();
        {
            let mut h = self.headroom.lock().expect("headroom lock");
            if h.base != HeadroomBase::Machine
                || h.percent == 0
                || !machine::should_apply(h.machine_applied, q, now)
            {
                return;
            }
            h.machine_applied = Some((q, now));
        }
        let s = Arc::clone(self);
        tokio::spawn(async move {
            let _serial = s.quota_lock.lock().await;
            {
                // The base or the headroom may have changed meanwhile.
                let h = s.headroom.lock().expect("headroom lock");
                if h.base != HeadroomBase::Machine || h.percent == 0 {
                    return;
                }
            }
            let quota = Some(machine::quota_percent(q));
            let applied = s.set_quota(quota).await;
            s.headroom
                .lock()
                .expect("headroom lock")
                .record_quota(quota, applied);
        });
    }

    /// The running and queued jobs, as `GET /api/state` sends them in
    /// `active`: a queued job carries its marks in the queue.
    fn active_jobs(g: &Inner) -> Vec<Job> {
        g.active
            .values()
            .map(Self::shown)
            .chain(g.tracked.values().cloned())
            .collect()
    }

    /// A running or queued job as the views show it.
    fn shown(l: &Live) -> Job {
        let mut j = l.job.clone();
        if j.state == JobState::Queued {
            (j.collected, j.ahead, j.queue_class) = Self::queue_marks(l);
        }
        on_local_node(j)
    }

    /// The `GET /api/jobs` list (view `slot.pool.Jobs` of `spec/`): every
    /// job of `GET /api/state`, the running and queued ones first as
    /// `active` lists them, then the ended ones newest first. The jobs of
    /// the remote nodes are among them, as in `GET /api/state`.
    pub fn jobs(&self) -> Vec<Job> {
        let st = self.state();
        let mut jobs = st.active;
        jobs.extend(st.done.into_iter().rev());
        jobs
    }

    /// The `GET /api/jobs/{id}` answer (view `slot.pool.JobDetail`): the
    /// job of that id, as `jobs` lists it, or none. A node numbers its own
    /// jobs: when the local pool and a node both hold the id, the local
    /// job is the answer.
    pub fn job(&self, id: i64) -> Option<Job> {
        let local = {
            let g = self.inner.lock().expect("server lock");
            g.active.get(&id).map(Self::shown).or_else(|| {
                g.done
                    .iter()
                    .rev()
                    .find(|d| d.job.id == id)
                    .map(|d| on_local_node(d.job.clone()))
            })
        };
        local.or_else(|| self.jobs().into_iter().find(|j| j.id == id))
    }

    /// The `GET /api/state` snapshot of the local pool.
    fn local_state(&self) -> State {
        let g = self.inner.lock().expect("server lock");
        let m = &g.machine_shown;
        // A guard taken inside the struct literal would live until its end,
        // and the calls below lock the headroom again.
        let base = self.headroom.lock().expect("headroom lock").base;
        let run_limit = self.run_limit_view();
        let job_parallel = self.job_parallel_view().job_parallel;
        let cpu = self.cpu_limits();
        State {
            run_limit_s: run_limit.run_limit_s,
            run_limit_max_s: Some(run_limit.run_limit_max_s),
            job_parallel,
            cpu_busy_max: cpu.cpu_busy_max,
            cpu_busy_floor: cpu.cpu_busy_max.map(|_| cpu.floor()),
            cpu_pressure_max: cpu.cpu_pressure_max,
            headroom_base: base,
            busy_cores: m.busy,
            host_busy_cores: Some(g.sys_cpu * f64::from(self.cores)),
            load1: procstat::load1(),
            target_cores: m.target,
            outside_cores: m.outside,
            outside: m.owners.clone(),
            quota_floor: m.floor,
            over_target: m.over,
            host: self.host.clone(),
            cores: self.cores,
            tokens: self.cfg.tokens as u32,
            limit: self.pool.limit() as u32,
            headroom_percent: u32::from(self.headroom_percent()),
            call_apps: self.call_apps(),
            cpu_quota_percent: self.headroom.lock().expect("headroom lock").quota,
            tokens_unaccounted: self.unaccounted.load(Ordering::Relaxed) as u32,
            tokens_unaccounted_since_ms: self.unaccounted_since.load(Ordering::Relaxed),
            shares: (self.shares_on() && g.share_view.admission == crate::shares::Mode::Shares)
                .then_some(g.share_view),
            free: self.pool.free() as u32,
            active: Self::active_jobs(&g),
            done: g
                .done
                .iter()
                .map(|d| on_local_node(d.job.clone()))
                .collect(),
            now_ms: now_ms(),
            toolchains: toolchain::names().into_iter().map(String::from).collect(),
            sccache: self.sccache.lock().expect("sccache lock").clone(),
            evict: self.evict.lock().expect("evict lock").clone(),
            upgrade: self
                .upgrade
                .lock()
                .expect("upgrade lock")
                .describe(Instant::now()),
            history_resets: {
                let now = now_ms();
                g.resets
                    .iter()
                    .filter(|r| now - r.at_ms < crate::history_reset::SHOWN_MS)
                    .cloned()
                    .collect()
            },
        }
    }

    /// The daemon's own machine as a node of `GET /api/nodes`.
    fn local_node(&self) -> Node {
        let now = now_ms();
        let g = self.inner.lock().expect("server lock");
        let cpu_busy = match self.cpu_figure(&g, now) {
            cpu_limit::Figure::Busy(p) => p.counted(),
            _ => 0.0,
        };
        let jobs: Vec<&Job> = g.active.values().map(|l| &l.job).collect();
        let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let disk_free = self.cfg.disk_free.unwrap_or(admission::disk_free);
        // Eviction's last look; before one, the filesystem of the state.
        let evicted = self.evict.lock().expect("evict lock").free;
        local_node(&LocalFacts {
            cluster: &self.host,
            devices: &self.cfg.devices,
            cpus: self.cores,
            slots: self.pool.limit() as u32,
            memory: admission::parse_meminfo_total(&meminfo).unwrap_or(0),
            available: admission::parse_meminfo(&meminfo).unwrap_or(0),
            disk_total: admission::disk_total(&self.cfg.state_dir).unwrap_or(0),
            disk_free: if evicted > 0 {
                evicted
            } else {
                disk_free(&self.cfg.state_dir).unwrap_or(0)
            },
            joined_ms: self.born_ms,
            cpu_busy,
            jobs: &jobs,
            host: HostFacts {
                booted_ms: procstat::boot_time_ms(),
                poweroff_ms: procstat::scheduled_poweroff_ms(),
                busy: g.sys_cpu * f64::from(self.cores),
                load1: procstat::load1(),
            },
            ended: &g.tally,
            now,
            draining: self.draining.load(Ordering::SeqCst),
        })
    }

    fn output(&self, id: i64) -> Output {
        let g = self.inner.lock().expect("server lock");
        if let Some(l) = g.active.get(&id) {
            return Output::Kept(Arc::clone(&l.out));
        }
        match g.done.iter().rev().find(|d| d.job.id == id) {
            None => Output::NoJob,
            Some(Done { out: Some(r), .. }) => Output::Kept(Arc::clone(r)),
            Some(_) => Output::Dropped,
        }
    }

    fn subscribe(&self) -> broadcast::Receiver<String> {
        self.events.subscribe()
    }
}

/// A job as the API shows it: one of a job-log line written before nodes
/// ran on the local node.
fn on_local_node(mut j: Job) -> Job {
    if j.node.is_empty() {
        j.node = LOCAL_NODE.to_string();
    }
    j
}

/// What the daemon knows of its own machine, read for `GET /api/nodes`.
struct LocalFacts<'a> {
    cluster: &'a str,
    /// The devices of the host (`slot serve --devices`).
    devices: &'a crate::devices::Devices,
    cpus: u32,
    slots: u32,
    /// `MemTotal`, bytes.
    memory: u64,
    /// `MemAvailable`, bytes.
    available: u64,
    disk_total: u64,
    disk_free: u64,
    joined_ms: i64,
    cpu_busy: f64,
    /// Queued and running jobs.
    jobs: &'a [&'a Job],
    host: HostFacts,
    /// The jobs this node ended.
    ended: &'a Tally,
    now: i64,
    /// The daemon drains: it takes no new job.
    draining: bool,
}

/// What the daemon reads of the whole machine, beyond its pool.
struct HostFacts {
    /// Boot time, Unix ms.
    booted_ms: Option<i64>,
    /// The poweroff systemd has scheduled, Unix ms.
    poweroff_ms: Option<i64>,
    /// CPUs busy on the whole machine over the last sample.
    busy: f64,
    /// One-minute load average.
    load1: Option<f64>,
}

const GIB: u64 = 1 << 30;

/// Bytes in whole GiB, rounded, as the API's sizes are given.
fn whole_gib(b: u64) -> u32 {
    u32::try_from((b + GIB / 2) / GIB).unwrap_or(u32::MAX)
}

/// The daemon's own machine as a node.
fn local_node(f: &LocalFacts<'_>) -> Node {
    let running = || f.jobs.iter().filter(|j| j.state == JobState::Running);
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    Node {
        node_id: LOCAL_NODE.to_string(),
        cluster_id: f.cluster.to_string(),
        kind: NodeKind::Local,
        state: if f.draining {
            NodeState::Draining
        } else {
            NodeState::Ready
        },
        cpus: f.cpus,
        slots: f.slots,
        slots_in_use: running().map(|j| j.tokens).sum::<u32>().min(f.slots),
        memory_gib: whole_gib(f.memory),
        disk_gib: whole_gib(f.disk_total),
        max_worktrees: None,
        running_jobs: count(running().count()),
        queued_jobs: count(
            f.jobs
                .iter()
                .filter(|j| j.state == JobState::Queued)
                .count(),
        ),
        slot_version: env!("SLOT_VERSION").to_string(),
        cpu_busy_milli: Some((f.cpu_busy.max(0.0) * 1000.0).round() as u32),
        memory_used_mib: Some(
            u32::try_from(f.memory.saturating_sub(f.available) >> 20).unwrap_or(u32::MAX),
        ),
        disk_free_gib: Some(whole_gib(f.disk_free)),
        location: None,
        machine_type: None,
        price_per_hour_cents: None,
        joined_at: Some(crate::types::rfc3339(f.joined_ms)),
        deadline: None,
        gone_reason: None,
        left_at: None,
        booted_at: f.host.booted_ms.map(crate::types::rfc3339),
        poweroff_at: f.host.poweroff_ms.map(crate::types::rfc3339),
        host_cpu_milli: Some((f.host.busy.max(0.0) * 1000.0).round() as u32),
        load1: f.host.load1,
        ended_hour: Some(f.ended.last_hour(f.now)),
        ended_hours: Some(f.ended.hours(f.now)),
        devices: f.devices.clone(),
    }
}

/// Resolves when the client has gone away.
async fn client_gone(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|g| *g).await.map(|_| ());
}

/// Resolves when the job ran past its run-time limit; never for a job that
/// left the table.
async fn past_limit(rx: Option<watch::Receiver<bool>>) {
    if let Some(mut rx) = rx
        && rx.wait_for(|o| *o).await.is_ok()
    {
        return;
    }
    std::future::pending::<()>().await;
}

/// `v` to two decimals, as job records carry shares.
fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Whether a job predicted to run `predicted_ms` is short: it starts ahead
/// of the longer ones of its level, and under the pressure brake.
fn predicted_short(predicted_ms: Option<u64>) -> bool {
    predicted_ms.is_some_and(|ms| ms <= priority::SHORT_MS)
}

/// Tokens in circulation for a budget of `budget` CPUs, at least 1.
fn budget_tokens(budget: f64) -> usize {
    (budget.round() as usize).max(1)
}

/// Why a job of `share` CPUs waits in the pool's queue by share, with
/// `left` the room after this look's grants and `v` its figures.
fn share_wait(
    share: f64,
    short: bool,
    left: &jobserver::ShareRoom,
    v: &crate::shares::View,
) -> String {
    if left.running >= left.max {
        return format!("{} jobs run, the most by share", left.max);
    }
    if v.braking && !short {
        return format!(
            "CPU pressure {:.0} % over {:.0} %: only short jobs start",
            v.pressure, v.pressure_max
        );
    }
    format!(
        "waits for a share of {share:.1} CPUs: {:.1} of a budget of {:.1} free",
        left.free.max(0.0),
        v.budget
    )
}

fn compile_server_work(g: &mut Inner, snap: &Snapshot) -> HashMap<i64, Vec<Proc>> {
    let mut in_job = HashSet::new();
    for l in g.active.values() {
        if let Some(pid) = l.pid {
            in_job.extend(snap.tree(pid).iter().map(|p| p.pid));
        }
    }
    let mut seen = HashSet::new();
    let mut out: HashMap<i64, Vec<Proc>> = HashMap::new();
    for name in COMPILE_SERVERS {
        for d in snap.daemons(name, &in_job) {
            for p in snap.tree(d) {
                if p.pid == d {
                    continue;
                }
                seen.insert(p.pid);
                let id = *g.tag_cache.entry(p.pid).or_insert_with(|| {
                    procstat::env_value(p.pid, JOB_ENV)
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0)
                });
                if id != 0 {
                    out.entry(id).or_default().push(p);
                }
            }
        }
    }
    g.tag_cache.retain(|pid, _| seen.contains(pid));
    out
}

/// How long a pump waits for output before it looks at the pause flag.
const PUMP_POLL_MS: u16 = 100;

/// The look of a pump at its pipe: whether output, or the end of the
/// stream, is there to read within [`PUMP_POLL_MS`].
type Look = fn(&File) -> nix::Result<bool>;

/// The look of every pump the daemon starts: `poll(2)` on the pipe.
fn polled(pipe: &File) -> nix::Result<bool> {
    let mut fds = [PollFd::new(pipe.as_fd(), PollFlags::POLLIN)];
    poll(&mut fds, PUMP_POLL_MS).map(|ready| ready > 0)
}

/// Makes `pipe`, a pump's end of an output pipe, non-blocking: a read of it
/// then returns at once when no output is there. Whether it is so.
fn unblocked(pipe: &File) -> bool {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    let Ok(flags) = fcntl(pipe, FcntlArg::F_GETFL) else {
        return false;
    };
    let flags = OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK;
    fcntl(pipe, FcntlArg::F_SETFL(flags)).is_ok()
}

/// Copies one output pipe of a job to its client and its ring until the end
/// of the stream, or until `pause` is set: then it returns the pipe, so a
/// handover can pass it on with no byte read and not sent. `look` is its
/// look at the pipe before each read.
fn pump(
    fd: OwnedFd,
    t: &'static str,
    rewrite: &[(String, String)],
    tx: &mpsc::UnboundedSender<Frame>,
    out: &Ring,
    pause: &AtomicBool,
    look: Look,
) -> PumpEnd {
    let mut p = File::from(fd);
    let mut rw = Rewriter::pairs(rewrite);
    let mut buf = vec![0u8; 32 << 10];
    let emit = |b: Vec<u8>| {
        if b.is_empty() {
            return;
        }
        let s = String::from_utf8_lossy(&b).into_owned();
        if out.tests_at().is_none() && crate::phases::starts_tests(&s) {
            out.mark_tests(now_ms());
        }
        out.write(t, s.clone());
        let f = if t == "out" {
            Frame::Out { b: s }
        } else {
            Frame::Err { b: s }
        };
        let _ = tx.send(f);
    };
    // Whether the last look was refused: said once, until one is not.
    let mut refused = false;
    // As long as a look lasts: the wait of a pump that has none.
    let wait = Duration::from_millis(u64::from(PUMP_POLL_MS));
    loop {
        if pause.load(Ordering::SeqCst) {
            emit(rw.finish());
            return (t, Some(OwnedFd::from(p)));
        }
        // A look the system refuses does not end the pump. It reads without
        // one, from a pipe that does not block. A pipe it cannot make so is
        // not read without a look: the pump waits and looks again.
        match look(&p) {
            Err(nix::errno::Errno::EINTR) => continue,
            Ok(output) => {
                refused = false;
                if !output {
                    continue;
                }
            }
            Err(e) => {
                if !refused {
                    eprintln!("slot: pump: poll: {e}; the output is read without it");
                }
                refused = true;
                if !unblocked(&p) {
                    std::thread::sleep(wait);
                    continue;
                }
            }
        }
        match p.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => emit(rw.push(&buf[..n])),
            // No output in a pipe that does not block. After a refused look
            // the pump waits here; after a look that worked, the next look
            // is the wait.
            Err(e) if e.kind() == ErrorKind::WouldBlock && refused => std::thread::sleep(wait),
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
            Err(_) => break,
        }
    }
    emit(rw.finish());
    (t, None)
}

/// Writes frames to one client. Bytes are queued in `pending` and written as
/// the socket takes them; a request on `ctl` gets every unsent byte, the
/// frames still in `rx` included, and the writer then writes nothing more,
/// for a handover to pass on. Ends after the exit frame, or when every
/// sender is gone, once `pending` is written.
async fn client_writer(
    mut wr: OwnedWriteHalf,
    mut rx: mpsc::UnboundedReceiver<Frame>,
    mut ctl: mpsc::UnboundedReceiver<oneshot::Sender<Vec<u8>>>,
    mut pending: Vec<u8>,
) {
    /// Appends `f` to `pending`; whether it was the exit frame.
    fn queue(pending: &mut Vec<u8>, f: &Frame) -> bool {
        if let Ok(b) = serde_json::to_vec(f) {
            pending.extend_from_slice(&b);
            pending.push(b'\n');
        }
        matches!(f, Frame::Exit { .. })
    }
    let mut rx_open = true;
    let mut ctl_open = true;
    let mut closing = false;
    loop {
        if (closing || !rx_open) && pending.is_empty() {
            let _ = wr.shutdown().await;
            return;
        }
        tokio::select! {
            biased;
            c = ctl.recv(), if ctl_open => match c {
                Some(reply) => {
                    // The handover stopped the pumps before it asked: what
                    // they sent is in the channel now, and unsent too.
                    while rx_open && !closing {
                        match rx.try_recv() {
                            Ok(f) => closing = queue(&mut pending, &f),
                            Err(_) => break,
                        }
                    }
                    let _ = reply.send(std::mem::take(&mut pending));
                    std::future::pending::<()>().await;
                }
                None => ctl_open = false,
            },
            f = rx.recv(), if rx_open && !closing => match f {
                Some(f) => closing = queue(&mut pending, &f),
                None => rx_open = false,
            },
            r = wr.writable(), if !pending.is_empty() => {
                if r.is_err() {
                    return;
                }
                match wr.try_write(&pending) {
                    Ok(n) => {
                        pending.drain(..n);
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => return,
                }
            }
        }
    }
}

/// The binary installed at this process's path, which a reload executes.
fn installed_exe() -> PathBuf {
    std::fs::read_link("/proc/self/exe").map_or_else(
        |_| PathBuf::from("slot"),
        |p| {
            let s = p.to_string_lossy();
            PathBuf::from(s.strip_suffix(" (deleted)").unwrap_or(&s))
        },
    )
}

/// How long a reload waits for the answer of an order to be saved before
/// it falls back to the bounded hold.
const ANSWER_WAIT: Duration = Duration::from_secs(30);

/// Why a handover did not happen.
enum Abort {
    /// Nothing changed for good; the bounded hold takes over.
    Retry(String),
    /// The job table is given up; the daemon can only exit.
    Fatal(anyhow::Error),
}

/// The job table a handover takes, with each job's connection id.
#[derive(Default)]
struct Table {
    running: Vec<(handover::Running, Option<u64>, Arc<Ring>)>,
    queued: Vec<(handover::Queued, Option<u64>)>,
    pumps: Vec<Vec<std::thread::JoinHandle<PumpEnd>>>,
    next_id: i64,
    done_output: Vec<(i64, Arc<Ring>)>,
    /// A second descriptor of each handle of the first process of a running
    /// job's sandbox, by the number its job's record names.
    firsts: Vec<OwnedFd>,
}

/// How a job ends: what is logged and what the client is told.
struct End {
    state: JobState,
    code: i32,
    cpu: Option<f64>,
    client_code: i32,
    msg: Option<String>,
    /// Tell the client how long it waited for slots, when that was 2 s or more.
    note_wait: bool,
}

/// A registered client connection.
struct Attached {
    id: u64,
    uid: Option<u32>,
    tx: mpsc::UnboundedSender<Frame>,
    gone_tx: Arc<watch::Sender<bool>>,
    gone_rx: watch::Receiver<bool>,
    writer: tokio::task::JoinHandle<()>,
}

impl Attached {
    fn stop(&self) -> Stop {
        Stop {
            uid: self.uid,
            gone: Arc::clone(&self.gone_tx),
            frames: self.tx.clone(),
        }
    }
}

/// One eviction look, blocking: the lowest free space among the
/// filesystems of known target directories, and per filesystem under the
/// floor the candidates to delete with their sizes. Sizes are measured
/// oldest first and only until enough would be freed.
#[cfg(test)]
fn evict_pass(
    seen: &HashMap<PathBuf, (String, i64)>,
    busy_dirs: &HashSet<PathBuf>,
    busy_cwds: &HashSet<PathBuf>,
    now: i64,
    s: crate::evict::Settings,
) -> (Option<u64>, Vec<(crate::evict::Candidate, u64)>) {
    evict_pass_with(seen, busy_dirs, busy_cwds, now, s, admission::disk_free)
}

/// [`evict_pass`] with the free space read by `disk_free`
/// ([`Config::disk_free`]). The lowest free space is `None` when no known
/// target directory exists. `busy_dirs` and `busy_cwds` are the target
/// and working directories of queued and running jobs
/// ([`crate::evict::candidates`]); `busy_dirs` also holds the target
/// directories whose removal failed in the last hour.
fn evict_pass_with(
    seen: &HashMap<PathBuf, (String, i64)>,
    busy_dirs: &HashSet<PathBuf>,
    busy_cwds: &HashSet<PathBuf>,
    now: i64,
    s: crate::evict::Settings,
    disk_free: fn(&Path) -> Option<u64>,
) -> (Option<u64>, Vec<(crate::evict::Candidate, u64)>) {
    use crate::evict;
    let free = seen
        .keys()
        .filter(|p| p.exists())
        .filter_map(|p| disk_free(p))
        .min();
    let cands: Vec<evict::Candidate> =
        evict::candidates(seen, busy_dirs, busy_cwds, now, s.min_idle)
            .into_iter()
            .filter(|c| evict::is_target_dir(&c.path))
            .collect();
    let mut out = Vec::new();
    let mut in_use: Option<evict::InUse> = None;
    for group in evict::by_device(cands).into_values() {
        let Some(fs_free) = group.first().and_then(|c| disk_free(&c.path)) else {
            continue;
        };
        if fs_free >= s.floor {
            continue;
        }
        // A directory a process or a service uses is kept.
        let used = in_use.get_or_insert_with(evict::InUse::scan);
        let goal = s.floor.saturating_add(s.margin);
        let mut sized = Vec::new();
        let mut have = fs_free;
        for c in group {
            if have >= goal {
                break;
            }
            // A cargo that a script job ran is not in the job log: a
            // directory built on disk within the idle keep is kept.
            if let Some(why) = evict::built_on_disk_keeps(c.disk_ms, now, s.min_idle) {
                eprintln!("slot: disk: kept {}: {why}", c.path.display());
                continue;
            }
            if let Some(why) = used.why(&c.path) {
                eprintln!("slot: disk: kept {}: {why}", c.path.display());
                continue;
            }
            let b = evict::dir_size(&c.path);
            have = have.saturating_add(b);
            sized.push((c, b));
        }
        out.extend(evict::plan(fs_free, s, &sized).into_iter().cloned());
    }
    (free, out)
}

/// The open-file limit job `req` runs with when it is not the daemon's
/// own: its client's, capped at the daemon's hard limit (one `slot:
/// warning:` on `tx` when it is capped). `None` for a request without one
/// (a remote request, an older client) and for a limit equal to the
/// daemon's: the job inherits the daemon's, which the daemon never changes,
/// so it is the limit the daemon started with, also after a reload.
fn job_file_limit(
    req: &Request,
    tx: &mpsc::UnboundedSender<Frame>,
) -> Option<crate::proto::FileLimit> {
    let want = req.job_nofile()?;
    let own = crate::proto::FileLimit::of_this_process();
    let (job, warning) = want.for_job(own.hard);
    if let Some(w) = warning {
        let _ = tx.send(Frame::Info {
            msg: format!("slot: warning: {w}"),
        });
    }
    (job != own).then_some(job)
}

/// What a request says of its workspace's roots; nothing for a local job.
fn of_workspace<T: Clone>(req: &Request, roots: &[T]) -> Vec<T> {
    req.workspace.iter().flat_map(|_| roots.to_vec()).collect()
}

/// Why a synced workspace was deleted, in words.
fn why_text(why: cache::Why) -> &'static str {
    match why {
        cache::Why::Idle => "idle",
        cache::Why::Budget => "over the workspace budget",
        cache::Why::Disk => "under the disk floor",
    }
}

/// The journal line of one workspace a pass deleted or failed to:
/// `slot: deleted workspace 0a1b… (/w/repo, 3.2 GB, last used 1d2h
/// ago): idle for more than 24h`.
fn workspace_line(e: &cache::Evicted, limits: cache::Limits, idle: Duration, now: i64) -> String {
    let what = format!(
        "workspace {} ({}{}, last used {} ago)",
        e.id,
        e.tree
            .as_ref()
            .map_or_else(String::new, |t| format!("{}, ", t.display())),
        admission::gb(e.bytes),
        crate::status::secs(now - e.last_used_ms)
    );
    let why = match e.why {
        cache::Why::Idle => format!(
            "idle for more than {}",
            crate::run_limit::text(idle.as_secs())
        ),
        cache::Why::Budget => format!(
            "the synced workspaces take more than the budget of {}",
            admission::gb(limits.budget)
        ),
        cache::Why::Disk => format!(
            "the disk has less than {} free",
            admission::gb(limits.min_free)
        ),
    };
    match &e.failed {
        None => format!("slot: deleted {what}: {why}"),
        Some(f) => format!("slot: could not delete {what}: {f}; tried because {why}"),
    }
}

/// Notes that `job` built into its target directory: a local Rust job's
/// `target_dir`, or the one a job that arrived with a workspace built into
/// on this machine (`node_target_dir`; such a job has no `target_dir`). Not
/// noted: such a directory under `cache_root`, which is the cache LRU's
/// alone ([`cache::Cache`] keeps its size in a record and deletes it), and
/// the one of a job this daemon handed to a node, which names a directory
/// of that node.
fn record_target(targets: &mut HashMap<PathBuf, (String, i64)>, job: &Job, cache_root: &Path) {
    let here = job.remote && matches!(job.node.as_str(), "" | LOCAL_NODE);
    let dir = match &job.node_target_dir {
        Some(d) if here && job.target_dir.is_empty() => {
            if Path::new(d).starts_with(cache_root) {
                return;
            }
            d
        }
        _ => &job.target_dir,
    };
    if dir.is_empty() || job.started_ms == 0 {
        return;
    }
    let when = job.ended_ms.max(job.started_ms);
    let e = targets
        .entry(PathBuf::from(dir))
        .or_insert_with(|| (job.repo.clone(), when));
    if when >= e.1 {
        *e = (job.repo.clone(), when);
    }
}

/// Notes that `job` ran (or waited) in its working directory, with the
/// latest of its end, start and enqueue time.
fn record_ran(ran_in: &mut HashMap<PathBuf, i64>, job: &Job) {
    if job.cwd.is_empty() {
        return;
    }
    let when = job.ended_ms.max(job.started_ms).max(job.enqueued_ms);
    let e = ran_in.entry(PathBuf::from(&job.cwd)).or_insert(when);
    *e = (*e).max(when);
}

/// The variables `systemd-run --user` finds the user bus by.
const BUS_ENV: [&str; 2] = ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"];

/// Adds to `env` each variable of [`BUS_ENV`] it does not name and the
/// daemon has, and returns the names it added.
fn lend_bus(env: &mut Vec<String>) -> Vec<&'static str> {
    let mut lent = Vec::new();
    for name in BUS_ENV {
        if toolchain::get(env, name).is_none()
            && let Ok(value) = std::env::var(name)
        {
            env.push(format!("{name}={value}"));
            lent.push(name);
        }
    }
    lent
}

fn look_path(name: &str, env: &[String]) -> Result<PathBuf> {
    if name.contains('/') {
        return Ok(PathBuf::from(name));
    }
    let path = toolchain::get(env, "PATH")
        .map(String::from)
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        let f = dir.join(name);
        if let Ok(m) = std::fs::metadata(&f)
            && m.is_file()
            && m.permissions().mode() & 0o111 != 0
        {
            return Ok(f);
        }
    }
    Err(anyhow!("{name}: not found in PATH"))
}

/// The time a CPU sample covers: from one `/proc` scan to the next.
///
/// The scan runs on a blocking thread after the second's tick. Under load
/// that thread starts late, so the time between two ticks is not the time
/// between two scans: CPU time over 1.9 s divided by 1 s read 37 CPUs on a
/// host of 20, and the next sample read too few. A scan that fails moves
/// nothing, so the next sample covers both seconds.
#[derive(Debug)]
struct ScanInterval(Instant);

impl ScanInterval {
    /// Seconds since the previous scan, which `at` replaces.
    fn next(&mut self, at: Instant) -> f64 {
        let dt = at.saturating_duration_since(self.0).as_secs_f64();
        self.0 = at;
        dt
    }
}

#[cfg(test)]
mod tests;

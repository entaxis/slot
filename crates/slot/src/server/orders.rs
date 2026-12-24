//! The daemon's side of the order service ([`crate::orders`]): the
//! listener, the answers, and the job of a check.
//!
//! An order for a check is admitted in one order of steps: a known id
//! (the first answer again, `running`, or another content refused), the
//! tree, the check, the commit the tree holds, the pool, then the row of
//! the id is saved and the job is made. The job is one of the pool's, with
//! a number kept for it in the row: an order that was interrupted runs its
//! check again as the same job.
//!
//! The command of a check has the lock file of its id as its standard
//! input, locked. A command that outlives its daemon keeps the lock: the
//! daemon that starts reads `running` from it and starts no second one,
//! for that id and in that tree. An order for that tree waits for a lock
//! that no check of this daemon holds as long as git has on the copy.
//!
//! What the command of a check says reaches the order as the frames of its
//! job. The order keeps the end of it and writes it to the file of its id
//! before the first answer is saved ([`crate::orders::output`]); the order
//! `show` names that file to the caller that ordered the check.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio_rustls::TlsAcceptor;

use super::{Config, Server, Stop, now_ms};
use crate::orders::frame::{self, Check, Order, State};
use crate::orders::output::{self, Tail};
use crate::orders::rows::{self, Rows};
use crate::orders::{Settings, settings, tls, tree};
use crate::proto::{Frame, Request};
use crate::types::Chunk;

/// The longest a TLS handshake may take.
const HANDSHAKE: Duration = Duration::from_secs(10);

/// The longest the service waits for the line of an order, and for a
/// caller to take an answer.
const SILENCE: Duration = Duration::from_secs(600);

/// The connections the service has at a time.
const CONNECTIONS: usize = 16;

/// The git processes that ask what a tree holds, at a time.
const QUESTIONS: usize = 16;

/// How often a check that waits for its tree looks whether it is free.
const TREE_POLL: Duration = Duration::from_secs(1);

/// The variable of the tests that shortens each of the two times of git
/// ([`limits_of`]).
const GIT_MS: &str = "SLOT_TEST_ORDERS_GIT_MS";

/// The variable of the tests that shortens the time of a handshake.
const HANDSHAKE_MS: &str = "SLOT_TEST_ORDERS_HANDSHAKE_MS";

/// The variable of the tests that shortens the time the service waits for
/// a line, and a caller has to take an answer.
const SILENCE_MS: &str = "SLOT_TEST_ORDERS_SILENCE_MS";

/// One line for each of the three variables of the tests that `var` has,
/// with its name and the limit that results; `var` is the daemon's
/// environment. The variables are read in every build, because the tests
/// run the built daemon: a daemon that has one says so at its start.
fn test_variables(var: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let ms = |limit: Duration| limit.as_millis();
    let mut lines = Vec::new();
    if let Some(text) = var(GIT_MS) {
        let git = limits_of(Some(&text));
        let (ask, copy) = (ms(git.ask), ms(git.copy));
        let on = format!("{ask} ms for a question about a tree and {copy} ms on the copy");
        lines.push(format!("{GIT_MS} is set: git has {on}"));
    }
    if let Some(text) = var(HANDSHAKE_MS) {
        let limit = ms(limit_of(Some(&text), HANDSHAKE));
        lines.push(format!("{HANDSHAKE_MS} is set: a handshake has {limit} ms"));
    }
    if let Some(text) = var(SILENCE_MS) {
        let limit = ms(limit_of(Some(&text), SILENCE));
        let both = "a line of an order and the taking of an answer have";
        lines.push(format!("{SILENCE_MS} is set: {both} {limit} ms each"));
    }
    lines
}

/// A test seam: the limit `default`, shortened by the variable `name` of
/// the daemon's environment ([`limit_of`]).
fn test_ms(name: &str, default: Duration) -> Duration {
    let text = std::env::var(name).ok();
    limit_of(text.as_deref(), default)
}

/// The limit `default`, or the milliseconds that `text` names when they
/// are fewer; `text` is the text of such a variable. A value of these
/// variables shortens a limit and never lengthens it. 0 and a text that is
/// no number leave the limit as it is.
fn limit_of(text: Option<&str>, default: Duration) -> Duration {
    let ms = text.and_then(|text| text.parse::<u64>().ok());
    let named = ms.filter(|ms| *ms > 0).map(Duration::from_millis);
    named.map_or(default, |named| named.min(default))
}

/// The time each git command has. A test seam: [`GIT_MS`] in the daemon's
/// environment shortens each of the two times ([`limits_of`]).
fn limits() -> tree::Limits {
    let text = std::env::var(GIT_MS).ok();
    limits_of(text.as_deref())
}

/// The time each git command has when `text` is the text of that variable:
/// each of the two is the smaller of its own time and that one.
fn limits_of(text: Option<&str>) -> tree::Limits {
    let default = tree::Limits::default();
    tree::Limits {
        ask: limit_of(text, default.ask),
        copy: limit_of(text, default.copy),
    }
}

/// The order service of a daemon.
pub(super) struct Orders {
    settings: Settings,
    acceptor: TlsAcceptor,
    /// `orders-1` in the state directory: the lock file of each id, the
    /// home of each tree and the file of each output.
    dir: PathBuf,
    /// The rows of the orders. An order holds them across the write and
    /// the sync of a line. The pool does not take them under its own lock.
    store: Mutex<Rows>,
    /// What this daemon works on. Held for a look or a change in memory,
    /// across no write, no sync and no wait: the pool takes them under its
    /// own lock. Where both are held, the rows are taken first.
    marks: Mutex<Marks>,
    /// Counts up whenever what the question about some id reads changed.
    changed: watch::Sender<u64>,
    /// One order for a check is admitted at a time.
    admission: tokio::sync::Mutex<()>,
    /// One check runs in a tree at a time.
    turns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// git is asked about a tree by one order at a time.
    asks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Since when the held lock of an order has kept a tree, while this
    /// daemon saw no check run there: the first look that found it so. A
    /// look that finds the tree free or a check in it takes the time away.
    kept: Mutex<HashMap<String, Instant>>,
    /// The places among the questions: one for each git process that asks
    /// what a tree holds.
    questions: Arc<Semaphore>,
    /// The time a git command has.
    limits: tree::Limits,
    /// The time a handshake has.
    handshake: Duration,
    /// The time the service waits for a line, and a caller has to take an
    /// answer.
    silence: Duration,
    connections: Arc<Semaphore>,
}

/// The marks of the orders this daemon works on, beside their rows.
#[derive(Default)]
struct Marks {
    /// The orders this daemon carries out, by id.
    live: HashMap<String, Live>,
    /// The id of each of them, by the job of its check.
    jobs: HashMap<i64, String>,
    /// The ids whose check an earlier daemon made and this one saw end,
    /// while their result is saved.
    closing: HashSet<String>,
    /// The ids whose check an earlier daemon made and handed to this one
    /// while it ran, until this one sees it end.
    adopted: HashSet<String>,
    /// Those checks by their job: the id and what its order named.
    handed: HashMap<i64, (String, Check)>,
}

/// An order this daemon carries out.
struct Live {
    /// The lock file of the id, locked.
    lock: File,
    /// How the job ended, once the pool ended it.
    end: Option<JobEnd>,
}

/// How the pool ended the job of a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobEnd {
    /// Its command started, and the job ended with this exit code.
    Ran(i32),
    /// The job ended before its command started: it has no result.
    NotStarted,
}

/// What keeps a tree from the check of an order that has its turn there.
enum Kept {
    /// A check of another order that this daemon sees end: one that was
    /// handed to it, or one whose result is being saved.
    Check,
    /// The lock of this id, held, while this daemon sees no check run
    /// there: a command or git of a daemon before, or a process that such
    /// a command left.
    Lock(String),
}

/// What an order that has the turn of its tree finds there.
#[derive(Debug, PartialEq, Eq)]
enum Found {
    /// Nothing keeps the tree: its check may start.
    Free,
    /// The tree is kept: the order waits.
    Wait,
    /// The lock of this id has kept the tree for the time git has on the
    /// copy, while this daemon saw no check run there.
    Over(String),
}

/// What the question about an id reads.
enum Status {
    Unknown,
    /// The first answer, without its line feed.
    First(String),
    Running(i64),
    Interrupted(i64),
}

/// What became of an order for a check as it was admitted.
enum Admitted {
    /// The answer, without its line feed.
    Answer(String),
    /// The check is under way: the answer is its result.
    Started,
}

/// A check to carry out.
struct Work {
    id: String,
    check: Check,
    job: i64,
    repository: String,
    named: settings::Check,
    /// The home of the tree in the state directory.
    home: PathBuf,
    /// The objects of the tree's repository.
    objects: PathBuf,
}

impl Orders {
    /// The service the settings file of `cfg` names; `None` without one.
    /// A file that does not load leaves the service off, and so do a
    /// `PATH` of the daemon with an entry that is no absolute path and a
    /// git older than [`tree::GIT_SINCE`]: the daemon says why and goes on.
    pub(super) fn load(cfg: &Config) -> Option<Arc<Self>> {
        let path = cfg.orders_file.as_ref()?;
        let off = |why: &str| {
            eprintln!("slot: orders: {}: {why}; no order is taken", path.display());
            None
        };
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            // The service is off without the file. Only a file that was
            // named is missed.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if *path != settings::default_path() {
                    return off("no such file");
                }
                return None;
            }
            // A file that is there and cannot be looked at.
            Err(e) => return off(&e.to_string()),
        };
        if let Err(why) = settings::owners_alone(&meta) {
            return off(&why);
        }
        // A variable of the tests shortens a limit of this daemon: it says
        // which, and the limit that results.
        for line in test_variables(|name| std::env::var(name).ok()) {
            eprintln!("slot: orders: {line}");
        }
        // git and the command of a check are found by the daemon's `PATH`,
        // in the directory of a tree and of a copy, and git is one that
        // knows every switch the service sets.
        if let Err(why) = tree::usable(limits()) {
            eprintln!("slot: orders: {why}; no order is taken");
            return None;
        }
        match Self::open(path, cfg) {
            Ok(orders) => Some(Arc::new(orders)),
            Err(why) => {
                let path = path.display();
                eprintln!("slot: orders: {path}: {why}; no order is taken");
                None
            }
        }
    }

    fn open(path: &Path, cfg: &Config) -> Result<Self, String> {
        let settings = Settings::load(path)?;
        // A check that asks for a sandbox runs under a daemon that runs
        // every job in one, and under no other.
        if cfg.sandbox.is_none()
            && let Some(check) = settings.wants_sandbox()
        {
            let how = "`slot serve --sandbox`";
            return Err(format!(
                "{check}: sandbox = true, and the daemon has no sandbox ({how})"
            ));
        }
        let config = tls::server_config(&settings)?;
        Self::over(settings, config, &cfg.state_dir)
    }

    /// The service with the settings `settings` and the TLS settings
    /// `config`, over the rows and the folders of the state directory
    /// `state_dir`.
    fn over(
        settings: Settings,
        config: Arc<rustls::ServerConfig>,
        state_dir: &Path,
    ) -> Result<Self, String> {
        let dir = state_dir.join("orders-1");
        for sub in ["locks", "trees", output::DIR] {
            let sub = dir.join(sub);
            std::fs::create_dir_all(&sub).map_err(|e| format!("{}: {e}", sub.display()))?;
        }
        // The folder of the outputs is its owner's alone, as its files are.
        let outputs = dir.join(output::DIR);
        std::fs::set_permissions(&outputs, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("{}: {e}", outputs.display()))?;
        let rows = Rows::open(state_dir)
            .map_err(|e| format!("{}: {e}", state_dir.join(rows::FILE).display()))?;
        // The outputs beyond the bound of the settings are not kept: one
        // that a daemon before did not get to remove, and those over a
        // bound that is lower by now.
        for id in rows.beyond(settings.kept_outputs) {
            if let Err(e) = output::remove(&outputs, id) {
                eprintln!("slot: orders: order {id}: the file of its output: {e}");
            }
        }
        Ok(Self {
            settings,
            acceptor: TlsAcceptor::from(config),
            dir,
            store: Mutex::new(rows),
            marks: Mutex::new(Marks::default()),
            changed: watch::Sender::new(0),
            admission: tokio::sync::Mutex::new(()),
            turns: Mutex::new(HashMap::new()),
            asks: Mutex::new(HashMap::new()),
            kept: Mutex::new(HashMap::new()),
            questions: Arc::new(Semaphore::new(QUESTIONS)),
            limits: limits(),
            // Test seams, as above: the two times of a connection.
            handshake: test_ms(HANDSHAKE_MS, HANDSHAKE),
            silence: test_ms(SILENCE_MS, SILENCE),
            connections: Arc::new(Semaphore::new(CONNECTIONS)),
        })
    }

    /// The highest job number a row keeps.
    pub(super) fn highest_job(&self) -> i64 {
        self.store.lock().expect("rows lock").highest_job()
    }

    /// The orders this daemon carries out whose answer is not saved yet.
    pub(super) fn unanswered(&self) -> usize {
        let m = self.marks.lock().expect("marks lock");
        m.live.len() + m.closing.len()
    }

    /// Whether job `job` is the check of an order this daemon carries out.
    pub(super) fn runs(&self, job: i64) -> bool {
        let m = self.marks.lock().expect("marks lock");
        m.jobs.contains_key(&job)
    }

    /// The standard input of the command of job `job`: the lock file of
    /// its order, or why it cannot be handed on. `None` for a job that is
    /// no check of an order.
    pub(super) fn input(&self, job: i64) -> Option<std::io::Result<File>> {
        let m = self.marks.lock().expect("marks lock");
        let live = m.jobs.get(&job).and_then(|id| m.live.get(id))?;
        Some(live.lock.try_clone())
    }

    /// The orders whose check ended and whose answer is not saved yet.
    pub(super) fn ending(&self) -> usize {
        let m = self.marks.lock().expect("marks lock");
        let ended = m.live.values().filter(|live| live.end.is_some());
        ended.count() + m.closing.len()
    }

    /// Waits until no order is between the end of its check and its saved
    /// answer.
    pub(super) async fn answered(&self) {
        let mut changed = self.changed.subscribe();
        while self.ending() > 0 {
            if changed.changed().await.is_err() {
                return;
            }
        }
    }

    /// The jobs `jobs` ran when the daemon before handed them to this
    /// one. The id of each that is the check of an order reads `running`
    /// until this daemon saw the job end and saved its result.
    pub(super) fn adopt(&self, jobs: &[i64]) {
        let rows = self.store.lock().expect("rows lock");
        let mut m = self.marks.lock().expect("marks lock");
        let open = rows.open_rows().filter(|(_, _, job)| jobs.contains(job));
        for (id, check, job) in open {
            m.adopted.insert(id.to_string());
            m.handed.insert(job, (id.to_string(), check.clone()));
        }
    }

    /// The pool ended job `job` with `exit`; `started` says whether its
    /// command had started. For the check of an order this daemon carries
    /// out, the code is kept for its result, and a job that ended before
    /// its command started is marked as one without a result. For a
    /// check an earlier daemon made and handed over, the id and what it
    /// named come back: [`Self::save_adopted`] saves its result. Called
    /// while the job leaves the table of the pool, so that an order is
    /// never without its job and without the mark of its end. The order
    /// is found by the number of the job, among the marks alone: no row
    /// is read, and the rows are not waited for.
    pub(super) fn job_ended(&self, job: i64, exit: i32, started: bool) -> Option<(String, Check)> {
        let mut marks = self.marks.lock().expect("marks lock");
        let m = &mut *marks;
        if let Some(id) = m.jobs.get(&job) {
            if let Some(live) = m.live.get_mut(id) {
                live.end = Some(if started {
                    JobEnd::Ran(exit)
                } else {
                    JobEnd::NotStarted
                });
            }
            return None;
        }
        let (id, check) = m.handed.remove(&job)?;
        m.adopted.remove(&id);
        m.closing.insert(id.clone()).then_some((id, check))
    }

    /// Saves the result of the check `order` an earlier daemon made, whose
    /// job `job` ended with `exit`, off the path of the pool. `said` is
    /// the end of the job's output as the pool kept it, from the daemon
    /// before on, and the count of all its octets.
    pub(super) fn save_adopted(
        self: &Arc<Self>,
        order: (String, Check),
        job: i64,
        exit: i32,
        said: (Vec<Chunk>, u64),
    ) {
        let (id, check) = order;
        let mut tail = Tail::new(self.settings.output_octets);
        let (chunks, octets) = said;
        for chunk in chunks {
            tail.push(chunk.b.as_bytes());
        }
        tail.counted(octets);
        let orders = Arc::clone(self);
        let close = move || orders.close(&id, &check, job, exit, tail);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(close)),
            Err(_) => close(),
        }
    }

    /// Writes the end `tail` of the output of the order `id` to the file
    /// of that id, and returns what is saved of it. A check whose file
    /// cannot be written has its result all the same: the daemon's log
    /// says why, and the order `show` reads `output-gone`.
    fn keep(&self, id: &str, tail: Tail) -> Option<output::Kept> {
        match output::write(&self.outputs(), id, tail) {
            Ok(kept) => Some(kept),
            Err(e) => {
                eprintln!("slot: orders: order {id}: the file of its output: {e}");
                None
            }
        }
    }

    /// Removes the file of the output of the order `id`, which is one
    /// more than the settings keep.
    fn unkeep(&self, id: Option<String>) {
        if let Some(id) = id
            && let Err(e) = output::remove(&self.outputs(), &id)
        {
            eprintln!("slot: orders: order {id}: the file of its output: {e}");
        }
    }

    /// Saves the result of a check an earlier daemon made, with the end
    /// `tail` of its output.
    fn close(&self, id: &str, check: &Check, job: i64, exit: i32, tail: Tail) {
        let home = self.home(&check.tree);
        let limits = self.limits;
        // The file of the output, before the answer that says the check
        // ended.
        let kept = self.keep(id, tail);
        // The changed files at the start, as the daemon that made the check
        // kept them in the home of the tree.
        let at_start = tree::at_start(&home);
        // The command ended and gave the lock of the order back: git that
        // counts the changed files holds it now. Taken under the lock of
        // the rows, as every look at it is. A process the command left may
        // still hold the lock: git then gets the file without it, and the
        // result is saved all the same.
        let lock = {
            let _rows = self.store.lock().expect("rows lock");
            self.lock(id).or_else(|_| File::open(self.lock_path(id)))
        };
        let counted = at_start.and_then(|at_start| {
            let lock = lock.map_err(|e| format!("the lock of the order: {e}"))?;
            Ok::<_, String>((at_start, tree::changed(&home, &lock, limits)?))
        });
        let mut rows = self.store.lock().expect("rows lock");
        let saved = counted.and_then(|(changed_at_start, changed_at_end)| {
            let ended = State::Ended {
                job,
                commit: check.commit.clone(),
                changed_at_start,
                changed_at_end,
                exit,
            };
            let first = frame::answer(frame::CHECK, id, &ended);
            let saved = rows.save_first(id, &first, kept.as_ref(), now_ms());
            saved.map_err(|e| format!("{}: {e}", rows::FILE))
        });
        let over = rows.beyond(self.settings.kept_outputs).last().cloned();
        // The mark goes while the rows are held: a look, which takes the
        // rows first, finds the answer or the mark.
        self.marks.lock().expect("marks lock").closing.remove(id);
        drop(rows);
        if let Err(why) = saved {
            eprintln!("slot: orders: order {id}: {why}");
        }
        self.unkeep(over);
        self.tell();
    }

    /// What the question about an id reads changed.
    fn tell(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    fn home(&self, tree: &str) -> PathBuf {
        self.dir.join("trees").join(tree)
    }

    fn lock_path(&self, id: &str) -> PathBuf {
        self.dir.join("locks").join(format!("{id}.lock"))
    }

    /// The folder of the files of the outputs, one for each id.
    fn outputs(&self) -> PathBuf {
        self.dir.join(output::DIR)
    }

    /// Whether a process holds the lock file of the id `id`: the command
    /// of its check runs. Called under the lock of the rows, as [`Self::lock`]
    /// is: the look and the taking of a lock do not meet.
    fn held(&self, id: &str) -> bool {
        let Ok(file) = File::open(self.lock_path(id)) else {
            return false;
        };
        match file.try_lock_shared() {
            Ok(()) => {
                // Given back explicitly: a child forked at this moment
                // keeps a copy of the descriptor until it execs.
                let _ = file.unlock();
                false
            }
            Err(TryLockError::WouldBlock) => true,
            Err(TryLockError::Error(_)) => false,
        }
    }

    /// The lock file of the id `id`, locked by this daemon.
    fn lock(&self, id: &str) -> std::io::Result<File> {
        let path = self.lock_path(id);
        let mut made = OpenOptions::new();
        made.create(true).append(true).mode(0o600);
        drop(made.open(&path)?);
        // Opened for reading alone: it is the standard input of a command.
        let file = File::open(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => {
                Err(std::io::Error::other("the lock file of the id is held"))
            }
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    /// What the question about the id `id` reads, with the rows held: an
    /// answer is saved and the mark of its order taken away under them, so
    /// a look finds one of the two.
    fn status(&self, rows: &Rows, id: &str) -> Status {
        let Some(row) = rows.get(id) else {
            return Status::Unknown;
        };
        if let Some(first) = &row.first {
            return Status::First(first.clone());
        }
        let job = row.job.unwrap_or_default();
        let ours = {
            let m = self.marks.lock().expect("marks lock");
            m.live.contains_key(id) || m.closing.contains(id) || m.adopted.contains(id)
        };
        if ours || self.held(id) {
            Status::Running(job)
        } else {
            Status::Interrupted(job)
        }
    }

    /// What keeps the tree `tree` from the check of the order `id`, beside
    /// the checks this daemon carries out, which the turn of the tree waits
    /// for: a check of another order that was handed to this daemon or
    /// whose result is being saved, and without one the held lock of
    /// another order. `None` for a tree that is free.
    fn busy(&self, tree: &str, id: &str) -> Option<Kept> {
        let rows = self.store.lock().expect("rows lock");
        let mut lock = None;
        for (other, check, _) in rows.open_rows() {
            if other == id || check.tree != tree {
                continue;
            }
            let (live, kept) = {
                let m = self.marks.lock().expect("marks lock");
                let kept = m.closing.contains(other) || m.adopted.contains(other);
                (m.live.contains_key(other), kept)
            };
            if live {
                continue;
            }
            if kept {
                return Some(Kept::Check);
            }
            if lock.is_none() && self.held(other) {
                lock = Some(Kept::Lock(other.to_string()));
            }
        }
        lock
    }

    /// What the order `id`, which has the turn of the tree `tree`, finds
    /// there at `now`. A check of the service is waited for without a
    /// limit. A held lock without one is waited for as long as git has on
    /// the copy ([`tree::Limits`]), counted from the first look that found
    /// the tree so: the orders that wait for the tree one after another
    /// share that time.
    fn found(&self, tree: &str, id: &str, now: Instant) -> Found {
        let kept = self.busy(tree, id);
        if !matches!(kept, Some(Kept::Lock(_))) {
            // The tree is free, or a check runs there: no time counts.
            self.kept.lock().expect("kept lock").remove(tree);
        }
        let other = match kept {
            Some(Kept::Lock(other)) => other,
            Some(Kept::Check) => return Found::Wait,
            None => return Found::Free,
        };
        let since = {
            let mut kept = self.kept.lock().expect("kept lock");
            *kept.entry(tree.to_string()).or_insert(now)
        };
        if now.saturating_duration_since(since) < self.limits.copy {
            return Found::Wait;
        }
        Found::Over(other)
    }

    /// The processes that have the lock file of the id `id` open, as
    /// `/proc` names them, for the log.
    async fn holders(&self, id: &str) -> String {
        let (path, own) = (self.lock_path(id), std::process::id());
        let read = tokio::task::spawn_blocking(move || crate::jobserver::holders(&path, own));
        let holders = read.await.ok().flatten().unwrap_or_default();
        if holders.is_empty() {
            return "no process that the daemon can read".into();
        }
        let name = |h: &crate::jobserver::Holder| format!("process {} ({})", h.pid, h.comm);
        let named: Vec<String> = holders.iter().map(name).collect();
        named.join(", ")
    }

    /// The question of the tree `tree`: who holds it asks git about it.
    fn ask(&self, tree: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut g = self.asks.lock().expect("asks lock");
        Arc::clone(g.entry(tree.to_string()).or_default())
    }

    /// What the tree `tree` in `dir` holds, as git says, or the name of the
    /// refusal. One order of a tree asks at a time, and [`QUESTIONS`] of all
    /// trees: one more is `pool-cannot-take`. git is asked on a thread of
    /// its own, which has the question of the tree and a place among the
    /// questions and gives both back when git has ended: a caller that goes
    /// away meanwhile frees neither. That thread is none of the runtime's,
    /// which waits for the end of each job of the pool on its own, and it
    /// takes no lock of the pool or of the rows.
    async fn ask_git(&self, tree: &str, dir: PathBuf) -> Result<tree::Held, &'static str> {
        let ask = self.ask(tree);
        // The wait for the question of the tree is the caller's, and holds
        // nothing.
        let asking = ask.lock_owned().await;
        let Ok(place) = Arc::clone(&self.questions).try_acquire_owned() else {
            return Err(frame::POOL_CANNOT_TAKE);
        };
        let limits = self.limits;
        let (said, answer) = tokio::sync::oneshot::channel();
        let git = std::thread::Builder::new().name("slot-orders-git".into());
        let started = git.spawn(move || {
            let held = tree::held(&dir, limits);
            // git has ended: the next order of the tree may ask.
            drop(asking);
            drop(place);
            let _ = said.send(held);
        });
        if let Err(e) = started {
            eprintln!("slot: orders: tree {tree}: no thread to ask git on: {e}");
            return Err(frame::SERVICE_FAILED);
        }
        match answer.await {
            Ok(Ok(held)) => Ok(held),
            // git ran and named no commit in that directory.
            Ok(Err(tree::NoAnswer::Refused(why))) => {
                eprintln!("slot: orders: tree {tree}: {why}");
                Err(frame::TREE_UNKNOWN)
            }
            Ok(Err(tree::NoAnswer::Failed(why))) => {
                eprintln!("slot: orders: tree {tree}: {why}");
                Err(frame::SERVICE_FAILED)
            }
            // The thread ended without a word.
            Err(_) => Err(frame::SERVICE_FAILED),
        }
    }

    /// The turn of the tree `tree`: who holds it runs a check there.
    fn turn(&self, tree: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut g = self.turns.lock().expect("turns lock");
        Arc::clone(g.entry(tree.to_string()).or_default())
    }

    /// The answer to the line `line` of an order of the caller `caller`,
    /// without its line feed.
    async fn answer(self: &Arc<Self>, server: &Arc<Server>, line: &[u8], caller: &str) -> String {
        match frame::parse(line) {
            Err(r) => frame::refusal(r.order, r.id.as_deref(), r.refusal),
            Ok(Order::Look { id }) => self.look(&id),
            Ok(Order::Show { id }) => self.show(&id, caller).await,
            Ok(Order::Check { id, check }) => self.check(server, &id, &check, caller).await,
        }
    }

    /// The file with the output of the ended check of the id `id`, for the
    /// caller `caller`: its path, its length, its SHA-256 and the octets
    /// the limit left out, as they were saved with the first answer of the
    /// id. The file is read and compared with what was saved: another file
    /// or none is `output-gone`. Saves nothing and writes nothing.
    async fn show(&self, id: &str, caller: &str) -> String {
        let refuse = |refusal| frame::refusal(Some(frame::SHOW), Some(id), refusal);
        let (status, kept) = {
            let rows = self.store.lock().expect("rows lock");
            let Some(row) = rows.get(id) else {
                return refuse(frame::ID_UNKNOWN);
            };
            // The output of a check is shown to the caller whose order
            // saved its row, and to no other.
            if row.caller.as_deref() != Some(caller) {
                return refuse(frame::ID_OF_OTHER_CALLER);
            }
            (self.status(&rows, id), row.output.clone())
        };
        let first = match status {
            Status::Unknown => return refuse(frame::ID_UNKNOWN),
            Status::Running(_) => return refuse(frame::CHECK_NOT_ENDED),
            // Nothing works on the order, and no run of its check ended.
            Status::Interrupted(_) => return refuse(frame::CHECK_WITHOUT_RESULT),
            Status::First(first) => frame::first(&first),
        };
        match first {
            Some(State::Ended { .. }) => {}
            // A lasting refusal: the check did not run.
            Some(_) => return refuse(frame::CHECK_WITHOUT_RESULT),
            None => return refuse(frame::SERVICE_FAILED),
        }
        let Some(kept) = kept else {
            return refuse(frame::OUTPUT_GONE);
        };
        let dir = self.outputs();
        let (at, name, saved) = (dir.clone(), id.to_string(), kept.clone());
        let found = tokio::task::spawn_blocking(move || output::is_kept(&at, &name, &saved));
        if !found.await.unwrap_or(false) {
            return refuse(frame::OUTPUT_GONE);
        }
        let path = dir.join(id);
        let line = path.to_str().and_then(|path| {
            let shown = frame::Shown {
                path,
                length: kept.length,
                sha256: &kept.sha256,
                left_out: kept.left_out,
            };
            frame::shown(id, &shown)
        });
        line.unwrap_or_else(|| {
            let path = path.display();
            eprintln!("slot: orders: order {id}: no line of an answer holds the path {path}");
            refuse(frame::SERVICE_FAILED)
        })
    }

    /// What became of the id `id`. Saves nothing.
    fn look(&self, id: &str) -> String {
        let status = {
            let rows = self.store.lock().expect("rows lock");
            self.status(&rows, id)
        };
        let refuse = |refusal| frame::refusal(Some(frame::LOOK), Some(id), refusal);
        let state = match status {
            Status::Unknown => return refuse(frame::ID_UNKNOWN),
            Status::First(first) => frame::first(&first),
            Status::Running(job) => Some(State::Running { job }),
            Status::Interrupted(job) => Some(State::Interrupted { job }),
        };
        match state {
            Some(state) => frame::answer(frame::LOOK, id, &state),
            // A first answer that names no state.
            None => refuse(frame::SERVICE_FAILED),
        }
    }

    /// The one answer to the order of a check: a refusal, the first
    /// answer of a known id, `running`, or the result when the check
    /// ended.
    async fn check(
        self: &Arc<Self>,
        server: &Arc<Server>,
        id: &str,
        check: &Check,
        caller: &str,
    ) -> String {
        // Made before the order is admitted, so no end is missed.
        let mut changed = self.changed.subscribe();
        let admitted = self.admit(server, id, check, caller).await;
        if let Admitted::Answer(answer) = admitted {
            return answer;
        }
        let failed = || frame::refusal(Some(frame::CHECK), Some(id), frame::SERVICE_FAILED);
        loop {
            let status = {
                let rows = self.store.lock().expect("rows lock");
                self.status(&rows, id)
            };
            match status {
                Status::First(first) => return first,
                Status::Running(_) => {}
                // Nothing works on the order any more, and it has no result.
                Status::Unknown | Status::Interrupted(_) => return failed(),
            }
            if changed.changed().await.is_err() {
                return failed();
            }
        }
    }

    /// What a known id reads: its first answer again, `running`, or a
    /// refusal for another content, as the answer. Otherwise the job number
    /// kept for an order that was interrupted, or none for a new id.
    fn known(&self, id: &str, check: &Check) -> Result<Option<i64>, Admitted> {
        let rows = self.store.lock().expect("rows lock");
        let Some(row) = rows.get(id) else {
            return Ok(None);
        };
        if row.check != *check {
            let other = frame::refusal(Some(frame::CHECK), Some(id), frame::ID_HAS_OTHER_CONTENT);
            return Err(Admitted::Answer(other));
        }
        match self.status(&rows, id) {
            Status::First(first) => Err(Admitted::Answer(first)),
            Status::Running(job) => {
                let running = State::Running { job };
                Err(Admitted::Answer(frame::answer(frame::CHECK, id, &running)))
            }
            Status::Interrupted(job) => Ok(Some(job)),
            Status::Unknown => Ok(None),
        }
    }

    /// Admits the order of a check: every refusal comes before the row of
    /// the id is saved, and the row before the job. git is asked about the
    /// tree first ([`Self::ask_git`]), by one order of that tree at a time;
    /// an order of another tree does not wait for it. What follows is done
    /// for one order at a time and waits for no process and no caller, only
    /// for the write of a row. The row names `caller`, whose order it is.
    async fn admit(
        self: &Arc<Self>,
        server: &Arc<Server>,
        id: &str,
        check: &Check,
        caller: &str,
    ) -> Admitted {
        let refuse =
            |refusal: &str| Admitted::Answer(frame::refusal(Some(frame::CHECK), Some(id), refusal));
        // A known id: its first answer again, `running`, or, for an order
        // that was interrupted, the check again as the same job.
        if let Err(answer) = self.known(id, check) {
            return answer;
        }
        // The tree, the check of its repository, the commit it holds.
        let mut holders = tree::holders(&self.settings, &check.tree);
        if holders.len() > 1 {
            let names: Vec<&str> = holders.iter().map(|f| f.repository.as_str()).collect();
            let names = names.join(", ");
            let why = "in the folders of more than one repository";
            eprintln!("slot: orders: tree {}: {why} ({names})", check.tree);
        }
        let Some(found) = (holders.len() == 1).then(|| holders.remove(0)) else {
            return refuse(frame::TREE_UNKNOWN);
        };
        let repository = self.settings.repositories.get(&found.repository);
        let Some(named) = repository.and_then(|r| r.checks.get(&check.name)) else {
            return refuse(frame::CHECK_UNKNOWN);
        };
        let held = match self.ask_git(&check.tree, found.dir.clone()).await {
            Ok(held) => held,
            Err(refusal) => return refuse(refusal),
        };
        let _one = self.admission.lock().await;
        // The id again: the same order may have been admitted meanwhile.
        let kept = match self.known(id, check) {
            Ok(kept) => kept,
            Err(answer) => return answer,
        };
        if held.commit != check.commit {
            // An id that has a job keeps it: nothing is saved, and the same
            // order may be sent again.
            if kept.is_some() {
                return refuse(frame::COMMIT_NOT_HELD);
            }
            // For a new id the refusal lasts: it is saved as the first
            // answer of the id.
            let first = frame::refusal(Some(frame::CHECK), Some(id), frame::COMMIT_NOT_HELD);
            let saved = {
                let mut rows = self.store.lock().expect("rows lock");
                rows.save_refused(id, check, &first, now_ms(), caller)
            };
            if let Err(e) = saved {
                eprintln!("slot: orders: {}: {e}", rows::FILE);
                return refuse(frame::SERVICE_FAILED);
            }
            self.tell();
            return Admitted::Answer(first);
        }
        // The pool: a daemon that stops takes no job, and a check that
        // needs a device this host has not would never start.
        if !crate::devices::missing(&named.needs, &server.cfg.devices).is_empty() {
            return refuse(frame::POOL_CANNOT_TAKE);
        }
        // The orders this daemon carries out at a time have a bound.
        if self.unanswered() >= self.settings.open_orders {
            return refuse(frame::POOL_CANNOT_TAKE);
        }
        let job = {
            let mut g = server.inner.lock().expect("server lock");
            if server.draining.load(Ordering::SeqCst) || g.handing_over {
                return refuse(frame::POOL_CANNOT_TAKE);
            }
            kept.unwrap_or_else(|| g.give_id())
        };
        // The row of the id, saved before the job is made. The lock of the
        // id is taken under the lock of the rows, as every look at it is:
        // no look finds it at the moment it is taken.
        {
            let mut rows = self.store.lock().expect("rows lock");
            let lock = match self.lock(id) {
                Ok(lock) => lock,
                Err(e) => {
                    eprintln!("slot: orders: order {id}: {e}");
                    return refuse(frame::SERVICE_FAILED);
                }
            };
            if kept.is_none()
                && let Err(e) = rows.save(id, check, job, now_ms(), caller)
            {
                eprintln!("slot: orders: {}: {e}", rows::FILE);
                return refuse(frame::SERVICE_FAILED);
            }
            let live = Live { lock, end: None };
            // The mark of the order, while its row is held: a look finds
            // the row with it.
            let mut m = self.marks.lock().expect("marks lock");
            m.jobs.insert(job, id.to_string());
            m.live.insert(id.to_string(), live);
        }
        let work = Work {
            id: id.to_string(),
            check: check.clone(),
            job,
            repository: found.repository,
            named: named.clone(),
            home: self.home(&check.tree),
            objects: held.objects,
        };
        let (orders, server) = (Arc::clone(self), Arc::clone(server));
        tokio::spawn(async move { orders.carry_out(&server, &work).await });
        Admitted::Started
    }

    /// Carries out the check `w` and saves its result as the first answer
    /// of its id. An order whose check could not be carried out keeps its
    /// row without an answer: nothing works on it then, and the same order
    /// may be sent again.
    async fn carry_out(self: &Arc<Self>, server: &Arc<Server>, w: &Work) {
        let result = self.run(server, w).await;
        let (saved, over) = {
            let mut rows = self.store.lock().expect("rows lock");
            let saved = result.and_then(|(first, kept)| {
                let saved = rows.save_first(&w.id, &first, kept.as_ref(), now_ms());
                saved.map_err(|e| format!("{}: {e}", rows::FILE))
            });
            let over = rows.beyond(self.settings.kept_outputs).last().cloned();
            // The mark goes while the rows are held: a look finds the
            // answer or the mark.
            let mut m = self.marks.lock().expect("marks lock");
            m.live.remove(&w.id);
            m.jobs.remove(&w.job);
            (saved, over)
        };
        if let Err(why) = saved
            && !why.is_empty()
        {
            eprintln!("slot: orders: order {}: {why}", w.id);
        }
        self.unkeep(over);
        self.tell();
    }

    /// Runs the check `w` as a job of the pool, in the copy of its commit,
    /// and returns the line of its result with what is saved of the file
    /// of its output, which is written by then. An empty error when a
    /// handover took the job: the daemon that starts sees it end.
    async fn run(
        self: &Arc<Self>,
        server: &Arc<Server>,
        w: &Work,
    ) -> Result<(String, Option<output::Kept>), String> {
        let tree = &w.check.tree;
        let turn = self.turn(tree);
        let _turn = turn.lock().await;
        loop {
            match self.found(tree, &w.id, Instant::now()) {
                Found::Free => break,
                Found::Wait => tokio::time::sleep(TREE_POLL).await,
                // Nothing of the order but its row is saved: the same
                // order may be sent again.
                Found::Over(other) => {
                    let (s, open) = (self.limits.copy.as_secs(), self.holders(&other).await);
                    let kept = format!("the lock of the order {other} has kept the tree {tree}");
                    let why = "and this daemon sees no check run there";
                    return Err(format!(
                        "{kept} for {s} s, {why}; its file is open in {open}"
                    ));
                }
            }
        }
        // git works on the copy as a part of the order: it holds the lock
        // of the order, as the command of the check does after it.
        let lock = {
            let m = self.marks.lock().expect("marks lock");
            m.live.get(&w.id).map(|live| live.lock.try_clone())
        };
        let lock = match lock {
            Some(Ok(lock)) => Arc::new(lock),
            Some(Err(e)) => return Err(format!("the lock of the order: {e}")),
            None => return Err("the order is not carried out by this daemon".into()),
        };
        // The names the check takes over from the daemon's environment,
        // and nothing else of it.
        let taken = w.named.env.iter().filter_map(|name| {
            let value = std::env::var(name).ok()?;
            Some(format!("{name}={value}"))
        });
        let env: Vec<String> = taken.collect();
        let copy = tree::copy(&w.home);
        let (home, objects, commit) = (w.home.clone(), w.objects.clone(), w.check.commit.clone());
        let limits = self.limits;
        let held = Arc::clone(&lock);
        let (argv, vars, at) = (w.named.argv.clone(), env.clone(), copy.clone());
        let renewed = tokio::task::spawn_blocking(move || {
            let at_start = tree::renew(&home, &objects, &commit, &held, limits)?;
            // The target directory of the check where it is a path in the
            // copy, as the pool works it out for the job from the files of
            // the commit: a sandbox binds it by that path, so a link that
            // a check left on the way to it goes.
            let target = crate::evict::target_dir(&argv, &vars, &at);
            let written = target.as_deref().and_then(|t| t.strip_prefix(&at).ok());
            let mut link = None;
            if let Some(written) = written {
                link = tree::remove_left_link(&home, written, &held, limits)?;
            }
            tree::keep_at_start(&home, at_start)?;
            Ok::<_, String>((at_start, link))
        });
        let (changed_at_start, link) = renewed.await.map_err(|e| e.to_string())??;
        // In the sandbox a job writes its target directory by its path in
        // the copy. With a link of the commit on that path the check does
        // not run and no job is made: the order has an answer that says the
        // commit cannot be checked, and it is the first answer of its id.
        // The link is named in the log alone.
        if let Some(link) = link.filter(|_| server.cfg.sandbox.is_some()) {
            let at = link.display();
            eprintln!(
                "slot: orders: order {}: the commit holds the symbolic link `{at}` on the way to \
                 the target directory of the check; in the sandbox the check does not run",
                w.id
            );
            let (order, id) = (Some(frame::CHECK), Some(w.id.as_str()));
            let refusal = frame::refusal(order, id, frame::COMMIT_NOT_CHECKABLE);
            return Ok((refusal, None));
        }
        // The copy is no repository: the project of its job is the
        // repository of the settings and is not asked of git, so no git
        // command but the service's own runs there. The record of the job
        // carries it, for every reader of the job log.
        crate::project::set(&copy, &w.repository);
        let req = Request {
            argv: w.named.argv.clone(),
            cwd: copy.to_string_lossy().into_owned(),
            env,
            repo: w.repository.clone(),
            client: crate::orders::client(&w.id),
            priority: Some(w.named.priority),
            timeout_s: w.named.timeout_s,
            needs: w.named.needs.clone(),
            // The copy is on this host alone.
            local_reason: "the check of an order".into(),
            ..Request::default()
        };
        let (gone_tx, gone_rx) = watch::channel(false);
        // Whether the job was cancelled, read after its end.
        let stopped = gone_rx.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        // The user of the daemon may cancel the job.
        let stop = Stop {
            uid: Some(nix::unistd::getuid().as_raw()),
            gone: Arc::new(gone_tx),
            frames: tx.clone(),
        };
        let kept = Some((w.job, now_ms(), Vec::new()));
        let job = server.run_job(req, tx, gone_rx, Some(stop), None, kept);
        tokio::pin!(job);
        // What the command says on its two outputs comes as the frames of
        // the job, in the order the daemon read them: the end of it is
        // kept for the file of the order, and no line of the daemon has a
        // part of it. What the daemon says about a request it does not
        // queue is kept for the log.
        let mut tail = Tail::new(self.settings.output_octets);
        let (mut said, mut open) = (String::new(), true);
        let done = loop {
            tokio::select! {
                done = &mut job => break done,
                frame = rx.recv(), if open => match frame {
                    Some(Frame::Info { msg }) => said = msg,
                    Some(Frame::Out { b } | Frame::Err { b }) => tail.push(b.as_bytes()),
                    Some(_) => {}
                    None => open = false,
                },
            }
        };
        if done.is_none() {
            return Err(String::new());
        }
        while let Ok(frame) = rx.try_recv() {
            match frame {
                Frame::Info { msg } => said = msg,
                Frame::Out { b } | Frame::Err { b } => tail.push(b.as_bytes()),
                _ => {}
            }
        }
        let ended = {
            let m = self.marks.lock().expect("marks lock");
            m.live.get(&w.id).and_then(|live| live.end)
        };
        let exit = match ended {
            Some(JobEnd::Ran(exit)) => exit,
            // A job that ended before its command started has no result:
            // no descriptor for the lock or the pipes, no process, a
            // launcher that is not found, a sandbox whose first process
            // the daemon does not hold, a job cancelled in the queue or
            // while its sandbox started.
            Some(JobEnd::NotStarted) => {
                let job = w.job;
                let cancelled = *stopped.borrow();
                // The daemon's user took the job back: the reason says so.
                if cancelled {
                    return Err(format!(
                        "job {job} was cancelled before its command started: {said}"
                    ));
                }
                return Err(format!(
                    "job {job} ended before its command started: {said}"
                ));
            }
            // Neither has a request the daemon answered without a job of
            // the pool, as for a program that is not there.
            None => return Err(format!("the pool made no job: {said}")),
        };
        let home = w.home.clone();
        let counted = tokio::task::spawn_blocking(move || tree::changed(&home, &lock, limits));
        let changed_at_end = counted.await.map_err(|e| e.to_string())??;
        let ended = State::Ended {
            job: w.job,
            commit: w.check.commit.clone(),
            changed_at_start,
            changed_at_end,
            exit,
        };
        // The file of the output, before the answer that says the check
        // ended is saved.
        let (orders, id) = (Arc::clone(self), w.id.clone());
        let kept = tokio::task::spawn_blocking(move || orders.keep(&id, tail));
        let kept = kept.await.ok().flatten();
        Ok((frame::answer(frame::CHECK, &w.id, &ended), kept))
    }

    /// Serves one connection: a caller that shows the certificate the
    /// settings ask for sends orders, one line each, and reads the answer
    /// to each before the next is read.
    async fn connection(self: &Arc<Self>, server: &Arc<Server>, tcp: TcpStream) {
        let accepted = tokio::time::timeout(self.handshake, self.acceptor.accept(tcp)).await;
        let Ok(Ok(tls)) = accepted else {
            return;
        };
        // Who the caller is among those the settings name: the certificate
        // it showed. Every caller shows one, or the handshake fails.
        let shown = tls.get_ref().1.peer_certificates();
        let first = shown.and_then(<[_]>::first);
        let Some(caller) = first.map(crate::orders::tls::caller) else {
            return;
        };
        let mut stream = BufReader::new(tls);
        loop {
            let mut line = Vec::new();
            let mut limited = (&mut stream).take(frame::MAX_LINE as u64);
            let read = limited.read_until(b'\n', &mut line);
            // The silence counts while the service waits for a line, not
            // while a caller waits for the result of its check.
            let Ok(Ok(_)) = tokio::time::timeout(self.silence, read).await else {
                return;
            };
            let whole = line.last() == Some(&b'\n');
            if !whole && line.len() < frame::MAX_LINE {
                // An unfinished last line is no order.
                return;
            }
            let answer = if whole {
                line.pop();
                let answer = self.answer(server, &line, &caller);
                tokio::pin!(answer);
                let mut watching = true;
                loop {
                    tokio::select! {
                        answer = &mut answer => break answer,
                        read = stream.fill_buf(), if watching => match read {
                            // The next order is there, or the caller sends
                            // no more and reads on: either is read after
                            // this answer.
                            Ok(_) => watching = false,
                            // The connection broke. The order goes on to
                            // its end.
                            Err(_) => return,
                        },
                    }
                }
            } else {
                frame::refusal(None, None, frame::ORDER_NOT_READABLE)
            };
            // A caller has the same time to take its answer.
            let line = format!("{answer}\n");
            let send = async {
                stream.write_all(line.as_bytes()).await?;
                stream.flush().await
            };
            let Ok(Ok(())) = tokio::time::timeout(self.silence, send).await else {
                return;
            };
            if !whole {
                // Where the next line starts is not known: the answer is
                // the last line of the service. What the caller still sends
                // is read to its end and dropped, in the time the service
                // waits for a line, so that the answer reaches a caller
                // that reads after it has sent.
                let _ = stream.shutdown().await;
                let mut dropped = tokio::io::sink();
                let rest = tokio::io::copy(&mut stream, &mut dropped);
                let _ = tokio::time::timeout(self.silence, rest).await;
                return;
            }
        }
    }
}

/// Listens for orders on the address of the settings until the daemon
/// ends, also while it stops: an order for a check is then refused by
/// name. It says the address the listener has: with port 0 in the
/// settings, the port the system gave it.
pub(super) async fn serve(server: Arc<Server>, orders: Arc<Orders>) {
    let addr = orders.settings.listen;
    let listener = match TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("slot: orders: listen on {addr}: {e}; no order is taken");
            return;
        }
    };
    let bound = listener.local_addr().unwrap_or(addr);
    eprintln!("slot: orders: listening on {bound}");
    loop {
        let Ok((tcp, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        // A connection more than the service has at a time is closed.
        let Ok(permit) = Arc::clone(&orders.connections).try_acquire_owned() else {
            continue;
        };
        let (server, orders) = (Arc::clone(&server), Arc::clone(&orders));
        tokio::spawn(async move {
            let _permit = permit;
            orders.connection(&server, tcp).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use rustls::server::{ClientHello, ResolvesServerCert};
    use rustls::sign::CertifiedKey;

    use super::*;

    /// A resolver of certificates that has none.
    #[derive(Debug)]
    struct NoCertificate;

    impl ResolvesServerCert for NoCertificate {
        fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            None
        }
    }

    /// The service over the state directory `state`, with settings that
    /// name no repository. Its listener is not started.
    fn service(state: &Path) -> Orders {
        let settings = Settings {
            listen: "127.0.0.1:1".parse().unwrap(),
            certificate: PathBuf::new(),
            key: PathBuf::new(),
            client_ca: PathBuf::new(),
            client_name: String::new(),
            open_orders: 1,
            output_octets: 8,
            kept_outputs: 1,
            repositories: std::collections::BTreeMap::new(),
        };
        let config = rustls::ServerConfig::builder_with_provider(tls::provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(NoCertificate));
        Orders::over(settings, Arc::new(config), state).unwrap()
    }

    #[test]
    fn the_end_of_a_job_is_marked_while_the_rows_are_held_for_a_save() {
        let d = tempfile::tempdir().unwrap();
        // The row of an order whose check an earlier daemon made as job 7
        // and handed to this one.
        let check = row(d.path());
        let orders = Arc::new(service(d.path()));
        orders.adopt(&[7]);
        // What an order holds while its line is written and synced.
        let saving = orders.store.lock().unwrap();
        // What the pool does under its own lock when a job ends, and what
        // it asks before a stop and a reload.
        let (said, pool) = std::sync::mpsc::channel();
        let at_the_pool = Arc::clone(&orders);
        std::thread::spawn(move || {
            let ended = at_the_pool.job_ended(7, 0, true);
            let left = (at_the_pool.ending(), at_the_pool.unanswered());
            let _ = said.send((ended, at_the_pool.runs(7), left));
        });
        // The thread has 60 s to say it: one that waits for the rows has
        // said nothing by then.
        let seen = pool.recv_timeout(Duration::from_secs(60));
        drop(saving);
        let (ended, runs, left) = seen.expect("the pool waited for the rows");
        assert_eq!(ended, Some(("o-1".to_string(), check)));
        assert!(!runs);
        assert_eq!(left, (1, 1));
    }

    /// The row of an order `o-1` for the tree `t1`, whose check is job 7,
    /// in the state directory `state`.
    fn row(state: &Path) -> Check {
        let check = Check {
            tree: "t1".into(),
            commit: "0".repeat(40),
            name: "a".into(),
        };
        let mut rows = Rows::open(state).unwrap();
        rows.save("o-1", &check, 7, 1, "c-1").unwrap();
        check
    }

    /// What the order `show` of the id `id` reads for the caller `caller`,
    /// as the name of its refusal or the state of its answer.
    fn shown(orders: &Orders, id: &str, caller: &str) -> String {
        let runtime = tokio::runtime::Builder::new_current_thread().build();
        let line = runtime.unwrap().block_on(orders.show(id, caller));
        let answer: serde_json::Value = serde_json::from_str(&line).unwrap();
        let named = answer["refusal"].as_str().or(answer["state"].as_str());
        named.unwrap_or_default().to_string()
    }

    #[test]
    fn the_output_of_a_handed_over_check_is_the_end_the_pool_kept_of_it() {
        let d = tempfile::tempdir().unwrap();
        let check = row(d.path());
        let orders = Arc::new(service(d.path()));
        orders.adopt(&[7]);
        assert_eq!(shown(&orders, "o-1", "c-1"), frame::CHECK_NOT_ENDED);
        let ended = orders.job_ended(7, 1, true);
        assert_eq!(ended, Some(("o-1".to_string(), check.clone())));
        // What the pool kept of the job's output: two parts, the end of 30
        // octets. The settings keep 8 of an output.
        let mut tail = Tail::new(orders.settings.output_octets);
        for part in ["abcdef", "ghijkl"] {
            tail.push(part.as_bytes());
        }
        tail.counted(30);
        let kept = orders.keep("o-1", tail).unwrap();
        assert_eq!((kept.length, kept.left_out), (8, 22));
        let file = d.path().join("orders-1/output/o-1");
        assert_eq!(std::fs::read(&file).unwrap(), b"efghijkl");
        // Saved with the first answer, it is what the order `show` names,
        // to the caller of the order alone.
        let first = State::Ended {
            job: 7,
            commit: check.commit,
            changed_at_start: 0,
            changed_at_end: 0,
            exit: 1,
        };
        let first = frame::answer(frame::CHECK, "o-1", &first);
        let mut rows = orders.store.lock().unwrap();
        rows.save_first("o-1", &first, Some(&kept), 2).unwrap();
        drop(rows);
        orders.marks.lock().unwrap().closing.remove("o-1");
        assert_eq!(shown(&orders, "o-1", "c-1"), frame::SHOWN);
        assert_eq!(shown(&orders, "o-1", "c-2"), frame::ID_OF_OTHER_CALLER);
        assert_eq!(shown(&orders, "o-0", "c-1"), frame::ID_UNKNOWN);
        std::fs::write(&file, "efghijkL").unwrap();
        assert_eq!(shown(&orders, "o-1", "c-1"), frame::OUTPUT_GONE);
    }

    #[test]
    fn a_row_without_a_caller_or_without_an_output_has_nothing_to_show() {
        let d = tempfile::tempdir().unwrap();
        let check = row(d.path());
        let first = State::Ended {
            job: 7,
            commit: check.commit,
            changed_at_start: 0,
            changed_at_end: 0,
            exit: 0,
        };
        let first = frame::answer(frame::CHECK, "o-1", &first);
        {
            // The check of `o-1` ended and no file of its output was
            // written; the row of `o-2` is one of a release that saved no
            // caller.
            let mut rows = Rows::open(d.path()).unwrap();
            rows.save_first("o-1", &first, None, 2).unwrap();
        }
        let old = "{\"id\":\"o-2\",\"tree\":\"t1\",\"commit\":\"0\",\"name\":\"a\",\"job\":8,\
                   \"at_ms\":3}\n";
        let path = d.path().join(rows::FILE);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str(old);
        std::fs::write(&path, text).unwrap();
        let orders = service(d.path());
        assert_eq!(shown(&orders, "o-1", "c-1"), frame::OUTPUT_GONE);
        assert_eq!(shown(&orders, "o-2", "c-1"), frame::ID_OF_OTHER_CALLER);
    }

    #[test]
    fn a_lock_that_no_check_holds_keeps_its_tree_as_long_as_git_has_on_the_copy() {
        let d = tempfile::tempdir().unwrap();
        row(d.path());
        let orders = service(d.path());
        let limit = orders.limits.copy;
        let second = Duration::from_secs(1);
        let start = Instant::now();
        // The tree is free while nothing holds the lock of the order.
        assert_eq!(orders.found("t1", "o-2", start), Found::Free);
        // A process holds it, and this daemon knows no check of the order.
        let lock = orders.lock("o-1").unwrap();
        assert_eq!(orders.found("t1", "o-2", start), Found::Wait);
        let before = start + limit.saturating_sub(second);
        assert_eq!(orders.found("t1", "o-2", before), Found::Wait);
        // After the time of git on the copy the wait is over, also for an
        // order that came later, and an order of another tree did not wait.
        let over = Found::Over("o-1".to_string());
        assert_eq!(orders.found("t1", "o-2", start + limit), over);
        assert_eq!(orders.found("t1", "o-3", start + limit), over);
        assert_eq!(orders.found("t2", "o-2", start + limit), Found::Free);
        // The lock is given back and taken again: the time starts anew. It
        // is given back by name, before its file is dropped: a child that
        // another test of this process forks keeps a copy of the descriptor
        // until it execs, and a lock lives with the copy.
        lock.unlock().unwrap();
        drop(lock);
        let later = start + limit + second;
        assert_eq!(orders.found("t1", "o-2", later), Found::Free);
        let _lock = orders.lock("o-1").unwrap();
        assert_eq!(orders.found("t1", "o-2", later), Found::Wait);
        // The whole time again, counted from that look.
        let nearly = later + limit.saturating_sub(second);
        assert_eq!(orders.found("t1", "o-2", nearly), Found::Wait);
        assert_eq!(orders.found("t1", "o-2", later + limit), over);
    }

    #[test]
    fn a_check_that_was_handed_over_keeps_its_tree_without_a_limit() {
        let d = tempfile::tempdir().unwrap();
        let check = row(d.path());
        let orders = service(d.path());
        let far = Instant::now() + orders.limits.copy * 100;
        let _lock = orders.lock("o-1").unwrap();
        // While its job runs.
        orders.adopt(&[7]);
        assert_eq!(orders.found("t1", "o-2", Instant::now()), Found::Wait);
        assert_eq!(orders.found("t1", "o-2", far), Found::Wait);
        // And while its result is saved.
        let ended = orders.job_ended(7, 0, true);
        assert_eq!(ended, Some(("o-1".to_string(), check)));
        assert_eq!(orders.found("t1", "o-2", far), Found::Wait);
    }

    #[test]
    fn a_test_variable_shortens_a_limit_and_never_lengthens_it() {
        let git = tree::Limits::default();
        for default in [HANDSHAKE, SILENCE, git.ask, git.copy] {
            // Fewer milliseconds than the limit count.
            let fewer = Duration::from_millis(250);
            assert_eq!(limit_of(Some("250"), default), fewer);
            // More do not: the limit stays as it is.
            for more in ["3600000", "18446744073709551615"] {
                assert_eq!(limit_of(Some(more), default), default, "{more}");
            }
            // Neither do 0, a text that is no number, and no variable.
            for none in [Some("0"), Some(""), Some("-1"), Some("1s"), None] {
                assert_eq!(limit_of(none, default), default, "{none:?}");
            }
        }
    }

    #[test]
    fn each_test_variable_that_is_set_has_a_line_with_its_name_and_its_limit() {
        // None is set: no line.
        assert_eq!(test_variables(|_| None), Vec::<String>::new());
        // The one of the silence alone, with a value that shortens
        // nothing: its line alone, with the limit as it is.
        let silence = |name: &str| (name == SILENCE_MS).then(|| "0".to_string());
        let both = "a line of an order and the taking of an answer have";
        let want = [format!("{SILENCE_MS} is set: {both} 600000 ms each")];
        assert_eq!(test_variables(silence), want);
        // The one of git, with a time between its two.
        let git = |name: &str| (name == GIT_MS).then(|| "45500".to_string());
        let on = "30000 ms for a question about a tree and 45500 ms on the copy";
        let want = [format!("{GIT_MS} is set: git has {on}")];
        assert_eq!(test_variables(git), want);
        // The one of the handshake.
        let handshake = |name: &str| (name == HANDSHAKE_MS).then(|| "250".to_string());
        let want = [format!("{HANDSHAKE_MS} is set: a handshake has 250 ms")];
        assert_eq!(test_variables(handshake), want);
        // The three: a line each, in this order.
        let all = test_variables(|_| Some("250".to_string()));
        let names: Vec<&str> = all.iter().filter_map(|l| l.split(' ').next()).collect();
        assert_eq!(names, [GIT_MS, HANDSHAKE_MS, SILENCE_MS]);
    }

    #[test]
    fn the_variable_of_git_shortens_each_of_its_limits_by_itself() {
        let default = tree::Limits::default();
        // Fewer milliseconds than both limits: both are that time.
        let both = limits_of(Some("250"));
        assert_eq!(both.ask, Duration::from_millis(250));
        assert_eq!(both.copy, Duration::from_millis(250));
        // Between the two: the shorter limit stays, the longer is that time.
        let one = limits_of(Some("45500"));
        assert_eq!(one.ask, default.ask);
        assert_eq!(one.copy, Duration::from_millis(45_500));
        // More than both, and no variable: the limits stay as they are.
        assert_eq!(limits_of(Some("3600000")), default);
        assert_eq!(limits_of(None), default);
    }
}

//! The sync of remote mode: the repository to its mirror on the build
//! server, by rsync over ssh.
//!
//! Before rsync runs, the client asks the server for sibling mirrors of the
//! same repository (`mirror.rs`); a server that answers gets them as
//! `--copy-dest`, and `--stats` for the count of bytes sent. A server whose
//! slot does not know the step gets the plain sync of older clients.
//!
//! rsync compares files by content (`--checksum`), never by size and time
//! alone, and the sync line names the commit and the count of changed files
//! it sent, so a job is not run on content the caller did not have. The line
//! ends with where the tree went on the server ([`Place`]): its own path, or
//! a mirror under the workspace root, where its job builds into the
//! server's cache.
//!
//! The mirror keeps the server's modification times (`--no-times`): a file
//! whose content changed gets the time rsync wrote it, one whose content did
//! not keeps the time it has. cargo decides by modification time. With the
//! caller's times, a change made before a build the server ran on the old
//! content, and synced after it, was older than that build: cargo took the
//! old build as fresh. A `touch` on the server did not help, since the next
//! sync set the caller's time again.
//!
//! Symlinks stay links (`-a`): a link whose target lies outside the tree is
//! sent as the link, never as the file it points to, and the sync line counts
//! such links. Before any byte is sent, the tree is listed with the same
//! rsync (`preflight`); when that rsync would send such a target in place of
//! the link (a wrapper on `PATH` that adds `--copy-unsafe-links`), the sync is
//! refused and the job runs on this machine.
//!
//! What git ignores stays here by default, by git's own list (`git
//! ls-files --others --ignored --exclude-standard --directory`, so every `!`
//! line of a `.gitignore` applies as git applies it, and a file git tracks
//! is always sent; [`git_ignored_rules`]). A tree that is no git work tree
//! gets rsync's reading of each `.gitignore` ([`GITIGNORE_FILTER`]). With
//! `SLOT_SYNC_IGNORED=1` what git ignores is sent too (generated files,
//! `node_modules`). In both modes
//! cargo's build directories stay here: `<dir>/target` beside each
//! `Cargo.toml`, any `target` holding `CACHEDIR.TAG` or
//! `.rustc_info.json` and any other directory whose `CACHEDIR.TAG` cargo
//! wrote ([`build_dirs`]). While another remote job of the
//! same tree runs on this machine (the tree-job registry, [`TreeJob`]), a
//! sync deletes on the server only what the previous sync sent and is gone
//! here. An upload holds one of this machine's upload slots and is capped
//! and compressed ([`Bounds`]).
//!
//! A sync is watched: when rsync neither reads nor writes for the stall
//! window (`SLOT_SYNC_STALL`, 60 s), or runs past the bound
//! (`SLOT_SYNC_LIMIT`, 5 min, counted from when rsync may start: the wait
//! for an upload slot is not part of it), it is killed and the caller runs
//! the job on this machine's daemon.
//!
//! Other jobs of the tree write and delete files while it is synced. An
//! rsync that ends because a file vanished or changed while it was read
//! runs again, a bounded number of times; a file still vanishing then is
//! taken as gone ([`run_watched`]). Every other failure fails the sync.

use std::io::Read as _;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};

use crate::{manifest, mirror, same_path};

/// Default stall window: a sync that moves no byte for this long is killed.
pub const DEFAULT_STALL: Duration = Duration::from_secs(60);

/// Default bound on a whole sync.
pub const DEFAULT_LIMIT: Duration = Duration::from_secs(300);

/// rsync options after `-a` of a sync of sources: compare by content, and
/// leave the mirror its own modification times. Without `--checksum` every
/// file would differ in time and be sent on every sync.
pub const BY_CONTENT: [&str; 2] = ["--checksum", "--no-times"];

/// How often a running sync is looked at.
const POLL: Duration = Duration::from_millis(100);

#[cfg(test)]
thread_local! {
    /// A test's rsync in place of the one on `PATH`, on its own thread: a
    /// script that `/bin/sh` runs. It is read, never exec'd, so a
    /// descriptor another test's fork still holds on it cannot fail the
    /// spawn with ETXTBSY.
    pub(crate) static TEST_RSYNC: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// The rsync of a tree's sync and its listing.
fn rsync_command() -> Command {
    #[cfg(test)]
    if let Some(p) = TEST_RSYNC.with(|r| r.borrow().clone()) {
        let mut c = Command::new("/bin/sh");
        c.arg(p);
        return c;
    }
    Command::new("rsync")
}

/// Where a sync goes.
#[derive(Debug, Clone, Copy)]
pub struct Remote<'a> {
    /// ssh host.
    pub host: &'a str,
    /// ssh command and options.
    pub ssh: &'a [String],
    /// Workspace root on the server.
    pub ws_root: &'a str,
    /// slot executable on the server.
    pub remote_slot: &'a str,
    /// Mirror the checkout at its own absolute path on the server
    /// (`SLOT_REMOTE_SAME_PATH`), not under the workspace root.
    pub same_path: bool,
}

impl Remote<'_> {
    /// Where the sync of the checkout at `top`, mirror `id`, goes.
    pub fn dest(&self, top: &Path, id: &str) -> String {
        if self.same_path {
            top.display().to_string()
        } else {
            format!("{}/{id}", self.ws_root)
        }
    }

    /// Where the sync of mirror `id` puts its tree, as the job's caller is
    /// told ([`Synced::line`]): at its own path, or in the directory
    /// [`Remote::dest`] names under the workspace root, written `~/…` when
    /// that root is relative, which is to the home of the server's account.
    pub fn place(&self, id: &str) -> Place {
        if self.same_path {
            return Place::SamePath;
        }
        let dir = format!("{}/{id}", self.ws_root);
        if Path::new(self.ws_root).is_absolute() {
            Place::Mirror(dir)
        } else {
            Place::Mirror(format!("~/{dir}"))
        }
    }

    /// How rsync names sibling mirror `id` for `--copy-dest`: relative to
    /// the destination, `../<id>`; for a same-path mirror, whose parent is
    /// not the workspace root, `<ws-root>/<id>` made absolute with this
    /// machine's home, which the server's account shares.
    pub fn copy_dest(&self, id: &str) -> Option<String> {
        if !self.same_path {
            return Some(format!("../{id}"));
        }
        let ws = Path::new(self.ws_root);
        let ws = if ws.is_absolute() {
            ws.to_path_buf()
        } else {
            Path::new(&std::env::var_os("HOME")?).join(ws)
        };
        Some(format!("{}/{id}", ws.display()))
    }
}

/// Where a sync put a tree on the server, which is the mode its job runs in
/// there. The two differ in more than the directory: a job of a mirror gets
/// a target directory in the server's cache (`CARGO_TARGET_DIR`), a job at
/// its tree's own path builds into the tree. Nothing the job prints tells
/// them apart, since the server writes the client's path for the mirror's
/// in a job's output; the client's `synced to` line does ([`Synced::line`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// At the tree's own absolute path (`SLOT_REMOTE_SAME_PATH`).
    SamePath,
    /// In this directory under the server's workspace root: the client set
    /// no same-path mode, or the tree lies outside its same-path root.
    Mirror(String),
}

impl Place {
    /// The words of the `synced to` line: `same path`, or `mirror <dir>`.
    fn words(&self) -> String {
        match self {
            Self::SamePath => "same path".to_string(),
            Self::Mirror(dir) => format!("mirror {dir}"),
        }
    }
}

/// When a sync is given up, and what an upload to a server may use.
#[derive(Debug, Clone, Copy)]
pub struct Bounds {
    /// No byte read or written for this long.
    pub stall: Duration,
    /// The whole sync, the sibling step included, runs this long.
    pub limit: Duration,
    /// `SLOT_UPLOAD_BWLIMIT`: KiB/s one upload sends at most, compressed
    /// (`--bwlimit`, `--compress`); 0: no cap.
    pub bwlimit: u32,
    /// `SLOT_UPLOAD_SLOTS`: uploads from this machine that run at once; one
    /// more waits for a slot. 0: no limit.
    pub upload_slots: u32,
    /// `SLOT_SYNC_IGNORED` set and not `0`: a tree's sync sends what git
    /// ignores too, and leaves out only cargo's build directories. Off: every
    /// `.gitignore` applies (`--filter=:- .gitignore`), so a repository's
    /// ignored files (`.env`, local settings) stay here.
    pub send_ignored: bool,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            stall: DEFAULT_STALL,
            limit: DEFAULT_LIMIT,
            bwlimit: DEFAULT_BWLIMIT,
            upload_slots: DEFAULT_UPLOAD_SLOTS,
            send_ignored: false,
        }
    }
}

/// The variable of [`Bounds::send_ignored`].
pub const SYNC_IGNORED_ENV: &str = "SLOT_SYNC_IGNORED";
/// The filter that applies every `.gitignore` of a tree.
pub const GITIGNORE_FILTER: &str = "--filter=:- .gitignore";
/// The receiver's half of [`GITIGNORE_FILTER`] (`r`): beside git's own list
/// of what stays here ([`git_ignored_rules`]), which names only what exists
/// here, the node's copy of each `.gitignore` keeps from `--delete` what a
/// job wrote there below a path it names (build output). It decides nothing
/// about what is sent.
pub const GITIGNORE_KEEP_FILTER: &str = "--filter=:-r .gitignore";
/// The `.git` rule of a sync to a mirror (not same-path): this tree's
/// `.git` is not sent, and, the rule being the sender's only (`-s`), it
/// does not keep the server's from `--delete`. A `.git` an earlier sync or
/// mechanism left in the mirror (or the tree a same-path job left behind
/// the mirror's link) is deleted: git in a job would read that commit, not
/// the caller's, and one node would answer otherwise than another. A job
/// reads the caller's git state from `SLOT_GIT_*` ([`crate::git_state`]).
pub const MIRROR_GIT_FILTER: &str = "--filter=-s /.git";
/// Directory under the runtime directory that holds, per mirror, the files
/// its last sync sent.
pub const SENT_DIR: &str = "slot-sent";

/// The variable of [`Bounds::bwlimit`].
pub const BWLIMIT_ENV: &str = "SLOT_UPLOAD_BWLIMIT";
/// The variable of [`Bounds::upload_slots`].
pub const UPLOAD_SLOTS_ENV: &str = "SLOT_UPLOAD_SLOTS";
/// Default cap of one upload, KiB/s: three at once stay under about
/// 50 Mbit/s.
pub const DEFAULT_BWLIMIT: u32 = 2000;
/// Default count of uploads at once.
pub const DEFAULT_UPLOAD_SLOTS: u32 = 3;
/// Directory under the runtime directory that holds the upload slots.
pub const UPLOAD_SLOTS_DIR: &str = "slot-upload-slots";
/// Directory under the runtime directory where each running remote job
/// names its tree.
pub const TREE_JOBS_DIR: &str = "slot-tree-jobs";

/// A count setting: `v` as a whole number, else `default`.
pub fn count_of(v: Option<&str>, default: u32) -> u32 {
    v.and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

/// rsync options of an upload under `b`'s cap.
fn upload_args(b: &Bounds) -> Vec<String> {
    if b.bwlimit == 0 {
        return Vec::new();
    }
    vec![format!("--bwlimit={}", b.bwlimit), "--compress".to_string()]
}

/// One of the upload slots of this machine, held until dropped.
#[derive(Debug)]
pub struct UploadSlot {
    _held: Option<nix::fcntl::Flock<std::fs::File>>,
}

/// Takes one of `n` upload slots in `dir` (a `flock` on `<dir>/<i>`),
/// waiting until `deadline`. No directory or `n` 0: no slot is needed.
pub fn upload_slot(dir: Option<&Path>, n: u32, deadline: Instant) -> Result<UploadSlot> {
    use nix::errno::Errno;
    use nix::fcntl::{Flock, FlockArg};
    let Some(dir) = dir.filter(|_| n > 0) else {
        return Ok(UploadSlot { _held: None });
    };
    std::fs::create_dir_all(dir).map_err(|e| anyhow!("{}: {e}", dir.display()))?;
    loop {
        for i in 1..=n {
            let path = dir.join(i.to_string());
            let f = std::fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .map_err(|e| anyhow!("{}: {e}", path.display()))?;
            match Flock::lock(f, FlockArg::LockExclusiveNonblock) {
                Ok(held) => return Ok(UploadSlot { _held: Some(held) }),
                Err((_, Errno::EWOULDBLOCK)) => {}
                Err((_, e)) => bail!("lock {}: {e}", path.display()),
            }
        }
        let now = Instant::now();
        if now >= deadline {
            bail!("no upload slot of {n} came free in time");
        }
        std::thread::sleep(LOCK_POLL.min(deadline - now));
    }
}

/// The upload slots of this machine: `<runtime dir>/slot-upload-slots`.
pub fn upload_slots_dir() -> Option<std::path::PathBuf> {
    crate::paths::runtime_dir().map(|d| d.join(UPLOAD_SLOTS_DIR))
}

/// Takes an upload slot in `dir` under `b`, waiting at most `b.limit` for
/// it; the slot and `deadline` moved by the time it waited. The wait is not
/// part of the sync's bound: that counts from when rsync starts.
pub fn take_upload_slot(
    b: &Bounds,
    dir: Option<&Path>,
    deadline: Instant,
) -> Result<(UploadSlot, Instant)> {
    let t0 = Instant::now();
    let slot = upload_slot(dir, b.upload_slots, t0 + b.limit)?;
    Ok((slot, deadline + t0.elapsed()))
}

/// Where the list of the files the last sync of `key` to `host` sent is
/// kept.
fn sent_list(key: &str, host: &str) -> Option<std::path::PathBuf> {
    crate::paths::runtime_dir().map(|d| {
        d.join(SENT_DIR)
            .join(format!("{key}-{}", mirror::digest16(host)))
    })
}

/// Writes `files` (relative paths) to the sent list `path`. A name with a
/// line break is left out; a list that cannot be written is no list.
fn write_sent(path: Option<&Path>, files: &[String]) {
    let Some(path) = path else { return };
    let mut body = String::new();
    for f in files.iter().filter(|f| !f.contains('\n')) {
        body.push_str(f);
        body.push('\n');
    }
    let ok = path
        .parent()
        .is_some_and(|d| std::fs::create_dir_all(d).is_ok())
        && std::fs::write(path, body).is_ok();
    if !ok {
        let _ = std::fs::remove_file(path);
    }
}

/// The files of the sent list `path`; none without one.
fn read_sent(path: Option<&Path>) -> Vec<String> {
    path.and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.lines().map(String::from).collect())
        .unwrap_or_default()
}

/// The rsync filters of a sync beside another job of the tree at `top`,
/// with `--delete`: the files of `sent` (what the previous sync sent) that
/// are gone here, and each directory above one that is gone here too, are
/// deleted on the server (`R` rules, ahead of every other filter); anything
/// else the server has and this tree does not stays (`P *`, after them).
/// `(ahead, after, count of files deleted)`: `ahead` are the `R` rules, one
/// per line of a filter file ([`keep_filter`]), `after` rsync arguments.
pub fn keep_rules(top: &Path, sent: &[String]) -> (Vec<String>, Vec<String>, usize) {
    let gone = |rel: &Path| top.join(rel).symlink_metadata().is_err();
    let mut files = std::collections::BTreeSet::new();
    let mut dirs = std::collections::BTreeSet::new();
    for f in sent {
        let rel = Path::new(f);
        if f.is_empty() || rel.is_absolute() || !gone(rel) {
            continue;
        }
        files.insert(f.clone());
        let mut up = rel.parent();
        while let Some(d) = up.filter(|d| !d.as_os_str().is_empty()) {
            if !gone(d) {
                break;
            }
            dirs.insert(d.to_string_lossy().into_owned());
            up = d.parent();
        }
    }
    let n = files.len();
    let ahead = files
        .iter()
        .map(|f| format!("R /{}", literal_pattern(f)))
        .chain(dirs.iter().map(|d| format!("R /{}/", literal_pattern(d))))
        .collect();
    (ahead, vec!["--filter=P *".to_string()], n)
}

/// The rsync arguments that read the rules `rules` ([`keep_rules`]): they
/// are written to `<list>.keep`, beside the sent list `list`, and read
/// with one `--filter=merge`, so their number is not bounded by the
/// argument list of one process. The workspace lock of the sync keeps the
/// file its own. No rules, no file and no argument.
fn keep_filter(list: Option<&Path>, rules: &[String]) -> Result<Vec<String>> {
    merge_filter(list, "keep", rules)
}

/// The rsync arguments that read the rules `rules` from the file
/// `<list>.<suffix>`, beside the sent list `list` ([`keep_filter`]).
fn merge_filter(list: Option<&Path>, suffix: &str, rules: &[String]) -> Result<Vec<String>> {
    if rules.is_empty() {
        return Ok(Vec::new());
    }
    let Some(list) = list else {
        bail!("no runtime directory for the filter file of the sync");
    };
    let mut file = list.as_os_str().to_owned();
    file.push(format!(".{suffix}"));
    let file = std::path::PathBuf::from(file);
    let mut body = String::new();
    for r in rules {
        body.push_str(r);
        body.push('\n');
    }
    if let Some(d) = file.parent() {
        std::fs::create_dir_all(d).with_context(|| format!("{}", d.display()))?;
    }
    std::fs::write(&file, body).with_context(|| format!("{}", file.display()))?;
    Ok(vec![format!("--filter=merge {}", file.display())])
}

/// The tree-job registry of this machine: `<runtime dir>/slot-tree-jobs`.
pub fn tree_jobs_dir() -> Option<std::path::PathBuf> {
    crate::paths::runtime_dir().map(|d| d.join(TREE_JOBS_DIR))
}

/// A running remote job's entry in the tree-job registry: one line of the
/// file `<dir>/<pid>`, which holds a line for each path the job names, its
/// tree and every other root. The line goes when the entry is dropped, and
/// the file with its last line.
#[derive(Debug)]
pub struct TreeJob {
    dir: std::path::PathBuf,
    top: std::path::PathBuf,
}

/// A registry and a path this process names in it.
type Named = (std::path::PathBuf, std::path::PathBuf);

/// What this process names in the tree-job registries, in the order of its
/// entries: its file in a registry is written from this list.
static OWN_TREE_JOBS: std::sync::Mutex<Vec<Named>> = std::sync::Mutex::new(Vec::new());

/// [`OWN_TREE_JOBS`], also after a thread ended in a panic while it held
/// the list.
fn own_tree_jobs() -> std::sync::MutexGuard<'static, Vec<Named>> {
    match OWN_TREE_JOBS.lock() {
        Ok(own) => own,
        Err(left) => left.into_inner(),
    }
}

/// Writes this process's file in the registry `dir` from `own`: a line for
/// each path it names there, in the order it named them, and no file when
/// it names none. The file is replaced by a rename of one written beside
/// the registry, `<dir>.<pid>.new`: a look reads the file as it was or as
/// it is, and a write that fails leaves it as it was.
fn write_tree_jobs(dir: &Path, own: &[Named]) -> std::io::Result<()> {
    let pid = std::process::id();
    let path = dir.join(pid.to_string());
    let mut body = String::new();
    for (registry, top) in own {
        if registry == dir {
            body.push_str(&top.to_string_lossy());
            body.push('\n');
        }
    }
    if body.is_empty() {
        return std::fs::remove_file(path);
    }
    let mut name = dir.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{pid}.new"));
    let new = dir.with_file_name(name);
    let renamed = std::fs::write(&new, body).and_then(|()| std::fs::rename(&new, path));
    if renamed.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    renamed
}

impl TreeJob {
    /// Names `top` as a tree of this process's job in `dir`, beside the
    /// paths the process names there already.
    pub fn register(dir: &Path, top: &Path) -> Option<Self> {
        std::fs::create_dir_all(dir).ok()?;
        let mut own = own_tree_jobs();
        own.push((dir.to_path_buf(), top.to_path_buf()));
        if write_tree_jobs(dir, &own).is_err() {
            own.pop();
            return None;
        }
        Some(Self {
            dir: dir.to_path_buf(),
            top: top.to_path_buf(),
        })
    }
}

impl Drop for TreeJob {
    fn drop(&mut self) {
        let mut own = own_tree_jobs();
        let mine = |(dir, top): &Named| *dir == self.dir && *top == self.top;
        if let Some(i) = own.iter().position(mine) {
            own.remove(i);
        }
        let _ = write_tree_jobs(&self.dir, &own);
    }
}

/// Whether the entry `text` of the tree-job registry names `want`: `want`
/// is one of its lines, or all of it.
fn entry_names(text: &str, want: &str) -> bool {
    text.trim_end_matches('\n') == want || text.lines().any(|line| line == want)
}

/// Whether the process `pid` exists.
fn alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    matches!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None),
        Ok(()) | Err(nix::errno::Errno::EPERM)
    )
}

/// The pid of another live job in `dir` that names `top`, as its tree or
/// as another of its roots; `own` is not another. An entry of a process
/// that ended is removed.
pub fn other_tree_job(dir: &Path, top: &Path, own: u32) -> Option<u32> {
    let want = top.to_string_lossy();
    let mut other = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == own {
            continue;
        }
        if !alive(pid) {
            let _ = std::fs::remove_file(e.path());
            continue;
        }
        if std::fs::read_to_string(e.path()).is_ok_and(|t| entry_names(&t, &want)) {
            other = Some(pid);
        }
    }
    other
}

/// The landing registry of this machine: `<runtime dir>/slot-landing`.
pub fn landing_dir() -> Option<std::path::PathBuf> {
    crate::paths::runtime_dir().map(|d| d.join(LANDING_DIR))
}

/// Directory under the runtime directory that holds the landing registry.
pub const LANDING_DIR: &str = "slot-landing";

/// One tree a same-path job lands on a node: the path it lands at and the
/// directory here its files come from, the same but for a root the job
/// replaced (`--root-from`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lands {
    /// Where the files land on the node: the tree's path.
    pub at: std::path::PathBuf,
    /// Where they come from on this machine.
    pub from: std::path::PathBuf,
}

/// Prefix of a queued job's entry in the landing registry,
/// `<dir>/wait-<pid>` ([`Queued`]).
const QUEUED_PREFIX: &str = "wait-";

/// The file of the landing registry that holds the last queue number.
const QUEUE_NUMBER: &str = ".queued";

/// What keeps a job's trees from landing on a node now: another live job
/// of this machine has landed other files at one of their paths there, or
/// is queued ahead of this job to land other files at one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocked {
    /// The node.
    pub host: String,
    /// The path there.
    pub at: std::path::PathBuf,
    /// Where the other job's files for that path come from.
    pub from: std::path::PathBuf,
    /// Where this job's files for it come from.
    pub mine: std::path::PathBuf,
    /// The other job's client.
    pub pid: u32,
    /// The other job is queued ahead of this one; else it holds the path.
    pub ahead: bool,
}

impl Blocked {
    /// The reason of the job's wait ([`crate::waits::ROOT`]).
    pub fn reason(&self) -> String {
        let (at, host, from, pid) = (self.at.display(), &self.host, self.from.display(), self.pid);
        if self.ahead {
            format!(
                "root {at} on {host} goes first to the job of pid {pid} on this machine, queued \
                 to land the files of {from} there"
            )
        } else {
            format!(
                "root {at} on {host} holds the files of {from} for the job of pid {pid} on this \
                 machine"
            )
        }
    }
}

/// A remote job's place in the queue of the landing registry, while its
/// trees wait: the file `<dir>/wait-<pid>` holds its queue number on the
/// first line, then the lines of its trees as [`Landing`] writes them.
/// Removed when dropped, or when the job lands.
#[derive(Debug)]
pub struct Queued {
    path: std::path::PathBuf,
    number: u64,
}

impl Drop for Queued {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A remote job's entry in the landing registry, from before its first
/// sync to its end: the file `<dir>/<pid>` holds one line per tree it
/// lands, `host`, the path and the source, separated by tabs. Removed when
/// dropped.
#[derive(Debug)]
pub struct Landing {
    path: std::path::PathBuf,
}

impl Landing {
    /// Names `trees` as what this process's job lands on `host`, after
    /// checking under the registry's lock that no other live job of this
    /// machine landed a tree at one of those paths on `host` from another
    /// directory (the second sync would change that job's files under it),
    /// and that none queued ahead of this one waits to. Otherwise the job
    /// takes its place in the queue (`queued`, kept for the next call) and
    /// the error names what blocks it: a job that holds a path before one
    /// queued ahead, then the first in the queue. A job queued ahead is
    /// one with a lower queue number, or the same and a lower pid; a job
    /// with no place yet has every queued job ahead of it. Jobs that land
    /// the same files at a path never block each other. A registry that
    /// cannot be written claims nothing and refuses nothing.
    pub fn claim(
        dir: &Path,
        host: &str,
        trees: &[Lands],
        queued: &mut Option<Queued>,
    ) -> Result<Option<Self>, Blocked> {
        if std::fs::create_dir_all(dir).is_err() {
            return Ok(None);
        }
        let Ok(lock) = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(".lock"))
        else {
            return Ok(None);
        };
        if lock.lock().is_err() {
            return Ok(None);
        }
        let own = std::process::id();
        let mine = queued.as_ref().map(|q| (q.number, own));
        // The first of the blockers by (queued, number, pid).
        let mut first: Option<(bool, u64, Blocked)> = None;
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            let (waits, pid) = match name.strip_prefix(QUEUED_PREFIX) {
                Some(n) => (true, n.parse::<u32>()),
                None => (false, name.parse::<u32>()),
            };
            let Ok(pid) = pid else { continue };
            if pid == own {
                continue;
            }
            if !alive(pid) {
                let _ = std::fs::remove_file(e.path());
                continue;
            }
            let Ok(text) = std::fs::read_to_string(e.path()) else {
                continue;
            };
            let mut lines = text.lines();
            let number = if waits {
                let Some(n) = lines.next().and_then(|l| l.parse::<u64>().ok()) else {
                    continue;
                };
                if mine.is_some_and(|m| m < (n, pid)) {
                    continue;
                }
                n
            } else {
                0
            };
            for line in lines {
                let mut f = line.splitn(3, '\t');
                let (Some(h), Some(at), Some(from)) = (f.next(), f.next(), f.next()) else {
                    continue;
                };
                if h != host {
                    continue;
                }
                let Some(t) = trees
                    .iter()
                    .find(|t| t.at == Path::new(at) && t.from != Path::new(from))
                else {
                    continue;
                };
                let key = (waits, number, pid);
                if first.as_ref().is_none_or(|(w, n, b)| key < (*w, *n, b.pid)) {
                    first = Some((
                        waits,
                        number,
                        Blocked {
                            host: host.to_string(),
                            at: t.at.clone(),
                            from: std::path::PathBuf::from(from),
                            mine: t.from.clone(),
                            pid,
                            ahead: waits,
                        },
                    ));
                }
            }
        }
        let body = lines_of(host, trees);
        if let Some((_, _, blocked)) = first {
            if queued.is_none() {
                let number = next_queue_number(dir);
                let path = dir.join(format!("{QUEUED_PREFIX}{own}"));
                // Without its place the job still waits, behind every
                // job queued.
                if std::fs::write(&path, format!("{number}\n{body}")).is_ok() {
                    *queued = Some(Queued { path, number });
                }
            }
            return Err(blocked);
        }
        let path = dir.join(own.to_string());
        let held = std::fs::write(&path, body).is_ok();
        // The job leaves the queue as it lands, under the lock.
        *queued = None;
        drop(lock);
        Ok(held.then_some(Self { path }))
    }
}

impl Drop for Landing {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The lines of `trees` on `host` in an entry of the landing registry.
fn lines_of(host: &str, trees: &[Lands]) -> String {
    use std::fmt::Write as _;
    let mut body = String::new();
    for t in trees {
        let _ = writeln!(body, "{host}\t{}\t{}", t.at.display(), t.from.display());
    }
    body
}

/// The next queue number of the landing registry `dir`, kept in
/// [`QUEUE_NUMBER`]; called under the registry's lock.
fn next_queue_number(dir: &Path) -> u64 {
    let path = dir.join(QUEUE_NUMBER);
    let n = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
        .saturating_add(1);
    let _ = std::fs::write(&path, n.to_string());
    n
}

/// `rel` as an rsync pattern that matches it literally: a wildcard
/// character is escaped, and so is a backslash then.
fn literal_pattern(rel: &str) -> String {
    if !rel.contains(['*', '?', '[']) {
        return rel.to_string();
    }
    let mut out = String::with_capacity(rel.len() + 4);
    for c in rel.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// cargo's build directories in the tree at `top`, relative to it, sorted:
/// `<dir>/target` beside every `Cargo.toml` (also one that is a symbolic
/// link to a file), whether it exists or not (a `--delete` then keeps the
/// server's build output there), every directory named `target` that holds
/// `CACHEDIR.TAG` or `.rustc_info.json`, and every directory of any other
/// name that cargo marked as its own ([`cargo_marked`]: a `--target-dir
/// build/x`). `.git` and `node_modules` are not walked, nor a build
/// directory; a directory named `target` that is none is walked like any
/// other. Symbolic links to directories are not followed.
pub fn build_dir_paths(top: &Path) -> Vec<std::path::PathBuf> {
    let mut out = std::collections::BTreeSet::new();
    let mut stack = vec![top.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let rel = dir.strip_prefix(top).unwrap_or(Path::new("")).to_path_buf();
        let crate_here = std::fs::metadata(dir.join("Cargo.toml")).is_ok_and(|m| m.is_file());
        if crate_here {
            out.insert(rel.join("target"));
        }
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let name = e.file_name();
            match name.to_string_lossy().as_ref() {
                ".git" | "node_modules" => {}
                "target" => {
                    let p = e.path();
                    if p.join("CACHEDIR.TAG").is_file() || p.join(".rustc_info.json").is_file() {
                        out.insert(rel.join("target"));
                    } else if !crate_here {
                        stack.push(p);
                    }
                }
                _ => {
                    let p = e.path();
                    if cargo_marked(&p) {
                        out.insert(rel.join(&name));
                    } else {
                        stack.push(p);
                    }
                }
            }
        }
    }
    out.into_iter().collect()
}

/// Whether cargo made `dir` as a target or build directory: its
/// `CACHEDIR.TAG` carries the tag's signature and names cargo, as every
/// cargo writes it (`# This file is a cache directory tag created by
/// cargo.`), or the directory holds `.rustc_info.json` too. The signature
/// alone is not enough for a directory of any name: other tools write it
/// into directories a job reads (a Python virtual environment).
fn cargo_marked(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("CACHEDIR.TAG")).is_ok_and(|tag| {
        tag.starts_with(crate::evict::CACHEDIR_SIGNATURE)
            && (tag.contains("created by cargo") || dir.join(".rustc_info.json").is_file())
    })
}

/// [`build_dir_paths`] as rsync patterns anchored at `top`, without a
/// trailing slash (`/sub/target`): a symbolic link named `target` here is
/// left out too, so it never replaces the server's build directory.
pub fn build_dirs(top: &Path) -> Vec<String> {
    build_dir_paths(top)
        .iter()
        .map(|p| format!("/{}", literal_pattern(&p.to_string_lossy())))
        .collect()
}

/// rsync filters of a tree at `top` that leave its cargo build directories
/// ([`build_dirs`]) out.
pub fn tree_filters(top: &Path) -> Vec<String> {
    build_dirs(top)
        .into_iter()
        .map(|p| format!("--exclude={p}"))
        .collect()
}

/// The output of `git ls-files -z <args>` in `dir`, one entry per path;
/// `None` when git fails there (no work tree, no git). A caller's
/// `GIT_DIR` (a job started from a git hook) does not steer it to another
/// repository.
fn ls_files(dir: &Path, args: &[&str]) -> Option<Vec<Vec<u8>>> {
    let out = Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .arg("-C")
        .arg(dir)
        .args(["--no-optional-locks", "ls-files", "-z"])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(
        out.stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(<[u8]>::to_vec)
            .collect(),
    )
}

/// The path `p` (bytes, as git prints it) as an rsync pattern that matches
/// it: literal when it holds no wildcard (rsync then compares it as text,
/// a backslash included); else every wildcard character and backslash
/// escaped, a line break (which a filter file cannot hold) as `?` and bytes
/// that are no UTF-8 as `*`, so the pattern still matches it.
fn git_path_pattern(p: &[u8]) -> String {
    let plain = std::str::from_utf8(p)
        .ok()
        .filter(|s| !s.contains(['*', '?', '[', '\n', '\r']));
    if let Some(s) = plain {
        return s.to_string();
    }
    let mut out = String::with_capacity(p.len() + 4);
    for chunk in p.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\n' | '\r' => out.push('?'),
                '*' | '?' | '[' | ']' | '\\' => {
                    out.push('\\');
                    out.push(c);
                }
                _ => out.push(c),
            }
        }
        if !chunk.invalid().is_empty() {
            out.push('*');
        }
    }
    out
}

/// What git ignores in the tree at `top` (#236), as rsync rules anchored at
/// `top`. `- /<path>` leaves a path out (a directory ends in `/`): git's own
/// list, `git ls-files --others --ignored --exclude-standard --directory`, so
/// every `!` line applies as git applies it (nothing is re-included below a
/// directory a pattern excludes) and a file git tracks is never on it.
/// `R /<path>` (receiver only) names a file git tracks that a pattern names
/// (`git ls-files --cached --ignored --exclude-standard`): it came from here,
/// so the node's `.gitignore` ([`GITIGNORE_KEEP_FILTER`]) does not keep it
/// from `--delete`.
///
/// A repository nested in the tree that git does not ignore (an untracked
/// checkout, a submodule) adds its own list. git does not carry a
/// repository's `.gitignore` into one nested in it, rsync's reading did: a
/// file the nested repository does not track is also left out when a
/// repository that holds it ignores that path (`git check-ignore
/// --no-index`); one it tracks is sent.
///
/// `None` when `top` is no git work tree, the repository that holds it
/// ignores it whole, or any git call fails, in `top` or in a nested
/// repository: rsync's reading of `.gitignore` applies to the whole tree
/// then ([`GITIGNORE_FILTER`]), never a list that lacks a repository's rules.
pub fn git_ignored_rules(top: &Path) -> Option<Vec<String>> {
    let mut rules = Vec::new();
    ignored_in(top, b"", &[], &mut rules)?;
    Some(rules)
}

/// [`git_ignored_rules`] of the repository at `dir`, whose path in the tree
/// is `prefix` (empty, or ending in `/`), appended to `rules`. `outer`: each
/// repository that holds `dir`, with the path of `dir` in it (ending in
/// `/`), whose ignore rules also apply to what `dir` does not track.
fn ignored_in(
    dir: &Path,
    prefix: &[u8],
    outer: &[(std::path::PathBuf, Vec<u8>)],
    rules: &mut Vec<String>,
) -> Option<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let at = |p: &[u8]| git_path_pattern(&[prefix, p].concat());
    let ignored = ls_files(
        dir,
        &["--others", "--ignored", "--exclude-standard", "--directory"],
    )?;
    if ignored.iter().any(|p| p == b"./") {
        // The repository that holds `dir` ignores it whole.
        return None;
    }
    for p in &ignored {
        rules.push(format!("- /{}", at(p)));
    }
    for p in ls_files(dir, &["--cached", "--ignored", "--exclude-standard"])? {
        rules.push(format!("R /{}", at(&p)));
    }
    // What `dir` does not track and does not ignore; a nested repository
    // is listed as `<path>/`.
    let mut untracked = ls_files(dir, &["--others", "--exclude-standard"])?;
    // What `dir` tracks: (mode, path); mode 160000 is a submodule.
    let stage: Vec<(Vec<u8>, Vec<u8>)> = ls_files(dir, &["--stage"])?
        .into_iter()
        .filter_map(|l| {
            let sp = l.iter().position(|b| *b == b' ')?;
            let tab = l.iter().position(|b| *b == b'\t')?;
            Some((l[..sp].to_vec(), l[tab + 1..].to_vec()))
        })
        .collect();
    if !outer.is_empty() {
        // Each untracked path and each directory above one, so an outer
        // `build/` leaves the directory out, not only the files in it.
        let mut asked = std::collections::BTreeSet::new();
        for p in &untracked {
            let bare = p.strip_suffix(b"/").unwrap_or(p);
            asked.insert(bare.to_vec());
            let mut up = bare;
            while let Some(i) = up.iter().rposition(|b| *b == b'/') {
                up = &up[..i];
                asked.insert(up.to_vec());
            }
        }
        // A directory that holds a file `dir` tracks is never left out
        // whole: the tracked file is sent, the others are asked one by one.
        let mut holds_tracked = std::collections::BTreeSet::new();
        for (_, p) in &stage {
            let mut up = p.as_slice();
            while let Some(i) = up.iter().rposition(|b| *b == b'/') {
                up = &up[..i];
                holds_tracked.insert(up.to_vec());
            }
        }
        asked.retain(|p| !holds_tracked.contains(p));
        let mut hit = std::collections::BTreeSet::new();
        for (repo, rel) in outer {
            let paths: Vec<Vec<u8>> = asked.iter().map(|p| [rel.as_slice(), p].concat()).collect();
            for h in check_ignore(repo, &paths)? {
                if let Some(p) = h.strip_prefix(rel.as_slice()) {
                    hit.insert(p.to_vec());
                }
            }
        }
        // A path below one left out needs no rule of its own.
        let under = |p: &[u8]| {
            let mut up = p;
            while let Some(i) = up.iter().rposition(|b| *b == b'/') {
                up = &up[..i];
                if hit.contains(up) {
                    return true;
                }
            }
            false
        };
        // Without a trailing `/` the rule takes a file and a directory.
        for p in hit.iter().filter(|p| !under(p)) {
            rules.push(format!("- /{}", at(p)));
        }
        untracked.retain(|p| {
            let bare = p.strip_suffix(b"/").unwrap_or(p);
            !hit.contains(bare) && !under(bare)
        });
    }
    // A nested repository: git lists an untracked one as `<path>/` and a
    // submodule as a gitlink (mode 160000), and reads neither's ignores.
    let mut nested: Vec<Vec<u8>> = untracked
        .into_iter()
        .filter_map(|p| p.strip_suffix(b"/").map(<[u8]>::to_vec))
        .collect();
    nested.extend(
        stage
            .iter()
            .filter(|(mode, _)| mode.as_slice() == b"160000")
            .map(|(_, p)| p.clone()),
    );
    for n in nested {
        let sub = dir.join(std::ffi::OsStr::from_bytes(&n));
        if sub.join(".git").symlink_metadata().is_err() {
            continue;
        }
        let rel = [n.as_slice(), b"/"].concat();
        let mut holders: Vec<(std::path::PathBuf, Vec<u8>)> = outer
            .iter()
            .map(|(r, p)| (r.clone(), [p.as_slice(), &rel].concat()))
            .collect();
        holders.push((dir.to_path_buf(), rel.clone()));
        ignored_in(&sub, &[prefix, &rel].concat(), &holders, rules)?;
    }
    Some(())
}

/// The paths of `paths` (relative to the repository at `repo`) that its
/// ignore rules name, by `git check-ignore --no-index`; `None` when git
/// fails.
fn check_ignore(repo: &Path, paths: &[Vec<u8>]) -> Option<Vec<Vec<u8>>> {
    use std::io::Write as _;
    if paths.is_empty() {
        return Some(Vec::new());
    }
    let mut child = Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .arg("-C")
        .arg(repo)
        .args([
            "--no-optional-locks",
            "check-ignore",
            "-z",
            "--stdin",
            "--no-index",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut input = Vec::new();
    for p in paths {
        input.extend_from_slice(p);
        input.push(0);
    }
    let mut stdin = child.stdin.take()?;
    // Written on a thread of its own: git answers while it reads, and a
    // full output pipe would otherwise stop both.
    let writer = std::thread::spawn(move || stdin.write_all(&input).is_ok());
    let out = child.wait_with_output().ok()?;
    let written = writer.join().unwrap_or(false);
    // 0: some path is ignored, 1: none is; anything else is a failure.
    if !written || !matches!(out.status.code(), Some(0 | 1)) {
        return None;
    }
    Some(
        out.stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(<[u8]>::to_vec)
            .collect(),
    )
}

/// The filter of what git ignores in a tree under `b` ([`git_ignored_rules`]),
/// read with one `--filter=merge` of a file of its own that lives as long as
/// this value, so the number of rules is not bounded by the argument list of
/// one process, and [`GITIGNORE_KEEP_FILTER`] for the node's side. None with
/// [`Bounds::send_ignored`]; rsync's reading of `.gitignore`
/// ([`GITIGNORE_FILTER`]) where git gives no list or there is no runtime
/// directory for the file.
struct Ignored {
    args: Vec<String>,
    file: Option<std::path::PathBuf>,
}

impl Ignored {
    fn of(top: &Path, b: &Bounds) -> Result<Self> {
        Self::in_dir(top, b, crate::paths::runtime_dir())
    }

    /// Whether the node's `.gitignore` keeps ignored paths from `--delete`
    /// ([`GITIGNORE_KEEP_FILTER`], or the old filter, whose receiver half
    /// does the same).
    fn keeps(&self) -> bool {
        self.args
            .iter()
            .any(|a| a == GITIGNORE_KEEP_FILTER || a == GITIGNORE_FILTER)
    }

    /// [`Ignored::of`] with its rule file in `dir` (the runtime directory),
    /// made new and readable by its owner only.
    fn in_dir(top: &Path, b: &Bounds, dir: Option<std::path::PathBuf>) -> Result<Self> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if b.send_ignored {
            return Ok(Self {
                args: Vec::new(),
                file: None,
            });
        }
        let old = || Self {
            args: vec![GITIGNORE_FILTER.to_string()],
            file: None,
        };
        let Some(dir) = dir else {
            return Ok(old());
        };
        let Some(rules) = git_ignored_rules(top) else {
            return Ok(old());
        };
        let keep = GITIGNORE_KEEP_FILTER.to_string();
        if rules.is_empty() {
            return Ok(Self {
                args: vec![keep],
                file: None,
            });
        }
        let file = dir.join(format!(
            "slot-ignored-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        // A file of an earlier process with this pid is not ours to read.
        let _ = std::fs::remove_file(&file);
        let mut body = rules.join("\n");
        body.push('\n');
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)
            .and_then(|mut f| f.write_all(body.as_bytes()))
            .with_context(|| format!("{}", file.display()))?;
        Ok(Self {
            args: vec![format!("--filter=merge {}", file.display()), keep],
            file: Some(file),
        })
    }
}

impl Drop for Ignored {
    fn drop(&mut self) {
        if let Some(f) = &self.file {
            let _ = std::fs::remove_file(f);
        }
    }
}

/// The filters of a tree at `top` under `b`: what git ignores unless
/// [`Bounds::send_ignored`] ([`Ignored`], which must outlive the rsync that
/// reads them), and the cargo build directories in both modes.
fn tree_mode_filters(top: &Path, b: &Bounds) -> Result<(Vec<String>, Ignored)> {
    let ignored = Ignored::of(top, b)?;
    let mut f = ignored.args.clone();
    f.extend(tree_filters(top));
    Ok((f, ignored))
}

/// rsync filters of the extra path `e` of a same-path job under `b`, and
/// the file of its ignore rules, which must outlive the rsync.
fn extra_filters(e: &same_path::Extra, b: &Bounds) -> Result<(Vec<String>, Option<Ignored>)> {
    let mut f: Vec<String> = same_path::filters(e.kind)
        .iter()
        .map(|f| (*f).to_string())
        .collect();
    let mut kept = None;
    if e.kind == same_path::Kind::Tree {
        let (tf, ignored) = tree_mode_filters(&e.path, b)?;
        f.extend(tf);
        kept = Some(ignored);
    }
    Ok((f, kept))
}

/// What a sync may delete on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delete {
    /// Whatever the tree here does not have (`--delete`).
    All,
    /// Only what the previous sync sent and is gone here: another job of
    /// the tree runs on the server ([`keep_rules`]).
    OnlyGone,
}

/// What a finished sync did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Synced {
    /// Bytes rsync sent (its `--stats`); `None` from a server too old for it.
    pub bytes: Option<u64>,
    /// Wall time of the sibling step and rsync together.
    pub elapsed: Duration,
    /// Sibling mirrors rsync could copy from.
    pub siblings: usize,
    /// How long it waited for another sync of the same worktree.
    pub waited: Duration,
    /// What the checkout held when it was synced.
    pub sources: Sources,
    /// Symlinks synced whose target lies outside the tree: they go as
    /// links, never as the file they point to.
    pub outside_links: usize,
    /// The regular files the sync sent, each with its size and time here
    /// when it was listed: the return sync deletes only such a copy.
    pub sent: crate::return_sync::Sent,
    /// With the manifest of the last sync ([`manifest`]): the files that
    /// went by content, of the files listed. `None`: every file did.
    pub by_content: Option<(usize, usize)>,
    /// Where the tree went on the server.
    pub place: Place,
}

/// What the checkout held when it was synced, as git sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sources {
    /// `HEAD`'s short commit (`None` before the first commit) and the number
    /// of lines of `git status --porcelain`: changed tracked files and
    /// untracked files git does not ignore.
    Git {
        /// Short commit of `HEAD`.
        head: Option<String>,
        /// Changed files.
        changed: usize,
    },
    /// git could not be asked; why.
    Unknown(String),
}

impl Sources {
    /// Asks git about the checkout at `top`, without taking its index lock.
    pub fn of(top: &Path) -> Self {
        let git = |args: &[&str]| {
            Command::new("git")
                .env("LC_ALL", "C")
                .arg("--no-optional-locks")
                .arg("-C")
                .arg(top)
                .args(args)
                .stdin(Stdio::null())
                .output()
        };
        let status = match git(&["status", "--porcelain"]) {
            Ok(o) if o.status.success() => o.stdout,
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                let why = err.lines().next().unwrap_or("").trim();
                return Self::Unknown(format!("git status exited with {}: {why}", o.status));
            }
            Err(e) => return Self::Unknown(format!("git: {e}")),
        };
        let head = git(&["rev-parse", "--short", "HEAD"])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty());
        Self::Git {
            head,
            changed: status
                .split(|b| *b == b'\n')
                .filter(|l| !l.is_empty())
                .count(),
        }
    }

    fn words(&self) -> String {
        match self {
            Self::Git { head, changed } => format!(
                "at {} + {changed} changed file{}",
                head.as_deref().unwrap_or("no commit"),
                if *changed == 1 { "" } else { "s" }
            ),
            Self::Unknown(why) => format!("sources not named, git unavailable ({why})"),
        }
    }
}

impl Synced {
    /// The line the job's caller sees on stderr. It ends with where the
    /// tree went, `same path` or `mirror <dir>` ([`Place`]): up to 0.65.2
    /// it named the host only, and a job that ran in a mirror although its
    /// caller expected the tree's own path showed that nowhere.
    pub fn line(&self, host: &str) -> String {
        let bytes = self.bytes.map_or_else(
            || "bytes sent not counted (the server's slot is older)".to_string(),
            |b| format!("{b} bytes sent"),
        );
        let sib = match self.siblings {
            0 => String::new(),
            1 => ", 1 sibling mirror as base".to_string(),
            n => format!(", {n} sibling mirrors as base"),
        };
        let waited = if self.waited >= Duration::from_millis(100) {
            format!(
                ", after {:.1} s waiting for another sync of this worktree",
                self.waited.as_secs_f64()
            )
        } else {
            String::new()
        };
        let links = match self.outside_links {
            0 => String::new(),
            1 => ", 1 symlink leaves the tree (sent as a link)".to_string(),
            n => format!(", {n} symlinks leave the tree (sent as links)"),
        };
        let read = match self.by_content {
            Some((n, of)) => {
                format!(", {n} of {of} files read (the others unchanged since the last sync)")
            }
            None => String::new(),
        };
        format!(
            "slot: synced to {host} in {:.1} s, {bytes}{sib}{waited}{links}{read}, {}, {}",
            self.elapsed.as_secs_f64(),
            self.sources.words(),
            self.place.words()
        )
    }
}

/// How often a sync that waits for another one of its worktree tries again.
const LOCK_POLL: Duration = Duration::from_millis(200);

/// The right to sync one worktree to one server; dropping it lets the next
/// client of that worktree sync.
#[derive(Debug)]
pub struct SyncLock {
    _held: nix::fcntl::Flock<std::fs::File>,
}

/// Waits until no other client on this machine syncs mirror `id` to `host`,
/// for at most `wait`, and holds that until the returned lock is dropped.
/// Two rsyncs into one mirror at once ended one of them with exit 23
/// (partial transfer). The lock is a `flock` on a file in `dir`.
pub fn lock_workspace(dir: &Path, host: &str, id: &str, wait: Duration) -> Result<SyncLock> {
    use nix::errno::Errno;
    use nix::fcntl::{Flock, FlockArg};
    std::fs::create_dir_all(dir).map_err(|e| anyhow!("{}: {e}", dir.display()))?;
    let path = dir.join(format!("slot-sync-{id}-{}.lock", mirror::digest16(host)));
    let deadline = Instant::now() + wait;
    loop {
        let f = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| anyhow!("{}: {e}", path.display()))?;
        match Flock::lock(f, FlockArg::LockExclusiveNonblock) {
            Ok(held) => return Ok(SyncLock { _held: held }),
            Err((_, Errno::EWOULDBLOCK)) if Instant::now() < deadline => {
                std::thread::sleep(
                    LOCK_POLL.min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            Err((_, Errno::EWOULDBLOCK)) => {
                bail!(
                    "another sync of this worktree ran longer than {} s",
                    wait.as_secs()
                )
            }
            Err((_, e)) => bail!("lock {}: {e}", path.display()),
        }
    }
}

/// Why a watched process was killed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// No byte read or written for this long.
    Stalled(Duration),
    /// It ran past its deadline.
    OverLimit(Duration),
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stalled(d) => write!(f, "no byte moved for {} s", d.as_secs()),
            Self::OverLimit(d) => write!(f, "ran over {} s", d.as_secs()),
        }
    }
}

/// Bytes `pid` has read and written so far, from `/proc/<pid>/io`.
fn io_bytes(pid: u32) -> Option<u64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/io")).ok()?;
    let field = |name: &str| {
        s.lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    Some(field("rchar:")? + field("wchar:")?)
}

/// The bytes `pid` and every process below it read and wrote: rsync
/// moves a received file in its forked receiver and its ssh, not in
/// itself. `None` when `pid` cannot be read; a child that cannot be read
/// (it just ended) adds nothing.
fn tree_io_bytes(pid: u32) -> Option<u64> {
    let mut total = io_bytes(pid)?;
    let mut todo = children(pid);
    let mut seen = 0;
    while let Some(p) = todo.pop() {
        seen += 1;
        if seen > 256 {
            break;
        }
        total += io_bytes(p).unwrap_or(0);
        todo.extend(children(p));
    }
    Some(total)
}

/// Bytes `pid` and every process below it read so far (`rchar`), with
/// those of each child it reaped; `None` when `pid` cannot be read.
pub fn tree_read_bytes(pid: u32) -> Option<u64> {
    let rchar = |p: u32| {
        std::fs::read_to_string(format!("/proc/{p}/io"))
            .ok()?
            .lines()
            .find_map(|l| l.strip_prefix("rchar:"))
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    let mut total = rchar(pid)?;
    let mut todo = children(pid);
    let mut seen = 0;
    while let Some(p) = todo.pop() {
        seen += 1;
        if seen > 256 {
            break;
        }
        total += rchar(p).unwrap_or(0);
        todo.extend(children(p));
    }
    Some(total)
}

/// The child processes of `pid`, from every one of its threads.
fn children(pid: u32) -> Vec<u32> {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    tasks
        .flatten()
        .filter_map(|t| std::fs::read_to_string(t.path().join("children")).ok())
        .flat_map(|s| {
            s.split_whitespace()
                .filter_map(|k| k.parse().ok())
                .collect::<Vec<u32>>()
        })
        .collect()
}

/// Kills `child` and the processes it started (rsync's ssh), then reaps it.
fn kill_tree(child: &mut Child) {
    let pid = child.id();
    let kids =
        std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap_or_default();
    for k in kids
        .split_whitespace()
        .filter_map(|k| k.parse::<i32>().ok())
    {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(k),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Waits for `child`. Kills it (and its children) when `stall` is set and
/// its read and written bytes, and those of every process below it, do not
/// change for that long, or when `deadline` passes; `limit` is the bound the
/// deadline stands for, for the message. A process whose counters cannot be
/// read is bounded by the deadline only.
pub fn watch(
    child: &mut Child,
    stall: Option<Duration>,
    deadline: Instant,
    limit: Duration,
) -> Result<ExitStatus, Stop> {
    let pid = child.id();
    let mut last = tree_io_bytes(pid);
    let mut moved = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Ok(st),
            Ok(None) => {}
            Err(_) => {
                kill_tree(child);
                return Err(Stop::OverLimit(limit));
            }
        }
        let now = Instant::now();
        if now >= deadline {
            kill_tree(child);
            return Err(Stop::OverLimit(limit));
        }
        let io = tree_io_bytes(pid);
        if io.is_none() || io != last {
            last = io;
            moved = now;
        } else if let Some(s) = stall
            && now.duration_since(moved) >= s
        {
            kill_tree(child);
            return Err(Stop::Stalled(s));
        }
        std::thread::sleep(POLL.min(deadline.saturating_duration_since(now)));
    }
}

/// `Total bytes sent: 1,234` of rsync's `--stats`.
pub fn stats_bytes_sent(out: &str) -> Option<u64> {
    out.lines()
        .find_map(|l| l.trim().strip_prefix("Total bytes sent:"))
        .map(|v| v.chars().filter(char::is_ascii_digit).collect::<String>())
        .and_then(|d| d.parse().ok())
}

/// Asks the server for the sibling mirrors of `id`. `None` when it does not
/// answer within `wait` or does not know the step (an older slot).
fn ask_siblings(
    r: &Remote<'_>,
    top: &Path,
    id: &str,
    key: &str,
    wait: Duration,
) -> Option<Vec<String>> {
    let (ssh, opts) = r.ssh.split_first()?;
    let mut child = Command::new(ssh)
        .args(opts)
        .arg(r.host)
        .arg(r.remote_slot)
        .args(["__siblings", r.ws_root, id, key])
        .args(r.same_path.then_some(top.as_os_str()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let st = watch(&mut child, None, Instant::now() + wait, wait).ok()?;
    let out = reader.join().ok()?;
    if !st.success() {
        return None;
    }
    let ids: Vec<String> = out.lines().map(str::trim).map(String::from).collect();
    ids.iter()
        .all(|s| mirror::valid_id(s) && s != id)
        .then(|| ids.into_iter().take(mirror::MAX_SIBLINGS).collect())
}

#[cfg(test)]
thread_local! {
    /// A test's stand-in for the rsync on `PATH`, as a command to which the
    /// sync's arguments are appended; empty: rsync itself.
    static RSYNC: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Starts `rsync`, or in a test the stand-in this thread set ([`RSYNC`]).
fn spawn(rsync: &mut Command) -> std::io::Result<Child> {
    #[cfg(test)]
    if let Some((program, pre)) =
        RSYNC.with_borrow(|v| v.split_first().map(|(p, r)| (p.clone(), r.to_vec())))
    {
        let mut c = Command::new(program);
        c.args(pre).args(rsync.get_args());
        for (k, v) in rsync.get_envs() {
            match v {
                Some(v) => c.env(k, v),
                None => c.env_remove(k),
            };
        }
        return c.stdin(Stdio::null()).stdout(Stdio::piped()).spawn();
    }
    rsync.spawn()
}

/// rsync's exit status when a source file vanished while it ran: another
/// job of the tree deleted it. Everything else was sent.
pub const RSYNC_VANISHED: i32 = 24;

/// rsync's exit status of a partial transfer. One cause is a file that
/// changed while rsync read it twice (it failed verification, and again
/// in rsync's own second try); others, such as an unreadable file, stay.
pub const RSYNC_PARTIAL: i32 = 23;

/// How many times [`run_watched`] runs rsync again after it ended with
/// [`RSYNC_PARTIAL`] or [`RSYNC_VANISHED`].
const RERUNS: u32 = 2;

/// Runs `rsync` with its stdout read, killed at a stall or at `deadline`;
/// its stdout.
///
/// Other jobs of the tree write and delete files while it is read. A run
/// that ends with [`RSYNC_PARTIAL`] (a file changed while it was read) or
/// [`RSYNC_VANISHED`] runs again, at most [`RERUNS`] times and within
/// `deadline`: the next run sends the tree as it is then, and deletes on
/// the server what vanished here. When the last run ends with
/// [`RSYNC_VANISHED`], the files that vanished are taken as gone and the
/// sync succeeds; any other exit status fails it.
fn run_watched(rsync: &mut Command, b: &Bounds, deadline: Instant) -> Result<String> {
    rsync
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    let mut reruns = RERUNS;
    loop {
        let (st, out) = run_once(rsync, b, deadline)?;
        if st.success() {
            return Ok(out);
        }
        let code = st.code();
        let churn = matches!(code, Some(RSYNC_PARTIAL | RSYNC_VANISHED));
        if churn && reruns > 0 && Instant::now() < deadline {
            reruns -= 1;
            eprintln!(
                "slot: rsync exited with {st}: a file of the tree changed or vanished while it \
                 was read; syncing again"
            );
            continue;
        }
        if code == Some(RSYNC_VANISHED) {
            eprintln!("slot: files that vanished while rsync read the tree are taken as gone");
            return Ok(out);
        }
        bail!("rsync exited with {st}");
    }
}

/// One run of `rsync` for [`run_watched`]: how it ended and its stdout.
fn run_once(rsync: &mut Command, b: &Bounds, deadline: Instant) -> Result<(ExitStatus, String)> {
    let mut child = spawn(rsync).map_err(|e| anyhow!("rsync: {e}"))?;
    let mut out = child.stdout.take().ok_or_else(|| anyhow!("rsync stdout"))?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let st = watch(&mut child, Some(b.stall), deadline, b.limit);
    let out = reader.join().unwrap_or_default();
    let st = st.map_err(|stop| anyhow!("sync killed: {stop}"))?;
    Ok((st, out))
}

/// Syncs `e` to its own path on the server, for a same-path job, within
/// `b`. A git directory is shared by every worktree of its repository: one
/// sync of a path runs at a time on this machine. With
/// [`Delete::OnlyGone`] it deletes on the server only what its previous
/// sync sent and is gone here.
pub fn sync_extra(e: &same_path::Extra, r: &Remote<'_>, b: &Bounds, delete: Delete) -> Result<()> {
    let kind = match e.kind {
        same_path::Kind::Git => "git",
        same_path::Kind::Tree => "tree",
    };
    let id = format!("{kind}{}", mirror::digest16(&e.path.to_string_lossy()));
    let _lock = crate::paths::runtime_dir()
        .map(|dir| lock_workspace(&dir, r.host, &id, b.limit))
        .transpose()?;
    let deadline = Instant::now() + b.limit;
    let (filters, ignored) = extra_filters(e, b)?;
    let (_, files) = preflight(&e.path, &filters, b, deadline)?;
    let list = sent_list(&id, r.host);
    let (ahead, after, _) = match delete {
        // As in [`sync`]: what the last sync sent and is gone here is
        // deleted there, also below a path the node's `.gitignore` keeps.
        Delete::All if ignored.as_ref().is_some_and(Ignored::keeps) => {
            let (ahead, _, n) = keep_rules(&e.path, &read_sent(list.as_deref()));
            (ahead, Vec::new(), n)
        }
        Delete::All => (Vec::new(), Vec::new(), 0),
        Delete::OnlyGone => keep_rules(&e.path, &read_sent(list.as_deref())),
    };
    let ahead = keep_filter(list.as_deref(), &ahead)?;
    let path = e.path.display();
    let mut rsync = Command::new("rsync");
    rsync.arg("-a");
    // A tree holds sources cargo may read; a git directory does not.
    if e.kind == same_path::Kind::Tree {
        rsync.args(BY_CONTENT);
    }
    rsync
        .args(["--delete", "--mkpath"])
        .args(upload_args(b))
        .args(&ahead)
        .args(&filters)
        .args(&after)
        .arg("-e")
        .arg(r.ssh.join(" "))
        .arg(format!("{path}/"))
        .arg(format!("{}:{path}/", r.host));
    let (_slot, deadline) = take_upload_slot(b, upload_slots_dir().as_deref(), deadline)?;
    run_watched(&mut rsync, b, deadline)?;
    if e.kind == same_path::Kind::Git {
        send_git_config(&e.path, r, b, deadline)?;
    }
    write_sent(list.as_deref(), &files);
    Ok(())
}

/// Sends the `config` of the git directory `dir`, which its sync leaves
/// out, into that directory on the server, without what could hold a
/// credential ([`same_path::config_without_credentials`]): the server
/// holds no credential helper, token or `http.extraHeader` of this
/// machine. The copy is made in a directory of its own and goes alone,
/// deleting nothing; `--checksum` writes it only when it changed.
fn send_git_config(dir: &Path, r: &Remote<'_>, b: &Bounds, deadline: Instant) -> Result<()> {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let src = dir.join("config");
    if !src.is_file() {
        return Ok(());
    }
    let base = crate::paths::runtime_dir().unwrap_or_else(std::env::temp_dir);
    let stage = base.join(format!(
        "slot-git-config-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).with_context(|| format!("create {}", stage.display()))?;
    let copy = stage.join("config");
    let done = same_path::config_without_credentials(&src, &copy)
        .map_err(|e| anyhow!("{e}"))
        .and_then(|()| {
            let mut rsync = rsync_command();
            rsync
                .args(["-a", "--checksum"])
                .args(upload_args(b))
                .arg("-e")
                .arg(r.ssh.join(" "))
                .arg(&copy)
                .arg(format!("{}:{}/", r.host, dir.display()));
            run_watched(&mut rsync, b, deadline).map(drop)
        })
        .with_context(|| format!("{} not sent", src.display()));
    let _ = std::fs::remove_dir_all(&stage);
    done
}

/// Makes the symbolic link `link` on the server, at its own path, with the
/// target text read here (issue #234): a root the job names through it then
/// resolves there as here. The link is sent from a copy in a directory of
/// its own, so what goes is the text read when the job's roots were read;
/// rsync `-a` sends it as a link, into its directory, deleting nothing
/// else, after a list-only run of that rsync ([`preflight`]) showed it
/// sends the link and not what it points to. A link, a file or an empty
/// directory at that path on the server is replaced; a directory with
/// files there ends the sync with rsync's error.
pub fn make_link(link: &crate::roots::Link, r: &Remote<'_>, b: &Bounds) -> Result<()> {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let (Some(dir), Some(name)) = (link.path.parent(), link.path.file_name()) else {
        bail!("link {} has no directory", link.path.display());
    };
    let base = crate::paths::runtime_dir().unwrap_or_else(std::env::temp_dir);
    let stage = base.join(format!(
        "slot-link-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).with_context(|| format!("create {}", stage.display()))?;
    let copy = stage.join(name);
    let done = std::os::unix::fs::symlink(&link.target, &copy)
        .with_context(|| format!("copy of link {}", link.path.display()))
        .and_then(|()| {
            // As a tree's sync: an rsync that would send what the link
            // points to in its place is refused before any byte goes.
            preflight(&stage, &[], b, Instant::now() + b.limit)?;
            let mut rsync = rsync_command();
            rsync
                .args(["-a", "--mkpath"])
                .args(upload_args(b))
                .arg("-e")
                .arg(r.ssh.join(" "))
                .arg(&copy)
                .arg(format!("{}:{}/", r.host, dir.display()));
            // One run: a link is not a tree whose files change while read,
            // and a directory in its way stays in the way.
            rsync
                .env("LC_ALL", "C")
                .stdin(Stdio::null())
                .stdout(Stdio::piped());
            let (st, _) = run_once(&mut rsync, b, Instant::now() + b.limit)?;
            if !st.success() {
                bail!("rsync exited with {st}");
            }
            Ok(())
        });
    let _ = std::fs::remove_dir_all(&stage);
    done
}

/// Syncs the working directory `cwd` of a same-path job on its own when
/// the sync of its tree `top` left it out ([`same_path::cwd_ignored`] in
/// `b`'s mode); whether it did. While another job of `top` is named in the
/// tree-job registry `jobs`, it deletes on the server only what its
/// previous sync sent and is gone here.
pub fn sync_cwd(
    top: &Path,
    cwd: &Path,
    excludes: &[&str],
    r: &Remote<'_>,
    b: &Bounds,
    jobs: Option<&Path>,
) -> Result<bool> {
    if !same_path::cwd_ignored(top, cwd, excludes, b.send_ignored) {
        return Ok(false);
    }
    let delete = match jobs.and_then(|d| other_tree_job(d, top, std::process::id())) {
        Some(_) => Delete::OnlyGone,
        None => Delete::All,
    };
    let e = same_path::Extra {
        path: cwd.to_path_buf(),
        kind: same_path::Kind::Tree,
    };
    sync_extra(&e, r, b, delete)?;
    Ok(true)
}

/// The rsync filter of a git database copy: its objects, refs and `HEAD`,
/// nothing else (no `config` with a login or a header, no hook, no
/// `info/`, no `FETCH_HEAD`, no lock file of a running git, no
/// `objects/info/alternates` or `http-alternates`, which name a path or
/// URL of this machine).
pub const DB_ENTRY_FILTER: [&str; 8] = [
    "--exclude=*.lock",
    "--exclude=/objects/info/alternates",
    "--exclude=/objects/info/http-alternates",
    "--include=/HEAD",
    "--include=/packed-refs",
    "--include=/objects/***",
    "--include=/refs/***",
    "--exclude=*",
];

/// Copies the git database `src` to entry `entry` of the server account's
/// cargo git database (`git_deps::NODE_DB`, relative to its home), within
/// `b`. Only [`DB_ENTRY_FILTER`] crosses; `-rt` without `-l`: a symbolic
/// link is not sent. Adds to what the entry holds (no `--delete`). It
/// holds an upload slot without the cap: the server's `slot shell` admits
/// no other option into the database.
pub fn copy_db_entry(src: &Path, entry: &str, r: &Remote<'_>, b: &Bounds) -> Result<()> {
    let (_slot, deadline) =
        take_upload_slot(b, upload_slots_dir().as_deref(), Instant::now() + b.limit)?;
    let mut rsync = Command::new("rsync");
    rsync
        .args(["-rt", "--mkpath"])
        .args(DB_ENTRY_FILTER)
        .arg("-e")
        .arg(r.ssh.join(" "))
        .arg(format!("{}/", src.display()))
        .arg(format!("{}:{}/{entry}/", r.host, crate::git_deps::NODE_DB));
    run_watched(&mut rsync, b, deadline).map(drop)
}

/// The fields of one line of `rsync --list-only`: the type letter of its
/// mode (`d`, `-`, `l`, …) and what follows the time: the path relative to
/// the listed directory, and for a link ` -> ` and its target.
fn list_entry(line: &str) -> Option<(char, &str)> {
    let kind = line.chars().next()?;
    let mut rest = line;
    for _ in 0..4 {
        rest = rest.trim_start_matches(' ');
        rest = &rest[rest.find(' ')?..];
    }
    Some((kind, rest.strip_prefix(' ')?))
}

/// The path and target of a link entry `rest` of the listing of `root`:
/// split at the ` -> ` after which the path is a symlink on disk, else at
/// the first.
fn split_link<'a>(root: &Path, rest: &'a str) -> Option<(&'a str, &'a str)> {
    let splits: Vec<(&str, &str)> = rest
        .match_indices(" -> ")
        .map(|(i, _)| (&rest[..i], &rest[i + 4..]))
        .collect();
    splits
        .iter()
        .find(|(name, _)| {
            root.join(name)
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
        })
        .or_else(|| splits.first())
        .copied()
}

/// Whether symlink `name` (relative to `root`) with target `target` points
/// outside `root`: an absolute target not under it, or a relative one whose
/// `..` climb above it.
pub fn leaves_tree(root: &Path, name: &Path, target: &Path) -> bool {
    use std::path::Component;
    if target.is_absolute() {
        let t = crate::never_sync::lexical(target);
        return !(t.starts_with(root) || root.canonicalize().is_ok_and(|r| t.starts_with(r)));
    }
    let mut depth = name.parent().map_or(0, |p| {
        p.components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count()
    });
    for c in target.components() {
        match c {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir if depth > 0 => depth -= 1,
            _ => return true,
        }
    }
    false
}

/// Lists what a sync of `src` with `filters` would send, with the rsync it
/// runs (`--list-only`, nothing is copied), counts the symlinks whose
/// target lies outside `src` and names the regular files it would send,
/// relative to `src`. Refuses, before any byte is sent, when that
/// rsync would send the file such a link points to in place of the link (a
/// wrapper on `PATH` that adds `--copy-links` or `--copy-unsafe-links`).
pub fn preflight(
    src: &Path,
    filters: &[String],
    b: &Bounds,
    deadline: Instant,
) -> Result<(usize, Vec<String>)> {
    let mut rsync = rsync_command();
    rsync
        .args(["-a", "-8", "--list-only"])
        .args(filters)
        .arg(format!("{}/", src.display()));
    let out = run_watched(&mut rsync, b, deadline)?;
    let mut outside = 0;
    let mut files = Vec::new();
    let mut followed = Vec::new();
    for line in out.lines() {
        let Some((kind, rest)) = list_entry(line) else {
            continue;
        };
        if kind == 'l' {
            if let Some((name, target)) = split_link(src, rest)
                && leaves_tree(src, Path::new(name), Path::new(target))
            {
                outside += 1;
            }
            continue;
        }
        if rest == "." {
            continue;
        }
        let p = src.join(rest);
        let link = p
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink());
        if kind == '-' && !link {
            files.push(rest.to_string());
        }
        if link && std::fs::read_link(&p).is_ok_and(|t| leaves_tree(src, Path::new(rest), &t)) {
            followed.push(rest.to_string());
        }
    }
    if let Some(first) = followed.first() {
        bail!(
            "the rsync on PATH would send what {} symlink{} outside the tree point{} to \
             ({first}{}): it adds --copy-links or --copy-unsafe-links; nothing was synced",
            followed.len(),
            if followed.len() == 1 { "" } else { "s" },
            if followed.len() == 1 { "s" } else { "" },
            if followed.len() > 1 { ", …" } else { "" },
        );
    }
    Ok((outside, files))
}

/// Syncs the checkout at `top` to mirror `id` on the server, with the
/// toolchain's `excludes`, within `b`. rsync compares every file by content
/// (`--checksum`), not by size and time: a file changed at the same size and
/// time, or a sibling's file of that size and time, would otherwise be taken
/// as it is and the job would build the old content. The mirror keeps its
/// own modification times ([`BY_CONTENT`]).
///
/// What git ignores stays here, by git's own list ([`git_ignored_rules`]; a
/// tracked file is always sent), unless [`Bounds::send_ignored`]: then what
/// git ignores is sent too (generated files, `node_modules`). cargo's build
/// directories stay here in both modes ([`tree_filters`]). While another
/// live job of the same tree is named in the tree-job registry `jobs`
/// ([`TreeJob`]), the sync deletes on the server only what the previous
/// sync of this mirror sent and is gone here ([`keep_rules`]): what that
/// job wrote there stays, and a file renamed or deleted here does not.
pub fn sync(
    top: &Path,
    id: &str,
    excludes: &[&str],
    r: &Remote<'_>,
    b: &Bounds,
    jobs: Option<&Path>,
) -> Result<Synced> {
    sync_from(top, top, id, excludes, r, b, jobs)
}

/// [`sync`] of the files of `top` to the path `at` of a same-path node: a
/// root the job replaced (`--root-from`) lands at its own path with the
/// files of another directory. The mirror is `at`'s: `id`, its sync lock,
/// the list of what was sent there and the tree-job registry name `at`.
/// No `.git` goes (a linked worktree's file included) and a `.git` the
/// node holds at `at` stays: it is the git directory of the checkout at
/// `at`, which other worktrees of that repository share there, not
/// `top`'s. Everything else is read from `top`.
#[allow(clippy::too_many_arguments)]
pub fn sync_from(
    top: &Path,
    at: &Path,
    id: &str,
    excludes: &[&str],
    r: &Remote<'_>,
    b: &Bounds,
    jobs: Option<&Path>,
) -> Result<Synced> {
    let sources = Sources::of(top);
    let asked = Instant::now();
    let _lock = crate::paths::runtime_dir()
        .map(|dir| lock_workspace(&dir, r.host, id, b.limit))
        .transpose()?;
    let t0 = Instant::now();
    let deadline = t0 + b.limit;
    // A same-path mirror keeps a linked worktree's `.git` file; the git
    // directories follow in syncs of their own (`sync_extra`). A mirror
    // gets no `.git` and keeps none ([`MIRROR_GIT_FILTER`]). A replaced
    // root sends none and keeps the node's.
    let git = if r.same_path && top != at {
        "--exclude=/.git"
    } else if r.same_path {
        "--exclude=/.git/"
    } else {
        MIRROR_GIT_FILTER
    };
    let ignored = Ignored::of(top, b)?;
    let mut filters = ignored.args.clone();
    filters.push(git.to_string());
    filters.extend(excludes.iter().map(|x| format!("--exclude={x}")));
    filters.extend(tree_filters(top));
    let (outside_links, files) = preflight(top, &filters, b, deadline)?;
    let list = sent_list(id, r.host);
    let other = jobs.and_then(|d| other_tree_job(d, at, std::process::id()));
    let (ahead, after) = match other {
        Some(pid) => {
            let (ahead, after, gone) = keep_rules(top, &read_sent(list.as_deref()));
            eprintln!(
                "slot: sync keeps the server's extra files: job of pid {pid} runs in this tree \
                 ({gone} file{} gone here deleted there)",
                if gone == 1 { "" } else { "s" }
            );
            (keep_filter(list.as_deref(), &ahead)?, after)
        }
        // The node's `.gitignore` keeps ignored paths from `--delete`
        // ([`GITIGNORE_KEEP_FILTER`]); a file the last sync sent and that
        // is gone here came from here and is deleted there all the same.
        None if ignored.keeps() => {
            let (ahead, _, _) = keep_rules(top, &read_sent(list.as_deref()));
            (keep_filter(list.as_deref(), &ahead)?, Vec::new())
        }
        None => (Vec::new(), Vec::new()),
    };
    // Stamped before rsync reads them: a file changed after this reads as
    // changed here, never as the copy that was sent.
    let stamps = manifest::Stamps::of(top, &files);
    let listed = files.clone();
    let sent = crate::return_sync::Sent::record(top, files);
    let key = mirror::repo_key(top);
    let siblings = ask_siblings(r, at, id, &key, b.stall.min(b.limit));
    let dest = format!("{}:{}/", r.host, r.dest(at, id));
    let kept_at = list.as_deref().map(manifest::path_of);
    // The files that changed, by the manifest of the last sync and a dry
    // run that reads no file ([`manifest`]); `None`: every file goes by
    // content.
    let pick = match manifest::read(kept_at.as_deref(), &dest) {
        Some(kept) => dry_run(top, &dest, r, b, [&ahead, &filters, &after], deadline)
            .ok()
            .and_then(|dry| manifest::dry_items(&dry))
            .and_then(|items| manifest::pick(&stamps, &kept, &items)),
        None => None,
    };
    // The sync itself; `picked`: the filter of a [`manifest::Pick`], which
    // sends and deletes only what it names.
    let run = |picked: Option<&[String]>, deadline: Instant| {
        let mut rsync = rsync_command();
        // `-a` keeps every symlink a link: a link that leaves the tree is
        // never sent as the file it points to.
        rsync
            .arg("-a")
            .args(BY_CONTENT)
            .args(["--delete", "--mkpath"])
            .args(upload_args(b))
            .args(&ahead)
            .args(picked.unwrap_or_default())
            .args(&filters)
            .args(&after);
        if picked.is_some() {
            rsync.args(manifest::AFTER);
        }
        if let Some(sibs) = &siblings {
            rsync.arg("--stats");
            for s in sibs {
                if let Some(d) = r.copy_dest(s) {
                    rsync.arg(format!("--copy-dest={d}"));
                }
            }
        }
        rsync
            .arg("-e")
            .arg(r.ssh.join(" "))
            .arg(format!("{}/", top.display()))
            .arg(&dest);
        run_watched(&mut rsync, b, deadline)
    };
    let (bytes, by_content) = match &pick {
        Some(p) if p.is_empty() => (siblings.as_ref().map(|_| 0), Some((0, stamps.len()))),
        _ => {
            let picked = match &pick {
                Some(p) => Some(merge_filter(
                    list.as_deref(),
                    "pick",
                    &manifest::rules(p, literal_pattern),
                )?),
                None => None,
            };
            let (slot, deadline) = take_upload_slot(b, upload_slots_dir().as_deref(), deadline)?;
            let (out, by_content) = match (&pick, picked) {
                (Some(p), Some(picked)) => match run(Some(&picked), deadline) {
                    Ok(out) => (out, Some((p.send.len(), stamps.len()))),
                    Err(e) => {
                        eprintln!(
                            "slot: sync of the {} changed files failed ({e:#}); every file goes by content",
                            p.send.len()
                        );
                        manifest::forget(kept_at.as_deref());
                        (run(None, deadline)?, None)
                    }
                },
                _ => (run(None, deadline)?, None),
            };
            drop(slot);
            (
                siblings.as_ref().and_then(|_| stats_bytes_sent(&out)),
                by_content,
            )
        }
    };
    write_sent(list.as_deref(), &listed);
    manifest::write(kept_at.as_deref(), &dest, &stamps);
    Ok(Synced {
        bytes,
        elapsed: t0.elapsed(),
        siblings: siblings.map_or(0, |s| s.len()),
        waited: t0.duration_since(asked),
        sources,
        outside_links,
        sent,
        by_content,
        place: r.place(id),
    })
}

/// The dry run of a sync of `top` to `dest` with the filters `filters`, in
/// their order: the same rsync without `--checksum`, so no file is read on
/// either side, which names what it would send, of which size, and what it
/// would delete (`-i`).
fn dry_run(
    top: &Path,
    dest: &str,
    r: &Remote<'_>,
    b: &Bounds,
    filters: [&[String]; 3],
    deadline: Instant,
) -> Result<String> {
    let mut rsync = rsync_command();
    rsync
        .args(["-a", "-n", "-i", "-8", "--no-times", "--delete", "--mkpath"])
        .args(filters.iter().flat_map(|f| f.iter()))
        .arg("-e")
        .arg(r.ssh.join(" "))
        .arg(format!("{}/", top.display()))
        .arg(dest);
    run_watched(&mut rsync, b, deadline).context("dry run of the sync")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn a_git_path_becomes_a_pattern_that_matches_it() {
        assert_eq!(git_path_pattern(b".run/records/"), ".run/records/");
        assert_eq!(git_path_pattern(b"a\\b"), "a\\b");
        assert_eq!(git_path_pattern(b"a\\b*"), "a\\\\b\\*");
        assert_eq!(git_path_pattern(b"x[1]*?.log"), "x\\[1\\]\\*\\?.log");
        assert_eq!(git_path_pattern(b"we\nird"), "we?ird");
        assert_eq!(git_path_pattern(b"bad\xffname/"), "bad*name/");
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let st = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args([
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    }

    /// Review of #236, H4: no rule file outside the runtime directory (the
    /// old filter then), and one made there is new and its owner's only.
    #[test]
    fn the_rule_file_is_made_only_in_the_runtime_directory_for_its_owner() {
        use std::os::unix::fs::PermissionsExt as _;
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let top = root.join("repo");
        write(&top.join(".gitignore"), "*.log\n");
        write(&top.join("x.log"), "ignored\n");
        git_in(&top, &["init", "-q"]);
        git_in(&top, &["add", ".gitignore"]);
        git_in(&top, &["commit", "-qm", "a"]);
        let b = test_bounds();
        let none = Ignored::in_dir(&top, &b, None).unwrap();
        assert_eq!(none.args, [GITIGNORE_FILTER]);
        assert!(none.file.is_none());
        let run = root.join("run");
        std::fs::create_dir(&run).unwrap();
        let i = Ignored::in_dir(&top, &b, Some(run.clone())).unwrap();
        let f = i.file.clone().unwrap();
        assert!(f.starts_with(&run), "{}", f.display());
        let mode = std::fs::metadata(&f).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        drop(i);
        assert!(!f.exists(), "the rule file outlived its sync");
    }

    #[test]
    fn git_gives_the_ignore_rules_of_a_work_tree_only() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        // No work tree: rsync's reading of `.gitignore` applies.
        let plain = root.join("plain");
        write(&plain.join(".gitignore"), "x\n");
        assert_eq!(git_ignored_rules(&plain), None);
        let top = root.join("repo");
        write(&top.join(".gitignore"), "/out/\n*.log\n/skip/\n");
        write(&top.join("out/a"), "a\n");
        write(&top.join("t.log"), "tracked\n");
        write(&top.join("u.log"), "untracked\n");
        write(&top.join("skip/inner/f"), "f\n");
        git_in(&top, &["init", "-q"]);
        git_in(&top, &["add", "-f", ".gitignore", "t.log"]);
        git_in(&top, &["commit", "-qm", "a"]);
        assert_eq!(
            git_ignored_rules(&top).unwrap(),
            ["- /out/", "- /skip/", "- /u.log", "R /t.log"]
        );
        // A root inside the repository: its paths are relative to it.
        write(&top.join("sub/.gitignore"), "*.tmp\n");
        write(&top.join("sub/a.tmp"), "a\n");
        assert_eq!(git_ignored_rules(&top.join("sub")).unwrap(), ["- /a.tmp"]);
        // A root the repository ignores whole: no list from git.
        assert_eq!(git_ignored_rules(&top.join("skip/inner")), None);
    }

    /// A node reached through a fake ssh that runs the server's command in
    /// `<root>/node` (its home) and writes that command line to
    /// `<root>/server-line`: `(home, ssh)`.
    fn fake_node(root: &Path) -> (PathBuf, Vec<String>) {
        let home = root.join("node");
        std::fs::create_dir_all(&home).unwrap();
        let script = root.join("ssh.sh");
        std::fs::write(
            &script,
            "home=$1; shift 2; cd \"$home\" || exit 1\n\
             printf '%s\\n' \"$*\" > \"$home/../server-line\"\nexec \"$@\"\n",
        )
        .unwrap();
        let ssh = vec![
            "sh".to_string(),
            script.display().to_string(),
            home.display().to_string(),
        ];
        (home, ssh)
    }

    /// Copies `src` to entry `entry` of the fake node at `root`.
    fn copy_to_node(root: &Path, src: &Path, entry: &str) -> PathBuf {
        let (home, ssh) = fake_node(root);
        let r = Remote {
            host: "node",
            ssh: &ssh,
            ws_root: ".local/state/slot/ws",
            remote_slot: "slot",
            same_path: false,
        };
        copy_db_entry(src, entry, &r, &test_bounds()).unwrap();
        home
    }

    #[test]
    fn no_alternates_of_a_git_database_reach_the_node() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let src = root.join("db-here");
        std::fs::create_dir_all(src.join("objects/info")).unwrap();
        std::fs::create_dir_all(src.join("objects/ab")).unwrap();
        std::fs::write(src.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(src.join("objects/ab/cd"), "x").unwrap();
        std::fs::write(src.join("objects/info/alternates"), "/srv/here/objects\n").unwrap();
        std::fs::write(src.join("objects/info/http-alternates"), "https://h/o\n").unwrap();
        let home = copy_to_node(&root, &src, "dep-00ff00ff00ff00ff");
        let entry = home
            .join(crate::git_deps::NODE_DB)
            .join("dep-00ff00ff00ff00ff");
        assert!(entry.join("objects/ab/cd").is_file(), "the objects cross");
        assert!(entry.join("HEAD").is_file());
        for f in ["objects/info/alternates", "objects/info/http-alternates"] {
            assert!(!entry.join(f).exists(), "{f} crossed");
        }
    }

    #[test]
    fn a_link_inside_a_node_entry_is_replaced_not_written_through() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let src = root.join("db-here");
        std::fs::create_dir_all(src.join("objects/ab")).unwrap();
        std::fs::create_dir_all(src.join("refs/heads")).unwrap();
        std::fs::write(src.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(src.join("objects/ab/cd"), "x").unwrap();
        std::fs::write(src.join("refs/heads/main"), "0123\n").unwrap();
        // The node's entry already holds links out of it, where the copy
        // writes a file and two directories.
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("file"), "keep\n").unwrap();
        let entry = root
            .join("node")
            .join(crate::git_deps::NODE_DB)
            .join("dep-00ff00ff00ff00ff");
        std::fs::create_dir_all(&entry).unwrap();
        std::os::unix::fs::symlink(outside.join("file"), entry.join("HEAD")).unwrap();
        std::os::unix::fs::symlink(&outside, entry.join("objects")).unwrap();
        std::os::unix::fs::symlink(&outside, entry.join("refs")).unwrap();
        let home = copy_to_node(&root, &src, "dep-00ff00ff00ff00ff");
        let line = std::fs::read_to_string(root.join("server-line")).unwrap();
        let roots = crate::shell::Roots {
            ws: &home.join(".local/state/slot/ws"),
            cache: &home.join(".local/state/slot/cache"),
            same_path: &[],
            cargo_git_db: &home.join(crate::git_deps::NODE_DB),
        };
        assert!(
            matches!(
                crate::shell::plan(line.trim(), &home, &roots),
                Ok(crate::shell::Plan::Rsync(_))
            ),
            "the node admits the client's own copy: {line}"
        );
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            1,
            "nothing written outside the entry"
        );
        assert_eq!(
            std::fs::read_to_string(outside.join("file")).unwrap(),
            "keep\n"
        );
        for (p, dir) in [("HEAD", false), ("objects", true), ("refs", true)] {
            let m = std::fs::symlink_metadata(entry.join(p)).unwrap();
            assert!(!m.file_type().is_symlink(), "{p} is still a link");
            assert_eq!(m.is_dir(), dir, "{p}");
        }
        assert!(entry.join("objects/ab/cd").is_file());
    }

    #[test]
    fn rsync_stats_give_the_bytes_sent() {
        let out = "Number of files: 3\nTotal bytes sent: 1,234,567\nTotal bytes received: 46\n";
        assert_eq!(stats_bytes_sent(out), Some(1_234_567));
        assert_eq!(stats_bytes_sent("Total bytes sent: 153"), Some(153));
        assert_eq!(stats_bytes_sent("nothing"), None);
    }

    #[test]
    fn the_line_names_bytes_seconds_and_siblings() {
        let s = Synced {
            bytes: Some(4096),
            elapsed: Duration::from_millis(1250),
            siblings: 2,
            waited: Duration::ZERO,
            sources: Sources::Git {
                head: Some("1a2b3c4".into()),
                changed: 3,
            },
            outside_links: 0,
            sent: crate::return_sync::Sent::default(),
            by_content: None,
            place: Place::SamePath,
        };
        assert_eq!(
            s.line("node"),
            "slot: synced to node in 1.2 s, 4096 bytes sent, 2 sibling mirrors as base, \
             at 1a2b3c4 + 3 changed files, same path"
        );
        let after = Synced {
            waited: Duration::from_millis(3400),
            ..s.clone()
        };
        assert!(
            after.line("node").ends_with(
                ", after 3.4 s waiting for another sync of this worktree, at 1a2b3c4 + 3 changed files, same path"
            ),
            "{}",
            after.line("node")
        );
        let fresh = Synced {
            sources: Sources::Git {
                head: None,
                changed: 1,
            },
            ..s.clone()
        };
        assert!(
            fresh
                .line("node")
                .ends_with(", at no commit + 1 changed file, same path"),
            "{}",
            fresh.line("node")
        );
        let nogit = Synced {
            sources: Sources::Unknown("git: No such file or directory (os error 2)".into()),
            ..s.clone()
        };
        assert!(
            nogit.line("node").ends_with(
                ", sources not named, git unavailable (git: No such file or directory (os error 2)), same path"
            ),
            "{}",
            nogit.line("node")
        );
        let picked = Synced {
            by_content: Some((2, 900)),
            ..s.clone()
        };
        assert!(
            picked.line("node").contains(
                ", 2 of 900 files read (the others unchanged since the last sync), at 1a2b3c4"
            ),
            "{}",
            picked.line("node")
        );
        let old = Synced {
            bytes: None,
            siblings: 0,
            ..s
        };
        assert!(
            old.line("node").contains("not counted"),
            "{}",
            old.line("node")
        );
    }

    /// The line ends with where the tree went. A client that set no
    /// same-path mode, or whose tree lies outside its same-path root, syncs
    /// to a mirror under the server's workspace root, and its job runs
    /// there with a target directory in the server's cache; the line names
    /// that directory, `~/…` for a root relative to the home of the
    /// server's account (the default) and as it is for an absolute one.
    #[test]
    fn the_line_ends_with_the_mode_and_the_directory_on_the_server() {
        let remote = |ws_root: &'static str, same_path| Remote {
            host: "node",
            ssh: &[],
            ws_root,
            remote_slot: "slot",
            same_path,
        };
        let id = "0123456789abcdef";
        let own = remote(crate::paths::DEFAULT_REMOTE_WSROOT, true).place(id);
        assert_eq!(own, Place::SamePath);
        let home = remote(crate::paths::DEFAULT_REMOTE_WSROOT, false).place(id);
        assert_eq!(
            home,
            Place::Mirror("~/.local/state/slot/ws/0123456789abcdef".into())
        );
        let absolute = remote("/srv/slot/ws", false).place(id);
        assert_eq!(
            absolute,
            Place::Mirror("/srv/slot/ws/0123456789abcdef".into())
        );
        let synced = |place| Synced {
            bytes: Some(0),
            elapsed: Duration::from_millis(500),
            siblings: 0,
            waited: Duration::ZERO,
            sources: Sources::Git {
                head: Some("1a2b3c4".into()),
                changed: 0,
            },
            outside_links: 0,
            sent: crate::return_sync::Sent::default(),
            by_content: None,
            place,
        };
        assert_eq!(
            synced(own).line("node"),
            "slot: synced to node in 0.5 s, 0 bytes sent, at 1a2b3c4 + 0 changed files, same path"
        );
        assert_eq!(
            synced(home).line("node"),
            "slot: synced to node in 0.5 s, 0 bytes sent, at 1a2b3c4 + 0 changed files, \
             mirror ~/.local/state/slot/ws/0123456789abcdef"
        );
        assert_eq!(
            synced(absolute).line("node"),
            "slot: synced to node in 0.5 s, 0 bytes sent, at 1a2b3c4 + 0 changed files, \
             mirror /srv/slot/ws/0123456789abcdef"
        );
    }

    #[test]
    fn a_link_leaves_the_tree_by_an_absolute_target_or_a_climb_above_it() {
        let root = Path::new("/w/tree");
        let leaves =
            |name: &str, target: &str| leaves_tree(root, Path::new(name), Path::new(target));
        assert!(leaves("a", "/etc/passwd"));
        assert!(leaves("a", "/w/treeish/x"));
        assert!(!leaves("a", "/w/tree/b/c"));
        assert!(leaves("a", "../x"));
        assert!(leaves("sub/a", "../../x"));
        assert!(leaves("sub/a", "./../b/../../x"));
        assert!(!leaves("sub/a", "../b"));
        assert!(!leaves("sub/deeper/a", "../../b/./c"));
        assert!(!leaves("a", "b/c"));
    }

    #[test]
    fn a_listing_line_gives_its_type_and_path() {
        assert_eq!(
            list_entry("drwxr-xr-x          4,096 2026/11/24 12:34:41 ."),
            Some(('d', "."))
        );
        assert_eq!(
            list_entry("lrwxrwxrwx             15 2026/11/24 12:34:41 sub/up -> ../../f"),
            Some(('l', "sub/up -> ../../f"))
        );
        assert_eq!(
            list_entry("-rw-r--r--              2 2026/11/24 12:34:41  lead space"),
            Some(('-', " lead space"))
        );
        assert_eq!(list_entry("total size is 0"), None);
        let t = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("y", t.path().join("a -> b")).unwrap();
        assert_eq!(split_link(t.path(), "a -> b -> y"), Some(("a -> b", "y")));
        assert_eq!(split_link(t.path(), "c -> d"), Some(("c", "d")));
    }

    #[test]
    fn the_preflight_counts_links_that_leave_the_tree_and_copies_nothing() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let tree = root.join("tree");
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        std::fs::create_dir_all(tree.join("out")).unwrap();
        std::fs::write(root.join("secret"), "s").unwrap();
        std::fs::write(tree.join("sub/x"), "x").unwrap();
        std::fs::write(tree.join(".gitignore"), "out/\n").unwrap();
        std::os::unix::fs::symlink(root.join("secret"), tree.join("abs")).unwrap();
        std::os::unix::fs::symlink("../../secret", tree.join("sub/up")).unwrap();
        std::os::unix::fs::symlink("sub/x", tree.join("inside")).unwrap();
        std::os::unix::fs::symlink("../../secret", tree.join("out/ignored")).unwrap();
        let filters = ["--filter=:- .gitignore".to_string()];
        let b = Bounds::default();
        let (n, files) = preflight(&tree, &filters, &b, Instant::now() + b.limit).unwrap();
        assert_eq!(files, [".gitignore", "sub/x"]);
        assert_eq!(n, 2, "abs and sub/up; inside stays inside, out/ is ignored");
    }

    #[test]
    fn the_sources_are_the_head_and_the_changed_files_git_does_not_ignore() {
        let d = tempfile::tempdir().unwrap();
        let top = d.path().join("r");
        std::fs::create_dir(&top).unwrap();
        let git = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(&top)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args([
                    "-c",
                    "commit.gpgSign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .stdout(Stdio::null())
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(top.join("a"), "1").unwrap();
        assert_eq!(
            Sources::of(&top),
            Sources::Git {
                head: None,
                changed: 1
            }
        );
        std::fs::write(top.join(".gitignore"), "out/\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "c"]);
        std::fs::write(top.join("a"), "2").unwrap();
        std::fs::write(top.join("new"), "n").unwrap();
        std::fs::create_dir(top.join("out")).unwrap();
        std::fs::write(top.join("out/x"), "ignored").unwrap();
        let Sources::Git { head, changed } = Sources::of(&top) else {
            panic!("{:?}", Sources::of(&top));
        };
        assert_eq!(changed, 2);
        assert!(head.is_some_and(|h| h.len() >= 7 && h.chars().all(|c| c.is_ascii_hexdigit())));
        assert!(matches!(
            Sources::of(&d.path().join("missing")),
            Sources::Unknown(_)
        ));
    }

    #[test]
    fn one_sync_of_a_worktree_to_a_server_runs_at_a_time() {
        let d = tempfile::tempdir().unwrap();
        let held = lock_workspace(d.path(), "node", "00aa", Duration::from_secs(1)).unwrap();
        let t0 = Instant::now();
        let second = lock_workspace(d.path(), "node", "00aa", Duration::from_millis(300));
        assert!(second.is_err(), "a second sync ran beside the first");
        assert!(t0.elapsed() >= Duration::from_millis(300), "it waited");
        assert!(lock_workspace(d.path(), "other", "00aa", Duration::ZERO).is_ok());
        assert!(lock_workspace(d.path(), "node", "00bb", Duration::ZERO).is_ok());
        let waiter = {
            let dir = d.path().to_path_buf();
            std::thread::spawn(move || {
                let t = Instant::now();
                lock_workspace(&dir, "node", "00aa", Duration::from_secs(10)).map(|_| t.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(400));
        drop(held);
        let waited = waiter.join().unwrap().unwrap();
        assert!(waited >= Duration::from_millis(300), "{waited:?}");
    }

    #[test]
    fn a_process_that_moves_no_byte_is_killed_at_the_stall_window() {
        let mut c = Command::new("sleep").arg("20").spawn().unwrap();
        let t0 = Instant::now();
        let got = watch(
            &mut c,
            Some(Duration::from_millis(500)),
            t0 + Duration::from_secs(20),
            Duration::from_secs(20),
        );
        assert_eq!(got, Err(Stop::Stalled(Duration::from_millis(500))));
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        assert!(c.try_wait().unwrap().is_some(), "reaped");
    }

    /// rsync receiving a file moves no byte of its own: its forked receiver
    /// and its ssh do. A child that moves bytes while the watched process
    /// waits is no stall.
    #[test]
    fn bytes_a_child_moves_while_its_parent_waits_are_no_stall() {
        let mut c = Command::new("sh")
            .args([
                "-c",
                "( i=0; while [ $i -lt 20 ]; do echo xxxxxxxxxxxxxxxx; sleep 0.1; i=$((i+1)); done ) & wait",
            ])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let limit = Duration::from_secs(20);
        let got = watch(
            &mut c,
            Some(Duration::from_millis(700)),
            Instant::now() + limit,
            limit,
        );
        assert!(got.is_ok_and(|st| st.success()), "{got:?}");
    }

    #[test]
    fn a_process_that_keeps_moving_bytes_is_killed_at_the_limit() {
        let mut c = Command::new("sh")
            .args(["-c", "while :; do echo xxxxxxxxxxxxxxxx; sleep 0.05; done"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let t0 = Instant::now();
        let limit = Duration::from_millis(1500);
        let got = watch(&mut c, Some(Duration::from_millis(700)), t0 + limit, limit);
        assert_eq!(got, Err(Stop::OverLimit(limit)), "not a stall: it wrote");
        assert!(t0.elapsed() >= limit && t0.elapsed() < Duration::from_secs(5));
    }

    /// Bounds of a test: no host-wide upload slot, no bandwidth cap.
    fn test_bounds() -> Bounds {
        Bounds {
            bwlimit: 0,
            upload_slots: 0,
            ..Bounds::default()
        }
    }

    /// Syncs `top` to the fake node at `root` as mirror `id`, with the
    /// tree-job registry `jobs`; the mirror's path.
    fn sync_to_node(root: &Path, top: &Path, jobs: Option<&Path>, b: &Bounds) -> PathBuf {
        let (home, ssh) = fake_node(root);
        // One mirror per tree: tests run beside each other in one process.
        let id = mirror::digest16(&top.to_string_lossy());
        let r = Remote {
            host: "node",
            ssh: &ssh,
            ws_root: "ws",
            // Not a slot: the sibling step fails and the plain sync runs.
            remote_slot: "false",
            same_path: false,
        };
        sync(top, &id, &["/target"], &r, b, jobs).unwrap();
        home.join("ws").join(id)
    }

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    #[test]
    fn asked_to_send_ignored_files_the_sync_leaves_out_only_cargo_build_directories() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let top = root.join("tree");
        write(&top.join(".gitignore"), "/gen/\n/target/\nnode_modules/\n");
        write(&top.join("Cargo.toml"), "[workspace]\n");
        write(&top.join("gen/out.txt"), "generated\n");
        write(&top.join("target/debug/x"), "build\n");
        // A crate's own build directory, and one cargo marked.
        write(&top.join("sub/Cargo.toml"), "[package]\n");
        write(&top.join("sub/target/y"), "build\n");
        write(&top.join("tools/target/CACHEDIR.TAG"), "Signature\n");
        write(&top.join("tools/target/z"), "build\n");
        write(&top.join("info/target/.rustc_info.json"), "{}\n");
        // One of another name, made here with `--target-dir build/writers`:
        // its mark is the one cargo writes.
        write(
            &top.join("build/writers/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n\
             # This file is a cache directory tag created by cargo.\n",
        );
        write(&top.join("build/writers/debug/deps/libx.rlib"), "build\n");
        // A tag another tool wrote marks no build output of cargo's.
        write(
            &top.join("venv/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        );
        write(&top.join("venv/bin/tool"), "tool\n");
        // A directory named target that cargo did not make: inputs.
        write(&top.join("fixtures/target/input"), "fixture\n");
        // node_modules is not walked: its Cargo.toml excludes nothing.
        write(&top.join("node_modules/pkg/Cargo.toml"), "[package]\n");
        write(&top.join("node_modules/pkg/target/w"), "kept\n");
        let ignored = Bounds {
            send_ignored: true,
            ..test_bounds()
        };
        let m = sync_to_node(&root, &top, None, &ignored);
        for f in [
            "gen/out.txt",
            "fixtures/target/input",
            "node_modules/pkg/target/w",
            "sub/Cargo.toml",
            "venv/bin/tool",
        ] {
            assert!(m.join(f).is_file(), "{f} did not reach the node");
        }
        for d in [
            "target",
            "sub/target",
            "tools/target",
            "info/target",
            "build/writers",
        ] {
            assert!(!m.join(d).exists(), "{d} reached the node");
        }
        // The node's own build in that directory outlives the next sync.
        write(&m.join("build/writers/debug/deps/libx.rlib"), "node's\n");
        let again = sync_to_node(&root, &top, None, &ignored);
        assert_eq!(
            std::fs::read_to_string(again.join("build/writers/debug/deps/libx.rlib"))
                .ok()
                .as_deref(),
            Some("node's\n"),
            "the sync touched the node's build output"
        );
    }

    #[test]
    fn the_build_directory_list_skips_git_and_node_modules() {
        let t = tempfile::tempdir().unwrap();
        let top = t.path();
        write(&top.join("Cargo.toml"), "");
        write(&top.join("a/b/Cargo.toml"), "");
        write(&top.join(".git/x/Cargo.toml"), "");
        write(&top.join("node_modules/p/Cargo.toml"), "");
        write(&top.join("t/target/CACHEDIR.TAG"), "");
        write(&top.join("we[ird]/Cargo.toml"), "");
        assert_eq!(
            build_dirs(top),
            ["/a/b/target", "/t/target", "/target", "/we\\[ird\\]/target"]
        );
    }

    #[test]
    fn a_sync_keeps_the_nodes_extra_files_while_another_job_of_the_tree_runs() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let top = root.join("tree");
        let jobs = root.join("jobs");
        write(&top.join("a"), "a\n");
        let m = sync_to_node(&root, &top, Some(&jobs), &test_bounds());
        write(&m.join("written-by-a-job"), "x\n");
        // Another job of the same tree runs: its file on the node stays.
        let mut other = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::create_dir_all(&jobs).unwrap();
        std::fs::write(
            jobs.join(other.id().to_string()),
            format!("{}\n", top.display()),
        )
        .unwrap();
        // A job of another tree does not count.
        let mut stranger = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::write(jobs.join(stranger.id().to_string()), "/elsewhere\n").unwrap();
        assert_eq!(
            other_tree_job(&jobs, &top, std::process::id()),
            Some(other.id())
        );
        sync_to_node(&root, &top, Some(&jobs), &test_bounds());
        assert!(m.join("written-by-a-job").is_file(), "deleted beside a job");
        // Once it ended, the next sync deletes it, and the entry goes.
        other.kill().unwrap();
        other.wait().unwrap();
        stranger.kill().unwrap();
        stranger.wait().unwrap();
        sync_to_node(&root, &top, Some(&jobs), &test_bounds());
        assert!(!m.join("written-by-a-job").exists(), "kept with no job");
        assert!(!jobs.join(other.id().to_string()).exists());
    }

    /// More files gone here than the argument list of one rsync can name:
    /// the sync beside another job of the tree still runs, and deletes them
    /// on the node.
    #[test]
    fn a_deletion_larger_than_the_argument_list_still_syncs_beside_a_job() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let top = root.join("tree");
        let jobs = root.join("jobs");
        write(&top.join("a"), "a\n");
        write(&top.join("gone/one"), "1\n");
        let m = sync_to_node(&root, &top, Some(&jobs), &test_bounds());
        assert!(m.join("gone/one").is_file());
        // The sent list names many more files, each gone here, whose rules
        // together pass the system's limit on the argument list.
        let id = mirror::digest16(&top.to_string_lossy());
        let list = sent_list(&id, "node").unwrap();
        let arg_max = nix::unistd::sysconf(nix::unistd::SysconfVar::ARG_MAX)
            .ok()
            .flatten()
            .unwrap_or(2 << 20) as usize;
        let long = "x".repeat(200);
        let mut sent = read_sent(Some(&list));
        let mut bytes = 0;
        for i in 0.. {
            let f = format!("gone/d{}/{long}-{i}", i % 50);
            bytes += f.len() + 16;
            sent.push(f);
            if bytes > arg_max + (arg_max / 4) {
                break;
            }
        }
        write_sent(Some(&list), &sent);
        std::fs::remove_dir_all(top.join("gone")).unwrap();
        let mut other = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::create_dir_all(&jobs).unwrap();
        std::fs::write(
            jobs.join(other.id().to_string()),
            format!("{}\n", top.display()),
        )
        .unwrap();
        let (home, ssh) = fake_node(&root);
        let r = Remote {
            host: "node",
            ssh: &ssh,
            ws_root: "ws",
            remote_slot: "false",
            same_path: false,
        };
        let got = sync(&top, &id, &["/target"], &r, &test_bounds(), Some(&jobs));
        other.kill().unwrap();
        other.wait().unwrap();
        assert!(got.is_ok(), "{:?}", got.err());
        assert!(
            !home.join("ws").join(&id).join("gone").exists(),
            "kept on the node"
        );
        assert!(m.join("a").is_file());
    }

    /// An rsync on this thread that adds what it and every process below
    /// it read (`rchar` of `/proc/<pid>/io`, which takes in each child it
    /// reaped) to the file it returns.
    fn counted_rsync(dir: &Path) -> PathBuf {
        let log = dir.join("read-bytes");
        let script = dir.join("rsync-counted.sh");
        std::fs::write(
            &script,
            format!(
                "rsync \"$@\"\nst=$?\nsed -n 's/^rchar: //p' /proc/$$/io >> '{}'\nexit $st\n",
                log.display()
            ),
        )
        .unwrap();
        TEST_RSYNC.with(|r| *r.borrow_mut() = Some(script));
        log
    }

    /// The bytes the counted rsync read since the last call, and clears it.
    fn read_bytes(log: &Path) -> u64 {
        let n = std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse::<u64>().ok())
            .sum();
        let _ = std::fs::remove_file(log);
        n
    }

    /// A tree of 16 files of 256 KiB each (`a`, `b`, `sub/c`, `sub/d` and
    /// 12 more), bytes no compression shrinks.
    fn tree_of_4_mib(top: &Path) -> u64 {
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let more = (0..12).map(|i| format!("sub/more/{i}"));
        let names = ["a", "b", "sub/c", "sub/d"].map(String::from);
        for f in names.into_iter().chain(more) {
            let bytes: Vec<u8> = (0..256 << 10)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            std::fs::create_dir_all(top.join(&f).parent().unwrap()).unwrap();
            std::fs::write(top.join(&f), bytes).unwrap();
        }
        4 << 20
    }

    #[test]
    fn a_second_sync_of_an_unchanged_tree_reads_no_file_contents() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let top = root.join("tree");
        let size = tree_of_4_mib(&top);
        let log = counted_rsync(&root);
        let m = sync_to_node(&root, &top, None, &test_bounds());
        let first = read_bytes(&log);
        assert!(first >= size, "the first sync reads the tree: {first}");
        assert_eq!(
            std::fs::read(m.join("sub/d")).unwrap(),
            std::fs::read(top.join("sub/d")).unwrap()
        );
        sync_to_node(&root, &top, None, &test_bounds());
        let second = read_bytes(&log);
        assert!(
            second < 256 << 10,
            "a repeat sync of an unchanged tree read {second} bytes; the tree has {size}"
        );
        // That sync was the dry run alone, which a node's `slot shell`
        // admits as it admits a sync.
        let line = std::fs::read_to_string(root.join("server-line")).unwrap();
        let flags = line.split_whitespace().nth(2).unwrap_or_default();
        assert!(
            flags.split('.').next().is_some_and(|f| f.contains('n')),
            "not the dry run: {line}"
        );
        let home = root.join("node");
        let roots = crate::shell::Roots {
            ws: &home.join("ws"),
            cache: &home.join("cache"),
            same_path: &[],
            cargo_git_db: &home.join(crate::git_deps::NODE_DB),
        };
        assert!(
            matches!(
                crate::shell::plan(line.trim(), &home, &roots),
                Ok(crate::shell::Plan::Rsync(_))
            ),
            "the node refuses the dry run: {line}"
        );
        // A file changed here at the same size and time goes, and only it
        // is read.
        let before = std::fs::metadata(top.join("a")).unwrap();
        let mut a = std::fs::read(top.join("a")).unwrap();
        a[7] ^= 0xff;
        std::fs::write(top.join("a"), &a).unwrap();
        let f = std::fs::File::options()
            .write(true)
            .open(top.join("a"))
            .unwrap();
        f.set_modified(before.modified().unwrap()).unwrap();
        drop(f);
        // One file goes from the server and one from here.
        std::fs::remove_file(m.join("sub/c")).unwrap();
        std::fs::remove_file(top.join("b")).unwrap();
        sync_to_node(&root, &top, None, &test_bounds());
        let third = read_bytes(&log);
        assert_eq!(
            std::fs::read(m.join("a")).unwrap(),
            a,
            "the change reached the node"
        );
        assert!(
            m.join("sub/c").is_file(),
            "a file the node lost is sent again"
        );
        assert!(
            !m.join("b").exists(),
            "a file deleted here is deleted there"
        );
        assert!(
            third < size,
            "a sync of two files read {third} bytes; the tree has {size}"
        );
        TEST_RSYNC.with(|r| *r.borrow_mut() = None);
    }

    #[test]
    fn two_syncs_of_one_tree_at_once_read_it_once() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let top = root.join("tree");
        let size = tree_of_4_mib(&top);
        let logs: Vec<PathBuf> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..2)
                .map(|i| {
                    let (root, top) = (root.clone(), top.clone());
                    s.spawn(move || {
                        let dir = root.join(format!("counter-{i}"));
                        std::fs::create_dir_all(&dir).unwrap();
                        let log = counted_rsync(&dir);
                        sync_to_node(&root, &top, None, &test_bounds());
                        log
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let reads: Vec<u64> = logs.iter().map(|l| read_bytes(l)).collect();
        // The one that waited finds the tree sent and reads no file.
        assert!(
            reads.iter().min().is_some_and(|&n| n < 256 << 10),
            "two syncs of a tree of {size} bytes read {reads:?}: each read it"
        );
    }

    #[test]
    fn a_job_names_its_tree_while_it_runs_and_not_after() {
        let t = tempfile::tempdir().unwrap();
        let jobs = t.path().join("jobs");
        let top = Path::new("/w/tree");
        let me = std::process::id();
        let held = TreeJob::register(&jobs, top).unwrap();
        assert_eq!(
            std::fs::read_to_string(jobs.join(me.to_string())).unwrap(),
            "/w/tree\n"
        );
        assert_eq!(other_tree_job(&jobs, top, me), None, "its own entry");
        assert_eq!(other_tree_job(&jobs, top, 1), Some(me));
        drop(held);
        assert!(!jobs.join(me.to_string()).exists());
    }

    /// A job with more roots than its tree names each of them: the look
    /// for any of them finds it, and its file holds a line for each.
    #[test]
    fn a_job_names_its_tree_and_each_of_its_roots() {
        let t = tempfile::tempdir().unwrap();
        let jobs = t.path().join("jobs");
        let (tree, root) = (Path::new("/w/tree"), Path::new("/w/root"));
        let me = std::process::id();
        let held = [
            TreeJob::register(&jobs, tree).unwrap(),
            TreeJob::register(&jobs, root).unwrap(),
        ];
        assert_eq!(other_tree_job(&jobs, tree, 1), Some(me), "its tree");
        assert_eq!(other_tree_job(&jobs, root, 1), Some(me), "its root");
        assert_eq!(other_tree_job(&jobs, Path::new("/w"), 1), None);
        assert_eq!(other_tree_job(&jobs, tree, me), None, "its own entry");
        assert_eq!(
            std::fs::read_to_string(jobs.join(me.to_string())).unwrap(),
            "/w/tree\n/w/root\n"
        );
        drop(held);
        assert!(!jobs.join(me.to_string()).exists());
    }

    /// The entries of a job end one by one: a path whose entry ended is
    /// named no longer, the others are.
    #[test]
    fn a_job_that_ends_one_entry_still_names_its_other_paths() {
        let t = tempfile::tempdir().unwrap();
        let jobs = t.path().join("jobs");
        let (tree, root) = (Path::new("/w/tree"), Path::new("/w/root"));
        let me = std::process::id();
        let of_tree = TreeJob::register(&jobs, tree).unwrap();
        let of_root = TreeJob::register(&jobs, root).unwrap();
        drop(of_tree);
        assert_eq!(other_tree_job(&jobs, root, 1), Some(me), "its root");
        assert_eq!(other_tree_job(&jobs, tree, 1), None, "its tree");
        drop(of_root);
        assert_eq!(other_tree_job(&jobs, root, 1), None);
        assert!(!jobs.join(me.to_string()).exists());
    }

    /// The file of a process is replaced as a whole: after each entry made
    /// and each entry ended the registry holds the one file of the process,
    /// or none after the last, and the directory of the registry holds
    /// nothing else beside it.
    #[test]
    fn a_rewrite_of_an_entry_leaves_one_file_and_nothing_beside_the_registry() {
        let t = tempfile::tempdir().unwrap();
        let jobs = t.path().join("jobs");
        let me = std::process::id().to_string();
        let names = |dir: &Path| {
            let mut found = Vec::new();
            for entry in std::fs::read_dir(dir).unwrap() {
                found.push(entry.unwrap().file_name().to_string_lossy().into_owned());
            }
            found.sort();
            found
        };
        let of_tree = TreeJob::register(&jobs, Path::new("/w/tree")).unwrap();
        assert_eq!(names(&jobs), [me.as_str()]);
        assert_eq!(names(t.path()), ["jobs"]);
        let of_root = TreeJob::register(&jobs, Path::new("/w/root")).unwrap();
        assert_eq!(names(&jobs), [me.as_str()]);
        assert_eq!(names(t.path()), ["jobs"]);
        drop(of_tree);
        assert_eq!(names(&jobs), [me.as_str()]);
        assert_eq!(names(t.path()), ["jobs"]);
        drop(of_root);
        assert!(names(&jobs).is_empty(), "{:?}", names(&jobs));
        assert_eq!(names(t.path()), ["jobs"]);
    }

    /// A directory with the name of the file a rewrite is written to keeps
    /// the rewrite from being made. No entry is made then, and the file of
    /// the process keeps the lines it had: none before its first entry.
    /// When one of two entries ends then, the file stays as it was. With
    /// the directory gone, the next rewrite holds the entries that run.
    #[test]
    fn a_rewrite_that_cannot_be_made_leaves_the_file_with_the_lines_it_had() {
        let t = tempfile::tempdir().unwrap();
        let jobs = t.path().join("jobs");
        let me = std::process::id().to_string();
        let file = jobs.join(&me);
        let held = t.path().join(format!("jobs.{me}.new"));
        let names = |dir: &Path| {
            let mut found = Vec::new();
            for entry in std::fs::read_dir(dir).unwrap() {
                found.push(entry.unwrap().file_name().to_string_lossy().into_owned());
            }
            found.sort();
            found
        };
        let lines = || std::fs::read_to_string(file.as_path()).ok();
        // Before the first entry: no entry and no file, and beside the
        // registry the directory alone.
        std::fs::create_dir(&held).unwrap();
        let first = TreeJob::register(&jobs, Path::new("/w/tree"));
        assert!(first.is_none(), "an entry without its line in the file");
        let within = names(&jobs);
        assert!(within.is_empty(), "in the registry: {within:?}");
        let beside = [String::from("jobs"), format!("jobs.{me}.new")];
        assert_eq!(names(t.path()), beside, "beside the registry");
        // With one entry: no second entry, and the file holds the line of
        // the first.
        std::fs::remove_dir(&held).unwrap();
        let of_tree = TreeJob::register(&jobs, Path::new("/w/tree")).unwrap();
        std::fs::create_dir(&held).unwrap();
        let second = TreeJob::register(&jobs, Path::new("/w/root"));
        assert!(second.is_none(), "an entry without its line in the file");
        assert_eq!(
            lines().as_deref(),
            Some("/w/tree\n"),
            "the file after an entry that was not made"
        );
        // With two entries of which the first ends: the file is as it was.
        std::fs::remove_dir(&held).unwrap();
        let of_root = TreeJob::register(&jobs, Path::new("/w/root")).unwrap();
        std::fs::create_dir(&held).unwrap();
        drop(of_tree);
        assert_eq!(
            lines().as_deref(),
            Some("/w/tree\n/w/root\n"),
            "the file after one of its two entries ended"
        );
        // The directory is gone: the next rewrite holds the entries that
        // run, and nothing of it stays beside the registry.
        std::fs::remove_dir(&held).unwrap();
        let of_other = TreeJob::register(&jobs, Path::new("/w/other")).unwrap();
        assert_eq!(
            lines().as_deref(),
            Some("/w/root\n/w/other\n"),
            "the file after the next entry"
        );
        assert_eq!(names(t.path()), ["jobs"], "beside the registry");
        drop(of_root);
        drop(of_other);
    }

    /// A live job that landed one directory's files at a path of a node
    /// keeps a job that would land another's there from claiming it, on
    /// that node only; the same files may land again; an entry of a pid
    /// that ended is removed; a dropped claim is gone.
    #[test]
    fn a_path_a_live_job_landed_takes_no_other_files() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("landing");
        let lands = |at: &str, from: &str| Lands {
            at: PathBuf::from(at),
            from: PathBuf::from(from),
        };
        // Another live job (pid 1 is alive on every host) landed a worktree
        // at /w/cir on node a; an ended one (pid beyond the kernel's
        // limit) landed something else at /w/lib.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("1"), "a\t/w/cir\t/w/wt/cir\n").unwrap();
        std::fs::write(dir.join("4194305"), "a\t/w/lib\t/w/wt/lib\n").unwrap();
        let e = Landing::claim(
            &dir,
            "a",
            &[lands("/w/app", "/w/app"), lands("/w/cir", "/w/cir")],
            &mut None,
        )
        .unwrap_err();
        assert_eq!(
            e.reason(),
            "root /w/cir on a holds the files of /w/wt/cir for the job of pid 1 on this machine"
        );
        assert_eq!((e.mine.as_path(), e.ahead), (Path::new("/w/cir"), false));
        assert!(!dir.join(std::process::id().to_string()).exists());
        assert!(
            Landing::claim(&dir, "b", &[lands("/w/cir", "/w/cir")], &mut None)
                .unwrap()
                .is_some(),
            "another node"
        );
        let held = Landing::claim(
            &dir,
            "a",
            &[lands("/w/cir", "/w/wt/cir"), lands("/w/lib", "/w/lib")],
            &mut None,
        )
        .unwrap()
        .expect("the same files, and a path whose job ended");
        assert!(
            !dir.join("4194305").exists(),
            "the ended job's entry stayed"
        );
        let mine = dir.join(std::process::id().to_string());
        assert_eq!(
            std::fs::read_to_string(&mine).unwrap(),
            "a\t/w/cir\t/w/wt/cir\na\t/w/lib\t/w/lib\n"
        );
        drop(held);
        assert!(!mine.exists());
    }

    /// A blocked job takes a place in the queue and keeps it when it asks
    /// again. A job queued ahead to land other files at a path holds back
    /// a job whose files the path holds now; once it landed, its entry
    /// holds the job back; once it ended, the job lands and leaves the
    /// queue.
    #[test]
    fn a_job_queued_ahead_for_a_path_goes_first() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("landing");
        std::fs::create_dir_all(&dir).unwrap();
        let read = |p: &Path| std::fs::read_to_string(p).unwrap();
        let place = dir.join(format!("wait-{}", std::process::id()));
        let mut other = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
        let c = other.id();
        // pid 1 holds /w/cir with its own files; the live job `c` is queued
        // with number 1 to land a worktree there.
        std::fs::write(dir.join("1"), "a\t/w/cir\t/w/cir\n").unwrap();
        std::fs::write(dir.join(format!("wait-{c}")), "1\na\t/w/cir\t/w/wt/cir\n").unwrap();
        std::fs::write(dir.join(".queued"), "1").unwrap();
        let plain = [Lands {
            at: PathBuf::from("/w/cir"),
            from: PathBuf::from("/w/cir"),
        }];
        let mut q = None;
        let e = Landing::claim(&dir, "a", &plain, &mut q).unwrap_err();
        assert_eq!(
            e.reason(),
            format!(
                "root /w/cir on a goes first to the job of pid {c} on this machine, queued to \
                 land the files of /w/wt/cir there"
            )
        );
        assert_eq!(read(&place), "2\na\t/w/cir\t/w/cir\n", "its place");
        assert!(Landing::claim(&dir, "a", &plain, &mut q).is_err());
        assert_eq!(read(&place), "2\na\t/w/cir\t/w/cir\n", "a new place");
        // `c` landed.
        std::fs::remove_file(dir.join(format!("wait-{c}"))).unwrap();
        std::fs::write(dir.join(c.to_string()), "a\t/w/cir\t/w/wt/cir\n").unwrap();
        let e = Landing::claim(&dir, "a", &plain, &mut q).unwrap_err();
        assert_eq!((e.pid, e.ahead), (c, false), "{}", e.reason());
        // `c` ended.
        drop(other.stdin.take());
        other.wait().unwrap();
        let held = Landing::claim(&dir, "a", &plain, &mut q)
            .unwrap()
            .expect("the path holds its files");
        assert!(q.is_none() && !place.exists(), "still queued");
        assert!(!dir.join(c.to_string()).exists(), "the ended job's entry");
        drop(held);
    }

    /// The first in the queue is not held back by a job queued behind it
    /// for other files; of two places with the same number the lower pid
    /// goes first.
    #[test]
    fn the_first_in_the_queue_is_not_held_back_by_the_jobs_behind_it() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("landing");
        std::fs::create_dir_all(&dir).unwrap();
        let plain = [Lands {
            at: PathBuf::from("/w/cir"),
            from: PathBuf::from("/w/cir"),
        }];
        std::fs::write(dir.join("1"), "a\t/w/cir\t/w/wt/cir\n").unwrap();
        let mut q = None;
        let e = Landing::claim(&dir, "a", &plain, &mut q).unwrap_err();
        assert_eq!((e.pid, e.ahead), (1, false));
        assert_eq!(q.as_ref().map(|q| q.number), Some(1));
        // pid 1 ended its job and queued for other files there, behind.
        std::fs::remove_file(dir.join("1")).unwrap();
        std::fs::write(dir.join("wait-1"), "2\na\t/w/cir\t/w/other\n").unwrap();
        let held = Landing::claim(&dir, "a", &plain, &mut q)
            .unwrap()
            .expect("held back by a job behind it");
        drop(held);
        // The same number as this job's, and a lower pid.
        std::fs::write(dir.join("wait-1"), "1\na\t/w/cir\t/w/other\n").unwrap();
        let mut q = Some(Queued {
            path: dir.join(format!("wait-{}", std::process::id())),
            number: 1,
        });
        let e = Landing::claim(&dir, "a", &plain, &mut q).unwrap_err();
        assert_eq!((e.pid, e.ahead), (1, true), "{}", e.reason());
    }

    #[test]
    fn an_upload_waits_for_one_of_its_slots() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        let soon = || Instant::now() + Duration::from_millis(300);
        let a = upload_slot(Some(d), 2, soon()).unwrap();
        let b = upload_slot(Some(d), 2, soon()).unwrap();
        let t0 = Instant::now();
        let third = upload_slot(Some(d), 2, soon());
        assert!(third.is_err(), "a third upload ran beside two");
        assert!(t0.elapsed() >= Duration::from_millis(300), "it waited");
        drop(a);
        assert!(upload_slot(Some(d), 2, soon()).is_ok());
        drop(b);
        // No slots: no wait.
        let _x = upload_slot(Some(d), 0, Instant::now()).unwrap();
        let _y = upload_slot(Some(d), 0, Instant::now()).unwrap();
        let _z = upload_slot(None, 3, Instant::now()).unwrap();
    }

    #[test]
    fn the_upload_cap_is_a_setting_with_a_default() {
        let b = Bounds::default();
        assert_eq!((b.bwlimit, b.upload_slots), (2000, 3));
        assert!(!b.send_ignored, "ignored files stay here unless asked");
        assert_eq!(upload_args(&b), ["--bwlimit=2000", "--compress"]);
        let off = Bounds { bwlimit: 0, ..b };
        assert_eq!(upload_args(&off), Vec::<String>::new());
        assert_eq!(count_of(None, 2000), 2000);
        assert_eq!(count_of(Some(" 500 "), 2000), 500);
        assert_eq!(count_of(Some("0"), 3), 0);
        assert_eq!(count_of(Some("lots"), 3), 3);
    }

    #[test]
    fn a_tree_of_a_same_path_job_gets_the_build_directory_list() {
        let t = tempfile::tempdir().unwrap();
        let top = t.path();
        write(&top.join("c/Cargo.toml"), "");
        let e = same_path::Extra {
            path: top.to_path_buf(),
            kind: same_path::Kind::Tree,
        };
        let ignored = Bounds {
            send_ignored: true,
            ..test_bounds()
        };
        let f = extra_filters(&e, &ignored).unwrap().0;
        assert!(f.contains(&"--exclude=/c/target".to_string()), "{f:?}");
        assert!(f.contains(&"--exclude=/target".to_string()), "{f:?}");
        assert!(!f.iter().any(|x| x.contains(".gitignore")), "{f:?}");
        let f = extra_filters(&e, &test_bounds()).unwrap().0;
        assert!(f.contains(&"--exclude=/c/target".to_string()), "{f:?}");
        assert!(f.contains(&GITIGNORE_FILTER.to_string()), "{f:?}");
        let g = same_path::Extra {
            path: top.to_path_buf(),
            kind: same_path::Kind::Git,
        };
        assert_eq!(
            extra_filters(&g, &test_bounds()).unwrap().0,
            ["--exclude=*.lock", "--exclude=/config"]
        );
    }

    #[test]
    fn a_process_that_ends_in_time_gives_its_status() {
        let mut c = Command::new("sh").args(["-c", "exit 3"]).spawn().unwrap();
        let t0 = Instant::now();
        let st = watch(
            &mut c,
            Some(Duration::from_secs(5)),
            t0 + Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(st.code(), Some(3));
    }

    /// Syncs `top` to the fake node at `root` with the sh script `script`
    /// standing in for rsync ([`RSYNC`]); what the sync gave, and the
    /// mirror's path.
    fn sync_through(root: &Path, top: &Path, script: &str) -> (Result<Synced>, PathBuf) {
        let path = root.join("rsync.sh");
        std::fs::write(&path, script).unwrap();
        RSYNC.with_borrow_mut(|v| *v = vec!["sh".into(), path.display().to_string()]);
        let (home, ssh) = fake_node(root);
        let id = mirror::digest16(&top.to_string_lossy());
        let r = Remote {
            host: "node",
            ssh: &ssh,
            ws_root: "ws",
            remote_slot: "false",
            same_path: false,
        };
        let got = sync(top, &id, &["/target"], &r, &test_bounds(), None);
        RSYNC.with_borrow_mut(Vec::clear);
        (got, home.join("ws").join(id))
    }

    /// A stand-in for rsync that counts its real passes (not the listing
    /// of the preflight) in `count` and ends the first `fails` of them with
    /// `code` after the real rsync ran.
    fn failing_rsync(count: &Path, fails: u32, code: i32) -> String {
        let count = count.display();
        format!(
            "case \" $* \" in *\" --list-only \"*) exec rsync \"$@\" ;; esac\n\
             n=$(cat '{count}' 2>/dev/null || echo 0); n=$((n + 1)); echo $n > '{count}'\n\
             rsync \"$@\" || exit $?\n\
             [ \"$n\" -gt {fails} ] || exit {code}\n"
        )
    }

    fn passes(count: &Path) -> u32 {
        std::fs::read_to_string(count)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    /// Another job of the tree deletes its temporary file while the sync
    /// runs: rsync ends with 24, in the listing and in the sync. The file
    /// is taken as gone, and everything else reaches the node.
    #[test]
    fn a_file_that_vanishes_during_the_sync_is_taken_as_gone() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let top = root.join("tree");
        write(&top.join("a"), "a\n");
        write(&top.join("sub/b"), "b\n");
        let victim = top.join("tmp/scratch");
        write(&victim, "temporary\n");
        let v = victim.display();
        let script = format!(
            "case \" $* \" in *\" --list-only \"*) ;; *) rm -f '{v}' ;; esac\n\
             rsync \"$@\" || exit $?\n\
             echo 'file has vanished: \"{v}\"' >&2\n\
             exit 24\n"
        );
        let (got, m) = sync_through(&root, &top, &script);
        if let Err(e) = got {
            panic!("a vanished file failed the sync: {e:#}");
        }
        assert_eq!(std::fs::read_to_string(m.join("a")).unwrap(), "a\n");
        assert_eq!(std::fs::read_to_string(m.join("sub/b")).unwrap(), "b\n");
        assert!(!m.join("tmp/scratch").exists(), "the vanished file is gone");
    }

    /// A file changed while rsync read it fails verification and rsync ends
    /// with 23: the sync runs again and succeeds.
    #[test]
    fn a_sync_whose_file_changed_while_rsync_read_it_runs_again() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let top = root.join("tree");
        write(&top.join("a"), "a\n");
        let count = root.join("count");
        let (got, m) = sync_through(&root, &top, &failing_rsync(&count, 1, 23));
        if let Err(e) = got {
            panic!("a changed file failed the sync: {e:#}");
        }
        assert_eq!(passes(&count), 2);
        assert!(m.join("a").is_file());
    }

    /// A partial transfer that does not go away, and any other exit code,
    /// still fail the sync: 23 after two runs more, another code at once.
    #[test]
    fn a_sync_that_keeps_failing_still_fails() {
        for (code, runs) in [(23, 3), (12, 1)] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path().canonicalize().unwrap();
            let top = root.join("tree");
            write(&top.join("a"), "a\n");
            let count = root.join("count");
            let (got, _) = sync_through(&root, &top, &failing_rsync(&count, 99, code));
            let Err(e) = got else {
                panic!("exit {code} passed as a sync");
            };
            assert!(format!("{e:#}").contains(&code.to_string()), "{e:#}");
            assert_eq!(passes(&count), runs, "runs of exit {code}");
        }
    }

    /// An rsync on this thread that runs the real one with `extra` first.
    fn rsync_adding(dir: &Path, extra: &str) {
        let script = dir.join("rsync-adding");
        std::fs::write(&script, format!("exec rsync {extra} \"$@\"\n")).unwrap();
        TEST_RSYNC.with(|r| *r.borrow_mut() = Some(script));
    }

    /// Issue #234: the link a root is named through goes as a link. An
    /// rsync that would send what it points to in its place (a wrapper
    /// adding `--copy-links` or `--copy-unsafe-links`) is refused before
    /// any byte is sent, as a tree's sync is (`preflight`); without one
    /// the node gets the link.
    #[test]
    fn a_link_is_never_sent_as_its_target() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let (_, ssh) = fake_node(&root);
        let secret = root.join("secret");
        std::fs::create_dir_all(secret.join("sub")).unwrap();
        std::fs::write(secret.join(".env"), "token\n").unwrap();
        let r = Remote {
            host: "node",
            ssh: &ssh,
            ws_root: "ws",
            remote_slot: "slot",
            same_path: true,
        };
        let at = root.join("node-side/w/core");
        let link = crate::roots::Link {
            path: at.clone(),
            target: secret.clone(),
        };
        for extra in ["--copy-unsafe-links", "--copy-links"] {
            rsync_adding(&root, extra);
            let got = make_link(&link, &r, &test_bounds());
            TEST_RSYNC.with(|r| *r.borrow_mut() = None);
            assert!(got.is_err(), "{extra}: sent");
            assert!(
                at.symlink_metadata().is_err(),
                "{extra}: something reached the node"
            );
        }
        make_link(&link, &r, &test_bounds()).unwrap();
        assert_eq!(std::fs::read_link(&at).unwrap(), secret);
    }
}

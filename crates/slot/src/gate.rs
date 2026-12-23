//! The gate: builds in a sandbox join the pool through FIFOs.
//!
//! A sandbox that refuses `socket(AF_UNIX)` and has no network cannot reach
//! the daemon, so its builds ran outside the pool. It can still open FIFOs
//! in a directory it shares with the host. `slot gate --dir <dir>` serves
//! such a directory on the host (`docs/design.md` § 19):
//!
//! - `<dir>/jobserver.fifo` is a hard link to the pool's FIFO, so cargo,
//!   rustc and make in the sandbox draw tokens from the same pool;
//! - `<dir>/requests.fifo` takes one line per job: the id of a request
//!   file `<dir>/<id>.json` the client wrote;
//! - for each request the gate connects to the daemon like any client,
//!   with `argv` = `slot hold <dir>/<id>.hold` and `hold_for` = the
//!   client's command, and copies the daemon's frames to `<dir>/<id>.reply`.
//!
//! The daemon queues the job, takes its slots and starts the hold process,
//! which writes the job's variables to `<dir>/<id>.env` and waits on the
//! hold FIFO. The client then runs its command in the sandbox with those
//! variables, the jobserver pointed at the linked FIFO. When the command
//! exits the client writes `exit <code>` to the hold FIFO and closes it;
//! the hold process exits with that code and the daemon frees the slots. If
//! the client dies, the hold FIFO loses its last writer and the hold
//! process exits too. Nothing of the client's command runs on the host.
//!
//! The hold process starts with variables of the daemon's choice
//! ([`process_env`]); the client's reach it as data on its standard input
//! ([`as_input`]). The gate and the hold process hold the directory open and
//! reach every file in it from there ([`Folder`]): a request, a reply and a
//! hold are of the kind the protocol names, and the file with the variables
//! is new.

use std::fs::{File, Metadata, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nix::errno::Errno;
use nix::fcntl::{AT_FDCWD, AtFlags, OFlag, openat, renameat};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::stat::{Mode, fstatat};
use nix::unistd::{UnlinkatFlags, linkat, mkfifoat, unlinkat};

use crate::proto::{Frame, Request};

/// The client's variable naming the gate directory.
pub const GATE_ENV: &str = "SLOT_GATE";
/// Request ids, one per line.
pub const REQUESTS: &str = "requests.fifo";
/// Hard link to the pool's jobserver FIFO.
pub const JOBSERVER: &str = "jobserver.fifo";
/// How long a client waits for the gate to take its request, and for the
/// hold process to write the job's variables.
const TAKE_WAIT: Duration = Duration::from_secs(10);
/// How often the gate checks the pool FIFO link and whether clients left.
const TICK: Duration = Duration::from_secs(1);
/// How often a client looks for the job's variables.
const ENV_POLL: Duration = Duration::from_millis(10);
/// Variables that carry `--jobserver-auth`.
const AUTH_VARS: &[&str] = &["MAKEFLAGS", "MFLAGS", "CARGO_MAKEFLAGS"];

/// The gate directory from `SLOT_GATE`, if set.
pub fn dir_from_env() -> Option<PathBuf> {
    std::env::var_os(GATE_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The largest request the gate reads: a process has at most 6 MiB of
/// arguments and variables, up to six times that as JSON.
const REQUEST_MAX: u64 = 64 << 20;
/// The daemon's own variables that the process of a gated job starts with:
/// what a program on the host needs to find its files and the user bus.
const HOST_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
];

/// Whether `id` is a request id the gate accepts: a file name of letters,
/// digits, `-`, `_` and `.`, not starting with `.`.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn mkfifo(path: &Path) -> Result<()> {
    nix::unistd::mkfifo(path, Mode::from_bits_truncate(0o600))
        .with_context(|| format!("mkfifo {}", path.display()))
}

fn is_fifo(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_fifo())
}

/// Which directory a path leads to: `<device>:<inode>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderId {
    dev: u64,
    ino: u64,
}

impl FolderId {
    fn of(m: &Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
        }
    }
}

impl std::fmt::Display for FolderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.dev, self.ino)
    }
}

impl std::str::FromStr for FolderId {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        s.split_once(':')
            .and_then(|(dev, ino)| {
                Some(Self {
                    dev: dev.parse().ok()?,
                    ino: ino.parse().ok()?,
                })
            })
            .ok_or_else(|| format!("{s}: not <device>:<inode>"))
    }
}

/// What a file of a gate directory has to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Plain,
    Fifo,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Plain => "plain file",
            Self::Fifo => "FIFO",
        }
    }
}

/// A gate directory, held open. Every file in it is reached from this
/// descriptor and by one name, so the gate and the hold process use files
/// of this directory and no other.
#[derive(Debug)]
pub struct Folder {
    dir: File,
    path: PathBuf,
    id: FolderId,
    uid: u32,
}

impl Folder {
    /// Opens the directory at `path`, which has to be this user's.
    pub fn open(path: &Path) -> Result<Self> {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY)
            .open(path)
            .with_context(|| format!("open {}", path.display()))?;
        let m = dir.metadata()?;
        let uid = nix::unistd::geteuid().as_raw();
        if m.uid() != uid {
            bail!("{} belongs to another user", path.display());
        }
        Ok(Self {
            dir,
            path: path.to_path_buf(),
            id: FolderId::of(&m),
            uid,
        })
    }

    /// Which directory this is.
    pub fn id(&self) -> FolderId {
        self.id
    }

    /// Whether the path still leads to this directory.
    pub fn is_current(&self) -> bool {
        std::fs::metadata(&self.path).is_ok_and(|m| FolderId::of(&m) == self.id)
    }

    /// Opens the file `name`: a `kind` of this user with this one name, not
    /// a link. Never waits for the other end of a FIFO.
    fn file(&self, name: &str, kind: Kind, access: OFlag) -> std::io::Result<File> {
        let other = || std::io::Error::other(format!("not a {} of this directory", kind.name()));
        let flags = access | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
        let f = match openat(&self.dir, name, flags, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(Errno::ELOOP) => return Err(other()),
            Err(e) => return Err(e.into()),
        };
        let m = f.metadata()?;
        let fits = match kind {
            Kind::Plain => m.is_file(),
            Kind::Fifo => m.file_type().is_fifo(),
        };
        if fits && m.uid() == self.uid && m.nlink() == 1 {
            Ok(f)
        } else {
            Err(other())
        }
    }

    /// Makes the file `name` with `bytes`; an entry of that name is an error.
    fn write_new(&self, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        let flags =
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let fd = openat(&self.dir, name, flags, Mode::from_bits_truncate(0o600))?;
        File::from(fd)
            .write_all(bytes)
            .inspect_err(|_| self.remove(name))
    }

    /// Removes the entry `name`, if there is one that is no directory.
    fn remove(&self, name: &str) {
        let _ = unlinkat(&self.dir, name, UnlinkatFlags::NoRemoveDir);
    }

    /// Points `jobserver.fifo` at the pool FIFO `pool`. Returns whether it
    /// changed the link.
    pub fn link_pool(&self, pool: &Path) -> Result<bool> {
        if let Ok(link) = fstatat(&self.dir, JOBSERVER, AtFlags::AT_SYMLINK_NOFOLLOW)
            && let Ok(p) = std::fs::metadata(pool)
            && (link.st_dev, link.st_ino) == (p.dev(), p.ino())
        {
            return Ok(false);
        }
        if !is_fifo(pool) {
            bail!("{} is not the pool's FIFO", pool.display());
        }
        let tmp = format!(".{JOBSERVER}.{}", std::process::id());
        self.remove(&tmp);
        linkat(AT_FDCWD, pool, &self.dir, tmp.as_str(), AtFlags::empty()).with_context(|| {
            format!(
                "link {tmp} in {} to {} (they must be on one filesystem)",
                self.path.display(),
                pool.display()
            )
        })?;
        renameat(&self.dir, tmp.as_str(), &self.dir, JOBSERVER)
            .with_context(|| format!("rename to {JOBSERVER} in {}", self.path.display()))?;
        Ok(true)
    }

    /// The request FIFO, open for reading and writing, so it never reads
    /// end-of-file. Makes a new one unless there is one the gate made.
    fn requests(&self) -> Result<File> {
        let open = || self.file(REQUESTS, Kind::Fifo, OFlag::O_RDWR);
        let f = open()
            .or_else(|_| {
                self.remove(REQUESTS);
                mkfifoat(&self.dir, REQUESTS, Mode::from_bits_truncate(0o600))?;
                open()
            })
            .with_context(|| format!("make {REQUESTS} in {}", self.path.display()))?;
        set_blocking(&f)?;
        Ok(f)
    }

    /// Reads the request file `name`.
    fn request(&self, name: &str) -> Result<Request> {
        let mut body = Vec::new();
        self.file(name, Kind::Plain, OFlag::O_RDONLY)
            .and_then(|f| f.take(REQUEST_MAX + 1).read_to_end(&mut body))
            .with_context(|| format!("read {name}"))?;
        if body.len() as u64 > REQUEST_MAX {
            bail!("{name} is larger than {REQUEST_MAX} bytes");
        }
        let request = serde_json::from_slice(&body).context("parse request")?;
        if !self.is_current() {
            bail!("the gate's directory was replaced");
        }
        Ok(request)
    }
}

/// Makes `dir`, links the pool FIFO into it and opens its request FIFO for
/// reading and writing.
pub fn prepare(dir: &Path, pool: &Path) -> Result<(Folder, File)> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    // The hold process runs in another working directory.
    let folder = Folder::open(&std::path::absolute(dir)?)?;
    folder
        .dir
        .set_permissions(std::fs::Permissions::from_mode(0o700))?;
    folder.link_pool(pool)?;
    let requests = folder.requests()?;
    Ok((folder, requests))
}

/// `slot gate`: serves every directory in `dirs` until killed. `exe` is
/// the `slot` binary the daemon starts as the hold process.
pub fn serve(dirs: &[PathBuf], socket: &Path, pool: &Path, exe: &Path) -> Result<()> {
    if dirs.is_empty() {
        bail!("no --dir to serve");
    }
    let mut folders = Vec::new();
    for dir in dirs {
        let (folder, file) = prepare(dir, pool)?;
        eprintln!(
            "slot gate: serving {} for the pool at {}",
            dir.display(),
            pool.display()
        );
        let folder = Arc::new(folder);
        folders.push((Arc::clone(&folder), true));
        let (socket, exe) = (socket.to_path_buf(), exe.to_path_buf());
        std::thread::spawn(move || listen(&folder, file, &socket, &exe));
    }
    // The daemon recreates the FIFO only at a full restart; follow it.
    loop {
        std::thread::sleep(TICK * 5);
        for (folder, served) in &mut folders {
            let dir = folder.path.display();
            if !folder.is_current() {
                if std::mem::take(served) {
                    eprintln!(
                        "slot gate: {dir}: the directory was replaced; the new one is served \
                         after a restart of the gate"
                    );
                }
                continue;
            }
            *served = true;
            match folder.link_pool(pool) {
                Ok(true) => eprintln!("slot gate: {dir} relinked to the pool"),
                Ok(false) => {}
                Err(e) => eprintln!("slot gate: {dir}: {e:#}"),
            }
        }
    }
}

fn listen(folder: &Arc<Folder>, file: File, socket: &Path, exe: &Path) {
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else { continue };
        let id = line.trim().to_string();
        let dir = folder.path.display();
        if !valid_id(&id) {
            eprintln!("slot gate: {dir}: ignored request {id:?}");
            continue;
        }
        let folder = Arc::clone(folder);
        let (socket, exe) = (socket.to_path_buf(), exe.to_path_buf());
        std::thread::spawn(move || {
            if let Err(e) = relay(&folder, &id, &socket, &exe) {
                eprintln!("slot gate: {}: {id}: {e:#}", folder.path.display());
            }
        });
    }
}

/// The request the gate sends the daemon for a client's request in the
/// directory `dir`, which is `folder`. The client's variables go along as
/// data: the daemon hands them to the hold process on its standard input.
pub fn daemon_request(
    dir: &Path,
    folder: FolderId,
    id: &str,
    client: Request,
    exe: &Path,
) -> Request {
    let hold = dir.join(format!("{id}.hold"));
    let cwd = if Path::new(&client.cwd).is_absolute() && Path::new(&client.cwd).is_dir() {
        client.cwd
    } else {
        dir.to_string_lossy().into_owned()
    };
    Request {
        argv: vec![
            exe.to_string_lossy().into_owned(),
            "hold".into(),
            "--folder".into(),
            folder.to_string(),
            hold.to_string_lossy().into_owned(),
        ],
        hold_for: Some(client.argv),
        cwd,
        env: client.env,
        workspace: None,
        session: client.session,
        repo: client.repo,
        checkout: client.checkout,
        client: client.client,
        cancel: None,
        tokens: client.tokens,
        priority: client.priority,
        timeout_s: client.timeout_s,
        // The command runs in the sandbox with the sandbox's limits; the hold
        // process the daemon starts needs none.
        nofile: None,
        fetch_once: false,
        local_reason: client.local_reason,
        // A gated job runs on this machine, never synced.
        sync_ms: None,
        sync_bytes: None,
        extra_trees: Vec::new(),
        root_from: Vec::new(),
        root_paths: Vec::new(),
        roots: Vec::new(),
        amend: None,
        // The sandboxed client runs the command and waits for it: a hold
        // without a client would keep its slots for nothing.
        warm: false,
        // The sandboxed command holds the devices it needs on this host.
        needs: client.needs,
        track: None,
        place: None,
        look: None,
    }
}

/// The variables the process of a gated job starts with.
pub fn process_env() -> Vec<String> {
    HOST_VARS
        .iter()
        .filter_map(|k| Some(format!("{k}={}", std::env::var(k).ok()?)))
        .collect()
}

/// `env` as the standard input of the hold process ([`hold`]).
pub fn as_input(env: &[String]) -> Result<File> {
    let mut f = File::from(rustix::fs::memfd_create(
        "slot-gate-variables",
        rustix::fs::MemfdFlags::CLOEXEC,
    )?);
    f.write_all(&serde_json::to_vec(env)?)?;
    f.rewind()?;
    Ok(f)
}

/// Whether the reader of a FIFO we write to has gone.
fn reader_gone(f: &File) -> bool {
    let mut fds = [PollFd::new(f.as_fd(), PollFlags::empty())];
    matches!(poll(&mut fds, PollTimeout::ZERO), Ok(n) if n > 0)
        && fds[0]
            .revents()
            .is_some_and(|r| r.intersects(PollFlags::POLLERR | PollFlags::POLLHUP))
}

fn relay(folder: &Folder, id: &str, socket: &Path, exe: &Path) -> Result<()> {
    let json = format!("{id}.json");
    let client = folder.request(&json);
    folder.remove(&json);
    let reply = format!("{id}.reply");
    let mut reply = match folder.file(&reply, Kind::Fifo, OFlag::O_WRONLY) {
        Ok(f) => f,
        // ENXIO: no reader, the client is gone.
        Err(e) if e.raw_os_error() == Some(nix::libc::ENXIO) => return Ok(()),
        Err(e) => {
            client?;
            return Err(e).with_context(|| format!("open {reply}"));
        }
    };
    set_blocking(&reply)?;
    let client = match client {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("slot: the gate refused the request: {e:#}; not run");
            send(&mut reply, &Frame::Info { msg })?;
            let code = crate::client::NOT_RUN;
            send(&mut reply, &Frame::Exit { code })?;
            return Err(e);
        }
    };
    if client.argv.is_empty() {
        send(
            &mut reply,
            &Frame::Info {
                msg: "slot: empty command".into(),
            },
        )?;
        return send(&mut reply, &Frame::Exit { code: 2 });
    }
    let req = daemon_request(&folder.path, folder.id, id, client, exe);
    let conn = match UnixStream::connect(socket) {
        Ok(c) => c,
        Err(e) => {
            // Closing without a start frame: the client runs the command
            // in its sandbox, outside the pool, and says so.
            return send(
                &mut reply,
                &Frame::Info {
                    msg: format!("slot: daemon unreachable from the gate ({e})"),
                },
            );
        }
    };
    let mut line = serde_json::to_vec(&req)?;
    line.push(b'\n');
    (&conn).write_all(&line)?;
    conn.set_read_timeout(Some(TICK))?;
    let mut rd = BufReader::new(conn.try_clone()?);
    let mut buf = String::new();
    loop {
        match rd.read_line(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(_) => {
                if !buf.ends_with('\n') {
                    continue;
                }
                let exit = matches!(serde_json::from_str::<Frame>(&buf), Ok(Frame::Exit { .. }));
                if reply.write_all(buf.as_bytes()).is_err() {
                    // The client left: closing the connection cancels the job.
                    let _ = conn.shutdown(std::net::Shutdown::Both);
                    return Ok(());
                }
                buf.clear();
                if exit {
                    return Ok(());
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if reader_gone(&reply) {
                    let _ = conn.shutdown(std::net::Shutdown::Both);
                    for ext in ["reply", "hold", "env"] {
                        folder.remove(&format!("{id}.{ext}"));
                    }
                    return Ok(());
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn set_blocking(f: &File) -> Result<()> {
    use nix::fcntl::{FcntlArg, fcntl};
    let flags = OFlag::from_bits_truncate(fcntl(f, FcntlArg::F_GETFL)?);
    fcntl(f, FcntlArg::F_SETFL(flags - OFlag::O_NONBLOCK))?;
    Ok(())
}

fn send(w: &mut File, f: &Frame) -> Result<()> {
    let mut b = serde_json::to_vec(f)?;
    b.push(b'\n');
    w.write_all(&b)?;
    Ok(())
}

/// `slot hold [--folder <id>] <fifo>`: the process the daemon runs for a
/// gated job. Copies the job's variables (the client's, the jobserver,
/// `SLOT_JOB`, toolchain settings) from its standard input to a new file
/// `<id>.env` beside the FIFO, then waits for the client to close the FIFO
/// and exits with the code it wrote there (130 when it wrote none). Exits
/// with 2 when the directory is not `folder`, the one the gate serves, or
/// a file in it is not what the client or this process made.
pub fn hold(fifo: &Path, folder: Option<FolderId>) -> i32 {
    hold_inner(fifo, folder).unwrap_or_else(|e| {
        eprintln!("slot hold: {e:#}");
        2
    })
}

fn hold_inner(fifo: &Path, served: Option<FolderId>) -> Result<i32> {
    let name = fifo.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let Some(id) = name.strip_suffix(".hold").filter(|s| valid_id(s)) else {
        bail!("{} is not a gate hold FIFO", fifo.display());
    };
    let dir = fifo
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let folder = Folder::open(dir)?;
    // Without a named directory it is the one of the FIFO.
    if served.is_some_and(|s| s != folder.id) {
        bail!("{}: the gate's directory was replaced", dir.display());
    }
    // Opened before the variables are published: a client that already
    // left leaves no writer, and the read below ends at once.
    let file = folder
        .file(name, Kind::Fifo, OFlag::O_RDONLY)
        .with_context(|| format!("open {}", fifo.display()))?;
    let out = format!("{id}.env");
    folder
        .write_new(&out, &job_env()?)
        .with_context(|| format!("write {}", dir.join(&out).display()))?;
    set_blocking(&file)?;
    let mut text = String::new();
    let _ = BufReader::new(file).read_to_string(&mut text);
    Ok(exit_code(&text).unwrap_or_else(|| {
        eprintln!("slot hold: the client left without an exit code");
        130
    }))
}

/// The job's variables as JSON, from this process's standard input; with
/// none there, this process's own.
fn job_env() -> Result<Vec<u8>> {
    let mut b = Vec::new();
    std::io::stdin()
        .read_to_end(&mut b)
        .context("read the job's variables")?;
    if b.is_empty() {
        let env: Vec<String> = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
        b = serde_json::to_vec(&env)?;
    }
    Ok(b)
}

/// The code of the last `exit <code>` line in `text`.
pub fn exit_code(text: &str) -> Option<i32> {
    text.lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix("exit ")?.trim().parse().ok())
}

/// `env` with every `--jobserver-auth` pointed at `fifo`.
pub fn rewrite_auth(env: Vec<String>, fifo: &Path) -> Vec<String> {
    let auth = format!("--jobserver-auth=fifo:{}", fifo.display());
    env.into_iter()
        .map(|e| {
            let Some((k, v)) = e.split_once('=') else {
                return e;
            };
            if !AUTH_VARS.contains(&k) {
                return e;
            }
            let v: Vec<String> = v
                .split(' ')
                .map(|w| {
                    if w.starts_with("--jobserver-auth=") || w.starts_with("--jobserver-fds=") {
                        auth.clone()
                    } else {
                        w.to_string()
                    }
                })
                .collect();
            format!("{k}={}", v.join(" "))
        })
        .collect()
}

/// Files of one client request; removed when the client ends.
struct Files {
    paths: Vec<PathBuf>,
}

impl Drop for Files {
    fn drop(&mut self) {
        for p in &self.paths {
            let _ = std::fs::remove_file(p);
        }
    }
}

enum Event {
    Frame(Frame),
    Closed,
}

/// Runs `req` (argv, cwd, env filled in) through the gate at `dir`: queued
/// in the pool, then run here. Falls back to running here outside the pool,
/// with one stderr line, when the gate does not serve `dir`.
pub fn submit(dir: &Path, req: &Request) -> i32 {
    match submit_inner(dir, req) {
        Ok(code) => code,
        Err(Fallback(why)) => {
            eprintln!("slot: {why}; ran outside the pool");
            crate::client::run_local(&req.argv)
        }
    }
}

struct Fallback(String);

impl<E: std::fmt::Display> From<E> for Fallback {
    fn from(e: E) -> Self {
        Self(e.to_string())
    }
}

/// What a client says once when its gate ends before its job.
fn gone_note(job: i64) -> String {
    format!("slot: job {job}: the gate went away; the build goes on outside the pool")
}

fn request_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("c{}-{nanos}", std::process::id())
}

#[allow(clippy::too_many_lines)]
fn submit_inner(dir: &Path, req: &Request) -> std::result::Result<i32, Fallback> {
    let id = request_id();
    let reply_path = dir.join(format!("{id}.reply"));
    let hold_path = dir.join(format!("{id}.hold"));
    let json = dir.join(format!("{id}.json"));
    let env_path = dir.join(format!("{id}.env"));
    let _files = Files {
        paths: vec![
            reply_path.clone(),
            hold_path.clone(),
            json.clone(),
            env_path.clone(),
        ],
    };
    mkfifo(&reply_path).map_err(|e| Fallback(format!("gate {}: {e:#}", dir.display())))?;
    mkfifo(&hold_path).map_err(|e| Fallback(format!("gate {}: {e:#}", dir.display())))?;
    // Read-write: this process is the hold FIFO's writer from now on, so
    // the hold process sees end-of-file exactly when this process ends.
    let mut hold = OpenOptions::new().read(true).write(true).open(&hold_path)?;
    let reply = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(&reply_path)?;
    let body = serde_json::to_vec(req)?;
    let tmp = dir.join(format!(".{id}.json"));
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, &json)?;
    let mut requests = match OpenOptions::new()
        .write(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(dir.join(REQUESTS))
    {
        Ok(f) => f,
        Err(e) if e.raw_os_error() == Some(nix::libc::ENXIO) => {
            return Err(Fallback(format!("gate {} not served", dir.display())));
        }
        Err(e) => return Err(Fallback(format!("gate {}: {e}", dir.display()))),
    };
    requests.write_all(format!("{id}\n").as_bytes())?;
    drop(requests);

    // Frames arrive on a thread; the main thread waits for them and for
    // the command.
    let (tx, rx) = mpsc::channel::<Event>();
    std::thread::spawn(move || {
        let mut r = reply;
        let mut pending = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let hup = {
                let mut fds = [PollFd::new(r.as_fd(), PollFlags::POLLIN)];
                if poll(&mut fds, PollTimeout::NONE).is_err() {
                    continue;
                }
                fds[0]
                    .revents()
                    .is_some_and(|f| f.contains(PollFlags::POLLHUP))
            };
            match r.read(&mut buf) {
                Ok(0) => {
                    // No writer yet reads as end-of-file too; poll above
                    // reports a hang-up only after a first writer came.
                    if hup {
                        let _ = tx.send(Event::Closed);
                        return;
                    }
                }
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    while let Some(i) = pending.iter().position(|&b| b == b'\n') {
                        let line: Vec<u8> = pending.drain(..=i).collect();
                        if let Ok(f) = serde_json::from_slice::<Frame>(&line)
                            && tx.send(Event::Frame(f)).is_err()
                        {
                            return;
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => {
                    let _ = tx.send(Event::Closed);
                    return;
                }
            }
        }
    });

    let sent = Instant::now();
    let job = loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(Event::Frame(Frame::Start { id, .. })) => break id,
            Ok(Event::Frame(Frame::Info { msg })) => eprintln!("{msg}"),
            Ok(Event::Frame(Frame::Exit { code })) => return Ok(code),
            Ok(Event::Frame(Frame::Out { b })) => print!("{b}"),
            Ok(Event::Frame(Frame::Err { b })) => eprint!("{b}"),
            Ok(Event::Frame(Frame::Fallback { msg } | Frame::Withdrawn { msg })) => {
                return Err(Fallback(msg));
            }
            Ok(Event::Frame(Frame::Placed(_) | Frame::Used { .. })) => {}
            Ok(Event::Closed) => {
                return Err(Fallback(format!(
                    "gate {} closed before the job started",
                    dir.display()
                )));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if json.exists() && sent.elapsed() > TAKE_WAIT {
                    return Err(Fallback(format!(
                        "gate {} did not take the request in {}s",
                        dir.display(),
                        TAKE_WAIT.as_secs()
                    )));
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(Fallback("gate reply lost".into()));
            }
        }
    };

    // The hold process writes the job's variables as it starts, or ends
    // without them when it refuses the directory or a file in it.
    let mut gate_gone = false;
    let deadline = Instant::now() + TAKE_WAIT;
    let env: Vec<String> = loop {
        if let Ok(b) = std::fs::read(&env_path)
            && let Ok(v) = serde_json::from_slice(&b)
        {
            break v;
        }
        if Instant::now() > deadline {
            let _ = hold.write_all(b"exit 125\n");
            eprintln!("slot: job {job}: the hold process wrote no environment; not run");
            return Ok(crate::client::NOT_RUN);
        }
        match rx.recv_timeout(ENV_POLL) {
            Ok(Event::Frame(Frame::Exit { code })) => {
                return Ok(match code {
                    // Cancelled, or ended at its run-time limit.
                    130 => {
                        eprintln!("slot: job {job} cancelled");
                        code
                    }
                    crate::run_limit::EXIT => code,
                    _ => {
                        eprintln!("slot: job {job} ended before its command started; not run");
                        crate::client::NOT_RUN
                    }
                });
            }
            Ok(Event::Frame(Frame::Info { msg })) => eprintln!("{msg}"),
            Ok(Event::Frame(Frame::Out { b })) => print!("{b}"),
            Ok(Event::Frame(Frame::Err { b })) => eprint!("{b}"),
            Ok(Event::Closed) => {
                gate_gone = true;
                eprintln!("{}", gone_note(job));
            }
            Ok(Event::Frame(_)) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => std::thread::sleep(ENV_POLL),
        }
    };
    let env = rewrite_auth(env, &dir.join(JOBSERVER));
    let mut cmd = Command::new(&req.argv[0]);
    cmd.args(&req.argv[1..])
        .env_clear()
        .envs(env.iter().filter_map(|e| e.split_once('=')));
    if !req.cwd.is_empty() {
        cmd.current_dir(&req.cwd);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("slot: {}: {e}", req.argv[0]);
            let _ = hold.write_all(b"exit 127\n");
            return Ok(127);
        }
    };
    let mut cancelled_at: Option<Instant> = None;
    // What this client exits with when the daemon ends the job: 130 for a
    // cancel, 124 for a job ended at its run-time limit.
    let mut stopped_code = 130;
    let code = loop {
        if let Ok(Some(st)) = child.try_wait() {
            break st.code().unwrap_or_else(|| 128 + st.signal().unwrap_or(0));
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Event::Frame(Frame::Exit { code })) if cancelled_at.is_none() => {
                if code == crate::run_limit::EXIT {
                    // The daemon's `info` frame said why.
                    stopped_code = code;
                } else {
                    eprintln!("slot: job {job} cancelled");
                }
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(child.id() as i32),
                    nix::sys::signal::Signal::SIGTERM,
                );
                cancelled_at = Some(Instant::now());
            }
            Ok(Event::Frame(Frame::Info { msg })) => eprintln!("{msg}"),
            Ok(Event::Closed) if !gate_gone => {
                gate_gone = true;
                eprintln!("{}", gone_note(job));
            }
            _ => {}
        }
        if cancelled_at.is_some_and(|t| t.elapsed() > Duration::from_secs(5)) {
            let _ = child.kill();
        }
    };
    if cancelled_at.is_some() {
        return Ok(stopped_code);
    }
    let _ = hold.write_all(format!("exit {code}\n").as_bytes());
    drop(hold);
    // Wait for the daemon's exit frame so the job is booked before we go.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !gate_gone && Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Event::Frame(Frame::Exit { .. }) | Event::Closed)
            | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(Event::Frame(Frame::Info { msg })) => eprintln!("{msg}"),
            _ => {}
        }
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_plain_file_names() {
        assert!(valid_id("c12-1700000000"));
        assert!(!valid_id(""));
        assert!(!valid_id("../x"));
        assert!(!valid_id(".hidden"));
        assert!(!valid_id("a/b"));
        assert!(!valid_id(&"x".repeat(129)));
    }

    #[test]
    fn the_jobserver_is_pointed_at_the_gate_link() {
        let env = vec![
            "CARGO_MAKEFLAGS=-j --jobserver-auth=fifo:/host/state/jobserver.fifo".to_string(),
            "MAKEFLAGS=-j --jobserver-auth=fifo:/host/state/jobserver.fifo".to_string(),
            "OTHER=--jobserver-auth=fifo:/x".to_string(),
            "SLOT_JOB=7".to_string(),
        ];
        let out = rewrite_auth(env, Path::new("/box/gate/jobserver.fifo"));
        assert_eq!(
            out,
            vec![
                "CARGO_MAKEFLAGS=-j --jobserver-auth=fifo:/box/gate/jobserver.fifo",
                "MAKEFLAGS=-j --jobserver-auth=fifo:/box/gate/jobserver.fifo",
                "OTHER=--jobserver-auth=fifo:/x",
                "SLOT_JOB=7",
            ]
        );
    }

    #[test]
    fn the_last_exit_line_wins() {
        assert_eq!(exit_code("exit 3\nexit 0\n"), Some(0));
        assert_eq!(exit_code("exit 101\n"), Some(101));
        assert_eq!(exit_code(""), None);
        assert_eq!(exit_code("garbage\n"), None);
    }

    #[test]
    fn the_daemon_starts_only_the_hold_process() {
        let client = Request {
            argv: vec!["cargo".into(), "build".into()],
            cwd: "/does/not/exist/on/the/host".into(),
            env: vec!["A=1".into()],
            tokens: Some(3),
            timeout_s: Some(1800),
            nofile: Some(crate::proto::FileLimit {
                soft: 4096,
                hard: 8192,
            }),
            checkout: Some(crate::types::Checkout::Worktree {
                name: "feature".into(),
            }),
            ..Request::default()
        };
        let folder = "1:2".parse().unwrap();
        let slot = Path::new("/bin/slot");
        let r = daemon_request(Path::new("/g"), folder, "c1-2", client, slot);
        assert_eq!(
            r.argv,
            vec!["/bin/slot", "hold", "--folder", "1:2", "/g/c1-2.hold"]
        );
        assert_eq!(r.hold_for, Some(vec!["cargo".into(), "build".into()]));
        assert_eq!(r.cwd, "/g");
        assert_eq!(r.tokens, Some(3));
        assert_eq!(r.timeout_s, Some(1800));
        assert_eq!(
            r.checkout,
            Some(crate::types::Checkout::Worktree {
                name: "feature".into()
            })
        );
        assert_eq!(r.env, vec!["A=1".to_string()]);
        assert_eq!(
            r.nofile, None,
            "the hold process runs with the daemon's limit"
        );
    }

    fn same_file(a: &Path, b: &Path) -> bool {
        let id = |p: &Path| FolderId::of(&std::fs::symlink_metadata(p).unwrap());
        id(a) == id(b)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn the_pool_fifo_is_linked_and_relinked() {
        let t = tempfile::tempdir().unwrap();
        let pool = t.path().join("pool.fifo");
        mkfifo(&pool).unwrap();
        let dir = t.path().join("gate");
        let (folder, _f) = prepare(&dir, &pool).unwrap();
        assert!(same_file(&dir.join(JOBSERVER), &pool));
        assert!(is_fifo(&dir.join(REQUESTS)));
        assert!(!folder.link_pool(&pool).unwrap());
        std::fs::remove_file(&pool).unwrap();
        mkfifo(&pool).unwrap();
        assert!(folder.link_pool(&pool).unwrap());
        assert!(same_file(&dir.join(JOBSERVER), &pool));
        assert_eq!(names(&dir), [JOBSERVER, REQUESTS]);
    }

    /// A gate that starts again keeps the FIFO it made, and makes one when it
    /// finds none of its own.
    #[test]
    fn the_request_fifo_is_the_one_the_gate_made() {
        let t = tempfile::tempdir().unwrap();
        let pool = t.path().join("pool.fifo");
        mkfifo(&pool).unwrap();
        let dir = t.path().join("gate");
        let requests = dir.join(REQUESTS);
        drop(prepare(&dir, &pool).unwrap());
        let made = std::fs::metadata(&requests).unwrap().ino();
        drop(prepare(&dir, &pool).unwrap());
        assert_eq!(std::fs::metadata(&requests).unwrap().ino(), made);

        let other = t.path().join("other");
        mkfifo(&other).unwrap();
        for link in [true, false] {
            std::fs::remove_file(&requests).unwrap();
            if link {
                std::os::unix::fs::symlink(&other, &requests).unwrap();
            } else {
                std::fs::hard_link(&other, &requests).unwrap();
            }
            drop(prepare(&dir, &pool).unwrap());
            assert!(is_fifo(&requests));
            assert!(!same_file(&requests, &other), "link: {link}");
        }
    }

    /// The gate works in the directory it opened, wherever that is moved.
    #[test]
    fn the_gate_works_in_the_directory_it_opened() {
        let t = tempfile::tempdir().unwrap();
        let pool = t.path().join("pool.fifo");
        mkfifo(&pool).unwrap();
        let dir = t.path().join("gate");
        let (folder, _f) = prepare(&dir, &pool).unwrap();
        assert!(folder.is_current());
        let before = t.path().join("before");
        std::fs::rename(&dir, &before).unwrap();
        std::fs::create_dir(&dir).unwrap();
        assert!(!folder.is_current());
        std::fs::remove_file(before.join(JOBSERVER)).unwrap();
        assert!(folder.link_pool(&pool).unwrap());
        folder.write_new("c1.env", b"[]").unwrap();
        assert_eq!(names(&dir), Vec::<String>::new());
        assert_eq!(names(&before), ["c1.env", JOBSERVER, REQUESTS]);
        // Read back, the id a hold process compares.
        let id: FolderId = folder.id().to_string().parse().unwrap();
        assert_eq!(id, folder.id());
        assert_ne!(id, Folder::open(&dir).unwrap().id());
        assert!("12".parse::<FolderId>().is_err());
    }

    /// The process of a gated job gets the host's own variables only.
    #[test]
    fn the_process_of_a_gated_job_starts_with_the_hosts_variables() {
        let env = process_env();
        let path = format!("PATH={}", std::env::var("PATH").unwrap());
        assert!(env.contains(&path), "{env:?}");
        for e in &env {
            let name = e.split_once('=').unwrap().0;
            assert!(HOST_VARS.contains(&name), "{name}");
        }
    }
}

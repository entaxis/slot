//! Jobs in a sandbox (`slot serve --sandbox`).
//!
//! Every job runs under bubblewrap (`bwrap`): the whole filesystem is bound
//! read-only, in a pid and IPC namespace of its own, and only what the job
//! builds is writable: its checkout, its target directory, a private `/tmp`
//! and the download caches a build fills. Other synced workspaces, other
//! jobs' target directories, the user's runtime directory (the user bus) and
//! the daemon's socket are hidden. The network is shared: the compile cache
//! server answers on TCP and cargo may fetch.
//!
//! A job cannot delete, replace or install a program another build needs
//! (`~/.cargo/bin`, `~/.rustup`, `/usr`), nor change another build's tree.
//! `docs/design.md` § 27 names each writable path and its reason.
//!
//! The daemon holds the first process of each sandbox by a handle of the
//! process, from before the job's command starts ([`Start`], [`First`]):
//! with that process ends every process of the sandbox's pid namespace.

use std::fs::{self, File};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use rustix::process::{PidfdFlags, pidfd_open, pidfd_send_signal};

use crate::procstat;
use crate::toolchain;

/// Set in a sandboxed job's environment, so a build can tell.
pub const ENV: &str = "SLOT_SANDBOX";

const TREE_WHY: &str =
    "the job's checkout: a build writes generated files and Cargo.lock in its tree";

/// One path a sandboxed job may write, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Writable {
    /// The path, the same inside the sandbox as outside.
    pub path: PathBuf,
    /// Why the job may write it.
    pub why: &'static str,
    /// Whether the daemon creates it before the job starts. A path not
    /// created is bound only when it exists.
    pub create: Create,
}

/// What the daemon creates for a writable path that does not exist yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Create {
    /// Nothing: bound only when it exists.
    No,
    /// A directory.
    Dir,
    /// An empty file (cargo's lock files).
    File,
}

/// What the daemon knows about a job as it starts it.
#[derive(Debug, Clone)]
pub struct Job<'a> {
    /// The job's working directory.
    pub cwd: &'a Path,
    /// The tree the daemon names for the job: the root of its synced
    /// workspace (`<ws-root>/<id>`), or the copy of the commit for the
    /// check of an order. `None` for any other local job: its tree is the
    /// checkout that holds its working directory.
    pub workspace: Option<&'a Path>,
    /// The job's Cargo target directory, when the daemon knows it.
    pub target_dir: Option<PathBuf>,
    /// The job's environment as it starts.
    pub env: &'a [String],
    /// Where synced workspaces live: hidden but for the job's own.
    pub ws_root: &'a Path,
    /// Target directories of synced workspaces live under its `target/`:
    /// hidden but for the job's own.
    pub cache_root: &'a Path,
    /// The daemon's socket: hidden.
    pub socket: &'a Path,
    /// The pool's jobserver FIFO: bound again after the hidden paths, in
    /// case one of them holds it.
    pub fifo: &'a Path,
}

/// The sandbox every job of a daemon started with `--sandbox` runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sandbox {
    bwrap: PathBuf,
    extra: Vec<PathBuf>,
    fixed: bool,
}

/// Where `--sandbox-fixed-paths` mounts a job's checkout.
pub const FIXED_SRC: &str = "/work/src";
/// Where `--sandbox-fixed-paths` mounts a job's target directory.
pub const FIXED_TARGET: &str = "/work/target";

impl Sandbox {
    /// The sandbox with `bwrap` from `PATH`, after a probe that it can
    /// create the namespaces a job needs. `extra` are more writable paths
    /// (`--sandbox-write`). With `fixed` (`--sandbox-fixed-paths`) a job sees
    /// its checkout at [`FIXED_SRC`] and its target directory at
    /// [`FIXED_TARGET`], whatever their paths on the host. An error says why no job could run sandboxed:
    /// the daemon then refuses to start, it never runs a job without it.
    pub fn find(extra: Vec<PathBuf>, fixed: bool) -> Result<Self> {
        let path = std::env::var("PATH").unwrap_or_default();
        let bwrap = std::env::split_paths(&path)
            .chain([PathBuf::from("/usr/bin")])
            .map(|d| d.join("bwrap"))
            .find(|p| p.is_file())
            .context(
                "--sandbox needs bubblewrap, and `bwrap` is not on PATH: install it \
                 (`dnf install bubblewrap`, `apt install bubblewrap`, `pacman -S bubblewrap`) \
                 or start without --sandbox",
            )?;
        let s = Self {
            bwrap,
            extra,
            fixed,
        };
        s.probe()?;
        // The first process of each sandbox is held by a handle of the
        // process: a system that gives none runs no job in a sandbox.
        pidfd(std::process::id() as i32).context(
            "--sandbox needs a handle of a process for each job, and this system gives none \
             (`pidfd_open`, Linux 5.3)",
        )?;
        Ok(s)
    }

    /// Runs `true` in the namespaces and mounts every job gets.
    fn probe(&self) -> Result<()> {
        let out = Command::new(&self.bwrap)
            .args(self.root())
            .args(NAMESPACES)
            .args(["--tmpfs", "/tmp", "--", "true"])
            .output()
            .with_context(|| format!("--sandbox: run {}", self.bwrap.display()))?;
        if !out.status.success() {
            bail!(
                "--sandbox: {} cannot create a sandbox here ({}): {}; unprivileged user \
                 namespaces may be off (`sysctl user.max_user_namespaces`)",
                self.bwrap.display(),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// Whether a job sees its checkout and target directory at
    /// [`FIXED_SRC`] and [`FIXED_TARGET`].
    pub fn fixed(&self) -> bool {
        self.fixed
    }

    /// The program the daemon starts in place of the job's own.
    pub fn bwrap(&self) -> &Path {
        &self.bwrap
    }

    /// The paths `job` may write, in the order they are bound.
    pub fn writable(&self, job: &Job<'_>) -> Vec<Writable> {
        let home = toolchain::get(job.env, "HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from);
        // The home directories, the job's and the daemon's: never writable,
        // nor a directory that holds one, so a job run from there does not
        // get the toolchains back.
        let homes: Vec<PathBuf> = home
            .iter()
            .cloned()
            .chain(std::env::var_os("HOME").map(PathBuf::from))
            .filter(|h| h.is_absolute())
            .collect();
        let mut w = Vec::new();
        let tree = job
            .workspace
            .map_or_else(|| checkout(job.cwd, &homes), Path::to_path_buf);
        w.push(Writable {
            path: tree,
            why: TREE_WHY,
            create: Create::No,
        });
        if let Some(t) = &job.target_dir {
            w.push(Writable {
                path: t.clone(),
                why: "the job's target directory: what cargo builds",
                create: Create::Dir,
            });
        }
        let cargo_home = toolchain::get(job.env, "CARGO_HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".cargo")));
        if let Some(ch) = cargo_home {
            let exists = ch.is_dir();
            let create = |c| if exists { c } else { Create::No };
            for (name, kind) in [("registry", Create::Dir), ("git", Create::Dir)] {
                w.push(Writable {
                    path: ch.join(name),
                    why: "cargo's download cache of crates and git dependencies",
                    create: create(kind),
                });
            }
            for name in [".package-cache", ".package-cache-mutate"] {
                w.push(Writable {
                    path: ch.join(name),
                    why: "cargo's lock on its download cache, shared with every other cargo",
                    create: create(Create::File),
                });
            }
        }
        // Named in the environment (the daemon names it for a synced
        // workspace), it is created; Go's default only when it exists.
        let gocache = toolchain::get(job.env, "GOCACHE")
            .filter(|v| !v.is_empty() && *v != "off")
            .map(|v| (PathBuf::from(v), Create::Dir))
            .or_else(|| {
                xdg_cache(job.env, home.as_deref()).map(|c| (c.join("go-build"), Create::No))
            });
        if let Some((path, create)) = gocache {
            w.push(Writable {
                path,
                why: "Go's build cache, content-addressed",
                create,
            });
        }
        if let Some(modcache) = go_mod_cache(job.env, home.as_deref()) {
            w.push(Writable {
                path: modcache,
                why: "Go's module download cache",
                create: Create::No,
            });
        }
        for p in &self.extra {
            w.push(Writable {
                path: p.clone(),
                why: "named with --sandbox-write",
                create: Create::No,
            });
        }
        w.retain(|x| {
            x.path.is_absolute()
                && x.path.parent().is_some()
                && !homes.iter().any(|h| h.starts_with(&x.path))
        });
        w
    }

    /// Paths `job` does not see: other workspaces, other jobs' target
    /// directories, the user's runtime directory (the user bus, the
    /// daemon's socket). The job's own are bound again on top.
    fn hidden(job: &Job<'_>) -> Vec<PathBuf> {
        let runtime = toolchain::get(job.env, "XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(crate::paths::runtime_dir);
        [
            Some(job.ws_root.to_path_buf()),
            Some(job.cache_root.join("target")),
            runtime,
        ]
        .into_iter()
        .flatten()
        .filter(|p| p.is_absolute() && p.parent().is_some() && p.is_dir())
        .collect()
    }

    /// Why `job` does not start: a path it may write lies in its checkout,
    /// and a part of the path from the checkout to it is a symbolic link or
    /// cannot be looked at. That is its target directory there, and cargo's
    /// home, a Go cache or a path of `--sandbox-write` that is named in the
    /// checkout. The sandbox gives a job such a path as a path of its
    /// checkout, bound by its name. Each part below the checkout is looked
    /// at without following a link, and the look ends at a part that is not
    /// there: the daemon makes the rest as [`Sandbox::prepare`] says. The
    /// daemon asks before it makes anything for the job and before it
    /// starts `bwrap`.
    ///
    /// `None` for every other job. A path outside the checkout is not
    /// looked at: the machine's user names it.
    pub fn refusal(&self, job: &Job<'_>) -> Option<String> {
        let writable = self.writable(job);
        let (tree, rest) = writable.split_first()?;
        if tree.why != TREE_WHY {
            return None;
        }
        rest.iter().find_map(|w| {
            let below = w.path.strip_prefix(&tree.path).ok()?;
            let (part, found) = link_below(&tree.path, below)?;
            let what = if job.target_dir.as_ref() == Some(&w.path) {
                "the job's target directory"
            } else {
                "a path the job writes,"
            };
            Some(format!(
                "slot: refused: `{}` {found} on the way to {what} `{}`; in the sandbox a job \
                 writes that path in its checkout, and no part of the path below the checkout \
                 is a link",
                part.display(),
                w.path.display()
            ))
        })
    }

    /// Creates what [`Sandbox::writable`] says the daemon creates.
    pub fn prepare(&self, job: &Job<'_>) {
        for w in self.writable(job) {
            if w.path.exists() {
                continue;
            }
            let _ = match w.create {
                Create::No => Ok(()),
                Create::Dir => std::fs::create_dir_all(&w.path),
                Create::File => std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&w.path)
                    .map(drop),
            };
        }
    }

    /// `argv` run in the sandbox: `bwrap`, its options, `--`, `argv`. The
    /// options name the two pipes of the sandbox's start by their numbers,
    /// so the line starts behind [`Start::launch`], which opens them.
    pub fn wrap(&self, job: &Job<'_>, argv: Vec<String>) -> Vec<String> {
        let s = |p: &Path| p.to_string_lossy().into_owned();
        let mut a: Vec<String> = std::iter::once(s(&self.bwrap))
            .chain(self.root())
            .chain(NAMESPACES.iter().map(|x| (*x).to_string()))
            .collect();
        let pipes = ["--info-fd", INFO_FD, "--block-fd", BLOCK_FD];
        a.extend(pipes.map(String::from));
        a.extend(["--tmpfs".into(), "/tmp".into()]);
        // Bound, then hidden, then the job's own bound again on top: a
        // writable checkout that holds the workspace root does not show the
        // other workspaces, and the job's own workspace stays writable.
        let writable = self.writable(job);
        let hidden = Self::hidden(job);
        for w in &writable {
            a.extend(["--bind-try".into(), s(&w.path), s(&w.path)]);
        }
        for h in &hidden {
            a.extend(["--tmpfs".into(), s(h)]);
        }
        for w in &writable {
            if hidden.iter().any(|h| w.path.starts_with(h)) {
                a.extend(["--bind-try".into(), s(&w.path), s(&w.path)]);
            }
        }
        // A socket path bound to /dev/null refuses every connection.
        if job.socket.is_absolute() {
            a.extend(["--ro-bind".into(), "/dev/null".into(), s(job.socket)]);
        }
        // A FIFO stays writable on a read-only mount: bound again only so a
        // hidden directory or the private /tmp does not take it away.
        if job.fifo.is_absolute() {
            a.extend(["--ro-bind-try".into(), s(job.fifo), s(job.fifo)]);
        }
        let mut cwd = job.cwd.to_path_buf();
        let tree = writable.first().filter(|w| w.why == TREE_WHY);
        if let (true, Some(tree)) = (self.fixed, tree) {
            a.extend(["--bind".into(), s(&tree.path), FIXED_SRC.into()]);
            if let Ok(rel) = normalize(job.cwd).strip_prefix(&tree.path) {
                cwd = Path::new(FIXED_SRC).join(rel);
            }
            if let Some(t) = writable
                .iter()
                .find(|w| Some(&w.path) == job.target_dir.as_ref())
            {
                a.extend(["--bind".into(), s(&t.path), FIXED_TARGET.into()]);
                a.extend([
                    "--setenv".into(),
                    "CARGO_TARGET_DIR".into(),
                    FIXED_TARGET.into(),
                ]);
            }
            // The compile cache server runs outside the sandbox and reads
            // sources by the path the job names: under /work it finds none.
            for v in ["RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER"] {
                a.extend(["--setenv".into(), v.into(), String::new()]);
            }
        }
        a.extend(["--chdir".into(), s(&cwd), "--".into()]);
        a.extend(argv);
        a
    }

    /// The read-only root. By default the host's `/`. With fixed paths a
    /// tmpfs holding each entry of the host's `/` bound read-only (a
    /// symbolic link as a link), so the sandbox can have a `/work` the host
    /// does not.
    fn root(&self) -> Vec<String> {
        if !self.fixed {
            return ["--ro-bind", "/", "/"].map(String::from).to_vec();
        }
        let skip = ["dev", "proc", "tmp", "work"];
        let mut entries: Vec<_> = std::fs::read_dir("/")
            .map(|d| d.flatten().collect())
            .unwrap_or_default();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        let mut a = Vec::new();
        for e in entries {
            let name = e.file_name();
            if skip.iter().any(|s| name == *s) {
                continue;
            }
            let p = Path::new("/").join(&name).to_string_lossy().into_owned();
            match std::fs::read_link(e.path()) {
                Ok(to) => a.extend(["--symlink".into(), to.to_string_lossy().into_owned(), p]),
                Err(_) => a.extend(["--ro-bind".into(), p.clone(), p]),
            }
        }
        a
    }

    /// `env` with what a sandboxed job's environment says differently: its
    /// `TMPDIR` is the private `/tmp`, and [`ENV`] is set.
    pub fn env(env: Vec<String>) -> Vec<String> {
        let env = toolchain::set(env, "TMPDIR", "/tmp");
        toolchain::set(env, ENV, "bwrap")
    }
}

/// What every sandbox has after its root: a fresh `/dev` and `/proc`, its
/// own pid and IPC namespace.
const NAMESPACES: &[&str] = &[
    "--dev",
    "/dev",
    "--proc",
    "/proc",
    "--unshare-pid",
    "--unshare-ipc",
];

/// The descriptor at which `bwrap` has the pipe it names the first process
/// of the sandbox on (`--info-fd`), as [`Start::launch`] opens it.
const INFO_FD: &str = "8";

/// The descriptor at which `bwrap` has the pipe it waits at before it
/// starts the job's command (`--block-fd`).
const BLOCK_FD: &str = "9";

/// What [`Start::hold`] says of a job whose process ended and named no
/// first process.
const ENDED_UNNAMED: &str =
    "the job's process ended before `bwrap` named the first process of the sandbox";

/// How long [`Start::hold`] waits for `bwrap` to name the first process of
/// the sandbox. Nothing of the job has run by then.
const NAME_WAIT: Duration = Duration::from_secs(60);

/// The start of one sandbox: two pipes between the daemon and `bwrap`. On
/// the one `bwrap` names the first process of the sandbox, the process
/// every other process of the sandbox's pid namespace ends with. At the
/// other it waits before it starts the job's command, until the daemon
/// holds that process ([`Start::hold`]).
///
/// The daemon hands a job its standard input, output and error and no other
/// descriptor. So `bwrap` starts behind a line of `/bin/sh` that opens the
/// two pipes by the daemon's entry in `/proc` and then becomes `bwrap`
/// ([`Start::launch`]). The pipes have no name in the file system. A job in
/// a sandbox sees the `/proc` of its own pid namespace, where the daemon has
/// no entry.
///
/// `bwrap` has the pipe it waits at open for reading and writing. So that
/// pipe does not end when the daemon closes its ends of it, or ends itself:
/// without the octet `bwrap` waits on, and the command does not start.
#[derive(Debug)]
pub struct Start {
    /// Where the daemon reads what `bwrap` names.
    info_r: File,
    /// The writing end of that pipe: the launcher opens it by this number.
    info_w: OwnedFd,
    /// The reading end of the pipe `bwrap` waits at: the launcher opens it
    /// by this number.
    block_r: OwnedFd,
    /// Where the daemon writes the octet that lets the command start.
    block_w: File,
}

impl Start {
    /// The two pipes, open in this process alone: a process it starts does
    /// not get them.
    pub fn new() -> std::io::Result<Self> {
        let (info_r, info_w) = std::io::pipe()?;
        let (block_r, block_w) = std::io::pipe()?;
        Ok(Self {
            info_r: File::from(OwnedFd::from(info_r)),
            info_w: OwnedFd::from(info_w),
            block_r: OwnedFd::from(block_r),
            block_w: File::from(OwnedFd::from(block_w)),
        })
    }

    /// `argv`, the line of [`Sandbox::wrap`], behind the line of `/bin/sh`
    /// that opens the two pipes at the descriptors 8 and 9 and becomes the
    /// program of `argv`. The pipe `bwrap` names on is open there for
    /// writing, the pipe it waits at for reading and writing (`9<>`).
    pub fn launch(&self, argv: Vec<String>) -> Vec<String> {
        let at = format!("/proc/{}/fd", std::process::id());
        let info = format!("{INFO_FD}>{at}/{}", self.info_w.as_raw_fd());
        let block = format!("{BLOCK_FD}<>{at}/{}", self.block_r.as_raw_fd());
        let open = format!("exec \"$@\" {info} {block}");
        let mut line = vec!["/bin/sh".into(), "-c".into(), open, "sh".into()];
        line.extend(argv);
        line
    }

    /// Holds the first process of the sandbox that the process `job`
    /// starts, and lets the job's command start then. `job` is a child of
    /// this process that is not reaped and leads its process group.
    ///
    /// Waits until `bwrap` named the first process, to the closing brace of
    /// what it writes on its pipe, at most 60 s for all of it, or until
    /// `job` has ended. Takes a handle of the named process ([`First`]) and
    /// looks whether it is a child of `job`. Only then the octet `bwrap`
    /// waits for is written.
    ///
    /// An error says why no process is held: this system gives no handle of
    /// a process, `job` ended before a process was named, no process was
    /// named in that time, or the named process is no child of `job`. The
    /// process group of `job` has got SIGKILL then, while `bwrap` waited at
    /// its pipe: the command has not started, and does not start.
    pub fn hold(self, job: i32) -> Result<First, String> {
        self.hold_within(job, NAME_WAIT)
    }

    /// [`Self::hold`] with `wait` as the longest wait for the first process
    /// to be named.
    fn hold_within(mut self, job: i32, wait: Duration) -> Result<First, String> {
        let held = self.first(job, wait);
        if held.is_err() {
            // No octet comes. `bwrap` waits on at its pipe, which does not
            // end with the ends of this process: its process group ends
            // here, so no `bwrap` stays that waits.
            let _ = killpg(Pid::from_raw(job), Signal::SIGKILL);
        }
        held
    }

    /// The handle of the first process, with the octet written. `wait` is
    /// the longest wait for its name.
    fn first(&mut self, job: i32, wait: Duration) -> Result<First, String> {
        use std::io::Write as _;
        let own = pidfd(job).map_err(|e| format!("no handle of the job's process: {e}"))?;
        let named = self.named(&own, wait)?;
        let first = First::of(named, job)?;
        let go = self.block_w.write_all(b"\n");
        go.map_err(|e| format!("the pipe `bwrap` waits at: {e}"))?;
        Ok(first)
    }

    /// The number `bwrap` names as the first process of the sandbox. Waits
    /// until `bwrap` wrote it and the closing brace of what it writes on
    /// its pipe, at most `wait` for all of it, or until the process behind
    /// `own`, the job's own, has ended without it.
    fn named(&mut self, own: &OwnedFd, wait: Duration) -> Result<i32, String> {
        use std::io::Read as _;
        let until = Instant::now() + wait;
        let mut said = Vec::new();
        loop {
            // The number counts with the closing brace: `bwrap` has written
            // all it writes on this pipe then, and this end of it may close.
            if let Some(pid) = child_pid(&said) {
                return Ok(pid);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let named = "`bwrap` named no first process of the sandbox";
                return Err(format!("{named} within {wait:?}"));
            }
            // One look waits whole milliseconds, at least one and at most
            // what a poll takes; the next look says whether the wait is over.
            let ms = u16::try_from(left.as_millis()).unwrap_or(u16::MAX).max(1);
            let (told, ended) = {
                let mut fds = [
                    PollFd::new(self.info_r.as_fd(), PollFlags::POLLIN),
                    PollFd::new(own.as_fd(), PollFlags::POLLIN),
                ];
                match poll(&mut fds, ms) {
                    Ok(_) => {
                        let told = fds[0].revents().is_some_and(|r| !r.is_empty());
                        let ended = fds[1].revents().is_some_and(|r| !r.is_empty());
                        (told, ended)
                    }
                    Err(Errno::EINTR) => continue,
                    Err(e) => return Err(format!("the pipe `bwrap` names on: {e}")),
                }
            };
            if told {
                let mut some = [0u8; 256];
                match self.info_r.read(&mut some) {
                    Ok(n) if n > 0 => said.extend_from_slice(&some[..n]),
                    Ok(_) => return Err(ENDED_UNNAMED.to_string()),
                    Err(e) => return Err(format!("the pipe `bwrap` names on: {e}")),
                }
            } else if ended {
                return Err(ENDED_UNNAMED.to_string());
            }
        }
    }
}

/// The number behind `"child-pid":` in what `bwrap` wrote to its info pipe
/// so far. `None` until the closing brace of what it writes there is read:
/// the number is taken from the text before the brace, so it is complete,
/// and `bwrap` has written all it writes on that pipe.
fn child_pid(said: &[u8]) -> Option<i32> {
    let said = std::str::from_utf8(said).ok()?;
    let (whole, _) = said.split_once('}')?;
    let rest = whole.split_once("\"child-pid\":")?.1.trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit());
    rest[..end.unwrap_or(rest.len())].parse().ok()
}

/// A handle of the process `pid` (a pidfd). It names that process and no
/// other, whatever becomes of the number.
fn pidfd(pid: i32) -> std::io::Result<OwnedFd> {
    let pid = rustix::process::Pid::from_raw(pid.max(0));
    let pid = pid.ok_or(std::io::ErrorKind::InvalidInput)?;
    Ok(pidfd_open(pid, PidfdFlags::empty())?)
}

/// The first process of a job's sandbox, held by a handle of the process (a
/// pidfd) that the daemon took before the job's command started. The handle
/// names this process whatever the job does: in another session or process
/// group, and when its number names another process. Every process of the
/// sandbox's pid namespace has ended when this one has.
#[derive(Debug)]
pub struct First {
    handle: OwnedFd,
}

impl First {
    /// The process `pid` that `bwrap` named, when it is a child of the
    /// process `parent`; an error says why not. `parent` is a child of this
    /// process that is not reaped, so its number names it.
    fn of(pid: i32, parent: i32) -> Result<Self, String> {
        let named = format!("the first process {pid} of the sandbox");
        let handle = pidfd(pid).map_err(|e| format!("{named} cannot be held: {e}"))?;
        let first = Self { handle };
        // The parent is read by the number. The handle says afterwards
        // whether the number still names its process: then the line that
        // was read is of that process.
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let child_of = procstat::parse_stat(pid, &stat).map(|p| p.ppid);
        if first.number() != Some(pid) {
            return Err(format!("{named} has ended"));
        }
        if child_of != Some(parent) {
            return Err(format!("{named} is no child of the job's process {parent}"));
        }
        Ok(first)
    }

    /// The number of the process now; `None` once it was reaped.
    fn number(&self) -> Option<i32> {
        let fd = self.handle.as_raw_fd();
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).ok()?;
        let pid = info.lines().find_map(|line| line.strip_prefix("Pid:"))?;
        pid.trim().parse().ok().filter(|pid| *pid > 0)
    }

    /// The process behind `handle`, the descriptor a handover passed on to
    /// this process: the handle the process before it held.
    pub fn adopted(handle: OwnedFd) -> Self {
        Self { handle }
    }

    /// A second descriptor of the handle, for the process a handover goes
    /// to.
    pub fn duplicate(&self) -> std::io::Result<OwnedFd> {
        self.handle.try_clone()
    }

    /// Sends the process SIGKILL. With it ends every process of its pid
    /// namespace.
    pub fn kill(&self) {
        let _ = pidfd_send_signal(&self.handle, rustix::process::Signal::KILL);
    }

    /// Whether the process has ended, after a wait of at most `wait`. The
    /// wait ends when the process does.
    pub fn ended_within(&self, wait: Duration) -> bool {
        let ms = u16::try_from(wait.as_millis()).unwrap_or(u16::MAX);
        let mut fds = [PollFd::new(self.handle.as_fd(), PollFlags::POLLIN)];
        poll(&mut fds, ms).is_ok_and(|ready| ready > 0)
    }

    /// Whether the process has ended.
    pub fn ended(&self) -> bool {
        self.ended_within(Duration::ZERO)
    }
}

/// The git checkout that holds `cwd`: the nearest ancestor with a `.git`
/// entry below every home directory in `homes` (a home kept in git is not
/// a checkout to build in), else `cwd` itself.
fn checkout(cwd: &Path, homes: &[PathBuf]) -> PathBuf {
    let cwd = normalize(cwd);
    cwd.ancestors()
        .take_while(|d| !homes.iter().any(|h| h.starts_with(d)))
        .find(|d| d.join(".git").exists())
        .map_or_else(|| cwd.clone(), Path::to_path_buf)
}

/// The first part of `below`, a path relative to the directory `tree`, that
/// is a symbolic link or cannot be looked at: its path, and which of the
/// two it is. No part is followed. `None` when every part is there and none
/// is a link, and when the way ends at a part that is not there.
fn link_below(tree: &Path, below: &Path) -> Option<(PathBuf, String)> {
    let mut at = tree.to_path_buf();
    for part in below.components() {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Some((at, "is a symbolic link".into()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => return Some((at, format!("cannot be looked at ({e})"))),
        }
    }
    None
}

fn xdg_cache(env: &[String], home: Option<&Path>) -> Option<PathBuf> {
    toolchain::get(env, "XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".cache")))
}

fn go_mod_cache(env: &[String], home: Option<&Path>) -> Option<PathBuf> {
    if let Some(m) = toolchain::get(env, "GOMODCACHE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(m));
    }
    let gopath = toolchain::get(env, "GOPATH")
        .and_then(|v| std::env::split_paths(v).next())
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| home.map(|h| h.join("go")))?;
    Some(gopath.join("pkg").join("mod"))
}

fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox(extra: &[&str]) -> Sandbox {
        Sandbox {
            bwrap: "/usr/bin/bwrap".into(),
            extra: extra.iter().map(PathBuf::from).collect(),
            fixed: false,
        }
    }

    /// With fixed paths the root is the host's entries on a tmpfs, the
    /// checkout and target directory are bound at /work, the job starts in
    /// the same place under /work/src, its target directory and wrapper say
    /// so, and the host's paths are still bound as before.
    #[test]
    fn with_fixed_paths_a_job_sees_its_tree_and_target_under_work() {
        let root = tempfile::tempdir().unwrap();
        let ws = root.path().join("ws");
        let cache = root.path().join("cache");
        std::fs::create_dir_all(ws.join("abc/sub")).unwrap();
        let e = env(&["HOME=/h"]);
        let job = Job {
            cwd: &ws.join("abc/sub"),
            workspace: Some(&ws.join("abc")),
            target_dir: Some(cache.join("target/abc")),
            env: &e,
            ws_root: &ws,
            cache_root: &cache,
            socket: Path::new("/run/s.sock"),
            fifo: Path::new("/state/jobserver.fifo"),
        };
        let fixed = Sandbox {
            fixed: true,
            ..sandbox(&[])
        };
        let line = fixed.wrap(&job, env(&["cargo", "build"])).join(" ");
        assert!(!line.contains("--ro-bind / /"), "{line}");
        assert!(line.contains("--ro-bind /usr /usr"), "{line}");
        assert!(!line.contains(" /proc /proc --dev") && line.contains("--proc /proc"));
        assert!(line.contains(&format!("--bind {} /work/src", ws.join("abc").display())));
        let target = cache.join("target/abc");
        assert!(line.contains(&format!("--bind {} /work/target", target.display())));
        assert!(line.contains(&format!("--bind-try {0} {0}", target.display())));
        assert!(line.contains("--setenv CARGO_TARGET_DIR /work/target"));
        assert!(line.contains("--setenv RUSTC_WRAPPER  --setenv CARGO_BUILD_RUSTC_WRAPPER "));
        assert!(
            line.ends_with("--chdir /work/src/sub -- cargo build"),
            "{line}"
        );
        let plain = sandbox(&[]).wrap(&job, env(&["true"])).join(" ");
        assert!(!plain.contains("/work"), "{plain}");
    }

    fn env(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    fn paths(w: &[Writable]) -> Vec<String> {
        w.iter()
            .map(|w| w.path.to_string_lossy().into_owned())
            .collect()
    }

    /// A synced workspace's job writes its tree, its target directory,
    /// cargo's download cache and locks, the Go caches and the extra paths;
    /// never the home directory or a directory above it.
    #[test]
    fn a_workspace_job_writes_its_tree_target_and_download_caches() {
        let e = env(&[
            "HOME=/h",
            "CARGO_HOME=/h/.cargo",
            "GOCACHE=/c/go-build",
            "GOPATH=/g:/g2",
        ]);
        let job = Job {
            cwd: Path::new("/ws/abc/sub"),
            workspace: Some(Path::new("/ws/abc")),
            target_dir: Some("/c/target/abc".into()),
            env: &e,
            ws_root: Path::new("/ws"),
            cache_root: Path::new("/c"),
            socket: Path::new("/run/s.sock"),
            fifo: Path::new("/state/jobserver.fifo"),
        };
        let w = sandbox(&["/srv/pnpm", "/h", "/"]).writable(&job);
        assert_eq!(
            paths(&w),
            [
                "/ws/abc",
                "/c/target/abc",
                "/h/.cargo/registry",
                "/h/.cargo/git",
                "/h/.cargo/.package-cache",
                "/h/.cargo/.package-cache-mutate",
                "/c/go-build",
                "/g/pkg/mod",
                "/srv/pnpm",
            ]
        );
        assert!(w.iter().all(|w| !w.why.is_empty()));
    }

    /// A same-path mirror under the home directory is bound writable at its
    /// own path; the workspace root stays hidden.
    #[test]
    fn a_same_path_tree_is_bound_writable_at_its_own_path() {
        let root = tempfile::tempdir().unwrap();
        let ws = root.path().join("ws");
        let tree = root.path().join("srv/u/trees/a");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&tree).unwrap();
        let e = env(&["HOME=/srv/u"]);
        let job = Job {
            cwd: &tree.join("sub"),
            workspace: Some(&tree),
            target_dir: None,
            env: &e,
            ws_root: &ws,
            cache_root: Path::new("/c"),
            socket: Path::new("relative.sock"),
            fifo: Path::new("/state/jobserver.fifo"),
        };
        let a = sandbox(&[]).wrap(&job, vec!["pwd".into()]);
        let t = tree.to_string_lossy().into_owned();
        let w = ws.to_string_lossy().into_owned();
        assert!(
            a.windows(3)
                .any(|x| x[0] == "--bind-try" && x[1] == t && x[2] == t),
            "tree not bound at its path: {a:?}"
        );
        assert!(
            a.windows(2).any(|x| x[0] == "--tmpfs" && x[1] == w),
            "{a:?}"
        );
    }

    /// The bwrap command line: the root read-only, the private /tmp, the
    /// hidden paths before the job's own writable paths, the socket bound
    /// to /dev/null, the FIFO bound again, then the job's command.
    #[test]
    fn the_command_line_hides_before_it_binds() {
        let root = tempfile::tempdir().unwrap();
        let ws = root.path().join("ws");
        let cache = root.path().join("cache");
        std::fs::create_dir_all(ws.join("abc")).unwrap();
        std::fs::create_dir_all(cache.join("target")).unwrap();
        let e = env(&["HOME=/h"]);
        let job = Job {
            cwd: &ws.join("abc"),
            workspace: Some(&ws.join("abc")),
            target_dir: Some(cache.join("target/abc")),
            env: &e,
            ws_root: &ws,
            cache_root: &cache,
            socket: Path::new("/run/s.sock"),
            fifo: Path::new("/state/jobserver.fifo"),
        };
        let a = sandbox(&[]).wrap(&job, env(&["cargo", "build"]));
        let line = a.join(" ");
        let at = |s: &str| line.find(s).unwrap_or_else(|| panic!("{s} in {line}"));
        assert!(line.starts_with("/usr/bin/bwrap --ro-bind / / --dev /dev --proc /proc"));
        assert!(at("--unshare-pid") < at("--tmpfs /tmp"));
        let hide_ws = at(&format!("--tmpfs {}", ws.display()));
        let bind_ws = line
            .rfind(&format!("--bind-try {0} {0}", ws.join("abc").display()))
            .unwrap();
        assert!(hide_ws < bind_ws, "{line}");
        let bind_target = line
            .rfind(&format!(
                "--bind-try {0} {0}",
                cache.join("target/abc").display()
            ))
            .unwrap();
        assert!(at(&format!("--tmpfs {}", cache.join("target").display())) < bind_target);
        assert!(line.contains("--ro-bind /dev/null /run/s.sock"));
        assert!(line.contains("--ro-bind-try /state/jobserver.fifo /state/jobserver.fifo"));
        assert!(line.ends_with(&format!(
            "--chdir {} -- cargo build",
            ws.join("abc").display()
        )));
    }

    /// A local job whose checkout holds the workspace root: its checkout is
    /// bound before the workspace root is hidden, so the other workspaces
    /// stay out of sight.
    #[test]
    fn a_checkout_that_holds_the_workspace_root_does_not_show_it() {
        let root = tempfile::tempdir().unwrap();
        let ws = root.path().join("ws");
        std::fs::create_dir_all(ws.join("other")).unwrap();
        std::fs::create_dir(root.path().join(".git")).unwrap();
        let e = env(&["HOME=/h"]);
        let job = Job {
            cwd: root.path(),
            workspace: None,
            target_dir: None,
            env: &e,
            ws_root: &ws,
            cache_root: &root.path().join("cache"),
            socket: Path::new("/s"),
            fifo: Path::new("/f"),
        };
        let line = sandbox(&[]).wrap(&job, env(&["true"])).join(" ");
        let bind = line
            .find(&format!("--bind-try {0} {0}", root.path().display()))
            .unwrap();
        let hide = line.find(&format!("--tmpfs {}", ws.display())).unwrap();
        assert!(bind < hide, "{line}");
    }

    #[test]
    fn a_local_job_writes_the_checkout_that_holds_its_directory() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir_all(repo.join("crates/a")).unwrap();
        std::fs::write(repo.join(".git"), "gitdir: elsewhere\n").unwrap();
        assert_eq!(
            checkout(&repo.join("crates/a"), &[root.path().to_path_buf()]),
            repo
        );
        let bare = root.path().join("bare");
        std::fs::create_dir_all(&bare).unwrap();
        assert_eq!(checkout(&bare, &[root.path().to_path_buf()]), bare);
        // A home directory kept in git: a directory in it is its own checkout.
        std::fs::create_dir(root.path().join(".git")).unwrap();
        assert_eq!(checkout(&bare, &[root.path().to_path_buf()]), bare);
        assert_eq!(checkout(&bare, &[]), root.path());
    }

    /// A job that names cargo's home, a Go cache or a path of
    /// `--sandbox-write` in its checkout writes it by that path, like a
    /// target directory there: with a symbolic link on the way from the
    /// checkout the job does not start, and without one it does.
    #[test]
    fn a_link_on_the_way_to_a_cache_or_an_extra_path_in_the_checkout_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let (repo, elsewhere) = (root.join("repo"), root.join("elsewhere"));
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("plain")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, repo.join("kept")).unwrap();
        let refusal = |name: &str, dir: &str, extra: &[&str]| {
            let named = format!("{name}={}", repo.join(dir).display());
            let e = env(&[named.as_str()]);
            let job = Job {
                cwd: &repo,
                workspace: None,
                target_dir: None,
                env: &e,
                ws_root: Path::new("/ws"),
                cache_root: Path::new("/cache"),
                socket: Path::new("/run/slot.sock"),
                fifo: Path::new("/run/slot.fifo"),
            };
            sandbox(extra).refusal(&job)
        };
        let link = format!("`{}` is a symbolic link", repo.join("kept").display());
        for name in ["CARGO_HOME", "GOCACHE", "GOMODCACHE"] {
            let why = refusal(name, "kept/cache", &[]).unwrap_or_default();
            assert!(why.starts_with("slot: refused: "), "{name}: {why}");
            assert!(why.contains(&link), "{name}: {why}");
            assert_eq!(refusal(name, "plain/cache", &[]), None, "{name}");
        }
        let through = repo.join("kept/extra");
        let why = refusal("UNUSED", "plain", &[through.to_str().unwrap()]);
        assert!(why.unwrap_or_default().contains(&link));
        let plain = repo.join("plain/extra");
        let why = refusal("UNUSED", "plain", &[plain.to_str().unwrap()]);
        assert_eq!(why, None);
        // Nothing is made where the link leads.
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn a_job_run_from_the_home_directory_does_not_get_it_writable() {
        let e = env(&["HOME=/h"]);
        let job = Job {
            cwd: Path::new("/h"),
            workspace: None,
            target_dir: None,
            env: &e,
            ws_root: Path::new("/ws"),
            cache_root: Path::new("/c"),
            socket: Path::new("/s"),
            fifo: Path::new("/f"),
        };
        let w = paths(&sandbox(&[]).writable(&job));
        assert!(!w.contains(&"/h".to_string()), "{w:?}");
    }

    #[test]
    fn the_job_environment_points_tmpdir_at_the_private_tmp() {
        let e = Sandbox::env(env(&["TMPDIR=/srv/scratch", "A=1"]));
        assert_eq!(toolchain::get(&e, "TMPDIR"), Some("/tmp"));
        assert_eq!(toolchain::get(&e, ENV), Some("bwrap"));
        assert_eq!(toolchain::get(&e, "A"), Some("1"));
    }

    /// `bwrap` gets the two pipes of its start by their numbers.
    #[test]
    fn the_command_line_names_the_pipes_of_the_start() {
        let e = env(&["HOME=/h"]);
        let job = Job {
            cwd: Path::new("/h/repo"),
            workspace: None,
            target_dir: None,
            env: &e,
            ws_root: Path::new("/ws"),
            cache_root: Path::new("/c"),
            socket: Path::new("/s"),
            fifo: Path::new("/f"),
        };
        let line = sandbox(&[]).wrap(&job, env(&["true"])).join(" ");
        assert!(line.contains(" --info-fd 8 --block-fd 9 "), "{line}");
    }

    /// The launcher of a start is a line of `/bin/sh` that opens the two
    /// pipes by this process's entry in `/proc`, at the numbers `bwrap` is
    /// told, and becomes the program behind it. The pipe `bwrap` waits at
    /// is open there for reading and writing.
    #[test]
    fn the_launcher_opens_the_pipes_by_this_process_in_proc() {
        let start = Start::new().unwrap();
        let line = start.launch(env(&["bwrap", "--", "true"]));
        assert_eq!(line[..2], ["/bin/sh", "-c"], "{line:?}");
        assert_eq!(line[3..], ["sh", "bwrap", "--", "true"], "{line:?}");
        let at = format!("/proc/{}/fd/", std::process::id());
        let (info, block) = line[2].split_once(" 9<>").unwrap_or_default();
        let info = info.strip_prefix("exec \"$@\" 8>").unwrap_or_default();
        assert!(info.starts_with(&at) && block.starts_with(&at), "{line:?}");
    }

    /// The first process is read from what `bwrap` wrote when its closing
    /// brace is there, in one piece with the number or after it. Until then
    /// no number is read from it.
    #[test]
    fn the_first_process_is_read_when_the_closing_brace_is_there() {
        let whole = b"{\n    \"child-pid\": 4711,\n    \"ipc-namespace\": 4026532001\n}\n";
        assert_eq!(child_pid(whole), Some(4711));
        assert_eq!(child_pid(b"{ \"child-pid\": 12 }\n"), Some(12));
        assert_eq!(child_pid(b"{\"child-pid\":12}"), Some(12));
        let part = b"{\n    \"child-pid\": 4711,\n    \"ipc-namespace\": 40";
        assert_eq!(child_pid(part), None);
        assert_eq!(child_pid(b"{\n    \"child-pid\": 47"), None);
        assert_eq!(child_pid(b"{\n    \"child"), None);
    }

    /// The longest wait of a test for the end of a process that got SIGKILL.
    const LONG: Duration = Duration::from_secs(30);

    /// `script` started with `sh` behind the launcher of `start`, as the
    /// daemon starts `bwrap`: a child of this process that leads a process
    /// group, with the pipes of the start at the descriptors 8 and 9.
    fn launched(start: &Start, script: &str, dir: &Path) -> std::process::Child {
        use std::os::unix::process::CommandExt as _;
        let line = start.launch(env(&["sh", "-c", script]));
        let mut sh = Command::new(&line[0]);
        sh.args(&line[1..]).current_dir(dir).process_group(0);
        sh.stdin(std::process::Stdio::null()).spawn().unwrap()
    }

    /// A FIFO that a process of a test reads until a line comes. A process
    /// that still reads when the test ends gets its line, and ends.
    struct Reader(PathBuf);

    impl Reader {
        /// Opens the FIFO for writing without waiting for a reader: the
        /// error `ENXIO` says that no process has it open for reading.
        fn writer(&self) -> std::io::Result<std::fs::File> {
            use std::os::unix::fs::OpenOptionsExt as _;
            let no_wait = nix::fcntl::OFlag::O_NONBLOCK.bits();
            let mut open = std::fs::OpenOptions::new();
            open.write(true).custom_flags(no_wait);
            open.open(&self.0)
        }

        /// Whether a process has the FIFO open for reading.
        fn is_there(&self) -> bool {
            let found = self.writer();
            let no_reader = found.as_ref().err().and_then(std::io::Error::raw_os_error);
            no_reader != Some(nix::errno::Errno::ENXIO as i32)
        }
    }

    impl Drop for Reader {
        fn drop(&mut self) {
            use std::io::Write as _;
            if let Ok(mut fifo) = self.writer() {
                let _ = fifo.write_all(b"end\n");
            }
        }
    }

    /// What a stand-in for `bwrap` does at its start: a first process in a
    /// session of its own holds the FIFO `first` open and stays. The
    /// stand-in names it on the descriptor 8, waits for a line at the
    /// descriptor 9 and then writes the file `ran`, as the command.
    const NAMES_FIRST: &str = r#"mkfifo first up
setsid sh -c 'exec 3<>first; echo up > up; read line 0<&3' &
read line < up
echo "{ \"child-pid\": $! }" 1>&8
read line 0<&9
echo ran > ran"#;

    /// The first process a sandbox names is held when the command starts,
    /// in a session of its own too. SIGKILL through its handle ends it, and
    /// the handle says when it has ended.
    #[test]
    fn the_first_process_a_sandbox_names_is_held_and_ends_by_its_handle() {
        let dir = tempfile::tempdir().unwrap();
        let reader = Reader(dir.path().join("first"));
        let start = Start::new().unwrap();
        let mut job = launched(&start, NAMES_FIRST, dir.path());
        let first = start.hold(job.id() as i32);
        // The command ran, and its process ended.
        assert!(job.wait().unwrap().success());
        assert!(dir.path().join("ran").exists());
        let first = first.expect("the first process is held");
        assert!(reader.is_there() && !first.ended());
        first.kill();
        assert!(first.ended_within(LONG));
        assert!(!reader.is_there());
    }

    /// A stand-in for `bwrap` that names itself as the first process: a
    /// process of another parent than the job's own process.
    const NAMES_ITSELF: &str = r#"echo "{ \"child-pid\": $$ }" 1>&8
read line 0<&9
echo ran > ran"#;

    /// A named process that is no child of the job's process is not held:
    /// the job's process group gets SIGKILL, and the command does not start.
    #[test]
    fn a_named_process_of_another_parent_is_not_held_and_the_command_does_not_start() {
        use std::os::unix::process::ExitStatusExt as _;
        let dir = tempfile::tempdir().unwrap();
        let start = Start::new().unwrap();
        let mut job = launched(&start, NAMES_ITSELF, dir.path());
        let why = start.hold(job.id() as i32).err().unwrap_or_default();
        assert!(why.contains("is no child of the job's process"), "{why}");
        let killed = nix::sys::signal::Signal::SIGKILL as i32;
        assert_eq!(job.wait().unwrap().signal(), Some(killed));
        assert!(!dir.path().join("ran").exists());
    }

    /// A sandbox whose process ends before it named a first process is not
    /// held.
    #[test]
    fn a_sandbox_that_ends_before_it_names_its_first_process_is_not_held() {
        let dir = tempfile::tempdir().unwrap();
        let start = Start::new().unwrap();
        let mut job = launched(&start, "exit 3", dir.path());
        let why = start.hold(job.id() as i32).err().unwrap_or_default();
        assert!(why.contains("ended before"), "{why}");
        assert_eq!(job.wait().unwrap().code(), Some(3));
    }

    /// A stand-in for `bwrap` that says at the descriptor 8 that it is up,
    /// waits for a line at the descriptor 9 and then writes the file `ran`,
    /// as the command.
    const WAITS: &str = "echo up 1>&8\nread line 0<&9\necho ran > ran";

    /// The pipe `bwrap` waits at does not end when the process that started
    /// the sandbox closes its ends of the two pipes, as the end of that
    /// process does: `bwrap` waits on, and the command does not start.
    #[test]
    fn a_sandbox_whose_starter_closed_the_pipes_waits_and_its_command_does_not_start() {
        use std::io::Read as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::os::unix::process::ExitStatusExt as _;
        let dir = tempfile::tempdir().unwrap();
        let start = Start::new().unwrap();
        let mut job = launched(&start, WAITS, dir.path());
        // The stand-in is up when its line is there: it has the two pipes.
        let up = {
            let mut fds = [PollFd::new(start.info_r.as_fd(), PollFlags::POLLIN)];
            poll(&mut fds, 30_000u16).is_ok_and(|ready| ready > 0)
        };
        drop(start);
        // A reader of the stand-in's pipe that does not wait finds no end
        // of it, and no line: the stand-in waits on.
        let no_wait = nix::fcntl::OFlag::O_NONBLOCK.bits();
        let mut open = std::fs::OpenOptions::new();
        open.read(true).custom_flags(no_wait);
        let pipe = open.open(format!("/proc/{}/fd/9", job.id()));
        let found = pipe.and_then(|mut pipe| pipe.read(&mut [0u8; 1]));
        let waits = found.is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock);
        // The stand-in ends with its process group, as a job does.
        let _ = killpg(Pid::from_raw(job.id() as i32), Signal::SIGKILL);
        let status = job.wait().unwrap();
        assert!(up, "the stand-in is up");
        assert!(waits, "the pipe of the start ended with its starter");
        assert_eq!(status.signal(), Some(Signal::SIGKILL as i32));
        assert!(!dir.path().join("ran").exists());
    }

    /// A stand-in for `bwrap` that names no process: it waits for a line at
    /// the descriptor 9 and then writes the file `ran`, as the command.
    const NAMES_NOTHING: &str = "read line 0<&9\necho ran > ran";

    /// A sandbox that names no first process within the time of its start
    /// is not held: the job's process group gets SIGKILL, and the command
    /// does not start.
    #[test]
    fn a_sandbox_that_names_no_first_process_in_the_time_of_its_start_is_not_held() {
        use std::os::unix::process::ExitStatusExt as _;
        let dir = tempfile::tempdir().unwrap();
        let start = Start::new().unwrap();
        let mut job = launched(&start, NAMES_NOTHING, dir.path());
        let short = Duration::from_millis(200);
        let held = start.hold_within(job.id() as i32, short);
        let why = held.err().unwrap_or_default();
        assert!(why.contains("named no first process"), "{why}");
        assert_eq!(job.wait().unwrap().signal(), Some(Signal::SIGKILL as i32));
        assert!(!dir.path().join("ran").exists());
    }

    /// A stand-in for `bwrap` as [`NAMES_FIRST`] that names the first
    /// process in two parts: the number, and after a pause of its own the
    /// rest with the closing brace. Then it closes the descriptor 8, waits
    /// for a line at the descriptor 9 and writes the file `ran`.
    const NAMES_IN_PARTS: &str = r#"mkfifo first up
setsid sh -c 'exec 3<>first; echo up > up; read line 0<&3' &
read line < up
printf '{ "child-pid": %s,' "$!" 1>&8
sleep 0.3
printf ' "pid-namespace": 1 }\n' 1>&8
exec 8>&-
read line 0<&9
echo ran > ran"#;

    /// What a sandbox names is read to its closing brace: a sandbox that
    /// writes the number of its first process and the rest later is held
    /// when the rest is there. It writes all of it, and its command starts.
    #[test]
    fn a_sandbox_that_names_its_first_process_in_parts_is_held_and_its_command_starts() {
        let dir = tempfile::tempdir().unwrap();
        let reader = Reader(dir.path().join("first"));
        let start = Start::new().unwrap();
        let mut job = launched(&start, NAMES_IN_PARTS, dir.path());
        let first = start.hold(job.id() as i32);
        // The pause is the stand-in's. It wrote its last part, the command
        // ran, and its process ended.
        let status = job.wait().unwrap();
        assert!(status.success(), "{status:?}");
        assert!(dir.path().join("ran").exists());
        let first = first.expect("the first process is held");
        assert!(reader.is_there() && !first.ended());
        first.kill();
        assert!(first.ended_within(LONG));
    }

    /// Whether the stand-in of `start` wrote at its descriptor 8, after a
    /// wait of at most 30 s for it.
    fn wrote(start: &Start) -> bool {
        let mut fds = [PollFd::new(start.info_r.as_fd(), PollFlags::POLLIN)];
        poll(&mut fds, 30_000u16).is_ok_and(|ready| ready > 0)
    }

    /// A stand-in for `bwrap` that writes the number of a first process and
    /// no closing brace, and then a space every 100 ms for 30 s.
    const NAMES_WITHOUT_END: &str = r#"printf '{ "child-pid": 1,' 1>&8
i=0
while [ "$i" -lt 300 ]; do
  printf ' ' 1>&8
  sleep 0.1
  i=$((i + 1))
done"#;

    /// The time of a start is one time for all that a sandbox writes: a
    /// sandbox that writes on without the closing brace is not held when
    /// that time is over, and the job's process group gets SIGKILL.
    #[test]
    fn a_sandbox_that_writes_on_and_names_no_end_is_not_held_after_the_time_of_its_start() {
        use std::os::unix::process::ExitStatusExt as _;
        let dir = tempfile::tempdir().unwrap();
        let start = Start::new().unwrap();
        let mut job = launched(&start, NAMES_WITHOUT_END, dir.path());
        let there = wrote(&start);
        let time = Duration::from_secs(1);
        let held = start.hold_within(job.id() as i32, time);
        let why = held.err().unwrap_or_default();
        assert!(there, "the stand-in wrote");
        assert!(why.contains("named no first process"), "{why}");
        assert_eq!(job.wait().unwrap().signal(), Some(Signal::SIGKILL as i32));
    }

    /// A stand-in for `bwrap` that writes the number of a first process,
    /// closes the descriptor 8 without a closing brace, waits for a line at
    /// the descriptor 9 and then writes the file `ran`, as the command.
    const NAMES_HALF: &str = r#"printf '{ "child-pid": 1,' 1>&8
exec 8>&-
read line 0<&9
echo ran > ran"#;

    /// A sandbox that closes its pipe before the closing brace of what it
    /// names is not held: when the time of its start is over, the job's
    /// process group gets SIGKILL, and the command does not start.
    #[test]
    fn a_sandbox_that_closes_its_pipe_before_the_end_of_what_it_names_is_not_held() {
        use std::os::unix::process::ExitStatusExt as _;
        let dir = tempfile::tempdir().unwrap();
        let start = Start::new().unwrap();
        let mut job = launched(&start, NAMES_HALF, dir.path());
        let there = wrote(&start);
        let short = Duration::from_millis(200);
        let held = start.hold_within(job.id() as i32, short);
        let why = held.err().unwrap_or_default();
        assert!(there, "the stand-in wrote");
        assert!(why.contains("named no first process"), "{why}");
        assert_eq!(job.wait().unwrap().signal(), Some(Signal::SIGKILL as i32));
        assert!(!dir.path().join("ran").exists());
    }

    /// A sandbox whose process ends before the closing brace of what it
    /// names is not held.
    #[test]
    fn a_sandbox_that_ends_before_the_end_of_what_it_names_is_not_held() {
        let dir = tempfile::tempdir().unwrap();
        let start = Start::new().unwrap();
        let half = "printf '{ \"child-pid\": 1,' 1>&8\nexit 3";
        let mut job = launched(&start, half, dir.path());
        let why = start.hold(job.id() as i32).err().unwrap_or_default();
        assert!(why.contains("ended before"), "{why}");
        assert_eq!(job.wait().unwrap().code(), Some(3));
    }
}

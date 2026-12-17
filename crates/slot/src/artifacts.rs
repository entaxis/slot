//! Build products of a remote cargo job, brought back into the local target
//! directory.
//!
//! A session that builds on a node and then runs `target/debug/<bin>` or a
//! test binary needs those files here. The client adds
//! `--message-format=json-render-diagnostics` to a remote `cargo build`,
//! `rustc`, `test --no-run` or `bench --no-run` that names no message
//! format (a test or bench run leaves its binaries on the node): cargo then still
//! renders its diagnostics on stderr as usual and prints one JSON line per
//! compiled unit on stdout. The client takes those lines out of the job's
//! stdout, so the caller sees what cargo would have shown, and keeps the
//! paths of the `compiler-artifact` messages of the workspace's own packages
//! (a `path+` package id): every `executable`, and the files of `bin`,
//! `test`, `cdylib` and `staticlib` targets. A caller that asked for a JSON
//! format gets its stream unchanged and the same paths are read from it.
//!
//! After the job (a build after exit 0; a `--no-run` test or bench build
//! whatever its exit) one rsync copies those paths from the node's target directory to the
//! same relative paths under the local one, with modes and mtimes. Artifacts
//! of dependencies, `deps/*.rlib` and the rest of the target directory stay
//! on the node. Then [`prune`] removes the local files the copied ones
//! supersede (the same target under an older hash, beside it or, in cargo
//! 1.100's layout, in another unit directory of its package), so the local target
//! directory does not grow with every rebuild. `SLOT_NO_PRODUCTS=1` turns
//! all of it off for a job ([`NO_PRODUCTS_ENV`]).
//!
//! The go command names its product itself: `go build -o <path>` and
//! `go test -c -o <path>` ([`go_output`]). After such a job exited 0 the
//! same rsync copies that file from the job's tree on the node to the same
//! path in the client's tree ([`GoProduct`]), also under `target/`, which
//! no sync of the tree carries. A path that is a directory there (it
//! existed before the job, or `-o` ends in `/`) is listed on the node
//! before the job and after it ([`list`]), and the files the job wrote
//! come back: those that are new or whose size or modification time
//! changed ([`written`]). Both listings are the node's own, so no clock of
//! this machine is compared with one of the node.

use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};

/// The message format the client adds when the caller named none.
pub const FORMAT: &str = "--message-format=json-render-diagnostics";

/// Set and not `0` in the caller's environment: nothing comes back, and the
/// command runs on the node as the caller wrote it.
pub const NO_PRODUCTS_ENV: &str = "SLOT_NO_PRODUCTS";

/// Paths one rsync names at most; more go in further calls.
const BATCH: usize = 200;

/// When the products come back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// After exit 0 (`build`, `rustc`).
    Success,
    /// Whatever the exit (`test`, `bench`): a failed run's binaries are the
    /// ones to run again here.
    AnyExit,
}

/// What the client does with a remote cargo job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The command the node runs.
    pub argv: Vec<String>,
    /// Whether the JSON lines are taken out of stdout (the client added
    /// them).
    pub strip: bool,
    /// When the products come back.
    pub when: When,
}

/// Global cargo options that take a value as the next word.
const VALUE_OPTS: &[&str] = &["--color", "--config", "-Z", "-C", "--manifest-path"];

/// Index of cargo's subcommand in `argv` (after `cargo`, a `+toolchain` and
/// global options).
pub fn subcommand(argv: &[String]) -> Option<usize> {
    let name = Path::new(argv.first()?).file_name()?.to_str()?;
    if name != "cargo" {
        return None;
    }
    let mut skip = false;
    for (i, a) in argv.iter().enumerate().skip(1) {
        if skip {
            skip = false;
        } else if VALUE_OPTS.contains(&a.as_str()) {
            skip = true;
        } else if !a.starts_with('+') && !a.starts_with('-') {
            return Some(i);
        }
    }
    None
}

/// The plan for `argv`, or `None` when it is not a cargo command whose
/// products come back: not `build`, `rustc`, `test --no-run` or
/// `bench --no-run`, or a caller's `--message-format` that is not JSON
/// (`human`, `short`), which hides the artifact messages. A test or bench
/// run ran its binaries on the node, so they stay there: with cargo 1.100
/// each lies in a build-unit directory of its own
/// (`<profile>/build/<pkg>/<hash>/`), and one release test run of a
/// workspace brought 5.7 GB back (#190).
pub fn plan(argv: &[String]) -> Option<Plan> {
    let i = subcommand(argv)?;
    let no_run = argv[i + 1..]
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--no-run");
    let when = match argv[i].as_str() {
        "build" | "b" | "rustc" => When::Success,
        "test" | "t" | "bench" if no_run => When::AnyExit,
        _ => return None,
    };
    let mut formats = Vec::new();
    let mut it = argv[i + 1..].iter().take_while(|a| *a != "--");
    while let Some(a) = it.next() {
        if a == "--message-format" {
            formats.extend(it.next().cloned());
        } else if let Some(v) = a.strip_prefix("--message-format=") {
            formats.push(v.to_string());
        }
    }
    if formats.is_empty() {
        let mut out = argv.to_vec();
        out.insert(i + 1, FORMAT.to_string());
        return Some(Plan {
            argv: out,
            strip: true,
            when,
        });
    }
    formats
        .iter()
        .flat_map(|f| f.split(','))
        .any(|f| f.trim().starts_with("json"))
        .then(|| Plan {
            argv: argv.to_vec(),
            strip: false,
            when,
        })
}

/// Reads a job's stdout: passes everything on but cargo's JSON lines (when
/// it strips them) and keeps the product paths those lines name.
#[derive(Debug, Default)]
pub struct Collector {
    strip: bool,
    buf: Vec<u8>,
    paths: Vec<String>,
}

impl Collector {
    /// A collector that takes the JSON lines out of the output when `strip`.
    pub fn new(strip: bool) -> Self {
        Self {
            strip,
            ..Self::default()
        }
    }

    /// Feeds output; returns what the caller sees now.
    pub fn push(&mut self, b: &[u8]) -> Vec<u8> {
        self.buf.extend_from_slice(b);
        let Some(cut) = self.buf.iter().rposition(|&c| c == b'\n') else {
            return Vec::new();
        };
        let rest = self.buf.split_off(cut + 1);
        let lines = std::mem::replace(&mut self.buf, rest);
        let mut out = Vec::with_capacity(lines.len());
        for l in lines.split_inclusive(|&c| c == b'\n') {
            if self.line(l) {
                out.extend_from_slice(l);
            }
        }
        out
    }

    /// The rest of the output, after the job's last frame.
    pub fn finish(&mut self) -> Vec<u8> {
        let l = std::mem::take(&mut self.buf);
        if l.is_empty() || !self.line(&l) {
            Vec::new()
        } else {
            l
        }
    }

    /// Product paths on the node, in the order cargo reported them, each
    /// once.
    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    /// Reads one line; whether the caller sees it.
    fn line(&mut self, l: &[u8]) -> bool {
        if !l.starts_with(b"{\"reason\":") {
            return true;
        }
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(l) else {
            return true;
        };
        if v.get("reason").and_then(|r| r.as_str()) == Some("compiler-artifact") {
            for p in products(&v) {
                if !self.paths.contains(&p) {
                    self.paths.push(p);
                }
            }
        }
        !self.strip
    }
}

/// Whether a cargo package id names a package of the workspace itself (a
/// path source), in the format of cargo 1.77 and later
/// (`path+file:///…#name@1.0.0`) or before (`name 1.0.0 (path+file:///…)`).
fn own_package(id: &str) -> bool {
    id.starts_with("path+") || id.contains("(path+")
}

/// The files of one `compiler-artifact` message that come back.
fn products(v: &serde_json::Value) -> Vec<String> {
    let own = v
        .get("package_id")
        .and_then(|p| p.as_str())
        .is_some_and(own_package);
    if !own {
        return Vec::new();
    }
    if let Some(exe) = v.get("executable").and_then(|e| e.as_str()) {
        return vec![exe.to_string()];
    }
    let kinds: Vec<&str> = v
        .pointer("/target/kind")
        .and_then(|k| k.as_array())
        .map(|k| k.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    if !kinds
        .iter()
        .any(|k| matches!(*k, "bin" | "test" | "cdylib" | "staticlib"))
    {
        return Vec::new();
    }
    v.get("filenames")
        .and_then(|f| f.as_array())
        .map(|f| {
            f.iter()
                .filter_map(|x| x.as_str())
                .filter(|p| {
                    !Path::new(p)
                        .extension()
                        .is_some_and(|e| e == "rlib" || e == "rmeta" || e == "d")
                })
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// `path` relative to the node's target directory `target`, or to the
/// fixed path a sandboxed job sees it at. `None` for a path outside both or
/// one with `.` or `..`.
pub fn relative(path: &str, target: &str) -> Option<String> {
    let roots = [target, crate::sandbox::FIXED_TARGET];
    let rest = roots.iter().filter(|r| !r.is_empty()).find_map(|r| {
        path.strip_prefix(r.trim_end_matches('/'))?
            .strip_prefix('/')
    })?;
    let p = Path::new(rest);
    (!rest.is_empty() && p.components().all(|c| matches!(c, Component::Normal(_))))
        .then(|| rest.to_string())
}

/// The local target directory for a cargo job run from `cwd` in the
/// repository at `top`: `CARGO_TARGET_DIR` (`target_env`, relative to
/// `cwd`), else `target` beside the nearest `Cargo.lock` from `cwd` up to
/// `top`, else beside the nearest `Cargo.toml` with a `[workspace]`, else
/// beside the nearest `Cargo.toml`, else under `top`.
pub fn local_target(cwd: &Path, top: &Path, target_env: Option<&str>) -> PathBuf {
    if let Some(t) = target_env.filter(|t| !t.is_empty()) {
        return cwd.join(t);
    }
    let ups: Vec<&Path> = cwd.ancestors().take_while(|d| d.starts_with(top)).collect();
    let workspace = |d: &&&Path| {
        std::fs::read_to_string(d.join("Cargo.toml"))
            .is_ok_and(|s| s.lines().any(|l| l.trim() == "[workspace]"))
    };
    ups.iter()
        .find(|d| d.join("Cargo.lock").is_file())
        .or_else(|| ups.iter().find(workspace))
        .or_else(|| ups.iter().find(|d| d.join("Cargo.toml").is_file()))
        .map_or_else(|| top.join("target"), |d| d.join("target"))
}

/// What [`prune`] removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pruned {
    /// Files removed.
    pub files: usize,
    /// Their bytes.
    pub bytes: u64,
}

/// Digits in the hash cargo puts in a unit's file name.
const HASH_LEN: usize = 16;

/// `name` read as `<stem>-<16 lowercase hex>`, optionally followed by an
/// extension (`.d`, `.dwp`, `.pdb`, …): the stem and the hash. Cargo writes
/// `-` in a target's name as `_`, so the first `-` that such a hash follows
/// ends the stem.
fn hashed(name: &str) -> Option<(&str, &str)> {
    let b = name.as_bytes();
    name.match_indices('-').find_map(|(i, _)| {
        let h = b.get(i + 1..i + 1 + HASH_LEN)?;
        let rest = &b[i + 1 + HASH_LEN..];
        (i > 0 && is_hash(h) && (rest.is_empty() || rest[0] == b'.'))
            .then(|| (&name[..i], &name[i + 1..i + 1 + HASH_LEN]))
    })
}

/// `b` is a hash as cargo writes it: 16 lowercase hex digits.
fn is_hash(b: &[u8]) -> bool {
    b.len() == HASH_LEN && b.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

/// Where the older copies of a product lie, from the directory (relative
/// to the target directory) it was copied to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Scope {
    /// That directory (`<profile>/deps/`, the profile directory).
    Dir(PathBuf),
    /// cargo 1.100's build units, `<…>/build/<pkg>/<hash>/<rest>`: `rest`
    /// in every unit directory of the package (`<…>/build/<pkg>`).
    Units { pkg: PathBuf, rest: PathBuf },
}

impl Scope {
    fn of(dir: &Path) -> Self {
        let c: Vec<&std::ffi::OsStr> = dir.iter().collect();
        (2..c.len())
            .rev()
            .find(|&k| c[k - 2] == "build" && is_hash(c[k].as_encoded_bytes()))
            .map_or_else(
                || Self::Dir(dir.to_path_buf()),
                |k| Self::Units {
                    pkg: c[..k].iter().collect(),
                    rest: c[k + 1..].iter().collect(),
                },
            )
    }

    /// The directories under `local` to look in, each with the unit
    /// directory it lies in (none for [`Scope::Dir`]). A unit directory
    /// that is a symlink is not followed.
    fn dirs(&self, local: &Path) -> Vec<(PathBuf, Option<PathBuf>)> {
        match self {
            Self::Dir(d) => vec![(local.join(d), None)],
            Self::Units { pkg, rest } => std::fs::read_dir(local.join(pkg))
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter(|e| {
                    is_hash(e.file_name().as_encoded_bytes())
                        && e.file_type().is_ok_and(|t| t.is_dir())
                })
                .map(|e| {
                    let unit = e.path();
                    let dir = if rest.as_os_str().is_empty() {
                        unit.clone()
                    } else {
                        unit.join(rest)
                    };
                    (dir, Some(unit))
                })
                .collect(),
        }
    }
}

/// Removes, beside the products just copied to `local` (`rels`, relative
/// to it), the files they supersede: in each directory a product was copied
/// to, every file named `<stem>-<16 lowercase hex>[.<ext>]` for a stem
/// copied there whose hash is none of the hashes copied there with that
/// stem. With cargo 1.100's layout a product lies in a unit directory of
/// its own, `<profile>/build/<pkg>/<hash>/out/`, and its older copies in
/// the other unit directories of the package: there the same place of every
/// unit directory counts as the directory, and a unit directory this left
/// empty is removed. A product that is not in `local` removes nothing; no
/// other directory is removed. Each rebuild of a test target writes it
/// under a new hash, so without this the old copies pile up. Errors leave
/// the file in place.
pub fn prune(local: &Path, rels: &[String]) -> Pruned {
    use std::collections::{BTreeMap, BTreeSet};
    let mut kept: BTreeMap<(Scope, String), BTreeSet<String>> = BTreeMap::new();
    for r in rels {
        let p = Path::new(r);
        let (Some(dir), Some(name)) = (p.parent(), p.file_name().and_then(|n| n.to_str())) else {
            continue;
        };
        let Some((stem, hash)) = hashed(name) else {
            continue;
        };
        if !std::fs::symlink_metadata(local.join(p)).is_ok_and(|m| m.is_file()) {
            continue;
        }
        kept.entry((Scope::of(dir), stem.to_string()))
            .or_default()
            .insert(hash.to_string());
    }
    let mut out = Pruned::default();
    for ((scope, stem), hashes) in &kept {
        for (dir, unit) in scope.dirs(local) {
            let removed = remove_older(&dir, stem, hashes, &mut out);
            if let Some(unit) = unit.filter(|_| removed) {
                // Up from the emptied directory to the unit directory; the
                // first that is not empty ends it.
                for d in dir.ancestors().take_while(|d| d.starts_with(&unit)) {
                    if std::fs::remove_dir(d).is_err() {
                        break;
                    }
                }
            }
        }
    }
    out
}

/// Removes from `dir` every file `<stem>-<hash>[.<ext>]` whose hash is not
/// in `hashes`, counting it in `out`; whether one was removed.
fn remove_older(
    dir: &Path,
    stem: &str,
    hashes: &std::collections::BTreeSet<String>,
    out: &mut Pruned,
) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut removed = false;
    for e in entries.filter_map(Result::ok) {
        let name = e.file_name();
        let Some((s, h)) = name.to_str().and_then(hashed) else {
            continue;
        };
        if s != stem || hashes.contains(h) {
            continue;
        }
        let path = e.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            out.files += 1;
            out.bytes += meta.len();
            removed = true;
        }
    }
    removed
}

/// After `--fetch <path>` (relative to the repository root `top`) copied a
/// file under `target/`, removes the local files it supersedes there
/// ([`prune`]). Any other path removes nothing.
pub fn prune_fetched(top: &Path, path: &str) -> Pruned {
    match path.strip_prefix("target/") {
        Some(rel) if !rel.is_empty() => prune(&top.join("target"), &[rel.to_string()]),
        _ => Pruned::default(),
    }
}

/// What one fetch of products did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    /// Paths fetched.
    pub count: usize,
    /// Bytes rsync received.
    pub bytes: u64,
    /// Wall time of every rsync together.
    pub elapsed: Duration,
    /// Superseded files removed after the copy.
    pub pruned: Pruned,
}

impl Fetched {
    /// The line the job's caller sees on stderr.
    pub fn line(&self) -> String {
        let mut line = format!(
            "slot: fetched {} artifact{}, {:.1} MB, in {:.1} s",
            self.count,
            if self.count == 1 { "" } else { "s" },
            self.bytes as f64 / 1e6,
            self.elapsed.as_secs_f64()
        );
        line.push_str(&self.pruned.suffix());
        line
    }
}

impl Pruned {
    /// What a fetch line adds for the files removed: nothing when none was.
    pub fn suffix(&self) -> String {
        let mut s = String::new();
        if self.files > 0 {
            let _ = write!(
                s,
                "; removed {} superseded file{}, {:.1} MB",
                self.files,
                if self.files == 1 { "" } else { "s" },
                self.bytes as f64 / 1e6
            );
        }
        s
    }
}

/// `Total bytes received: 1,234` of rsync's `--stats`.
fn bytes_received(out: &str) -> Option<u64> {
    out.lines()
        .find_map(|l| l.trim().strip_prefix("Total bytes received:"))
        .map(|v| v.chars().filter(char::is_ascii_digit).collect::<String>())
        .and_then(|d| d.parse().ok())
}

/// Where one fetch reads and writes.
#[derive(Debug, Clone, Copy)]
pub struct Source<'a> {
    /// ssh host.
    pub host: &'a str,
    /// ssh command and options.
    pub ssh: &'a [String],
    /// The directory on the host the paths are relative to: the job's
    /// target directory, or for a go job's output its tree.
    pub target: &'a str,
}

/// Runs `rsync`, bounded like a sync; how it ended and what it printed on
/// stdout.
pub(crate) fn bounded(
    mut rsync: Command,
    bounds: &crate::sync::Bounds,
) -> Result<(ExitStatus, String)> {
    rsync
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    let mut child = rsync.spawn().map_err(|e| anyhow!("rsync: {e}"))?;
    let mut out = child.stdout.take().ok_or_else(|| anyhow!("rsync stdout"))?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let st = crate::sync::watch(
        &mut child,
        Some(bounds.stall),
        Instant::now() + bounds.limit,
        bounds.limit,
    );
    let out = reader.join().unwrap_or_default();
    let st = st.map_err(|stop| anyhow!("rsync killed: {stop}"))?;
    Ok((st, out))
}

/// One rsync of `rels` from `src` into `local`; the bytes it received.
/// `--relative` sends the directories on each path too: one that is a
/// symlink in `local` is replaced by a directory (rsync 3.5 refuses
/// to write through it even with `--keep-dirlinks`), so a caller whose
/// paths may cross one passes `local` resolved and `rels` without
/// directories ([`GoProduct::split`]).
fn rsync(
    src: &Source<'_>,
    rels: &[String],
    local: &Path,
    bounds: &crate::sync::Bounds,
) -> Result<u64> {
    let mut rsync = Command::new("rsync");
    rsync
        .args(["-a", "--relative", "--mkpath", "--stats", "-e"])
        .arg(src.ssh.join(" "));
    for r in rels {
        rsync.arg(format!(
            "{}:{}/./{r}",
            src.host,
            src.target.trim_end_matches('/')
        ));
    }
    rsync.arg(format!("{}/", local.display()));
    let (st, out) = bounded(rsync, bounds)?;
    // A file of a fetched directory that vanished on the node while rsync
    // read it is gone there: the rest arrived.
    if !st.success() && st.code() != Some(crate::sync::RSYNC_VANISHED) {
        bail!("rsync exited with {st}");
    }
    Ok(bytes_received(&out).unwrap_or(0))
}

/// Copies `rels` (relative to the job's target directory) from `src` into
/// `local`, keeping their relative paths, modes and mtimes, in one rsync per
/// [`BATCH`] paths. A batch that fails is copied again one path per rsync:
/// the `slot shell` of an older server admits a fetch of one path only.
/// Each rsync is bounded like a sync.
pub fn fetch(
    src: &Source<'_>,
    rels: &[String],
    local: &Path,
    bounds: &crate::sync::Bounds,
) -> Result<Fetched> {
    let t0 = Instant::now();
    let mut bytes = 0;
    for batch in rels.chunks(BATCH) {
        bytes += match rsync(src, batch, local, bounds) {
            Ok(b) => b,
            Err(e) if batch.len() == 1 => return Err(e),
            Err(_) => {
                let mut sum = 0;
                for r in batch {
                    sum += rsync(src, std::slice::from_ref(r), local, bounds)?;
                }
                sum
            }
        };
    }
    Ok(Fetched {
        count: rels.len(),
        bytes,
        elapsed: t0.elapsed(),
        pruned: Pruned::default(),
    })
}

/// Flags of `go build` and `go test` that take their value as the next
/// word. Any other flag is a switch or carries its value after `=`.
const GO_VALUE_FLAGS: &[&str] = &[
    "C",
    "asmflags",
    "bench",
    "benchtime",
    "blockprofile",
    "blockprofilerate",
    "buildmode",
    "compiler",
    "count",
    "covermode",
    "coverpkg",
    "coverprofile",
    "cpu",
    "cpuprofile",
    "exec",
    "fuzz",
    "fuzzminimizetime",
    "fuzztime",
    "gccgoflags",
    "gcflags",
    "installsuffix",
    "ldflags",
    "list",
    "memprofile",
    "memprofilerate",
    "mod",
    "modfile",
    "mutexprofile",
    "mutexprofilefraction",
    "o",
    "outputdir",
    "overlay",
    "p",
    "parallel",
    "pgo",
    "pkgdir",
    "run",
    "shuffle",
    "skip",
    "tags",
    "timeout",
    "toolexec",
    "trace",
    "vet",
];

/// What a go command line says of the file it builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoOutput {
    /// `-C <dir>`: the go command changes to it first and reads `-o` from
    /// there.
    pub chdir: Option<String>,
    /// The value of `-o`.
    pub path: String,
}

/// The output `argv` names: `-o <path>` or `-o=<path>` of a `go build`, or
/// of a `go test` with `-c` (without it the test also runs, and its command
/// stays as it is). `None` for any other command, `go run` and `go vet`
/// among them. `go build` reads no flag after its first package, `go test`
/// none after `-args`; the last `-o` wins, as in the go command.
pub fn go_output(argv: &[String]) -> Option<GoOutput> {
    let name = Path::new(argv.first()?).file_name()?.to_str()?;
    if name != "go" {
        return None;
    }
    let test = match argv.get(1)?.as_str() {
        "build" => false,
        "test" => true,
        _ => return None,
    };
    let (mut chdir, mut out, mut compiles) = (None, None, !test);
    let mut it = argv[2..].iter();
    while let Some(a) = it.next() {
        let flag = a
            .strip_prefix("--")
            .or_else(|| a.strip_prefix('-'))
            .filter(|f| !f.is_empty());
        let Some(flag) = flag else {
            // A package or a file, or `--`.
            if test && a != "--" {
                continue;
            }
            break;
        };
        let (name, inline) = match flag.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (flag, None),
        };
        let name = name.strip_prefix("test.").unwrap_or(name);
        let mut value = || inline.map(String::from).or_else(|| it.next().cloned());
        match name {
            "args" if test => break,
            "o" => out = value(),
            "C" => chdir = value(),
            "c" if test => {
                compiles =
                    inline.is_none_or(|v| matches!(v, "1" | "t" | "T" | "true" | "TRUE" | "True"));
            }
            n if GO_VALUE_FLAGS.contains(&n) => drop(value()),
            _ => {}
        }
    }
    let path = out.filter(|p| !p.is_empty())?;
    compiles.then_some(GoOutput { chdir, path })
}

/// A go job's output in the client's tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoProduct {
    /// Its path relative to the tree; empty for the tree itself.
    pub rel: String,
    /// `-o` ends in `/`: a directory, which the go command makes.
    pub dir: bool,
}

impl GoOutput {
    /// Where the output lies in the tree at `top` for a job run from `cwd`:
    /// a relative `-o` is read against `cwd` (after `-C`). `None` for a path
    /// outside the tree, and for an absolute one unless the tree keeps its
    /// own path on the node (`same_path`): elsewhere the node's tree is at
    /// another path, and an absolute path names no file of it.
    pub fn product(&self, cwd: &Path, top: &Path, same_path: bool) -> Option<GoProduct> {
        let mut at = cwd.to_path_buf();
        for part in self.chdir.iter().chain(std::iter::once(&self.path)) {
            if Path::new(part).is_absolute() && !same_path {
                return None;
            }
            at.push(part);
        }
        let mut plain = PathBuf::new();
        for c in at.components() {
            match c {
                Component::ParentDir => {
                    plain.pop();
                }
                Component::CurDir => {}
                c => plain.push(c),
            }
        }
        let rel = plain.strip_prefix(top).ok()?.to_str()?;
        // The tree itself (`-o .` at its top) is a directory.
        Some(GoProduct {
            rel: rel.to_string(),
            dir: rel.is_empty() || self.path.ends_with('/'),
        })
    }
}

impl GoProduct {
    /// The directory the files to copy lie in, relative to the tree (empty:
    /// the tree), and their names: for the one file (`written` is `None`)
    /// its parent and its name, for a directory itself and `written`. The
    /// copy goes into that directory resolved on the client's side, so a
    /// directory on the path that is a symlink there stays one.
    pub fn split(&self, written: Option<Vec<String>>) -> (String, Vec<String>) {
        let rel = self.rel.trim_end_matches('/');
        match written {
            Some(names) => (rel.to_string(), names),
            None => match rel.rsplit_once('/') {
                Some((dir, name)) => (dir.to_string(), vec![name.to_string()]),
                None => (String::new(), vec![rel.to_string()]),
            },
        }
    }

    /// Its path for a message: `.` for the tree itself.
    pub fn shown(&self) -> &str {
        if self.rel.is_empty() { "." } else { &self.rel }
    }
}

/// One entry of a directory on the node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// File name.
    pub name: String,
    /// Bytes.
    pub size: u64,
    /// Modification time as rsync prints it, to the second, in this
    /// machine's time zone: compared with another listing, never read.
    pub mtime: String,
    /// A regular file.
    pub file: bool,
}

/// What a path on the node is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listing {
    /// A directory with these entries.
    Dir(Vec<Entry>),
    /// No directory: a file, or nothing.
    Absent,
    /// The listing did not work; why.
    Failed(String),
}

/// One line of rsync's listing: `-rwxr-xr-x  1,234 2026/11/26 13:14:10 name`.
fn entry(line: &str) -> Option<Entry> {
    let mut rest = line;
    let mut field = || {
        let (f, r) = rest.trim_start_matches(' ').split_once(' ')?;
        rest = r;
        Some(f)
    };
    let (kind, size, date, time) = (field()?, field()?, field()?, field()?);
    let size = size
        .chars()
        .filter(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()?;
    (!rest.is_empty() && rest != ".").then(|| Entry {
        name: rest.to_string(),
        size,
        mtime: format!("{date} {time}"),
        file: kind.starts_with('-'),
    })
}

/// The entries of rsync's listing `out`, without the directory itself.
pub fn entries(out: &str) -> Vec<Entry> {
    out.lines().filter_map(entry).collect()
}

/// rsync's exit status for a source it cannot read: a missing path, or one
/// that is no directory.
pub const RSYNC_PARTIAL: i32 = 23;

/// Lists the directory `rel` below `src` on the node (empty: `src` itself),
/// not its subdirectories: one rsync with no destination, which `slot
/// shell` admits as a fetch. Bounded like a sync; rsync's own error lines
/// are not shown.
pub fn list(src: &Source<'_>, rel: &str, bounds: &crate::sync::Bounds) -> Listing {
    let mut dir = format!("{}/", src.target.trim_end_matches('/'));
    if !rel.is_empty() {
        dir.push_str(rel.trim_end_matches('/'));
        dir.push('/');
    }
    let mut rsync = Command::new("rsync");
    rsync
        .args(["-d", "-e"])
        .arg(src.ssh.join(" "))
        .arg(format!("{}:{dir}", src.host))
        .stderr(Stdio::null());
    match bounded(rsync, bounds) {
        Ok((st, out)) if st.success() => Listing::Dir(entries(&out)),
        Ok((st, _)) if st.code() == Some(RSYNC_PARTIAL) => Listing::Absent,
        Ok((st, _)) => Listing::Failed(format!("rsync exited with {st}")),
        Err(e) => Listing::Failed(format!("{e:#}")),
    }
}

/// The files of a directory a job wrote, from its listing `before` the job
/// and `after` it: each regular file that is new, or whose size or
/// modification time changed. A file the job wrote again with the same
/// size within the second of its earlier time reads as not written.
pub fn written(before: &[Entry], after: &[Entry]) -> Vec<String> {
    after
        .iter()
        .filter(|a| a.file && !before.contains(a))
        .map(|a| a.name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn a_build_gets_the_json_format_after_its_subcommand() {
        let p = plan(&v(&["cargo", "+nightly", "--locked", "build", "-p", "x"])).unwrap();
        assert_eq!(
            p.argv,
            v(&["cargo", "+nightly", "--locked", "build", FORMAT, "-p", "x"])
        );
        assert!(p.strip);
        assert_eq!(p.when, When::Success);
        let p = plan(&v(&[
            "/usr/bin/cargo",
            "-C",
            "sub",
            "t",
            "--no-run",
            "--",
            "--nocapture",
        ]))
        .unwrap();
        assert_eq!(
            p.argv,
            v(&[
                "/usr/bin/cargo",
                "-C",
                "sub",
                "t",
                FORMAT,
                "--no-run",
                "--",
                "--nocapture"
            ])
        );
        assert_eq!(p.when, When::AnyExit);
    }

    #[test]
    fn a_callers_format_decides() {
        let json = v(&[
            "cargo",
            "build",
            "--message-format",
            "json-diagnostic-short",
        ]);
        assert_eq!(
            plan(&json),
            Some(Plan {
                argv: json.clone(),
                strip: false,
                when: When::Success
            })
        );
        assert!(plan(&v(&["cargo", "build", "--message-format=short"])).is_none());
        let after = v(&["cargo", "test", "--no-run", "--", "--message-format=short"]);
        assert!(plan(&after).unwrap().strip, "a test binary's argument");
    }

    #[test]
    fn a_test_or_bench_run_brings_back_only_what_no_run_built() {
        for argv in [
            &["cargo", "test"][..],
            &["cargo", "t", "-p", "x"],
            &["cargo", "bench"],
            &["cargo", "test", "--", "--no-run"],
            &["cargo", "test", "--message-format=json"],
        ] {
            assert!(plan(&v(argv)).is_none(), "{argv:?}");
        }
        let p = plan(&v(&["cargo", "test", "--no-run", "-p", "x"])).unwrap();
        assert_eq!(p.argv, v(&["cargo", "test", FORMAT, "--no-run", "-p", "x"]));
        assert_eq!(p.when, When::AnyExit);
        assert!(plan(&v(&["cargo", "bench", "--no-run"])).is_some());
    }

    #[test]
    fn other_commands_bring_nothing_back() {
        for argv in [
            &["cargo", "check"][..],
            &["cargo", "clippy"],
            &["cargo", "run"],
            &["cargo", "--version"],
            &["cargo-nextest", "nextest", "run"],
            &["make", "build"],
        ] {
            assert!(plan(&v(argv)).is_none(), "{argv:?}");
        }
    }

    const BIN: &str = r#"{"reason":"compiler-artifact","package_id":"path+file:///n/ws/abc#tiny@0.1.0","target":{"kind":["bin"],"name":"tiny"},"filenames":["/n/cache/target/abc/debug/tiny"],"executable":"/n/cache/target/abc/debug/tiny","fresh":false}"#;
    const LIB: &str = r#"{"reason":"compiler-artifact","package_id":"tiny 0.1.0 (path+file:///n/ws/abc)","target":{"kind":["cdylib","rlib"],"name":"tiny"},"filenames":["/n/cache/target/abc/debug/libtiny.so","/n/cache/target/abc/debug/libtiny.rlib"],"executable":null,"fresh":true}"#;
    const DEP: &str = r#"{"reason":"compiler-artifact","package_id":"registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0","target":{"kind":["bin"],"name":"x"},"filenames":["/n/cache/target/abc/debug/x"],"executable":"/n/cache/target/abc/debug/x","fresh":false}"#;
    const BUILD_RS: &str = r#"{"reason":"compiler-artifact","package_id":"path+file:///n/ws/abc#tiny@0.1.0","target":{"kind":["custom-build"],"name":"build-script-build"},"filenames":["/n/cache/target/abc/debug/build/tiny-1/build-script-build"],"executable":null,"fresh":false}"#;

    #[test]
    fn the_collector_keeps_own_products_and_strips_its_lines() {
        let mut c = Collector::new(true);
        let mut out = Vec::new();
        let stream = format!(
            "running 1 test\n{BIN}\n{LIB}\n{DEP}\n{BUILD_RS}\n{{\"reason\":\"build-finished\",\"success\":true}}\n{{\"not\":1}}\ntail"
        );
        for chunk in stream.as_bytes().chunks(7) {
            out.extend(c.push(chunk));
        }
        out.extend(c.finish());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "running 1 test\n{\"not\":1}\ntail"
        );
        assert_eq!(
            c.paths(),
            [
                "/n/cache/target/abc/debug/tiny",
                "/n/cache/target/abc/debug/libtiny.so"
            ]
        );
        let mut keep = Collector::new(false);
        let out = keep.push(format!("{BIN}\n{BIN}\n").as_bytes());
        assert_eq!(out.len(), 2 * (BIN.len() + 1), "the caller's own JSON");
        assert_eq!(keep.paths().len(), 1, "each path once");
    }

    #[test]
    fn paths_map_from_the_node_target_dir_only() {
        let t = "/n/cache/target/abc";
        assert_eq!(
            relative("/n/cache/target/abc/debug/deps/it-1f", t).as_deref(),
            Some("debug/deps/it-1f")
        );
        assert_eq!(
            relative("/work/target/release/tiny", t).as_deref(),
            Some("release/tiny")
        );
        for bad in [
            "/n/cache/target/abcd/debug/x",
            "/n/cache/target/abc",
            "/n/cache/target/abc/../x",
            "/n/ws/abc/target/debug/x",
        ] {
            assert_eq!(relative(bad, t), None, "{bad}");
        }
    }

    #[test]
    fn the_local_target_dir_is_beside_the_lock_file() {
        let d = tempfile::tempdir().unwrap();
        let top = d.path();
        let sub = top.join("rust/crates/a/src");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(local_target(&sub, top, None), top.join("target"));
        std::fs::write(top.join("rust/crates/a/Cargo.toml"), "[package]\n").unwrap();
        assert_eq!(
            local_target(&sub, top, None),
            top.join("rust/crates/a/target")
        );
        std::fs::write(top.join("rust/Cargo.toml"), "[workspace]\n").unwrap();
        assert_eq!(local_target(&sub, top, None), top.join("rust/target"));
        std::fs::write(top.join("Cargo.lock"), "").unwrap();
        assert_eq!(local_target(&sub, top, None), top.join("target"));
        assert_eq!(local_target(&sub, top, Some("/t")), PathBuf::from("/t"));
        assert_eq!(local_target(&sub, top, Some("out")), sub.join("out"));
    }

    fn go(cmd: &str) -> Option<(Option<String>, String)> {
        let argv: Vec<String> = cmd.split_whitespace().map(String::from).collect();
        go_output(&argv).map(|o| (o.chdir, o.path))
    }

    #[test]
    fn a_go_build_and_a_compiled_go_test_name_their_output() {
        let out = |p: &str| Some((None, p.to_string()));
        for (cmd, want) in [
            ("go build -o target/x/tool ./cmd/tool", out("target/x/tool")),
            ("/usr/local/go/bin/go build -o=bin/ ./...", out("bin/")),
            ("go build --o bin/tool .", out("bin/tool")),
            ("go build -v -tags a,b -ldflags -s -o x ./cmd", out("x")),
            ("go build -o first -o=last .", out("last")),
            ("go build -trimpath -o x", out("x")),
            ("go test -c -o pkg.test ./pkg", out("pkg.test")),
            ("go test ./pkg -c -run Slow -o=pkg.test", out("pkg.test")),
            ("go test -c=true -o t ./pkg", out("t")),
            ("go test -test.run X -c -o t", out("t")),
            (
                "go build -C sub -o out/tool .",
                Some((Some("sub".into()), "out/tool".into())),
            ),
        ] {
            assert_eq!(go(cmd), want, "{cmd}");
        }
    }

    #[test]
    fn other_go_commands_name_no_output() {
        for cmd in [
            "go build ./...",
            "go build ./cmd/tool -o x",
            "go build -ldflags -o x",
            "go build -o",
            "go build -o= .",
            "go build -- -o x",
            "go run ./cmd/tool -o x",
            "go vet -o x ./...",
            "go install -o x ./...",
            "go test -o x ./...",
            "go test -c=false -o x ./...",
            "go test ./... -args -c -o x",
            "go test -run -c -o x ./...",
            "go",
            "gofmt -o x",
            "gotestsum -o x",
            "cargo build -o x",
        ] {
            assert_eq!(go(cmd), None, "{cmd}");
        }
    }

    #[test]
    fn a_go_output_is_read_against_the_working_directory_and_stays_in_the_tree() {
        let top = Path::new("/h/repo");
        let at = |chdir: Option<&str>, path: &str, cwd: &str, same_path: bool| {
            GoOutput {
                chdir: chdir.map(String::from),
                path: path.to_string(),
            }
            .product(Path::new(cwd), top, same_path)
            .map(|p| (p.rel, p.dir))
        };
        let file = |rel: &str| Some((rel.to_string(), false));
        assert_eq!(
            at(None, "target/x/tool", "/h/repo", false),
            file("target/x/tool")
        );
        assert_eq!(
            at(None, "../out/tool", "/h/repo/cmd", false),
            file("out/tool")
        );
        assert_eq!(at(None, "./a/../b", "/h/repo/cmd", false), file("cmd/b"));
        assert_eq!(
            at(Some("cmd"), "out/tool", "/h/repo", false),
            file("cmd/out/tool")
        );
        assert_eq!(
            at(None, "bin/", "/h/repo", false),
            Some(("bin".to_string(), true))
        );
        // The copy goes into the directory of the file, or the directory.
        let p = |rel: &str, dir: bool| GoProduct {
            rel: rel.to_string(),
            dir,
        };
        assert_eq!(
            p("target/x/tool", false).split(None),
            ("target/x".to_string(), v(&["tool"]))
        );
        assert_eq!(p("tool", false).split(None), (String::new(), v(&["tool"])));
        assert_eq!(
            p("out/bin", true).split(Some(v(&["a", "b"]))),
            ("out/bin".to_string(), v(&["a", "b"]))
        );
        assert_eq!(
            p("", true).split(Some(v(&["a"]))),
            (String::new(), v(&["a"]))
        );
        // The tree itself is a directory like any other: `-o .` at the top.
        let top_dir = Some((String::new(), true));
        assert_eq!(at(None, ".", "/h/repo", false), top_dir);
        assert_eq!(at(None, "./", "/h/repo", false), top_dir);
        assert_eq!(at(None, "..", "/h/repo/cmd", false), top_dir);
        assert_eq!(at(None, "/h/repo", "/h/repo/cmd", true), top_dir);
        // Outside the tree.
        for (path, cwd) in [
            ("../tool", "/h/repo"),
            ("../../repo2/tool", "/h/repo/cmd"),
            ("..", "/h/repo"),
            ("/dev/null", "/h/repo"),
            ("/h/repo2/tool", "/h/repo"),
        ] {
            assert_eq!(at(None, path, cwd, true), None, "{path} from {cwd}");
        }
        assert_eq!(at(Some("/h/other"), "tool", "/h/repo", true), None);
        // An absolute path names a file of the node's tree only when the
        // tree keeps its path there.
        assert_eq!(at(None, "/h/repo/out/tool", "/h/repo", false), None);
        assert_eq!(
            at(None, "/h/repo/out/tool", "/h/repo/cmd", true),
            file("out/tool")
        );
        assert_eq!(at(Some("/h/repo/cmd"), "tool", "/h/repo", false), None);
        assert_eq!(
            at(Some("/h/repo/cmd"), "tool", "/h/repo", true),
            file("cmd/tool")
        );
    }

    const LISTING: &str = "\
drwxr-xr-x          4,096 2026/11/26 13:14:10 .
-rwxr-xr-x      2,345,678 2026/11/26 13:14:10 tool
-rw-r--r--              3 2026/11/25 09:00:01 b c
drwxr-xr-x          4,096 2026/11/26 13:14:09 sub
lrwxrwxrwx              4 2026/11/26 13:14:08 link -> tool
";

    #[test]
    fn a_listing_names_each_entry_with_its_size_and_time() {
        let got = entries(LISTING);
        let names: Vec<(&str, u64, bool)> = got
            .iter()
            .map(|e| (e.name.as_str(), e.size, e.file))
            .collect();
        assert_eq!(
            names,
            [
                ("tool", 2_345_678, true),
                ("b c", 3, true),
                ("sub", 4096, false),
                ("link -> tool", 4, false)
            ]
        );
        assert_eq!(got[0].mtime, "2026/11/26 13:14:10");
        assert_eq!(entries("rsync: something else\n\n"), Vec::new());
    }

    #[test]
    fn the_files_a_job_wrote_are_the_new_and_the_changed_ones() {
        let before = entries(LISTING);
        assert_eq!(written(&before, &before), Vec::<String>::new());
        let after = entries(
            "\
drwxr-xr-x          4,096 2026/11/26 13:20:00 .
-rwxr-xr-x      2,345,678 2026/11/26 13:20:00 tool
-rw-r--r--              4 2026/11/25 09:00:01 b c
-rwxr-xr-x             10 2026/11/26 13:20:00 new
drwxr-xr-x          4,096 2026/11/26 13:20:00 sub
drwxr-xr-x          4,096 2026/11/26 13:20:00 made
lrwxrwxrwx              4 2026/11/26 13:20:00 link -> tool
",
        );
        assert_eq!(
            written(&before, &after),
            ["tool", "b c", "new"],
            "a later time, another size, a new file; no directory, no link"
        );
        assert_eq!(written(&[], &after), ["tool", "b c", "new"]);
    }

    const H1: &str = "0123456789abcdef";
    const H2: &str = "fedcba9876543210";
    const H3: &str = "00112233445566ff";

    /// Files under `dir`, relative, sorted.
    fn files(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut todo = vec![dir.to_path_buf()];
        while let Some(d) = todo.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                let rel = p.strip_prefix(dir).unwrap().to_string_lossy().into_owned();
                if p.is_dir() {
                    out.push(format!("{rel}/"));
                    todo.push(p);
                } else {
                    out.push(rel);
                }
            }
        }
        out.sort();
        out
    }

    fn put(root: &Path, rel: &str, len: usize) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![0u8; len]).unwrap();
    }

    #[test]
    fn a_second_copy_of_a_rebuilt_test_target_leaves_one_binary() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path();
        // First copy-back: the test binary under its first hash.
        let first = vec![format!("debug/deps/it-{H1}")];
        put(t, &first[0], 100);
        assert_eq!(prune(t, &first), Pruned::default(), "nothing older yet");
        // A local build left its dep-info beside it.
        put(t, &format!("debug/deps/it-{H1}.d"), 10);
        // Second copy-back: the same target under a new hash.
        let second = vec![format!("debug/deps/it-{H2}")];
        put(t, &second[0], 200);
        assert_eq!(
            prune(t, &second),
            Pruned {
                files: 2,
                bytes: 110
            }
        );
        assert_eq!(
            files(t),
            ["debug/", "debug/deps/", &format!("debug/deps/it-{H2}")]
        );
    }

    #[test]
    fn pruning_touches_only_older_hashes_of_a_stem_just_copied() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path();
        let keep = [
            // Copied now: a unit-test binary and an integration test of the
            // same name, both live; and an unhashed binary.
            format!("debug/deps/tiny-{H1}"),
            format!("debug/deps/tiny-{H2}"),
            "debug/tiny".to_string(),
        ];
        for k in &keep {
            put(t, k, 1);
        }
        let left = [
            // The new hash's own sibling file.
            format!("debug/deps/tiny-{H1}.d"),
            // Other stems, and names that are not `<stem>-<16 hex>`.
            format!("debug/deps/tiny_more-{H3}"),
            format!("debug/deps/libtiny-{H3}.rlib"),
            format!("debug/deps/tiny-{}", H3.to_uppercase()),
            format!("debug/deps/tiny-{}", &H3[..15]),
            format!("debug/deps/tiny-{H3}-x"),
            format!("debug/deps/tiny-{H3}0"),
            // An older hash of the unhashed binary's name.
            format!("debug/tiny-{H3}"),
            // The same stem in another directory.
            format!("release/deps/tiny-{H3}"),
        ];
        for l in &left {
            put(t, l, 1);
        }
        // A directory under an older hash's name stays.
        std::fs::create_dir_all(t.join(format!("debug/deps/tiny-{H3}.dir"))).unwrap();
        let gone = [
            format!("debug/deps/tiny-{H3}"),
            format!("debug/deps/tiny-{H3}.d"),
            format!("debug/deps/tiny-{H3}.dwp"),
        ];
        for g in &gone {
            put(t, g, 7);
        }
        assert_eq!(
            prune(t, &keep),
            Pruned {
                files: 3,
                bytes: 21
            }
        );
        for k in keep.iter().chain(&left) {
            assert!(t.join(k).is_file(), "{k} kept");
        }
        assert!(t.join(format!("debug/deps/tiny-{H3}.dir")).is_dir());
        for g in &gone {
            assert!(!t.join(g).exists(), "{g} removed");
        }
    }

    /// cargo 1.100 builds each unit in a directory of its own,
    /// `<profile>/build/<pkg>/<hash>/out/` (#195): the older copy of a
    /// rebuilt test target lies in another directory than the new one.
    #[test]
    fn a_rebuilt_test_target_in_cargo_build_unit_directories_leaves_one_binary() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path();
        let unit = |h: &str| format!("debug/build/tiny/{h}/out");
        let first = vec![format!("{}/it-{H1}", unit(H1))];
        put(t, &first[0], 100);
        assert_eq!(prune(t, &first), Pruned::default(), "nothing older yet");
        put(t, &format!("{}/it-{H1}.d", unit(H1)), 10);
        // An older copy whose unit directory holds more than its `out/`.
        put(t, &format!("{}/it-{H3}", unit(H3)), 7);
        put(t, &format!("debug/build/tiny/{H3}/invoked.timestamp"), 1);
        let left = [
            // Another unit of the package, another package, another
            // profile, a build script's directory of the old layout, a
            // directory that is no unit's, and the old layout's `deps/`.
            format!("{}/libtiny-{H3}.rlib", unit("aaaaaaaaaaaaaaaa")),
            format!("debug/build/other/{H1}/out/it-{H1}"),
            format!("release/build/tiny/{H1}/out/it-{H1}"),
            format!("debug/build/tiny-{H1}/out/it-{H1}"),
            format!("debug/build/tiny/{}/out/it-{H1}", H1.to_uppercase()),
            format!("debug/deps/it-{H1}"),
        ];
        for l in &left {
            put(t, l, 1);
        }
        let second = vec![format!("{}/it-{H2}", unit(H2))];
        put(t, &second[0], 200);
        assert_eq!(
            prune(t, &second),
            Pruned {
                files: 3,
                bytes: 117
            }
        );
        let copies: Vec<String> = files(&t.join("debug/build/tiny"))
            .into_iter()
            .filter(|f| f.contains("/it-") && !f.ends_with('/'))
            .collect();
        assert_eq!(
            copies,
            [
                format!("{}/out/it-{H1}", H1.to_uppercase()),
                format!("{H2}/out/it-{H2}")
            ]
        );
        for l in left.iter().chain(&second) {
            assert!(t.join(l).is_file(), "{l} kept");
        }
        assert!(
            !t.join(format!("debug/build/tiny/{H1}")).exists(),
            "an emptied unit directory goes"
        );
        assert!(!t.join(unit(H3)).exists());
        assert!(
            t.join(format!("debug/build/tiny/{H3}/invoked.timestamp"))
                .is_file()
        );
    }

    #[test]
    fn a_fetched_file_under_target_removes_the_copies_it_supersedes() {
        let d = tempfile::tempdir().unwrap();
        let top = d.path();
        for h in [H1, H2] {
            put(top, &format!("target/debug/build/tiny/{h}/out/it-{h}"), 5);
            put(top, &format!("target/debug/deps/it-{h}"), 3);
            put(top, &format!("src/it-{h}"), 1);
        }
        let fetched = |p: &str| prune_fetched(top, p);
        assert_eq!(
            fetched(&format!("target/debug/build/tiny/{H2}/out/it-{H2}")),
            Pruned { files: 1, bytes: 5 }
        );
        assert!(!top.join(format!("target/debug/build/tiny/{H1}")).exists());
        assert_eq!(
            fetched(&format!("target/debug/deps/it-{H2}")),
            Pruned { files: 1, bytes: 3 }
        );
        assert!(!top.join(format!("target/debug/deps/it-{H1}")).exists());
        // Outside `target/`, and `target` itself, remove nothing.
        assert_eq!(fetched(&format!("src/it-{H2}")), Pruned::default());
        assert!(top.join(format!("src/it-{H1}")).is_file());
        assert_eq!(fetched("target"), Pruned::default());
        assert_eq!(fetched("target/"), Pruned::default());
    }

    #[test]
    fn a_product_that_did_not_arrive_removes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path();
        put(t, &format!("debug/deps/it-{H1}"), 1);
        let absent = vec![format!("debug/deps/it-{H2}")];
        assert_eq!(prune(t, &absent), Pruned::default());
        assert!(t.join(format!("debug/deps/it-{H1}")).is_file());
        assert_eq!(prune(&t.join("missing"), &absent), Pruned::default());
    }

    #[test]
    fn the_line_names_count_size_and_time() {
        let mut f = Fetched {
            count: 3,
            bytes: 12_345_678,
            elapsed: Duration::from_millis(2340),
            pruned: Pruned::default(),
        };
        assert_eq!(f.line(), "slot: fetched 3 artifacts, 12.3 MB, in 2.3 s");
        f.pruned = Pruned {
            files: 2,
            bytes: 45_600_000,
        };
        assert_eq!(
            f.line(),
            "slot: fetched 3 artifacts, 12.3 MB, in 2.3 s; removed 2 superseded files, 45.6 MB"
        );
        assert_eq!(
            bytes_received("Total bytes sent: 1\nTotal bytes received: 9,876\n"),
            Some(9876)
        );
    }
}

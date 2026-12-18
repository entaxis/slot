//! `cargo install --git`: the repository it installs from, and the git
//! sources of that repository's lock file, are fetched on this machine with
//! the job's checkout's own git settings, never on a node and never with
//! the account's git configuration.
//!
//! A job on a node. cargo there may hold no credential for the forge, so
//! before the tree is synced the client fetches here, with the same fetch
//! as the git sources of the checkout's lock files (`git_deps::prepare`,
//! with `git_deps::fetch_env` of the job's checkout), and copies the
//! database entries the node lacks (`git_deps::send`). The repository is
//! fetched through a scratch workspace whose dependencies are the crates
//! the command names, from that repository at the named revision
//! ([`scratch_manifest`]): `cargo fetch` there fetches it into the entry
//! `cargo install` uses and checks it out. `cargo metadata` lists no
//! dependency without a library, so that entry is the one cargo checked
//! the revision out of (`git_deps::checked_out`). With `--locked` the lock
//! file of the package's workspace in that checkout is read like a
//! checkout's own, and every `git+` source it names is fetched with
//! `--locked` and copied: a lock file holds the whole graph, so the source
//! of a dependency of a dependency is in it. cargo here runs in the job's
//! directory, with `--manifest-path`, so it reads the cargo configuration
//! and toolchain the install reads, never the fetched repository's.
//!
//! `cargo install --git` never locks its own source: cargo resolves the
//! revision again on every run, and finds it in its database without
//! asking the forge only when it is a commit id (`--rev` of at least 7 hex
//! digits) of a github.com repository (cargo's GitHub fast path). For a
//! tag, a branch, the default branch, or a repository on another host, it
//! fetches whatever its database holds, which fails on a node without a
//! credential: such a job does not leave ([`forge_asked`]). Without a lock
//! file cargo on the node resolves the package's dependencies again too,
//! as the scratch workspace did here, and each of its git sources must
//! pass the same rule.
//!
//! A job here (in this machine's pool, or a `cargo install --git` inside a
//! job, which the PATH shim hands to `slot`, and `slot` runs in that job):
//! cargo fetches itself, with the environment of that fetch for the job's
//! checkout ([`here_env`]), and slot prints which checkout's settings that
//! is ([`here_line`]).
//!
//! No target directory. cargo builds an install from a git repository in a
//! temporary directory of that one run unless something names a target
//! directory, and its freshness check holds only there. The repository's
//! workspace members are path packages of the checkout
//! (`$CARGO_HOME/git/checkouts/<repo>-<hash>/<short rev>/…`): a build
//! unit's name holds the member's path relative to the workspace root, the
//! same at every revision, and cargo compares no file below
//! `$CARGO_HOME/git` with what it built (`find_stale_file` takes them as
//! immutable). In a target directory that outlives the run, a member
//! compiled at one revision therefore counts as fresh at every other: the
//! next revision is compiled against it, or installed as the old binary,
//! and only a dependency that changed too makes the first of these an
//! error (cargo 1.99 and 1.100). So slot gives a `cargo install --git` no
//! target directory ([`without_target`]), on a node, in this machine's pool
//! and inside a job: not the tree's (the daemon's for a synced workspace, a
//! tree view's, a sandbox's) and not the environment's (`CARGO_TARGET_DIR`,
//! `CARGO_BUILD_TARGET_DIR`). No artifact of an install is kept from one
//! run to the next for that reason; the compile cache, which keys a compile
//! on what it reads, still serves them. A directory the command names
//! itself (`--target-dir`) stays the caller's.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use sha2::{Digest, Sha256};

use crate::git_deps::{self, DenyLists, Locks, Lookup, Pending, Source};
use crate::sync;

/// Start of the reason of a `cargo install --git` that does not leave this
/// machine for what its command asks.
pub const REASON_PREFIX: &str = "cargo install --git: ";

/// The revision `cargo install --git` installs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reference {
    /// `--rev`: a commit id, or anything git resolves.
    Rev(String),
    /// `--tag`.
    Tag(String),
    /// `--branch`.
    Branch(String),
    /// None of them: the head of the default branch.
    DefaultBranch,
}

impl Reference {
    /// The option that names it, for messages.
    pub fn option(&self) -> String {
        match self {
            Self::Rev(r) => format!("--rev {r}"),
            Self::Tag(t) => format!("--tag {t}"),
            Self::Branch(b) => format!("--branch {b}"),
            Self::DefaultBranch => "(default branch)".into(),
        }
    }

    /// The key and value of a git dependency at this revision.
    fn key(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::Rev(r) => Some(("rev", r)),
            Self::Tag(t) => Some(("tag", t)),
            Self::Branch(b) => Some(("branch", b)),
            Self::DefaultBranch => None,
        }
    }

    /// The reference of a lock file's `git+` source, from its query
    /// (`?rev=`, `?tag=`, `?branch=`; none: the default branch).
    pub fn of_source(source: &str) -> Self {
        let query = source
            .split_once('?')
            .map_or("", |(_, q)| q.split('#').next().unwrap_or(q));
        for kv in query.split('&') {
            match kv.split_once('=') {
                Some(("rev", v)) => return Self::Rev(v.into()),
                Some(("tag", v)) => return Self::Tag(v.into()),
                Some(("branch", v)) => return Self::Branch(v.into()),
                _ => {}
            }
        }
        Self::DefaultBranch
    }
}

/// A `cargo install --git` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Install {
    /// `cargo` as the command names it, and its `+toolchain`.
    pub cargo: Vec<String>,
    /// The repository, as `--git` names it.
    pub url: String,
    /// The revision.
    pub reference: Reference,
    /// `--locked` or `--frozen`: the package's lock file decides.
    pub locked: bool,
    /// The crates to install, each once, without `@<version>`.
    pub crates: Vec<String>,
}

/// Options of `cargo install` that take a value, as the next word or after
/// `=`.
const VALUE_OPTIONS: &[&str] = &[
    "--version",
    "--vers",
    "--git",
    "--branch",
    "--tag",
    "--rev",
    "--path",
    "--root",
    "--registry",
    "--index",
    "--features",
    "-F",
    "--target",
    "--target-dir",
    "--profile",
    "--jobs",
    "-j",
    "--bin",
    "--example",
    "--message-format",
    "--color",
    "--config",
    "-Z",
    "--lockfile-path",
];

/// The words after `install` of `cargo [+toolchain] [options] install …`.
fn install_args(argv: &[String]) -> Option<(usize, &[String])> {
    let i = crate::artifacts::subcommand(argv)?;
    (argv[i] == "install").then(|| (i, &argv[i + 1..]))
}

/// Whether `argv` is `cargo install` with `--git`.
pub fn names_git(argv: &[String]) -> bool {
    install_args(argv).is_some_and(|(_, args)| {
        args.iter()
            .take_while(|a| *a != "--")
            .any(|a| a == "--git" || a.starts_with("--git="))
    })
}

/// Whether `name` is a crate name: letters, digits, `-` and `_`.
fn crate_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The `cargo install --git` of `argv`: `Ok(None)` when `argv` is no
/// `cargo install` with `--git`; an error when `--git` comes with another
/// source (`--path`, `--registry`, `--index`) or `--list`, twice, with more
/// than one of `--rev`, `--tag` and `--branch`, after `cargo -C`, without a
/// crate, or with an option that lacks its value.
pub fn parse(argv: &[String]) -> Result<Option<Install>, String> {
    if !names_git(argv) {
        return Ok(None);
    }
    let Some((at, args)) = install_args(argv) else {
        return Ok(None);
    };
    if argv[1..at].iter().any(|a| a.starts_with("-C")) {
        return Err(
            "cargo -C runs in another directory than the job's, whose cargo \
                    configuration slot reads"
                .into(),
        );
    }
    let mut git = Vec::new();
    let mut refs = Vec::new();
    let mut crates: Vec<String> = Vec::new();
    let mut other: Option<&str> = None;
    let mut it = args.iter().take_while(|a| *a != "--");
    while let Some(a) = it.next() {
        let (name, inline) = match a.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (a.as_str(), None),
        };
        if VALUE_OPTIONS.contains(&name) {
            let value = match inline {
                Some(v) => v,
                None => it
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("{name} needs a value"))?,
            };
            match name {
                "--git" => git.push(value),
                "--rev" => refs.push(Reference::Rev(value)),
                "--tag" => refs.push(Reference::Tag(value)),
                "--branch" => refs.push(Reference::Branch(value)),
                "--path" | "--registry" | "--index" => {
                    other.get_or_insert(name);
                }
                _ => {}
            }
        } else if name == "--list" {
            other.get_or_insert("--list");
        } else if !a.starts_with('-') {
            let c = a.split_once('@').map_or(a.as_str(), |(c, _)| c);
            if !crate_name(c) {
                return Err(format!("`{a}` is no crate name"));
            }
            if !crates.iter().any(|x| x == c) {
                crates.push(c.to_string());
            }
        }
    }
    let url = match git.as_slice() {
        [u] => u.clone(),
        _ => return Err(format!("--git is given {} times; it takes one", git.len())),
    };
    match other {
        Some("--list") => return Err("--list installs nothing".into()),
        Some(o) => return Err(format!("{o} names another source than --git {url}")),
        None => {}
    }
    let reference = match refs.as_slice() {
        [] => Reference::DefaultBranch,
        [r] => r.clone(),
        _ => {
            let named: Vec<String> = refs.iter().map(Reference::option).collect();
            return Err(format!(
                "{} name more than one revision; it takes one of --rev, --tag and --branch",
                named.join(", ")
            ));
        }
    };
    if crates.is_empty() {
        return Err(format!(
            "{url} names no crate: slot fetches the crates the command names \
             (cargo install --git <url> --rev <commit> <crate>)"
        ));
    }
    Ok(Some(Install {
        cargo: crate::cargo_fetch::cargo_of(argv),
        url,
        reference,
        locked: crate::cargo_fetch::locked(argv),
        crates,
    }))
}

/// Why cargo on a node asks the forge of `url` for `reference` whatever its
/// git database holds; `None` when it takes the revision from its
/// database: a commit id (`--rev` of at least 7 hex digits) of a
/// github.com repository. cargo resolves the revision of an unlocked git
/// source on every run, and only for that one does it look in its
/// database before it fetches (its GitHub fast path).
pub fn forge_asked(url: &str, reference: &Reference) -> Option<String> {
    let host = git_deps::url_parts(git_deps::fetch_url(url)).map(|(_, h, _)| h);
    let github = host.as_deref() == Some("github.com");
    let commit = |r: &str| r.len() >= 7 && r.bytes().all(|b| b.is_ascii_hexdigit());
    let fix = "name a commit of a github.com repository with --rev";
    match reference {
        Reference::Rev(r) if github && commit(r) => None,
        Reference::Rev(r) if github => Some(format!(
            "--rev {r} is no commit id, and cargo on the node asks github.com what it names; {fix}"
        )),
        Reference::Rev(_) => Some(format!(
            "cargo on the node fetches from {} for any revision it was not locked to, whatever its \
             database holds: only on github.com does it find a commit there without asking",
            host.filter(|h| !h.is_empty())
                .unwrap_or_else(|| git_deps::fetch_url(url).to_string())
        )),
        Reference::Tag(_) | Reference::Branch(_) | Reference::DefaultBranch => Some(format!(
            "cargo on the node asks the forge where {} points whatever its database holds; {fix}",
            reference.option()
        )),
    }
}

/// `s` as a TOML basic string: quoted, with `"`, `\` and control
/// characters escaped.
fn toml_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The manifest of the scratch workspace that fetches what `i` installs:
/// one package whose dependencies are the crates of `i`, from its
/// repository at its revision, as `cargo install` takes them.
pub fn scratch_manifest(i: &Install) -> String {
    let q = toml_string;
    let mut m = String::from(
        "[package]\nname = \"slot-install-git\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\
         publish = false\n\n[lib]\npath = \"lib.rs\"\n\n[dependencies]\n",
    );
    for c in &i.crates {
        let _ = write!(m, "{} = {{ git = {}", q(c), q(&i.url));
        if let Some((k, v)) = i.reference.key() {
            let _ = write!(m, ", {k} = {}", q(v));
        }
        m.push_str(" }\n");
    }
    m.push_str("\n[workspace]\n");
    m
}

/// The scratch workspace of `manifest` under `base`: `<base>/<digest>`
/// with that `Cargo.toml` (written when it differs) and an empty `lib.rs`.
/// The next job of the same install finds the lock file of the last one
/// there, and fetches nothing again.
fn scratch_in(base: &Path, manifest: &str) -> Result<PathBuf, String> {
    let digest =
        Sha256::digest(manifest.as_bytes())
            .iter()
            .take(8)
            .fold(String::new(), |mut s, b| {
                let _ = write!(s, "{b:02x}");
                s
            });
    let dir = base.join(digest);
    let io = |e: std::io::Error| format!("scratch workspace {}: {e}", dir.display());
    std::fs::create_dir_all(&dir).map_err(io)?;
    let toml = dir.join("Cargo.toml");
    if std::fs::read_to_string(&toml).ok().as_deref() != Some(manifest) {
        std::fs::write(&toml, manifest).map_err(io)?;
    }
    let lib = dir.join("lib.rs");
    if !lib.is_file() {
        std::fs::write(&lib, "").map_err(io)?;
    }
    Ok(dir)
}

/// The scratch workspace's lock file to bring here: its sources when it
/// has one that parses, else the repository as a dependency it does not
/// lock yet, so `prepare` fetches and writes it.
fn scratch_pending(dir: &Path, i: &Install, cwd: &Path) -> Pending {
    let lock = dir.join("Cargo.lock");
    let sources = std::fs::read_to_string(&lock)
        .ok()
        .and_then(|t| git_deps::parse_lock(&t).ok());
    let (sources, unlocked) = match sources {
        Some(s) if !s.is_empty() => (s, Vec::new()),
        _ => {
            let _ = std::fs::remove_file(&lock);
            (Vec::new(), vec![format!("git+{}", i.url)])
        }
    };
    Pending {
        dir: dir.to_path_buf(),
        sources,
        unlocked,
        from: Some(cwd.to_path_buf()),
        // The package `cargo install` takes has no library as a rule, and
        // `cargo metadata` lists no such dependency, nor its sources.
        by_checkout: true,
    }
}

/// The directories of the packages below `root` (a checkout of a git
/// repository) by name, as cargo finds a package there: every
/// `Cargo.toml` with a `[package]`, in any directory but hidden ones and
/// `target`.
fn packages(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let manifest = dir.join("Cargo.toml");
        if let Some(name) = std::fs::read_to_string(&manifest)
            .ok()
            .and_then(|t| toml::from_str::<toml::Table>(&t).ok())
            .and_then(|t| Some(t.get("package")?.get("name")?.as_str()?.to_string()))
        {
            out.push((name, dir.clone()));
        }
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = e.file_name();
            let skip = name.to_string_lossy().starts_with('.') || name == "target";
            if !skip && e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(e.path());
            }
        }
    }
    out.sort();
    out
}

/// The directory of the lock file of the workspace of each crate of
/// `crates` in the checkout `root`: the nearest directory from the
/// package's up to `root` that holds a `Cargo.lock`, `None` when none does.
/// An error names a crate the checkout does not hold.
pub fn workspace_locks(root: &Path, crates: &[String]) -> Result<Vec<Option<PathBuf>>, String> {
    let found = packages(root);
    crates
        .iter()
        .map(|c| {
            let (_, dir) = found
                .iter()
                .find(|(name, _)| name == c)
                .ok_or_else(|| format!("the repository has no package {c}"))?;
            Ok(crate::cargo_fetch::lock_dir(dir, root))
        })
        .collect()
}

/// The sources of an install as lock entries of the job's directory `cwd`
/// of the checkout at `top`, for the deny check: git's rewrite of each URL
/// is asked there, where the fetch takes its settings from, and the cargo
/// configuration that applies is the one there.
fn locks_of(sources: Vec<Source>, top: &Path, cwd: &Path) -> Locks {
    Locks {
        found: vec![(cwd.to_path_buf(), sources)],
        problems: Vec::new(),
        dirs: vec![cwd.to_path_buf()],
        configs: git_deps::config_files(top, &[cwd.to_path_buf()]),
    }
}

/// The repository of `i` as a source.
fn repository(i: &Install) -> Source {
    Source {
        url: format!("git+{}", i.url),
        rev: String::new(),
        name: String::new(),
    }
}

/// Why the `cargo install --git` of `argv` in `cwd` of the checkout at `top`
/// stays here: its repository is on a deny list. `None` for any other
/// command, and while the lists name nothing.
pub fn of_job(argv: &[String], top: Option<&Path>, cwd: &Path) -> Option<String> {
    let i = parse(argv).ok().flatten()?;
    let lists = match git_deps::lists() {
        Ok(l) => l,
        Err(e) => return Some(format!("{}list unreadable ({e})", git_deps::REASON_PREFIX)),
    };
    if lists.is_empty() {
        return None;
    }
    let locks = locks_of(vec![repository(&i)], top.unwrap_or(cwd), cwd);
    git_deps::check_with(&locks, &lists, &Lookup::here())
}

/// Brings what the `cargo install --git` of `argv` in `cwd` of the checkout
/// at `top` needs from a forge to the node of `r`, before the tree is
/// synced: the repository at its revision and, with `--locked`, every
/// `git+` source of its workspace's lock file, fetched here with the
/// checkout's own git settings and copied into the node's database. The
/// line to print when something was copied; `Ok(None)` for any other
/// command, or when the node held everything. An error keeps the job here
/// and names why: a command slot cannot read, a revision cargo on the node
/// would ask the forge for ([`forge_asked`]), a source on a deny list, or a
/// source that cannot be fetched here.
pub fn carry(
    top: &Path,
    cwd: &Path,
    argv: &[String],
    lists: &DenyLists,
    remote: &sync::Remote<'_>,
    bounds: &sync::Bounds,
) -> Result<Option<String>, String> {
    let i = match parse(argv) {
        Ok(Some(install)) => install,
        Ok(None) => return Ok(None),
        Err(e) => return Err(format!("{REASON_PREFIX}{e}")),
    };
    if let Some(why) = forge_asked(&i.url, &i.reference) {
        return Err(format!(
            "{REASON_PREFIX}{} {}: {why}",
            i.url,
            i.reference.option()
        ));
    }
    let lk = Lookup::here();
    let mut sources = vec![repository(&i)];
    if let Some(why) = git_deps::check_with(&locks_of(sources.clone(), top, cwd), lists, &lk) {
        return Err(why);
    }
    let not_here = |m: &[String]| format!("{}{}", git_deps::NOT_HERE_PREFIX, m.join("; "));
    let t0 = Instant::now();
    let deadline = t0 + git_deps::LIMIT;
    let env = git_deps::fetch_env(&git_deps::checkout_git_settings(top));
    let home = lk
        .cargo_home
        .as_ref()
        .map_err(|e| not_here(std::slice::from_ref(e)))?;
    let db = git_deps::db_dir(home);
    // The repository, fetched as `cargo install` fetches it.
    let manifest = scratch_manifest(&i);
    let dir = scratch_in(
        &crate::paths::default_state_dir().join("install-git"),
        &manifest,
    )
    .map_err(|e| not_here(&[e]))?;
    let first = scratch_pending(&dir, &i, cwd);
    let repo = git_deps::prepare(
        std::slice::from_ref(&first),
        &db,
        &i.cargo,
        &env,
        false,
        deadline,
    );
    if !repo.missing.is_empty() {
        return Err(not_here(&repo.missing));
    }
    let lock = dir.join("Cargo.lock");
    let resolved = std::fs::read_to_string(&lock)
        .map_err(|e| e.to_string())
        .and_then(|t| git_deps::parse_lock(&t))
        .map_err(|e| not_here(&[format!("lock file {}: {e}", lock.display())]))?;
    let named = || not_here(&[format!("{} does not name {}", lock.display(), i.url)]);
    let want = git_deps::normalise(git_deps::fetch_url(&i.url)).ok_or_else(named)?;
    let own = resolved
        .iter()
        .find(|s| git_deps::normalise(git_deps::fetch_url(&s.url)).as_ref() == Some(&want))
        .ok_or_else(named)?
        .clone();
    let (_, checkout) = git_deps::checked_out(&db, &own).map_err(|e| not_here(&[e]))?;
    let workspaces = workspace_locks(&checkout, &i.crates)
        .map_err(|e| not_here(&[format!("{}#{}: {e}", own.url, own.rev)]))?;
    let mut wanted: Vec<git_deps::Wanted>;
    if i.locked && workspaces.iter().all(Option::is_some) {
        // cargo on the node takes every source of the lock file at its
        // locked revision, from its database: each is fetched here.
        wanted = repo
            .wanted
            .into_iter()
            .filter(|w| w.rev == own.rev)
            .collect();
        let mut dirs: Vec<PathBuf> = workspaces.into_iter().flatten().collect();
        dirs.sort();
        dirs.dedup();
        let files: Vec<PathBuf> = dirs.iter().map(|d| d.join("Cargo.lock")).collect();
        let read = git_deps::locked(&files);
        if !read.problems.is_empty() {
            return Err(not_here(&read.problems));
        }
        let pending: Vec<Pending> = read
            .found
            .into_iter()
            .map(|(dir, found)| {
                sources.extend(found.iter().cloned());
                Pending {
                    dir,
                    sources: found,
                    unlocked: Vec::new(),
                    from: Some(cwd.to_path_buf()),
                    by_checkout: false,
                }
            })
            .collect();
        let locks = locks_of(sources.clone(), top, cwd);
        if let Some(why) = git_deps::check_with(&locks, lists, &lk) {
            return Err(why);
        }
        let pinned = git_deps::prepare(&pending, &db, &i.cargo, &env, true, deadline);
        if !pinned.missing.is_empty() {
            return Err(not_here(&pinned.missing));
        }
        wanted.extend(pinned.wanted);
    } else {
        // cargo on the node resolves the dependencies again, as the
        // scratch workspace did here, and each git source with them.
        let asked: Vec<String> = resolved
            .iter()
            .filter_map(|s| {
                forge_asked(&s.url, &Reference::of_source(&s.url))
                    .map(|why| format!("{}: {why}", s.url))
            })
            .collect();
        if !asked.is_empty() {
            return Err(format!(
                "{REASON_PREFIX}without --locked and the package's lock file, cargo on the node \
                 resolves the dependencies again: {}",
                asked.join("; ")
            ));
        }
        sources.extend(resolved.iter().cloned());
        if let Some(why) = git_deps::check_with(&locks_of(sources.clone(), top, cwd), lists, &lk) {
            return Err(why);
        }
        wanted = repo.wanted;
    }
    wanted.sort();
    wanted.dedup();
    git_deps::send(
        &wanted,
        &db,
        &locks_of(sources, top, cwd),
        &lk,
        remote,
        bounds,
        t0,
        deadline,
    )
}

/// What a `cargo install --git` that runs on this machine gets, and the
/// line slot prints for it.
#[derive(Debug, PartialEq, Eq)]
pub struct Here {
    /// The variables beside the job's environment.
    pub env: Vec<(String, String)>,
    /// Where they came from ([`here_line`]), for stderr.
    pub line: String,
}

/// What a `cargo install --git` that runs on this machine gets beside the
/// job's environment: the environment of the fetch of `git_deps` for the
/// checkout at `top` (`git_deps::fetch_env` of its own credential and URL
/// settings). cargo then fetches the repository and the git sources of its
/// lock file with git, the checkout's credential helper and URL rewrites,
/// and never with the account's or the system's git configuration. `None`
/// for any other command; without a checkout, no settings: a fetch without
/// a credential.
pub fn here_env(argv: &[String], top: Option<&Path>) -> Option<Here> {
    if !names_git(argv) {
        return None;
    }
    let settings = top.map(git_deps::checkout_git_settings).unwrap_or_default();
    Some(Here {
        env: git_deps::fetch_env(&settings),
        line: here_line(top, &settings),
    })
}

/// The line slot prints when a `cargo install --git` here gets the git
/// settings `settings` (`git_deps::checkout_git_settings`) of the checkout
/// at `top`: the checkout, the name of each credential helper it names
/// ([`helper_name`]) and the number of its URL rewrites; without a
/// checkout, that the fetch runs with no credential. No setting's value
/// beyond a helper's name is printed.
pub fn here_line(top: Option<&Path>, settings: &[(String, String)]) -> String {
    let Some(top) = top else {
        return "slot: cargo install --git: no checkout, so no git settings: \
                the fetch runs with no credential"
            .to_string();
    };
    let mut helpers: Vec<String> = Vec::new();
    for (key, value) in settings {
        if key.starts_with("credential.")
            && key.ends_with(".helper")
            && let Some(name) = helper_name(value)
            && !helpers.contains(&name)
        {
            helpers.push(name);
        }
    }
    let helper = match helpers.len() {
        0 => "no credential helper (the fetch runs with no credential)".to_string(),
        1 => format!("credential helper {}", helpers[0]),
        _ => format!("credential helpers {}", helpers.join(", ")),
    };
    let rewrites = settings
        .iter()
        .filter(|(key, _)| key.starts_with("url.") && key.ends_with(".insteadof"))
        .count();
    format!(
        "slot: cargo install --git: git settings of {}: {helper}, {rewrites} URL rewrite{}",
        top.display(),
        if rewrites == 1 { "" } else { "s" }
    )
}

/// The name [`here_line`] prints for the credential helper `value`: its
/// first word, the program (or `!` and the first word of a shell command),
/// never what follows it, which may hold a token. A first word that may
/// itself hold a credential (`@`, `:` or `=`: a URL's user information, an
/// assignment) is not printed. `None` for an empty value, which only
/// clears the helpers before it.
fn helper_name(value: &str) -> Option<String> {
    let word = value.split_whitespace().next()?;
    if word.contains(['@', ':', '=']) {
        return Some("(name not shown)".to_string());
    }
    Some(word.to_string())
}

/// The variables that name a target directory to cargo.
pub const TARGET_VARS: [&str; 2] = ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"];

/// `env` (`NAME=value` entries) of the job of `argv` without a target
/// directory ([`TARGET_VARS`]) when `argv` is a `cargo install --git`, else
/// as it is. cargo then builds the install in a temporary directory of
/// that run, where no artifact of another revision of the repository is
/// (the module's "No target directory").
#[must_use]
pub fn without_target(argv: &[String], env: Vec<String>) -> Vec<String> {
    if names_git(argv) {
        crate::toolchain::unset(env, &TARGET_VARS)
    } else {
        env
    }
}

/// `env` (`NAME=value` entries) with each of `vars` set, in place of an
/// entry of the same name.
pub fn with_vars(env: &mut Vec<String>, vars: &[(String, String)]) {
    if vars.is_empty() {
        return;
    }
    env.retain(|e| {
        let name = e.split_once('=').map_or(e.as_str(), |(n, _)| n);
        !vars.iter().any(|(n, _)| n == name)
    });
    env.extend(vars.iter().map(|(n, v)| format!("{n}={v}")));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &str) -> Vec<String> {
        words.split_whitespace().map(String::from).collect()
    }

    fn install(words: &str) -> Install {
        parse(&argv(words)).unwrap().unwrap()
    }

    const URL: &str = "https://github.com/entaxis/spec.git";

    #[test]
    fn each_revision_form_is_read() {
        let i = install(&format!(
            "/opt/bin/cargo install --git {URL} --rev d0572a47 --locked spec-cli --root .run/spec"
        ));
        assert_eq!(
            i,
            Install {
                cargo: argv("/opt/bin/cargo"),
                url: URL.into(),
                reference: Reference::Rev("d0572a47".into()),
                locked: true,
                crates: argv("spec-cli"),
            }
        );
        assert_eq!(
            install(&format!("cargo install --git={URL} --tag=v1 x")).reference,
            Reference::Tag("v1".into())
        );
        let b = install(&format!(
            "cargo +1.99 install --branch main --git {URL} x y x@0.2"
        ));
        assert_eq!(b.reference, Reference::Branch("main".into()));
        assert_eq!(b.cargo, argv("cargo +1.99"));
        assert_eq!(
            b.crates,
            argv("x y"),
            "each crate once, without its version"
        );
        assert!(!b.locked);
        let d = install(&format!(
            "cargo --color never install --frozen -j 4 -F a,b --features c --git {URL} x"
        ));
        assert_eq!(d.reference, Reference::DefaultBranch);
        assert!(d.locked, "--frozen locks");
        assert_eq!(d.crates, argv("x"), "an option's value is no crate");
    }

    #[test]
    fn other_commands_are_not_read() {
        for words in [
            "cargo install ripgrep",
            "cargo install --path .",
            "cargo build --git x",
            "go install ./...",
            "cargo install x -- --git y",
        ] {
            assert_eq!(parse(&argv(words)), Ok(None), "{words}");
            assert!(!names_git(&argv(words)), "{words}");
        }
        assert!(names_git(&argv("cargo install --git=u x")));
    }

    #[test]
    fn git_with_another_source_or_an_unclear_revision_is_refused() {
        let refused = |words: &str, says: &str| {
            let e = parse(&argv(words)).unwrap_err();
            assert!(e.contains(says), "{words}: {e}");
        };
        refused(
            &format!("cargo install --git {URL} --path . x"),
            &format!("--path names another source than --git {URL}"),
        );
        refused(
            &format!("cargo install --git {URL} --registry r x"),
            "--registry names another source",
        );
        refused(
            &format!("cargo install --git {URL} --index sparse+https://i x"),
            "--index names another source",
        );
        refused(
            &format!("cargo install --git {URL} --list"),
            "--list installs nothing",
        );
        refused(
            &format!("cargo install --git {URL} --git {URL} x"),
            "--git is given 2 times",
        );
        refused(
            &format!("cargo install --git {URL} --rev abcdef1 --tag v1 x"),
            "--rev abcdef1, --tag v1 name more than one revision",
        );
        refused(
            &format!("cargo install --git {URL} --rev abcdef1"),
            "names no crate",
        );
        refused(
            &format!("cargo install --git {URL} 'x;y'"),
            "is no crate name",
        );
        refused(
            &format!("cargo install --git {URL} x --rev"),
            "--rev needs a value",
        );
        refused(
            &format!("cargo -C /elsewhere install --git {URL} x"),
            "cargo -C",
        );
    }

    #[test]
    fn only_a_commit_of_a_github_repository_is_taken_from_the_database() {
        let rev = |r: &str| Reference::Rev(r.into());
        assert_eq!(forge_asked(URL, &rev("d0572a47")), None);
        assert_eq!(forge_asked("https://GitHub.com/o/r", &rev("D0572A4")), None);
        assert_eq!(
            forge_asked("ssh://git@github.com/o/r.git", &rev(&"a".repeat(40))),
            None
        );
        for (url, r, says) in [
            (URL, rev("d0572a"), "--rev d0572a is no commit id"),
            (URL, rev("main"), "--rev main is no commit id"),
            (URL, Reference::Tag("v1".into()), "where --tag v1 points"),
            (
                URL,
                Reference::Branch("main".into()),
                "where --branch main points",
            ),
            (
                URL,
                Reference::DefaultBranch,
                "where (default branch) points",
            ),
            (
                "https://gitlab.example/o/r",
                rev("d0572a47"),
                "fetches from gitlab.example",
            ),
            (
                "file:///srv/r.git",
                rev("d0572a47"),
                "fetches from file:///srv/r.git",
            ),
        ] {
            let why = forge_asked(url, &r).unwrap_or_default();
            assert!(why.contains(says), "{url} {r:?}: {why}");
        }
    }

    #[test]
    fn a_lock_files_source_names_its_reference_in_its_query() {
        assert_eq!(
            Reference::of_source("git+https://h/o/r?rev=abc1234#ffff"),
            Reference::Rev("abc1234".into())
        );
        assert_eq!(
            Reference::of_source("git+https://h/o/r?branch=dev"),
            Reference::Branch("dev".into())
        );
        assert_eq!(
            Reference::of_source("git+https://h/o/r?tag=v1"),
            Reference::Tag("v1".into())
        );
        assert_eq!(
            Reference::of_source("git+https://h/o/r#ffff"),
            Reference::DefaultBranch
        );
    }

    #[test]
    fn the_scratch_workspace_depends_on_each_crate_at_the_revision() {
        let spec = install(&format!(
            "cargo install --git {URL} --rev d0572a47 spec-cli spec-lsp"
        ));
        let manifest = scratch_manifest(&spec);
        let table: toml::Table = toml::from_str(&manifest).unwrap();
        let deps = table["dependencies"].as_table().unwrap();
        assert_eq!(deps.len(), 2);
        for c in ["spec-cli", "spec-lsp"] {
            assert_eq!(deps[c]["git"].as_str(), Some(URL), "{manifest}");
            assert_eq!(deps[c]["rev"].as_str(), Some("d0572a47"), "{manifest}");
        }
        assert!(
            table.contains_key("workspace"),
            "a workspace of its own: {manifest}"
        );
        let tag = scratch_manifest(&install(&format!("cargo install --git {URL} --tag v1 x")));
        assert!(tag.contains("tag = \"v1\""), "{tag}");
        let head = scratch_manifest(&install(&format!("cargo install --git {URL} x")));
        assert!(
            head.contains(&format!("x\" = {{ git = \"{URL}\" }}")),
            "{head}"
        );
        let odd = "a\"b\\c\u{1}d";
        let parsed: toml::Table = toml::from_str(&format!("k = {}", toml_string(odd))).unwrap();
        assert_eq!(parsed["k"].as_str(), Some(odd));

        let base = tempfile::tempdir().unwrap();
        let dir = scratch_in(base.path(), &manifest).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("Cargo.toml")).unwrap(),
            manifest
        );
        assert!(dir.join("lib.rs").is_file());
        std::fs::write(dir.join("Cargo.lock"), "kept").unwrap();
        assert_eq!(
            scratch_in(base.path(), &manifest).unwrap(),
            dir,
            "the same install, the same place"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("Cargo.lock")).unwrap(),
            "kept"
        );
        assert_ne!(scratch_in(base.path(), &tag).unwrap(), dir);
        // A lock file that does not parse is fetched again.
        let pending = scratch_pending(&dir, &spec, base.path());
        assert_eq!(pending.unlocked, vec![format!("git+{URL}")]);
        assert!(!dir.join("Cargo.lock").exists());
        assert_eq!(pending.from.as_deref(), Some(base.path()));
    }

    #[test]
    fn each_crate_reads_the_lock_file_of_its_workspace_in_its_checkout() {
        let t = tempfile::tempdir().unwrap();
        // A checkout below a directory that holds a lock file of its own.
        std::fs::write(t.path().join("Cargo.lock"), "").unwrap();
        let root = t.path().join("spec-0123456789abcdef/d0572a4");
        let package = |dir: &Path, name: &str| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
        };
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        )
        .unwrap();
        std::fs::write(root.join("Cargo.lock"), "").unwrap();
        package(&root.join("crates/spec-cli"), "spec-cli");
        let alone = root.join("tools/alone");
        package(&alone, "alone");
        std::fs::write(alone.join("Cargo.lock"), "").unwrap();
        package(&root.join(".hidden/x"), "hidden");
        package(&root.join("target/package/built"), "built");
        assert_eq!(
            workspace_locks(&root, &argv("spec-cli alone")),
            Ok(vec![Some(root.clone()), Some(alone.clone())])
        );
        for skipped in ["hidden", "built", "missing"] {
            assert!(
                workspace_locks(&root, &argv(skipped))
                    .unwrap_err()
                    .contains(&format!("no package {skipped}")),
                "{skipped}"
            );
        }
        std::fs::remove_file(root.join("Cargo.lock")).unwrap();
        assert_eq!(
            workspace_locks(&root, &argv("spec-cli")),
            Ok(vec![None]),
            "no lock file above the package within its checkout"
        );
    }

    /// `git -C repo <args>`, which has to succeed.
    fn git(repo: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A value of `key` in `env`.
    fn var<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter().find(|(n, _)| n == key).map(|(_, v)| v.as_str())
    }

    /// A token-like string in a helper's value (too short for a real one).
    const TOKEN: &str = "ghs_testtoken0123456789";

    #[test]
    fn a_job_here_gets_the_fetch_environment_of_its_checkout() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path();
        git(repo, &["init", "-q"]);
        git(
            repo,
            &[
                "config",
                "url.file:///srv/forge/.insteadOf",
                "https://github.com/o/",
            ],
        );
        let cmd = argv(&format!(
            "cargo install --git {URL} --rev d0572a47 spec-cli"
        ));
        let here = here_env(&cmd, Some(repo)).unwrap();
        let env = here.env;
        let get = |k: &str| var(&env, k);
        assert_eq!(get("GIT_CONFIG_GLOBAL"), Some("/dev/null"));
        assert_eq!(get("CARGO_NET_GIT_FETCH_WITH_CLI"), Some("true"));
        assert_eq!(get("GIT_CONFIG_COUNT"), Some("1"));
        assert_eq!(
            get("GIT_CONFIG_KEY_0"),
            Some("url.file:///srv/forge/.insteadof")
        );
        assert_eq!(get("GIT_CONFIG_VALUE_0"), Some("https://github.com/o/"));
        assert_eq!(
            here.line,
            format!(
                "slot: cargo install --git: git settings of {}: no credential helper \
                 (the fetch runs with no credential), 1 URL rewrite",
                repo.display()
            ),
            "a checkout without a helper"
        );
        assert_eq!(here_env(&argv("cargo install ripgrep"), Some(repo)), None);

        let mut job = argv("GIT_CONFIG_GLOBAL=/srv/u/.gitconfig PATH=/bin GIT_CONFIG_COUNT=3");
        with_vars(&mut job, &env);
        assert_eq!(
            job.iter()
                .filter(|e| e.starts_with("GIT_CONFIG_GLOBAL="))
                .collect::<Vec<_>>(),
            ["GIT_CONFIG_GLOBAL=/dev/null"]
        );
        assert!(job.contains(&"GIT_CONFIG_COUNT=1".to_string()), "{job:?}");
        assert!(job.contains(&"PATH=/bin".to_string()), "{job:?}");
    }

    #[test]
    fn a_job_here_names_the_checkout_its_helper_and_its_rewrites() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path();
        git(repo, &["init", "-q"]);
        let key = "credential.https://github.com.helper";
        let helper = format!("!f() {{ echo username=x-access-token; echo password={TOKEN}; }}; f");
        git(repo, &["config", "--add", key, ""]);
        git(repo, &["config", "--add", key, &helper]);
        for base in ["https://github.com/entaxis/", "https://github.com/o/"] {
            git(repo, &["config", &format!("url.{base}.insteadOf"), base]);
        }
        let cmd = argv(&format!(
            "cargo install --git {URL} --rev d0572a47 spec-cli"
        ));
        let here = here_env(&cmd, Some(repo)).unwrap();
        assert_eq!(
            here.line,
            format!(
                "slot: cargo install --git: git settings of {}: credential helper !f(), \
                 2 URL rewrites",
                repo.display()
            )
        );
        assert!(!here.line.contains(TOKEN), "{}", here.line);
        assert_eq!(var(&here.env, "GIT_CONFIG_COUNT"), Some("4"));
        assert_eq!(var(&here.env, "GIT_CONFIG_VALUE_1"), Some(helper.as_str()));
    }

    #[test]
    fn a_job_here_without_a_checkout_fetches_with_no_credential() {
        let cmd = argv(&format!(
            "cargo install --git {URL} --rev d0572a47 spec-cli"
        ));
        let here = here_env(&cmd, None).unwrap();
        assert_eq!(
            here.line,
            "slot: cargo install --git: no checkout, so no git settings: \
             the fetch runs with no credential"
        );
        assert_eq!(var(&here.env, "GIT_CONFIG_COUNT"), Some("0"));
        assert_eq!(var(&here.env, "GIT_CONFIG_GLOBAL"), Some("/dev/null"));
    }

    #[test]
    fn a_helper_is_named_by_its_program_and_never_by_its_token() {
        let program = "/usr/lib/git-core/git-credential-bot";
        for (value, name) in [
            (format!("{program} --token {TOKEN}"), Some(program)),
            (format!("{program}\t{TOKEN}"), Some(program)),
            (format!("!echo password={TOKEN}"), Some("!echo")),
            (
                "store --file /srv/u/.git-credentials".to_string(),
                Some("store"),
            ),
            (
                format!("https://x-access-token:{TOKEN}@github.com"),
                Some("(name not shown)"),
            ),
            (format!("password={TOKEN}"), Some("(name not shown)")),
            (String::new(), None),
            ("  ".to_string(), None),
        ] {
            assert_eq!(helper_name(&value).as_deref(), name, "{value}");
        }

        let settings: Vec<(String, String)> = [
            ("credential.helper", format!("{program} --token {TOKEN}")),
            ("credential.https://github.com.helper", String::new()),
            (
                "credential.https://github.com.helper",
                format!("!echo password={TOKEN}"),
            ),
            (
                "credential.https://forge.example.helper",
                format!("{program} {TOKEN}"),
            ),
            (
                "url.https://github.com/o/.insteadof",
                "https://github.com/o/".to_string(),
            ),
            (
                "url.https://github.com/o/.pushinsteadof",
                "ssh://github.com/o/".to_string(),
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let line = here_line(Some(Path::new("/srv/w/slot")), &settings);
        assert_eq!(
            line,
            format!(
                "slot: cargo install --git: git settings of /srv/w/slot: credential helpers \
                 {program}, !echo, 1 URL rewrite"
            )
        );
        assert!(!line.contains(TOKEN), "{line}");
    }

    #[test]
    fn an_install_from_git_loses_the_target_directory_of_its_environment() {
        let env = argv(
            "PATH=/bin CARGO_TARGET_DIR=/w/target CARGO_HOME=/h CARGO_BUILD_TARGET_DIR=/w/b \
             CARGO_TARGET_DIR_NOTE=kept",
        );
        let install = argv(&format!(
            "cargo install --git {URL} --rev d0572a47 spec-cli"
        ));
        assert_eq!(
            without_target(&install, env.clone()),
            argv("PATH=/bin CARGO_HOME=/h CARGO_TARGET_DIR_NOTE=kept")
        );
        for other in [
            "cargo build",
            "cargo install ripgrep",
            "cargo install --path .",
            "sh -c x",
        ] {
            assert_eq!(without_target(&argv(other), env.clone()), env, "{other}");
        }
    }

    #[test]
    fn a_job_on_a_node_prints_the_entries_it_copied() {
        assert_eq!(
            git_deps::copied_line(2, "build-1d", 0.4321),
            "slot: git dependencies: 2 copied to build-1d in 0.4 s"
        );
    }
}

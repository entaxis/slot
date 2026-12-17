//! The roots of a job's workspace. A workspace is one root or several: the
//! repository of the working directory, every directory the caller names
//! with `--root` ([`named`]) and every entry of `roots` in that
//! repository's `.slot.toml` ([`resolve`]): a checkout its gate reads
//! beside its own (`../../specs`), a crate its build names with
//! `--manifest-path ../driver/Cargo.toml`, a worktree of another
//! repository.
//!
//! All roots are equal. In same-path remote mode the client syncs each to
//! its own path on the node before the job, with its git directories, by
//! the same sync as the first (`crate::sync::sync`): the same filters, the
//! same bounds, the same rules while another job runs in it, the same
//! return sync. Each passes the same checks, plus the `origin:` patterns of
//! the deny lists against its own remotes; one that is refused keeps the
//! job on this machine with the reason as its `local_reason` and nothing is
//! synced. A root `.slot.toml` names that does not exist ends a remote job
//! (exit 3) with its path; a `--root` that does not exist ends the call.
//!
//! A root brings the roots its own `.slot.toml` names ([`nested`]): that
//! file in the root's directory, its entries relative to that directory,
//! and the roots those name in turn, breadth first. A job started in one
//! tree with `--root ../adapters`, whose `.slot.toml` names `../systems`,
//! has both, and stays the job of the tree it was started in. Each root is
//! listed once, where it was first named, and each `.slot.toml` is read
//! once, so a cycle ends. A root a root names that does not exist ends a
//! remote job as one of the tree's own `.slot.toml` does, naming the file
//! that names it; so does a root's `.slot.toml` that does not parse.
//!
//! A `.slot.toml` entry may name its path through a variable the gate
//! reads too (`${SPECS_DIR:-../../specs}`), expanded with the variables the
//! job takes to the node ([`expand`]).
//!
//! The node gets each root as it is on this machine. Its remotes are not
//! reached from the node: a `git fetch` there fails without credentials.
//!
//! For one job, a root may get the files of another directory
//! (`--root-from PATH=DIR`, [`replaced`]): the root is PATH, where the node
//! holds it and the job reads it, and what is synced there, checked and
//! read for its own `.slot.toml` is DIR ([`source`]). PATH becomes a root
//! of the job when nothing else names it.

use std::collections::HashMap;
use std::hash::BuildHasher;
use std::path::{Path, PathBuf};

use crate::never_sync;
use crate::repo_config::{self, RepoConfig};
use crate::same_path;

/// Why the other roots keep a job from going to a node as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// A root may not leave this machine: the job runs here, with this
    /// reason.
    Refused(String),
    /// A root does not exist or is no directory: a remote job ends with
    /// this line.
    Missing(String),
}

/// Where the `.slot.toml` entries come from, for messages.
fn config_origin() -> String {
    format!("{} `roots`", repo_config::FILE)
}

/// Where the entries of the `.slot.toml` of root `root` come from, for
/// messages: the file by its path.
fn nested_origin(root: &Path) -> String {
    format!("{} `roots`", root.join(repo_config::FILE).display())
}

/// `p` canonicalised when it is a directory; else the message for root
/// `named` (`origin` says where it was named).
fn directory(p: &Path, named: &str, origin: &str) -> Result<PathBuf, String> {
    let real = p.canonicalize().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("root {named} does not exist ({origin})")
        } else {
            format!("root {named} cannot be read: {e}")
        }
    })?;
    if !real.is_dir() {
        return Err(format!("root {named} is not a directory ({origin})"));
    }
    Ok(real)
}

/// The roots `declared` in `.slot.toml` relative to the repository top
/// `top` (an absolute entry stays), each entry expanded first ([`expand`])
/// with the job's variables `vars` and the client's home `home`;
/// canonicalised, in order and without repeats. An error names the first
/// one that does not expand, does not exist, cannot be read or is no
/// directory, with its entry when that differs from the path.
pub fn resolve<S: BuildHasher>(
    top: &Path,
    declared: &[String],
    vars: &HashMap<String, String, S>,
    home: Option<&Path>,
) -> Result<Vec<PathBuf>, String> {
    resolve_in(top, declared, vars, home, &config_origin())
}

/// [`resolve`] with `origin` naming where `declared` was read, in its
/// messages.
fn resolve_in<S: BuildHasher>(
    top: &Path,
    declared: &[String],
    vars: &HashMap<String, String, S>,
    home: Option<&Path>,
    origin: &str,
) -> Result<Vec<PathBuf>, String> {
    let mut out: Vec<PathBuf> = Vec::new();
    for d in declared {
        let expanded = expand_in(d, vars, home, origin)?;
        let p = never_sync::lexical(&top.join(&expanded));
        let named = if expanded == *d {
            p.display().to_string()
        } else {
            format!("{} (`{d}`)", p.display())
        };
        let real = directory(&p, &named, origin)?;
        if !out.contains(&real) {
            out.push(real);
        }
    }
    Ok(out)
}

/// `roots`, then the roots each names in the `.slot.toml` in its own
/// directory, relative to that directory (expanded with `vars` and `home`
/// as [`resolve`] does), then the roots those name, breadth first: each
/// once, where it was first named. Each root's `.slot.toml` is read once,
/// so a cycle ends; that of the checkout's top `top` is not read again (its
/// roots are among `roots`). A root without one names none. An error names
/// a root whose `.slot.toml` cannot be read or does not parse, or an entry
/// of one that does not expand or is no directory, with the file that
/// names it. A root in `replaced` brings the roots of its source's
/// `.slot.toml`, relative to the root.
pub fn nested<S: BuildHasher>(
    top: Option<&Path>,
    mut roots: Vec<PathBuf>,
    vars: &HashMap<String, String, S>,
    home: Option<&Path>,
    replaced: &[Replaced],
) -> Result<Vec<PathBuf>, String> {
    let top = top.and_then(|t| t.canonicalize().ok());
    let mut i = 0;
    while let Some(r) = roots.get(i).cloned() {
        i += 1;
        if top.as_ref() == Some(&r) {
            continue;
        }
        let at = source(&r, replaced);
        let config = RepoConfig::load(at).map_err(|e| format!("root {}: {e}", at.display()))?;
        for p in resolve_in(&r, &config.roots, vars, home, &nested_origin(at))? {
            if !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    Ok(roots)
}

/// The roots `given` with `--root`, relative to the working directory
/// `cwd` (an absolute one stays); canonicalised, in order and without
/// repeats. An error names the first that does not exist, cannot be read
/// or is no directory, as it was given and as a path.
pub fn named(cwd: &Path, given: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut out: Vec<PathBuf> = Vec::new();
    for g in given {
        let p = never_sync::lexical(&cwd.join(g));
        let real = directory(&p, &p.display().to_string(), "--root")
            .map_err(|e| format!("--root {}: {e}", g.display()))?;
        if !out.contains(&real) {
            out.push(real);
        }
    }
    Ok(out)
}

/// A root that gets, for one job, the files of another directory
/// (`--root-from PATH=DIR`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replaced {
    /// The root, canonicalised: where its files land and the job reads them.
    pub path: PathBuf,
    /// The directory its files come from, canonicalised.
    pub from: PathBuf,
}

/// The replacements `given` as `PATH=DIR`, each path relative to the
/// working directory `cwd` (an absolute one stays), canonicalised, in
/// order. `first` is the job's own tree. An error names the first entry
/// without `=`, one whose PATH or DIR does not exist, cannot be read or is
/// no directory (with its path), one whose PATH is `first`, lies in it or
/// holds it, one whose DIR is its PATH, and a PATH named twice.
pub fn replaced(cwd: &Path, first: &Path, given: &[String]) -> Result<Vec<Replaced>, String> {
    let first = first.canonicalize().unwrap_or_else(|_| first.to_path_buf());
    let mut out: Vec<Replaced> = Vec::new();
    for g in given {
        let bad = |why: String| format!("--root-from {g}: {why}");
        let (path, from) = g
            .split_once('=')
            .filter(|(p, d)| !p.is_empty() && !d.is_empty())
            .ok_or_else(|| bad("name the root and the directory as PATH=DIR".into()))?;
        let dir = |p: &str, what: &str| {
            let p = never_sync::lexical(&cwd.join(p));
            let real = p.canonicalize().map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    bad(format!("{what} {} does not exist", p.display()))
                } else {
                    bad(format!("{what} {} cannot be read: {e}", p.display()))
                }
            })?;
            if real.is_dir() {
                Ok(real)
            } else {
                Err(bad(format!("{what} {} is not a directory", p.display())))
            }
        };
        let r = Replaced {
            path: dir(path, "root")?,
            from: dir(from, "directory")?,
        };
        if r.path == r.from {
            return Err(bad(format!("{} is the root itself", r.from.display())));
        }
        if r.path.starts_with(&first) || first.starts_with(&r.path) {
            return Err(bad(format!(
                "the root {} is the job's own tree {}, lies in it or holds it; start the job \
                 in {} instead",
                r.path.display(),
                first.display(),
                r.from.display()
            )));
        }
        if out.iter().any(|o| o.path == r.path) {
            return Err(bad(format!("the root {} is named twice", r.path.display())));
        }
        out.push(r);
    }
    Ok(out)
}

/// The directory the files of root `root` come from: the `from` of its
/// replacement in `replaced`, else the root itself.
pub fn source<'a>(root: &'a Path, replaced: &'a [Replaced]) -> &'a Path {
    replaced
        .iter()
        .find(|r| r.path == root)
        .map_or(root, |r| r.from.as_path())
}

/// `others`, the roots of a workspace whose first root is `first`, less
/// each that is `first`, lies in `first` or lies in another of them: its
/// files go with that root's sync. The order stays.
pub fn distinct(first: &Path, others: &[PathBuf]) -> Vec<PathBuf> {
    (0..others.len())
        .filter(|&i| holder(first, others, i).is_none())
        .map(|i| others[i].clone())
        .collect()
}

/// A root of the workspace that lies in another root, `by`: it is not
/// synced on its own, so its own filters, git directories and lock-file
/// git dependencies do not apply; `by`'s sync takes it under `by`'s rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    /// The root that is dropped.
    pub root: PathBuf,
    /// The root whose sync takes it.
    pub by: PathBuf,
}

impl Held {
    /// The line the client prints on stderr when the job is synced.
    pub fn line(&self) -> String {
        format!(
            "slot: root {} is not synced on its own: it lies in root {}, whose sync takes it \
             under that root's rules (what git ignores there is sent only with {}=1, a cargo \
             build directory never)",
            self.root.display(),
            self.by.display(),
            crate::sync::SYNC_IGNORED_ENV,
        )
    }
}

/// The roots of `others` that [`distinct`] drops because they lie in
/// another root (`first` or the outermost of `others` that holds them), in
/// their order. A root named twice, or `first` named again, is no inner
/// root and is not listed.
pub fn held(first: &Path, others: &[PathBuf]) -> Vec<Held> {
    (0..others.len())
        .filter_map(|i| {
            let by = holder(first, others, i)?;
            (by != others[i]).then(|| Held {
                root: others[i].clone(),
                by: by.to_path_buf(),
            })
        })
        .collect()
}

/// The root whose sync takes `others[i]`: `first` when it lies there, else
/// the outermost other root it lies in (an earlier one when both are the
/// same path); `None` when it is synced on its own.
fn holder<'a>(first: &'a Path, others: &'a [PathBuf], i: usize) -> Option<&'a Path> {
    let r = &others[i];
    if r.starts_with(first) {
        return Some(first);
    }
    others
        .iter()
        .enumerate()
        .filter(|&(j, o)| j != i && r.starts_with(o) && (r != o || j < i))
        .map(|(_, o)| o.as_path())
        .min_by_key(|o| o.components().count())
}

/// The entry `entry` of `.slot.toml` `roots` with a leading `~/` replaced by the home
/// `home`, and each `${NAME}` and `${NAME:-default}` by the value of `NAME`
/// in `vars` (`default` when it is unset or empty, as in POSIX sh). Nothing
/// else is expanded: `$NAME` without braces, a `~` elsewhere and the text
/// of a default stay as they are. An error names the entry: an unset
/// `${NAME}` without a default, a `${` that is not one of the two forms, a
/// `~/` without a home, an entry that expands to nothing.
pub fn expand<S: BuildHasher>(
    entry: &str,
    vars: &HashMap<String, String, S>,
    home: Option<&Path>,
) -> Result<String, String> {
    expand_in(entry, vars, home, &config_origin())
}

/// [`expand`] with `origin` naming where `entry` was read, in its message.
fn expand_in<S: BuildHasher>(
    entry: &str,
    vars: &HashMap<String, String, S>,
    home: Option<&Path>,
    origin: &str,
) -> Result<String, String> {
    let bad = |why: String| format!("root `{entry}`: {why} ({origin})");
    let mut out = String::new();
    let mut rest = entry;
    if let Some(after) = entry.strip_prefix("~/") {
        let home = home.ok_or_else(|| bad("there is no home for `~/`".into()))?;
        out.push_str(&home.to_string_lossy());
        out.push('/');
        rest = after;
    }
    while let Some(at) = rest.find("${") {
        out.push_str(&rest[..at]);
        let inner = &rest[at + 2..];
        let end = inner
            .find('}')
            .ok_or_else(|| bad("a `${` is not closed".into()))?;
        let (name, default) = match inner[..end].split_once(":-") {
            Some((n, d)) => (n, Some(d)),
            None => (&inner[..end], None),
        };
        let valid = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            return Err(bad(format!(
                "`${{{}}}` is neither `${{NAME}}` nor `${{NAME:-default}}`",
                &inner[..end]
            )));
        }
        match (vars.get(name).filter(|v| !v.is_empty()), default) {
            (Some(v), _) => out.push_str(v),
            (None, Some(d)) => out.push_str(d),
            (None, None) if vars.contains_key(name) => {}
            (None, None) => {
                return Err(bad(format!(
                    "{name} is not set in the job's environment (a node gets the variables \
                     its toolchain sends and those SLOT_ENV names)"
                )));
            }
        }
        rest = &inner[end + 1..];
    }
    out.push_str(rest);
    if out.is_empty() {
        return Err(bad("it expands to an empty path".into()));
    }
    Ok(out)
}

/// Why root `tree` may not be synced for a job, or `None`: it does not lie under
/// the same-path root `root`; it is no one repository's work tree
/// (`same_path::tree_refusal`); it, its git directories or a git dependency
/// of its lock files is on a deny list, as for the job's own tree; or one
/// of its remotes matches an `origin:` pattern. The reason names the tree.
pub fn refusal(tree: &Path, root: Option<&Path>) -> Option<String> {
    let why = placement(tree, root).or_else(|| content(tree))?;
    Some(format!("{why} (root {})", tree.display()))
}

/// Why the files of directory `from` may not land at root `path` for a job
/// ([`Replaced`]), or `None`: `path` passes the rules of where a root lies
/// (below the same-path root `root`, one repository's work tree or a plain
/// folder, not on the never-sync list), and `from` the rules of what a
/// root sends ([`refusal`]: its work tree, its git directories, its lock
/// files' git dependencies, its remotes), wherever it lies. The reason
/// names both.
pub fn refusal_from(path: &Path, from: &Path, root: Option<&Path>) -> Option<String> {
    let why = placement(path, root)
        .or_else(|| {
            never_sync::of_job(&never_sync::Job {
                cwd: path,
                top: Some(path),
                git_dirs: &[],
                argv: &[],
            })
        })
        .or_else(|| same_path::tree_refusal(from, root))
        .or_else(|| content(from))?;
    Some(format!(
        "{why} (root {} from {})",
        path.display(),
        from.display()
    ))
}

/// Why a root may not keep its path `tree` on a node: it does not lie under
/// the same-path root `root`, or is no one repository's work tree.
fn placement(tree: &Path, root: Option<&Path>) -> Option<String> {
    if same_path::applies(tree, root) {
        return same_path::tree_refusal(tree, root);
    }
    Some(match root {
        Some(r) => format!(
            "it lies outside the same-path root {}, so it cannot keep its path on a node",
            r.display()
        ),
        None => "no same-path root is known".into(),
    })
}

/// Why the files of `tree` may not leave this machine for a node: it, its
/// git directories or a git dependency of its lock files is on a deny
/// list, or one of its remotes matches an `origin:` pattern or none the
/// allow list names.
fn content(tree: &Path) -> Option<String> {
    never_sync::of_job(&never_sync::Job {
        cwd: tree,
        top: Some(tree),
        git_dirs: &same_path::git_dirs(tree),
        argv: &[],
    })
    .or_else(|| crate::git_deps::of_job(Some(tree), tree))
    .or_else(|| match crate::git_deps::lists() {
        Ok(lists) => crate::git_deps::remote_denied(tree, &lists, &crate::git_deps::Lookup::here()),
        Err(e) => Some(format!(
            "{}list unreadable ({e})",
            never_sync::REASON_PREFIX
        )),
    })
    .or_else(|| crate::allow_origins::refusal(Some(tree)))
}

/// The roots of a job's workspace after the first, `first` (the checkout
/// of the working directory): the roots `.slot.toml` at the checkout's top
/// `top` names, expanded with the job's variables `vars` and the client's
/// home `home` ([`resolve`]), then the roots `named` with `--root`
/// ([`named`]), then the roots each of those brings with its own
/// `.slot.toml` ([`nested`]), less each that another root holds
/// ([`distinct`]); each checked ([`refusal`]) against the same-path root
/// `root`. Without a
/// checkout (`top` is `None`) only the named ones and those they bring. A
/// `.slot.toml` at `top` that does not parse names none (the client reports
/// it where it reads `local`); one of another root ends the gather. A root
/// in `replaced` is checked with the directory its files come from
/// ([`refusal_from`]); one that another root holds is missing: that root's
/// sync would bring its own copy there.
pub fn check<S: BuildHasher>(
    top: Option<&Path>,
    first: &Path,
    named: &[PathBuf],
    root: Option<&Path>,
    vars: &HashMap<String, String, S>,
    home: Option<&Path>,
    replaced: &[Replaced],
) -> Result<Vec<PathBuf>, Problem> {
    let listed = listed(top, named, vars, home, replaced).map_err(Problem::Missing)?;
    for h in held(first, &listed) {
        if let Some(r) = replaced.iter().find(|r| r.path == h.root) {
            return Err(Problem::Missing(format!(
                "--root-from: the root {} lies in root {}, whose sync sends that root's own \
                 files there, not those of {}",
                r.path.display(),
                h.by.display(),
                r.from.display()
            )));
        }
    }
    let roots = distinct(first, &listed);
    for r in &roots {
        let why = match replaced.iter().find(|x| x.path == *r) {
            Some(x) => refusal_from(&x.path, &x.from, root),
            None => refusal(r, root),
        };
        if let Some(why) = why {
            return Err(Problem::Refused(why));
        }
    }
    Ok(roots)
}

/// The roots of [`check`] before they are checked; an error names a root
/// of a `.slot.toml` that does not expand or is no directory ([`resolve`]),
/// or a root whose `.slot.toml` does not parse ([`nested`]).
pub fn gather<S: BuildHasher>(
    top: Option<&Path>,
    first: &Path,
    named: &[PathBuf],
    vars: &HashMap<String, String, S>,
    home: Option<&Path>,
    replaced: &[Replaced],
) -> Result<Vec<PathBuf>, String> {
    Ok(distinct(first, &listed(top, named, vars, home, replaced)?))
}

/// The roots [`gather`] drops because another root holds them ([`held`]),
/// for the client to name when it syncs the job; none when a root of
/// `.slot.toml` does not resolve.
pub fn held_of<S: BuildHasher>(
    top: Option<&Path>,
    first: &Path,
    named: &[PathBuf],
    vars: &HashMap<String, String, S>,
    home: Option<&Path>,
    replaced: &[Replaced],
) -> Vec<Held> {
    listed(top, named, vars, home, replaced)
        .map(|roots| held(first, &roots))
        .unwrap_or_default()
}

/// A root of a job's workspace by the path the job names it with and the
/// directory that path resolves to (issue #234): `../core` of the tree at
/// `<dir>/core`, and `<elsewhere>/core` when `<dir>/core` is a symbolic link
/// to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedRoot {
    /// The path the job names the root by, absolute, links not resolved.
    pub path: PathBuf,
    /// The root, canonicalised: what is checked and synced.
    pub real: PathBuf,
    /// The links a same-path node is to make so that `path` resolves there
    /// as here ([`links`]), or why none of them is made.
    pub links: Result<Vec<Link>, String>,
}

/// The roots of a job's workspace by the paths the job names them with,
/// each with the links on its path a same-path node is to make, read once
/// before anything is synced ([`names`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Names {
    /// Every root named, in order: `.slot.toml` first, then `--root`, then
    /// those the roots' own `.slot.toml` files name ([`nested`]).
    pub roots: Vec<NamedRoot>,
}

/// The links of [`Names::accepted`]: those to make, each once, and one
/// line for each root whose links are not made.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Accepted {
    /// The links to make, in order.
    pub links: Vec<Link>,
    /// `(named path, why)` of each root none of whose links is made.
    pub refused: Vec<(PathBuf, String)>,
}

impl Names {
    /// The links of every root whose links are made, each once, with no
    /// check against what was synced (tests and callers that sync nothing).
    pub fn links(&self) -> Vec<Link> {
        self.accepted(|_| true).links
    }

    /// The links to make for the roots whose resolved directory `synced`
    /// says a sync sent (the job's tree or another root, or a directory in
    /// one), each once; and for each other root with a link on its path
    /// why none is made: its chain refused ([`links`]), or it resolved,
    /// when its links were read, to a directory no root's sync sent (it
    /// changed between the two reads).
    pub fn accepted(&self, synced: impl Fn(&Path) -> bool) -> Accepted {
        let mut out = Accepted::default();
        for n in self.roots.iter().filter(|n| n.path != n.real) {
            let made = match &n.links {
                Ok(_) if !synced(&n.real) => Err(format!(
                    "it resolved to {} when its links were read, which no root's sync sent",
                    n.real.display()
                )),
                Ok(l) => Ok(l),
                Err(why) => Err(why.clone()),
            };
            match made {
                Ok(links) => {
                    for l in links {
                        if !out.links.iter().any(|f| f.path == l.path) {
                            out.links.push(l.clone());
                        }
                    }
                }
                Err(why) => {
                    if !out.refused.iter().any(|(p, _)| *p == n.path) {
                        out.refused.push((n.path.clone(), why));
                    }
                }
            }
        }
        out
    }

    /// The path the job names root `real` by: the first named path that
    /// resolves to it and whose links are made, else `real` itself.
    pub fn path_of<'a>(&'a self, real: &'a Path) -> &'a Path {
        self.roots
            .iter()
            .find(|n| n.real == real && n.links.is_ok())
            .map_or(real, |n| n.path.as_path())
    }
}

/// The `.slot.toml` roots at the checkout's top `top` (expanded with `vars`
/// and `home` as [`resolve`] does), then the roots `given` with `--root`
/// relative to `cwd`, then the roots each brings with its own `.slot.toml`
/// as [`nested`] reads them (a path one of them names already is not named
/// again), each by the path it is named with and the directory it resolves
/// to, in order, with the links on its path below the same-path root
/// `below` ([`links`]). A root's links are refused when a link's path is
/// one `denied` names (the never-sync list), or when the chain does not end
/// at the directory the root resolves to. A root that does not expand or
/// resolve to a directory, and the roots a `.slot.toml` that does not parse
/// would name, are left out: [`check`] reports them. A root in `replaced`
/// brings the roots of its source's `.slot.toml`, relative to the root.
#[allow(clippy::too_many_arguments)]
pub fn names<S: BuildHasher>(
    top: Option<&Path>,
    cwd: &Path,
    given: &[PathBuf],
    vars: &HashMap<String, String, S>,
    home: Option<&Path>,
    below: Option<&Path>,
    denied: &dyn Fn(&Path) -> Option<String>,
    replaced: &[Replaced],
) -> Names {
    let named_root = |path: PathBuf| {
        let real = path.canonicalize().ok().filter(|r| r.is_dir())?;
        let links = if path == real {
            Ok(Vec::new())
        } else {
            chain_links(&path, &real, below, denied)
        };
        Some(NamedRoot { path, real, links })
    };
    // The entries of the `.slot.toml` in `dir` (its source's for a
    // replaced root), relative to `dir`.
    let entries = |dir: &Path| -> Vec<PathBuf> {
        RepoConfig::load(source(dir, replaced))
            .map(|c| {
                c.roots
                    .iter()
                    .filter_map(|d| {
                        Some(never_sync::lexical(&dir.join(expand(d, vars, home).ok()?)))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let declared = top.map(entries).unwrap_or_default();
    let named = given
        .iter()
        .map(|g| never_sync::lexical(&cwd.join(g)))
        .chain(replaced.iter().map(|r| r.path.clone()));
    let mut roots: Vec<NamedRoot> = declared
        .into_iter()
        .chain(named)
        .filter_map(named_root)
        .collect();
    // Each directory's `.slot.toml` once: the top's is read above.
    let mut read: Vec<PathBuf> = top
        .and_then(|t| t.canonicalize().ok())
        .into_iter()
        .collect();
    let mut i = 0;
    while let Some(real) = roots.get(i).map(|n| n.real.clone()) {
        i += 1;
        if read.contains(&real) {
            continue;
        }
        for path in entries(&real) {
            if !roots.iter().any(|n| n.path == path)
                && let Some(n) = named_root(path)
            {
                roots.push(n);
            }
        }
        read.push(real);
    }
    Names { roots }
}

/// [`links`] of `path`, refused when a link's path is one `denied` names or
/// when the chain does not end at `real`.
fn chain_links(
    path: &Path,
    real: &Path,
    below: Option<&Path>,
    denied: &dyn Fn(&Path) -> Option<String>,
) -> Result<Vec<Link>, String> {
    let (found, end) = links(path, below)?;
    if let Some((l, why)) = found
        .iter()
        .find_map(|l| denied(&l.path).map(|why| (l, why)))
    {
        return Err(format!("link {} is not sent: {why}", l.path.display()));
    }
    if end.canonicalize().ok().as_deref() != Some(real) {
        return Err(format!(
            "its links lead to {}, not to {}, the directory it resolves to",
            end.display(),
            real.display()
        ));
    }
    Ok(found)
}

/// A symbolic link on the path a job names a root by (issue #234).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// The link, absolute; the same path on a same-path node.
    pub path: PathBuf,
    /// Its target text, as read here.
    pub target: PathBuf,
}

/// How many links one path may lead through, as the kernel's `ELOOP` bound.
const MAX_LINKS: usize = 40;

/// The symbolic links the absolute path `path` leads through below the
/// same-path root `below`, in the order they are met (a link in a link's
/// target included), and the path they lead to: a node that makes them
/// resolves `path` as this machine does. The part of `path` up to `below`
/// is the node's own layout and is not read. An error, and no link at all,
/// when the chain leaves `below`: `path` does not lie below it, a link lies
/// directly in it, a link's target resolves to `below` or outside it, or
/// the chain has more than [`MAX_LINKS`] links; and without `below`.
pub fn links(path: &Path, below: Option<&Path>) -> Result<(Vec<Link>, PathBuf), String> {
    let Some(below) = below else {
        return Err("no same-path root is known".into());
    };
    let below = never_sync::lexical(below);
    let mut out: Vec<Link> = Vec::new();
    let mut cur = never_sync::lexical(path);
    for _ in 0..=MAX_LINKS {
        let rel = match cur.strip_prefix(&below) {
            Ok(r) if !r.as_os_str().is_empty() => r.to_path_buf(),
            _ => {
                return Err(format!(
                    "{} is not below the same-path root {}",
                    cur.display(),
                    below.display()
                ));
            }
        };
        let parts: Vec<_> = rel.components().collect();
        let mut at = below.clone();
        let mut next = None;
        for (i, part) in parts.iter().enumerate() {
            at.push(part);
            let Ok(target) = std::fs::read_link(&at) else {
                continue;
            };
            let dir = at.parent().unwrap_or(Path::new("/")).to_path_buf();
            if dir == below {
                return Err(format!(
                    "link {} lies directly in the same-path root {}",
                    at.display(),
                    below.display()
                ));
            }
            let to = never_sync::lexical(&dir.join(&target));
            if !to.starts_with(&below) || to == below {
                return Err(format!(
                    "link {} leads to {}, outside the same-path root {}",
                    at.display(),
                    to.display(),
                    below.display()
                ));
            }
            if !out.iter().any(|l| l.path == at) {
                out.push(Link {
                    path: at.clone(),
                    target,
                });
            }
            let mut n = to;
            n.extend(&parts[i + 1..]);
            next = Some(n);
            break;
        }
        match next {
            Some(n) => cur = n,
            None => return Ok((out, cur)),
        }
    }
    Err(format!(
        "{} leads through more than {MAX_LINKS} links",
        path.display()
    ))
}

/// The roots of `.slot.toml` at `top` ([`resolve`]), then those `named`
/// and those `replaced` that it does not list, then those each brings
/// ([`nested`]).
fn listed<S: BuildHasher>(
    top: Option<&Path>,
    named: &[PathBuf],
    vars: &HashMap<String, String, S>,
    home: Option<&Path>,
    replaced: &[Replaced],
) -> Result<Vec<PathBuf>, String> {
    let config = top.and_then(|t| Some((t, RepoConfig::load(t).ok()?)));
    let mut roots = match config {
        Some((t, c)) => resolve(t, &c.roots, vars, home)?,
        None => Vec::new(),
    };
    for n in named.iter().chain(replaced.iter().map(|r| &r.path)) {
        if !roots.contains(n) {
            roots.push(n.clone());
        }
    }
    nested(top, roots, vars, home, replaced)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roots_resolve_against_the_top_once_each() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let top = root.join("g/app");
        std::fs::create_dir_all(&top).unwrap();
        std::fs::create_dir_all(root.join("specs")).unwrap();
        std::fs::write(root.join("file"), "").unwrap();
        let abs = root.join("specs").display().to_string();
        let none = HashMap::new();
        let got = resolve(&top, &["../../specs".into(), abs], &none, None).unwrap();
        assert_eq!(got, [root.join("specs")]);
        let e = resolve(&top, &["../nope".into()], &none, None).unwrap_err();
        assert!(
            e.contains(&format!("{} does not exist", root.join("g/nope").display())),
            "{e}"
        );
        let e = resolve(&top, &["../../file".into()], &none, None).unwrap_err();
        assert!(e.contains("is not a directory"), "{e}");
    }

    fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn an_entry_follows_the_variable_its_default_and_the_home() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let top = root.join("app");
        std::fs::create_dir_all(&top).unwrap();
        std::fs::create_dir_all(root.join("specs")).unwrap();
        std::fs::create_dir_all(root.join("checkout/specs")).unwrap();
        let entry = ["${SPECS_DIR:-../specs}".to_string()];
        let other = root.join("checkout/specs");
        let want = vec![other.clone()];
        let set = vars(&[("SPECS_DIR", other.to_str().unwrap())]);
        assert_eq!(resolve(&top, &entry, &set, None).unwrap(), want);
        assert_eq!(
            resolve(&top, &entry, &vars(&[]), None).unwrap(),
            [root.join("specs")]
        );
        assert_eq!(
            resolve(&top, &entry, &vars(&[("SPECS_DIR", "")]), None).unwrap(),
            [root.join("specs")]
        );
        let rel = vars(&[("SPECS_DIR", "../checkout/specs")]);
        assert_eq!(resolve(&top, &entry, &rel, None).unwrap(), want);
        assert_eq!(
            resolve(&top, &["~/checkout/specs".into()], &vars(&[]), Some(&root)).unwrap(),
            want
        );
        let e = resolve(&top, &["${SPECS_DIR}".into()], &vars(&[]), None).unwrap_err();
        assert!(e.contains("SPECS_DIR is not set"), "{e}");
        assert!(e.contains("${SPECS_DIR}"), "{e}");
        let e = resolve(&top, &entry, &vars(&[("SPECS_DIR", "/nope")]), None).unwrap_err();
        assert!(
            e.contains("root /nope (`${SPECS_DIR:-../specs}`) does not exist"),
            "{e}"
        );
        let e = resolve(&top, &["~/specs".into()], &vars(&[]), None).unwrap_err();
        assert!(e.contains("no home"), "{e}");
    }

    #[test]
    fn only_braced_variables_and_a_leading_tilde_are_expanded() {
        let home = Path::new("/h");
        let v = vars(&[("A", "x"), ("E", "")]);
        let ok = |s: &str| expand(s, &v, Some(home)).unwrap();
        assert_eq!(ok("$A/b"), "$A/b");
        assert_eq!(ok("a/~/b"), "a/~/b");
        assert_eq!(ok("~"), "~");
        assert_eq!(ok("~/${A}/y"), "/h/x/y");
        assert_eq!(ok("${A}${A:-d}"), "xx");
        assert_eq!(ok("${E:-d}/${B:-../s}"), "d/../s");
        assert_eq!(ok("${B:-~/s}"), "~/s");
        assert_eq!(ok("${E}x"), "x");
        for bad in ["${A", "${}", "${1A}", "${A-x}", "${A:=x}", "${A B}"] {
            let e = expand(bad, &v, Some(home)).unwrap_err();
            assert!(e.contains(bad), "{bad}: {e}");
        }
        let e = expand("${E}", &v, Some(home)).unwrap_err();
        assert!(e.contains("empty"), "{e}");
    }

    #[test]
    fn a_root_outside_the_same_path_root_is_refused_by_name() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let tree = root.join("specs");
        std::fs::create_dir_all(tree.join(".git")).unwrap();
        let other = root.join("elsewhere");
        let why = refusal(&tree, Some(&other)).unwrap();
        assert!(why.contains("outside the same-path root"), "{why}");
        assert!(
            why.ends_with(&format!("(root {})", tree.display())),
            "{why}"
        );
    }

    #[test]
    fn named_roots_resolve_against_the_working_directory_once_each() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let cwd = root.join("app/sub");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::write(root.join("file"), "").unwrap();
        let abs = root.join("lib");
        let got = named(&cwd, &["../../lib".into(), abs.clone()]).unwrap();
        assert_eq!(got, [abs]);
        let e = named(&cwd, &["../nope".into()]).unwrap_err();
        assert!(e.starts_with("--root ../nope: root "), "{e}");
        assert!(
            e.contains(&format!(
                "{} does not exist",
                root.join("app/nope").display()
            )),
            "{e}"
        );
        let e = named(&cwd, &["../../file".into()]).unwrap_err();
        assert!(e.contains("is not a directory"), "{e}");
    }

    #[test]
    fn a_root_that_another_root_holds_is_dropped() {
        let p = |s: &str| PathBuf::from(s);
        let first = p("/w/app");
        let got = distinct(
            &first,
            &[
                p("/w/app/vendor"),
                p("/w/lib/sub"),
                p("/w/lib"),
                p("/w/other"),
                p("/w/lib"),
                p("/w/application"),
            ],
        );
        assert_eq!(got, [p("/w/lib"), p("/w/other"), p("/w/application")]);
    }

    #[test]
    fn a_dropped_inner_root_is_named_with_the_root_that_holds_it() {
        let p = |s: &str| PathBuf::from(s);
        let first = p("/w/app");
        let others = [
            p("/w/app/.tools/tool"),
            p("/w/lib/a/b"),
            p("/w/lib/a"),
            p("/w/lib"),
            p("/w/app"),
            p("/w/lib"),
            p("/w/other"),
        ];
        let held = |root: &str, by: &str| Held {
            root: p(root),
            by: p(by),
        };
        assert_eq!(
            super::held(&first, &others),
            [
                held("/w/app/.tools/tool", "/w/app"),
                held("/w/lib/a/b", "/w/lib"),
                held("/w/lib/a", "/w/lib"),
            ],
            "a repeat and the first root named again are no inner roots"
        );
        let line = held("/w/app/.tools/tool", "/w/app").line();
        assert!(
            line.starts_with(
                "slot: root /w/app/.tools/tool is not synced on its own: it lies in root /w/app,"
            ),
            "{line}"
        );
        assert!(line.contains("SLOT_SYNC_IGNORED=1"), "{line}");
    }

    /// Issue #234: the links a path leads through below the same-path root,
    /// in order, a link in a link's target included, and where they lead;
    /// a link directly in the root, a target outside it, a path outside it
    /// and no root at all make an error naming why; a plain path has none.
    #[test]
    fn the_links_on_a_roots_path_below_the_same_path_root_are_found_in_order() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let home = root.join("home");
        let w = home.join("w");
        std::fs::create_dir_all(home.join("elsewhere/ws/demos/ui")).unwrap();
        std::fs::create_dir_all(home.join("store/core")).unwrap();
        std::fs::create_dir_all(&w).unwrap();
        std::os::unix::fs::symlink("../elsewhere/ws", w.join("ws")).unwrap();
        std::os::unix::fs::symlink(home.join("elsewhere/core"), w.join("core")).unwrap();
        std::os::unix::fs::symlink(home.join("store/core"), home.join("elsewhere/core")).unwrap();
        std::os::unix::fs::symlink(home.join("store"), home.join("top")).unwrap();
        std::os::unix::fs::symlink(&root, w.join("up")).unwrap();
        let link = |p: PathBuf, t: &str| Link {
            path: p,
            target: PathBuf::from(t),
        };
        assert_eq!(
            links(&w.join("ws/demos/ui"), Some(&home)),
            Ok((
                vec![link(w.join("ws"), "../elsewhere/ws")],
                home.join("elsewhere/ws/demos/ui")
            ))
        );
        let elsewhere = home.join("elsewhere/core");
        let store = home.join("store/core");
        assert_eq!(
            links(&w.join("core"), Some(&home)),
            Ok((
                vec![
                    link(w.join("core"), elsewhere.to_str().unwrap()),
                    link(elsewhere.clone(), store.to_str().unwrap()),
                ],
                store.clone()
            )),
            "a link in a link's target"
        );
        assert_eq!(links(&store, Some(&home)), Ok((vec![], store.clone())));
        let err = |p: &Path, b: Option<&Path>| links(p, b).unwrap_err();
        let e = err(&home.join("top/core"), Some(&home));
        assert!(e.contains("lies directly in the same-path root"), "{e}");
        let e = err(&w.join("core"), Some(&w));
        assert!(e.contains("lies directly in the same-path root"), "{e}");
        let e = err(&w.join("up/x"), Some(&home));
        assert!(e.contains("outside the same-path root"), "{e}");
        let e = err(&root.join("x"), Some(&home));
        assert!(e.contains("is not below the same-path root"), "{e}");
        let e = err(&w.join("core"), None);
        assert!(e.contains("no same-path root"), "{e}");
    }

    /// Issue #234, review of PR #235: a root's links are made only when
    /// the whole chain stays below the same-path root. A link whose target
    /// leads out of it, or a chain through a link directly in it, makes
    /// none of that root's links, not the part of the chain that was below.
    #[test]
    fn a_chain_that_leaves_the_same_path_root_makes_no_link() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path().canonicalize().unwrap();
        let home = base.join("home");
        let top = home.join("w/app");
        std::fs::create_dir_all(&top).unwrap();
        std::fs::create_dir_all(base.join("outside/core")).unwrap();
        std::fs::create_dir_all(home.join("store/ws/ui")).unwrap();
        // w/core -> <outside the root>/core
        std::os::unix::fs::symlink(base.join("outside/core"), home.join("w/core")).unwrap();
        // w/ws -> ../top/ws, and top -> store: a link directly in the root.
        std::os::unix::fs::symlink("../top/ws", home.join("w/ws")).unwrap();
        std::os::unix::fs::symlink(home.join("store"), home.join("top")).unwrap();
        let none = HashMap::new();
        for entry in ["../core", "../ws/ui"] {
            std::fs::write(
                top.join(repo_config::FILE),
                format!("roots = [\"{entry}\"]\n"),
            )
            .unwrap();
            let got = names(
                Some(&top),
                &top,
                &[],
                &none,
                None,
                Some(&home),
                &|_| None,
                &[],
            );
            assert_eq!(got.roots.len(), 1, "{entry}: {got:?}");
            assert_eq!(got.links(), [], "{entry}: no link of this root is made");
            let refused = got.accepted(|_| true).refused;
            assert_eq!(refused.len(), 1, "{entry}: one line: {refused:?}");
            assert!(refused[0].1.contains("same-path root"), "{refused:?}");
        }
    }

    /// Issue #234: every root by the path it is named with and the root it
    /// resolves to, `.slot.toml` first, and the links on those paths once
    /// each; a root that does not resolve is left out.
    #[test]
    fn names_pair_each_root_with_the_path_it_is_named_by() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let top = root.join("w/app");
        let real = root.join("elsewhere/core");
        for d in [&top, &real, &root.join("lib")] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::os::unix::fs::symlink(&real, root.join("w/core")).unwrap();
        std::fs::write(
            top.join(repo_config::FILE),
            "roots = [\"../core\", \"../nope\", \"../../lib\"]\n",
        )
        .unwrap();
        let none = HashMap::new();
        let got = names(
            Some(&top),
            &top,
            &["../core".into()],
            &none,
            None,
            Some(&root),
            &|_| None,
            &[],
        );
        let link = Link {
            path: root.join("w/core"),
            target: real.clone(),
        };
        let named = |p: PathBuf, r: PathBuf, l: Vec<Link>| NamedRoot {
            path: p,
            real: r,
            links: Ok(l),
        };
        assert_eq!(
            got.roots,
            [
                named(root.join("w/core"), real.clone(), vec![link.clone()]),
                named(root.join("lib"), root.join("lib"), vec![]),
                named(root.join("w/core"), real.clone(), vec![link.clone()]),
            ]
        );
        assert_eq!(got.links(), std::slice::from_ref(&link));
        assert_eq!(got.path_of(&real), root.join("w/core"));
        assert_eq!(got.path_of(&root.join("lib")), root.join("lib"));
        assert_eq!(got.path_of(Path::new("/other")), Path::new("/other"));
        // Review of PR #235, F6: a root that resolved, when its links were
        // read, to a directory no root's sync sent gets none of its links.
        let changed = got.accepted(|r| r != real);
        assert_eq!(changed.links, []);
        assert_eq!(changed.refused.len(), 1, "{changed:?}");
        assert_eq!(changed.refused[0].0, root.join("w/core"));
        assert!(
            changed.refused[0].1.contains("which no root's sync sent"),
            "{changed:?}"
        );
        // F4: a link on a never-sync prefix refuses the root's links, and
        // the root is then named by its own path.
        let w = root.join("w");
        let denied = |p: &Path| p.starts_with(&w).then(|| "never sync: w".to_string());
        let got = names(
            Some(&top),
            &top,
            &[],
            &none,
            None,
            Some(&root),
            &denied,
            &[],
        );
        assert_eq!(got.links(), []);
        let refused = got.accepted(|_| true).refused;
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(
            refused[0].1.contains(&format!(
                "link {} is not sent: never sync: w",
                root.join("w/core").display()
            )),
            "{refused:?}"
        );
        assert_eq!(got.path_of(&real), real);
    }

    #[test]
    fn the_named_roots_follow_the_config_ones_and_a_bad_config_names_none() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let top = root.join("app");
        for d in ["app", "specs", "lib"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(top.join(repo_config::FILE), "roots = [\"../specs\"]\n").unwrap();
        let none = HashMap::new();
        let lib = vec![root.join("lib"), root.join("specs")];
        let got = gather(Some(&top), &top, &lib, &none, None, &[]).unwrap();
        assert_eq!(got, [root.join("specs"), root.join("lib")]);
        let got = gather(None, &top, &lib[..1], &none, None, &[]).unwrap();
        assert_eq!(got, [root.join("lib")], "no checkout: only the named ones");
        std::fs::write(top.join(repo_config::FILE), "rots = 1\n").unwrap();
        let got = gather(Some(&top), &top, &[], &none, None, &[]).unwrap();
        assert_eq!(got, Vec::<PathBuf>::new());
    }

    /// `dirs` under `root`, each created, and `<root>/<dir>/.slot.toml`
    /// with `roots` set to `entries` for each `(dir, entries)` of `configs`.
    fn layout(root: &Path, dirs: &[&str], configs: &[(&str, &[&str])]) {
        for d in dirs {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for (d, entries) in configs {
            let list: Vec<String> = entries.iter().map(|e| format!("\"{e}\"")).collect();
            std::fs::write(
                root.join(d).join(repo_config::FILE),
                format!("roots = [{}]\n", list.join(", ")),
            )
            .unwrap();
        }
    }

    /// A root brings the roots its own `.slot.toml` names, relative to that
    /// root, and theirs, breadth first, after the roots the job names: the
    /// job started in `app` with `--root ../adapters`, whose `.slot.toml`
    /// names `../systems`, gets both; `systems` names `../std`, which
    /// comes too. A root with no `.slot.toml` brings none.
    #[test]
    fn a_roots_own_slot_toml_brings_its_roots_transitively() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        layout(
            &root,
            &["app", "adapters", "systems", "std", "lib"],
            &[("adapters", &["../systems"]), ("systems", &["../std"])],
        );
        let top = root.join("app");
        let none = HashMap::new();
        let named = vec![root.join("adapters"), root.join("lib")];
        let got = gather(Some(&top), &top, &named, &none, None, &[]).unwrap();
        let want = ["adapters", "lib", "systems", "std"].map(|d| root.join(d));
        assert_eq!(got, want);
        let got = gather(None, &top, &named, &none, None, &[]).unwrap();
        assert_eq!(got, want, "without a checkout the named roots bring theirs");
        // The tree's own `.slot.toml` brings a root whose `.slot.toml`
        // brings one more.
        layout(&root, &[], &[("app", &["../adapters"])]);
        let got = gather(Some(&top), &top, &[], &none, None, &[]).unwrap();
        assert_eq!(got, ["adapters", "systems", "std"].map(|d| root.join(d)));
    }

    /// A cycle is read once: the tree `app` names `b`, `b` names `app` and
    /// `c`, `c` names `b`. `app` is the job's tree, not another root, and
    /// is not named as one held in itself. Two named roots that name each
    /// other end too.
    #[test]
    fn a_cycle_of_roots_is_read_once() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        layout(
            &root,
            &["app", "b", "c"],
            &[
                ("app", &["../b"]),
                ("b", &["../app", "../c"]),
                ("c", &["../b"]),
            ],
        );
        let top = root.join("app");
        let none = HashMap::new();
        let got = gather(Some(&top), &top, &[], &none, None, &[]).unwrap();
        assert_eq!(got, [root.join("b"), root.join("c")]);
        assert_eq!(held_of(Some(&top), &top, &[], &none, None, &[]), []);
        std::fs::remove_file(top.join(repo_config::FILE)).unwrap();
        layout(&root, &[], &[("b", &["../c"]), ("c", &["../b"])]);
        let got = gather(Some(&top), &top, &[root.join("b")], &none, None, &[]).unwrap();
        assert_eq!(got, [root.join("b"), root.join("c")]);
        let got = gather(Some(&top), &top, &[root.join("c")], &none, None, &[]).unwrap();
        assert_eq!(got, [root.join("c"), root.join("b")]);
    }

    /// A root that several `.slot.toml` files name, or that is named both
    /// with `--root` and in a `.slot.toml`, is listed once, where it was
    /// first named; one named by an absolute path and by a relative one
    /// too.
    #[test]
    fn a_root_named_twice_is_listed_once() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let abs = root.join("d").display().to_string();
        layout(
            &root,
            &["app", "b", "c", "d"],
            &[
                ("app", &["../b", "../c"]),
                ("b", &["../c", "../d", "../d"]),
                ("c", &[abs.as_str(), "../b"]),
            ],
        );
        let top = root.join("app");
        let none = HashMap::new();
        let want = ["b", "c", "d"].map(|d| root.join(d));
        assert_eq!(
            gather(Some(&top), &top, &[], &none, None, &[]).unwrap(),
            want
        );
        let got = gather(Some(&top), &top, &[root.join("d")], &none, None, &[]).unwrap();
        assert_eq!(got, want, "named with --root and in a root's .slot.toml");
    }

    /// A root a root's `.slot.toml` names that does not exist ends the
    /// gather with its path and the file that names it, as a missing root
    /// of the tree's own `.slot.toml` does; so does one that is no
    /// directory, an entry that does not expand, and a root's `.slot.toml`
    /// that does not parse: its roots are not known, so it is not skipped.
    #[test]
    fn a_missing_nested_root_fails_with_its_path_and_the_file_that_names_it() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        layout(
            &root,
            &["app", "adapters", "systems"],
            &[("adapters", &["../systems"]), ("systems", &["../nope"])],
        );
        std::fs::write(root.join("file"), "").unwrap();
        let top = root.join("app");
        let none = HashMap::new();
        let named = [root.join("adapters")];
        let file = |d: &str| root.join(d).join(repo_config::FILE).display().to_string();
        let e = gather(Some(&top), &top, &named, &none, None, &[]).unwrap_err();
        assert!(
            e.contains(&format!(
                "root {} does not exist",
                root.join("nope").display()
            )),
            "{e}"
        );
        assert!(e.contains(&format!("({} `roots`)", file("systems"))), "{e}");
        assert_eq!(
            check(Some(&top), &top, &named, Some(&root), &none, None, &[]),
            Err(Problem::Missing(e))
        );
        assert_eq!(held_of(Some(&top), &top, &named, &none, None, &[]), []);
        layout(&root, &[], &[("systems", &["../file"])]);
        let e = gather(Some(&top), &top, &named, &none, None, &[]).unwrap_err();
        assert!(e.contains("is not a directory"), "{e}");
        assert!(e.contains(&file("systems")), "{e}");
        layout(&root, &[], &[("systems", &["${SPECS_DIR}"])]);
        let e = gather(Some(&top), &top, &named, &none, None, &[]).unwrap_err();
        assert!(e.contains("SPECS_DIR is not set"), "{e}");
        assert!(e.contains(&file("systems")), "{e}");
        std::fs::write(root.join("systems").join(repo_config::FILE), "rots = 1\n").unwrap();
        let e = gather(Some(&top), &top, &named, &none, None, &[]).unwrap_err();
        assert!(
            e.starts_with(&format!(
                "root {}: {}",
                root.join("systems").display(),
                file("systems")
            )),
            "{e}"
        );
    }

    /// Issue #234 for a root a root names: the root `../core` that
    /// `adapters`' `.slot.toml` names, where `<w>/core` is a link, is named
    /// by that path with the link on it, after the roots the job names; a
    /// cycle back to `adapters` and to the tree adds nothing.
    #[test]
    fn names_follow_a_roots_own_slot_toml_with_the_links_on_its_paths() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let w = root.join("w");
        let real = root.join("elsewhere/core");
        layout(
            &root,
            &["w/app", "w/adapters", "elsewhere/core"],
            &[
                ("w/adapters", &["../core", "../app"]),
                ("elsewhere/core", &["../../w/adapters"]),
            ],
        );
        std::os::unix::fs::symlink(&real, w.join("core")).unwrap();
        let top = w.join("app");
        let none = HashMap::new();
        let got = names(
            Some(&top),
            &top,
            &["../adapters".into()],
            &none,
            None,
            Some(&root),
            &|_| None,
            &[],
        );
        let link = Link {
            path: w.join("core"),
            target: real.clone(),
        };
        let named = |p: PathBuf, r: PathBuf, l: Vec<Link>| NamedRoot {
            path: p,
            real: r,
            links: Ok(l),
        };
        assert_eq!(
            got.roots,
            [
                named(w.join("adapters"), w.join("adapters"), vec![]),
                named(w.join("core"), real.clone(), vec![link.clone()]),
                named(top.clone(), top.clone(), vec![]),
            ]
        );
        assert_eq!(got.path_of(&real), w.join("core"));
    }

    /// `--root-from PATH=DIR`: both relative to the working directory,
    /// canonicalised; a missing DIR or PATH, a file, an entry without `=`,
    /// DIR the same as PATH, a PATH that is the job's tree, lies in it or
    /// holds it, and a PATH named twice each end the call with a line that
    /// names the entry and the path.
    #[test]
    fn a_replacement_names_two_directories_and_never_the_jobs_tree() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        layout(&root, &["app/sub", "cir", "wt/cir", "plain"], &[]);
        std::fs::write(root.join("file"), "").unwrap();
        let top = root.join("app");
        let cwd = top.join("sub");
        let ok = replaced(&cwd, &top, &["../../cir=../../wt/cir".into()]).unwrap();
        assert_eq!(
            ok,
            [Replaced {
                path: root.join("cir"),
                from: root.join("wt/cir"),
            }]
        );
        assert_eq!(source(&root.join("cir"), &ok), root.join("wt/cir"));
        assert_eq!(source(&root.join("plain"), &ok), root.join("plain"));
        let err = |g: &str| replaced(&cwd, &top, &[g.to_string()]).unwrap_err();
        let e = err("../../cir=../../wt/nope");
        assert_eq!(
            e,
            format!(
                "--root-from ../../cir=../../wt/nope: directory {} does not exist",
                root.join("wt/nope").display()
            )
        );
        let e = err("../../nope=../../wt/cir");
        assert!(
            e.contains(&format!(
                "root {} does not exist",
                root.join("nope").display()
            )),
            "{e}"
        );
        assert!(err("../../cir=../../file").contains("is not a directory"));
        assert!(err("../../cir").contains("PATH=DIR"));
        assert!(err("=../../cir").contains("PATH=DIR"));
        assert!(err("../../cir=../../cir").contains("is the root itself"));
        for own in ["..", ".", "../.."] {
            let e = err(&format!("{own}=../../wt/cir"));
            assert!(e.contains("the job's own tree"), "{own}: {e}");
        }
        let e = replaced(
            &cwd,
            &top,
            &[
                "../../cir=../../wt/cir".into(),
                "../../cir=../../plain".into(),
            ],
        )
        .unwrap_err();
        assert!(e.contains("named twice"), "{e}");
    }

    /// A replaced root is a root of the job whether or not anything else
    /// names it, brings the roots of its source's `.slot.toml` (relative
    /// to the root), and passes its checks with that source; a replaced
    /// root that another root holds is missing, by name.
    #[test]
    fn a_replaced_root_is_a_root_read_from_its_source() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        layout(
            &root,
            &["app", "cir", "wt/cir", "systems", "lib/inner", "wt/inner"],
            &[("cir", &["../nope"]), ("wt/cir", &["../systems"])],
        );
        for d in ["app", "cir", "wt/cir", "lib"] {
            std::fs::create_dir_all(root.join(d).join(".git")).unwrap();
        }
        let top = root.join("app");
        let none = HashMap::new();
        let r = vec![Replaced {
            path: root.join("cir"),
            from: root.join("wt/cir"),
        }];
        let want = vec![root.join("cir"), root.join("systems")];
        assert_eq!(
            gather(Some(&top), &top, &[], &none, None, &r).unwrap(),
            want
        );
        let got = names(
            Some(&top),
            &top,
            &[],
            &none,
            None,
            Some(&root),
            &|_| None,
            &r,
        );
        let paths: Vec<_> = got.roots.iter().map(|n| n.path.clone()).collect();
        assert_eq!(paths, want);
        // Named in `.slot.toml` as well, it is listed once.
        layout(&root, &[], &[("app", &["../cir"])]);
        assert_eq!(
            gather(Some(&top), &top, &[], &none, None, &r).unwrap(),
            want
        );
        // The root must lie where a root may: below the same-path root.
        let elsewhere = tempfile::tempdir().unwrap();
        let other = elsewhere.path().canonicalize().unwrap();
        let why = refusal_from(&root.join("cir"), &root.join("wt/cir"), Some(&other)).unwrap();
        assert!(why.contains("outside the same-path root"), "{why}");
        assert!(
            why.ends_with(&format!(
                "(root {} from {})",
                root.join("cir").display(),
                root.join("wt/cir").display()
            )),
            "{why}"
        );
        // A replaced root inside another root would get that root's files.
        std::fs::remove_file(top.join(repo_config::FILE)).unwrap();
        let inner = vec![Replaced {
            path: root.join("lib/inner"),
            from: root.join("wt/inner"),
        }];
        let e = check(
            Some(&top),
            &top,
            &[root.join("lib")],
            Some(&root),
            &none,
            None,
            &inner,
        )
        .unwrap_err();
        let Problem::Missing(e) = e else {
            panic!("{e:?}")
        };
        assert!(
            e.contains(&format!(
                "the root {} lies in root {}",
                root.join("lib/inner").display(),
                root.join("lib").display()
            )),
            "{e}"
        );
    }
}

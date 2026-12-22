//! `slot shell`: the ssh forced command for a build server.
//!
//! In `~/.ssh/authorized_keys` on the server:
//!
//! ```text
//! command="/path/to/slot shell",restrict ssh-ed25519 AAAA… workstation
//! ```
//!
//! ssh then runs `slot shell` for every connection with that key and puts
//! what the client asked for in `SSH_ORIGINAL_COMMAND`. `slot shell` runs
//! it only if it is one of the steps of remote mode:
//!
//! - the sync: `rsync --server … . <ws-root>/<id>/`;
//! - a fetch: `rsync --server --sender … . <path>…`, each path under the
//!   workspace root or the cache root's `target/` (a cargo job's products
//!   come back in one fetch of several paths);
//! - `slot state`, read-only: the node daemon's own row and its jobs, for
//!   the endpoint's poll;
//! - `slot output <id> [<from>]`, read-only: the kept output of one job,
//!   for the endpoint's page;
//! - `slot forget <path>`, read-write: removes one tree that reached this
//!   node, a workspace mirror `<ws-root>/<id>` or a tree below a
//!   `--same-path-root`, with the workspace root's records of it, and
//!   prints what it removed and the bytes freed. Refused: `..`, a root
//!   itself, any other path, a symbolic link below the root, and a tree a
//!   queued or running job of the daemon (read from `--http`) uses. A
//!   same-path path that is itself a link (a stale one) loses the link
//!   only, never its target, unless a job uses that target (issue #234);
//!   `slot nodes forget` runs it;
//! - `slot priority-rule <pattern> <level|unset>`, read-write: sets or
//!   removes one priority rule on the node daemon (read from `--http`);
//!   an endpoint passes its rules on with it;
//! - `slot history-reset '<request>'`, read-write: drops the peak memory
//!   samples of one command of a repository, or of all of them, on the
//!   node daemon (read from `--http`) and prints its answer as JSON; the
//!   request is one JSON word (`crate::history_reset::step_word`), `slot
//!   history reset --node` sends it;
//! - `slot proxy`, `slot cancel <id>` and `slot __siblings <ws-root> <id>
//!   <key> [<tree>]`, run by this binary whatever path the client named; the
//!   workspace root must be this server's;
//! - `slot __cargo-git <entry>:<rev>…`, read-only: which entries of this
//!   account's cargo git database lack the revision (entry names only, no
//!   path; no git runs); and the copy of one such entry,
//!   `rsync --server … . ~/.cargo/git/db/<entry>/`, the git dependencies of
//!   a job (`git_deps.rs`). The database is always the one under the
//!   account's home, never the session's `CARGO_HOME`. That copy takes
//!   exactly the client's options (`sync::copy_db_entry`): the short flags
//!   `r` and `t` and the long options `--server` and `--mkpath`. Every
//!   other one is refused, `-a` (which keeps links and special files) and
//!   `--copy-dest` among them, and so is an entry that is a symbolic link.
//!   The cargo home may be a link; it is resolved once, a link that cannot
//!   be resolved is refused, and rsync is handed the resolved entry.
//!
//! With `--same-path-root DIR`, a sync, a fetch and the sibling step may
//! also name an absolute path below DIR: a tree mirrored at the client's own
//! path (`SLOT_REMOTE_SAME_PATH`). Its sync may then take `--copy-dest` as
//! `<ws-root>/<id>`, absolute. Such a sync is refused when a symbolic link
//! lies on its path below DIR, the destination itself included: a link left
//! there (one a client made for a root it names through a link, issue
//! #234) would take the files and the `--delete` into its target. Such a
//! fetch is refused when its path, links resolved, leaves every
//! same-path root. The cargo git database copy keeps its own rule above.
//!
//! Anything else is refused with exit 126. rsync options are checked
//! against a list that leaves out the ones that name other files or
//! programs (`--rsync-path`, `-e`, `--log-file`, `--files-from`,
//! `--write-batch` and the like). `--log-format` is taken only as `%i`, what
//! `--itemize-changes` sends. The one that names a directory,
//! `--copy-dest`, is taken only as `../<id>` of a sync, a sibling mirror
//! under the workspace root.
//!
//! This narrows the key to slot's protocol: no shell, no port or agent
//! forwarding (`restrict`), no file outside the two roots. It is not a
//! sandbox: a job is any command, so whoever holds the key can still run
//! code on the server as this user through `slot proxy`.

use std::path::{Component, Path, PathBuf};

/// The start of the one line the proxy step prints when the daemon's
/// socket is missing or refuses: the daemon drains, restarts or died.
pub const DAEMON_AWAY: &str = "slot shell: daemon not answering:";

/// The exit status of the proxy step in that case (sysexits'
/// `EX_TEMPFAIL`): not 255, which ssh keeps for a failure of its own, and
/// not 3, which the step keeps for any other failure.
pub const DAEMON_AWAY_EXIT: i32 = 75;

/// Whether a failed connect to the daemon's socket means the daemon is
/// away for a while: the socket is missing (a draining daemon removed it,
/// a restarting one has not bound it yet) or nothing listens on it.
pub fn daemon_away(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

/// What `slot shell` runs for one connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Exec `rsync` with these arguments (without the program name).
    Rsync(Vec<String>),
    /// Bridge stdin and stdout to the daemon.
    Proxy,
    /// Cancel job `id`.
    Cancel(i64),
    /// Print the node daemon's own node row and its jobs as one JSON
    /// object, read from its web address: the read-only `state` step an
    /// endpoint polls.
    State,
    /// Print the kept output of job `id` from its chunk `from` on as one
    /// JSON object, read from the node daemon's web address: the read-only
    /// `output` step an endpoint relays to its page.
    Output {
        /// Job id on this node.
        id: i64,
        /// The first chunk wanted.
        from: u64,
    },
    /// Record mirror `id` under repository `key` and print its siblings.
    Siblings {
        /// Workspace id.
        id: String,
        /// Repository key.
        key: String,
        /// The tree of a same-path mirror: `<ws-root>/<id>` links to it.
        path: Option<PathBuf>,
    },
    /// Print the wanted entries of the account's cargo git database that
    /// lack their revision, by name only (`git_deps::node_answer`).
    CargoGit(Vec<crate::git_deps::Wanted>),
    /// Remove a tree that reached this node: a workspace mirror
    /// `<ws-root>/<id>` or a tree below a same-path root ([`forget`]).
    Forget(PathBuf),
    /// Set the priority rule for repositories `pattern` to `level`, or
    /// with `None` remove it, on the node daemon's web address: an
    /// endpoint passes its rules on to its nodes.
    PriorityRule {
        /// Repository name or glob.
        pattern: String,
        /// The level; `None` removes the rule.
        level: Option<crate::types::Priority>,
    },
    /// Drop the peak memory samples the request names, on the node
    /// daemon's web address (`slot history reset --node`).
    HistoryReset(crate::history_reset::Request),
}

/// The directories a client's paths may name.
#[derive(Debug, Clone, Copy)]
pub struct Roots<'a> {
    /// The daemon's workspace root.
    pub ws: &'a Path,
    /// The daemon's cache root.
    pub cache: &'a Path,
    /// `--same-path-root`: where a tree may be mirrored at its own path.
    pub same_path: &'a [PathBuf],
    /// The account's cargo git database: a sync may write one entry
    /// directly below it.
    pub cargo_git_db: &'a Path,
}

/// rsync long options a sync or fetch may carry.
const RSYNC_LONG: &[&str] = &[
    "--server",
    "--sender",
    "--delete",
    "--delete-before",
    "--delete-during",
    "--delete-after",
    "--delete-delay",
    "--mkpath",
    "--partial",
    "--numeric-ids",
    "--safe-links",
    "--copy-unsafe-links",
    "--no-implied-dirs",
    "--checksum",
    "--compress",
    "--ignore-errors",
    "--force",
    "--inplace",
    "--stats",
];

/// rsync long options that take a value and may carry one.
const RSYNC_LONG_VALUE: &[&str] = &[
    "--bwlimit",
    "--compress-level",
    "--compress-choice",
    "--checksum-choice",
];

/// What rsync's client sends for `--itemize-changes` (`-i`): the receiver
/// names each change in its output and opens nothing more. A sync's dry run
/// (`-n -i`) reads it to send only the files that changed.
const ITEMIZE: &str = "--log-format=%i";

/// Short-option letters rsync's client sends in server mode that open no
/// other file or program. `e` is the protocol capability string after `.`
/// (`-logDtpre.iLsfxCIvu`), checked separately.
const RSYNC_SHORT: &str = "aAbcCdDgHiIJkKlLmnNoOpPqrRStuUvWxXyz";

/// Splits a command line the way a POSIX shell splits words, without
/// expansion: single quotes, double quotes and backslash escapes. Refuses
/// unquoted shell operators, so nothing is taken for a separate command.
pub fn split(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(x) => cur.push(x),
                        None => return Err("unterminated single quote".into()),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(x @ ('"' | '\\' | '$' | '`')) => cur.push(x),
                            Some(x) => {
                                cur.push('\\');
                                cur.push(x);
                            }
                            None => return Err("unterminated double quote".into()),
                        },
                        Some('$' | '`') => return Err("expansion in a quoted word".into()),
                        Some(x) => cur.push(x),
                        None => return Err("unterminated double quote".into()),
                    }
                }
            }
            '\\' => {
                in_word = true;
                match chars.next() {
                    Some(x) => cur.push(x),
                    None => return Err("trailing backslash".into()),
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            ';' | '&' | '|' | '<' | '>' | '$' | '`' | '(' | ')' | '*' | '?' | '[' | '~' => {
                return Err(format!("shell character `{c}`"));
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

/// Whether `p` is a repository pattern a node takes from its endpoint:
/// letters, digits, `._-+@/` and the glob `*`, at most 200 bytes.
pub fn rule_pattern(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 200
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-+@/*".contains(c))
}

/// Decides what to run for `SSH_ORIGINAL_COMMAND` = `line`. `home` is the
/// account's home directory (relative paths are taken from it, as ssh
/// does), `roots` the directories its paths may name.
pub fn plan(line: &str, home: &Path, roots: &Roots<'_>) -> Result<Plan, String> {
    let ws_root = roots.ws;
    let words = split(line)?;
    let Some((prog, args)) = words.split_first() else {
        return Err("no command: this key runs only slot's sync and build steps".into());
    };
    let base = Path::new(prog)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match base.as_str() {
        "rsync" => rsync(args, home, roots).map(Plan::Rsync),
        "slot" => match args {
            [p] if p == "proxy" => Ok(Plan::Proxy),
            [s] if s == "state" => Ok(Plan::State),
            [o, id, rest @ ..] if o == "output" && rest.len() <= 1 => Ok(Plan::Output {
                id: id.parse().map_err(|_| format!("bad job id `{id}`"))?,
                from: match rest {
                    [f] => f.parse().map_err(|_| format!("bad chunk number `{f}`"))?,
                    _ => 0,
                },
            }),
            [c, id] if c == "cancel" => id
                .parse()
                .map(Plan::Cancel)
                .map_err(|_| format!("bad job id `{id}`")),
            [c, root, id, key, rest @ ..] if c == "__siblings" && rest.len() <= 1 => {
                if absolute(home, root)? != absolute(home, &ws_root.to_string_lossy())? {
                    return Err(format!("`{root}` is not this server's workspace root"));
                }
                if !crate::mirror::valid_id(id) || !crate::mirror::valid_id(key) {
                    return Err("bad workspace id or repository key".into());
                }
                let path = match rest {
                    [p] => Some(same_path(home, p, roots.same_path)?),
                    _ => None,
                };
                Ok(Plan::Siblings {
                    id: id.clone(),
                    key: key.clone(),
                    path,
                })
            }
            [f, path] if f == "forget" => forget_path(home, path, roots).map(Plan::Forget),
            [c, pattern, level] if c == "priority-rule" => {
                if !rule_pattern(pattern) {
                    return Err(format!("`{pattern}` is not a repository pattern"));
                }
                let level = match level.as_str() {
                    "unset" => None,
                    l => Some(
                        serde_json::from_value(serde_json::Value::String(l.to_string()))
                            .map_err(|_| format!("`{l}` is not a level"))?,
                    ),
                };
                Ok(Plan::PriorityRule {
                    pattern: pattern.clone(),
                    level,
                })
            }
            [c, req] if c == crate::history_reset::STEP => {
                crate::history_reset::from_step(req).map(Plan::HistoryReset)
            }
            [c, words @ ..] if c == "__cargo-git" && !words.is_empty() => {
                crate::git_deps::parse_words(words)
                    .map(Plan::CargoGit)
                    .ok_or_else(|| "`slot __cargo-git` takes `<entry>:<rev>` words".into())
            }
            _ => Err(format!("`slot {}` is not a remote step", args.join(" "))),
        },
        _ => Err(format!("`{prog}` is not a remote step")),
    }
}

/// The tree the `forget` step may remove: `path` made absolute against
/// `home`, either a workspace mirror (`<ws-root>/<id>`) or a path below a
/// same-path root, written absolute. Refused: `..`, a root itself, any
/// other path, and a path with a symbolic link below its root; a
/// same-path path that is itself a link (a stale one, issue #234) is
/// admitted, and [`forget`] removes the link only.
fn forget_path(home: &Path, path: &str, roots: &Roots<'_>) -> Result<PathBuf, String> {
    let p = absolute(home, path)?;
    let ws = absolute(home, &roots.ws.to_string_lossy())?;
    let mut same_roots = Vec::new();
    for r in roots.same_path {
        same_roots.push(absolute(home, &r.to_string_lossy())?);
    }
    if p == ws || same_roots.contains(&p) {
        return Err(format!("`{path}` is a root itself: name one tree below it"));
    }
    let mirror = p.parent() == Some(ws.as_path())
        && p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(crate::mirror::valid_id);
    let base = if mirror {
        Some(ws.clone())
    } else if Path::new(path).is_absolute() {
        same_roots.into_iter().find(|r| p.starts_with(r))
    } else {
        None
    };
    let Some(base) = base else {
        return Err(format!(
            "`{path}` is outside the roots: only a mirror `{}/<id>` or a tree below a --same-path-root is removed",
            ws.display()
        ));
    };
    for a in p.ancestors().take_while(|a| *a != base) {
        // A stale link at a same-path path itself is removed, the link
        // only ([`forget`], issue #234); a link above it is refused.
        if std::fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink())
            && (mirror || a != p)
        {
            return Err(format!("`{}` is a symbolic link", a.display()));
        }
    }
    Ok(p)
}

/// What a queued or running job of the node daemon works in: its id and
/// its directories (its working directory, the other roots of its
/// workspace, the paths it names them by and its target directory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Busy {
    /// Job id on this node.
    pub id: i64,
    /// Its directories.
    pub dirs: Vec<PathBuf>,
}

/// The queued and running jobs of `/api/state` (`state`), this daemon's
/// own, with their directories.
pub fn busy_of(state: &str) -> Result<Vec<Busy>, String> {
    let v: serde_json::Value =
        serde_json::from_str(state).map_err(|e| format!("/api/state: {e}"))?;
    let active = v
        .get("active")
        .and_then(serde_json::Value::as_array)
        .ok_or("/api/state has no `active`")?;
    Ok(active
        .iter()
        .filter(|j| {
            !j.get("from_node")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        })
        .map(|j| {
            let id = j.get("id").and_then(serde_json::Value::as_i64).unwrap_or(0);
            let dirs = ["cwd", "extra_trees", "root_paths", "node_target_dir"]
                .iter()
                .filter_map(|k| j.get(k))
                .flat_map(|v| v.as_array().map_or(std::slice::from_ref(v), Vec::as_slice))
                .filter_map(serde_json::Value::as_str)
                .filter(|d| !d.is_empty())
                .map(PathBuf::from)
                .collect();
            Busy { id, dirs }
        })
        .collect())
}

/// Removes the tree at `path` (checked by the `forget` step's plan) unless
/// a job of `busy` uses it: a directory of the job, the tree of the
/// workspace mirror it works in, or the same-path tree the workspace root
/// links to for it, or the git directory that tree uses, is `path`, lies
/// under it or holds it. For a mirror its records in the workspace root `ws`
/// go too; for a same-path tree, every link of the workspace root to it or
/// below it. Returns one line for each thing removed, the tree's with the
/// bytes freed. A link at `path` is
/// removed alone, never what it points to, unless a job of `busy` has a
/// directory there (issue #234).
pub fn forget(path: &Path, ws: &Path, busy: &[Busy]) -> Result<Vec<String>, String> {
    let path = crate::never_sync::lexical(path);
    let ws = &crate::never_sync::lexical(ws);
    let links = crate::mirror::links(ws);
    for job in busy {
        for d in &job.dirs {
            let d = crate::never_sync::lexical(d);
            // The synced tree the directory lies in: its mirror, or the
            // same-path tree the workspace root links to.
            let mut trees = Vec::new();
            if let Ok(rel) = d.strip_prefix(ws)
                && let Some(first) = rel.components().next()
            {
                trees.push(ws.join(first));
            }
            trees.extend(
                links
                    .iter()
                    .map(|(_, to)| crate::never_sync::lexical(to))
                    .filter(|to| d.starts_with(to)),
            );
            // A directory above the path (a local job in the account's
            // home) does not hold it; a synced tree above it does.
            let used = |p: &PathBuf| p.starts_with(&path) || path.starts_with(p);
            if d.starts_with(&path) || trees.iter().any(used) {
                return Err(format!(
                    "{} is used by job {}; nothing removed",
                    path.display(),
                    job.id
                ));
            }
            let mut git = trees
                .iter()
                .flat_map(|t| crate::same_path::linked_git_dirs(t));
            if let Some(g) = git.find(used) {
                return Err(format!(
                    "{} is used: {} is the git directory of job {}; nothing removed",
                    path.display(),
                    g.display(),
                    job.id
                ));
            }
        }
    }
    let m = std::fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    if m.file_type().is_symlink() {
        let to = std::fs::read_link(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let dir = path.parent().unwrap_or(Path::new("/"));
        let points = crate::never_sync::lexical(&dir.join(&to));
        let real = points.canonicalize().unwrap_or_else(|_| points.clone());
        for job in busy {
            if job.dirs.iter().any(|d| {
                let d = crate::never_sync::lexical(d);
                d.starts_with(&points) || d.starts_with(&real)
            }) {
                return Err(format!(
                    "{} points to {}, used by job {}; nothing removed",
                    path.display(),
                    points.display(),
                    job.id
                ));
            }
        }
        std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        return Ok(vec![format!(
            "removed {} (a link to {})",
            path.display(),
            to.display()
        )]);
    }
    if !m.is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    let bytes = crate::evict::dir_size(&path);
    std::fs::remove_dir_all(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut lines = vec![format!("removed {} ({bytes} bytes freed)", path.display())];
    let forget_id = |id: &str| {
        crate::mirror::forget(ws, id);
        crate::cargo_fetch::forget(ws, id);
    };
    if path.parent() == Some(ws.as_path()) {
        if let Some(id) = path.file_name().and_then(|n| n.to_str()) {
            forget_id(id);
        }
        return Ok(lines);
    }
    for (id, to) in links {
        let link = ws.join(&id);
        if crate::never_sync::lexical(&to).starts_with(&path) && std::fs::remove_file(&link).is_ok()
        {
            forget_id(&id);
            lines.push(format!("removed {} (its link)", link.display()));
        }
    }
    Ok(lines)
}

/// The `forget` step: the node daemon's queued and running jobs, read from
/// its web address `http`, then [`forget`]. A daemon that does not answer
/// is an error: which trees its jobs use is not known. What it removed and
/// the address the step came from go to the node's journal too.
pub fn forget_step(http: &str, path: &Path, ws: &Path) -> Result<Vec<String>, String> {
    let state = crate::status::get(http, "/api/state").map_err(|e| {
        format!("which trees jobs use is not known, the daemon at {http} does not answer ({e:#}); nothing removed")
    })?;
    let lines = forget(path, ws, &busy_of(&state)?)?;
    let from = std::env::var("SSH_CONNECTION").unwrap_or_default();
    journal(Path::new("/dev/log"), &from, &lines);
    Ok(lines)
}

/// Sends the `lines` of a `forget` step that came over the connection
/// `from` (`SSH_CONNECTION`) to the syslog socket `log`, where the journal
/// keeps them (`journalctl -t slot`). A machine without one keeps none.
fn journal(log: &Path, from: &str, lines: &[String]) {
    let from = from.split(' ').next().unwrap_or_default();
    let Ok(socket) = std::os::unix::net::UnixDatagram::unbound() else {
        return;
    };
    let _ = socket.set_nonblocking(true);
    for l in lines {
        let entry = format!("<14>slot: {l} by `slot nodes forget` from {from}");
        let _ = socket.send_to(entry.as_bytes(), log);
    }
}

/// `path`, absolute and under one of `roots`, the tree of a same-path
/// mirror.
fn same_path(home: &Path, path: &str, roots: &[PathBuf]) -> Result<PathBuf, String> {
    if !Path::new(path).is_absolute() {
        return Err(format!("same-path mirror `{path}` is not absolute"));
    }
    let p = absolute(home, path)?;
    if !under_any(&p, home, roots)? {
        return Err(format!(
            "same-path mirror `{path}` is not under a --same-path-root"
        ));
    }
    Ok(p)
}

/// Whether `p` is below one of `roots` (not a root itself).
fn under_any(p: &Path, home: &Path, roots: &[PathBuf]) -> Result<bool, String> {
    for r in roots {
        let r = absolute(home, &r.to_string_lossy())?;
        if p.starts_with(&r) && p != r {
            return Ok(true);
        }
    }
    Ok(false)
}

fn rsync(args: &[String], home: &Path, roots: &Roots<'_>) -> Result<Vec<String>, String> {
    let (ws_root, cache_root) = (roots.ws, roots.cache);
    let ws = absolute(home, &ws_root.to_string_lossy())?;
    if args.first().map(String::as_str) != Some("--server") {
        return Err("rsync runs only in server mode".into());
    }
    let sender = args.iter().any(|a| a == "--sender");
    let mut paths = Vec::new();
    let mut dot = false;
    // The options, checked again for a copy into the cargo git database.
    let mut shorts = String::new();
    let mut longs: Vec<String> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if dot {
            paths.push(a.as_str());
        } else if a == "." {
            dot = true;
        } else if a == "--copy-dest" || a.starts_with("--copy-dest=") {
            longs.push("--copy-dest".into());
            let value = match a.split_once('=') {
                Some((_, v)) => Some(v),
                None => it.next().map(String::as_str),
            };
            // `<ws-root>/<id>`, absolute: the sibling of a same-path mirror,
            // whose parent is not the workspace root.
            let in_ws = value
                .filter(|v| Path::new(v).is_absolute())
                .and_then(|v| absolute(home, v).ok())
                .and_then(|p| {
                    p.strip_prefix(&ws)
                        .ok()
                        .map(|r| r.to_string_lossy().into_owned())
                });
            let sibling = value
                .and_then(|v| v.strip_prefix("../"))
                .map(|v| v.strip_suffix('/').unwrap_or(v));
            if sender
                || !(sibling.is_some_and(crate::mirror::valid_id)
                    || in_ws.as_deref().is_some_and(crate::mirror::valid_id))
            {
                return Err(format!(
                    "rsync `--copy-dest` takes only `../<id>` or `<ws-root>/<id>` of a sync, not `{}`",
                    value.unwrap_or("")
                ));
            }
        } else if a == ITEMIZE {
            longs.push("--log-format".into());
        } else if let Some(long) = a.strip_prefix("--") {
            let name = long.split_once('=').map_or(long, |(n, _)| n);
            let full = format!("--{name}");
            longs.push(full.clone());
            let ok = if long.contains('=') {
                RSYNC_LONG_VALUE.contains(&full.as_str())
            } else {
                RSYNC_LONG.contains(&full.as_str())
            };
            if !ok {
                return Err(format!("rsync option `{a}` is not allowed"));
            }
        } else if let Some(short) = a.strip_prefix('-') {
            // `-logDtpre.iLsfxCIvu`: the `e` right before `.` marks the
            // protocol capabilities that follow, not `-e COMMAND`.
            let flags = short
                .split_once('.')
                .map_or(short, |(f, _)| f.strip_suffix('e').unwrap_or(f));
            shorts.push_str(flags);
            if let Some(c) = flags.chars().find(|c| !RSYNC_SHORT.contains(*c)) {
                return Err(format!("rsync option `-{c}` is not allowed"));
            }
        } else {
            return Err(format!("rsync argument `{a}` before `.`"));
        }
    }
    // A sync names its mirror; a fetch names one path, or, for the products
    // of a cargo job, several (`artifacts.rs`).
    if paths.is_empty() || (!sender && paths.len() > 1) {
        return Err("rsync must name one path".into());
    }
    let target = absolute(home, &cache_root.join("target").to_string_lossy())?;
    let git_db = absolute(home, &roots.cargo_git_db.to_string_lossy())?;
    // The resolved entry of a database copy: rsync is handed it in place
    // of the path the client named, so it does not resolve a link again.
    let mut resolved = None;
    for path in paths {
        let p = absolute(home, path)?;
        let under = |root: &Path| p.starts_with(root) && p != root;
        let same = Path::new(path).is_absolute() && under_any(&p, home, roots.same_path)?;
        // One entry of the cargo git database, written, never read back.
        let db_entry = !sender
            && p.parent() == Some(git_db.as_path())
            && p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(crate::git_deps::valid_entry);
        if db_entry {
            let entry = db_copy(&p, &git_db, &shorts, &longs)?;
            let Some(entry) = entry.to_str() else {
                return Err(format!("`{}` is not UTF-8", entry.display()));
            };
            let slash = if path.ends_with('/') { "/" } else { "" };
            resolved = Some(format!("{entry}{slash}"));
        }
        if !(under(&ws) || same || (sender && under(&target)) || db_entry) {
            return Err(format!(
                "rsync path `{path}` is outside {}{}",
                ws.display(),
                if sender {
                    format!(" and {}", target.display())
                } else {
                    String::new()
                }
            ));
        }
        // `<ws>/<id>` of a tree that is here at its own path is a link to
        // that tree: a mirror sync would write into it and take its `.git`.
        if let Ok(rest) = p.strip_prefix(&ws)
            && let Some(id) = rest.components().next()
            && !sender
            && ws.join(id).is_symlink()
        {
            return Err(format!(
                "rsync path `{path}`: the tree is on this host at its own path, and a mirror sync \
                 would write into it: run the job at its own path (`SLOT_REMOTE_SAME_PATH=1`)"
            ));
        }
        // A path admitted only as a same-path tree (issue #234): a link on
        // it below the root would take a sync, `--delete` included, into
        // the link's target, and a fetch out of the roots.
        let other_root = db_entry || under(&ws) || (sender && under(&target));
        if same && !other_root {
            same_path_links(&p, path, sender, home, roots.same_path)?;
        }
    }
    let mut out = args.to_vec();
    // A copy names one path, the last word.
    if let (Some(r), Some(last)) = (resolved, out.last_mut()) {
        *last = r;
    }
    Ok(out)
}

/// Whether the same-path path `p` (named `path` by the client) may be
/// synced to or fetched (`sender`), with its links on this host (issue
/// #234). A sync is refused when a symbolic link lies on `p` below its
/// same-path root, `p` itself included: the link's target would take the
/// files and the `--delete`. A fetch is refused when `p`, with its links
/// resolved, leaves every same-path root: a link that stays below one reads
/// only what a fetch may name directly.
fn same_path_links(
    p: &Path,
    path: &str,
    sender: bool,
    home: &Path,
    roots: &[PathBuf],
) -> Result<(), String> {
    let mut abs = Vec::new();
    for r in roots {
        abs.push(absolute(home, &r.to_string_lossy())?);
    }
    let Some(root) = abs.iter().find(|r| p.starts_with(r)) else {
        return Ok(());
    };
    let mut at = root.clone();
    let mut link = None;
    for part in p.strip_prefix(root).unwrap_or(Path::new("")).components() {
        at.push(part);
        if std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) {
            link = Some(at.clone());
            break;
        }
    }
    let Some(link) = link else {
        return Ok(());
    };
    let hint = "`slot nodes forget` removes a stale one";
    if !sender {
        return Err(format!(
            "rsync path `{path}`: `{}` is a symbolic link below the same-path root; {hint}",
            link.display()
        ));
    }
    let resolved = resolved(p);
    let inside = abs.iter().any(|r| {
        let real = r.canonicalize().unwrap_or_else(|_| r.clone());
        (resolved.starts_with(r) && resolved != *r)
            || (resolved.starts_with(&real) && resolved != real)
    });
    if inside {
        Ok(())
    } else {
        Err(format!(
            "rsync path `{path}`: `{}` is a symbolic link that leads to `{}`, outside the same-path roots",
            link.display(),
            resolved.display()
        ))
    }
}

/// `p` with its links resolved: its longest part that exists, resolved,
/// followed by the rest.
fn resolved(p: &Path) -> PathBuf {
    let mut base = p.to_path_buf();
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = base.canonicalize() {
            let mut out = real;
            out.extend(rest.iter().rev());
            return out;
        }
        match (
            base.file_name().map(std::ffi::OsStr::to_os_string),
            base.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                base = parent.to_path_buf();
            }
            _ => return p.to_path_buf(),
        }
    }
}

/// rsync short options a copy into the cargo git database may carry: the
/// client's `-rt` (`sync::copy_db_entry`), and nothing else. Every other
/// flag is refused, `-a` (`-rlptgoD`: links, devices, special files,
/// owners) included.
const DB_SHORT: &str = "rt";

/// rsync long options a copy into the cargo git database may carry: the
/// client's, and nothing else (no `--copy-dest`, no delete, no link).
const DB_LONG: &[&str] = &["--server", "--mkpath"];

/// Whether a copy into the database entry `entry` of the database `db`
/// with these options may run, and the entry rsync is handed: only
/// [`DB_SHORT`] and [`DB_LONG`]; `db` is `<cargo home>/git/db`; the cargo
/// home is resolved once (it may be a link, never one that cannot be
/// resolved), and below it neither `git/` nor the database nor the entry is
/// a symbolic link. The entry returned lies below the resolved cargo home.
fn db_copy(entry: &Path, db: &Path, shorts: &str, longs: &[String]) -> Result<PathBuf, String> {
    if let Some(c) = shorts.chars().find(|c| !DB_SHORT.contains(*c)) {
        return Err(format!(
            "rsync option `-{c}` is not allowed into the cargo git database"
        ));
    }
    if let Some(l) = longs.iter().find(|l| !DB_LONG.contains(&l.as_str())) {
        return Err(format!(
            "rsync option `{l}` is not allowed into the cargo git database"
        ));
    }
    // The cargo home is resolved once: a node keeps it on its instance
    // store behind a link. Below it, the entry, the database and `git/`: a
    // link at any of them would send the copy elsewhere.
    let cargo_home = cargo_home_of(db)
        .ok_or_else(|| format!("`{}` is not `<cargo home>/git/db`", db.display()))?;
    let below = entry.strip_prefix(cargo_home).map_err(|e| e.to_string())?;
    let mut p = match cargo_home.canonicalize() {
        Ok(p) => p,
        // Not there yet: rsync's `--mkpath` makes it, no link on the way.
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && std::fs::symlink_metadata(cargo_home).is_err() =>
        {
            cargo_home.to_path_buf()
        }
        Err(e) => {
            return Err(format!(
                "cargo home `{}` cannot be resolved: {e}",
                cargo_home.display()
            ));
        }
    };
    for c in below.components() {
        p.push(c);
        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!("`{}` is a symbolic link", p.display()));
        }
    }
    Ok(p)
}

/// The cargo home of the database `db`, which must be `<cargo home>/git/db`.
fn cargo_home_of(db: &Path) -> Option<&Path> {
    let git = db
        .parent()
        .filter(|_| db.file_name() == Some("db".as_ref()))?;
    git.parent()
        .filter(|_| git.file_name() == Some("git".as_ref()))
}

/// `path` made absolute against `home`, with `.` removed; `..` is refused.
fn absolute(home: &Path, path: &str) -> Result<PathBuf, String> {
    let mut out = if Path::new(path).is_absolute() {
        PathBuf::from("/")
    } else {
        home.to_path_buf()
    };
    for c in Path::new(path).components() {
        match c {
            Component::Normal(x) => out.push(x),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir | Component::Prefix(_) => {
                return Err(format!("`..` in path `{path}`"));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(line: &str) -> Result<Plan, String> {
        plan_with(line, &[])
    }

    fn plan_with(line: &str, same_path: &[PathBuf]) -> Result<Plan, String> {
        plan(
            line,
            Path::new("/srv/u"),
            &Roots {
                ws: Path::new("/srv/u/.local/state/slot/ws"),
                cache: Path::new("/srv/u/.local/state/slot/cache"),
                same_path,
                cargo_git_db: Path::new("/srv/u/.cargo/git/db"),
            },
        )
    }

    #[test]
    fn a_git_dependency_copy_follows_no_link_and_deletes_nothing() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        let db = home.join(".cargo/git/db");
        std::fs::create_dir_all(&db).unwrap();
        let roots = Roots {
            ws: &home.join("ws"),
            cache: &home.join("cache"),
            same_path: &[],
            cargo_git_db: &db,
        };
        let p = |l: &str| plan(l, &home, &roots);
        let ok = "rsync --server -rte.iLsfxCIvu --mkpath . .cargo/git/db/dep-00ff00ff00ff00ff/";
        assert!(matches!(p(ok), Ok(Plan::Rsync(_))), "{:?}", p(ok));
        for flags in [
            "-logDtpre.iLsfxCIvu",
            "-rtle.iLsfxCIvu",
            "-rtLe.iLsfxCIvu",
            "-rtKe.iLsfxCIvu",
            "-rtke.iLsfxCIvu",
            "-rtRe.iLsfxCIvu",
        ] {
            let l = format!("rsync --server {flags} . .cargo/git/db/dep-00ff00ff00ff00ff/");
            assert!(p(&l).is_err(), "accepted: {l}");
        }
        for opt in [
            "--delete",
            "--delete-after",
            "--inplace",
            "--copy-unsafe-links",
            "--safe-links",
        ] {
            let l = format!(
                "rsync --server -rte.iLsfxCIvu {opt} . .cargo/git/db/dep-00ff00ff00ff00ff/"
            );
            assert!(p(&l).is_err(), "accepted: {l}");
        }
        std::fs::create_dir_all(home.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(home.join("elsewhere"), db.join("dep-11ee11ee11ee11ee"))
            .unwrap();
        let link = "rsync --server -rte.iLsfxCIvu . .cargo/git/db/dep-11ee11ee11ee11ee/";
        assert!(p(link).is_err(), "an entry that is a link");
        let sync = "rsync --server -logDtpre.iLsfxCIvu --delete --mkpath . ws/0123abcd/";
        assert!(
            matches!(p(sync), Ok(Plan::Rsync(_))),
            "the sync keeps its flags"
        );
    }

    /// A symbolic link at the database or at `git/` would send the copy
    /// outside the database: refused.
    #[test]
    fn a_link_above_the_database_entry_is_refused() {
        for linked in [".cargo/git/db", ".cargo/git"] {
            let t = tempfile::tempdir().unwrap();
            let home = t.path().canonicalize().unwrap();
            let elsewhere = home.join("elsewhere");
            let real = elsewhere.join(".cargo/git/db");
            std::fs::create_dir_all(&real).unwrap();
            let link = home.join(linked);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(elsewhere.join(linked), &link).unwrap();
            let db = home.join(".cargo/git/db");
            let roots = Roots {
                ws: &home.join("ws"),
                cache: &home.join("cache"),
                same_path: &[],
                cargo_git_db: &db,
            };
            let l = "rsync --server -rte.iLsfxCIvu --mkpath . .cargo/git/db/dep-00ff00ff00ff00ff/";
            let got = plan(l, &home, &roots);
            assert!(
                got.as_ref()
                    .is_err_and(|e| e.contains("is a symbolic link")),
                "{linked}: {got:?}"
            );
        }
    }

    /// A cargo home that is itself a symbolic link to a real directory (a
    /// node puts it on its instance store) is resolved once: the copy into
    /// its database is admitted, and a link below it is still refused.
    #[test]
    fn a_cargo_home_that_is_a_link_is_resolved_and_links_below_it_are_refused() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        let store = home.join("store/cargo");
        std::fs::create_dir_all(store.join("git/db")).unwrap();
        std::os::unix::fs::symlink(&store, home.join(".cargo")).unwrap();
        let db = home.join(".cargo/git/db");
        let roots = Roots {
            ws: &home.join("ws"),
            cache: &home.join("cache"),
            same_path: &[],
            cargo_git_db: &db,
        };
        let l = "rsync --server -rte.iLsfxCIvu --mkpath . .cargo/git/db/dep-00ff00ff00ff00ff/";
        let got = plan(l, &home, &roots);
        assert!(matches!(got, Ok(Plan::Rsync(_))), "{got:?}");

        std::fs::create_dir_all(home.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(
            home.join("elsewhere"),
            store.join("git/db/dep-11ee11ee11ee11ee"),
        )
        .unwrap();
        let entry = "rsync --server -rte.iLsfxCIvu . .cargo/git/db/dep-11ee11ee11ee11ee/";
        let got = plan(entry, &home, &roots);
        assert!(
            got.as_ref()
                .is_err_and(|e| e.contains("is a symbolic link")),
            "an entry that is a link below a linked cargo home: {got:?}"
        );

        std::fs::rename(store.join("git/db"), home.join("elsewhere/db")).unwrap();
        std::os::unix::fs::symlink(home.join("elsewhere/db"), store.join("git/db")).unwrap();
        let got = plan(l, &home, &roots);
        assert!(
            got.as_ref()
                .is_err_and(|e| e.contains("is a symbolic link")),
            "a database that is a link below a linked cargo home: {got:?}"
        );
    }

    /// The database copy of `line` planned under `home`, whose cargo git
    /// database is `.cargo/git/db`.
    fn db_plan(home: &Path, line: &str) -> Result<Plan, String> {
        let db = home.join(".cargo/git/db");
        plan(
            line,
            home,
            &Roots {
                ws: &home.join("ws"),
                cache: &home.join("cache"),
                same_path: &[],
                cargo_git_db: &db,
            },
        )
    }

    const DB_LINE: &str =
        "rsync --server -rte.iLsfxCIvu --mkpath . .cargo/git/db/dep-00ff00ff00ff00ff/";

    /// `git/` that is a link below a cargo home that is a link: refused.
    #[test]
    fn a_link_at_git_below_a_linked_cargo_home_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        let store = home.join("store/cargo");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(home.join("elsewhere/git/db")).unwrap();
        std::os::unix::fs::symlink(home.join("elsewhere/git"), store.join("git")).unwrap();
        std::os::unix::fs::symlink(&store, home.join(".cargo")).unwrap();
        let got = db_plan(&home, DB_LINE);
        assert!(
            got.as_ref()
                .is_err_and(|e| e.contains("is a symbolic link")),
            "{got:?}"
        );
    }

    /// A cargo home that is a link whose target does not exist cannot be
    /// resolved: refused, not handed to rsync unresolved.
    #[test]
    fn a_dangling_cargo_home_link_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        std::os::unix::fs::symlink(home.join("gone/cargo"), home.join(".cargo")).unwrap();
        let got = db_plan(&home, DB_LINE);
        assert!(
            got.as_ref()
                .is_err_and(|e| e.contains("cannot be resolved")),
            "{got:?}"
        );
    }

    /// A cargo home that is a relative link is resolved against its own
    /// directory, and rsync is handed the resolved entry, trailing `/` kept.
    #[test]
    fn a_relative_cargo_home_link_is_resolved_and_rsync_gets_the_resolved_entry() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        let store = home.join("store/cargo");
        std::fs::create_dir_all(store.join("git/db")).unwrap();
        std::os::unix::fs::symlink("store/cargo", home.join(".cargo")).unwrap();
        let got = db_plan(&home, DB_LINE);
        let want = format!(
            "{}/",
            store.join("git/db/dep-00ff00ff00ff00ff").to_string_lossy()
        );
        match got {
            Ok(Plan::Rsync(args)) => {
                assert_eq!(args.last(), Some(&want), "{args:?}");
                assert_eq!(
                    args[..args.len() - 1],
                    DB_LINE.split(' ').collect::<Vec<_>>()[1..5]
                );
            }
            other => panic!("{other:?}"),
        }
    }

    /// Without a trailing `/` and under a cargo home that is no link, rsync
    /// still gets the absolute entry, written as the client wrote it.
    #[test]
    fn rsync_gets_the_absolute_entry_under_a_plain_cargo_home() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        std::fs::create_dir_all(home.join(".cargo/git/db")).unwrap();
        let l = "rsync --server -rte.iLsfxCIvu --mkpath . .cargo/git/db/dep-00ff00ff00ff00ff";
        let want = home
            .join(".cargo/git/db/dep-00ff00ff00ff00ff")
            .to_string_lossy()
            .into_owned();
        match db_plan(&home, l) {
            Ok(Plan::Rsync(args)) => assert_eq!(args.last(), Some(&want), "{args:?}"),
            other => panic!("{other:?}"),
        }
    }

    /// A database root that is not `<cargo home>/git/db` is refused, not
    /// checked from a guessed cargo home.
    #[test]
    fn a_database_root_not_at_git_db_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        let db = home.join("cargo-db");
        std::fs::create_dir_all(&db).unwrap();
        let roots = Roots {
            ws: &home.join("ws"),
            cache: &home.join("cache"),
            same_path: &[],
            cargo_git_db: &db,
        };
        let got = plan(
            "rsync --server -rte.iLsfxCIvu --mkpath . cargo-db/dep-00ff00ff00ff00ff/",
            &home,
            &roots,
        );
        assert!(got.as_ref().is_err_and(|e| e.contains("git/db")), "{got:?}");
    }

    #[test]
    fn a_copy_into_the_cargo_git_database_takes_only_the_clients_flags() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        let db = home.join(".cargo/git/db");
        std::fs::create_dir_all(home.join("ws/00aa")).unwrap();
        let roots = Roots {
            ws: &home.join("ws"),
            cache: &home.join("cache"),
            same_path: &[],
            cargo_git_db: &db,
        };
        let p = |l: &str| plan(l, &home, &roots);
        let entry = ".cargo/git/db/dep-00ff00ff00ff00ff/";
        for ok in [
            "-rte.iLsfxCIvu --mkpath",
            "-tre.iLsfxCIvu --mkpath",
            "-rte.iLsfxCIvu",
            "-rt --mkpath",
        ] {
            let l = format!("rsync --server {ok} . {entry}");
            assert!(matches!(p(&l), Ok(Plan::Rsync(_))), "{l}: {:?}", p(&l));
        }
        for bad in [
            "-ae.iLsfxCIvu --mkpath",
            "-rtae.iLsfxCIvu",
            "-rtDe.iLsfxCIvu",
            "-rtle.iLsfxCIvu",
            "-rtpe.iLsfxCIvu",
            "-rtoge.iLsfxCIvu",
            "-rtHe.iLsfxCIvu",
            "-rtxe.iLsfxCIvu",
            "-rtbe.iLsfxCIvu",
            "-rte.iLsfxCIvu --copy-dest=../00aa",
            "-rte.iLsfxCIvu --copy-dest ../00aa",
            "-rte.iLsfxCIvu --partial",
            "-rte.iLsfxCIvu --numeric-ids",
            "-rte.iLsfxCIvu --no-implied-dirs",
            "-rte.iLsfxCIvu --bwlimit=100",
            "-rte.iLsfxCIvu --compress",
            "-rte.iLsfxCIvu --stats",
        ] {
            let l = format!("rsync --server {bad} . {entry}");
            assert!(p(&l).is_err(), "accepted: {l}");
        }
    }

    #[test]
    fn a_git_dependency_is_asked_for_and_copied_into_the_cargo_git_database_only() {
        let rev = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            p(&format!("slot __cargo-git dep-00ff00ff00ff00ff:{rev}")),
            Ok(Plan::CargoGit(vec![crate::git_deps::Wanted {
                entry: "dep-00ff00ff00ff00ff".into(),
                rev: rev.into(),
            }]))
        );
        for bad in [
            "slot __cargo-git".to_string(),
            format!("slot __cargo-git ../x-1:{rev}"),
            "slot __cargo-git dep-1:HEAD".to_string(),
        ] {
            assert!(p(&bad).is_err(), "accepted: {bad}");
        }
        for ok in [
            "rsync --server -rte.iLsfxCIvu --mkpath . /srv/u/.cargo/git/db/dep-00ff00ff00ff00ff/",
            "rsync --server -rte.iLsfxCIvu --mkpath . .cargo/git/db/dep-00ff00ff00ff00ff",
        ] {
            assert!(matches!(p(ok), Ok(Plan::Rsync(_))), "{ok}: {:?}", p(ok));
        }
        for bad in [
            "rsync --server -rte.iLsfxCIvu . /srv/u/.cargo/git/db/",
            "rsync --server -rte.iLsfxCIvu . /srv/u/.cargo/git/db/dep-1/objects",
            "rsync --server -rte.iLsfxCIvu . /srv/u/.cargo/git/db/.hidden-1",
            "rsync --server -rte.iLsfxCIvu . /srv/u/.cargo/git/db/../../.ssh",
            "rsync --server -rte.iLsfxCIvu . /srv/u/.cargo/credentials-1",
            "rsync --server --sender -rte.iLsfxCIvu . /srv/u/.cargo/git/db/dep-1",
        ] {
            assert!(p(bad).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn sync_and_fetch_pass() {
        let sync =
            "rsync --server -logDtpre.iLsfxCIvu --delete --mkpath . .local/state/slot/ws/0123abcd/";
        assert!(matches!(p(sync), Ok(Plan::Rsync(_))), "{:?}", p(sync));
        let fetch = "rsync --server --sender -logDtpre.iLsfxCIvu . /srv/u/.local/state/slot/cache/target/0123abcd/debug/ess";
        assert!(matches!(p(fetch), Ok(Plan::Rsync(_))), "{:?}", p(fetch));
        let mirror =
            "rsync --server --sender -logDtpre.iLsfxCIvu . .local/state/slot/ws/0123abcd/bin/tool";
        assert!(matches!(p(mirror), Ok(Plan::Rsync(_))));
    }

    #[test]
    fn a_sync_with_a_bandwidth_cap_passes() {
        let capped = "rsync --server -logDtpre.iLsfxCIvu --bwlimit=2700 --delete --mkpath . .local/state/slot/ws/0123abcd/";
        assert!(matches!(p(capped), Ok(Plan::Rsync(_))), "{:?}", p(capped));
    }

    #[test]
    fn a_fetch_of_products_names_several_paths_under_the_target_dir() {
        let t = "/srv/u/.local/state/slot/cache/target/0123abcd/./debug";
        let products =
            format!("rsync --server --sender -logDtprRe.iLsfxCIvu . {t}/tiny {t}/deps/it-1f");
        assert!(
            matches!(p(&products), Ok(Plan::Rsync(_))),
            "{:?}",
            p(&products)
        );
        for bad in [
            format!("rsync --server --sender -logDtprRe.iLsfxCIvu . {t}/tiny /srv/u/.ssh/id"),
            format!("rsync --server --sender -logDtprRe.iLsfxCIvu . {t}/tiny {t}/../../../../x"),
            "rsync --server -logDtprRe.iLsfxCIvu . .local/state/slot/ws/a/ .local/state/slot/ws/b/"
                .to_string(),
            "rsync --server --sender -logDtprRe.iLsfxCIvu .".to_string(),
        ] {
            assert!(p(&bad).is_err(), "accepted: {bad}");
        }
    }

    /// An endpoint passes a priority rule on to its node: a pattern, a glob
    /// quoted, and a level or `unset`. The command an endpoint builds is
    /// the one the node takes.
    #[test]
    fn the_priority_rule_step_takes_a_pattern_and_a_level() {
        use crate::types::Priority;
        let rule = |pattern: &str, level| Plan::PriorityRule {
            pattern: pattern.into(),
            level,
        };
        assert_eq!(
            p("slot priority-rule bulk low"),
            Ok(rule("bulk", Some(Priority::Low)))
        );
        assert_eq!(
            p("slot priority-rule 'web-*' high"),
            Ok(rule("web-*", Some(Priority::High)))
        );
        assert_eq!(p("slot priority-rule bulk unset"), Ok(rule("bulk", None)));
        for bad in [
            "slot priority-rule bulk",
            "slot priority-rule bulk lowest",
            "slot priority-rule 'a b' low",
            "slot priority-rule '' low",
            "slot priority-rule web-* low",
        ] {
            assert!(p(bad).is_err(), "accepted: {bad}");
        }
        let node = &crate::hostconfig::parse("[remote.n]\nssh = \"ssh n\"\n").unwrap()[0];
        for (pattern, level) in [("web-*", Some(Priority::Low)), ("bulk", None)] {
            let argv = node.priority_command(pattern, level).unwrap();
            assert_eq!(argv[..2], ["ssh", "n"]);
            assert_eq!(p(&argv[2..].join(" ")), Ok(rule(pattern, level)));
        }
        assert!(node.priority_command("a b", None).is_err());
    }

    /// The `history-reset` step takes one request word as the endpoint
    /// writes it, and nothing else.
    #[test]
    fn the_history_reset_step_takes_one_request() {
        let req = crate::history_reset::Request {
            repo: "cir".into(),
            argv: Some(vec!["task".into(), "gate".into()]),
            client: "ws:42".into(),
            session: String::new(),
        };
        let word = crate::history_reset::step_word(&req).unwrap();
        assert_eq!(
            p(&format!("/srv/u/.local/bin/slot history-reset {word}")),
            Ok(Plan::HistoryReset(req))
        );
        for bad in [
            "slot history-reset",
            "slot history-reset cir",
            r#"slot history-reset '{"repo":""}'"#,
            r#"slot history-reset '{"repo":"cir","argv":[]}'"#,
            r#"slot history-reset '{"repo":"cir"}' x"#,
            r#"slot history-reset '{"repo":"cir"}'; id"#,
        ] {
            assert!(p(bad).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn slot_steps_pass_whatever_the_path() {
        assert_eq!(p("/srv/u/.local/bin/slot proxy"), Ok(Plan::Proxy));
        assert_eq!(p("slot proxy"), Ok(Plan::Proxy));
        assert_eq!(p("slot cancel 42"), Ok(Plan::Cancel(42)));
        assert_eq!(p("/srv/u/.local/bin/slot state"), Ok(Plan::State));
        for bad in [
            "slot state x",
            "slot state --http 0:1",
            "slot state; id",
            "slot states",
        ] {
            assert!(p(bad).is_err(), "accepted: {bad}");
        }
        assert!(p("slot cancel x").is_err());
        assert_eq!(p("slot output 7"), Ok(Plan::Output { id: 7, from: 0 }));
        assert_eq!(
            p("/srv/u/.local/bin/slot output 7 12"),
            Ok(Plan::Output { id: 7, from: 12 })
        );
        for bad in [
            "slot output",
            "slot output x",
            "slot output 7 -1",
            "slot output 7 1 2",
            "slot output 7; id",
        ] {
            assert!(p(bad).is_err(), "accepted: {bad}");
        }
        assert!(p("slot serve").is_err());
        assert!(p("slot cargo build").is_err());
    }

    #[test]
    fn anything_else_is_refused() {
        for bad in [
            "",
            "bash",
            "sh -c id",
            "slot proxy; id",
            "slot proxy && id",
            "slot proxy | nc x 1",
            "slot proxy $(id)",
            "rsync --server -e sh . .local/state/slot/ws/x/",
            "rsync --server -le . .local/state/slot/ws/x/",
            "rsync --server -T /tmp . .local/state/slot/ws/x/",
            "rsync --server --rsync-path=sh . .local/state/slot/ws/x/",
            "rsync --server --log-file=/srv/u/.bashrc . .local/state/slot/ws/x/",
            "rsync --server --files-from=/etc/passwd . .local/state/slot/ws/x/",
            "rsync --server --log-format=%f . .local/state/slot/ws/x/",
            "rsync --server --log-format %i . .local/state/slot/ws/x/",
            "rsync --server . .ssh/",
            "rsync --server . .local/state/slot/ws/../../../.ssh/",
            "rsync --server . .local/state/slot/ws",
            "rsync --server --sender . .ssh/id_ed25519",
            "rsync --server --sender . /etc/passwd",
            "rsync --server . .local/state/slot/cache/target/x/",
            "rsync -logDtpre.iLsfxCIvu . .local/state/slot/ws/x/",
            "rsync --server . a b",
        ] {
            assert!(p(bad).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn a_sync_may_copy_from_sibling_mirrors_and_count_its_bytes() {
        let sync = "rsync --server -logDtpre.iLsfxCIvu --delete --stats --copy-dest ../00aa --copy-dest=../00bb/ --mkpath . .local/state/slot/ws/0123abcd/";
        assert!(matches!(p(sync), Ok(Plan::Rsync(_))), "{:?}", p(sync));
        // A sync's dry run (`-n -i`): it lists what would change.
        let dry = "rsync --server -nlogDpre.iLsfxCIvu --log-format=%i --delete --mkpath . .local/state/slot/ws/0123abcd/";
        assert!(matches!(p(dry), Ok(Plan::Rsync(_))), "{:?}", p(dry));
        // What the client's `rsync -a --checksum` sends: `c` among the flags.
        let checksum = "rsync --server -logDtprce.iLsfxCIvu --delete --stats --copy-dest=../00aa --mkpath . .local/state/slot/ws/0123abcd/";
        assert!(
            matches!(p(checksum), Ok(Plan::Rsync(_))),
            "{:?}",
            p(checksum)
        );
        for bad in [
            "rsync --server --copy-dest ../../.ssh . .local/state/slot/ws/x/",
            "rsync --server --copy-dest /etc . .local/state/slot/ws/x/",
            "rsync --server --copy-dest=00aa . .local/state/slot/ws/x/",
            "rsync --server --copy-dest ../00aa/sub . .local/state/slot/ws/x/",
            "rsync --server --copy-dest . .local/state/slot/ws/x/",
            "rsync --server --sender --copy-dest ../00aa . .local/state/slot/ws/x/",
            "rsync --server --link-dest ../00aa . .local/state/slot/ws/x/",
            "rsync --server --compare-dest=../00aa . .local/state/slot/ws/x/",
        ] {
            assert!(p(bad).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn the_sibling_step_runs_only_on_this_servers_workspace_root() {
        let ok = Plan::Siblings {
            id: "0123abcd".into(),
            key: "00ff".into(),
            path: None,
        };
        assert_eq!(
            p("/srv/u/.local/bin/slot __siblings .local/state/slot/ws 0123abcd 00ff"),
            Ok(ok.clone())
        );
        assert_eq!(
            p("slot __siblings /srv/u/.local/state/slot/ws 0123abcd 00ff"),
            Ok(ok)
        );
        for bad in [
            "slot __siblings .ssh 0123abcd 00ff",
            "slot __siblings .local/state/slot/ws ../x 00ff",
            "slot __siblings .local/state/slot/ws 0123abcd ../00ff",
            "slot __siblings .local/state/slot/ws 0123abcd",
            "slot __siblings .local/state/slot/ws/../ws 0123abcd 00ff",
        ] {
            assert!(p(bad).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn a_same_path_mirror_is_admitted_only_under_a_same_path_root() {
        let roots = [PathBuf::from("/srv/u/trees")];
        let same = |l: &str| plan_with(l, &roots);
        let sync = "rsync --server -logDtpre.iLsfxCIvu --delete --stats --copy-dest=/srv/u/.local/state/slot/ws/00aa/ --copy-dest ../00bb --mkpath . /srv/u/trees/r/a/";
        assert!(matches!(same(sync), Ok(Plan::Rsync(_))), "{:?}", same(sync));
        let fetch = "rsync --server --sender -logDtpre.iLsfxCIvu . /srv/u/trees/r/a/bin/tool";
        assert!(
            matches!(same(fetch), Ok(Plan::Rsync(_))),
            "{:?}",
            same(fetch)
        );
        assert_eq!(
            same("slot __siblings .local/state/slot/ws 0123abcd 00ff /srv/u/trees/r/a"),
            Ok(Plan::Siblings {
                id: "0123abcd".into(),
                key: "00ff".into(),
                path: Some(PathBuf::from("/srv/u/trees/r/a")),
            })
        );
        assert!(
            p(sync).is_err() && p(fetch).is_err(),
            "without a root nothing outside the workspace root"
        );
        for bad in [
            "rsync --server --delete . /srv/u/trees/",
            "rsync --server --delete . /srv/u/trees",
            "rsync --server --delete . /srv/u/.ssh/",
            "rsync --server --delete . /srv/u/trees/../.ssh/",
            "rsync --server --delete . trees/r/a/",
            "rsync --server --delete . /srv/u/treesx/a/",
            "rsync --server --sender . /etc/passwd",
            "rsync --server --copy-dest=/srv/u/.ssh . /srv/u/trees/r/a/",
            "rsync --server --copy-dest=/srv/u/.local/state/slot/ws/00aa/sub . /srv/u/trees/r/a/",
            "rsync --server --copy-dest=/srv/u/.local/state/slot/ws/../../../.ssh . /srv/u/trees/r/a/",
            "rsync --server --copy-dest=/srv/u/trees/r/b . /srv/u/trees/r/a/",
            "slot __siblings .local/state/slot/ws 0123abcd 00ff /srv/u/.ssh",
            "slot __siblings .local/state/slot/ws 0123abcd 00ff trees/r/a",
            "slot __siblings .local/state/slot/ws 0123abcd 00ff /srv/u/trees",
            "slot __siblings .local/state/slot/ws 0123abcd 00ff /srv/u/trees/../x",
            "slot __siblings .local/state/slot/ws 0123abcd 00ff /srv/u/trees/a /srv/u/trees/b",
        ] {
            assert!(same(bad).is_err(), "accepted: {bad}");
        }
        assert!(
            p("slot __siblings .local/state/slot/ws 0123abcd 00ff /srv/u/trees/r/a").is_err(),
            "no root: no same-path sibling step"
        );
    }

    #[test]
    fn the_forget_step_takes_a_mirror_or_a_same_path_tree_only() {
        let roots = [PathBuf::from("/srv/u/trees")];
        let same = |l: &str| plan_with(l, &roots);
        let mirror = PathBuf::from("/srv/u/.local/state/slot/ws/0123abcd");
        assert_eq!(
            same("slot forget .local/state/slot/ws/0123abcd"),
            Ok(Plan::Forget(mirror.clone()))
        );
        assert_eq!(
            same(&format!("slot forget {}", mirror.display())),
            Ok(Plan::Forget(mirror))
        );
        assert_eq!(
            same("/srv/u/bin/slot forget '/srv/u/trees/r/a b'"),
            Ok(Plan::Forget(PathBuf::from("/srv/u/trees/r/a b")))
        );
        for (bad, why) in [
            ("slot forget /srv/u/trees/r/../x", "`..`"),
            ("slot forget /srv/u/trees", "root itself"),
            ("slot forget /srv/u/trees/", "root itself"),
            ("slot forget .local/state/slot/ws", "root itself"),
            ("slot forget .local/state/slot/ws/0123abcd/src", "outside"),
            ("slot forget .local/state/slot/ws/.repo-keys", "outside"),
            ("slot forget trees/r/a", "outside"),
            ("slot forget /srv/u/.ssh", "outside"),
            ("slot forget /", "outside"),
            ("slot forget", "not a remote step"),
            (
                "slot forget /srv/u/trees/a /srv/u/trees/b",
                "not a remote step",
            ),
        ] {
            let got = same(bad);
            assert!(
                got.as_ref().is_err_and(|e| e.contains(why)),
                "{bad}: {got:?}"
            );
        }
        assert!(
            p("slot forget /srv/u/trees/r/a").is_err(),
            "no root: no same-path tree"
        );
    }

    #[test]
    fn the_forget_step_refuses_a_link_at_or_below_the_root() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        let trees = home.join("trees");
        let ws = home.join("ws");
        std::fs::create_dir_all(trees.join("real/sub")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::os::unix::fs::symlink(trees.join("real"), trees.join("link")).unwrap();
        std::os::unix::fs::symlink(trees.join("real"), ws.join("00aa")).unwrap();
        let same = [trees.clone()];
        let roots = Roots {
            ws: &ws,
            cache: &home.join("cache"),
            same_path: &same,
            cargo_git_db: &home.join(".cargo/git/db"),
        };
        let p = |l: &str| plan(l, &home, &roots);
        for bad in [trees.join("link/sub"), ws.join("00aa")] {
            let got = p(&format!("slot forget {}", bad.display()));
            assert!(
                got.as_ref().is_err_and(|e| e.contains("symbolic link")),
                "{}: {got:?}",
                bad.display()
            );
        }
        let real = trees.join("real/sub");
        assert_eq!(
            p(&format!("slot forget {}", real.display())),
            Ok(Plan::Forget(real))
        );
        // Issue #234: a stale link at a same-path path is cleared by name,
        // the link only (`forget`).
        let link = trees.join("link");
        assert_eq!(
            p(&format!("slot forget {}", link.display())),
            Ok(Plan::Forget(link))
        );
    }

    /// Issue #234: a link left on a node below a same-path root (one a
    /// client made for a root it names through a link, or any other) is
    /// never a way into its target. A sync to a path through it, or to the
    /// link itself, is refused with the link's name, so its `--delete`
    /// cannot empty the target. A fetch through a link is refused when it
    /// leaves the same-path roots; one that stays below them is not. A
    /// cargo git database copy under a linked cargo home keeps its own
    /// rule.
    #[test]
    fn a_same_path_sync_through_a_link_below_the_root_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        let w = home.join("trees/w");
        std::fs::create_dir_all(w.join("real/out")).unwrap();
        std::fs::create_dir_all(home.join("victim")).unwrap();
        std::fs::create_dir_all(home.join("store/cargo/git/db")).unwrap();
        std::os::unix::fs::symlink(home.join("victim"), w.join("core")).unwrap();
        std::os::unix::fs::symlink(home.join("victim"), home.join("trees/mid")).unwrap();
        std::os::unix::fs::symlink("real/out", w.join("out")).unwrap();
        std::os::unix::fs::symlink(home.join("store/cargo"), home.join(".cargo")).unwrap();
        let same = [home.clone()];
        let roots = Roots {
            ws: &home.join(".local/state/slot/ws"),
            cache: &home.join(".local/state/slot/cache"),
            same_path: &same,
            cargo_git_db: &home.join(".cargo/git/db"),
        };
        let p = |l: &str| plan(l, &home, &roots);
        let sync = |d: &Path| {
            format!(
                "rsync --server -logDtpre.iLsfxCIvu --delete --mkpath . {}/",
                d.display()
            )
        };
        for (bad, link) in [
            (w.join("core"), w.join("core")),
            (w.join("core/sub"), w.join("core")),
            (home.join("trees/mid/x"), home.join("trees/mid")),
        ] {
            let got = p(&sync(&bad));
            assert!(
                got.as_ref().is_err_and(|e| e
                    .contains(&format!("`{}` is a symbolic link", link.display()))),
                "{}: {got:?}",
                bad.display()
            );
        }
        for good in [w.clone(), w.join("real"), w.join("new/tree")] {
            let got = p(&sync(&good));
            assert!(
                matches!(got, Ok(Plan::Rsync(_))),
                "{}: {got:?}",
                good.display()
            );
        }
        let fetch = |f: &Path| {
            format!(
                "rsync --server --sender -logDtpre.iLsfxCIvu . {}",
                f.display()
            )
        };
        let got = p(&fetch(&w.join("out/bin")));
        assert!(
            matches!(got, Ok(Plan::Rsync(_))),
            "a link below the root: {got:?}"
        );
        // The link a same-path sync left at the tree's mirror path.
        crate::mirror::link(roots.ws, "0123abcd", &w).unwrap();
        for (id, refused) in [("0123abcd", true), ("0123abce", false)] {
            let got = p(&sync(&roots.ws.join(id)));
            let named = got.as_ref().is_err_and(|e| e.contains("at its own path"));
            assert_eq!(named, refused, "{id}: {got:?}");
        }
        let narrow = [home.join("trees")];
        let narrow_roots = Roots {
            same_path: &narrow,
            ..roots
        };
        let got = plan(&fetch(&w.join("core/f")), &home, &narrow_roots);
        assert!(
            got.as_ref().is_err_and(|e| e.contains("symbolic link")),
            "a fetch that leaves the same-path roots: {got:?}"
        );
        let db = "rsync --server -rte.iLsfxCIvu --mkpath . .cargo/git/db/dep-00ff00ff00ff00ff/";
        let got = p(db);
        assert!(
            matches!(got, Ok(Plan::Rsync(_))),
            "the database copy: {got:?}"
        );
    }

    /// Issue #234: `forget` on a link removes the link, never its target,
    /// and refuses while a job uses the directory it points to.
    #[test]
    fn forget_removes_a_stale_link_and_keeps_its_target() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let ws = root.join("ws");
        let target = root.join("elsewhere/core");
        std::fs::create_dir_all(target.join("src")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(root.join("trees/w")).unwrap();
        let link = root.join("trees/w/core");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let busy = [job(4, &[&target])];
        let e = forget(&link, &ws, &busy).unwrap_err();
        assert!(e.contains("used by job 4"), "{e}");
        let lines = forget(&link, &ws, &[]).unwrap();
        assert!(!link.is_symlink(), "the link is gone");
        assert!(target.join("src").is_dir(), "its target stays");
        assert_eq!(
            lines,
            [format!(
                "removed {} (a link to {})",
                link.display(),
                target.display()
            )]
        );
    }

    fn job(id: i64, dirs: &[&Path]) -> Busy {
        Busy {
            id,
            dirs: dirs.iter().map(|d| d.to_path_buf()).collect(),
        }
    }

    #[test]
    fn forget_removes_a_tree_no_job_uses_and_says_what_it_freed() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let ws = root.join("ws");
        let mirror = ws.join("00aa");
        std::fs::create_dir_all(mirror.join("src")).unwrap();
        std::fs::write(mirror.join("src/lib.rs"), vec![b'x'; 8192]).unwrap();
        let tree = root.join("trees/r/a");
        std::fs::create_dir_all(tree.join("crates/x")).unwrap();
        std::os::unix::fs::symlink(&tree, ws.join("00bb")).unwrap();

        let busy = [job(7, &[&mirror.join("src")])];
        let e = forget(&mirror, &ws, &busy).unwrap_err();
        assert!(e.contains("used by job 7"), "{e}");
        let busy = [job(8, &[&tree.join("crates/x")])];
        for path in [tree.clone(), tree.join("crates"), root.join("trees")] {
            let e = forget(&path, &ws, &busy).unwrap_err();
            assert!(e.contains("used by job 8"), "{}: {e}", path.display());
        }
        let declared = [job(9, &[&root.join("elsewhere"), &tree])];
        assert!(forget(&tree, &ws, &declared).is_err(), "a declared tree");
        let home_job = [job(10, &[&root])];
        assert!(
            forget(&mirror, &ws, &home_job).is_ok(),
            "a job above the tree does not hold it"
        );
        assert!(!mirror.exists());

        let lines = forget(&tree, &ws, &[]).unwrap();
        assert!(!tree.exists() && !ws.join("00bb").is_symlink());
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with(&format!("removed {} (", tree.display())));
        assert!(lines[1].contains("00bb (its link)"), "{lines:?}");
        assert!(forget(&tree, &ws, &[]).is_err(), "nothing there");
    }

    /// The checkout that holds the git directory of a job's worktree is
    /// refused, by any path that holds the directory or lies in it.
    #[test]
    fn forget_refuses_the_git_directory_of_a_jobs_worktree() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let (ws, main, wt) = (root.join("ws"), root.join("w/main"), root.join("t/wt"));
        let git = main.join(".git/worktrees/wt");
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(git.join("commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", git.display())).unwrap();
        crate::mirror::link(&ws, "00aa", &wt).unwrap();
        crate::mirror::link(&ws, "00bb", &main).unwrap();
        let busy = [job(5, &[&wt.join("src")])];
        for path in [&root.join("w"), &main, &main.join(".git"), &git] {
            let e = forget(path, &ws, &busy).unwrap_err();
            assert!(e.contains("the git directory of job 5"), "{e}");
        }
        // The node's journal names what went and where the step came from.
        let log = root.join("log");
        let socket = std::os::unix::net::UnixDatagram::bind(&log).unwrap();
        journal(
            &log,
            "192.0.2.1 5 192.0.2.2 22",
            &forget(&main, &ws, &[]).unwrap(),
        );
        assert!(!main.exists());
        let mut buf = [0; 1024];
        let n = socket.recv(&mut buf).unwrap();
        let entry = String::from_utf8_lossy(&buf[..n]).into_owned();
        assert!(
            entry.starts_with(&format!("<14>slot: removed {} (", main.display()))
                && entry.ends_with("by `slot nodes forget` from 192.0.2.1"),
            "{entry}"
        );
    }

    #[test]
    fn the_jobs_a_state_answer_names_are_its_own_queued_and_running_ones() {
        let state = r#"{"active":[
            {"id":3,"cwd":"/w/a","extra_trees":["/w/specs"],"root_paths":["/w/x/specs"],
             "node_target_dir":"/w/b/target"},
            {"id":4,"cwd":"/x","from_node":true},
            {"id":5,"cwd":""}
        ],"done":[{"id":1,"cwd":"/w/old"}]}"#;
        assert_eq!(
            busy_of(state).unwrap(),
            [
                Busy {
                    id: 3,
                    dirs: ["/w/a", "/w/specs", "/w/x/specs", "/w/b/target"]
                        .map(PathBuf::from)
                        .to_vec(),
                },
                Busy {
                    id: 5,
                    dirs: vec![],
                },
            ]
        );
        assert!(busy_of("{}").is_err());
        assert!(busy_of("not json").is_err());
    }

    #[test]
    fn split_handles_quotes_and_refuses_operators() {
        assert_eq!(
            split(r#"rsync --server . 'a b/' "c d" e\ f"#).unwrap(),
            vec!["rsync", "--server", ".", "a b/", "c d", "e f"]
        );
        assert!(split("a 'b").is_err());
        assert!(split("a; b").is_err());
        assert!(split("a \"$HOME\"").is_err());
    }
}

//! Target directories of synced workspaces on a build server.
//!
//! Every remote workspace id gets `<cache-root>/target/<id>` as its
//! `CARGO_TARGET_DIR`, and `<cache-root>/target/<id>.json` records which
//! repository it belongs to, when a job last used it and how large it was
//! after that job. Two things use the record:
//!
//! - **Seeding.** A workspace id with no target directory yet (a new
//!   worktree) starts from a reflink copy of the most recently used target
//!   directory of the same repository, so dependencies are not compiled
//!   again. Only a reflink by default: on ext4 a plain copy of a 4 GB target
//!   directory took longer than the compile time it saved (`docs/design.md`
//!   § 16); `slot serve --seed-copy copy` takes a byte copy where the
//!   filesystem has no reflinks. Never hard links: the copy and the sibling
//!   share no file. cargo decides freshness by modification time, so after
//!   the copy every source file of the new mirror that is byte for byte the
//!   sibling's takes the sibling's time, and every other one a time after
//!   every file of the copy: cargo then rebuilds exactly the crates whose
//!   sources differ from the sibling's, and nothing it would not rebuild in
//!   the sibling's tree.
//! - **Eviction.** Before a remote job, target directories and their source
//!   mirrors are deleted, least recently used first, while the cache is over
//!   `--cache-budget` or the filesystem has less than `--min-free-disk` free.
//!   A workspace with a queued or running job is never deleted.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

/// `--cache-idle`: `off` or `0` (no idle age, 0), or a duration in the
/// forms of the command line (`90s`, `30m`, `24h`), seconds.
pub fn parse_idle(s: &str) -> Result<u64, String> {
    match s {
        "off" | "0" => Ok(0),
        _ => crate::run_limit::parse_duration(s),
    }
}

/// How a new workspace's target directory is copied from its sibling.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum SeedCopy {
    /// A reflink copy only; no seed where the filesystem has no reflinks.
    #[default]
    Reflink,
    /// A reflink copy where the filesystem has reflinks, else a byte copy.
    Copy,
}

/// What [`Cache::seed`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seeded {
    /// The workspace id the target directory was copied from.
    pub from: String,
    /// Wall time of the copy and of setting the source times.
    pub took: Duration,
    /// Source files of the new mirror whose content differs from the
    /// sibling's (or that it lacks): each is now newer than every file of
    /// the copy.
    pub differ: usize,
}

/// What is recorded per workspace id.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Meta {
    /// Repository name (the same for every worktree of a repository).
    #[serde(default)]
    pub repo: String,
    /// When a job last started in this workspace, ms since the epoch.
    #[serde(default)]
    pub last_used_ms: i64,
    /// Bytes on disk of the workspace after its last job: its source mirror
    /// and its target directory.
    #[serde(default)]
    pub bytes: u64,
    /// A same-path workspace's target directory, the client's own path;
    /// empty: `<cache-root>/target/<id>`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
}

/// The cache root's `target` directory and the workspace root.
#[derive(Debug, Clone)]
pub struct Cache {
    /// `<cache-root>/target`.
    pub targets: PathBuf,
    /// The workspace root (source mirrors).
    pub ws_root: PathBuf,
    /// The `--same-path-root` directories: a same-path mirror or target
    /// directory is deleted only below one of them.
    pub same_path_roots: Vec<PathBuf>,
}

/// What one pass of [`Cache::evict`] may delete for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Limits {
    /// Bytes the workspaces may take together; 0: no budget.
    pub budget: u64,
    /// Free bytes the filesystem keeps; 0: no floor.
    pub min_free: u64,
    /// A workspace last used before this time, ms since the epoch, is
    /// idle; 0: no idle age.
    pub idle_before_ms: i64,
}

/// Why [`Cache::evict`] deleted a workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// Unused for longer than the idle age.
    Idle,
    /// The workspaces took more than the budget.
    Budget,
    /// The filesystem had less free space than the floor.
    Disk,
}

/// One workspace a pass of [`Cache::evict`] deleted, or failed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evicted {
    /// Workspace id.
    pub id: String,
    /// Its source mirror (its tree, for a same-path workspace).
    pub tree: Option<PathBuf>,
    /// Its recorded size, bytes.
    pub bytes: u64,
    /// When a job or a sync last used it, ms since the epoch.
    pub last_used_ms: i64,
    /// Why it was chosen.
    pub why: Why,
    /// Why its removal failed; `None` when it was deleted.
    pub failed: Option<String>,
}

/// One workspace id with its record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Workspace id.
    pub id: String,
    /// Its record.
    pub meta: Meta,
}

impl Cache {
    /// The cache under `cache_root` for mirrors under `ws_root`.
    pub fn new(cache_root: &Path, ws_root: &Path) -> Self {
        Self {
            targets: cache_root.join("target"),
            ws_root: ws_root.to_path_buf(),
            same_path_roots: Vec::new(),
        }
    }

    /// The same cache, with the `--same-path-root` directories.
    #[must_use]
    pub fn with_roots(mut self, roots: &[PathBuf]) -> Self {
        self.same_path_roots = roots.to_vec();
        self
    }

    /// Whether `p` is absolute, without `.` or `..`, and below (not equal
    /// to) a `--same-path-root`.
    fn below_root(&self, p: &Path) -> bool {
        crate::same_path::plain(p)
            && self
                .same_path_roots
                .iter()
                .any(|r| p.starts_with(r) && p != r)
    }

    /// The source mirror of `id`: `<ws-root>/<id>`, or for a same-path
    /// workspace the tree its link there names, when that lies below a
    /// `--same-path-root`.
    pub fn tree(&self, id: &str) -> Option<PathBuf> {
        let at = self.ws_root.join(id);
        let m = std::fs::symlink_metadata(&at).ok()?;
        if m.file_type().is_symlink() {
            let to = std::fs::read_link(&at).ok()?;
            return self.below_root(&to).then_some(to);
        }
        m.is_dir().then_some(at)
    }

    /// The target directory of `id` with record `m`: the one it names, when
    /// that lies below a `--same-path-root`, else `<cache-root>/target/<id>`.
    fn target_of(&self, id: &str, m: &Meta) -> Option<PathBuf> {
        if m.target.is_empty() {
            return Some(self.dir(id));
        }
        let t = PathBuf::from(&m.target);
        self.below_root(&t).then_some(t)
    }

    /// When a job or a sync last used `id` with record `m`: the later of
    /// the record's time and of the sync's mark (the repository key the
    /// siblings step writes before every sync). A workspace with neither
    /// takes the time its entry in the workspace root last changed, so a
    /// mirror synced by a client that names no key, before its first job,
    /// is not idle.
    fn last_used(&self, id: &str, m: &Meta) -> i64 {
        let ms = |t: SystemTime| {
            t.duration_since(SystemTime::UNIX_EPOCH)
                .ok()
                .and_then(|d| i64::try_from(d.as_millis()).ok())
                .unwrap_or(0)
        };
        let synced = std::fs::metadata(self.ws_root.join(crate::mirror::KEYS_DIR).join(id))
            .and_then(|m| m.modified())
            .map_or(0, ms);
        let used = m.last_used_ms.max(synced);
        if used > 0 {
            return used;
        }
        std::fs::symlink_metadata(self.ws_root.join(id)).map_or(0, |m| {
            use std::os::unix::fs::MetadataExt;
            m.ctime().saturating_mul(1000)
        })
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.targets.join(format!("{id}.json"))
    }

    /// The target directory of `id`.
    pub fn dir(&self, id: &str) -> PathBuf {
        self.targets.join(id)
    }

    /// The record of `id`; the default when there is none.
    pub fn meta(&self, id: &str) -> Meta {
        std::fs::read(self.meta_path(id))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn write_meta(&self, id: &str, m: &Meta) {
        let _ = std::fs::create_dir_all(&self.targets);
        let tmp = self.targets.join(format!(".{id}.json.tmp"));
        if let Ok(b) = serde_json::to_vec(m)
            && std::fs::write(&tmp, b).is_ok()
        {
            let _ = std::fs::rename(&tmp, self.meta_path(id));
        }
    }

    /// Records that a job of `repo` starts in `id` now, building into
    /// `target` (`None` leaves the recorded one).
    pub fn touch(&self, id: &str, repo: &str, target: Option<&Path>, now_ms: i64) {
        let mut m = self.meta(id);
        if !repo.is_empty() {
            m.repo = repo.to_string();
        }
        if let Some(t) = target {
            m.target = if t == self.dir(id) {
                String::new()
            } else {
                t.to_string_lossy().into_owned()
            };
        }
        m.last_used_ms = now_ms;
        self.write_meta(id, &m);
    }

    /// Measures `id`'s source mirror and target directory and records
    /// their size.
    pub fn record_size(&self, id: &str) -> u64 {
        let mut m = self.meta(id);
        let tree = self.tree(id);
        let mut bytes = tree.as_deref().map_or(0, disk_usage);
        if let Some(t) = self.target_of(id, &m)
            && !tree.as_ref().is_some_and(|tree| t.starts_with(tree))
        {
            bytes += disk_usage(&t);
        }
        m.bytes = bytes;
        self.write_meta(id, &m);
        bytes
    }

    /// Every workspace id with a record, a target directory or a source
    /// mirror (a directory or a same-path link in the workspace root).
    pub fn entries(&self) -> Vec<Entry> {
        let names = |dir: &Path| -> Vec<String> {
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        };
        let mut ids: Vec<String> = names(&self.targets)
            .into_iter()
            .filter(|name| !name.starts_with('.'))
            .map(|name| {
                name.strip_suffix(".json")
                    .map_or(name.clone(), str::to_string)
            })
            .chain(
                names(&self.ws_root)
                    .into_iter()
                    .filter(|name| crate::mirror::valid_id(name)),
            )
            .collect();
        ids.sort();
        ids.dedup();
        ids.into_iter()
            .map(|id| Entry {
                meta: self.meta(&id),
                id,
            })
            .collect()
    }

    /// The target directory [`Cache::seed`] copies for a new workspace `id`
    /// of `repo`: the most recently used one of the repository that no job
    /// uses (`busy`).
    pub fn seed_source(&self, id: &str, repo: &str, busy: &HashSet<String>) -> Option<Entry> {
        self.entries()
            .into_iter()
            .filter(|e| {
                e.id != id
                    && e.meta.repo == repo
                    && !busy.contains(&e.id)
                    && self.dir(&e.id).is_dir()
            })
            .max_by_key(|e| e.meta.last_used_ms)
    }

    /// Seeds `id`'s target directory from the most recently used target
    /// directory of the same repository that no job uses (`busy`), by a
    /// copy of kind `how`, then sets the times of `id`'s source mirror
    /// ([`align_sources`]) so cargo rebuilds every crate whose sources
    /// differ from the sibling's. Returns what it did, or the reason nothing
    /// was seeded. Does nothing when `id` already has one.
    pub fn seed(
        &self,
        id: &str,
        repo: &str,
        busy: &HashSet<String>,
        how: SeedCopy,
    ) -> Result<Seeded, String> {
        if repo.is_empty() {
            return Err("no repository name".into());
        }
        if self.dir(id).exists() {
            return Err("target directory exists".into());
        }
        let Some(src) = self.seed_source(id, repo, busy) else {
            return Err(format!("no other target directory of {repo}"));
        };
        let tmp = self.targets.join(format!(".{id}.seed"));
        let _ = std::fs::remove_dir_all(&tmp);
        let t0 = Instant::now();
        // `-a` keeps hard links among the copied files (rustc links a
        // crate's `.rmeta` into its incremental directory) inside the copy;
        // no file of the copy is a link to a file of the sibling.
        let out = Command::new("cp")
            .arg("-a")
            .arg(match how {
                SeedCopy::Reflink => "--reflink=always",
                SeedCopy::Copy => "--reflink=auto",
            })
            .arg(self.dir(&src.id))
            .arg(&tmp)
            .output()
            .map_err(|e| format!("cp: {e}"))?;
        if !out.status.success() {
            let _ = std::fs::remove_dir_all(&tmp);
            let msg = String::from_utf8_lossy(&out.stderr);
            let first = msg.lines().next().unwrap_or("cp failed").trim();
            return Err(match how {
                SeedCopy::Reflink => format!("no reflink copy ({first})"),
                SeedCopy::Copy => format!("no copy ({first})"),
            });
        }
        let differ = align_sources(&self.ws_root.join(id), &self.ws_root.join(&src.id), &tmp);
        std::fs::rename(&tmp, self.dir(id)).map_err(|e| {
            let _ = std::fs::remove_dir_all(&tmp);
            format!("rename: {e}")
        })?;
        let mut mine = self.meta(id);
        mine.repo = repo.to_string();
        mine.bytes = src.meta.bytes;
        self.write_meta(id, &mine);
        Ok(Seeded {
            from: src.id,
            took: t0.elapsed(),
            differ,
        })
    }

    /// Recorded bytes of every workspace together.
    pub fn total(&self) -> (usize, u64) {
        let e = self.entries();
        (e.len(), e.iter().map(|e| e.meta.bytes).sum())
    }

    /// Deletes workspaces, source mirror and target directory, least
    /// recently used first: each one idle past `limits.idle_before_ms`, and
    /// more while the recorded total is over `limits.budget` or the
    /// filesystem has less than `limits.min_free` free. Never one in `keep`
    /// (a queued or running job's), one whose tree holds or lies in the
    /// tree of one in `keep`, or one whose tree or target directory
    /// `in_use` names (a process works in it). A target directory another
    /// workspace's record also names stays. Returns what it deleted, and
    /// what it failed to delete: such a workspace keeps its record, marked
    /// as used now, so the next try comes after the idle age. `disk_free`
    /// reads the free space of a filesystem (`Config::disk_free`).
    pub fn evict(
        &self,
        limits: Limits,
        keep: &HashSet<String>,
        in_use: impl FnMut(&Path) -> bool,
        disk_free: fn(&Path) -> Option<u64>,
    ) -> Vec<Evicted> {
        self.evict_with(limits, keep, in_use, || disk_free(&self.targets))
    }

    fn evict_with(
        &self,
        limits: Limits,
        keep: &HashSet<String>,
        mut in_use: impl FnMut(&Path) -> bool,
        mut free: impl FnMut() -> Option<u64>,
    ) -> Vec<Evicted> {
        let mut entries: Vec<(Entry, i64)> = self
            .entries()
            .into_iter()
            .map(|e| {
                let last = self.last_used(&e.id, &e.meta);
                (e, last)
            })
            .collect();
        entries.sort_by_key(|(_, last)| *last);
        let kept_trees: Vec<PathBuf> = keep.iter().filter_map(|id| self.tree(id)).collect();
        let mut targets: Vec<(String, Option<PathBuf>)> = entries
            .iter()
            .map(|(e, _)| (e.id.clone(), self.target_of(&e.id, &e.meta)))
            .collect();
        let mut total: u64 = entries.iter().map(|(e, _)| e.meta.bytes).sum();
        let mut gone = Vec::new();
        for (e, last) in entries {
            let why = if limits.idle_before_ms > 0 && last < limits.idle_before_ms {
                Why::Idle
            } else if limits.budget > 0 && total > limits.budget {
                Why::Budget
            } else if limits.min_free > 0 && free().is_some_and(|f| f < limits.min_free) {
                Why::Disk
            } else {
                // Sorted by last use: no later one is idle either.
                break;
            };
            // A job or a sync that came since the plan keeps it.
            if keep.contains(&e.id) || self.last_used(&e.id, &self.meta(&e.id)) > last {
                continue;
            }
            let tree = self.tree(&e.id);
            let target = self.target_of(&e.id, &e.meta);
            if tree.as_ref().is_some_and(|t| {
                kept_trees
                    .iter()
                    .any(|k| k.starts_with(t) || t.starts_with(k))
            }) || tree.iter().chain(target.iter()).any(|p| in_use(p))
            {
                continue;
            }
            // A same-path target directory that another workspace also
            // builds into stays.
            let shared = target.as_ref().is_some_and(|t| {
                targets.iter().any(|(id, other)| {
                    *id != e.id
                        && other
                            .as_ref()
                            .is_some_and(|o| o.starts_with(t) || t.starts_with(o))
                })
            });
            let failed = self.remove(&e.id, tree.as_deref(), target.as_deref(), shared);
            if failed.is_none() {
                total = total.saturating_sub(e.meta.bytes);
                targets.retain(|(id, _)| *id != e.id);
            } else {
                let mut m = self.meta(&e.id);
                m.last_used_ms = crate::server::now_ms();
                self.write_meta(&e.id, &m);
                self.record_size(&e.id);
            }
            gone.push(Evicted {
                id: e.id,
                tree,
                bytes: e.meta.bytes,
                last_used_ms: last,
                why,
                failed,
            });
        }
        gone
    }

    /// Deletes workspace `id`: its target directory (unless `shared`), its
    /// source mirror `tree`, its link and its records. Why it failed, if
    /// it did; its link and record then stay, so the tree is not lost.
    fn remove(
        &self,
        id: &str,
        tree: Option<&Path>,
        target: Option<&Path>,
        shared: bool,
    ) -> Option<String> {
        let rm = |p: &Path| match std::fs::remove_dir_all(p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Some(format!("{}: {e}", p.display()))
            }
            _ => None,
        };
        let mut failed = None;
        if let Some(t) = target.filter(|_| !shared) {
            failed = failed.or(rm(t));
        }
        if let Some(t) = tree {
            failed = failed.or(rm(t));
        }
        if failed.is_some() {
            return failed;
        }
        // A same-path link goes; `remove_dir_all` of a link would too, but
        // say so. A mirror under the workspace root went with `tree`.
        let link = self.ws_root.join(id);
        if std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
            let _ = std::fs::remove_file(&link);
        }
        let _ = std::fs::remove_dir_all(self.dir(id));
        let _ = std::fs::remove_file(self.meta_path(id));
        crate::mirror::forget(&self.ws_root, id);
        crate::cargo_fetch::forget(&self.ws_root, id);
        None
    }
}

/// Sets the modification times of source mirror `mirror` after its target
/// directory was seeded into `copy` from the sibling whose mirror is
/// `sibling`. cargo takes a crate as built when no source file is newer
/// than its last build, so:
///
/// - a regular file that the sibling's mirror holds with the same bytes
///   takes the sibling's file's time: cargo decides on it here as it would
///   in the sibling's tree, against the same build times;
/// - every other regular file takes a time after every entry of `copy`, so
///   each crate that holds one is built again.
///
/// Symbolic links are left alone. Returns the count of the second kind.
pub fn align_sources(mirror: &Path, sibling: &Path, copy: &Path) -> usize {
    let now = SystemTime::now();
    let after = match newest(copy) {
        Some(n) if n >= now => n + Duration::from_millis(1),
        _ => now,
    };
    let mut differ = 0;
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(mirror.join(&rel)) else {
            continue;
        };
        for e in rd.flatten() {
            let rel = rel.join(e.file_name());
            let Ok(kind) = e.file_type() else { continue };
            if kind.is_dir() {
                stack.push(rel);
            } else if kind.is_file() {
                let path = mirror.join(&rel);
                let t = same_bytes(&path, &sibling.join(&rel)).unwrap_or_else(|| {
                    differ += 1;
                    after
                });
                let _ = std::fs::File::open(&path).and_then(|f| f.set_modified(t));
            }
        }
    }
    differ
}

/// The newest modification time of `dir` and everything under it,
/// symbolic links not followed.
fn newest(dir: &Path) -> Option<SystemTime> {
    let mut max = std::fs::symlink_metadata(dir).ok()?.modified().ok();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                stack.push(e.path());
            }
            if let Ok(t) = m.modified() {
                max = max.max(Some(t));
            }
        }
    }
    max
}

/// The modification time of `theirs` when it is a regular file with the
/// bytes of `mine`.
fn same_bytes(mine: &Path, theirs: &Path) -> Option<SystemTime> {
    use std::io::Read as _;
    let meta = std::fs::symlink_metadata(theirs)
        .ok()
        .filter(std::fs::Metadata::is_file)?;
    if std::fs::metadata(mine).ok()?.len() != meta.len() {
        return None;
    }
    let mut ours = std::fs::File::open(mine).ok()?;
    let mut sibling = std::fs::File::open(theirs).ok()?;
    let mut ours_buf = vec![0u8; 64 << 10];
    let mut sibling_buf = vec![0u8; 64 << 10];
    loop {
        let got = ours.read(&mut ours_buf).ok()?;
        if got == 0 {
            return (sibling.read(&mut sibling_buf[..1]).ok()? == 0)
                .then(|| meta.modified().ok())
                .flatten();
        }
        sibling.read_exact(&mut sibling_buf[..got]).ok()?;
        if ours_buf[..got] != sibling_buf[..got] {
            return None;
        }
    }
}

/// Bytes on disk under `dir` (allocated blocks, symlinks not followed).
pub fn disk_usage(dir: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else { continue };
            total += m.blocks() * 512;
            if m.is_dir() {
                stack.push(e.path());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache() -> (tempfile::TempDir, Cache) {
        let d = tempfile::tempdir().unwrap();
        let c = Cache::new(&d.path().join("cache"), &d.path().join("ws"));
        (d, c)
    }

    fn make(c: &Cache, id: &str, repo: &str, used: i64, bytes: u64) {
        std::fs::create_dir_all(c.dir(id).join("debug")).unwrap();
        std::fs::write(c.dir(id).join("debug/x"), b"x").unwrap();
        std::fs::create_dir_all(c.ws_root.join(id)).unwrap();
        c.write_meta(
            id,
            &Meta {
                repo: repo.into(),
                last_used_ms: used,
                bytes,
                ..Meta::default()
            },
        );
    }

    fn budget(b: u64) -> Limits {
        Limits {
            budget: b,
            ..Limits::default()
        }
    }

    fn ids(gone: &[Evicted]) -> Vec<(&str, u64, Why)> {
        gone.iter()
            .map(|e| (e.id.as_str(), e.bytes, e.why))
            .collect()
    }

    #[test]
    fn evicts_least_recently_used_first_and_keeps_busy_ones() {
        let (_d, c) = cache();
        make(&c, "a", "r", 1, 10);
        make(&c, "b", "r", 2, 10);
        make(&c, "c", "r", 3, 10);
        let keep: HashSet<String> = ["a".to_string()].into();
        let gone = c.evict_with(budget(20), &keep, |_| false, || None);
        assert_eq!(ids(&gone), [("b", 10, Why::Budget)]);
        assert!(c.dir("a").exists());
        assert!(!c.dir("b").exists());
        assert!(!c.ws_root.join("b").exists());
        assert!(c.dir("c").exists());
    }

    #[test]
    fn evicts_for_the_disk_floor_until_enough_is_free() {
        let (_d, c) = cache();
        make(&c, "a", "r", 1, 10);
        make(&c, "b", "r", 2, 10);
        let mut free = 5u64;
        let floor = Limits {
            min_free: 12,
            ..Limits::default()
        };
        let gone = c.evict_with(
            floor,
            &HashSet::new(),
            |_| false,
            || {
                let f = free;
                free += 10;
                Some(f)
            },
        );
        assert_eq!(ids(&gone), [("a", 10, Why::Disk)]);
        assert!(c.dir("b").exists());
    }

    #[test]
    fn nothing_is_evicted_under_budget_and_floor() {
        let (_d, c) = cache();
        make(&c, "a", "r", 1, 10);
        let both = Limits {
            budget: 100,
            min_free: 1,
            idle_before_ms: 1,
        };
        assert_eq!(
            c.evict_with(both, &HashSet::new(), |_| false, || Some(50)),
            Vec::new()
        );
        assert_eq!(
            c.evict_with(Limits::default(), &HashSet::new(), |_| false, || Some(0)),
            Vec::new()
        );
    }

    #[test]
    fn every_workspace_idle_past_the_age_goes_and_no_other() {
        let (_d, c) = cache();
        make(&c, "a", "r", 100, 10);
        make(&c, "b", "r", 200, 10);
        make(&c, "c", "r", 300, 10);
        make(&c, "d", "r", 50, 10);
        let idle = Limits {
            idle_before_ms: 250,
            ..Limits::default()
        };
        let keep: HashSet<String> = ["d".to_string()].into();
        let gone = c.evict_with(idle, &keep, |_| false, || None);
        assert_eq!(ids(&gone), [("a", 10, Why::Idle), ("b", 10, Why::Idle)]);
        assert!(c.dir("c").exists() && c.ws_root.join("c").exists());
        assert!(c.dir("d").exists(), "a queued or running job's");
    }

    #[test]
    fn a_sync_counts_as_a_use_and_a_mirror_with_no_record_is_found() {
        let (_d, c) = cache();
        make(&c, "a", "r", 100, 10);
        // `a` was synced now: the siblings step wrote its key.
        crate::mirror::siblings(&c.ws_root, "a", "00000000000000aa").unwrap();
        // `b` was synced long ago and never built: no record at all.
        crate::mirror::siblings(&c.ws_root, "b", "00000000000000aa").unwrap();
        std::fs::create_dir_all(c.ws_root.join("b/src")).unwrap();
        std::fs::File::options()
            .write(true)
            .open(c.ws_root.join(crate::mirror::KEYS_DIR).join("b"))
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        let idle = Limits {
            idle_before_ms: crate::server::now_ms() - 60_000,
            ..Limits::default()
        };
        let gone = c.evict_with(idle, &HashSet::new(), |_| false, || None);
        assert_eq!(ids(&gone), [("b", 0, Why::Idle)]);
        assert!(!c.ws_root.join("b").exists());
        assert!(c.ws_root.join("a").exists() && c.dir("a").exists());
        assert!(
            !c.ws_root.join(crate::mirror::KEYS_DIR).join("b").exists(),
            "its key is forgotten"
        );
    }

    #[test]
    fn a_workspace_a_process_uses_is_kept() {
        let (_d, c) = cache();
        make(&c, "a", "r", 1, 10);
        make(&c, "b", "r", 2, 10);
        let used = c.ws_root.join("a");
        let gone = c.evict_with(budget(5), &HashSet::new(), |p| p == used, || None);
        assert_eq!(ids(&gone), [("b", 10, Why::Budget)]);
        assert!(used.exists() && c.dir("a").exists());
    }

    /// A same-path workspace: its tree at `tree`, linked from the workspace
    /// root, building into `target`.
    fn same_path(c: &Cache, id: &str, tree: &Path, target: &Path, used: i64) {
        std::fs::create_dir_all(tree.join("src")).unwrap();
        std::fs::create_dir_all(target.join("debug")).unwrap();
        std::fs::write(target.join("debug/blob"), vec![1u8; 64 << 10]).unwrap();
        crate::mirror::link(&c.ws_root, id, tree).unwrap();
        c.touch(id, "r", Some(target), used);
        c.record_size(id);
    }

    #[test]
    fn a_same_path_workspace_counts_and_goes_with_its_tree_and_target() {
        let (d, c) = cache();
        let home = d.path().join("home");
        let c = c.with_roots(std::slice::from_ref(&home));
        let (tree, own) = (home.join("w/a"), home.join("w/a/target"));
        same_path(&c, "a", &tree, &own, 1);
        assert!(
            c.meta("a").bytes >= 64 << 10,
            "the tree and the target in it count once: {:?}",
            c.meta("a")
        );
        let (tree_b, outside) = (home.join("w/b"), home.join("targets/b"));
        same_path(&c, "b", &tree_b, &outside, 2);
        assert!(c.meta("b").bytes >= 64 << 10, "{:?}", c.meta("b"));
        let gone = c.evict_with(budget(1), &HashSet::new(), |_| false, || None);
        assert_eq!(gone.len(), 2, "{gone:?}");
        assert_eq!(gone[0].tree.as_deref(), Some(tree.as_path()));
        for p in [
            &tree,
            &tree_b,
            &outside,
            &c.ws_root.join("a"),
            &c.ws_root.join("b"),
        ] {
            assert!(
                std::fs::symlink_metadata(p).is_err(),
                "{} is left",
                p.display()
            );
        }
        assert!(
            home.exists() && home.join("targets").exists(),
            "nothing above"
        );
        assert!(c.entries().is_empty(), "{:?}", c.entries());
    }

    #[test]
    fn a_link_out_of_the_same_path_roots_deletes_nothing_there() {
        let (d, c) = cache();
        let home = d.path().join("home");
        let c = c.with_roots(std::slice::from_ref(&home));
        let elsewhere = d.path().join("elsewhere");
        std::fs::create_dir_all(elsewhere.join("src")).unwrap();
        std::fs::create_dir_all(home.join("w")).unwrap();
        crate::mirror::link(&c.ws_root, "a", &elsewhere).unwrap();
        // A record that names a target directory out of the roots, and the
        // root itself as a tree.
        c.touch("a", "r", Some(&elsewhere), 1);
        crate::mirror::link(&c.ws_root, "b", &home).unwrap();
        c.touch("b", "r", Some(&home), 2);
        let gone = c.evict_with(budget(0), &HashSet::new(), |_| false, || None);
        assert_eq!(gone, Vec::new());
        let idle = Limits {
            idle_before_ms: 10,
            ..Limits::default()
        };
        let gone = c.evict_with(idle, &HashSet::new(), |_| false, || None);
        assert_eq!(gone.len(), 2, "{gone:?}");
        assert!(elsewhere.join("src").exists(), "out of the roots: kept");
        assert!(home.join("w").exists(), "a root is never deleted");
    }

    #[test]
    fn a_target_two_workspaces_build_into_and_a_tree_around_a_busy_one_stay() {
        let (d, c) = cache();
        let home = d.path().join("home");
        let c = c.with_roots(std::slice::from_ref(&home));
        let shared = home.join("shared-target");
        same_path(&c, "a", &home.join("w/a"), &shared, 1);
        same_path(&c, "b", &home.join("w/b"), &shared, 5);
        // `c` holds the tree of the busy `d`.
        same_path(&c, "c", &home.join("w/c"), &home.join("w/c/target"), 2);
        same_path(
            &c,
            "d",
            &home.join("w/c/sub"),
            &home.join("w/c/sub/target"),
            3,
        );
        let keep: HashSet<String> = ["d".to_string()].into();
        let idle = Limits {
            idle_before_ms: 4,
            ..Limits::default()
        };
        let gone = c.evict_with(idle, &keep, |_| false, || None);
        assert_eq!(ids(&gone).iter().map(|g| g.0).collect::<Vec<_>>(), ["a"]);
        assert!(!home.join("w/a").exists());
        assert!(shared.join("debug/blob").exists(), "b builds into it too");
        assert!(home.join("w/c/sub/src").exists(), "d's tree is in c's");
    }

    #[test]
    fn seed_picks_the_latest_idle_dir_of_the_same_repo() {
        let (_d, c) = cache();
        make(&c, "old", "r", 1, 10);
        make(&c, "new", "r", 5, 10);
        make(&c, "busy", "r", 9, 10);
        make(&c, "other", "s", 10, 10);
        let busy: HashSet<String> = ["busy".to_string()].into();
        match c.seed("fresh", "r", &busy, SeedCopy::Reflink) {
            Ok(s) => {
                assert_eq!(s.from, "new");
                assert!(c.dir("fresh").join("debug/x").exists());
                assert_eq!(c.meta("fresh").repo, "r");
            }
            // The test filesystem may not do reflinks (ext4, tmpfs): then
            // nothing may be left behind.
            Err(e) => {
                assert!(e.contains("reflink"), "{e}");
                assert!(!c.dir("fresh").exists());
                assert!(!c.targets.join(".fresh.seed").exists());
            }
        }
        assert!(
            c.seed("new", "r", &busy, SeedCopy::Copy).is_err(),
            "existing dir is never replaced"
        );
        assert!(c.seed("x", "nope", &busy, SeedCopy::Copy).is_err());
    }

    fn set_mtime(p: &Path, t: SystemTime) {
        std::fs::File::open(p).unwrap().set_modified(t).unwrap();
    }

    fn write_at(p: &Path, body: &str, t: SystemTime) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
        set_mtime(p, t);
    }

    fn mtime(p: &Path) -> SystemTime {
        std::fs::metadata(p).unwrap().modified().unwrap()
    }

    /// (device, inode) and modification time of every regular file under
    /// `dir`.
    fn files(dir: &Path) -> Vec<((u64, u64), SystemTime)> {
        use std::os::unix::fs::MetadataExt;
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let m = e.path().symlink_metadata().unwrap();
                if m.is_dir() {
                    stack.push(e.path());
                } else if m.is_file() {
                    out.push(((m.dev(), m.ino()), m.modified().unwrap()));
                }
            }
        }
        out
    }

    #[test]
    fn a_seeded_target_is_a_copy_that_shares_no_file_with_its_sibling() {
        let (_d, c) = cache();
        make(&c, "old", "r", 1, 10);
        // rustc links a crate's `.rmeta` into its incremental directory.
        std::fs::hard_link(
            c.dir("old").join("debug/x"),
            c.dir("old").join("debug/x.rmeta"),
        )
        .unwrap();
        let s = c.seed("new", "r", &HashSet::new(), SeedCopy::Copy).unwrap();
        assert_eq!(s.from, "old");
        let theirs: Vec<(u64, u64)> = files(&c.dir("old")).into_iter().map(|f| f.0).collect();
        let mine = files(&c.dir("new"));
        assert_eq!(mine.len(), 2, "{mine:?}");
        assert!(
            mine.iter().all(|(i, _)| !theirs.contains(i)),
            "a file of the copy is a hard link into the sibling's"
        );
        assert_eq!(
            std::fs::read(c.dir("new").join("debug/x.rmeta")).unwrap(),
            b"x"
        );
    }

    #[test]
    fn after_a_seed_only_sources_that_differ_from_the_siblings_are_newer_than_the_copy() {
        let (_d, c) = cache();
        make(&c, "old", "r", 1, 10);
        let now = SystemTime::now();
        let h = Duration::from_secs(3600);
        let (theirs, mine) = (c.ws_root.join("old/src"), c.ws_root.join("new/src"));
        // The sibling's sources, then its build.
        write_at(&theirs.join("same.rs"), "same", now - 3 * h);
        write_at(&theirs.join("changed.rs"), "v1", now - 3 * h);
        write_at(&theirs.join("sub/deep.rs"), "deep", now - 3 * h);
        set_mtime(&c.dir("old").join("debug/x"), now - 2 * h);
        // The new mirror, with older times than the sibling's build.
        write_at(&mine.join("same.rs"), "same", now - 4 * h);
        write_at(&mine.join("changed.rs"), "v2", now - 4 * h);
        write_at(&mine.join("sub/deep.rs"), "deep", now - 4 * h);
        write_at(&mine.join("added.rs"), "new", now - 4 * h);
        std::os::unix::fs::symlink("same.rs", mine.join("link.rs")).unwrap();

        let s = c.seed("new", "r", &HashSet::new(), SeedCopy::Copy).unwrap();
        assert_eq!(s.differ, 2, "{s:?}");
        for f in ["same.rs", "sub/deep.rs"] {
            assert_eq!(mtime(&mine.join(f)), mtime(&theirs.join(f)), "{f}");
        }
        let copy = files(&c.dir("new"));
        for f in ["changed.rs", "added.rs"] {
            let t = mtime(&mine.join(f));
            assert!(
                copy.iter().all(|(_, m)| *m < t),
                "{f} at {t:?} is not newer than the copy: {copy:?}"
            );
        }
    }

    #[test]
    fn touch_and_size_are_recorded() {
        let (_d, c) = cache();
        make(&c, "a", "r", 1, 0);
        c.touch("a", "r", None, 77);
        assert_eq!(c.meta("a").last_used_ms, 77);
        assert!(c.record_size("a") > 0);
        assert_eq!(c.entries().len(), 1);
    }
}

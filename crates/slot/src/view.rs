//! One path for every tree of a repository (`slot serve --tree-view <dir>`).
//!
//! sccache keys a Rust compile on its working directory, on every `CARGO_*`
//! variable (`CARGO_MANIFEST_DIR` and `CARGO_MANIFEST_PATH` name the tree)
//! and on every variable rustc records in dep-info (`OUT_DIR` names the
//! target directory). Two trees of one repository at two paths therefore
//! share no entry, on one node and with one cache: each tree compiles its
//! workspace's crates again. sccache's base directories (`SCCACHE_BASEDIRS`)
//! apply to C and C++ only, and `--remap-path-prefix` names the tree in the
//! command line, which is part of the key too.
//!
//! In a tree view a synced cargo job runs in a mount namespace of its own
//! (bubblewrap, as the daemon's user): its tree is at
//! `<dir>/src/<repository>` and its target directory at
//! `<dir>/target/<repository>`, so every tree of a repository builds at the
//! same two paths, each with its own files. `<dir>` is a tmpfs in that
//! namespace alone: two jobs of one repository each see their own tree
//! there, never the other's. The compile cache server runs outside the
//! namespace and cannot read the view's paths; the job's sccache clients
//! compile themselves (`SCCACHE_CLIENT_SIDE=1`) and use the server only as
//! the store. The job's output names the real paths again ([`Wrapped::rewrite`]).
//!
//! The view's target directory is bound from [`TARGET`] in the tree's
//! target directory, not from that directory itself. A job that is not
//! cargo, and a job the view has no place for, run at the tree's real path
//! and build there; cargo keeps paths relative to the tree in its freshness
//! records and leaves out
//! the variables it sets itself (`CARGO_MANIFEST_DIR`), so a binary compiled
//! at one path counts as fresh at the other and runs with the paths it was
//! compiled at. Kept apart, each mode compiles and runs its own binaries.
//! The output still names the tree's target directory, where the client
//! puts the products it fetches from [`Wrapped::target`].
//!
//! The other roots of the job's workspace (`--root`, `.slot.toml` `roots`,
//! `crate::roots`) are in the view at the same position relative to the
//! tree as on the caller's machine ([`TreeView::roots`]): a root `../specs`
//! of the tree is at `<dir>/src/specs`, bound from its synced copy on this
//! host. A root further up, or one at `../<repository>`, has no place
//! there: the daemon then runs the job without the view.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::toolchain;

/// Set to `1` in a job in a tree view: sccache's client computes the key and
/// runs rustc in the job, and the server outside the view only stores.
pub const CLIENT_SIDE: &str = "SCCACHE_CLIENT_SIDE";

/// The largest message an sccache server takes. A client in a tree view
/// stores each entry through the server in one message, and sccache 0.18
/// takes none over 8 MiB unless this names more: the rlib of a large crate
/// is then never stored, and every tree compiles it again. A node's server
/// starts with [`MAX_FRAME`] (`contrib/node/provision.sh`); a job in a view
/// gets it too, for a server its own client starts.
pub const MAX_FRAME_ENV: &str = "SCCACHE_MAX_FRAME_LENGTH";

/// 1 GiB, more than any cache entry.
pub const MAX_FRAME: &str = "1073741824";

/// The socket of `slot __cache-count` in a job's view
/// ([`crate::cache_count`]).
const COUNT_SOCKET: &str = "sccache.sock";

/// The directory in a tree's target directory that its jobs in the view
/// build into. A leading dot: no cargo profile or tool names a directory
/// of the target directory so, and eviction, `cargo clean` and a copy of
/// the target directory take it along.
pub const TARGET: &str = ".slot-view";

/// The tree view of a daemon started with `--tree-view`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeView {
    bwrap: PathBuf,
    dir: PathBuf,
}

/// A job's command in its view: what the daemon starts, the environment it
/// starts it with and the paths to rewrite in its output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wrapped {
    /// `bwrap`, its options, `--`, the job's own command.
    pub argv: Vec<String>,
    /// The job's environment with the view's target directory and
    /// [`CLIENT_SIDE`].
    pub env: Vec<String>,
    /// `(view path, real path)` pairs for the job's output, the longest
    /// view path first: at each position the first pair that matches wins,
    /// so `<dir>/src/core` does not take `<dir>/src/core-ui` and
    /// `<dir>/src/co` does not take `<dir>/src/core`.
    pub rewrite: Vec<(String, String)>,
    /// The paths, for the job's record.
    pub view: crate::types::JobView,
    /// Where the job's target directory is on this host: [`TARGET`] in the
    /// tree's target directory. The output names the tree's.
    pub target: PathBuf,
}

/// A root of a job's workspace other than its tree, and where the view
/// holds it ([`TreeView::roots`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    /// The root's path on the caller's machine, where its synced copy is on
    /// this host (same-path mode): bound into the view from there.
    pub path: PathBuf,
    /// Where the job sees it: `<dir>/src/<rest>` for a root `../<rest>` of
    /// the tree.
    pub view: PathBuf,
    /// The directory bound at `view` in place of `path`: for a root that
    /// `--root-from` replaced for this job, the copy of its replacement at
    /// the replacement's own path on this host (`RootFrom::bound`).
    pub from: Option<PathBuf>,
}

/// A root bound for one job at its real path ([`TreeView::bind_roots`]):
/// in the job's namespace `at` shows the files of `from`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bind {
    /// The replacement's copy at its own path on this host.
    pub from: PathBuf,
    /// The root's path, where the job reads it.
    pub at: PathBuf,
}

impl TreeView {
    /// The view at `dir` with `bwrap` from `PATH`, after a probe that it can
    /// put a tmpfs over `dir` in a namespace of its own. `dir` must be an
    /// absolute, existing directory; the view hides what it holds from the
    /// jobs, nothing is written to it. An error says why no job could run
    /// in the view: the daemon then does not start.
    pub fn find(dir: PathBuf) -> Result<Self> {
        if !crate::same_path::plain(&dir) || dir == Path::new("/") {
            bail!(
                "--tree-view {}: name an absolute directory below /, without . or ..",
                dir.display()
            );
        }
        if !dir.is_dir() {
            bail!(
                "--tree-view {}: no such directory; create it (empty, any owner) or start \
                 without --tree-view",
                dir.display()
            );
        }
        let path = std::env::var("PATH").unwrap_or_default();
        let bwrap = std::env::split_paths(&path)
            .chain([PathBuf::from("/usr/bin")])
            .map(|d| d.join("bwrap"))
            .find(|p| p.is_file())
            .context(
                "--tree-view needs bubblewrap, and `bwrap` is not on PATH: install it \
                 (`dnf install bubblewrap`, `apt install bubblewrap`, `pacman -S bubblewrap`) \
                 or start without --tree-view",
            )?;
        let v = Self { bwrap, dir };
        v.probe()?;
        Ok(v)
    }

    /// Runs `true` in the view of an empty tree.
    fn probe(&self) -> Result<()> {
        let s = |p: &Path| p.to_string_lossy().into_owned();
        let out = Command::new(&self.bwrap)
            .args(["--dev-bind", "/", "/", "--tmpfs"])
            .arg(s(&self.dir))
            .args(["--dir"])
            .arg(s(&self.dir.join("src/probe")))
            .args(["--", "true"])
            .output()
            .with_context(|| format!("--tree-view: run {}", self.bwrap.display()))?;
        if !out.status.success() {
            bail!(
                "--tree-view: {} cannot make a mount namespace here ({}): {}; unprivileged \
                 user namespaces may be off (`sysctl user.max_user_namespaces`)",
                self.bwrap.display(),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// The directory the view covers.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Where a job of repository `repo` sees its tree and its target
    /// directory.
    pub fn paths(&self, repo: &str) -> (PathBuf, PathBuf) {
        let n = name(repo);
        (
            self.dir.join("src").join(&n),
            self.dir.join("target").join(n),
        )
    }

    /// Where the view holds `roots`, the other roots of the workspace of a
    /// job of repository `repo` whose tree is at `client` on the caller's
    /// machine: each at the same position relative to the tree as there. A
    /// root `../<rest>` of the tree is at `<dir>/src/<rest>`, beside the
    /// tree's `<dir>/src/<repository>`. A root in the tree or in another
    /// root is reached through that one and gets no place of its own.
    ///
    /// An error names a root the view has no place for, and the job then
    /// runs without the view: a root further up than `../` would be outside
    /// `<dir>/src` (beside the target directories, or above the view), a
    /// root that holds the tree would be `<dir>/src` itself, and a root
    /// `../<repository>` (when the tree's own directory has another name)
    /// would be on the tree's place. So is a path that is not absolute
    /// without `.` or `..`, and a root that is no directory on this host.
    pub fn roots(&self, repo: &str, client: &Path, roots: &[PathBuf]) -> Result<Vec<Root>, String> {
        if roots.is_empty() {
            return Ok(Vec::new());
        }
        let plain = crate::same_path::plain;
        if !plain(client) || client.parent().is_none() {
            return Err(format!(
                "the job's tree {} is not an absolute path below / without . or ..",
                client.display()
            ));
        }
        if let Some(r) = roots.iter().find(|r| !plain(r)) {
            return Err(format!(
                "root {} is not an absolute path without . or ..",
                r.display()
            ));
        }
        let base = self.dir.join("src");
        let (src, _) = self.paths(repo);
        let beside = client.parent().unwrap_or(client);
        let mut placed = Vec::new();
        for (i, r) in roots.iter().enumerate() {
            let held = r.starts_with(client)
                || roots
                    .iter()
                    .enumerate()
                    .any(|(j, o)| if o == r { j < i } else { r.starts_with(o) });
            if held {
                continue;
            }
            let view = match r.strip_prefix(beside) {
                Ok(rest) if !rest.as_os_str().is_empty() => base.join(rest),
                _ => {
                    return Err(format!(
                        "root {} is not beside the job's tree {}: in the view it would be at {}, \
                         not below {}",
                        r.display(),
                        client.display(),
                        position(&src, client, r).display(),
                        base.display()
                    ));
                }
            };
            if view.starts_with(&src) {
                return Err(format!(
                    "root {} would be at {} in the view, the place of the job's tree",
                    r.display(),
                    view.display()
                ));
            }
            if !r.is_dir() {
                return Err(format!("root {} is no directory on this host", r.display()));
            }
            placed.push(Root {
                path: r.clone(),
                view,
                from: None,
            });
        }
        Ok(placed)
    }

    /// `argv` of `job` in its view: its tree at the view's source path,
    /// [`TARGET`] in its target directory (created when missing) at the
    /// view's target path, its other roots at their places
    /// ([`Self::roots`]), started in its working directory's place below the
    /// source path. The output's view paths go back to the tree's path on
    /// the client, the target directory itself and each root's own path.
    /// With
    /// [`Job::count`] the command runs under `slot __cache-count`, which
    /// counts the job's sccache clients on their way to the server the
    /// job's environment names.
    pub fn wrap(&self, job: &Job<'_>, env: Vec<String>, argv: Vec<String>) -> Wrapped {
        let s = |p: &Path| p.to_string_lossy().into_owned();
        let (src, target) = self.paths(job.repo);
        let under = |rel: &Path| {
            if rel.as_os_str().is_empty() {
                src.clone()
            } else {
                src.join(rel)
            }
        };
        let cwd = job
            .cwd
            .strip_prefix(job.tree)
            .map_or_else(|_| src.clone(), under);
        let built = job.target.join(TARGET);
        let _ = std::fs::create_dir_all(&built);
        let mut a = vec![
            s(&self.bwrap),
            "--dev-bind".into(),
            "/".into(),
            "/".into(),
            "--tmpfs".into(),
            s(&self.dir),
            "--bind".into(),
            s(job.tree),
            s(&src),
            "--bind".into(),
            s(&built),
            s(&target),
        ];
        for r in job.roots {
            let from = r.from.as_ref().unwrap_or(&r.path);
            a.extend(["--bind".into(), s(from), s(&r.view)]);
        }
        a.extend(["--chdir".into(), s(&cwd), "--".into()]);
        if let Some(c) = &job.count {
            a.extend([
                s(c.exe),
                "__cache-count".into(),
                "--listen".into(),
                s(&self.dir.join(COUNT_SOCKET)),
                "--upstream".into(),
                crate::cache_count::Upstream::of(&env).arg(),
                "--out".into(),
                s(c.out),
                "--".into(),
            ]);
        }
        a.extend(argv);
        let env = toolchain::set(env, "CARGO_TARGET_DIR", &s(&target));
        let env = toolchain::unset(env, &["CARGO_BUILD_TARGET_DIR"]);
        let env = toolchain::set(env, "PWD", &s(&cwd));
        let env = if toolchain::get(&env, MAX_FRAME_ENV).is_some() {
            env
        } else {
            toolchain::set(env, MAX_FRAME_ENV, MAX_FRAME)
        };
        let mut env = toolchain::set(env, CLIENT_SIDE, "1");
        // The tree's root as git prints it, where a job compares it with
        // git's own answer: in the view that is the source path.
        let key = format!("{}=", crate::git_state::TOPLEVEL_ENV);
        for e in &mut env {
            if let Some(v) = e.strip_prefix(&key) {
                let real = job
                    .tree
                    .canonicalize()
                    .unwrap_or_else(|_| job.tree.to_path_buf());
                if let Ok(rel) = Path::new(v).strip_prefix(&real) {
                    *e = format!("{key}{}", under(rel).display());
                }
            }
        }
        // Each other root's place, which the client named by its path here:
        // in the view that is where the root is bound.
        for e in &mut env {
            let Some((k, v)) = e.split_once('=') else {
                continue;
            };
            if !(k.starts_with(crate::git_state::ROOT_PREFIX) && k.ends_with("_TOPLEVEL")) {
                continue;
            }
            let at = Path::new(v);
            if let Some(r) = job
                .roots
                .iter()
                .find(|r| r.path == at || r.path.canonicalize().is_ok_and(|p| p == at))
            {
                *e = format!("{k}={}", r.view.display());
            }
        }
        let mut rewrite = vec![(s(&target), s(job.target)), (s(&src), job.client.into())];
        rewrite.extend(job.roots.iter().map(|r| (s(&r.view), s(&r.path))));
        rewrite.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
        Wrapped {
            argv: a,
            env,
            rewrite,
            view: crate::types::JobView {
                source: s(&src),
                target: s(&target),
                roots: job.roots.iter().map(|r| s(&r.view)).collect(),
            },
            target: built,
        }
    }

    /// `argv` and `env` of a job at its real path whose roots `binds`
    /// replace for it alone (`--root-from`): it runs in a mount namespace
    /// of its own where each root's path shows the files of its
    /// replacement's copy, an outer root bound before a root in it, and
    /// every other path is the host's. The copy at the root's path stays as
    /// it is for every other job. The job's sccache clients compile
    /// themselves ([`CLIENT_SIDE`]): the compile cache server outside the
    /// namespace would read the root's own files. A process the job starts
    /// outside its namespace through a daemon (a container) sees the
    /// root's own files too. `cwd` is the job's working directory.
    pub fn bind_roots(
        &self,
        binds: &[Bind],
        cwd: &Path,
        env: Vec<String>,
        argv: Vec<String>,
    ) -> (Vec<String>, Vec<String>) {
        let s = |p: &Path| p.to_string_lossy().into_owned();
        let mut binds: Vec<&Bind> = binds.iter().collect();
        binds.sort_by_key(|b| b.at.components().count());
        let mut a = vec![s(&self.bwrap), "--dev-bind".into(), "/".into(), "/".into()];
        for b in binds {
            a.extend(["--bind".into(), s(&b.from), s(&b.at)]);
        }
        a.extend(["--chdir".into(), s(cwd), "--".into()]);
        a.extend(argv);
        let env = if toolchain::get(&env, MAX_FRAME_ENV).is_some() {
            env
        } else {
            toolchain::set(env, MAX_FRAME_ENV, MAX_FRAME)
        };
        (a, toolchain::set(env, CLIENT_SIDE, "1"))
    }
}

/// Where `root` would be in a view whose tree, at `client` on the caller's
/// machine, is at `src`: the same position relative to `src`, lexically.
/// Both paths are absolute without `.` or `..`.
fn position(src: &Path, client: &Path, root: &Path) -> PathBuf {
    let common = client
        .components()
        .zip(root.components())
        .take_while(|(a, b)| a == b)
        .count();
    let mut at = src.to_path_buf();
    for _ in common..client.components().count() {
        at.pop();
    }
    at.extend(root.components().skip(common));
    at
}

/// `slot __cache-count` for a job in a view ([`crate::cache_count`]).
#[derive(Debug, Clone, Copy)]
pub struct Count<'a> {
    /// The slot binary.
    pub exe: &'a Path,
    /// The file the counts go to when the job ends.
    pub out: &'a Path,
}

/// What the daemon knows about a job as it starts it in a view.
#[derive(Debug, Clone, Copy)]
pub struct Job<'a> {
    /// The job's repository name (`Request::repo`).
    pub repo: &'a str,
    /// The job's tree on this host.
    pub tree: &'a Path,
    /// The job's target directory on this host.
    pub target: &'a Path,
    /// The job's working directory, below `tree`.
    pub cwd: &'a Path,
    /// The tree's path on the client.
    pub client: &'a str,
    /// The other roots of the job's workspace and their places in the view
    /// ([`TreeView::roots`]).
    pub roots: &'a [Root],
    /// Counts the job's sccache clients when set.
    pub count: Option<Count<'a>>,
}

/// `repo` as one path component: letters, digits, `.`, `_` and `-`, every
/// other character `_`, at most 64 characters, never `.` or `..` or
/// starting with a dot; `tree` when nothing is left.
pub fn name(repo: &str) -> String {
    let n: String = repo
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let n = n.trim_start_matches('.');
    if n.is_empty() {
        "tree".into()
    } else {
        n.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> TreeView {
        TreeView {
            bwrap: "/usr/bin/bwrap".into(),
            dir: "/srv/view".into(),
        }
    }

    /// Two trees of one repository get the same command line, working
    /// directory and target variable; each binds its own tree and the
    /// view's directory in its own target directory, and the output goes
    /// back to each one's real paths, the target directory itself.
    #[test]
    fn two_trees_of_one_repository_see_the_same_paths() {
        let root = tempfile::tempdir().unwrap();
        let mut lines = Vec::new();
        for wt in ["wt-a", "wt-b"] {
            let tree = root.path().join(wt);
            let target = root.path().join("cache/target").join(wt);
            let w = view().wrap(
                &Job {
                    repo: "slot",
                    tree: &tree,
                    target: &target,
                    cwd: &tree.join("crates/x"),
                    client: &format!("/client/{wt}"),
                    roots: &[],
                    count: None,
                },
                vec![
                    "HOME=/h".into(),
                    format!("CARGO_TARGET_DIR={}", target.display()),
                    "CARGO_BUILD_TARGET_DIR=/elsewhere".into(),
                ],
                vec!["cargo".into(), "build".into()],
            );
            let built = target.join(TARGET);
            assert!(built.is_dir(), "the view's target directory is created");
            assert_eq!(w.target, built);
            let line = w.argv.join(" ");
            assert!(line.starts_with("/usr/bin/bwrap --dev-bind / / --tmpfs /srv/view "));
            assert!(line.contains(&format!("--bind {} /srv/view/src/slot ", tree.display())));
            assert!(line.contains(&format!(
                "--bind {} /srv/view/target/slot ",
                built.display()
            )));
            assert!(line.ends_with("--chdir /srv/view/src/slot/crates/x -- cargo build"));
            assert_eq!(
                w.env,
                [
                    "HOME=/h",
                    "CARGO_TARGET_DIR=/srv/view/target/slot",
                    "PWD=/srv/view/src/slot/crates/x",
                    "SCCACHE_MAX_FRAME_LENGTH=1073741824",
                    "SCCACHE_CLIENT_SIDE=1",
                ]
            );
            assert_eq!(
                w.view,
                crate::types::JobView {
                    source: "/srv/view/src/slot".into(),
                    target: "/srv/view/target/slot".into(),
                    roots: Vec::new(),
                }
            );
            assert_eq!(
                w.rewrite,
                [
                    (
                        "/srv/view/target/slot".to_string(),
                        target.display().to_string()
                    ),
                    ("/srv/view/src/slot".to_string(), format!("/client/{wt}")),
                ]
            );
            let mut env = w.env.clone();
            env.sort();
            lines.push((
                w.argv
                    .iter()
                    .filter(|a| !a.starts_with(&root.path().display().to_string()))
                    .cloned()
                    .collect::<Vec<_>>(),
                env,
            ));
        }
        assert_eq!(lines[0], lines[1]);
    }

    /// The tree's root that `git_state` names is the source path in the view,
    /// so a job that compares it with git's toplevel there finds them equal;
    /// another value stays.
    #[test]
    fn the_git_toplevel_of_the_tree_is_its_path_in_the_view() {
        let root = tempfile::tempdir().unwrap();
        let tree = root.path().join("wt");
        std::fs::create_dir_all(tree.join("inner")).unwrap();
        let real = tree.canonicalize().unwrap();
        let job = Job {
            repo: "slot",
            tree: &tree,
            target: &root.path().join("t"),
            cwd: &tree,
            client: "/client/wt",
            roots: &[],
            count: None,
        };
        for (given, want) in [
            (real.display().to_string(), "/srv/view/src/slot".to_string()),
            (
                real.join("inner").display().to_string(),
                "/srv/view/src/slot/inner".to_string(),
            ),
            ("/elsewhere".to_string(), "/elsewhere".to_string()),
        ] {
            let w = view().wrap(&job, vec![format!("SLOT_GIT_TOPLEVEL={given}")], vec![]);
            assert!(
                w.env.contains(&"PWD=/srv/view/src/slot".to_string()),
                "{:?}",
                w.env
            );
            assert!(w.argv.join(" ").ends_with("--chdir /srv/view/src/slot --"));
            assert!(
                w.env.contains(&format!("SLOT_GIT_TOPLEVEL={want}")),
                "{given}: {:?}",
                w.env
            );
        }
    }

    /// With counting, the job's command runs under `slot __cache-count`
    /// inside the view, its socket in the view's own directory and its
    /// upstream the server the job's environment names; a frame limit the
    /// job sets itself stays.
    #[test]
    fn a_counted_job_runs_under_the_cache_counter() {
        let root = tempfile::tempdir().unwrap();
        let tree = root.path().join("wt");
        let out = Path::new("/state/cache-7.json");
        let w = view().wrap(
            &Job {
                repo: "slot",
                tree: &tree,
                target: &root.path().join("t"),
                cwd: &tree,
                client: "/client/wt",
                roots: &[],
                count: Some(Count {
                    exe: Path::new("/usr/local/bin/slot"),
                    out,
                }),
            },
            vec![
                "SCCACHE_SERVER_PORT=4300".into(),
                "SCCACHE_MAX_FRAME_LENGTH=99999999".into(),
            ],
            vec!["cargo".into(), "build".into()],
        );
        assert!(
            w.argv.join(" ").ends_with(
                "--chdir /srv/view/src/slot -- /usr/local/bin/slot __cache-count \
                 --listen /srv/view/sccache.sock --upstream 4300 \
                 --out /state/cache-7.json -- cargo build"
            ),
            "{:?}",
            w.argv
        );
        assert!(
            w.env
                .contains(&"SCCACHE_MAX_FRAME_LENGTH=99999999".to_string()),
            "{:?}",
            w.env
        );
    }

    /// The roots of a workspace in `<tmp>/w` beside the tree `<tmp>/w/wt-a`
    /// of repository `core`: `specs`, `ui/app` and `ui` (which holds
    /// `ui/app`), created as directories; the tree, its `inner` directory,
    /// and the directory of the roots.
    fn workspace(tmp: &Path) -> (PathBuf, Vec<PathBuf>) {
        let w = tmp.join("w");
        for d in ["wt-a/inner", "specs", "ui/app", "core/x"] {
            std::fs::create_dir_all(w.join(d)).unwrap();
        }
        (
            w.join("wt-a"),
            ["specs", "ui/app", "ui"].map(|r| w.join(r)).to_vec(),
        )
    }

    /// Each root `../<rest>` of the tree is at `<view>/src/<rest>`, in the
    /// order named; a root in another root, named again, or in the tree is
    /// reached through that one and gets no place.
    #[test]
    fn a_root_beside_the_tree_is_at_the_same_position_in_the_view() {
        let tmp = tempfile::tempdir().unwrap();
        let (tree, roots) = workspace(tmp.path());
        let mut named = roots.clone();
        named.extend([roots[0].clone(), tree.join("inner")]);
        let placed = view().roots("core", &tree, &named).unwrap();
        assert_eq!(
            placed,
            [
                Root {
                    path: roots[0].clone(),
                    view: "/srv/view/src/specs".into(),
                    from: None,
                },
                Root {
                    path: roots[2].clone(),
                    view: "/srv/view/src/ui".into(),
                    from: None,
                },
            ]
        );
        assert_eq!(view().roots("core", &tree, &[]).unwrap(), []);
        assert_eq!(
            view().roots("core", &tree, &roots[1..2]).unwrap(),
            [Root {
                path: roots[1].clone(),
                view: "/srv/view/src/ui/app".into(),
                from: None,
            }]
        );
    }

    /// A root the view has no place for is refused with the place it would
    /// have had: further up than `../` (outside `<view>/src`), the
    /// directory that holds the tree (`<view>/src` itself), `../core` and a
    /// path in it (the tree's own place, its directory being `wt-a`), a path
    /// with `..` or a relative one, and a root that is not on this host.
    #[test]
    fn a_root_without_a_place_in_the_view_is_refused_with_the_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let (tree, _) = workspace(tmp.path());
        let w = tree.parent().unwrap();
        let up = w.parent().unwrap();
        let cases = [
            (
                up.join("specs"),
                "in the view it would be at /srv/view/specs, not below /srv/view/src",
            ),
            (
                w.to_path_buf(),
                "in the view it would be at /srv/view/src, not below /srv/view/src",
            ),
            (
                PathBuf::from("/"),
                "in the view it would be at /, not below /srv/view/src",
            ),
            (
                w.join("core"),
                "would be at /srv/view/src/core in the view, the place of the job's tree",
            ),
            (
                w.join("core/x"),
                "would be at /srv/view/src/core/x in the view, the place of the job's tree",
            ),
            (
                w.join("specs/../.."),
                "is not an absolute path without . or ..",
            ),
            (
                PathBuf::from("specs"),
                "is not an absolute path without . or ..",
            ),
            (w.join("missing"), "is no directory on this host"),
        ];
        for (root, want) in cases {
            let e = view()
                .roots("core", &tree, &[w.join("specs"), root.clone()])
                .unwrap_err();
            assert!(e.starts_with(&format!("root {} ", root.display())), "{e}");
            assert!(e.ends_with(want), "{root:?}: {e}");
        }
        let e = view()
            .roots("core", Path::new("wt-a"), &[w.join("specs")])
            .unwrap_err();
        assert_eq!(
            e,
            "the job's tree wt-a is not an absolute path below / without . or .."
        );
    }

    /// The roots are bound after the tree and the target directory; the
    /// record names their places; the output goes back to each root's own
    /// path, the longest view path first, so neither the tree's
    /// `<view>/src/core` nor a root's `<view>/src/co` takes the other's
    /// paths.
    #[test]
    fn a_jobs_roots_are_bound_at_their_places_and_its_output_names_their_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let (tree, _) = workspace(tmp.path());
        let w = tree.parent().unwrap();
        for d in ["co", "core-ui"] {
            std::fs::create_dir_all(w.join(d)).unwrap();
        }
        let roots = view()
            .roots("core", &tree, &[w.join("co"), w.join("core-ui")])
            .unwrap();
        let target = tmp.path().join("t");
        let wrapped = view().wrap(
            &Job {
                repo: "core",
                tree: &tree,
                target: &target,
                cwd: &tree,
                client: &tree.display().to_string(),
                roots: &roots,
                count: None,
            },
            vec![],
            vec!["cargo".into(), "test".into()],
        );
        let line = wrapped.argv.join(" ");
        assert!(
            line.contains(&format!(
                "--bind {} /srv/view/target/core --bind {} /srv/view/src/co --bind {} \
                 /srv/view/src/core-ui --chdir /srv/view/src/core -- cargo test",
                target.join(TARGET).display(),
                w.join("co").display(),
                w.join("core-ui").display()
            )),
            "{line}"
        );
        assert_eq!(
            wrapped.view.roots,
            ["/srv/view/src/co", "/srv/view/src/core-ui"]
        );
        let mut r = crate::rewrite::Rewriter::pairs(&wrapped.rewrite);
        let mut out = r.push(
            b"/srv/view/src/core/a /srv/view/src/core-ui/b /srv/view/src/co/c \
              /srv/view/target/core/d\n",
        );
        out.extend(r.finish());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!(
                "{}/a {}/b {}/c {}/d\n",
                tree.display(),
                w.join("core-ui").display(),
                w.join("co").display(),
                target.display()
            )
        );
    }

    /// A root's place in the job's git variables is where the view binds
    /// it, so a build in the root finds its own state by its directory; a
    /// place the view does not hold stays.
    #[test]
    fn a_roots_git_place_is_its_place_in_the_view() {
        let tmp = tempfile::tempdir().unwrap();
        let (tree, _) = workspace(tmp.path());
        let w = tree.parent().unwrap();
        std::fs::create_dir_all(w.join("co")).unwrap();
        let co = w.join("co").canonicalize().unwrap();
        let roots = view().roots("core", &tree, &[w.join("co")]).unwrap();
        let target = tmp.path().join("t");
        let wrapped = view().wrap(
            &Job {
                repo: "core",
                tree: &tree,
                target: &target,
                cwd: &tree,
                client: &tree.display().to_string(),
                roots: &roots,
                count: None,
            },
            vec![
                format!("SLOT_GIT_ROOT_1_TOPLEVEL={}", co.display()),
                "SLOT_GIT_ROOT_1_HEAD=feed".into(),
                "SLOT_GIT_ROOT_2_TOPLEVEL=/elsewhere".into(),
            ],
            vec!["cargo".into(), "test".into()],
        );
        for want in [
            "SLOT_GIT_ROOT_1_TOPLEVEL=/srv/view/src/co",
            "SLOT_GIT_ROOT_1_HEAD=feed",
            "SLOT_GIT_ROOT_2_TOPLEVEL=/elsewhere",
        ] {
            assert!(
                wrapped.env.iter().any(|e| e == want),
                "{want}: {:?}",
                wrapped.env
            );
        }
    }

    #[test]
    fn a_repository_name_is_one_plain_path_component() {
        assert_eq!(name("slot"), "slot");
        assert_eq!(name("my repo/x"), "my_repo_x");
        assert_eq!(name(".."), "tree");
        assert_eq!(name(".hidden"), "hidden");
        assert_eq!(name(""), "tree");
        assert_eq!(name(&"a".repeat(100)).len(), 64);
    }

    #[test]
    fn the_view_needs_an_existing_absolute_directory() {
        let e = TreeView::find("relative".into()).unwrap_err().to_string();
        assert!(e.contains("absolute"), "{e}");
        let e = TreeView::find("/".into()).unwrap_err().to_string();
        assert!(e.contains("absolute directory below /"), "{e}");
        let d = tempfile::tempdir().unwrap();
        let e = TreeView::find(d.path().join("missing"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("no such directory"), "{e}");
    }

    /// A root `--root-from` binds for the job is bound at its place in the
    /// view from its replacement's copy; its output and its git variable
    /// still name the root by its own path.
    #[test]
    fn a_bound_root_is_at_its_place_with_its_replacements_files() {
        let root = tempfile::tempdir().unwrap();
        let tree = root.path().join("core");
        let target = root.path().join("target");
        let roots = [Root {
            path: "/w/specs".into(),
            view: "/srv/view/src/specs".into(),
            from: Some("/w/wt/specs-topic".into()),
        }];
        let w = view().wrap(
            &Job {
                repo: "core",
                tree: &tree,
                target: &target,
                cwd: &tree,
                client: "/w/core",
                roots: &roots,
                count: None,
            },
            vec![format!(
                "{}1_TOPLEVEL=/w/specs",
                crate::git_state::ROOT_PREFIX
            )],
            vec!["true".into()],
        );
        let line = w.argv.join(" ");
        assert!(
            line.contains("--bind /w/wt/specs-topic /srv/view/src/specs"),
            "{line}"
        );
        assert!(!line.contains("--bind /w/specs "), "{line}");
        assert!(
            w.rewrite
                .contains(&("/srv/view/src/specs".into(), "/w/specs".into())),
            "{:?}",
            w.rewrite
        );
        assert!(
            w.env.contains(&format!(
                "{}1_TOPLEVEL=/srv/view/src/specs",
                crate::git_state::ROOT_PREFIX
            )),
            "{:?}",
            w.env
        );
    }

    /// A job at its real path whose roots are bound for it alone: the host
    /// as it is, each root's path bound from its replacement, an outer root
    /// before one in it whatever the order given, the working directory
    /// kept, and its compile cache clients compiling themselves.
    #[test]
    fn roots_bound_at_their_real_paths_go_outer_first() {
        let binds = [
            Bind {
                from: "/w/wt/inner".into(),
                at: "/w/cir/inner".into(),
            },
            Bind {
                from: "/w/wt/cir-topic".into(),
                at: "/w/cir".into(),
            },
        ];
        let (argv, env) = view().bind_roots(
            &binds,
            Path::new("/w/spec/crates"),
            vec!["A=1".into()],
            vec!["cargo".into(), "test".into()],
        );
        assert_eq!(
            argv,
            [
                "/usr/bin/bwrap",
                "--dev-bind",
                "/",
                "/",
                "--bind",
                "/w/wt/cir-topic",
                "/w/cir",
                "--bind",
                "/w/wt/inner",
                "/w/cir/inner",
                "--chdir",
                "/w/spec/crates",
                "--",
                "cargo",
                "test",
            ]
        );
        assert!(env.contains(&format!("{CLIENT_SIDE}=1")), "{env:?}");
        assert!(
            env.contains(&format!("{MAX_FRAME_ENV}={MAX_FRAME}")),
            "{env:?}"
        );
        assert!(env.contains(&"A=1".to_string()), "{env:?}");
    }
}

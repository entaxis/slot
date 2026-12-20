//! A job whose caller named its node runs on that node or nowhere, and a
//! job that stays on this machine for a reason says the reason before its
//! command starts.
//!
//! A caller names the node with a `SLOT_NODE` of its own: no `SLOT_PLACED`
//! of a route stands beside it. Each test takes one reason slot has for
//! keeping a job on this machine and runs the job twice. With a node named
//! the job is refused in one line, exit 2, and nothing runs, here or on the
//! node. Without one it runs here as before, and the line `slot: job N runs
//! on this machine: <reason>` comes before the command's own output. The
//! node is [`forced_ssh`] on this machine: it logs every call it gets.

use std::path::{Path, PathBuf};
use std::process::Output;

use super::{Daemon, SLOT, forced_ssh, git, remote_command, same_path_node, script};

/// The node the callers of these tests name.
const NODE: &str = "build-9";

/// A caller of `slot`: its daemon, its directory and what it adds to the
/// call.
struct Caller<'a> {
    d: &'a Daemon,
    ssh: &'a Path,
    cwd: &'a Path,
    /// slot's own options, in front of the command.
    opts: &'a [&'a str],
    env: &'a [(&'a str, &'a str)],
    /// Whether the caller's environment holds a build node (`SLOT_HOST`).
    /// Without one the call is the one a wrapper makes for a job it keeps
    /// away from its route.
    host: bool,
}

impl Caller<'_> {
    /// `slot OPTS… CMD…`, with [`NODE`] named when `named`.
    fn run(&self, cmd: &[&str], named: bool) -> Output {
        let argv = [self.opts, cmd].concat();
        let mut c = remote_command(self.d, self.ssh, self.cwd, &argv, self.env);
        if !self.host {
            for k in ["SLOT_HOST", "SLOT_SSH", "SLOT_REMOTE"] {
                c.env_remove(k);
            }
        }
        if named {
            c.env("SLOT_NODE", NODE);
        }
        c.output().unwrap()
    }

    /// The calls the node got: syncs and jobs alike.
    fn node_calls(&self) -> String {
        std::fs::read_to_string(self.ssh.with_file_name("ssh.log")).unwrap_or_default()
    }

    /// The records of the jobs this machine's daemon ran.
    fn jobs(&self) -> String {
        std::fs::read_to_string(self.d.dir.path().join("state/jobs.jsonl")).unwrap_or_default()
    }

    /// The record of the one job whose command holds `word`, once it ended.
    fn job(&self, word: &str) -> serde_json::Value {
        let found = || self.jobs().lines().any(|l| l.contains(word));
        assert!(
            super::super::wait_for(found),
            "{word}: not on this machine's daemon"
        );
        let jobs = self.jobs();
        let line = jobs.lines().find(|l| l.contains(word)).unwrap();
        serde_json::from_str(line).unwrap()
    }
}

/// A command that writes `word` to its stderr, where slot's own lines go.
fn says(word: &str) -> [String; 3] {
    ["sh".into(), "-c".into(), format!("echo {word} >&2")]
}

/// The one line of a job that is refused because it cannot go to the node
/// its caller named.
fn refusal(why: &str) -> String {
    format!(
        "slot: SLOT_NODE names {NODE}, and this job does not go to a node: {why}; the job did \
         not run. It goes to {NODE} once that no longer holds; without SLOT_NODE slot routes it \
         itself"
    )
}

/// What a client without a route says: its caller's wrapper kept the job
/// from the route, or nothing read one.
const NO_ROUTE: &str = "SLOT_HOST is not set, so no route to a node was read (`eval \"$(slot \
                        nodes route)\"` reads it)";

/// With a node named the job of `cmd` is refused with the one line `line`:
/// exit 2, and nothing ran, on this machine or on the node.
fn refused_with(c: &Caller, cmd: &[&str], word: &str, line: &str) {
    let calls = c.node_calls();
    let out = c.run(cmd, true);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{word}: {err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{word}: {err}");
    assert_eq!(err.lines().collect::<Vec<_>>(), [line], "{word}");
    assert!(!c.jobs().contains(word), "{word}: a daemon ran it");
    assert_eq!(c.node_calls(), calls, "{word}: the node got a call");
}

/// [`refused_with`] the line of a job that does not go to a node for `why`.
fn refused_cmd(c: &Caller, cmd: &[&str], word: &str, why: &str) {
    refused_with(c, cmd, word, &refusal(why));
}

/// The host configuration file `<root>/<name>` with one entry per `(node,
/// host)`, each reached by `ssh` and with the tests' `slot` as the one on
/// the node: the registry a client reads the route of a named node from, as
/// `slot nodes route` would export it. The stand-in node's `SLOT_HOST` is
/// `node`.
fn registry(root: &Path, name: &str, ssh: &Path, entries: &[(&str, &str)]) -> PathBuf {
    use std::fmt::Write as _;
    let file = root.join(name);
    let mut text = String::new();
    for (node, host) in entries {
        let _ = writeln!(
            text,
            "[remote.{node}]\nssh = \"{} {host}\"\nslot_path = \"{SLOT}\"",
            ssh.display()
        );
    }
    std::fs::write(&file, text).unwrap();
    file
}

/// [`refused_cmd`] for the command of [`says`].
fn refused(c: &Caller, word: &str, why: &str) {
    let cmd = says(word);
    refused_cmd(c, &cmd.each_ref().map(String::as_str), word, why);
}

/// The lines of `err` that say why a job runs on this machine.
fn said(err: &str) -> Vec<&str> {
    err.lines()
        .filter(|l| l.starts_with("slot: job ") && l.contains(" runs on this machine: "))
        .collect()
}

/// Whether `err` holds a line that `is_first` holds for ahead of the line
/// `word`, which the command prints.
fn comes_before(err: &str, is_first: impl Fn(&str) -> bool, word: &str) -> bool {
    let lines: Vec<&str> = err.lines().collect();
    let first = lines.iter().position(|&line| is_first(line));
    let ran = lines.iter().position(|&line| line == word);
    matches!((first, ran), (Some(first), Some(ran)) if first < ran)
}

/// Whether `err` says that the job runs on this machine for `reason`, in
/// the daemon's line, ahead of the line `word` of the command.
fn told_before(err: &str, reason: &str, word: &str) -> bool {
    let end = format!(" runs on this machine: {reason}");
    comes_before(
        err,
        |line| line.starts_with("slot: job ") && line.ends_with(&end),
        word,
    )
}

/// Without a node named the job of `cmd`, which writes `word` to its
/// stderr, runs on this machine's daemon with `reason` in its record, and
/// the reason is one line of its output before the command's own.
fn runs_here_cmd(c: &Caller, cmd: &[&str], word: &str, reason: &str) -> String {
    let out = c.run(cmd, false);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        told_before(&err, reason, word),
        "{word}: `runs on this machine: {reason}` comes before the command's output: {err}"
    );
    assert_eq!(said(&err).len(), 1, "{word}: said once: {err}");
    let job = c.job(word);
    assert_eq!(job["local_reason"], reason, "{word}: {job}");
    assert_eq!(job["node"], "local", "{word}: {job}");
    err
}

/// [`runs_here_cmd`] for the command of [`says`]; it ends with exit 0.
fn runs_here(c: &Caller, word: &str, reason: &str) -> String {
    let cmd = says(word);
    runs_here_cmd(c, &cmd.each_ref().map(String::as_str), word, reason)
}

/// Writes `text` to `file` in the client's configuration directory.
fn config(d: &Daemon, file: &str, text: &str) {
    let dir = d.dir.path().join("config/slot");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(file), text).unwrap();
}

/// A checkout `<root>/<name>` with one commit, and `origin` when given.
fn checkout(root: &Path, name: &str, origin: Option<&str>) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q"]);
    if let Some(url) = origin {
        git(&dir, &["remote", "add", "origin", url]);
    }
    std::fs::write(dir.join("note.txt"), "a note\n").unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-qm", "one"]);
    dir
}

/// The never-sync list: a tree under a listed prefix, and a tree that is
/// the home directory.
#[test]
fn a_tree_on_the_never_sync_list() {
    let d = Daemon::start();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let ssh = forced_ssh(&root, &d, "");
    let listed = checkout(&root, "listed", None);
    config(&d, "remote-deny", &format!("{}\n", listed.display()));
    let c = Caller {
        d: &d,
        ssh: &ssh,
        cwd: &listed,
        opts: &[],
        env: &[],
        host: true,
    };
    let reason = format!("never sync: {}", listed.display());
    refused(&c, "listed-named", &reason);
    let err = runs_here(&c, "listed-unnamed", &reason);
    assert!(
        err.contains(&format!(
            "slot: {reason}: the tree is not synced to node; running on this machine"
        )),
        "{err}"
    );

    let home = checkout(&root, "home", None);
    let env = [("HOME", home.to_str().unwrap())];
    let c = Caller {
        cwd: &home,
        env: &env,
        ..c
    };
    refused(&c, "home-named", "never sync: home directory");
    runs_here(&c, "home-unnamed", "never sync: home directory");
}

/// Under an allow list: a tree whose remote the list names and an
/// `origin:` line of a deny list denies, and a tree none of whose remotes
/// the list names.
#[test]
fn a_tree_whose_remotes_keep_it_here() {
    let d = Daemon::start();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let ssh = forced_ssh(&root, &d, "");
    let url = "https://git.example.org/team/app.git";
    let denied = checkout(&root, "denied", Some(url));
    config(&d, "remote-allow-origins", "*git.example.org[:/]*\n");
    config(
        &d,
        "remote-deny-origins",
        "origin:*git.example.org[:/]team/*\n",
    );
    let c = Caller {
        d: &d,
        ssh: &ssh,
        cwd: &denied,
        opts: &[],
        env: &[],
        host: true,
    };
    let reason = format!("never sync: origin {url} ({})", denied.display());
    refused(&c, "origin-named", &reason);
    runs_here(&c, "origin-unnamed", &reason);

    std::fs::remove_file(d.dir.path().join("config/slot/remote-deny-origins")).unwrap();
    config(&d, "remote-allow-origins", "*forge.example[:/]org/*\n");
    let reason = format!("never sync: no allowed remote ({})", denied.display());
    refused(&c, "allow-named", &reason);
    runs_here(&c, "allow-unnamed", &reason);
    // The call of a wrapper that kept the job from its route: no build node
    // in the environment, a directory in no repository.
    let folder = root.join("folder");
    std::fs::create_dir(&folder).unwrap();
    let c = Caller {
        cwd: &folder,
        host: false,
        ..c
    };
    let reason = format!("never sync: no allowed remote ({})", folder.display());
    refused(&c, "folder-named", &reason);
    runs_here(&c, "folder-unnamed", &reason);
}

/// A checkout whose lock file names a git dependency a deny list names.
#[test]
fn a_denied_git_dependency() {
    let d = Daemon::start();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let ssh = forced_ssh(&root, &d, "");
    let url = "https://git.example.org/team/dep.git";
    let app = root.join("app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("Cargo.toml"),
        format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep = {{ git = \"{url}\" }}\n\n[workspace]\n"
        ),
    )
    .unwrap();
    std::fs::write(
        app.join("Cargo.lock"),
        format!(
            "version = 3\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"dep\",\n]\n\n[[package]]\nname = \"dep\"\nversion = \"0.1.0\"\nsource = \"git+{url}#0123456789abcdef0123456789abcdef01234567\"\n"
        ),
    )
    .unwrap();
    git(&app, &["init", "-q"]);
    git(&app, &["add", "."]);
    git(&app, &["commit", "-qm", "app"]);
    config(
        &d,
        "remote-deny-origins",
        "origin:*git.example.org[:/]team/*\n",
    );
    let c = Caller {
        d: &d,
        ssh: &ssh,
        cwd: &app,
        opts: &[],
        env: &[],
        host: true,
    };
    let reason = format!("git dependency denied: git+{url}");
    refused(&c, "dependency-named", &reason);
    runs_here(&c, "dependency-unnamed", &reason);
}

/// A `cargo install --git` of a repository a deny list names. The `cargo`
/// is a stand-in that writes its word and installs nothing.
#[test]
fn a_denied_install_source() {
    let d = Daemon::start();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let ssh = forced_ssh(&root, &d, "");
    let tree = checkout(&root, "tree", None);
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let cargo = bin.join("cargo");
    script(&cargo, "echo \"installs-$SAY\" >&2");
    config(
        &d,
        "remote-deny-origins",
        "origin:*git.example.org[:/]team/*\n",
    );
    let url = "https://git.example.org/team/tool.git";
    let cmd = [cargo.to_str().unwrap(), "install", "--git", url, "tool"];
    let reason = format!("git dependency denied: git+{url}");
    for (named, env) in [(true, [("SAY", "named")]), (false, [("SAY", "unnamed")])] {
        let c = Caller {
            d: &d,
            ssh: &ssh,
            cwd: &tree,
            opts: &[],
            env: &env,
            host: true,
        };
        if named {
            let calls = c.node_calls();
            let out = c.run(&cmd, true);
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(2), "{err}");
            assert_eq!(err.lines().collect::<Vec<_>>(), [refusal(&reason).as_str()]);
            assert_eq!(c.jobs(), "", "a daemon ran it");
            assert_eq!(c.node_calls(), calls, "the node got a call");
        } else {
            let out = c.run(&cmd, false);
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                told_before(&err, &reason, "installs-unnamed"),
                "the reason comes before the command's output: {err}"
            );
            assert_eq!(c.job("install")["local_reason"], reason.as_str());
        }
    }
}

/// A root of the job that a list refuses, and a root `.slot.toml` names
/// that does not exist.
#[test]
fn a_root_that_is_refused_or_missing() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (d, ssh) = same_path_node(&root);
    let tree = checkout(&root, "tree", None);
    let specs = checkout(&root, "specs", None);
    config(&d, "remote-deny", &format!("{}\n", specs.display()));
    let same_path = [("SLOT_REMOTE_SAME_PATH", "1")];
    let c = Caller {
        d: &d,
        ssh: &ssh,
        cwd: &tree,
        opts: &["--root", "../specs"],
        env: &same_path,
        host: true,
    };
    let reason = format!("never sync: {} (root {})", specs.display(), specs.display());
    refused(&c, "root-named", &reason);
    runs_here(&c, "root-unnamed", &reason);

    // Without a build node a root that is missing is the job's reason; with
    // one the job ends (exit 3), named or not.
    std::fs::write(tree.join(".slot.toml"), "roots = [\"../absent\"]\n").unwrap();
    let c = Caller {
        opts: &[],
        host: false,
        ..c
    };
    let reason = format!(
        "root {} does not exist (.slot.toml `roots`)",
        root.join("absent").display()
    );
    refused(&c, "missing-named", &reason);
    runs_here(&c, "missing-unnamed", &reason);
}

/// A command `.slot.toml` lists as local.
#[test]
fn a_command_the_checkout_lists_as_local() {
    let d = Daemon::start();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let ssh = forced_ssh(&root, &d, "");
    let tree = checkout(&root, "tree", None);
    std::fs::write(tree.join(".slot.toml"), "local = [\"sh -c\"]\n").unwrap();
    let c = Caller {
        d: &d,
        ssh: &ssh,
        cwd: &tree,
        opts: &[],
        env: &[],
        host: true,
    };
    refused(
        &c,
        "listed-local-named",
        "local requested (.slot.toml lists `sh -c` as local)",
    );
    let err = runs_here(&c, "listed-local-unnamed", "local requested");
    assert!(
        err.contains("slot: .slot.toml lists `sh -c` as local: running on this machine"),
        "{err}"
    );
}

/// A job that needs a device goes to this machine's daemon, which places
/// it: with a node named it is refused; without one it runs where the
/// device is, here, with no reason of its own.
#[test]
fn a_job_that_needs_a_device() {
    let d = Daemon::start_with(&["--devices".as_ref(), "gpu=1".as_ref()]);
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let ssh = forced_ssh(&root, &d, "");
    let tree = checkout(&root, "tree", None);
    let c = Caller {
        d: &d,
        ssh: &ssh,
        cwd: &tree,
        opts: &["--needs", "gpu"],
        env: &[],
        host: true,
    };
    refused(
        &c,
        "device-named",
        "needs gpu: this machine's daemon places a job that needs a device, where the device is",
    );
    let cmd = says("device-unnamed");
    let out = c.run(&cmd.each_ref().map(String::as_str), false);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.lines().any(|l| l == "device-unnamed"), "{err}");
    assert_eq!(
        said(&err),
        Vec::<&str>::new(),
        "no reason, none said: {err}"
    );
    let job = c.job("device-unnamed");
    assert_eq!(job["local_reason"], "", "{job}");
    assert_eq!(c.node_calls(), "", "it went to the node");
}

/// `--here` is the caller's own word for this machine: the job runs here,
/// named node or not, and with one the line names both.
#[test]
fn here_keeps_the_job_on_this_machine_also_with_a_node_named() {
    let d = Daemon::start();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let ssh = forced_ssh(&root, &d, "");
    let tree = checkout(&root, "tree", None);
    let reason = "here: needs this host";
    let c = Caller {
        d: &d,
        ssh: &ssh,
        cwd: &tree,
        opts: &["--here"],
        env: &[],
        host: true,
    };
    let err = runs_here(&c, "here-unnamed", reason);
    assert!(!err.contains("SLOT_NODE"), "{err}");

    // With the flag, and as a wrapper passes it on: the reason in the
    // environment, the flag and the build node taken out.
    let wrapped = [("SLOT_LOCAL_REASON", reason)];
    let as_wrapper = Caller {
        opts: &[],
        env: &wrapped,
        host: false,
        ..c
    };
    for (c, word) in [(&c, "here-named"), (&as_wrapper, "here-wrapped-named")] {
        let cmd = says(word);
        let out = c.run(&cmd.each_ref().map(String::as_str), true);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{word}: {err}");
        let conflict =
            format!("slot: --here keeps this job on this machine: SLOT_NODE={NODE} is not used");
        assert!(
            comes_before(&err, |line| line == conflict, word),
            "{word}: {err}"
        );
        assert_eq!(
            said(&err).len(),
            1,
            "{word}: the reason is said once: {err}"
        );
        assert_eq!(c.job(word)["local_reason"], reason, "{word}");
        assert_eq!(c.node_calls(), "", "{word}: the node got a call");
    }
}

/// A wrapper's own reason (`SLOT_LOCAL_REASON`, with no build node in the
/// environment it passes on), and a call with no build node and no reason.
#[test]
fn a_call_without_a_route() {
    let d = Daemon::start();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let ssh = forced_ssh(&root, &d, "");
    let tree = checkout(&root, "tree", None);
    let wrapped = [("SLOT_LOCAL_REASON", "cache rule")];
    let c = Caller {
        d: &d,
        ssh: &ssh,
        cwd: &tree,
        opts: &[],
        env: &wrapped,
        host: false,
    };
    refused(&c, "wrapped-named", "cache rule");
    runs_here(&c, "wrapped-unnamed", "cache rule");

    let c = Caller { env: &[], ..c };
    refused(&c, "bare-named", NO_ROUTE);
    let cmd = says("bare-unnamed");
    let out = c.run(&cmd.each_ref().map(String::as_str), false);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(err.lines().collect::<Vec<_>>(), ["bare-unnamed"], "{err}");
    assert_eq!(c.job("bare-unnamed")["local_reason"], "");
}

/// A node that takes no job: its start fails. Without a node named the job
/// does not run, or runs here with `SLOT_REMOTE_FALLBACK=local` and says
/// why; with one it runs nowhere, whatever that variable says.
#[test]
fn a_node_that_does_not_start_the_job() {
    let d = Daemon::start();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let tree = checkout(&root, "tree", None);
    let ssh = root.join("ssh");
    script(
        &ssh,
        &format!(
            "shift\necho \"$*\" >> {}\nexit 126",
            root.join("ssh.log").display()
        ),
    );
    // The registry's entry of the named node has the host of the call.
    let file = registry(&root, "cluster.toml", &ssh, &[(NODE, "node")]);
    let cluster = ("SLOT_CLUSTER_FILE", file.to_str().unwrap());
    let fallback = [("SLOT_REMOTE_FALLBACK", "local")];
    let named = [cluster];
    let named_fallback = [cluster, fallback[0]];
    for (env, word) in [
        (&named[..], "down-named"),
        (&named_fallback[..], "down-fallback-named"),
    ] {
        let c = Caller {
            d: &d,
            ssh: &ssh,
            cwd: &tree,
            opts: &[],
            env,
            host: true,
        };
        let cmd = says(word);
        let out = c.run(&cmd.each_ref().map(String::as_str), true);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{word}: {err}");
        // rsync says what failed in lines of its own; slot says one.
        let lines: Vec<&str> = err.lines().filter(|l| l.starts_with("slot: ")).collect();
        assert_eq!(lines.len(), 1, "{word}: {err}");
        assert!(
            lines[0].starts_with("slot: remote build on node did not start ("),
            "{word}: {err}"
        );
        assert!(
            lines[0].ends_with(&format!(
                "); the job did not run: SLOT_NODE names {NODE}, so it runs nowhere else \
                 (SLOT_REMOTE_FALLBACK=local does not apply). It runs on {NODE} once the cause \
                 in brackets is mended; without SLOT_NODE slot routes it itself"
            )),
            "{word}: {err}"
        );
        assert!(!c.jobs().contains(word), "{word}: a daemon ran it");
    }
    let c = Caller {
        d: &d,
        ssh: &ssh,
        cwd: &tree,
        opts: &[],
        env: &fallback,
        host: true,
    };
    let cmd = says("down-fallback-unnamed");
    let out = c.run(&cmd.each_ref().map(String::as_str), false);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    let job = c.job("down-fallback-unnamed");
    let reason = job["local_reason"].as_str().unwrap().to_string();
    assert!(reason.starts_with("sync failed: "), "{job}");
    assert!(
        told_before(&err, &reason, "down-fallback-unnamed"),
        "the reason comes before the command's output: {err}"
    );
}

/// The one line of a job whose caller named [`NODE`] beside a `SLOT_HOST`,
/// `node`, that is not known to be that node's, for `why`, with the way on
/// `way`.
fn host_refusal(why: &str, way: &str) -> String {
    format!(
        "slot: SLOT_NODE names {NODE}, and SLOT_HOST names node: {why}; the job did not run. \
         {way}; without SLOT_NODE the job goes to node"
    )
}

/// The way on of a job whose node has an entry: the command that reads the
/// route of that node.
fn read_the_route() -> String {
    format!("`eval \"$(SLOT_NODE={NODE} slot nodes route)\"` reads the route of {NODE}")
}

/// The way on of a job whose node has no entry in the registry.
fn add_the_entry() -> String {
    format!(
        "Add a [remote.{NODE}] entry with its ssh line to that file (`slot nodes add`), or name \
         a node the file has"
    )
}

/// The way on of a job whose client reads no registry.
fn name_the_file() -> String {
    format!(
        "Set SLOT_CLUSTER_FILE to the host configuration file that has [remote.{NODE}], or unset \
         it"
    )
}

/// A caller's shell with `slot` on its `PATH`: `sh -c <text>` in `cwd`, with
/// the settings of the tests' clients, the registry `cluster`, and no route
/// and no node of its own.
fn shell(d: &Daemon, root: &Path, cwd: &Path, cluster: &Path, text: &str) -> Output {
    let bin = root.join("bin");
    if !bin.exists() {
        std::fs::create_dir(&bin).unwrap();
        std::os::unix::fs::symlink(SLOT, bin.join("slot")).unwrap();
    }
    let mut dirs = vec![bin];
    dirs.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let mut c = std::process::Command::new("sh");
    c.args(["-c", text])
        .current_dir(cwd)
        .env("PATH", std::env::join_paths(dirs).unwrap())
        .env("SLOT_REMOTE_SAME_PATH_ROOT", super::temp_root())
        .env("XDG_CONFIG_HOME", d.dir.path().join("config"))
        .env("SLOT_CLUSTER_FILE", cluster)
        .env("SLOT_UPLOAD_SLOTS", "0")
        .env("SLOT_UPLOAD_BWLIMIT", "0")
        .env("SLOT_SYNC_STALL", "2s")
        .env("SLOT_SYNC_LIMIT", "30s")
        .env("SLOT_WSROOT", d.dir.path().join("state/ws"))
        .env("SLOT_SOCKET", d.socket())
        // No daemon's web view answers for the version of a node.
        .env("SLOT_HTTP", "127.0.0.1:1")
        .stdin(std::process::Stdio::null());
    for k in [
        "SLOT_REMOTE_SAME_PATH",
        "SLOT_NODE_WAIT",
        "SLOT_SPILLED",
        "SLOT_PHASES_FILE",
        "CARGO_TARGET_DIR",
        "SLOT_SHIM_PID",
        "SLOT_RETURN_SYNC",
        "SLOT_LOCAL_REASON",
        "SLOT_JOB",
        "SLOT_NODE",
        "SLOT_PLACED",
        "SLOT_PLACED_WHY",
        "SLOT_HOST",
        "SLOT_SSH",
        "SLOT_REMOTE",
        "SLOT_NODE_END",
        // What a sync sends is the route's or the test's shell's, not the
        // one of the caller of the tests.
        "SLOT_SYNC_IGNORED",
    ] {
        c.env_remove(k);
    }
    c.output().unwrap()
}

/// The command the line of a refused job names does what the line says. A
/// shell exported the route slot chose for its repository (`eval "$(slot
/// nodes route)"`: node `build-8`, on another machine) and then names
/// [`NODE`]: the job is refused. The command between the line's backticks,
/// run in that same shell, reads the route of [`NODE`], and the next job
/// with that name runs on its node. The other machine gets no call.
#[test]
fn the_command_of_the_refusal_line_reads_the_route_of_the_named_node() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    // A node of the registry: the job of a route keeps its path there.
    let (d, ssh) = same_path_node(&root);
    let tree = checkout(&root, "tree", None);
    let other = root.join("other-ssh");
    let other_log = root.join("other-ssh.log");
    script(
        &other,
        &format!("echo \"$*\" >> {}\nexit 255", other_log.display()),
    );
    let cluster = root.join("cluster.toml");
    std::fs::write(
        &cluster,
        format!(
            "default_node = \"build-8\"\n\
             [remote.build-8]\nssh = \"{} elsewhere\"\nslot_path = \"{SLOT}\"\n\
             [remote.{NODE}]\nssh = \"{} node\"\nslot_path = \"{SLOT}\"\n",
            other.display(),
            ssh.display()
        ),
    )
    .unwrap();
    let routed = "eval \"$(slot nodes route)\"";
    let job = |word: &str| format!("SLOT_NODE={NODE} exec slot sh -c 'echo {word} >&2'");

    let out = shell(
        &d,
        &root,
        &tree,
        &cluster,
        &format!("{routed}\n{}", job("named-first")),
    );
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(2), "{err}");
    let lines: Vec<&str> = err.lines().collect();
    assert_eq!(lines.len(), 1, "{err}");
    assert!(
        lines[0].starts_with(&format!(
            "slot: SLOT_NODE names {NODE}, and SLOT_HOST names elsewhere: the host of {NODE} is \
             node ("
        )),
        "{err}"
    );
    let mut parts = lines[0].split('`');
    let command = parts.nth(1).expect("the line names a command");
    assert!(command.starts_with("eval "), "{err}");

    let out = shell(
        &d,
        &root,
        &tree,
        &cluster,
        &format!("{routed}\n{command}\n{}", job("named-second")),
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "after `{command}` the job runs: {err}"
    );
    assert!(err.contains("slot: synced to node"), "{err}");
    assert!(err.lines().any(|l| l == "named-second"), "{err}");
    assert!(!err.contains("SLOT_NODE"), "{err}");
    assert!(
        !std::fs::read_to_string(root.join("ssh.log"))
            .unwrap_or_default()
            .is_empty(),
        "the node got no call"
    );
    assert_eq!(
        std::fs::read_to_string(&other_log).unwrap_or_default(),
        "",
        "the other machine got a call"
    );
}

/// A job of a shell that took the route (`eval "$(slot nodes route)"`, the
/// line of a wrapper in front of `slot`) reaches the node as a job this
/// machine's daemon hands to it does: in same-path mode. It runs in its
/// tree's own directory there and gets no target directory of the node's
/// cache, so a build lands in the tree's `target`, where a script that runs
/// `target/debug/<binary>` after it finds the binary. Up to 0.65.2 the
/// route named the node's host, ssh command and `slot` and not the mode: the
/// job was mirrored under the node's workspace root and got
/// `CARGO_TARGET_DIR` in the node's cache. Its `pwd` printed the tree's own
/// path all the same, since the node writes the client's path for the
/// mirror's in a job's output; the test prints the directory with `:` for
/// `/`, which that step leaves alone.
#[test]
fn a_job_of_a_shell_that_took_the_route_runs_at_its_trees_own_path() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (d, ssh) = same_path_node(&root);
    let tree = checkout(&root, "tree", None);
    let cluster = root.join("cluster.toml");
    std::fs::write(
        &cluster,
        format!(
            "default_node = \"{NODE}\"\n\
             [remote.{NODE}]\nssh = \"{} node\"\nslot_path = \"{SLOT}\"\n",
            ssh.display()
        ),
    )
    .unwrap();
    let out = shell(
        &d,
        &root,
        &tree,
        &cluster,
        "eval \"$(slot nodes route)\"\n\
         exec slot sh -c 'pwd -P | tr / :; echo \"target=${CARGO_TARGET_DIR-none}\"'",
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("slot: synced to node"), "{err}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!(
            "{}\ntarget=none\n",
            tree.to_string_lossy().replace('/', ":")
        ),
        "the job's directory and its target directory on the node: {err}"
    );
}

/// A job of a shell that took the route sends what a job the daemon hands
/// to the node sends. The host's `spill_sync_ignored` decides for both: on
/// (the default), a file git ignores reaches the node unless the caller's
/// own `SLOT_SYNC_IGNORED=0` keeps it here; off, only a caller's own
/// `SLOT_SYNC_IGNORED=1` sends it. Up to 0.65.2 the route named no sync
/// mode, and such a job read on the node what an earlier job's sync had
/// left of an ignored file (a generated input), or found none.
///
/// The stand-in node is this machine, where a tree at its own path is the
/// tree itself. Each tree here lies outside the client's same-path root, so
/// it goes to a mirror under the node's workspace root, which holds only
/// what the sync sent.
#[test]
fn a_job_of_a_shell_that_took_the_route_sends_what_a_handed_job_sends() {
    let d = Daemon::start();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let ssh = forced_ssh(&root, &d, "");
    let registry = |name: &str, key: &str| {
        let file = root.join(name);
        std::fs::write(
            &file,
            format!(
                "{key}default_node = \"{NODE}\"\n\
                 [remote.{NODE}]\nssh = \"{} node\"\nslot_path = \"{SLOT}\"\n",
                ssh.display()
            ),
        )
        .unwrap();
        file
    };
    let on = registry("on.toml", "");
    let off = registry("off.toml", "spill_sync_ignored = false\n");
    let outside = format!(
        "SLOT_REMOTE_SAME_PATH_ROOT={}; export SLOT_REMOTE_SAME_PATH_ROOT\n",
        root.join("elsewhere").display()
    );
    // What a job of a new tree with a file git ignores reads of that file
    // on the node, in a shell that ran `before` and then took the route.
    let read = |name: &str, cluster: &Path, before: &str| {
        let tree = checkout(&root, name, None);
        std::fs::write(tree.join(".gitignore"), "generated.txt\n").unwrap();
        git(&tree, &["add", ".gitignore"]);
        git(&tree, &["commit", "-qm", "ignore"]);
        std::fs::write(tree.join("generated.txt"), "from here\n").unwrap();
        let out = shell(
            &d,
            &root,
            &tree,
            cluster,
            &format!(
                "{outside}{before}eval \"$(slot nodes route)\"\n\
                 exec slot sh -c 'cat generated.txt 2>/dev/null || echo \"not sent\"'"
            ),
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{name}: {err}");
        assert!(err.contains("slot: synced to node"), "{name}: {err}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert_eq!(
        read("default", &on, ""),
        "from here\n",
        "the host's default: a route job sends what git ignores, as a handed job does"
    );
    assert_eq!(
        read(
            "zero",
            &on,
            "SLOT_SYNC_IGNORED=0; export SLOT_SYNC_IGNORED\n"
        ),
        "not sent\n",
        "the caller's own 0 stays"
    );
    assert_eq!(
        read("off", &off, ""),
        "not sent\n",
        "spill_sync_ignored = false: the route exports no sync mode"
    );
    assert_eq!(
        read(
            "asked",
            &off,
            "SLOT_SYNC_IGNORED=1; export SLOT_SYNC_IGNORED\n"
        ),
        "from here\n",
        "the caller's own 1 stays"
    );
}

/// A node named beside a `SLOT_HOST` that is another machine's. The
/// caller's environment held a route already (`SLOT_HOST`, `SLOT_SSH` and
/// `SLOT_REMOTE` of an earlier `eval`, which a wrapper passes on as they
/// are) when its command added `SLOT_NODE`: the job would run on the
/// machine of `SLOT_HOST` under the name of the other node. It runs
/// nowhere, with one line that names both: when the registry's entry of the
/// node names another host, when the registry has no entry of that name or
/// is not there, when it cannot be read, and when the client reads none.
/// Without the name the same call goes to the build server of `SLOT_HOST`.
#[test]
fn a_named_node_that_is_not_the_exported_host() {
    let d = Daemon::start();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let ssh = forced_ssh(&root, &d, "");
    let tree = checkout(&root, "tree", None);
    let elsewhere = registry(
        &root,
        "elsewhere.toml",
        &ssh,
        &[(NODE, "build-9.example"), ("build-8", "node")],
    );
    let unnamed = registry(&root, "unnamed.toml", &ssh, &[("build-8", "node")]);
    let absent = root.join("absent.toml");
    // An entry the registry refuses: its ssh line is empty.
    let refused_entry = root.join("refused-entry.toml");
    std::fs::write(&refused_entry, format!("[remote.{NODE}]\nssh = \"\"\n")).unwrap();
    let no_entry = |file: &Path| {
        format!(
            "no [remote.{NODE}] entry says that this is its host ({})",
            file.display()
        )
    };
    // Each reason with its way on: the command that reads the node's route
    // where the registry has the node, and what to add or mend where it has
    // not, since that command fails there.
    let cases = [
        (
            "host-elsewhere",
            Some(&elsewhere),
            format!(
                "the host of {NODE} is build-9.example ({})",
                elsewhere.display()
            ),
            read_the_route(),
        ),
        (
            "host-unnamed",
            Some(&unnamed),
            no_entry(&unnamed),
            add_the_entry(),
        ),
        (
            "host-absent",
            Some(&absent),
            no_entry(&absent),
            add_the_entry(),
        ),
        (
            "host-unread",
            Some(&refused_entry),
            format!(
                "the host of {NODE} cannot be read ({}: [remote.{NODE}] ssh: empty command)",
                refused_entry.display()
            ),
            "Mend that file".to_string(),
        ),
        (
            "host-off",
            None,
            "no host configuration file says that this is its host (SLOT_CLUSTER_FILE=off)"
                .to_string(),
            name_the_file(),
        ),
    ];
    for (word, cluster, why, way) in &cases {
        let env: Vec<(&str, &str)> = cluster
            .iter()
            .map(|f| ("SLOT_CLUSTER_FILE", f.to_str().unwrap()))
            .collect();
        let c = Caller {
            d: &d,
            ssh: &ssh,
            cwd: &tree,
            opts: &[],
            env: &env,
            host: true,
        };
        let cmd = says(word);
        refused_with(
            &c,
            &cmd.each_ref().map(String::as_str),
            word,
            &host_refusal(why, way),
        );
    }

    // A file that is no TOML keeps every tree here, as before (its lists
    // cannot be read): the named job does not go to a node, and ends with
    // that line.
    let broken = root.join("broken.toml");
    std::fs::write(&broken, "[remote.build-9\n").unwrap();
    let env = [("SLOT_CLUSTER_FILE", broken.to_str().unwrap())];
    let c = Caller {
        d: &d,
        ssh: &ssh,
        cwd: &tree,
        opts: &[],
        env: &env,
        host: true,
    };
    let word = "host-broken";
    let cmd = says(word);
    let out = c.run(&cmd.each_ref().map(String::as_str), true);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    let lines: Vec<&str> = err.lines().collect();
    assert_eq!(lines.len(), 1, "{err}");
    assert!(
        lines[0].starts_with(&format!(
            "slot: SLOT_NODE names {NODE}, and this job does not go to a node: never sync: list \
             unreadable ({}: ",
            broken.display()
        )),
        "{err}"
    );
    assert!(!c.jobs().contains(word), "a daemon ran it");
    assert_eq!(c.node_calls(), "", "the node got a call");

    let env = [("SLOT_CLUSTER_FILE", elsewhere.to_str().unwrap())];
    let c = Caller { env: &env, ..c };
    let word = "route-kept";
    let cmd = says(word);
    let out = c.run(&cmd.each_ref().map(String::as_str), false);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("slot: synced to node"), "{err}");
    assert!(err.lines().any(|l| l == word), "{err}");
    assert!(!err.contains("SLOT_NODE"), "{err}");
}

/// Two nodes behind one host name and different ports: the last word of
/// their ssh lines is the same. A shell that holds the route to the first
/// (`SLOT_HOST`, `SLOT_SSH` and `SLOT_REMOTE` of an earlier `eval`) and
/// names the second would run the job on the first under the name of the
/// second. Everything the route exports for the machine is held against the
/// entry of the named node: the job runs nowhere, and its line names the
/// value that differs, the ssh command here and the path of `slot` on the
/// node in the second case. With the route of the named node the job runs,
/// through that node's port.
#[test]
fn a_named_node_behind_the_same_host_name_and_another_port() {
    let d = Daemon::start();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    // The stand-in ssh takes `-p PORT HOST WORDS…`.
    let ssh = forced_ssh(&root, &d, "shift 2");
    let tree = checkout(&root, "tree", None);
    let file = root.join("cluster.toml");
    std::fs::write(
        &file,
        format!(
            "[remote.build-8]\nssh = \"{ssh} -p 2208 node\"\nslot_path = \"{SLOT}\"\n\
             [remote.{NODE}]\nssh = \"{ssh} -p 2209 node\"\nslot_path = \"{SLOT}\"\n",
            ssh = ssh.display()
        ),
    )
    .unwrap();
    let first = format!("{} -p 2208", ssh.display());
    let second = format!("{} -p 2209", ssh.display());
    let log = || std::fs::read_to_string(root.join("ssh.log")).unwrap_or_default();
    let jobs =
        || std::fs::read_to_string(d.dir.path().join("state/jobs.jsonl")).unwrap_or_default();
    let run = |route: &[(&str, &str)], word: &str| {
        let cmd = says(word);
        let cluster = [("SLOT_CLUSTER_FILE", file.to_str().unwrap())];
        let mut c = remote_command(
            &d,
            &ssh,
            &tree,
            &cmd.each_ref().map(String::as_str),
            &cluster,
        );
        c.envs(route.iter().copied()).env("SLOT_NODE", NODE);
        c.output().unwrap()
    };
    let way = read_the_route();
    let cases = [
        (
            "port-of-the-other",
            vec![("SLOT_SSH", first.as_str())],
            format!(
                "SLOT_SSH is \"{first}\", and the ssh command of {NODE} is \"{second}\" ({})",
                file.display()
            ),
        ),
        (
            "slot-of-another",
            vec![
                ("SLOT_SSH", second.as_str()),
                ("SLOT_REMOTE", "/opt/other/bin/slot"),
            ],
            format!(
                "SLOT_REMOTE is /opt/other/bin/slot, and slot on {NODE} is {SLOT} ({})",
                file.display()
            ),
        ),
    ];
    for (word, route, why) in &cases {
        let word: &str = word;
        let out = run(route.as_slice(), word);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{word}: {err}");
        assert_eq!(
            err.lines().collect::<Vec<_>>(),
            [host_refusal(why, &way)],
            "{word}"
        );
        assert!(!jobs().contains(word), "{word}: a daemon ran it");
        assert_eq!(log(), "", "{word}: a node got a call");
    }

    let word = "port-of-its-own";
    let out = run(&[("SLOT_SSH", second.as_str())], word);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("slot: synced to node"), "{err}");
    assert!(err.lines().any(|l| l == word), "{err}");
    assert!(!err.contains("SLOT_NODE"), "{err}");
    let calls = log();
    assert!(!calls.is_empty(), "the node got no call");
    assert!(
        calls.lines().all(|l| l.starts_with("2209 node ")),
        "every call went through the port of {NODE}: {calls}"
    );
}

/// The job of [`says`] `word` went to the node and ran there: exit 0, the
/// sync and the command's line in its output, no line about this machine or
/// about `SLOT_NODE`, and the node got calls.
fn ran_on_the_node(c: &Caller, word: &str, named: bool) {
    let calls = c.node_calls();
    let cmd = says(word);
    let out = c.run(&cmd.each_ref().map(String::as_str), named);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{word}: {err}");
    assert!(err.contains("slot: synced to node"), "{word}: {err}");
    assert!(err.lines().any(|l| l == word), "{word}: {err}");
    assert_eq!(said(&err), [""; 0], "{word}: {err}");
    assert!(!err.contains("SLOT_NODE"), "{word}: {err}");
    assert_eq!(c.job(word)["local_reason"], "", "{word}");
    assert_ne!(c.node_calls(), calls, "{word}: the node got no call");
}

/// A named job that goes to its node runs there: the registry's entry of
/// the node has the host of the call, as after `eval "$(slot nodes
/// route)"` with a `SLOT_NODE` of the caller's own.
#[test]
fn a_named_job_that_reaches_its_node_runs_there() {
    let d = Daemon::start();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let ssh = forced_ssh(&root, &d, "");
    let tree = checkout(&root, "tree", None);
    let file = registry(&root, "cluster.toml", &ssh, &[(NODE, "node")]);
    let env = [("SLOT_CLUSTER_FILE", file.to_str().unwrap())];
    let c = Caller {
        d: &d,
        ssh: &ssh,
        cwd: &tree,
        opts: &[],
        env: &env,
        host: true,
    };
    ran_on_the_node(&c, "named-sent", true);
}

/// A node `slot nodes route` chose by itself is not named: the wrapper's
/// `eval` exports `SLOT_NODE` and `SLOT_PLACED` with the same name beside
/// the route. Such a job keeps slot's routing. With a reason to stay (a
/// tree on the never-sync list, a command `.slot.toml` lists as local) it
/// runs on this machine and says why; without one it goes to the node. No
/// registry is read for it.
#[test]
fn a_node_the_route_placed_is_not_named() {
    let d = Daemon::start();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let ssh = forced_ssh(&root, &d, "");
    let placed = [("SLOT_NODE", NODE), ("SLOT_PLACED", NODE)];
    let listed = checkout(&root, "listed", None);
    config(&d, "remote-deny", &format!("{}\n", listed.display()));
    let c = Caller {
        d: &d,
        ssh: &ssh,
        cwd: &listed,
        opts: &[],
        env: &placed,
        host: true,
    };
    let reason = format!("never sync: {}", listed.display());
    let err = runs_here(&c, "placed-listed", &reason);
    assert!(!err.contains("SLOT_NODE"), "{err}");
    assert_eq!(c.node_calls(), "", "the node got a call");

    let local = checkout(&root, "local", None);
    std::fs::write(local.join(".slot.toml"), "local = [\"sh -c\"]\n").unwrap();
    let c = Caller { cwd: &local, ..c };
    let err = runs_here(&c, "placed-local", "local requested");
    assert!(!err.contains("SLOT_NODE"), "{err}");
    assert_eq!(c.node_calls(), "", "the node got a call");

    let tree = checkout(&root, "tree", None);
    let c = Caller { cwd: &tree, ..c };
    ran_on_the_node(&c, "placed-sent", false);
}

/// The client a daemon starts for a job it hands to a node (`SLOT_SPILLED`
/// with `SLOT_PHASES_FILE`) and the one of a warm-up (`slot run --warm`)
/// carry the environment of the job's caller, a `SLOT_NODE` of its own
/// included. The rule does not reach them: the node is the daemon's
/// choice. The same call from a caller is refused (no registry names the
/// host); the handed client and the warm-up go to the node, and a handed
/// client whose tree may not leave ends as a start that failed (exit 3),
/// which its daemon queues here again.
#[test]
fn a_client_the_daemon_started_is_not_held_to_its_callers_node() {
    let d = Daemon::start();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let ssh = forced_ssh(&root, &d, "");
    let tree = checkout(&root, "tree", None);
    let c = Caller {
        d: &d,
        ssh: &ssh,
        cwd: &tree,
        opts: &[],
        env: &[],
        host: true,
    };
    let cmd = says("callers-own");
    refused_with(
        &c,
        &cmd.each_ref().map(String::as_str),
        "callers-own",
        &host_refusal(
            "no host configuration file says that this is its host (SLOT_CLUSTER_FILE=off)",
            &name_the_file(),
        ),
    );

    let phases = root.join("phases");
    let handed = [
        ("SLOT_SPILLED", "1"),
        ("SLOT_PHASES_FILE", phases.to_str().unwrap()),
    ];
    let c = Caller { env: &handed, ..c };
    ran_on_the_node(&c, "handed-sent", true);

    let listed = checkout(&root, "listed", None);
    config(&d, "remote-deny", &format!("{}\n", listed.display()));
    let kept = Caller { cwd: &listed, ..c };
    let calls = kept.node_calls();
    let cmd = says("handed-listed");
    let out = kept.run(&cmd.each_ref().map(String::as_str), true);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert_eq!(
        err.lines().collect::<Vec<_>>(),
        [format!(
            "slot: never sync: {}: the tree is not synced to node",
            listed.display()
        )],
        "{err}"
    );
    assert!(!kept.jobs().contains("handed-listed"), "a daemon ran it");
    assert_eq!(kept.node_calls(), calls, "the node got a call");

    // A warm-up: the node's daemon runs it without the client.
    let warm = Caller {
        opts: &["run", "--warm", "--"],
        env: &[],
        ..c
    };
    let cmd = says("warm-sent");
    let out = warm.run(&cmd.each_ref().map(String::as_str), true);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(!err.contains("SLOT_NODE"), "{err}");
    assert_eq!(warm.job("warm-sent")["local_reason"], "", "{err}");
}

/// A daemon whose cluster file names a node that takes jobs and never
/// answers.
fn daemon_with_a_node(root: &Path) -> Daemon {
    let ssh = root.join("node-ssh");
    script(&ssh, "exit 255");
    let cluster = root.join("cluster.toml");
    std::fs::write(
        &cluster,
        format!("[remote.node-a]\nssh = \"{} node-a\"\n", ssh.display()),
    )
    .unwrap();
    Daemon::start_env(&[], &[("SLOT_CLUSTER_FILE", cluster.as_os_str())])
}

/// The reasons of a daemon that hands jobs to a node, for a job it keeps:
/// its caller asked for this machine (`SLOT_NO_REMOTE`), its directory is
/// under the caller's `~/.cache`, or it got slots here before a node took
/// it. Such a call has no build node in its environment, so with a node
/// named it has no route.
#[test]
fn a_job_the_daemon_keeps_from_its_nodes() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let d = daemon_with_a_node(&root);
    let ssh = forced_ssh(&root, &d, "");
    let tree = checkout(&root, "tree", None);
    // The caller's home, so the cache rule holds for `scratch` alone,
    // wherever the tests' own directory lies.
    let home = root.join("home");
    let scratch = home.join(".cache/scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let at_home = [("HOME", home.to_str().unwrap())];
    let no_remote = [at_home[0], ("SLOT_NO_REMOTE", "1")];
    for (cwd, env, word, reason) in [
        (&tree, &no_remote[..], "asked", "local requested"),
        (&scratch, &at_home[..], "scratch", "cache rule"),
        (&tree, &at_home[..], "first", "slots free here first"),
    ] {
        let c = Caller {
            d: &d,
            ssh: &ssh,
            cwd,
            opts: &[],
            env,
            host: false,
        };
        refused(&c, &format!("{word}-named"), NO_ROUTE);
        runs_here(&c, &format!("{word}-unnamed"), reason);
    }
}

/// A job the daemon handed to a node that did not run it is queued here
/// again and says so when it starts here.
#[test]
fn a_job_a_node_sent_back() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (nd, hd) = (root.join("node"), root.join("hub"));
    std::fs::create_dir_all(&nd).unwrap();
    std::fs::create_dir_all(&hd).unwrap();
    let node = super::node_view::serve(&nd, "off");
    // The node answers the daemon's poll and nothing else: the sync of a
    // job handed to it fails.
    let ssh = root.join("node-ssh");
    script(
        &ssh,
        &format!(
            "shift\ncase \"$*\" in *\" state\") ;; *) exit 255 ;; esac\n\
             SSH_ORIGINAL_COMMAND=\"$*\" exec {SLOT} shell --socket {sock} --state-dir {state} --http {http}",
            sock = nd.join("sock").display(),
            state = nd.join("state").display(),
            http = node.http,
        ),
    );
    let cluster = root.join("cluster.toml");
    std::fs::write(
        &cluster,
        format!(
            "[remote.node-a]\nssh = \"{} node-a\"\nslot_path = \"{SLOT}\"\ndeadline = \"2030-01-01T00:00:00Z\"\n",
            ssh.display()
        ),
    )
    .unwrap();
    let hub = super::node_view::serve(&hd, cluster.to_str().unwrap());
    let ready = || {
        super::node_view::get(&hub.http, "/api/nodes").is_some_and(|b| {
            serde_json::from_str::<Vec<serde_json::Value>>(&b).is_ok_and(|rows| {
                rows.iter()
                    .any(|r| r["node_id"] == "node-a" && r["state"] == "Ready")
            })
        })
    };
    assert!(
        super::node_view::until(ready),
        "the node did not answer a poll"
    );
    let tree = checkout(&root, "tree", None);
    let word = "sent-back";
    let cmd = says(word);
    let out = std::process::Command::new(SLOT)
        .args(&cmd)
        // The caller's home: the tree is not under its `.cache`, wherever
        // the tests' own directory lies, so the daemon may hand the job on.
        .env("HOME", root.join("home"))
        .env("SLOT_SOCKET", hd.join("sock"))
        .env("XDG_CONFIG_HOME", hd.join("config"))
        .env("SLOT_CLUSTER_FILE", "off")
        .env("SLOT_REMOTE_SAME_PATH_ROOT", &root)
        .env("SLOT_SYNC_STALL", "2s")
        .env("SLOT_SYNC_LIMIT", "30s")
        .env("SLOT_NODE_WAIT", "0")
        .env_remove("SLOT_JOB")
        .env_remove("SLOT_HOST")
        .env_remove("SLOT_NODE")
        .env_remove("SLOT_PLACED")
        .env_remove("SLOT_LOCAL_REASON")
        .env_remove("SLOT_SPILLED")
        .env_remove("SLOT_PHASES_FILE")
        .current_dir(&tree)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(
        told_before(&err, "sent back by a node", word),
        "the reason comes before the command's output: {err}"
    );
    assert!(
        err.contains("did not run job") && err.contains("queued here again"),
        "{err}"
    );
}

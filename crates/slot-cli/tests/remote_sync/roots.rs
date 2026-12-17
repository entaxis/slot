//! The roots of a job's workspace (`--root`, `.slot.toml` `roots` and its
//! older name `trees`) reach a same-path node with the job, each at its own
//! path, under the rules of the job's own tree. The node is [`forced_ssh`] on this machine, so a
//! sync is seen in what ssh was asked to run.

use super::{Daemon, SAME_PATH, forced_ssh_with, git, remote_call_env, repository};
use std::path::{Path, PathBuf};

/// What ssh was asked to run, one call per line; empty when it never ran.
fn ssh_calls(root: &Path) -> String {
    std::fs::read_to_string(root.join("ssh.log")).unwrap_or_default()
}

/// A repository `specs` beside `a` with one file and an `origin`, and `a`
/// (the job's tree) whose `.slot.toml` declares it as `../specs`.
fn with_sibling(root: &Path) -> (PathBuf, PathBuf) {
    let (a, _) = repository(root);
    let specs = root.join("specs");
    std::fs::create_dir(&specs).unwrap();
    git(&specs, &["init", "-q"]);
    git(
        &specs,
        &[
            "remote",
            "add",
            "origin",
            "https://git.example.org/team/specs.git",
        ],
    );
    std::fs::write(specs.join("spec.txt"), "the spec\n").unwrap();
    std::fs::write(a.join(".slot.toml"), "roots = [\"../specs\"]\n").unwrap();
    (a, specs)
}

/// A daemon that admits same-path trees under `root`, and the ssh that
/// reaches it.
fn node(root: &Path) -> (Daemon, PathBuf) {
    let d = Daemon::start_with(&["--same-path-root".as_ref(), root.as_os_str()]);
    let ssh = forced_ssh_with(
        root,
        &d,
        "",
        &format!("--same-path-root {}", root.display()),
    );
    (d, ssh)
}

/// The uploads of `log` whose destination is `dir` itself (not the listings
/// of the return sync, which the node sends).
fn synced_to<'a>(log: &'a str, dir: &Path) -> Vec<&'a str> {
    let end = format!(" {}/", dir.display());
    log.lines()
        .filter(|l| l.starts_with("rsync ") && !l.contains(" --sender ") && l.ends_with(&end))
        .collect()
}

/// The declared sibling is synced to its own path on the node before the
/// job, and so is its git directory; the job's record names it.
#[test]
fn a_declared_sibling_tree_is_synced_to_its_own_path() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, specs) = with_sibling(&root);
    let (d, ssh) = node(&root);
    let argv = ["cat", "../specs/spec.txt"];
    let out = remote_call_env(&d, &ssh, &a, &argv, SAME_PATH);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "the spec\n", "{err}");
    let log = ssh_calls(&root);
    assert_eq!(
        synced_to(&log, &specs).len(),
        1,
        "sibling not synced: {log}"
    );
    // The git directory's sync, and its `config` alone (without its
    // credential configuration), which deletes nothing.
    let git_dir = synced_to(&log, &specs.join(".git"));
    assert_eq!(
        git_dir.iter().filter(|l| l.contains("--delete")).count(),
        1,
        "its git directory not synced: {log}"
    );
    assert_eq!(git_dir.len(), 2, "its config not sent alone: {log}");
    assert!(
        super::super::wait_for(|| d.logged(&argv) == 1),
        "no record on the node"
    );
    let line = std::fs::read_to_string(d.dir.path().join("state/jobs.jsonl"))
        .unwrap()
        .lines()
        .find(|l| l.contains(&super::super::serde_like(&argv)))
        .unwrap()
        .to_string();
    assert!(
        line.contains(&format!("\"extra_trees\":[\"{}\"]", specs.display())),
        "{line}"
    );
}

/// A declared tree on the never-sync list, by its path or by an `origin:`
/// pattern of its own remote, keeps the job on this machine with a reason
/// that names the tree; nothing is synced.
#[test]
fn a_declared_tree_on_the_never_sync_list_keeps_the_job_here() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, specs) = with_sibling(&root);
    let (d, ssh) = node(&root);
    let config = d.dir.path().join("config/slot");
    std::fs::create_dir_all(&config).unwrap();
    let lists = [
        ("remote-deny", format!("{}\n", specs.display())),
        (
            "remote-deny-origins",
            "origin:*git.example.org[:/]team/*\n".to_string(),
        ),
    ];
    for (i, (file, text)) in lists.iter().enumerate() {
        for (other, _) in &lists {
            let _ = std::fs::remove_file(config.join(other));
        }
        std::fs::write(config.join(file), text).unwrap();
        let word = format!("case-{i}");
        let argv = ["echo", word.as_str()];
        let out = remote_call_env(&d, &ssh, &a, &argv, SAME_PATH);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{file}: {err}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{word}\n"),
            "{err}"
        );
        let named = format!("(root {})", specs.display());
        assert!(err.contains("never sync: "), "{file}: {err}");
        assert!(err.contains(&named), "{file}: {err}");
        assert!(err.contains("running on this machine"), "{file}: {err}");
        assert!(
            super::super::wait_for(|| d.logged(&argv) == 1),
            "{file}: not on this machine's daemon"
        );
        let line = std::fs::read_to_string(d.dir.path().join("state/jobs.jsonl"))
            .unwrap()
            .lines()
            .find(|l| l.contains(&super::super::serde_like(&argv)))
            .unwrap()
            .to_string();
        assert!(line.contains("\"local_reason\":\"never sync: "), "{line}");
        assert!(line.contains(&named), "{line}");
    }
    assert_eq!(ssh_calls(&root), "", "ssh ran");
}

/// An entry `${SPECS_DIR:-../nope}` follows the variable to a checkout
/// outside its default path when the job's environment carries it to the
/// node (`SLOT_ENV`), and the job there reads it. Set here but not sent, the
/// variable is not the job's: the default applies and the remote job ends
/// with exit 3, naming the entry.
#[test]
fn a_declared_tree_follows_the_variable_the_job_carries() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, _) = with_sibling(&root);
    let specs = root.join("checkouts/specs");
    std::fs::create_dir_all(specs.parent().unwrap()).unwrap();
    std::fs::rename(root.join("specs"), &specs).unwrap();
    std::fs::write(
        a.join(".slot.toml"),
        "roots = [\"${SPECS_DIR:-../nope}\"]\n",
    )
    .unwrap();
    let (d, ssh) = node(&root);
    let dir = specs.display().to_string();
    let argv = ["sh", "-c", "cat \"$SPECS_DIR/spec.txt\""];
    let env = [
        ("SLOT_REMOTE_SAME_PATH", "1"),
        ("SPECS_DIR", dir.as_str()),
        ("SLOT_ENV", "SPECS_DIR"),
    ];
    let out = remote_call_env(&d, &ssh, &a, &argv, &env);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "the spec\n", "{err}");
    let log = ssh_calls(&root);
    assert_eq!(synced_to(&log, &specs).len(), 1, "not synced: {log}");

    let out = remote_call_env(&d, &ssh, &a, &["echo", "ran"], &env[..2]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{err}");
    assert!(
        err.contains(&root.join("nope").display().to_string()),
        "{err}"
    );
    assert!(err.contains("${SPECS_DIR:-../nope}"), "{err}");
}

/// A root named with `--root`, relative to the working directory, reaches
/// the node at its own path with no `.slot.toml`, through the sync of the
/// job's own tree: it asks the node for sibling mirrors as that sync does
/// and prints its own `synced to` line. The record names it.
#[test]
fn a_root_named_on_the_command_line_is_synced_like_the_jobs_own_tree() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, specs) = with_sibling(&root);
    std::fs::remove_file(a.join(".slot.toml")).unwrap();
    let (d, ssh) = node(&root);
    let argv = ["cat", "../specs/spec.txt"];
    let call = ["--root", "../specs", "cat", "../specs/spec.txt"];
    let out = remote_call_env(&d, &ssh, &a, &call, SAME_PATH);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "the spec\n", "{err}");
    let log = ssh_calls(&root);
    assert_eq!(synced_to(&log, &specs).len(), 1, "root not synced: {log}");
    let listed = |dir: &Path| {
        log.lines()
            .filter(|l| l.contains(" --sender ") && l.ends_with(&format!(" {}/", dir.display())))
            .count()
    };
    assert_eq!(listed(&a), 2, "the job's tree has no return sync: {log}");
    assert_eq!(
        listed(&specs),
        2,
        "the root's return sync is not the tree's: {log}"
    );
    let asked = |dir: &Path| {
        log.lines()
            .any(|l| l.contains(" __siblings ") && l.ends_with(&format!(" {}", dir.display())))
    };
    assert!(asked(&a), "the job's tree asked for no siblings: {log}");
    assert!(asked(&specs), "the root's sync is not the tree's: {log}");
    let synced: Vec<&str> = err
        .lines()
        .filter(|l| l.starts_with("slot: synced to node in "))
        .collect();
    assert_eq!(synced.len(), 2, "{err}");
    assert!(
        synced[1].ends_with(&format!("(root {})", specs.display())),
        "{err}"
    );
    assert!(
        super::super::wait_for(|| d.logged(&argv) == 1),
        "no record on the node"
    );
    let line = std::fs::read_to_string(d.dir.path().join("state/jobs.jsonl"))
        .unwrap()
        .lines()
        .find(|l| l.contains(&super::super::serde_like(&argv)))
        .unwrap()
        .to_string();
    assert!(
        line.contains(&format!("\"extra_trees\":[\"{}\"]", specs.display())),
        "{line}"
    );
}

/// A root brings the roots its own `.slot.toml` names: the job, started in
/// `a` with `--root ../adapters`, whose `.slot.toml` names `../specs`,
/// reads the spec on the node, and both roots were synced to their paths
/// there. The record names both after the tree and is still the job of
/// `a`, the directory it was started in, not of `adapters`.
#[test]
fn a_named_root_brings_the_roots_of_its_own_slot_toml() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, specs) = with_sibling(&root);
    std::fs::remove_file(a.join(".slot.toml")).unwrap();
    let adapters = root.join("adapters");
    std::fs::create_dir(&adapters).unwrap();
    git(&adapters, &["init", "-q"]);
    std::fs::write(adapters.join(".slot.toml"), "roots = [\"../specs\"]\n").unwrap();
    let (d, ssh) = node(&root);
    let argv = ["cat", "../specs/spec.txt"];
    let call = ["--root", "../adapters", "cat", "../specs/spec.txt"];
    let out = remote_call_env(&d, &ssh, &a, &call, SAME_PATH);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "the spec\n", "{err}");
    let log = ssh_calls(&root);
    assert_eq!(
        synced_to(&log, &adapters).len(),
        1,
        "root not synced: {log}"
    );
    assert_eq!(
        synced_to(&log, &specs).len(),
        1,
        "the root's own root not synced: {log}"
    );
    assert!(
        super::super::wait_for(|| d.logged(&argv) == 1),
        "no record on the node"
    );
    let line = std::fs::read_to_string(d.dir.path().join("state/jobs.jsonl"))
        .unwrap()
        .lines()
        .find(|l| l.contains(&super::super::serde_like(&argv)))
        .unwrap()
        .to_string();
    assert!(
        line.contains(&format!(
            "\"extra_trees\":[\"{}\",\"{}\"]",
            adapters.display(),
            specs.display()
        )),
        "{line}"
    );
    assert!(
        line.contains(&format!("\"cwd\":\"{}\"", a.display())),
        "{line}"
    );
    assert!(line.contains("\"repo\":\"a\""), "{line}");
}

/// Issue #234: a root named through a symbolic link reaches the node at
/// the path the job names it by. `../core` of the tree `w/a` is the link
/// `w/core -> elsewhere/core`, and `../ws/demos/ui` goes through the link
/// `w/ws -> ../elsewhere/ws`, a level below the same-path root as on a
/// workstation. The node is this machine, so its first ssh call
/// takes both links away, as on a node that never had them; the roots
/// themselves stay at their resolved paths. The job reads a file through
/// each link, and each link is back after the job, with the target text
/// the caller's machine had. Before, only the resolved paths were synced
/// and the job failed with `No such file or directory`.
#[test]
fn a_root_named_through_a_link_is_at_that_path_on_the_node() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let w = root.join("w");
    std::fs::create_dir(&w).unwrap();
    let (a, _) = repository(&w);
    let core = root.join("elsewhere/core");
    let ui = root.join("elsewhere/ws/demos/ui");
    for (dir, file) in [(&core, "core.txt"), (&ui, "ui.txt")] {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q"]);
        std::fs::write(dir.join(file), format!("the {file}\n")).unwrap();
    }
    std::os::unix::fs::symlink(&core, w.join("core")).unwrap();
    std::os::unix::fs::symlink("../elsewhere/ws", w.join("ws")).unwrap();
    std::fs::write(
        a.join(".slot.toml"),
        "roots = [\"../core\", \"../ws/demos/ui\"]\n",
    )
    .unwrap();
    let d = Daemon::start_with(&["--same-path-root".as_ref(), root.as_os_str()]);
    let away = root.join("away");
    std::fs::create_dir(&away).unwrap();
    let before = format!(
        "[ -e {away}/done ] || {{ mv {w}/core {w}/ws {away}/ && touch {away}/done; }}",
        away = away.display(),
        w = w.display(),
    );
    let ssh = forced_ssh_with(
        &root,
        &d,
        &before,
        &format!("--same-path-root {}", root.display()),
    );
    let argv = ["cat", "../core/core.txt", "../ws/demos/ui/ui.txt"];
    let out = remote_call_env(&d, &ssh, &a, &argv, SAME_PATH);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(away.join("done").exists(), "ssh never ran: {err}");
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "the core.txt\nthe ui.txt\n",
        "{err}"
    );
    assert_eq!(std::fs::read_link(w.join("core")).unwrap(), core);
    assert_eq!(
        std::fs::read_link(w.join("ws")).unwrap(),
        Path::new("../elsewhere/ws")
    );
    let log = ssh_calls(&root);
    assert_eq!(synced_to(&log, &core).len(), 1, "core not synced: {log}");
    assert_eq!(synced_to(&log, &ui).len(), 1, "ui not synced: {log}");
}

/// The layout of [`a_root_named_through_a_link_is_at_that_path_on_the_node`]
/// with a node whose first ssh call puts `node_side` (sh, run in `w`) where
/// the links are: `(tree, core, ui, w, daemon, ssh)`.
fn linked_roots_on(
    root: &Path,
    node_side: &str,
) -> (PathBuf, PathBuf, PathBuf, PathBuf, Daemon, PathBuf) {
    let w = root.join("w");
    std::fs::create_dir(&w).unwrap();
    let (a, _) = repository(&w);
    let core = root.join("elsewhere/core");
    let ui = root.join("elsewhere/ws/demos/ui");
    for (dir, file) in [(&core, "core.txt"), (&ui, "ui.txt")] {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q"]);
        std::fs::write(dir.join(file), format!("the {file}\n")).unwrap();
    }
    std::os::unix::fs::symlink(&core, w.join("core")).unwrap();
    std::os::unix::fs::symlink("../elsewhere/ws", w.join("ws")).unwrap();
    std::fs::write(
        a.join(".slot.toml"),
        "roots = [\"../core\", \"../ws/demos/ui\"]\n",
    )
    .unwrap();
    let d = Daemon::start_with(&["--same-path-root".as_ref(), root.as_os_str()]);
    let away = root.join("away");
    std::fs::create_dir(&away).unwrap();
    let before = format!(
        "[ -e {away}/done ] || {{ mv {w}/core {w}/ws {away}/ && (cd {w} && {node_side}) && touch {away}/done; }}",
        away = away.display(),
        w = w.display(),
    );
    let ssh = forced_ssh_with(
        root,
        &d,
        &before,
        &format!("--same-path-root {}", root.display()),
    );
    (a, core, ui, w, d, ssh)
}

/// Review of PR #235, F5: on the node, a link with another target and a
/// file at a link's path are replaced by the link; the job reads through
/// both.
#[test]
fn a_link_or_a_file_at_the_links_path_on_the_node_is_replaced() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, core, _, w, d, ssh) = linked_roots_on(&root, "ln -s /nowhere core && echo stale > ws");
    let argv = ["cat", "../core/core.txt", "../ws/demos/ui/ui.txt"];
    let out = remote_call_env(&d, &ssh, &a, &argv, SAME_PATH);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "the core.txt\nthe ui.txt\n",
        "{err}"
    );
    assert_eq!(std::fs::read_link(w.join("core")).unwrap(), core);
    assert_eq!(
        std::fs::read_link(w.join("ws")).unwrap(),
        Path::new("../elsewhere/ws")
    );
}

/// Review of PR #235, F5: a directory with files at a link's path on the
/// node is never replaced: the job does not start (exit 3), the line names
/// the link, and the directory keeps its files.
#[test]
fn a_directory_with_files_at_the_links_path_on_the_node_stops_the_job() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, _, _, w, d, ssh) =
        linked_roots_on(&root, "mkdir core && echo mine > core/kept && mkdir ws");
    let out = remote_call_env(&d, &ssh, &a, &["echo", "ran"], SAME_PATH);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{err}");
    assert!(
        err.contains(&format!("link {} -> ", w.join("core").display())),
        "{err}"
    );
    assert_eq!(
        std::fs::read_to_string(w.join("core/kept")).unwrap(),
        "mine\n"
    );
}

/// Issue #234, review of PR #235: a link whose path lies under a prefix
/// of the never-sync list is not made on the node, nor any other link of
/// that root; one line says why. The root itself, which the list does not
/// name, is synced and the job runs.
#[test]
fn a_link_on_the_never_sync_list_is_not_made() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let w = root.join("w");
    std::fs::create_dir(&w).unwrap();
    let (a, _) = repository(&w);
    let core = root.join("elsewhere/core");
    std::fs::create_dir_all(&core).unwrap();
    git(&core, &["init", "-q"]);
    let links = root.join("links");
    std::fs::create_dir(&links).unwrap();
    std::os::unix::fs::symlink(&core, links.join("core")).unwrap();
    std::fs::write(a.join(".slot.toml"), "roots = [\"../../links/core\"]\n").unwrap();
    let (d, ssh) = node(&root);
    let config = d.dir.path().join("config/slot");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("remote-deny"), format!("{}\n", links.display())).unwrap();
    let out = remote_call_env(&d, &ssh, &a, &["true"], SAME_PATH);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(synced_to(&ssh_calls(&root), &core).len(), 1, "{err}");
    assert_eq!(
        synced_to(&ssh_calls(&root), &links),
        Vec::<&str>::new(),
        "the link went to the node: {err}"
    );
    assert!(
        err.contains(&format!(
            "slot: links of root {} not made on node: ",
            links.join("core").display()
        )) && err.contains("never sync: "),
        "{err}"
    );
}

/// A `--root` that does not exist ends the call with exit 2 before
/// anything is synced or run.
#[test]
fn a_named_root_that_does_not_exist_ends_the_call_with_exit_2() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, _) = repository(&root);
    let (d, ssh) = node(&root);
    let out = remote_call_env(
        &d,
        &ssh,
        &a,
        &["--root", "../nope", "echo", "ran"],
        SAME_PATH,
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{err}");
    assert!(err.contains("--root ../nope"), "{err}");
    assert!(
        err.contains(&root.join("nope").display().to_string()),
        "{err}"
    );
    assert_eq!(ssh_calls(&root), "", "ssh ran");
}

/// A declared tree that does not exist ends the remote job with exit 3 and
/// its path; nothing is synced and the job does not run.
#[test]
fn a_missing_declared_tree_ends_the_remote_job_with_exit_3() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, _) = repository(&root);
    std::fs::write(a.join(".slot.toml"), "trees = [\"../nope\"]\n").unwrap();
    let (d, ssh) = node(&root);
    let out = remote_call_env(&d, &ssh, &a, &["echo", "ran"], SAME_PATH);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{err}");
    assert!(
        err.contains(&root.join("nope").display().to_string()),
        "{err}"
    );
    let log = ssh_calls(&root);
    assert!(!log.contains("rsync"), "a sync ran: {log}");
}

/// A root inside the job's tree (a git-ignored tool checkout), named in
/// `.slot.toml` or with `--root`, is not synced on its own: the tree's sync
/// takes it under the tree's rules. The client says so on stderr, naming
/// the root and the root that holds it, and the job runs.
#[test]
fn an_inner_root_that_the_tree_holds_is_reported_on_stderr() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, _) = repository(&root);
    let tool = a.join(".tools/tool");
    std::fs::create_dir_all(&tool).unwrap();
    git(&tool, &["init", "-q"]);
    std::fs::write(a.join(".gitignore"), ".tools/\n").unwrap();
    let (d, ssh) = node(&root);
    let want = format!(
        "slot: root {} is not synced on its own: it lies in root {}",
        tool.display(),
        a.display()
    );
    for (how, call) in [
        ("--root", vec!["--root", ".tools/tool", "true"]),
        (".slot.toml", vec!["true"]),
    ] {
        if how == ".slot.toml" {
            std::fs::write(a.join(".slot.toml"), "roots = [\".tools/tool\"]\n").unwrap();
        }
        let out = remote_call_env(&d, &ssh, &a, &call, SAME_PATH);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{how}: {err}");
        assert_eq!(
            err.lines().filter(|l| l.starts_with(&want)).count(),
            1,
            "{how}: the inner root is dropped without a word: {err}"
        );
        assert!(
            !err.contains(&format!("(root {})", tool.display())),
            "{how}: the inner root was synced on its own: {err}"
        );
    }
}

/// `specs` (from [`with_sibling`]) with a commit, and a linked worktree of
/// it at `wt-specs` on branch `topic` whose `spec.txt` differs, committed.
fn with_branch_worktree(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let (a, specs) = with_sibling(root);
    git(&specs, &["add", "spec.txt"]);
    git(&specs, &["commit", "-qm", "spec"]);
    let wt = root.join("wt-specs");
    git(
        &specs,
        &["worktree", "add", "-q", "-b", "topic", wt.to_str().unwrap()],
    );
    std::fs::write(wt.join("spec.txt"), "the branch spec\n").unwrap();
    git(&wt, &["commit", "-qam", "branch"]);
    (a, specs, wt)
}

/// The full sha of `HEAD` in `dir`.
fn head_of(dir: &Path) -> String {
    let o = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// `--root-from ../specs=../wt-specs`: the root `.slot.toml` names gets,
/// for this job, the files of a worktree of another branch, at the root's
/// own path on the node, where the job reads them. Its git directory is
/// not synced and the node's `.git` there stays; the job gets the
/// worktree's commit and branch in the root's variables; the sync line and
/// the job's record name both directories.
#[test]
fn a_replaced_root_lands_at_its_path_with_the_files_of_its_source() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, specs, wt) = with_branch_worktree(&root);
    let (d, ssh) = node(&root);
    let argv = [
        "sh",
        "-c",
        "cat ../specs/spec.txt; echo $SLOT_GIT_ROOT_1_TOPLEVEL $SLOT_GIT_ROOT_1_HEAD \
         $SLOT_GIT_ROOT_1_BRANCH",
    ];
    let call = [&["--root-from", "../specs=../wt-specs"][..], &argv].concat();
    let out = remote_call_env(&d, &ssh, &a, &call, SAME_PATH);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!(
            "the branch spec\n{} {} topic\n",
            specs.display(),
            head_of(&wt)
        ),
        "{err}"
    );
    assert!(
        err.contains(&format!(
            "(root {}, files of {})",
            specs.display(),
            wt.display()
        )),
        "{err}"
    );
    let log = ssh_calls(&root);
    assert_eq!(synced_to(&log, &specs).len(), 1, "root not synced: {log}");
    assert_eq!(
        synced_to(&log, &specs.join(".git")).len(),
        0,
        "the replaced root's git directory was synced: {log}"
    );
    // This test's node is this machine: the root's path holds the files
    // of the worktree now, and its own git directory is still there.
    assert!(specs.join(".git").is_dir(), "the node's .git went");
    assert_eq!(
        std::fs::read_to_string(specs.join("spec.txt")).unwrap(),
        "the branch spec\n"
    );
    assert!(
        super::super::wait_for(|| d.logged(&argv) == 1),
        "no record on the node"
    );
    let line = std::fs::read_to_string(d.dir.path().join("state/jobs.jsonl"))
        .unwrap()
        .lines()
        .find(|l| l.contains(&super::super::serde_like(&argv)))
        .unwrap()
        .to_string();
    assert!(
        line.contains(&format!("\"extra_trees\":[\"{}\"]", specs.display())),
        "{line}"
    );
    assert!(
        line.contains(&format!(
            "\"root_from\":[{{\"path\":\"{}\",\"from\":\"{}\"}}]",
            specs.display(),
            wt.display()
        )),
        "{line}"
    );
}

/// A replacement whose directory does not exist ends the call with exit 2
/// before anything is sent, naming the entry and the path; so does one
/// whose root does not exist.
#[test]
fn a_missing_replacement_fails_before_anything_is_sent() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, _) = with_sibling(&root);
    let (d, ssh) = node(&root);
    for (entry, path) in [
        ("../specs=../nope", "directory"),
        ("../gone=../specs", "root"),
    ] {
        let missing = if path == "root" { "gone" } else { "nope" };
        let call = ["--root-from", entry, "echo", "ran"];
        let out = remote_call_env(&d, &ssh, &a, &call, SAME_PATH);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{entry}: {err}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{entry}: {err}");
        assert_eq!(
            err.trim_end(),
            format!(
                "slot: --root-from {entry}: {path} {} does not exist",
                root.join(missing).display()
            ),
            "{entry}"
        );
    }
    assert_eq!(ssh_calls(&root), "", "ssh ran");
    assert_eq!(d.logged(&["echo", "ran"]), 0, "a job ran");
}

/// A replaced root exists only on a node: a job that would run on this
/// machine (no build node, `--here`, a remote start that fails with the
/// local fallback set) does not run, and says why.
#[test]
fn a_job_with_a_replaced_root_never_runs_here() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, _, _) = with_branch_worktree(&root);
    let (d, ssh) = node(&root);
    let call = ["--root-from", "../specs=../wt-specs", "echo", "ran"];
    let mut no_node = super::remote_command(&d, &ssh, &a, &call, SAME_PATH);
    no_node.env_remove("SLOT_HOST");
    let here = [&["--here"][..], &call].concat();
    for (name, out, code) in [
        ("no node", no_node.output().unwrap(), 2),
        ("--here", remote_call_env(&d, &ssh, &a, &here, SAME_PATH), 2),
        // Without same-path mode the roots cannot keep their paths: the
        // remote start fails, and the fallback does not apply.
        (
            "fallback",
            remote_call_env(&d, &ssh, &a, &call, super::FALLBACK),
            3,
        ),
    ] {
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "{name}: {err}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{name}: {err}");
        assert!(err.contains("--root-from"), "{name}: {err}");
        assert!(err.contains("the job did not run"), "{name}: {err}");
    }
    assert_eq!(d.logged(&["echo", "ran"]), 0, "a job ran here");
}

/// While a live job of this machine has landed the files of a worktree at
/// a root's path on the node, a job that would sync the root's own files
/// there does not start: it would change them under that job. The test
/// claims the path in the landing registry as such a job would.
#[test]
fn a_root_another_job_replaced_is_not_overwritten_while_it_runs() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, specs, wt) = with_branch_worktree(&root);
    let (d, ssh) = node(&root);
    let run = root.join("run");
    let landing = run.join("slot-landing");
    std::fs::create_dir_all(&landing).unwrap();
    let other = std::process::id();
    std::fs::write(
        landing.join(other.to_string()),
        format!("node\t{}\t{}\n", specs.display(), wt.display()),
    )
    .unwrap();
    let env = [SAME_PATH, &[("XDG_RUNTIME_DIR", run.to_str().unwrap())]].concat();
    let out = remote_call_env(&d, &ssh, &a, &["echo", "ran"], &env);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{err}");
    assert!(
        err.contains(&format!(
            "{} on node holds the files of {} for the job of pid {other}",
            specs.display(),
            wt.display()
        )),
        "{err}"
    );
    assert_eq!(synced_to(&ssh_calls(&root), &specs).len(), 0, "synced");
    // The same files may land there again: a second job of that worktree.
    let call = ["--root-from", "../specs=../wt-specs", "echo", "ran"];
    let out = remote_call_env(&d, &ssh, &a, &call, &env);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ran\n", "{err}");
}

//! A `Cargo.lock` that is out of date against its manifest, in a remote job.
//! The fetch on this machine writes it only where cargo itself would, by
//! the caller's own command: in the job's own tree, for a cargo command
//! that passes neither `--locked` nor `--frozen` (the test of that case is
//! in the module above). In a root the job reads, for a wrapper's job and
//! for a `--locked` job the file stays as it is and the job runs nowhere,
//! with one line that names the file and the command that brings it up to
//! date.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use super::super::{
    Daemon, FALLBACK, SAME_PATH, forced_ssh_with, git, remote_call_env, tiny_crate,
};
use super::{app, app_with_an_old_lock, forge, here_env, node};

/// `app` of [`app`] whose manifest moved on to version 0.2.0 after its
/// `Cargo.lock` was written: the lock file names the git source, and cargo
/// would change one line of it.
fn app_ahead_of_its_lock(root: &Path, url: &str, rev: &str) -> PathBuf {
    let r = app(root, url, rev);
    let manifest = std::fs::read_to_string(r.join("Cargo.toml")).unwrap();
    std::fs::write(
        r.join("Cargo.toml"),
        manifest.replace("version = \"0.1.0\"", "version = \"0.2.0\""),
    )
    .unwrap();
    git(&r, &["commit", "-qam", "0.2.0"]);
    r
}

/// What git says differs in the checkout at `dir`, ignored files included:
/// empty when no tracked file changed and no file was added.
fn changed(dir: &Path) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "status",
            "--porcelain",
            "--ignored",
            "--untracked-files=all",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// `out` is a job that did not run for the out-of-date lock file `lock`:
/// exit 2, no output, and one line that names the file, says it is out of
/// date against its manifest and names the command that brings it up to
/// date in its directory. No line says a lock file was updated.
pub(super) fn refused_for(out: &Output, lock: &Path) {
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{err}");
    let named: Vec<&str> = err.lines().filter(|l| l.contains("Cargo.lock")).collect();
    assert_eq!(named.len(), 1, "one line names the lock file: {err}");
    let line = named[0];
    assert!(
        line.starts_with(&format!(
            "slot: {} is out of date against its manifest",
            lock.display()
        )),
        "{err}"
    );
    assert!(
        line.contains(&format!(
            "`slot cargo fetch` in {}",
            lock.parent().unwrap().display()
        )),
        "{err}"
    );
    assert!(line.ends_with("the job did not run"), "{err}");
    assert!(!err.contains("cargo fetch updated"), "{err}");
    assert!(!err.contains("slot: synced to"), "{err}");
}

/// What ssh was asked to run; empty when nothing was sent to the node.
fn sent(root: &Path) -> String {
    std::fs::read_to_string(root.join("ssh.log")).unwrap_or_default()
}

/// The command the line of a refused job names does what the line says,
/// also for a git dependency that only the checkout's own git settings
/// reach (a URL rewrite here, as for a credential helper). `slot cargo
/// fetch` in the directory is a cargo job of that tree without `--locked`:
/// the fetch on this machine updates the lock file with the checkout's
/// settings, and the job that was refused then runs. The same `cargo fetch`
/// run directly, as the PATH shim runs it, reads the account's settings and
/// not the checkout's: it fails and leaves the lock file out of date.
#[test]
fn slot_cargo_fetch_in_the_named_directory_brings_the_lock_file_up_to_date() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (_, rev) = forge(&root);
    let alias = format!("file://{}/alias/dep.git", root.display());
    let repo = app_with_an_old_lock(&root, &alias, &rev);
    git(
        &repo,
        &[
            "config",
            &format!("url.file://{}/forge/.insteadOf", root.display()),
            &format!("file://{}/alias/", root.display()),
        ],
    );
    let global = root.join("gitconfig");
    std::fs::write(&global, "").unwrap();
    let lock = repo.join("Cargo.lock");
    let before = std::fs::read(&lock).unwrap();
    let here_home = root.join("cargo-here");
    let n = node(&root, |_| String::new());
    let env = [
        ("CARGO_HOME", here_home.to_str().unwrap()),
        ("GIT_CONFIG_GLOBAL", global.to_str().unwrap()),
    ];
    // A wrapper's job that builds with the lock file as it is.
    let job = ["sh", "-c", "exec \"$0\" run -q --locked", env!("CARGO")];
    let out = remote_call_env(&n.d, &n.ssh, &repo, &job, &env);
    refused_for(&out, &lock);
    assert_eq!(std::fs::read(&lock).unwrap(), before);

    let direct = Command::new(env!("CARGO"))
        .arg("fetch")
        .current_dir(&repo)
        .envs(env)
        .env("SLOT_SHIM_OFF", "1")
        .env_remove("CARGO_NET_OFFLINE")
        .output()
        .unwrap();
    assert!(
        !direct.status.success(),
        "cargo fetch outside slot reached the dependency: {}",
        String::from_utf8_lossy(&direct.stderr)
    );
    assert_eq!(std::fs::read(&lock).unwrap(), before);

    let fetch = remote_call_env(&n.d, &n.ssh, &repo, &[env!("CARGO"), "fetch"], &env);
    let err = String::from_utf8_lossy(&fetch.stderr);
    assert_eq!(fetch.status.code(), Some(0), "{err}");
    assert!(
        err.lines().any(|l| l
            == format!(
                "slot: git dependencies: cargo fetch updated {}",
                lock.display()
            )),
        "{err}"
    );
    let now = std::fs::read_to_string(&lock).unwrap();
    assert!(
        now.contains(&format!("source = \"git+{alias}#{rev}\"")),
        "{now}"
    );

    let out = remote_call_env(&n.d, &n.ssh, &repo, &job, &env);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "dep says 7\n",
        "{err}"
    );
    assert!(!err.contains("out of date"), "{err}");
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), now, "{err}");
}

/// A root the job names with `--root` is read, never written: its lock
/// file, which is out of date, stays byte for byte as it is, nothing else in
/// that checkout changes, and the job does not run. Whether the job's
/// command is a wrapper's or a cargo command that may update the lock file
/// of its own tree makes no difference to a root.
#[test]
fn an_out_of_date_lock_file_of_a_root_stays_as_it_is_and_the_job_does_not_run() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (url, rev) = forge(&root);
    let lib = app_ahead_of_its_lock(&root, &url, &rev);
    let lock = lib.join("Cargo.lock");
    let before = std::fs::read(&lock).unwrap();
    let job = tiny_crate(&root, "");
    let d = Daemon::start_with(&["--same-path-root".as_ref(), root.as_os_str()]);
    let ssh = forced_ssh_with(
        &root,
        &d,
        "",
        &format!("--same-path-root {}", root.display()),
    );
    let here_home = root.join("cargo-here");
    let env = [SAME_PATH[0], here_env(&here_home)[0]];
    let commands: [&[&str]; 2] = [&["echo", "ran"], &[env!("CARGO"), "check"]];
    for argv in commands {
        let call = [&["--root", "../app"][..], argv].concat();
        let out = remote_call_env(&d, &ssh, &job, &call, &env);
        let err = String::from_utf8_lossy(&out.stderr);
        refused_for(&out, &lock);
        assert_eq!(
            std::fs::read(&lock).unwrap(),
            before,
            "{argv:?}: the root's lock file was written: {err}"
        );
        assert_eq!(changed(&lib), "", "{argv:?}: the root changed: {err}");
        assert_eq!(sent(&root), "", "{argv:?}: something was sent: {err}");
        assert_eq!(d.logged(argv), 0, "{argv:?}: the job ran: {err}");
    }
}

/// A wrapper's job (`task`, `make`, a script) on an out-of-date lock file
/// of its own tree does not run and the file stays as it is: the wrapper's
/// own `--locked` check is not answered for it by a lock file the client
/// rewrote first. Neither a lock file that lacks a git dependency of its
/// manifest nor one that names its git sources and is behind its manifest
/// is written. The job runs nowhere: not on this machine's daemon with
/// `SLOT_REMOTE_FALLBACK=local`, and the client of a job a daemon handed to
/// a node does not end with the exit that queues the job here again.
#[test]
fn a_wrappers_job_on_an_out_of_date_lock_file_of_its_tree_runs_nowhere() {
    type Fixture = fn(&Path, &str, &str) -> PathBuf;
    let fixtures: [(&str, Fixture); 2] = [
        ("lacks-the-dependency", app_with_an_old_lock),
        ("behind-its-manifest", app_ahead_of_its_lock),
    ];
    let t = tempfile::tempdir().unwrap();
    for (name, fixture) in fixtures {
        let root = t.path().canonicalize().unwrap().join(name);
        std::fs::create_dir_all(&root).unwrap();
        let (url, rev) = forge(&root);
        let repo = fixture(&root, &url, &rev);
        let lock = repo.join("Cargo.lock");
        let before = std::fs::read(&lock).unwrap();
        let here_home = root.join("cargo-here");
        let n = node(&root, |_| String::new());
        let phases = root.join("phases.json");
        let home = here_env(&here_home)[0];
        let contexts: [(&str, Vec<(&str, &str)>); 4] = [
            ("plain", vec![home]),
            ("fallback", vec![home, FALLBACK[0]]),
            (
                "handed",
                vec![
                    home,
                    ("SLOT_SPILLED", "1"),
                    ("SLOT_PHASES_FILE", phases.to_str().unwrap()),
                ],
            ),
            (
                "caller-says-spilled",
                vec![home, ("SLOT_SPILLED", "1"), ("SLOT_PHASES_FILE", "")],
            ),
        ];
        // The wrapper's own check of the lock file.
        let argv = [
            "sh",
            "-c",
            "exec \"$0\" metadata --locked --format-version 1",
            env!("CARGO"),
        ];
        for (context, env) in &contexts {
            let out = remote_call_env(&n.d, &n.ssh, &repo, &argv, env);
            let err = String::from_utf8_lossy(&out.stderr);
            eprintln!("{name}, {context}: {err}");
            refused_for(&out, &lock);
            assert_eq!(
                std::fs::read(&lock).unwrap(),
                before,
                "{name}, {context}: the lock file was written: {err}"
            );
            assert_eq!(changed(&repo), "", "{name}, {context}: {err}");
            assert_eq!(sent(&root), "", "{name}, {context}: sent: {err}");
            assert_eq!(n.d.logged(&argv), 0, "{name}, {context}: ran: {err}");
        }
    }
}

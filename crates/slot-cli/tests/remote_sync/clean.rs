//! `slot cargo clean` in remote mode deletes this machine's build output:
//! the command compiles nothing, so it is no job and goes to no node.

use super::{Daemon, forced_ssh, remote_call, repository};

#[test]
fn cargo_clean_in_remote_mode_cleans_the_local_target_directory() {
    let d = Daemon::start();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (a, _) = repository(&root);
    std::fs::write(
        a.join("Cargo.toml"),
        "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::create_dir_all(a.join("src")).unwrap();
    std::fs::write(a.join("src/lib.rs"), "").unwrap();
    std::fs::create_dir_all(a.join("target/debug")).unwrap();
    std::fs::write(a.join("target/debug/stale"), "x").unwrap();
    let ssh = forced_ssh(&root, &d, "");

    let out = remote_call(&d, &ssh, &a, &["cargo", "clean"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(
        !a.join("target/debug/stale").exists(),
        "the local target directory was not cleaned: {err}"
    );
    let log = root.join("ssh.log");
    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(calls.is_empty(), "the node was asked: {calls}");
}

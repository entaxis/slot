//! `slot --local <cmd>` runs the command here, with no daemon, no sync and
//! no fetch, also while a build node is in the environment (`SLOT_NODE`,
//! `SLOT_HOST`, `SLOT_SSH`, `SLOT_REMOTE`, as `slot nodes route` exports
//! them). The commands it starts stay here too: the PATH shim in front of
//! `cargo` and `go` (`contrib/slot-shim`) runs them directly instead of
//! sending them back through slot. The node is [`forced_ssh`] on this
//! machine: it answers, and logs every call it gets.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Output;

use super::{Daemon, SLOT, forced_ssh, git, remote_command};

/// A host's agent shell: the shim as `cargo` and `go` first on PATH, then
/// `slot`, then the toolchains. Each toolchain is `/bin/sh`, so `cargo
/// build` and `go build` run the tree's script `build`, which writes where
/// it ran to `ran`. No script is written and then executed: another test's
/// fork could hold it open (`Text file busy`).
struct Shell {
    t: tempfile::TempDir,
    tree: PathBuf,
    path: String,
    ssh: PathBuf,
}

impl Shell {
    fn new(d: &Daemon) -> Self {
        let t = tempfile::tempdir().unwrap();
        let ssh = forced_ssh(t.path(), d, "");
        let tree = t.path().join("a");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(
            tree.join("build"),
            format!(
                "echo \"$(pwd) job=${{SLOT_JOB:-none}}\" >> {}\n",
                t.path().join("ran").display()
            ),
        )
        .unwrap();
        git(&tree, &["init", "-q"]);
        git(&tree, &["add", "."]);
        git(&tree, &["commit", "-qm", "build"]);
        let shim = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contrib/slot-shim");
        let dirs = ["shims", "bin", "tools"].map(|d| t.path().join(d));
        for d in &dirs {
            std::fs::create_dir(d).unwrap();
        }
        for tool in ["cargo", "go"] {
            symlink(&shim, dirs[0].join(tool)).unwrap();
            symlink("/bin/sh", dirs[2].join(tool)).unwrap();
        }
        symlink(SLOT, dirs[1].join("slot")).unwrap();
        let path = format!(
            "{}:{}:{}:/usr/bin:/bin",
            dirs[0].display(),
            dirs[1].display(),
            dirs[2].display()
        );
        Self { t, tree, path, ssh }
    }

    /// `slot args…` in the tree, with the node in the environment when
    /// `node` is set and `env` added.
    fn slot(&self, d: &Daemon, node: bool, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut c = remote_command(d, &self.ssh, &self.tree, args, &[]);
        c.env("PATH", &self.path)
            .env("SLOT_NODE", "node")
            .env_remove("SLOT_SHIM_OFF")
            .env_remove("SLOT_LOCAL_REASON")
            .env_remove("SLOT_ENV");
        if !node {
            for k in ["SLOT_NODE", "SLOT_HOST", "SLOT_SSH", "SLOT_REMOTE"] {
                c.env_remove(k);
            }
        }
        c.envs(env.iter().copied());
        c.output().unwrap()
    }

    /// The lines the tree's `build` wrote, and empties the file.
    fn ran(&self) -> String {
        let f = self.t.path().join("ran");
        let s = std::fs::read_to_string(&f).unwrap_or_default();
        let _ = std::fs::remove_file(f);
        s
    }

    /// The calls the node got: syncs and jobs alike.
    fn node_calls(&self) -> String {
        std::fs::read_to_string(self.t.path().join("ssh.log")).unwrap_or_default()
    }
}

/// Jobs the daemon (this machine's and the node's: one stand-in) ran.
fn jobs(d: &Daemon) -> String {
    std::fs::read_to_string(d.dir.path().join("state/jobs.jsonl")).unwrap_or_default()
}

#[test]
fn local_runs_here_with_a_node_in_the_environment() {
    let d = Daemon::start();
    let s = Shell::new(&d);
    let here = format!("{} job=none\n", s.tree.display());
    for (node, env) in [
        (true, &[][..]),
        // Without a node the command went to this machine's daemon, under
        // its run-time limit: `--timeout` is ignored with `--local`.
        (false, &[][..]),
        // A nested call: the command is a slot job's, so its shim runs it
        // directly whatever the flag.
        (true, &[("SLOT_JOB", "7")][..]),
    ] {
        for args in [
            &["--local"][..],
            &["--timeout", "30m", "--local"][..],
            &["--local", "--timeout", "30m"][..],
        ] {
            for tool in ["cargo", "go"] {
                let argv = [args, &[tool, "build"]].concat();
                let out = s.slot(&d, node, &argv, env);
                let err = String::from_utf8_lossy(&out.stderr);
                let case = format!("node {node}, {env:?}, slot {}", argv.join(" "));
                assert!(out.status.success(), "{case}: {}: {err}", out.status);
                let want = if env.is_empty() {
                    here.clone()
                } else {
                    format!("{} job=7\n", s.tree.display())
                };
                assert_eq!(s.ran(), want, "{case}: did not run here: {err}");
                assert_eq!(s.node_calls(), "", "{case}: the node got a call: {err}");
                assert_eq!(jobs(&d), "", "{case}: a daemon ran a job: {err}");
                assert!(!err.contains("fetched"), "{case}: {err}");
            }
        }
    }
}

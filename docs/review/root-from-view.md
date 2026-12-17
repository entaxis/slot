# Review: slot 0297d7b (`root-from-view`, base c4ed1cf), `--root-from` bound in the job's namespace

Read-only review of 0297d7b on this branch (base c4ed1cf), 2026-12-17. The feature is parked here,
not merged and not released, after this review.
Paths below are relative to the repository unless absolute; `/srv/work/` stands for the directory
that holds the checkouts.

## Verdict

Not ok to release. One High: on a tree-view node a cargo job whose consumer sits beside its root
(the change's own `../cir=../wt/cir-topic` layout) builds against the root's own files wherever
the consumer names the root by absolute path. spec does: /srv/work/spec/Cargo.toml:42-48.
Security: no escape found. The bind only lives in the job's own mount namespace. A tree-view
daemon never runs a sandbox (`conflicts_with = "sandbox"`, crates/slot/src/cli.rs:418), and a
job already runs any command as the node user (crates/slot/src/shell.rs:66-70). So a crafted
PATH or DIR gives a job nothing it could not already do.

## High

H1. In a tree view the bound root is bound only at its view place, never at its real path.
crates/slot/src/server/mod.rs:2961-2981 sets `Root::from` only. crates/slot/src/view.rs:316-319
binds `from` at `r.view`. view.rs:304 `--dev-bind / /` leaves the real PATH showing the node's
own copy. The real-path bind (mod.rs:3017-3028) runs only when `job_view.is_none()`.
- When the view is used: a spec primary checkout beside /srv/work/cir, with
  `.slot.toml` `trees = ["/srv/work/cir", …]`, on a node started with `--tree-view`.
- What goes wrong: cargo resolves `cir = { path = "/srv/work/cir/crates/cir" }` to the
  node's own cir, not to the worktree.
- It is silent. The job prints "root … has the files of DIR for this job alone" (mod.rs:3029-3036),
  and the record says `bound: true`.
- 0.64.0 synced DIR into PATH, so the absolute and relative paths both saw DIR.
- The commit message gives the absolute-path reason for binding at the real path, yet the view
  branch does not do it.
- The test `in_a_tree_view_a_cargo_job_reads_a_bound_root_at_its_place` (crates/slot-cli/tests/remote_sync/roots/queue.rs)
  reads only `../specs`, a relative path.
- Fix: in `TreeView::wrap`, also `--bind from r.path` for a root with `from`, or skip the view
  for a job with binds. Add a test that reads the root by its absolute path inside the view.

## Medium

M1. Spawn-time fail-open, and DIR has no protection while the job is queued or running.
- `root_binds` runs again at spawn with `.unwrap_or_default()` (mod.rs:2918). If DIR is gone by
  then (its `is_dir` check, mod.rs:2219), the job runs unbound on PATH's own files. Record and
  status still say bound.
- Nothing keeps DIR from going:
  - `busy_workspaces` counts only the job's cwd (mod.rs:3333-3351).
  - `slot forget`'s busy set reads only `cwd` and `extra_trees` (shell.rs:404-433).
  - The /proc in-use scan reads `cwd`, `fd` and `maps` links (evict.rs:944-967). A process in
    the namespace shows them under PATH, never DIR.
- So DIR's mirror (its own workspace id, client.rs:2120-2124) can be evicted, or forgotten with
  `slot nodes forget`, under a bound job.
- 0.64.0 kept the files in PATH, which `extra_trees` protects.
- Fix: refuse the job when the spawn-time binds differ from those checked at resolve, and add
  `root_from[].from` to all three busy sets.

M2. A bound root's files can change under a running job.
- The claim `Lands { at: DIR, from: DIR }` (client.rs:2050-2055) blocks no job. Any job on this
  machine whose tree or root is DIR re-syncs DIR's node copy mid-run: the worktree's own
  session, or another consumer's bound gate. Only the extra files are kept (sync.rs:1990-1999).
- The job's return sync also brings back other jobs' writes to DIR (`SentRoot.at = DIR`,
  client.rs:2151-2155).
- 0.64.0 held a private snapshot at PATH for the whole job. A 60-minute gate can now test two
  states of the worktree.
- This is a design decision the change does not name as a risk.

M3. A process outside the namespace sees the root's own files, silently.
- At the real path, correctness rests on `SCCACHE_CLIENT_SIDE=1` (view.rs:423).
- sccache drops back to server mode when `SCCACHE_LOG` is set or a distributed scheduler is
  configured (docs/design.md:2284-2285), and versions older than 0.18 have no client-side mode.
- Then the sccache server compiles PATH's own files. In the view the same case fails loudly
  (exit 101, design.md:2000); at the real path it succeeds with the wrong sources.
- The same goes for gradle, bazel and kotlin daemons and for docker bind mounts. The doc
  (view.rs:396-401) names only containers.
- 0.64.0 had none of this.

M4. None of the refusals is tested.
- No unit or integration test covers the `root_binds` refusals (mod.rs:2183-2230): not below a
  same-path root, PATH and DIR holding one another, DIR missing, no same-path workspace, no tree
  view.
- Nor is the client's "hold one another" fallback tested (client.rs:2330-2344), nor the
  "empty command" old-daemon answer (client.rs:2375-2377). Only the "no tree view" answer is
  checked (queue.rs, first test).
- The binding tests return as passed when bwrap cannot make a namespace (queue.rs:66).
- CI is such a place: .github/workflows/gate.yml:17 runs on ubuntu-latest, and line 56 installs
  no bubblewrap. So nothing of the new path runs in CI.

## Low

L1. The fallback holds for "no" and for an old daemon. The client takes any exit other than 0
as no: "empty command", no answer, a proxy error (client.rs:2018-2033, 2350-2385). Gaps:
- `bind_ask` carries no paths (proto.rs:111-119). The node says yes, then refuses the job with
  exit 2 after the sync when DIR or PATH is not below its `--same-path-root`
  (mod.rs:2247, 2292-2295). The client only checks DIR against its own
  `SLOT_REMOTE_SAME_PATH_ROOT`, by default `$HOME` (client.rs:1041-1046). 0.64.0 queued and ran
  such a job.
- A daemon replaced between the question and the job: a 0.64.0 daemon ignores `bound` and runs
  on PATH's own files (proto.rs:103-108 says so). A new daemon without a tree view refuses the
  job loudly (mod.rs:2193-2198).

L2. The path checks are lexical only. `plain` refuses `.` and `..` (same_path.rs:101-105), and
`starts_with` compares whole components, so a name that is a prefix of another root does not
pass (mod.rs:2143, 2211). Not checked:
- Symbolic links on PATH or DIR (mod.rs:2196-2228). `is_dir` (2219), `create_dir_all` (3023)
  and bwrap all follow them.
- That PATH is in `extra_trees`.
- That PATH and DIR are apart from the job's own tree, its target directory and the other binds.
- That DIR is a tree this client synced. Any directory under the root can be bound, for example
  another workspace's tree.

All of this stays confined to the job's namespace, plus empty directories on the host. It gives
nothing a tree-view job cannot already do. That holds only through the CLI conflict at
cli.rs:418; a runtime refusal in `root_binds` when `cfg.sandbox` is set would keep it true if
that conflict ever goes.

L3. What is left behind:
- Mounts: none outside the job. bwrap keeps them in the job's private namespace, and
  killpg ends the group (mod.rs:3222-3226). A job process that calls setsid can keep the
  namespace alive, as for view jobs today.
- `create_dir_all(&b.at)` leaves an empty PATH directory on the host (mod.rs:3021-3024).
- Each worktree used as DIR leaves a full copy on the node. It is evicted only by the cache
  limits, and the defaults are `--cache-idle off` (cli.rs:345) and budget 0.
- A job refused after its sync leaves its DIR copy.

L4. git in a bound root fails.
- DIR's sync now has top == at, so `--exclude=/.git/` keeps the worktree's `.git` file
  (sync.rs:1976-1980). Its git directories are not synced (client.rs:2163).
- In the namespace PATH/.git is that file, and it points to `PATH/.git/worktrees/<name>`, which
  is no directory there.
- 0.64.0 kept the node's PATH/.git. A build script that runs git in the root breaks. The
  `SLOT_GIT_ROOT_*` variables stay right.

L5. Present in 0.64.0 one job at a time, now also concurrent: a bound job and a plain job of one
consumer share its target directory, with the same source paths and different contents.
Cargo's mtime freshness can then reuse an artifact compiled from the other set of sources.

## Answers to the brief

- **A bind outside the same-path roots or over a system path:** lexically no. Through a symbolic
  link yes, but only inside the job's own namespace (L2).
- **Over the daemon's state, another job's tree or another workspace's root:** only in the job's
  own view, and the job could already write there.
- **Crafted paths:** `..` and name prefixes are refused. Symbolic links and overlaps with the
  job's tree, its target directory or other binds are not checked (L2).
- **Sharing:** DIR's copy is shared with, and overwritten by, any job on this machine whose tree
  or root is DIR (M2). Across client machines and users the copy is keyed by absolute path
  alone, as for every same-path tree before this change.
- **Visibility:** no other job sees the bind (a private mount namespace). It does not outlive the
  job's processes (L3).
- **Fallback:** holds for "no" and for an old daemon. It does not hold for a path refusal after
  the sync (L1).
- **Tests:** no refusal is covered, and CI skips the binding tests (M4).

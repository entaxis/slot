---
name: building
description: Run builds, tests and lints through the shared slot pool so parallel agent sessions do not oversubscribe the machine — prefix the command with `slot`, check the daemon, read queue wait in the live view, use `--local` or a build server, build across repositories with `--root`, run a test that needs a GPU with `--needs gpu`. Use when `slot` is on `PATH` and a session is about to run a compiling or test command (`cargo build`, `cargo test`, `cargo clippy`, `go test`, `make`, `task check`, `npx vitest`, `npx playwright test`), when a Bash command was refused with a line starting `slot:`, when a build seems to hang with no output, when a build reads a second repository or worktree, when the user asks why builds are slow or queued, which sessions build outside the pool, or mentions slot, `SLOT_HOST`, the headroom or the slot web view. Not for installing slot, which is `slot:init`.
---

# Building through slot

`slot <command…>` hands the command to the slot daemon, which queues it until enough slots are
free, runs it in the same directory with the same environment, streams its output back and exits
with its exit code. Every build that goes through the daemon draws from one GNU-make jobserver, so
cargo, rustc and make in all sessions share one pool of slots and the machine is never
oversubscribed.

## Before the first build of a session

Run `command -v slot`. Nothing: build without the prefix, and name `slot:init` if the user wants
the shared pool. Then check the daemon:

```bash
curl -fsS http://127.0.0.1:7411/api/state
```

JSON with `tokens` (pool size), `free`, `active` and `done` means it runs. If it does not answer,
`slot` waits up to 60 s for the socket, then exits with 125 and does not run the command
(`slot: no daemon answered within 60s …`). Tell the user once, and do not start a daemon from the
session; `slot:init` sets one up. `slot --local <command>` runs one command without the pool.

## Which commands get the prefix

Prefix every command that compiles or runs tests, at the outermost level: `slot task check`, not
a `task check` whose recipe calls `slot cargo …`. A `slot` call inside a job that already runs
through slot (`SLOT_JOB` is set) runs its command directly on the outer job's slots and queues
nothing, so a script or Taskfile that prefixes its own builds is safe to run through slot too.

A script that measures, profiles, probes, watches or waits gets no prefix: it would hold a slot
for its whole run while it compiles and tests nothing, and the builds behind it wait. The same
holds for a script that mixes builds with sleeping or waiting: start it without the prefix and
prefix the build and test commands inside it, so a slot is held only while one of them runs.

| command | how it shares the pool |
|---|---|
| `slot cargo test -p foo`, `slot cargo build`, `slot cargo clippy` | cargo and rustc draw their parallelism from the pool |
| `slot go test ./...` | holds a fixed share (4 slots by default), and go's `-p` is set to match |
| `slot task check`, `slot make` | the wrapper holds one slot and passes the pool down; cargo and make inside share it |
| `slot yarn vitest run --maxWorkers=4`, `slot npx playwright test --workers=2` | holds one slot per worker; always pass the worker flag, since without it the runner starts about one worker per core while holding 4 slots |
| `slot ignite test a.ignite --jobs 4`, `slot ignite build a.ignite` | test and conformance hold one slot per `--jobs` (4 without the flag); build holds one, and the Rust target's cargo shares the pool |
| `slot pnpm build`, `slot npx tsc --noEmit`, `slot scripts/zig.sh build`, `slot pytest -q` | holds one slot |
| anything else | holds one slot |
| `slot --tokens 4 ./build.sh` for a script that starts `docker run --cpus 4` | holds the 4 slots named, capped at the slots in circulation; use it for any command whose CPUs the daemon cannot see |
| `slot --needs gpu cargo test -p render` (or `SLOT_NEEDS=gpu`, or `[needs]` in `.slot.toml`) for a test that runs on the GPU | runs only where the device is: this host when it has one, else a build node that advertises one, never a node without it; it holds the GPU while it runs, so a second GPU job waits (`waiting: device gpu: in use by job N`). Not `--here`: that is for a step that needs this host's credentials |
| `slot --priority low cargo build --release` (or `SLOT_PRIORITY=low`) | queues behind `normal` and `high` jobs (`high` goes first, `urgent` is for repairing the pool and may use held-back slots); a rule from `slot priority set <repo> <level>` wins, and after 30 min of waiting any job counts as `high` |

Test binaries in rust, go and wrapper jobs get `RUST_TEST_THREADS`, `NEXTEST_TEST_THREADS` and
`GOMAXPROCS` from the daemon (a quarter of the pool; go jobs their slot count). Set them yourself
only when a suite needs a specific value; yours is kept. A job that runs on a build node gets its
width instead: the node's free cores at its start, split over the jobs started with it, also as
`SLOT_WIDTH` for a Playwright or Vitest config; a lower count you set is raised to it there.

`cargo run` and `cargo rustc` compile too. For `cargo run`, build with `slot cargo build --bin
<bin>` and run `./target/debug/<bin>` yourself, so no slot is held while the program runs.

Leave out commands that do not build: `git`, `cargo fmt`, `cargo metadata`, `cargo clean`,
editors and rust-analyzer (`slot cargo clean` runs here too and cleans this machine's
`target/`). When the command's own name is a slot subcommand (`serve`, `proxy`, `run`,
`status`, `headroom`, `sessions`, `usage`, `priority`, `hook`), use `slot run <command…>`.

The job's standard input is empty: an interactive command (a prompt, a REPL) does not work through
slot. Interrupting `slot` (Ctrl-C, a tool timeout, killing it) cancels the job, kills its process
group and returns its slots. From another shell, `slot cancel` lists the queued and running jobs,
here and on build nodes, each with the call that cancels it; `slot cancel <id>` takes any id
`slot status` lists, a build node's job included; `slot cancel --session` cancels every job of
this session, `slot cancel --tree <dir>` every job of a worktree.

## Waiting and reading the queue

A job that has to wait prints one line on stderr before it starts:
`slot: job N queued for K slot(s): F free, A request(s) ahead`. At 1, 3, 7 and 15 minutes in
the queue and every 10 minutes after that it prints
`slot: job N still queued after Mm SSs: place P of Q, F slot(s) free`. Until its output begins it
is waiting, not hung. Queue wait
adds to the wall time: give a build through slot the same generous timeout as a long build, or run
it in the background. To see where it stands, run `slot status` (the pool and every queued and
running job, one line each), open <http://127.0.0.1:7411/> (live timeline, slot usage, cores per
toolchain, each job's output), or read the state:

```bash
curl -fsS http://127.0.0.1:7411/api/state
```

Each job in `active` has `state` (`queued` or `running`), `argv`, `repo`, `tokens` (slots held),
`enqueued_ms` and `started_ms`; wait is `started_ms - enqueued_ms`, and a queued job has
`started_ms` 0. Finished jobs in `done` also carry `exit`, `cpu_s` and `peak_rss`. Report a long
wait with the jobs ahead of it; do not work around it.

A pool may end a job that runs longer than a limit (`slot status` shows `run-time limit` in its
header when one is set; the wait in the queue does not count). The job's client then prints one
line and exits 124. A job that needs longer names its time itself: `slot --timeout 30m cargo
test`, or `SLOT_TIMEOUT=30m` in front of a command the shim wraps, up to the most the pool allows.
A `timeout` wrapped around the command extends nothing. Do not start a job that was ended at its
limit again unchanged: make it shorter, split it, or name its time.

A pool may give every job a bound of its own on build processes (`slot status` shows `at most N
build processes per job` in its header). The job then has `CARGO_BUILD_JOBS` and `MAKEFLAGS=-j`
set by the daemon. Do not override them, and do not pass `-j` yourself.

A job may wait for memory: ``waiting: … the job needs about 59.2 GB (p90 of 20 runs of `task
gate` in cir) and 4.0 GB stays free``. The figure comes from the command's earlier runs. When a
change made the command need far less, `slot history reset --repo cir -- task gate` (with
`--node <node>` for a build node's daemon) drops those runs and the job is estimated again at
once. Do not reset a history only to get a job through: the figure is what its runs took.

A pool may hold the start of a queued job while its own jobs and the compile cache use many CPUs
(`slot status` shows `starts held while the pool and the compile cache use more than N CPUs` in its header, and the
job's line says `host busy: pool … + compile cache … of … CPUs, mark …`). The job starts when
the pool has room, after 10 minutes at the latest. It is waiting, not hung: do not cancel it and
start it again, and do not run it outside the pool.

## A refused command

In Claude Code the plugin's `PreToolUse` hook refuses a Bash command that compiles or runs tests
outside the pool, with one line on stderr:

```text
slot: `npx vitest run` compiles or runs tests outside the shared build pool. Run `slot npx vitest run --maxWorkers=4` instead (the job holds one slot per worker, so name the worker count).
```

Run the command it names. It refuses `cargo` build, check, test, clippy, doc, bench, nextest and
install subcommands and `go build`, `test`, `vet`, `install` (unless the PATH shim already sends
them through slot), `make -j…`, `make` and `task` targets named like a build (`check`, `test`,
`build`, `lint`, `gate`, `verify`, `generate`, `all`; not `deploy`, `dev`, `up`, `watch`), `npm test`, `yarn test`, `pnpm
test`, and vitest, jest and `playwright test` through npx, bunx, yarn, pnpm or `node_modules/.bin`;
`tsc`, `vue-tsc`, `eslint`, and `vite`/`docusaurus`/`webpack`/`next` `build`; package.json scripts
named like a build (`pnpm build`, `yarn typecheck`, `npm run test:unit`, not `dev` or `*:watch`);
`node --test` and `node <script> gate|test|check|…`; `zig build|test` (also `scripts/zig.sh`);
`pytest` and `python -m pytest`; `mvn`/`gradle` goals that compile or test; `ignite
build|test|conformance` unless the PATH shim covers it.
It looks into `bash -c '…'`, `sh -euc '…'`, `eval '…'` and every part of `a && b; c | d`, behind
`if`, `while`, `until`, `for … do`, `!` and `{`, and behind `env -u FOO` and `timeout -k 5 60`,
and ignores quoted text, comments and heredoc bodies. `slot …`, `SLOT_SHIM_OFF=1 …`, a task runner behind
`SLOT_ORCHESTRATOR=1` (a gate whose steps each call `slot`; the shims stay on) and every
command inside a slot job (`SLOT_JOB` set) pass. The user sets `SLOT_HOOK=warn` (advice as
context, nothing refused) or `SLOT_HOOK=off`; a session never sets it to get around a refusal.

## The warden

`slot sessions` lists the agent sessions that build outside the pool: cores outside slot averaged
over the last 60 s of the daemon's history, and the commands running outside it now, by pid.
`/slot:warden` starts the slot-warden role on it. When the host exposes subagents, delegate to the
`slot-warden` agent; otherwise run [references/slot-warden.md](references/slot-warden.md)
directly. It reports, and in nudge mode asks each session to rerun through slot; it never kills a
process or edits another session's files.

## `--local`

`slot --local <command…>` runs the command here without the daemon and without the pool. Use it
only for what the pool cannot run: a test that needs a local service in remote mode (below), or to
check whether a failure comes from slot itself. Never use it to skip the queue.

## Remote mode

When `SLOT_HOST` names a build server, `slot` syncs the repository to it with `rsync` (without
`.git`, `target` and cargo build directories, and by default without what git ignores, by git's own rules (`!` lines apply, a tracked file is always sent);
`SLOT_SYNC_IGNORED=1` sends those too, and the node wrapper sets it; uncommitted changes are included), runs the command
there through `ssh <host> slot proxy` and rewrites the server's paths in the output to the local
ones. A job that cannot start on the server does not run: `slot` says why in one line and exits
with 3. It runs on this machine's daemon instead only when the caller set
`SLOT_REMOTE_FALLBACK=local`.

- A job whose caller named its node (`SLOT_NODE=<node> slot …`) runs on that node or nowhere,
  whatever `SLOT_REMOTE_FALLBACK` says. Exit 2 and one line that starts `slot: SLOT_NODE names
  <node>`: the job does not go to a node (the tree may not leave, `.slot.toml` lists the command
  as local, `--needs`, no route was read), or the route in the environment (`SLOT_HOST`,
  `SLOT_SSH`, `SLOT_REMOTE`) is not that node's by the host configuration file; the line names
  the way on, `eval "$(SLOT_NODE=<node> slot nodes route)"` where the file has the node. Exit 3:
  its start on the node failed. `--here` still keeps such a job on this machine.
- A `Cargo.lock` with a git dependency that is out of date against its manifest, in the tree or
  in a root the job names, ends every remote job that may not update it (`slot task …`, `slot
  cargo … --locked`) with exit 2 and one line that names the file and the command that brings
  it up to date: `slot cargo fetch` in its directory, run by the owner of that checkout. The
  job ran nowhere, with one exception: a job whose caller named no node and that this machine's
  daemon handed to a node is queued on this machine again and runs there (`slot: node <node>
  did not run job <id> (exit 3); queued here again`). A warm-up the daemon handed on is not
  queued again and builds nowhere.

- Only the toolchain's own variables (for cargo: `CARGO_*` except `CARGO_TARGET_DIR`,
  `CARGO_HOME` and `CARGO_BUILD_JOBS`, plus `RUSTFLAGS` and the like) and the names listed in
  `SLOT_ENV` (comma separated) reach the server. Credentials never do; do not add them to
  `SLOT_ENV`.
- Build output stays on the server: `slot cargo build` leaves no binary in the local `target/`.
  For a binary you will run here, build it on the server and copy it back with `--fetch`:
  `slot --fetch target/release/<bin> cargo build --release --bin <bin>`, then run
  `./target/release/<bin>`. Do not build it with `slot --local`: that leaves the server idle.
- Jobs from one tree share one target directory on the server and run one after the other, and
  `--fetch` writes every job's output to the same path in that tree: parallel agents need one
  worktree each.
- Tests that need docker, a database, a kind cluster or a port on this machine fail on the server;
  run those with `slot --local`.
- A test that needs a device (a GPU for Vulkan) gets `slot --needs gpu`: the job then goes to
  this machine's daemon whatever `SLOT_HOST` says, and runs here or on a node that has the
  device. A job that needs a device no host has is refused with exit 2 and runs nowhere.

## Building across repositories

A job's workspace is one root or several: the repository of the working directory, plus every
directory named with `--root` (repeatable, relative to the working directory) and in `roots` of the
repository's `.slot.toml`, plus the roots each root's own `.slot.toml` names, transitively (once
each; the job stays the working directory's for usage and priority, so start it in your own tree
and name the other one with `--root`). Every root is synced to the node at its own path, by the
same sync and the same rules (`.gitignore`, no `target/`, the deny and allow lists, what comes
back after the job); with one root it is the plain case. So a build that reads another checkout
works as it does here:

```sh
slot --root ../connectors cargo test -p consumer
slot --root "$OTHER_WORKTREE" task check
```

To check against another branch of a root for one job, without editing `.slot.toml`, give the
root the files of a worktree: `slot --root-from ../cir=<cir worktree> task check`. The node
holds the worktree's files at `../cir`, the record names both (`root_from`), and a job that
would run on this host instead does not run (exit 2). While another job of this host holds
`../cir` on the node with other files, the job waits in the queue before its sync
(`slot: queued: root … holds the files of … for the job of pid …`), and so does a plain job
behind a `--root-from` job; it is not stuck, it starts when that job ended.

A root that is refused (deny list, a remote the allow list does not name) keeps the job on this
host with that reason; a `--root` that does not exist ends the call with exit 2. Roots keep their
paths only in same-path mode, which every job handed to a node uses. A root inside another root
(a tool checkout in the repository) is not synced on its own: it goes with the outer root's sync
and rules, and `slot: root … is not synced on its own` says so.

A node job gets `SLOT_GIT_HEAD`, `SLOT_GIT_DIRTY` and `SLOT_GIT_BRANCH` of the job's tree, and
`SLOT_GIT_TOPLEVEL`, that tree's root on the node. A checkout nested in the tree gets the same
values: a build script there uses them only when `git rev-parse --show-toplevel` prints
`SLOT_GIT_TOPLEVEL` or fails. Each other root gets its own: `SLOT_GIT_ROOT_<n>_TOPLEVEL` (its
path in the job), `_HEAD`, `_DIRTY` and `_BRANCH`, `n` from 1 in the order of the record's
`extra_trees`; a build in a root takes the `n` whose `TOPLEVEL` holds its directory.

Never mirror, copy or symlink one repository into another (a `consumers/<id>/` copy, an rsync
of a worktree into the tree) to make slot sync it, and never write a wrapper around slot for
that: name the other tree as a root. A copy is scanned and synced again with every job, races
the jobs that run in it, and comes back with the return sync.

## Never

- Never set `CARGO_BUILD_JOBS`, `-j`, `--jobs`, `MAKEFLAGS` or `CARGO_MAKEFLAGS` yourself, and never
  wrap a build in a `flock` slot file: the pool replaces them, and the daemon drops those variables
  anyway.
- Never start, stop or restart the daemon as part of a build; it serves every session on the
  machine. Upgrading it is `slot:upgrade`.
- Never put credentials into `SLOT_ENV`.
- Never mirror one repository into another to make slot sync it; name it with `--root`
  ([Building across repositories](#building-across-repositories)).

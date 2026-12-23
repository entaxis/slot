---
title: Agent integration
description: Make coding agents run their builds through slot with one line in a repository's AGENTS.md.
---

# Agent integration

slot is meant for machines where several coding-agent sessions build at the same time. An agent
needs one instruction: prefix builds with `slot`. Nothing else in its workflow changes, because
output and exit code are those of the command.

## The AGENTS.md line

Add this to the repository's `AGENTS.md` (or the agent's global instructions, to cover every
repository on the machine):

```markdown
- Run every cargo, go and task build or test through the shared build pool by prefixing it with
  `slot`: `slot cargo test -p foo`, `slot go test ./...`, `slot task check`. `slot --local <command>`
  runs without the daemon; use it for tests that need local services (docker, databases, local ports).
```

What it achieves:

- Every build from every session waits for a slot in one queue, instead of each one starting a
  compiler per core.
- The web UI and the job log show which session started which build. The client sends the
  agent's session id when it runs inside a Claude Code session (`CLAUDE_CODE_SESSION_ID`).
- If the daemon is down, builds still run locally, with one line on stderr.

## Make it the default: the PATH shim

An instruction depends on every agent following it. On a machine where every agent session should
build through slot, install the shim instead: [`contrib/slot-shim`](https://github.com/entaxis/slot/blob/main/contrib/slot-shim),
linked as `cargo`, `go`, `ignite` and `make` in a directory that agent shells put first on `PATH`.

```sh
d=~/.local/share/slot
mkdir -p "$d/shims"
curl -fsSL -o "$d/slot-shim" https://raw.githubusercontent.com/entaxis/slot/main/contrib/slot-shim
chmod +x "$d/slot-shim"
ln -sfn ../slot-shim "$d/shims/cargo"
ln -sfn ../slot-shim "$d/shims/go"
ln -sfn ../slot-shim "$d/shims/ignite"
ln -sfn ../slot-shim "$d/shims/make"   # optional: every make call
```

Then put `$d/shims` first on `PATH` for agent shells only. For Claude Code, which sets
`CLAUDECODE=1` in its shells, in `~/.zshenv`:

```sh
if [[ -n $CLAUDECODE && -d $HOME/.local/share/slot/shims ]]; then
  path=($HOME/.local/share/slot/shims ${path:#$HOME/.local/share/slot/shims})
  export PATH
fi
```

A Claude Code `SessionStart` hook that appends the same `PATH` line to `$CLAUDE_ENV_FILE` does it
for every shell, bash or zsh.

What the shim sends through slot:

- Every `cargo` subcommand that can compile: `build`, `check`, `test`, `clippy`, `nextest`,
  `run`, aliases such as `cargo xtask` and external subcommands; global flags such as `+nightly`
  or `--locked` before the subcommand are skipped when finding it. These run directly because
  they compile nothing: `fmt`, `metadata`, `locate-project`, `pkgid`, `search`, `login`,
  `logout`, `owner`, `yank`, `version`, `help`, `tree`, `update`, `generate-lockfile`, `fetch`,
  `vendor`, `new`, `init`, `add`, `remove`, `clean`, `config`, `read-manifest`,
  `verify-project`, `report`, `info`, and `mutants` (whose own builds start cargo by path).
- `go build`, `test`, `vet`, `install`.
- `ignite build`, `test`, `conformance`.
- `make`, every target, when linked as `make`.

`slot cargo clean` and `slot go clean`, written with `slot` in front, also run here and are no
job: they delete this machine's build output, and on a build node they would clean the node's
copy and leave the local `target/`. `slot sh -c 'cargo clean'` is a job: sent to a node, it cleans
the tree's build directory there.

Everything else runs directly: `go run`, `go mod`, `ignite check`, `ignite run`. A
command inside a slot job (`SLOT_JOB` set) runs directly, so `slot task check` does not queue its
cargo calls a second time. The one exception is `cargo install --git`: the shim hands it to
`slot`, which runs it in the job, directly too, with the checkout's own git settings for its fetch
([`cargo install --git`](remote-builds.md#cargo-install---git)). On a build node with a
[tree view](remote-builds.md#one-path-for-every-tree-of-a-repository) such a cargo call builds at
the tree's real path, and a cargo call the shim sends builds in the view, into `.slot-view` in the
tree's target directory: neither runs a test binary the other compiled. `SLOT_SHIM_OFF=1` runs
one command outside the pool. Without `slot` on `PATH` the shim runs the real command.

## Build nodes: the node-mode wrapper

On a workstation whose jobs run on [build nodes](remote-builds.md), a wrapper goes in the same
shims directory as `slot`, ahead of the real binary in `~/.local/bin`:
[`contrib/slot-wrapper`](https://github.com/entaxis/slot/blob/main/contrib/slot-wrapper), with
its helpers `tree-cd.sh`, `env-names.sh` and `refusal-log.sh` in `~/.local/share/slot/`.
`task node-wrapper` installs all four from a checkout. Node mode is on while
`~/.config/slot/remote-node.env` exists; without it every call goes to the real `slot` unchanged.

- A job goes to the node `slot nodes route <dir>` names for its repository: of the nodes that
  take it, the one that holds the newest build of its tree, else the one with the most free
  share. While it waits on a node without room it moves to one with room before it starts,
  unless it waits on its tree's node and its expected wait there is shorter than a cold build
  ([placement](remote-builds.md#placement-over-several-nodes)).
  There is no default node: a repository the registry routes nowhere is refused with exit 3,
  and the job did not run.
- `~/.config/slot/node-hold.<node>` holds the jobs of that node and `~/.config/slot/node-hold`
  those of every node: they wait (`slot: waiting for <node>: <reason>`, listed at the end of
  `slot status`) and never run here instead; a held node past its lease end refuses them with
  exit 3.
- A job waits while the rust, go or node toolchain its tree uses differs on the node (the
  manifests of `contrib/node/toolchains-refresh.sh`), at most `SLOT_PARITY_WAIT_S` (300 s), then
  exit 3.
- Refused with exit 3, and one line in `~/.local/state/slot/refusals.log`: a compile under
  `~/.cache`, `--here` for a compile, and a script under the session scratch directory run on a
  tree outside it.
- `--here` keeps a step that needs this machine's credentials in its pool; `--local` runs a job
  here. `--needs gpu` (or `SLOT_NEEDS`) sends a job that needs a device to this machine's
  daemon, which runs it where the device is, here or on a node that has it
  ([Jobs that need a device](remote-builds.md#jobs-that-need-a-device)). Jobs under `~/.cache`, trees listed in `~/.config/slot/remote-deny` and the home
  directory run here.
- A `--manifest-path` in another checkout moves the job to that checkout's tree; the job's
  variables go along (`SLOT_ENV`) except this session's and credential-like ones; the return
  sync stays on unless the caller set `SLOT_RETURN_SYNC=0`.

The sync itself is the client's: what is sent, the upload slots and cap, and which files it
deletes while another job of the tree runs. The wrapper sets `SLOT_SYNC_IGNORED=1` (a caller's
`0` wins), so a node gets what git ignores too and only cargo build directories stay here. No
`rsync` wrapper goes on `PATH`.

## Builds in a sandbox: the gate

An agent in a sandbox that refuses `socket(AF_UNIX)` and has no network cannot reach the daemon,
so `slot` would run its builds outside the pool. If the sandbox can open FIFOs in a directory it
shares with the host at the same path, the gate brings it into the pool while the build keeps
running in the sandbox:

```sh
slot gate --dir /path/the/sandbox/sees/slot-gate
```

The directory must be on the filesystem of the daemon's state directory: the gate hard-links the
pool's jobserver FIFO into it. In the sandbox, set `SLOT_GATE` to the directory and put `slot` and
the shim on `PATH`; `slot <command…>` then queues through the gate's FIFOs, waits for its slots,
and runs the command itself with `MAKEFLAGS` and `CARGO_MAKEFLAGS` pointed at the linked FIFO.
On the host the daemon runs only `slot hold`, which keeps the job's slots until the sandboxed
command exits and then exits with its code; nothing of the command runs on the host. `slot hold`
starts with the host's own variables, and the command gets those of the sandbox and the pool.
The gate and `slot hold` use the files slot makes in the directory the gate opened; after you
replace the directory, restart the gate. A cancelled
job ends the command in the sandbox; a client that dies frees its slots. Without a gate serving
the directory, the command runs in the sandbox outside the pool, with one line on stderr.
[`contrib/slot-gate.service`](https://github.com/entaxis/slot/blob/main/contrib/slot-gate.service)
runs the gate as a user service; it reads `SLOT_GATE_DIRS=<dir>[:<dir>…]` from
`~/.config/slot/gate.env`.

## Claude Code: refuse builds outside the pool

The shim covers `cargo`, `go` and `ignite`. For everything else the
[Claude Code plugin](claude-code-plugin.md) adds a `PreToolUse` hook that refuses a build
command outside the pool and names the `slot` command to run instead, and `slot sessions` with the
`slot-warden` agent to find sessions that still build outside it. The hook refuses:

- `task` and `make` targets whose name says build, check, test, lint, gate and the like;
- vitest, jest and `playwright test`, and the TypeScript and lint tools `tsc`, `vue-tsc` and
  `eslint`; `vite`, `docusaurus`, `webpack`, `next`, `nuxt`, `astro`, `rollup` and `esbuild` with
  `build`;
- package.json scripts run through npm, yarn or pnpm whose name says build, test, typecheck,
  lint, check, e2e or gate (`pnpm build`, `npm run test:unit`), and `node --test`, or a repository
  script called with such a subcommand (`node tools/ux.mjs gate`);
- `zig build`, `zig test`, `zig build-exe|lib|obj`, also behind a repository's `zig.sh`;
- `pytest` and `python -m pytest`;
- maven and gradle goals that compile or test (`mvn package`, `./gradlew test`);
- `ignite build|test|conformance` when the `ignite` shim is not installed;
- cargo subcommands that compile (`build`, `check`, `test`, `clippy`, `rustc`, `run` and the
  like) and `go build|test|vet|install` when the shim is not installed, or when the command names
  the tool by its path (`~/.cargo/bin/cargo build`), which the shim never sees. For `cargo run`
  it names `slot cargo build` with the same options, then the binary, so no slot is held while
  the program runs.

It lets a command through when it watches, serves or only prints (`--watch`, `serve`, `dev`,
`start`, `--version`). `docker build` and `helm template` are not refused:
[Toolchains outside the pool](#toolchains-outside-the-pool) says why.

## Toolchains outside the pool

Measured on one workstation shared by about 15 agent sessions, 2026-11-12 (11 h of census
samples and 10 h of agent shell commands):

- **docker and podman build** run in the container daemon, outside the job's process tree and
  cgroup, so slot could neither count nor cap them. 0.01 core-hours outside the pool in 11 h.
- **helm template and lint**: 0.05 core-hours, at most 0.6 cores at once.
- **valgrind** and other profilers measure a program's run time; queueing them changes nothing
  they measure, and a slot would only be held while they run.
- **bazel**: no call seen.

## Remove the old workarounds

Once builds go through slot, these are not needed and some are ignored:

- `CARGO_BUILD_JOBS=…` or `-j` set by hand. The daemon drops `CARGO_BUILD_JOBS`, `MAKEFLAGS`,
  `MFLAGS` and `CARGO_MAKEFLAGS` from the caller's environment.
- `flock` slot files around builds.
- Turning sccache off to reduce load (`RUSTC_WRAPPER=`). sccache's CPU time is attributed to the
  job that caused it.

## Taskfiles and other wrappers

`slot task check` holds one slot and passes the jobserver down, so cargo and make inside the task
share the pool. Wrapping the task is enough; the cargo calls inside it need no prefix.

A go command inside a wrapper is not capped, because go does not speak the jobserver protocol. If
a task runs large go builds, call `slot go …` inside the task instead.

## The rustc gate

The PATH shim sees only commands that start as `cargo`. A program that starts cargo by its full
path (an xtask binary, a script calling a toolchain's cargo) passes it by. Every compile cargo
makes passes its `rustc-wrapper`, so `contrib/rustc-gate` set there catches those too:

```toml
[build]
rustc-wrapper = "/path/to/rustc-gate"
```

The gate hands the compile to sccache when one of these holds, and refuses it with exit 3
otherwise:

- the compile runs inside a slot job (`SLOT_JOB` is set);
- it runs under `slot --local`;
- `SLOT_SHIM_OFF=1` is set, for one command outside the pool;
- `SLOT_EDITOR=1` is set: put it in the environment of an editor's rust-analyzer;
- the call compiles nothing (`-vV`, `--version`, `--print`), so `cargo metadata` and
  `cargo fmt` keep working.

The refusal names the crate and the replacement, `slot run -- <the cargo command>`.
`contrib/rustc-gate.test.sh` checks these cases and runs in `task check`. To remove the gate, set
`rustc-wrapper = "sccache"` again.

## What not to wrap

- **rust-analyzer and IDE checks.** They run cargo for metadata and `cargo check` on their own
  schedule. Put the shim on `PATH` for agent shells only, never for the editor.
- **Long-running processes.** A server, a watcher or `cargo run` of a daemon holds its slot for as
  long as it runs, and the pool ends it at its run-time limit. Build it through the shim
  (`cargo build`) and start the binary from `target/` without `slot`.

## Tests that need local services

Tests that need docker, a database or a port on localhost work through the local daemon, since
the job runs on the same machine. With a [remote server](remote-builds.md) they fail there. List
them in `.slot.toml` at the repository root, and they run on this machine's daemon while every
other build goes to the server:

```toml
local = ["cargo test -p integration", "go test ./e2e/..."]
```

Each entry is a command prefix: it matches when its words are the first words of the command, so
`cargo test -p integration -- --nocapture` matches and `cargo test -p integration2` does not. The
command still runs through the pool, and slot prints one line saying why it ran locally.

---
title: Getting started
description: Install slot, run the daemon as a systemd user service, and run a first build through it.
---

# Getting started

slot runs on Linux (x86_64 and aarch64). You install one binary, run it as a daemon, and prefix
build commands with `slot`.

## Install

### From a release archive

Each [release](https://github.com/entaxis/slot/releases) carries one archive per target,
`slot-<version>-<target>.tar.gz`, plus `SHA256SUMS`;
[which archive a host takes](#which-archive-a-host-takes) is below. An archive holds a directory
`slot-<version>-<target>/` with the `slot` binary, `LICENSE` and `README.md`. The binary
includes the web UI.

```console
version=0.65.4
target=x86_64-unknown-linux-gnu
base=https://github.com/entaxis/slot/releases/download/$version
curl -LO "$base/slot-$version-$target.tar.gz"
curl -LO "$base/SHA256SUMS"
sha256sum --check --ignore-missing SHA256SUMS
tar -xzf "slot-$version-$target.tar.gz"
install -D -m 0755 "slot-$version-$target/slot" ~/.local/bin/slot
```

The systemd unit below starts `~/.local/bin/slot`. If you install the binary elsewhere, change
`ExecStart` in the unit.

#### Which archive a host takes

| target | the binary | for a host with |
|---|---|---|
| `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` | loads the host's glibc | a glibc as new as Ubuntu 22.04's, or newer |
| `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` | static: loads no library | an older glibc, musl (Alpine) or no C library |

`uname -m` prints the CPU (`x86_64` or `aarch64`) and `ldd --version` the host's C library. A gnu
binary that asks for a newer glibc than the host has says `version 'GLIBC_…' not found`; the musl
binary of the same release runs there. Where a gnu binary runs, take it: with musl's allocator
the daemon is slower (a burst of 400 jobs on 16 slots ended at 75 jobs a second, against 86 for
the gnu build). The musl archives are in every release from 0.40.0 on.

### With cargo

Rust 1.89 or newer:

```console
cargo install --locked --root ~/.local --git https://github.com/entaxis/slot b10x-slot-cli
```

This installs `slot` into `~/.local/bin`, where the systemd unit looks for it. The web UI is built separately and is not in the
repository, so a binary installed this way serves a placeholder page instead of the UI. To get
the UI from source, clone the repository and run `task install`, which builds the UI with pnpm
and then installs the binary.

## Run the daemon

`slot serve` runs the daemon in the foreground. To run it as a systemd user service, install the
unit from [`contrib/slot.service`](https://github.com/entaxis/slot/blob/main/contrib/slot.service):

```console
mkdir -p ~/.config/systemd/user
curl -L -o ~/.config/systemd/user/slot.service \
  https://raw.githubusercontent.com/entaxis/slot/main/contrib/slot.service
systemctl --user daemon-reload
systemctl --user enable --now slot.service
```

From a checkout of the repository, `task service` does the same.

The unit sets `PATH` to `~/.cargo/bin`, `~/.local/bin`, `~/go/bin` and the system directories.
Local builds run with the caller's environment; the unit's `PATH` matters when the daemon serves
[remote clients](remote-builds.md).

By default the daemon:

- creates one slot per CPU (`--tokens`),
- listens on `$XDG_RUNTIME_DIR/slot.sock`, or `/run/user/<uid>/slot.sock` when the variable is unset (`--socket`, or `SLOT_SOCKET`),
- keeps its jobserver FIFO and job log in `$XDG_STATE_HOME/slot`, or `~/.local/state/slot`
  (`--state-dir`),
- serves the web UI on `127.0.0.1:7411` (`--http`, `off` disables it).

Open <http://127.0.0.1:7411/> to see the live view. All options are in the
[CLI reference](reference/cli.md#slot-serve).

## Run a build

Prefix the command with `slot`:

```console
slot cargo test -p foo
slot go test ./...
slot task check
```

The command runs in the current directory with the current environment, except for the variables
that would bypass the pool (`MAKEFLAGS`, `MFLAGS`, `CARGO_MAKEFLAGS`, `CARGO_BUILD_JOBS`), which
the daemon drops. stdout and stderr stream back as the command writes them, and `slot` exits with
the command's exit code.

When a job waited two seconds or more for a slot, `slot` prints one line on stderr after it ends:

```text
slot: job 3 waited 5s for a build slot, ran 0s
```

Ctrl-C, SIGTERM or SIGHUP (from `timeout`, for example) cancels the job and `slot` exits with
128 + the signal: the daemon kills the job's process group and returns its slots to the pool. The
job is not sent again. From another shell, `slot cancel 3` does the same for job 3, if
you submitted it; the job's own `slot` exits with 130. `slot cancel` with no id lists the jobs
with the call that cancels each; `--tree <dir>` and `--session` cancel every job of a directory
or of an agent session, and `--node <name>` a job a build node runs
([Remote builds](remote-builds.md#hand-queued-jobs-to-a-node)).

A command that is not on `PATH` is refused before it is queued:
`slot: cancle: not found in PATH; not queued`, exit 127.

`slot status` lists the pool and every queued and running job:

```text
20 slots, 4 free, 3 running, 1 queued
#318   queued  rust       1 slot(s)      12s  webshop  cargo test -p api
#316   running go         4 slot(s)   2m05s  payments-api  go test ./...
```

If the command's name is also a slot subcommand (`serve`, `proxy`, `run`, `status`, `headroom`,
`sessions`, `hook`), use
`slot run`:

```console
slot run serve --port 8080
```

## When the daemon is not running

If `slot` cannot reach the daemon, it waits up to 60 s for the socket, as during a restart, and
then exits with 125 without running the command:

```text
slot: daemon unreachable (connect <socket>: No such file or directory (os error 2)); waiting up to 60s for it
slot: no daemon answered within 60s (…); the command did not run. `slot --local …` or SLOT_LOCAL_FALLBACK=1 runs it outside the pool
```

Before 0.25.2 it ran the command at once outside the pool and exited with its code, so a build
that should have queued ran unrecorded. `SLOT_LOCAL_FALLBACK=1` brings that back: with no daemon
answering, the command runs here at once. To skip the daemon on purpose, use `--local`:

```console
slot --local cargo build
```

## Upgrade

Install the new binary over the old one, then reload the service:

```console
install -m 0755 "slot-$version-$target/slot" ~/.local/bin/slot.new
mv ~/.local/bin/slot.new ~/.local/bin/slot
systemctl --user reload slot
```

Reload sends SIGHUP. From 0.11.0 on, the daemon replaces itself with the new binary at once, same
process id, and hands it every job: running jobs keep their processes, their slots and their
clients, whose output continues without a lost or repeated line; queued jobs keep their place
and their id. A job a client sent to a build node itself (`SLOT_HOST`), which the daemon only
shows, keeps its row, its id and its client's connection, and ends with its exit code. The
journal says `slot: handing N running and M queued job(s), K remote job(s) shown here (ids) …`
and then `slot: took over …`. A shown job the new binary cannot follow is named in a line
`slot: handover: remote job <id> … not followed: …` and ends as cancelled. The output a job
printed before the switch is not shown again in the web UI; the client has all of it.

The handover needs the new binary to be 0.11.0 or later. With an older one, or
`--handover false`, the daemon replaces itself at the first moment no job runs. To reach that
moment it holds admission: for up to 60 s no new job starts while the running ones finish. If a
job still runs after 60 s, jobs start again, and the next hold begins when every running job is
expected to end within 60 s (the 90th percentile of its last runs of the same command in the
same repository, at least 3) or when none runs. `--upgrade-hold` sets the 60 s; 0 never holds.
Until the switch, `slot status` and the header of the web view show a line starting `upgrade pending:`. Upgrading from a daemon
older than 0.11.0 goes this way once, since the running daemon decides.

Without a handover, a queued job's connection closes when the daemon replaces itself. Its client prints
`slot: daemon upgrading, resubmitting job`, waits for the new daemon's socket (up to 10 minutes,
checking every 0.5 s) and sends the same command again, once. A job whose command had started is
not sent again: the client reports `slot: connection to daemon lost` and exits with 3. Clients
older than 0.3.1 do not resubmit; their queued jobs fail with that message.

`systemctl --user restart slot` stops at once instead: the socket disappears, new `slot` calls
run locally outside the pool, and the stop waits for the longest running job. Use it only when
the unit file changed.

## Next

- [How it works](how-it-works.md): the pool, the queue, the job log and the web UI.
- [Agent integration](agent-integration.md): make coding agents use slot.
- [Claude Code plugin](claude-code-plugin.md): refuse builds outside the pool.
- [Remote builds](remote-builds.md): run builds on another machine.

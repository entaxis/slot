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

## A program orders a check

A program that can only open a TLS connection and send and receive octets can order a named check
on one commit of a tree and read the result with the job. The service is off unless the settings
file is there: `orders.toml` in slot's configuration directory (`$XDG_CONFIG_HOME/slot`, otherwise
`~/.config/slot`); `slot serve --orders-file` or `SLOT_ORDERS_FILE` names another file, `off` none.

```toml
listen = "127.0.0.1:7412"
certificate = "/etc/slot/orders/service.pem"
key = "/etc/slot/orders/service.key"
client_ca = "/etc/slot/orders/callers-ca.pem"
client_name = "checks.callers.example"
open_orders = 16
output_octets = 262144
kept_outputs = 256

[repository.app]
trees = "/srv/trees/app"

[repository.app.check.clippy]
argv = ["cargo", "clippy", "--workspace", "--locked", "--", "-D", "warnings"]
sandbox = true
env = ["PATH", "HOME"]
timeout = "45m"
priority = "low"
```

- `listen` is a loopback address; any other is refused. The daemon says on its standard error
  where the service listens: `slot: orders: listening on 127.0.0.1:7412`. The service speaks
  TLS 1.3 alone, with the certificate chain and key of `certificate` and `key`. A caller shows a
  certificate that an authority of `client_ca` signed and that carries the DNS name `client_name`
  as its text. A wildcard stands for no name: a certificate that carries one is refused. Without
  such a certificate the handshake fails and the caller reads no line. The service has 16
  connections at a time, gives a handshake 10 s, waits 10 min for the line of an order and gives
  a caller 10 min to take an answer; after that it closes the connection.
- With port 0 in `listen` the system gives the service a free port, and that line is the only
  place that names it. It ends in the address of `listen` with the port the system gave:
  `127.0.0.1:<port>` for `listen = "127.0.0.1:0"`, `[::1]:<port>` for `listen = "[::1]:0"`. The
  system picks the port anew at each start and each reload of the daemon; the port of before is
  not kept. So a caller reads the address again after each of them and checks the service's
  certificate at every connection: at an address it kept from before another program may
  answer, and that check alone tells the caller so.
- The key file is refused unread when others than its owner and its group may read or write it,
  and when it is no regular file. The settings file and the file of `client_ca` are refused when
  others may write them, and when they are no regular files.
- `open_orders` is the number of orders for a check the daemon carries out at a time, the ones
  that wait for their tree among them; 16 without the key. One more is refused with
  `pool-cannot-take` and may be sent again.
- `output_octets` is the most the daemon keeps of the output of one check, in octets: 262144
  without the key, at least 1 and at most 16777216. `kept_outputs` is the number of outputs it
  keeps at a time: 256 without the key, at least 1. [The order `show`](#the-output-of-a-check)
  says what both do.
- A tree is a direct child of the folder `trees` of one repository, a real directory of the
  daemon's user. An order names it by the name of that directory.
- A check is a command (`argv`, started without a shell) and the names of the variables it takes
  over from the daemon's environment (`env`). It gets no other variable of the daemon. slot adds
  what it [sets in every job](reference/environment.md#set-in-every-job) of this machine:
  `SLOT_JOB`, `MAKEFLAGS` and `CARGO_MAKEFLAGS` with the pool's jobserver, `RUST_TEST_THREADS`,
  `NEXTEST_TEST_THREADS` and `GOMAXPROCS`, for a go command `GOFLAGS`, and under `slot serve
  --sandbox` `SLOT_SANDBOX` and `TMPDIR`. `timeout`, `priority` and `needs` are those of a job
  (`slot --timeout`, `--priority`, `--needs`).
- A check runs the commit's own code: its build scripts, its tests, whatever the command starts.
  So each check says `sandbox = true` or `sandbox = false`; the key has no default. `true` is for
  a daemon that [runs every job in a sandbox](remote-builds.md#run-every-job-in-a-sandbox): under
  a daemon without one the service stays off. A check in the sandbox writes its copy of the
  commit and no directory above it, also when the daemon's state directory lies in a git
  checkout. A process it left running has ended when the check is answered. A check whose
  sandbox does not start has no result: the order is refused with `service-failed`, and the
  daemon's standard error says why. With `HOME` in its `env`, a check in the sandbox can write
  cargo's download caches (`~/.cargo/registry`, `~/.cargo/git`). `false` lets the check run as
  the daemon's user where the daemon has no sandbox.
- With `slot serve --memory-max`, `systemd-run --user` starts the command of a check in its
  scope. It gets the daemon's `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS` to find the user
  bus; the command starts without them unless `env` names them.
- A settings file that does not load leaves the service off, and so does a `PATH` of the daemon
  with an entry that is no absolute path: git and the command of a check are found by it. The
  service needs git 2.45 or newer, the first that takes `GIT_NO_LAZY_FETCH`; with an older one it
  stays off. The daemon says why on its standard error (`slot: orders: …; no order is taken`) and
  runs builds as before.

An order is one JSON object on one line of at most 4096 octets with its line feed, and so is its
answer. The answer's fields come in one order and without a space. A longer line is answered with
`order-not-readable`, the last line of that connection: the service reads what the caller still
sends, for at most 10 min, drops it and closes.

```text
{"version":1,"order":"check","id":"c-7f3a","tree":"wt-1f2e3d4c5b6a","commit":"921c02b5673b6fad05031ec80548cdbb8ca9efbe","name":"clippy"}
{"version":1,"service":"slot","ok":true,"order":"check","id":"c-7f3a","state":"ended","job":1412,"commit":"921c02b5673b6fad05031ec80548cdbb8ca9efbe","changed_at_start":0,"changed_at_end":0,"exit":0}
```

- `id` is the caller's own: 1 to 64 of `a-z`, `0-9` and `-`, not starting with `-`. `tree` and
  `name` have the same form, and `commit` is the full commit, 40 or 64 of `0-9a-f`. A line with an
  unknown, a missing or a repeated field is refused.
- The check runs as a job of the pool: it queues, shows in `slot status` and the web view, and
  ends in the job log like any other. Its one answer is the result, sent when the check ended:
  the job, the commit, the changed files before and after the command, and the exit code (124
  over the run-time limit, 130 cancelled while it ran). The result stands for a command that
  started. A check whose program is not found is no job, and a job that ended before its command
  started has no result: no free file descriptor, no process, a launcher that is not found, a
  cancel in the queue. The order is then refused with `service-failed`, the daemon's standard
  error names the id and the reason, and the same order starts the check again. With `slot serve
  --memory-max` or `--sandbox` a launcher starts the command, and the exit code can be the
  launcher's.
- The check does not run in the tree. It runs in a copy of the commit under the daemon's state
  directory, one per tree, kept between checks and brought back to the commit before each: what
  the commit ignores (a build's output) stays, and so does what the next point names; every
  other change is undone. The copy has no `.git`. The changed files are counted there. One
  check runs in a tree at a time. A directory that a check left without the right to write or
  read is emptied all the same: the daemon gives its user the rights on it first, and follows
  no link for that. When git cannot bring the copy back to the commit, the order is refused with
  `service-failed` and the daemon's standard error names the directory of the copy: whoever
  runs the daemon deletes that directory, and the next order makes it new.
- Files that a `.gitignore` in the copy ignores stay from one check to the next, also when an
  earlier check wrote that `.gitignore`. So does the content of a submodule's directory. What
  the `.gitignore` files of the commit ignore is not counted: `changed_at_start` is 0 over the
  build output of an earlier commit. `changed_at_start` is counted when the copy is made,
  before the job waits for its slots.
- One thing that is ignored does not stay: a symbolic link that a check left in the place of a
  check's target directory, or of a directory between the copy and it. It is removed before
  the next check, the link and not what it names. A link there that the commit itself holds
  stays. Under a daemon with a sandbox the order is then refused with `commit-not-checkable`:
  no job is made, the answer is saved as the first of its id, and an order with another id for
  that commit and that check reads the same. The daemon's standard error names the link; the
  answer does not.
- The files of the copy are what the object store of the tree's repository holds under the name
  of the commit. git does not compare a file's content with its name when it writes the file,
  and slot does not either.
- Finding the tree, reading its commit and making the copy start no program that the tree's own
  git settings or files name: no hook, no filter, no file-system monitor. git has 30 s for a
  question about a tree and 10 min for a step of the copy; after that it is stopped and the order
  is refused with `service-failed`. One git asks about a tree at a time, and 16 about all trees:
  a caller that goes away while git is asked leaves that git to its end, and one more order is
  refused with `pool-cannot-take`.
- The id is the key of an order and is saved before the daemon acts. The same order again reads
  the first answer, octet for octet, or `running` with the job while the check runs. The same id
  with another tree, commit or name is refused. An id is never free again.
- The order `look` asks what became of an id and saves nothing:
  `{"version":1,"order":"look","id":"c-7f3a"}` reads the state `running`, `ended`, `interrupted`
  or `refused`. The order `show` names the file with the output of an ended check
  ([below](#the-output-of-a-check)).
- A caller that goes away does not end its check: the order goes on, and the same order or `look`
  reads how far it is. A caller that closes its sending side and reads on keeps its connection,
  one of the 16, until its check ended. After the daemon went away, a command that still runs
  keeps its order `running`; when nothing works on the order any more it reads `interrupted`,
  and the daemon starts nothing by itself. The same order then runs the check again from its
  start, as the same job.
- After the daemon went away, an order for a tree in which such a command still runs, or a
  process that it left, waits for at most 10 min, counted from the first order that waits there.
  Then it is refused with `service-failed`, and so is at once every order for that tree that
  comes while that process is still there. The daemon's standard error names the order that
  reads `running` and the processes that keep it so. A check that the daemon runs itself is
  waited for without a limit.

### The output of a check

The result of a check has its exit code and no word of what the command said. A program that
orders a check needs the names of the cases that failed: the order `show` names, for the id of an
ended check, a file with the output of the check's command.

```text
{"version":1,"order":"show","id":"c-7f3a"}
{"version":1,"service":"slot","ok":true,"order":"show","id":"c-7f3a","state":"shown","path":"/var/lib/slot/orders-1/output/c-7f3a","length":18211,"sha256":"5f70bf18a086007016e948b04aed3b82103a36bea41755b6cddfaf10ace3c6ef","left_out":0}
```

- The answer names the file (`path`), its length in octets (`length`), its SHA-256 (`sha256`, 64
  of `0-9a-f`) and the octets of the output that the limit left out of it (`left_out`). It holds
  no text of the output, and neither does the daemon's standard error: the output is text of the
  commit's own code. A caller reads the file on the machine of the daemon and compares its length
  and its SHA-256 with the answer.
- The file holds what the command wrote to its standard output and to its standard error, each in
  its order, the two in the order the daemon read them. It is the text every job's client gets:
  octets that are no UTF-8 are replaced.
- The file is `orders-1/output/<id>` in the daemon's state directory, outside every tree and every
  copy of a commit: a regular file with mode 600 in a folder with mode 700. The daemon writes it
  when the check ended, before the result is answered. The check does not write it.
- Over `output_octets` the file keeps the end of the output, where a test run names the cases
  that failed. It starts at a whole character, and `left_out` counts every octet before that; it
  is 0 for a file that holds the whole output.
- The same `show` again reads the same answer, octet for octet, also from a daemon that started
  since. The daemon reads the file each time and compares it with the length and the SHA-256 it
  saved with the result. A file that somebody removed or changed is refused with `output-gone` and
  is not written again: the output cannot be made again.
- The daemon keeps `kept_outputs` files. One more removes the oldest, and a `show` of that id is
  `output-gone` from then on. The result of its check reads as before.
- An output is shown to the caller that ordered its check. With the id the service saves the
  SHA-256 of the certificate that caller showed, and a `show` on a connection with another
  certificate is refused with `id-of-other-caller`. A caller with a new certificate is another
  caller to `show`. `check` and `look` answer every caller the settings name, as before.
- Of a check that ran while the daemon was reloaded, the file has the end that the daemon keeps of
  every job's output, the last 256 KiB at most, also under a higher `output_octets`; `left_out`
  counts the rest.
- `show` saves nothing and writes nothing, and it runs no command.

### Refusals

A refusal is `"ok":false` with the name of the refusal and nothing else. Two are saved as the
first answer of their id: `commit-not-held` for a new id, and `commit-not-checkable`. After every
other one the same order may be sent again. An id that has a job keeps it: `commit-not-held` for
an order that was interrupted saves nothing, and the question about the id reads `interrupted`
as before.

| refusal | when |
|---|---|
| `order-not-readable` | the line is no order: no JSON object, a field unknown, missing, repeated or of another type, or too long |
| `version-not-supported` | `version` is not 1 |
| `order-unknown` | `order` is none of `check`, `look` and `show` |
| `id-not-allowed`, `tree-not-allowed`, `commit-not-allowed`, `name-not-allowed` | the field has not its form |
| `id-has-other-content` | an earlier order had this id with another tree, commit or name |
| `id-unknown` | `look` at or `show` of an id no order had |
| `id-of-other-caller` | `show` by a caller with another certificate than the one that ordered the check, or of an id that a release without `show` saved |
| `check-not-ended` | `show` of a check that runs or waits to run |
| `check-without-result` | `show` of an id whose check has no result: `look` reads `interrupted`, as after `service-failed`, or `refused`, as after `commit-not-held` and `commit-not-checkable` |
| `output-gone` | `show` of an ended check whose file is not there as the daemon wrote it: `kept_outputs` removed it, somebody removed or changed it, the daemon could not write it and said why on its standard error, or the check ended under a release without `show` |
| `tree-unknown` | no repository of the settings has that tree, more than one has, or git names no commit in it; for the last two the daemon's standard error says which |
| `check-unknown` | the tree's repository has no check of that name |
| `commit-not-held` | the tree holds another commit |
| `commit-not-checkable` | the daemon runs its jobs in a sandbox, and the commit holds a symbolic link on the way from its top directory to the check's target directory; the same commit and check are refused again under any id |
| `pool-cannot-take` | the daemon is stopping, the check needs a device this host has not, `open_orders` orders are open, or 16 git processes ask about trees; a full pool queues the job instead |
| `service-failed` | the daemon could not carry the order out: git did not start or did not end in its time, the copy could not be made, the command did not start, a row could not be saved, the tree stayed taken for 10 min by a process from before the daemon started, or the path of an output does not fit the line of an answer |

While it stops, the daemon keeps answering: an order for a check is refused with
`pool-cannot-take`, and nothing runs outside the pool.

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

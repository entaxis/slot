# Changelog

## Unreleased

## 0.68.0 — 2026-12-24

- The order service has a third order, `show`: for the id of an ended check it answers the path,
  the length and the SHA-256 of a file with the output of the check's command, and how many
  octets a limit left out (`left_out`). A program that orders a check reads there the names of
  the cases that failed; the answer and the daemon's standard error hold no text of the output.
  The file is `orders-1/output/<id>` in the daemon's state directory, mode 600, written by the
  daemon when the check ended. Over the limit it keeps the end of the output. The same `show`
  reads the same answer, also from a daemon that started since. See "The output of a check" in
  the agent integration page.
- Two settings of `orders.toml`: `output_octets`, the most that is kept of one output (262144
  without the key, at most 16777216), and `kept_outputs`, the outputs kept at a time (256 without
  the key); one more removes the oldest file.
- `show` has refusals of its own: `id-of-other-caller` (the caller shows another certificate than
  the one that ordered the check), `check-not-ended`, `check-without-result` and `output-gone`
  (the file was removed by `kept_outputs`, or somebody removed or changed it; it is not written
  again). An id that a release before this one saved is shown to nobody.
- `orders-1.jsonl` has two more fields, `caller` in the line of a row and `output` in the line of
  its first answer. A release before this one reads the file with them. It does not load an
  `orders.toml` with `output_octets` or `kept_outputs`: its settings reader refuses a key it does
  not know, and the order service stays off (`unknown field …; no order is taken`). Take the two
  keys out before going back to it.

## 0.67.1 — 2026-12-24

- 0.67.0 has no release page: its static (musl) archives did not build, so no archive of it was
  published. 0.67.1 replaces it and carries everything the changelog lists under 0.67.0.
- The release workflow builds the two static archives (`x86_64-unknown-linux-musl`,
  `aarch64-unknown-linux-musl`) again. slot depends on `ring` since the order service, and the C
  and assembly part of `ring` needs a C compiler for the target: the workflow installs the
  package `musl-tools` on the runners of the musl targets and names its `musl-gcc` to the `cc`
  crate (`CC_x86_64_unknown_linux_musl`, `CC_aarch64_unknown_linux_musl`). Without the two, the
  build of a musl target stopped in the build script of `ring` with `failed to find tool
  "x86_64-linux-musl-gcc"`.
- `gate.yml` has a second check, `static-binary`, once for each of the two musl targets: for a
  change to the code it builds `slot` for `x86_64-unknown-linux-musl` and for
  `aarch64-unknown-linux-musl`, each on the release's runner of the target with the release's
  rustc, C compiler and build command, and proves each binary static
  (`.github/scripts/static-binary.sh`). A static build that fails shows on the pull request,
  before a tag. A change of prose or of the docs site alone passes the check without building.

## 0.67.0 — 2026-12-24

- A program can order a named check on one commit of a tree and read the result with the job:
  `slot serve` with a settings file `orders.toml` (`--orders-file`, `SLOT_ORDERS_FILE`) listens on
  a loopback address, TLS 1.3 with a certificate asked of every caller. An order is one line with
  an id of the caller's own, the tree, the full commit and the name of a check; the commands of a
  check are settings, and each check says whether it needs the daemon's sandbox (`sandbox = true`
  or `false`). The check runs as a job of the pool in a copy of the commit. The same order again
  reads the first answer, also after a kill of the caller or the daemon. Off without the file;
  needs git 2.45 or newer. See "A program orders a check" in the agent integration page.
- The daemon says where the order service listens (`slot: orders: listening on <address>`). With
  port 0 in `listen` that is the port the system gave the service.
- A job's number is given once in a state directory. The daemon writes the highest number it gave
  to `<state-dir>/last-job-id` before the job uses it, and a daemon that starts gives numbers above
  it and above every number in the job log.
- A connection that arrives while the daemon has no free file descriptor waits at the socket
  until one is free.
- The daemon goes on taking connections when it cannot register one for lack of a watch
  (`ENOSPC`, the limit `fs.epoll.max_user_watches` of its user). That connection is closed, and
  a `slot` client sends its job again. The line `slot: accept: …` of the journal ends with what
  holds: `the connection waits`, `the connection is closed`, or, without memory,
  `the connection waits or is closed`.
- The pool hands out its slots and the daemon reads the output of its jobs also while the system
  refuses the daemon's `poll` on the jobserver FIFO and on a job's output pipes, as it does under
  a limit of open files of 0. The daemon says so once in its journal (`slot: jobserver: poll: …`,
  `slot: pump: poll: …`) and reads the tokens and the output without it.
- Under `slot serve --sandbox`, a job whose target directory lies in its checkout starts only
  when no part of the path from the checkout to that directory is a symbolic link. With a link
  there (`target` itself or a directory above it) the job ends with exit code 127 and the line
  `slot: refused: … is a symbolic link on the way to the job's target directory …`, before the
  daemon creates the directory and before `bwrap` starts. The same holds for cargo's home, a
  Go cache and a `--sandbox-write` path that are named in the checkout. Outside the checkout a
  target directory (`CARGO_TARGET_DIR`, `--target-dir`), cargo's home, Go's caches and the
  paths of `--sandbox-write` are bound as before, a link in them too. For the check of an
  order the daemon removes a link on the way to the target directory from its copy of the
  commit before the check, the link and not what it names, when a check left it there. With
  one that the commit holds, the order of a check under a daemon with a sandbox is refused
  with `commit-not-checkable`: no job is made, the answer is the first of its id, and the
  daemon's standard error names the link.
- Under `slot serve --sandbox`, the check of an order writes its copy of the commit and no
  directory above it, also when the daemon's state directory lies in a git checkout.
- Under `slot serve --sandbox`, a process that a job left running ends with the job: a server
  the job started, also one in a session of its own (`setsid`), has ended when the job is
  finished, and the check of an order is answered after that. A compile cache server or
  another server that is to outlive a job is started outside the jobs. A job without a
  sandbox keeps what it left, as before.
- Under `slot serve --sandbox`, the daemon holds the first process of each job's sandbox from
  before the job's command starts, and ends the sandbox through it: after the job's own
  process, after a cancel and at the run-time limit, in whatever session or process group
  that process is. A reload of the daemon passes the hold on with the running job. A job
  whose sandbox the daemon cannot hold does not start: exit code 127 and the line
  `slot: job <id>: the sandbox did not start: …`; the check of an order is then refused with
  `service-failed`. Such a job is finished, and the order answered, when every process of
  the job's process group has ended. The daemon waits 60 s for `bwrap` to name that process;
  a sandbox that named none by then does not start. When the daemon ends while a job's
  sandbox starts, the job's command does not start: what stays is a `bwrap` that waits and
  has run nothing.
  Under the units slot ships (`contrib/slot.service` with `KillMode=mixed`, the
  `slot-node.service` of a build node with `KillMode=control-group`) systemd ends it with
  the rest of the unit. Without such a unit (a daemon started by hand, `KillMode=process`),
  and for a job under `--memory-max`, whose scope is outside the daemon's unit, it stays
  until its process group is ended; until then, when the job is the check of an order, the
  order reads `running`, and an order for the same tree is refused with `service-failed`
  after at most 10 min.
  While the daemon waits for what a job left, its log says so once after 10 s
  (`slot: job <id>: what it left in its sandbox has not ended after 10 s; …`).
  `slot serve --sandbox` needs Linux 5.3 or newer (`pidfd_open`), and does not start without.
  On a host where `/bin/sh` cannot open the daemon's pipes under `/proc/<daemon>/fd`, the
  daemon starts and each job in a sandbox ends with exit code 127 and the line
  `slot: job <id>: the sandbox did not start: …`.
- While a job runs on a node, it is named for its tree and for every other root its workspace is
  synced by: each `--root` and each `.slot.toml` `roots` entry, less a root that another one
  holds, which goes with that root's sync. A sync of any of them by another job of this machine
  keeps the node's extra files there.

## 0.66.1 — 2026-12-23

- The hold process of a gated build (`slot hold`) has the daemon's own environment. The client's
  variables go through it as data to the command in the sandbox.
- `slot gate` and `slot hold` use the files slot makes in the directory the gate opened. A request
  that does not fit ends with `not run` and exit 125, and the gate's journal or the client's output
  says why. After you replace the directory, restart the gate.
- A gated client ends as soon as its job does, also before its command started.
- The daemon reads `Cargo.toml` and cargo's lock files when they are plain files.

## 0.66.0 — 2026-12-22

- Fixed a node that deleted a checkout while a job used a linked worktree of it: the job's git
  commands failed. A tree that holds the git directory or the target directory of another
  workspace on the node now stays while that workspace does, and counts as used when it was.
  `slot nodes forget` refuses the checkout and names the job.
- A node also keeps the other roots of a queued or running job and the tree with the link it
  names a root by. A job's record on the node names those paths in `root_paths`.
- `slot nodes forget` writes what it removed, and the address it came from, to the node's
  journal (`journalctl -t slot`).
- Fixed a job lost by `systemctl --user reload slot`: a request that arrived while the daemon
  handed over was queued in the image that ended, and its client waited for good. The next
  image now queues it.
- A sync leaves out a cargo build directory of any name (`--target-dir build/tools`), known by
  the `CACHEDIR.TAG` cargo wrote. Its binaries and fingerprints reached the server before.
- A warm-up writes no lock file: `cargo test --no-run` gets `--locked`, and the fetch before
  the sync leaves an out-of-date lock file as it is and ends the warm-up. A `warm` command in
  `.slot.toml` runs as written.
- The build server refuses a mirror sync of a tree it holds at its own path. The sync went
  through the link to that tree, wrote into it and removed its `.git`.
- A job sent to a build server prints one line with its id there, also when its output goes to
  a file.
- `slot history show <id>` prints the log lines of a finished job.
- The README and the pages on remote builds say what a node job sends.
- The remote builds page says that a target directory in a job's output is rewritten.
- The agent integration page names the command that cleans a build directory on a node.
- Removed `contrib/cache-key-probe.sh`, which nothing ran.

## 0.65.4 — 2026-12-21

- Fixed a refused same-path build when Cargo metadata retains parent components in a
  nested workspace's target directory. A workspace in `tools/example` can now build
  into the repository's `target/example` directory. Resolution stays in the worktree and
  refuses symlink crossings. The server still checks its configured roots. An explicit
  `CARGO_TARGET_DIR` still requires a path without parent components.

## 0.65.3 — 2026-12-20

- Fixed: a job of a shell that had evaluated the node's route (`eval "$(slot nodes route)"`)
  did not run on the node as other jobs of the same tree did. The route named the node's host,
  ssh command and `slot` and not the mode a node's jobs run in, so the client sent a mirror job:
  the tree went to the node's `<ws-root>/<id>`, the job got `CARGO_TARGET_DIR=<cache>/target/<id>`
  and built there, and a script that ran `target/debug/<binary>` after the build found no
  binary, or the one an earlier job of the tree had left. Its sync also took the tree's `.git`
  entry away where `<ws-root>/<id>` was the link of a same-path tree. No line said so, and the
  job's `pwd` printed the tree's own path, since the node writes the client's path for the
  mirror's in a job's output. A wrapper in front of `slot` that passes a call on when its caller
  exported `SLOT_HOST` (`contrib/slot-wrapper`) did not add the mode either. `slot nodes route`
  now prints `SLOT_REMOTE_SAME_PATH=1` and exports it, from the one definition the daemon uses
  for a job it hands to a node (`hostconfig::NODE_MODE`): a job reaches a node at its tree's own
  path whichever of the two sent it.
- Fixed: such a job also sent no file git ignores, while the same job through the daemon or
  through `contrib/slot-wrapper` did: it read on the node what an earlier job's sync had left of
  an ignored file (a generated input), or found none. The settings of a job's client for a node
  are now one list (`hostconfig::node_env`) for the route and for the daemon's hand-off, so
  `slot nodes route` prints and exports `SLOT_SYNC_IGNORED=1` exactly when the hand-off sets it:
  with `spill_sync_ignored` on in the host configuration file (the default) and no
  `SLOT_SYNC_IGNORED` in the caller's environment. With the key off, or with a value of the
  caller's own (`0` keeps ignored files here), the route does not name the variable.
- Changed: with the two fixes above, every node of the host configuration file needs
  `--same-path-root` on its `slot serve` and `slot shell` for a job of its route, as it did for
  a job the daemon hands to it. A node without the roots refuses the sync of such a job: the job
  does not run (exit 3), or runs on this machine's daemon under `SLOT_REMOTE_FALLBACK=local`.
  `spill_sync_ignored` now decides for a job of a caller that took the route too; a host that
  wants its route jobs to leave ignored files here sets it to `false`, or the caller sets
  `SLOT_SYNC_IGNORED=0`.
- Changed: the client's `slot: synced to …` line ends with where the tree went on the server,
  which is the mode its job runs in there: `, same path`, or `, mirror <dir>` with the directory
  under the server's workspace root (`~/…` for a root relative to the home of the server's
  account). For a root after the first the words come before `(root <path>)`. A client whose
  environment has no `SLOT_REMOTE_SAME_PATH=1`, and one whose tree lies outside
  `SLOT_REMOTE_SAME_PATH_ROOT`, sends a mirror job without an error; nothing its caller saw said
  so, and the job's own `pwd` reads the same in both modes. A reader of the line that expects it
  to end with `changed files` or `(root …)` takes the new words into account.

## 0.65.2 — 2026-12-19

- Fixed: before a remote job, the client's fetch of the job's git dependencies rewrote tracked
  lock files it had no right to. `cargo fetch` on this machine brings the `git+` sources of every
  `Cargo.lock` the sync sends into this machine's cargo database. For a job that did not pass
  `--locked` it ran unlocked, and cargo rewrote each lock file that was out of date against its
  manifest (`slot: git dependencies: cargo fetch updated <path>`). That happened in a checkout
  the job only named with `--root`, which was left with uncommitted changes, and before a
  wrapper's job (`slot task gate`), whose own `cargo metadata --locked` check then passed on a
  commit whose lock file was out of date. The fetch now writes a lock file only in the job's own
  tree, and only for a job whose own command is a cargo command that passes neither `--locked`
  nor `--frozen` (`slot cargo build`, the shim's `cargo test`, and the `cargo test --no-run` of
  a warm-up, which no caller typed), with the same line as before. That is every such cargo
  command, also one that writes no lock file itself (`slot cargo fmt`), and
  every lock file of the tree that has a git dependency, also one the command does not read (a
  nested workspace's). In every other case (a root that is not the job's tree; a job whose
  command is no cargo command, such as `task`, `make` or `npx`; a cargo command with `--locked`
  or `--frozen`) it runs `--locked` and writes no file of the checkout. A lock file that is out
  of date there ends the job before any tree is sent, with exit 2 and one line that names the
  file, why it is not updated, and the command that brings it up to date:

  ```text
  slot: /srv/u/specs/tools/Cargo.lock is out of date against its manifest and is not updated for this job (a root of the job is only read): `slot cargo fetch` in /srv/u/specs/tools, run by the owner of that checkout, brings it up to date; the job did not run
  ```

  The roots are read before the job's own tree, so a cargo job that ends for a root's lock file
  has not updated its own. Such a job runs nowhere, also with `SLOT_REMOTE_FALLBACK=local`. One
  case runs: a job whose caller named no node and that this machine's daemon handed to a node.
  Its start there prints the line, ending `; the tree is not synced to <host>` with the node's
  host (`SLOT_HOST`, the last word of its ssh line, not the node's name), and the daemon
  queues the job here again (`slot: node <node> did not run job <id> (exit 3); queued here
  again`), where it runs as it would without a node. A warm-up the daemon handed to a node does
  not come back: it exists to warm the node's cache, and on this machine it would only add load.
  It ends with the line of the lock file and exit 2 in its record, and builds nowhere. No
  variable or option brings the old behaviour back. Only lock files with a git dependency are
  read by this step, as before.

  The step reads every such lock file the sync sends, in the job's tree and in each root the
  job names, whether the job's command reads the file or not. One that is out of date therefore
  stops every remote job of that tree whose fetch may not update it (`task`, `make`, `npx`, `go
  test`, a cargo command with `--locked`), also a job that never reads it: a nested workspace's
  lock file, a root named for other files. Up to 0.65.1 those of them without `--locked` ran,
  because the fetch rewrote the file. `slot cargo fetch` in the directory the line names, and a
  commit of the lock file, lets them run again; for a root that is its own checkout's owner's
  to do.
- Changed: a cargo job with `--locked` or `--frozen` that an out-of-date lock file stops ends
  with that line and exit 2. Before, it ended with exit 3 and `git dependency not here:
  <source>, not in <lock file>: cargo fetch --locked in <dir> failed: …`; with
  `SLOT_REMOTE_FALLBACK=local`, or when the daemon had handed it to a node, it then ran on this
  machine. There cargo failed on the same lock file when it was the command's own; a job that
  another lock file of the tree or a root's had stopped ran to its end. With the fallback such
  a job no longer runs; the handed one still does (above).
- Fixed: a job whose caller named its node (`SLOT_NODE` of its own, not the node of
  `SLOT_PLACED`) ran on this machine when it did not go to a node, with no line in its output. A
  client read `SLOT_NODE` for nothing: a job in a tree that may not leave (a never-sync rule, no
  allowed remote, a denied git dependency, a refused root), a command `.slot.toml` lists as
  local, a job with `--needs`, and a job whose wrapper kept it from the route (no `SLOT_HOST` in
  the client's environment) all went to this machine's daemon, and so did a job whose start on
  the node failed under `SLOT_REMOTE_FALLBACK=local`. A release build its caller had sent to a
  node compiled on the workstation that way. Such a job now runs on its node or nowhere. When it
  does not go to a node it ends before a daemon is asked, with exit 2 and one line that names
  the node, the reason and the two ways on:

  ```text
  slot: SLOT_NODE names build-2, and this job does not go to a node: never sync: no allowed remote (/srv/work/notes); the job did not run. It goes to build-2 once that no longer holds; without SLOT_NODE slot routes it itself
  ```

  A start that fails on the named node ends the job with exit 3 and `slot: remote build on <host>
  did not start (…); the job did not run: SLOT_NODE names <node>, so it runs nowhere else
  (SLOT_REMOTE_FALLBACK=local does not apply). …`. `--here` is the caller's own word for this
  machine and still wins: the job runs here and prints `slot: --here keeps this job on this
  machine: SLOT_NODE=<node> is not used`. `slot --local` is unchanged. A job without a node named
  (none, or the node `slot nodes route` placed it on) keeps its routing. See "A job whose caller
  named its node" in the remote builds page.

  The node is a name, and the machine a job goes to is the one of `SLOT_HOST`. A shell that had
  exported a route (`SLOT_HOST`, `SLOT_SSH`, `SLOT_REMOTE`) and then named another node would
  have sent the job to the machine of `SLOT_HOST` under the other name: a wrapper passes a call
  with `SLOT_HOST` on as it is. A job that names a node and goes to a build server now runs only
  when the node's entry in the host configuration file the client reads (`SLOT_CLUSTER_FILE`,
  else `cluster.toml` in slot's configuration directory) is that machine in everything `slot
  nodes route` exports for it: `SLOT_HOST` is the last word of its `ssh` line, `SLOT_SSH` the
  words before it, and `SLOT_REMOTE` its `slot_path` (`slot` without one). The host name alone
  proves nothing: two entries may reach two machines under one name, through another port or
  jump host. The first of the three that differs is the reason (`the host of <node> is <host>`,
  `SLOT_SSH is "<words>", and the ssh command of <node> is "<words>"`, `SLOT_REMOTE is <path>,
  and slot on <node> is <path>`). Such a job ends before a daemon or a node is asked, with exit
  2 and one line that names both:

  ```text
  slot: SLOT_NODE names build-2, and SLOT_HOST names build-1.example: the host of build-2 is build-2.example (/srv/u/.config/slot/cluster.toml); the job did not run. `eval "$(SLOT_NODE=build-2 slot nodes route)"` reads the route of build-2; without SLOT_NODE the job goes to build-1.example
  ```

  The command in the line carries the name: `slot nodes route` alone, in a shell whose route
  slot placed, reads no name and answers with the repository's node again. The same refusal
  holds for a name the file has no entry for (`no [remote.<node>] entry says that this is its
  host (<file>)`, also when the file is not there), for a file that cannot be read and for
  `SLOT_CLUSTER_FILE=off`: nothing says that the host is that node. No route to the node can be
  read there, so the line names what to add or mend in place of that command: ``Add a
  [remote.<node>] entry with its ssh line to that file (`slot nodes add`), or name a node the
  file has``, `Mend that file`, `Set SLOT_CLUSTER_FILE to the host configuration file that has
  [remote.<node>], or unset it`. A caller that sets `SLOT_NODE` and `SLOT_HOST` by hand on a
  machine without such an entry drops `SLOT_NODE`, or adds the entry.
- Added: a job that starts on this machine with a `local_reason` is told the reason, in one line
  ahead of anything its command prints: `slot: job 4812 runs on this machine: slots free here
  first`. It is the reason of the job's record (`never sync: …`, `sync failed: …`, `here: needs
  this host`, a wrapper's `SLOT_LOCAL_REASON`, and with a node that takes jobs `slots free here
  first`, `sent back by a node`, `cache rule`, `local requested`, `nested job`, `gated job`,
  `needs gpu`); `remote job` has no line. Until now the reason was in the record and in `slot
  status` only. The daemon sends the line, so it comes once the daemon runs this version.

## 0.65.1 — 2026-12-18

- Fixed: `slot cargo install --git` on a build node built the second commit of a repository from
  what the first had left. The daemon gave the install the tree's target directory
  (`CARGO_TARGET_DIR`: `<cache>/target/<workspace>` for a mirrored tree, `.slot-view` of the
  tree's target directory in a tree view), so every install from that tree built into one
  directory. There cargo takes a workspace member of the repository that it compiled at one
  commit as fresh at every other: the member's build unit has the same name at each commit, and
  cargo compares no file below `$CARGO_HOME/git` with what it built (cargo 1.99 and 1.100). The
  next commit's install failed against the older library when one of its dependencies had changed
  too (`error[E0432]: unresolved import` of an item that commit has), and otherwise installed the
  first commit's binary again with exit 0. A `cargo install --git` now gets no target directory,
  on a node, in this machine's pool and inside a job: not the daemon's, a tree view's or a
  sandbox's, and not the `CARGO_TARGET_DIR` or `CARGO_BUILD_TARGET_DIR` of its environment. cargo
  builds it in a temporary directory of that one run, as it does without slot, and the compile
  cache still serves it; `--target-dir` on the command is passed on as it is. A binary installed
  on a node from a tree that had installed another commit of the same repository before may hold
  that commit's code: install it again.
- Added: a `cargo install --git` that fetches on this machine (in this machine's pool, or inside
  a job through the PATH shim) prints which git settings it fetches with:
  `slot: cargo install --git: git settings of <checkout>: credential helper <name>, <n> URL
  rewrites`, the helper named by its first word only, so a token in its value never shows; without
  a checkout `slot: cargo install --git: no checkout, so no git settings: the fetch runs with no
  credential`. Before it nothing showed whether a run fetched with the checkout's helper or the
  account's; slot printed a line only when it copied database entries to a node.
- Docs: "Remote builds" names what still gives `cargo install --git` a kept target directory,
  where cargo installs the first commit's code for every later commit: `--target-dir` or
  `--config build.target-dir=…` on the command, and `build.target-dir` in
  `$CARGO_HOME/config.toml`. It holds a script of three commits that shows it with cargo alone.
- Tests: four tests of the `b10x-slot` crate failed when `cargo test` ran as a job in a tree
  view, one every time and three now and then, and passed in `task check`, whose cargo runs at
  the tree's real path. A job in a tree view carries the socket of its own compile cache counter
  (`SCCACHE_SERVER_UDS`), which sccache takes before a port.
  `cache_count::tests::without_a_server_the_command_runs_uncounted` expected the variable unset.
  The tests that build two trees through a compile cache server of their own named it by port,
  so each started its server at the job's socket in the place of the last one: a build then read
  another test's store, or lost its server when another test stopped its own (`Failed to read
  response header`). They now give their server a socket of its own and start sccache without
  the job's `SCCACHE_` variables. A fifth test,
  `by_share_jobs_of_four_cpus_run_fewer_than_a_quarter_of_the_cpus`, failed once on a loaded
  host: it waited until the fourth job's wait named 3.0 free CPUs and then expected three
  claimed starts, and the look that lets the third job through writes that reason before the
  third has claimed. It waits for the claim too.

## 0.65.0 — 2026-12-18

- Fixed: after `slot cancel` of a client whose job waited on a node, `slot status` still listed
  the node's job as queued (`#9979 on build-1d queued … high (waited)`), and `slot cancel 9979`
  or `slot cancel --node build-1d 9979` answered `job 9979 is not queued or running`. The node
  had dropped the job within a second; the workstation showed the node's answer to its last poll,
  up to 5 s old. When a client here ends before its job on a node, the daemon now polls that node
  at once, and `slot cancel <id>` of the client's row answers after that poll; until the node's
  answer no longer lists the job its row reads `gone`, phase `client gone: …`. After the step on
  a node, `slot cancel` has the daemon poll that node too: a job the node no longer has answers
  `slot: job 9979 on build-1d: gone on node; it is off this host's list`, exit 0, and leaves the
  list.
- Added: `slot history reset --repo <name|path> [--node <node>] [-- <command…>]` drops the peak
  memory samples memory admission expects a command's peak from, for one command of a
  repository or every command of it, with the same runs among the toolchain's samples, so the
  next estimate is the toolchain's until 3 new runs, and estimates that command's queued and
  running jobs again at once. Before it a command that came to need far less memory kept its old
  figure (cir's `task gate`: 59.2 GB after a change to 0.48 GB a scan) and, on a node with
  60 GB available, its jobs waited whenever another job ran, so no new run corrected it. The
  reset is a line of the daemon's `jobs.jsonl`, replayed at start and after a reload; `slot
  status` shows it for 24 hours with the client and session that asked. `--node` (default
  `SLOT_NODE`) goes over the node's ssh line to a new forced-command step, `history-reset`; the
  daemon serves `POST /api/history-reset`. A memory wait reason now names its source and count
  (``the job needs about 59.2 GB (p90 of 20 runs of `task gate` in cir) and 4.0 GB stays free``).
  The node-mode wrapper passes `slot history` to the real slot.
- Added: `slot cargo install --git <url> --rev <commit> [--locked] <crate>` runs on a build node
  that holds no credential for the forge. It failed there with `failed to authenticate when
  downloading repository`: the command has no lock file in the tree, so cargo fetched on the
  node. Before the tree is synced the client now fetches the repository at that revision here,
  through a scratch workspace whose dependency is the crate (`$XDG_STATE_HOME/slot/install-git/`),
  with the checkout's own git settings as for a lock file's git sources, and with `--locked`
  every `git+` source of the repository's own `Cargo.lock` with `cargo fetch --locked`; it copies
  the database entries the node lacks. cargo on the node resolves that repository again on every
  run and finds it in its database without asking the forge only for a commit id of a
  github.com repository: `--tag`, `--branch`, no revision or another host does not leave
  (`cargo install --git: … cargo on the node asks the forge …`, exit 3), nor does `--git` with
  `--path`, `--registry`, `--index` or `--list`, or without a crate. A source that cannot be
  fetched here stops the job here, named (`git dependency not here: <source>#<rev>: …`). In this
  machine's pool, and inside a job, where the PATH shim now hands `cargo install --git` to `slot`
  (which runs it in that job), cargo fetches with the checkout's own credential helper and URL
  rewrites and none of the account's git configuration.
- Tests: no test of the `b10x-slot` crate executes a script it just wrote while another test's
  fork may still hold it open for writing, which failed the spawn with `Text file busy` (seen
  once in `server::nodes`, a node stub whose poll stayed `Joining`). The stub node and the test
  rsync are read by `/bin/sh`; the fake `cargo` and exec shim, which the daemon runs by their own
  path, are made executable by `install` in a process of its own.

## 0.64.0 — 2026-12-17

- Fixed: a remote job whose root another job of this machine had landed on the node with other
  files (`--root-from`) ended at once with exit 3 (`… holds the files of … for the job of pid …;
  this job would sync … there while that job runs`). Jobs that every run syncs a shared root
  (`.slot.toml` `roots`) almost never started beside one with `--root-from`. Such a job now
  waits in the queue, as for a slot, until no running job of this machine holds that path on the
  node with other files, the other way round too: a plain job waits while a `--root-from` job
  holds the path. Its client says so on stderr (`slot: queued: root /srv/u/cir on buildbox holds
  the files of /srv/u/worktrees/cir/topic for the job of pid 4242 on this machine; …`), and its
  row is `queued` with the phase `queued for a root on <node>` and that reason in `wait_reason`
  in `slot status` and the live view; the time counts in `waits` under `root`. Jobs that land
  the same files at a path do not wait for each other. A waiting job holds its place: a later
  job that would land other files at one of its paths queues behind it, also when the path
  holds that later job's files now, so neither kind of job is passed over. The queue lives in
  the landing registry (`$XDG_RUNTIME_DIR/slot-landing/wait-<pid>`), so it covers the jobs of
  one machine.
- Fixed: `systemctl --user reload slot` dropped the jobs a client sent to a build node itself
  (`SLOT_HOST`), which the daemon shows and does not run. The handover took only the jobs the
  daemon runs, so those rows were not passed on and their connections closed at the exec; a
  client whose job had started never registered it again. The job dropped out of the list and
  had no record, in `done` or anywhere here, while its client and the node went on (2 jobs at
  the reload to 0.62.0, 3 at the reload to 0.63.0). The handover now passes each such row on
  with its id, its client and the client's connection, and the bytes read from it and not acted
  on; the new process follows the connection from there, and the row ends with the job's exit
  code. The ended rows among the kept jobs pass on too, since the job log holds none of them. A
  row the new process cannot follow is named in the journal
  (`slot: handover: remote job <id> on <host> (…) not followed: <why>`) and ends as cancelled.
  The handing line names the rows (`…, K remote job(s) shown here (ids) and …`), and
  `took over …` counts them. The reload from 0.63.0 or older to this release still drops them:
  the old process does the handing. A re-exec without a handover (the bounded hold) still drops
  them, with a line naming them.
- Fixed: a node's `provision.sh apply` that installed a new slot release while jobs ran queued the
  daemon's restart, said so only on standard error and exited 0, so the old daemon ran on unseen.
  On 2026-12-17 the apply of 0.60.0 to a node left its daemon on 0.56.1 until an `apply --drain`
  hours later. While the slot `slot-node.service` runs differs from the one installed for it,
  `apply` now prints one line on standard output before its count: `pending: slot-node: the
  daemon runs slot 0.56.1, slot 0.60.0 is installed: it restarts when no job runs (5 now), or
  after its jobs with apply --drain` (or `it drains, restart by <UTC time>`).
- `provision.sh apply --wait` (also in a bundle) ends only once the daemon runs the installed
  slot. It waits for a drain of `slot-node`, one this run started or an earlier one, looking
  every 10 s, until another daemon process runs or the drain's bound and 120 s have passed, then
  prints `running: slot-node: the daemon runs slot 0.63.0, as installed (after 40 s)`. A daemon
  that still runs another slot, or a restart that waits for jobs without a drain, is a `failed:
  slot-node: ...` line and exit 1.
- `slot status` names the slot version each daemon runs, under the pool's lines: `daemon: slot
  0.63.0` for this machine's daemon and `node build-1: daemon slot 0.56.1, Ready, 5 running, 0
  queued` per build node, from the daemon's own answer, not the binary on the node's disk.
  `slot nodes route` prints it as `SLOT_NODE_VERSION` before its `export` line (not exported;
  empty without an answer), read from the daemon's `GET /api/nodes` (`--http`, `SLOT_HTTP`) in
  2 s at most.
- Fixed: a node row whose daemon named no version took the version of the `slot` that answered
  the poll, the binary installed at `slot_path`. The row's `slot_version` is now only the
  daemon's own, empty when it names none.
- Fixed (regression of 0.63.0): on a node with a tree view, `slot --fetch <dir>/target/…` after
  a cargo job of a nested crate (`cargo build --manifest-path <dir>/Cargo.toml`) failed with
  `rsync: [sender] change_dir ".../<dir>/target/release" failed` and exit 1, while the products
  came back. The job built into `.slot-view` of `<dir>/target`, and the fetch read
  `<dir>/target/…` itself on the node, which the job never wrote. It hit a tree whose roots the
  view has a place for, such as a primary checkout with sibling checkouts as roots; a managed
  worktree's job ran at its real path, where the fetch reads. In same-path mode a fetch path in
  the job's target directory is now read where the job built there, as `target/…` already was.
  A target directory fetched as a whole (`--fetch target`, `--fetch <dir>/target`) gets that
  directory's content instead of a `.slot-view` or cache directory beside it. A path missing on
  the node prints ``slot: fetch `PATH`: HOST:SOURCE is missing or unreadable (rsync exited with
  exit status: 23)``, naming where it was read.

## 0.63.0 — 2026-12-17

- Fixed: on a node with a tree view (`slot serve --tree-view`), a cargo job in the view and a
  cargo call at the tree's real path shared one target directory. A cargo call at the real path
  is one inside `slot sh -c 'cargo test'` or `slot task gate`, or a job with a root the view has
  no place for. cargo does not rebuild a unit when only the tree's path changed. So a test binary
  compiled in the view counted as fresh at the real path, and it ran with the view's
  `env!("CARGO_MANIFEST_DIR")`, which does not exist there: a gate failed on tests nobody had
  changed. A job in the view now builds into `.slot-view` in the tree's target directory, so each
  kind of job compiles and runs its own binaries. Its output still names the target directory.
  The `start` frame names the new directory (`view_target`), and the client fetches `cargo
  build`'s products and `--fetch target/…` from there into its own `target/…`. The daemon runs
  the cargo job of a client older than this release at its real path, with
  `slot: warning: tree view not used: the client predates the view's own target directory …`:
  that client would fetch the products from the target directory itself.
- `--root-from PATH=DIR` gives a root of the job the files of another directory, for that job
  only: `slot --root-from ../cir=../worktrees/cir/topic task check` runs a gate against a branch
  of a sibling checkout before it merges, with no change to any `.slot.toml`. On the build node
  DIR is synced to PATH, where the job reads it; PATH becomes a root if nothing else names it.
  DIR's `.slot.toml`, checks and git state (`SLOT_GIT_ROOT_<n>_*`) apply, its git directories
  are not synced and the node's `PATH/.git` stays. What the job changes there comes back to DIR.
  The record names it in `root_from` (`{"path", "from"}`) and `slot status` as
  `roots: PATH (from DIR)`; the sync line ends `(root PATH, files of DIR)`. A PATH or DIR that
  does not exist ends the call with exit 2 before anything is sent, naming the path. The
  replacement exists only on a node: a job that would run on this machine (no `SLOT_HOST`,
  `--here`, `--local`, a deny list, a local command, a device, a failed start with
  `SLOT_REMOTE_FALLBACK=local`) does not run. While a job has landed DIR's files at PATH on a
  node, another job of this machine that would sync other files there does not start (exit 3),
  named by pid: every same-path client now claims the trees it lands in
  `$XDG_RUNTIME_DIR/slot-landing/` for its life.
- A remote job gets the git state of every root of its workspace, not only of its own tree:
  root `n` after the first (from 1, in the order of the record's `extra_trees`) sets
  `SLOT_GIT_ROOT_<n>_TOPLEVEL`, its path where the job runs (its place in a tree view), and
  `SLOT_GIT_ROOT_<n>_HEAD`, `_DIRTY` and `_BRANCH` of its tree as it is on this machine, so a
  build reads the commit of every tree it was given from the variables, as it reads its own. A
  root that is no checkout gets its `TOPLEVEL` only. A
  `SLOT_GIT_ROOT_*` the caller forwards or the server daemon holds is replaced. The job's own
  tree keeps `SLOT_GIT_HEAD`, `SLOT_GIT_DIRTY`, `SLOT_GIT_BRANCH` and `SLOT_GIT_TOPLEVEL`. No
  value of git's configuration (a remote URL, the user) is passed; a test holds it.

## 0.62.0 — 2026-12-17

- A cargo git dependency of a remote job reaches the node or the job does not leave: the node
  needs no credential and no way to the forge. Before, a source this machine could not fetch, a
  node that did not answer the probe and a failed copy printed a line and the job went on, so
  cargo on the node tried the forge and failed (`failed to authenticate`). Now each keeps the job
  here, exit 3, with a reason that names the source:
  `git dependency not here: <source>: <why>`.
- A manifest that took a git dependency before its `Cargo.lock` did no longer sends the job to a
  node that must fetch it. A lock file without a `git+` source counts when a workspace member has
  a git dependency (`cargo metadata --no-deps --offline`, run only when a manifest the sync sends
  has a `git` key). This machine's `cargo fetch` updates such a lock file as a build here would
  (`slot: git dependencies: cargo fetch updated <path>`), its sources pass the deny check, and the
  sync sends it; a job that passes `--locked` or `--frozen` gets `cargo fetch --locked` and stops
  here instead. The git dependencies are now brought before the trees are synced.
- The fetch here uses only the checkout's own git settings: cargo fetches with git
  (`CARGO_NET_GIT_FETCH_WITH_CLI=true`), which gets the checkout's `credential.*` and `url.*`
  settings (`git config --local`) as configuration of its command (`GIT_CONFIG_COUNT`) and reads
  no file of the account or the system (`GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`),
  no `GIT_CONFIG_PARAMETERS` and no askpass program or terminal (`GIT_ASKPASS=`,
  `GIT_TERMINAL_PROMPT=0`). Before, cargo read only the account's git configuration: a checkout
  whose credential helper is its own was fetched with the account's helper or its rewrite to
  ssh. Now an account's rewrite or helper never applies, and a source the checkout has no helper
  for is fetched without a credential. Only that fetch gets this environment; the job's
  environment does not.
- A same-path node no longer gets the credential configuration of a checkout's git directory. The
  sync of the git directory sent its `config` whole: a credential helper, an `http.extraHeader`
  and a URL with a token in it were on the node. The `config` now goes on its own (a second
  rsync into the git directory, which deletes nothing and writes only when the file changed),
  edited with `git config --file`: without its `credential` sections, any section whose URL
  names a user or token (`url.<base>`, `http.<url>`), `http.extraHeader`, and any key whose value
  is such a URL (`remote.<name>.url`). The rest of it goes as before, so `git` in the job reads
  the same repository format, extensions and remotes. A `config` git cannot read stops the job
  before it starts. Not covered: a worktree's `config.worktree` (with
  `extensions.worktreeConfig`) still goes whole.

## 0.61.0 — 2026-12-17

- A root brings the roots its own `.slot.toml` names, and those bring theirs: a job started in
  one tree with `--root ../adapters`, whose `.slot.toml` names `../systems`, syncs both, and stays
  the job of the tree it was started in (its repository, checkout and project). Before, only the
  working directory's `.slot.toml` was read, so the job had to start in the other tree and was
  counted there. Each root is listed once, each `.slot.toml` is read once (a cycle ends), and a
  root that such a file names and that does not exist, or a root's `.slot.toml` that does not
  parse, ends a remote job with exit 3 naming the path and the file.
- Node provisioning: three more `EXTRA_TOOLS` names. `wasmtime` installs wasmtime 49.0.2 from
  its release tarball, with `xz`. `entaxis` installs the entaxis 0.7.0 release archive whole
  into `/usr/local/entaxis-0.7.0` and links `entaxis-systems` and `entaxis-realize`, which read
  their standard library and catalog from `systems/` beside their real `bin/`. `tree-sitter`
  builds the tree-sitter CLI 0.27.1 on the node from the commit of its tag, on toolchain 1.99.1
  (a new list, `EXTRA_SOURCE_PINS`, built like `SOURCE_PINS`): the release's linux-x64 binary
  needs glibc 2.35, and a node has 2.34. Each is pinned by SHA-256 or commit in `provision.sh`.
- Fixed: node provisioning downloaded the slot release from `beyond10x/slot`, where 0.60.0 does
  not exist, so a node with `SLOT_VERSION=0.60.0` installed nothing. It downloads from
  `entaxis/slot`, whose first release is 0.60.0.

## 0.60.0 — 2026-12-17

- The first release from `entaxis/slot`, a copy of `beyond10x/slot` with its full history and
  tags up to 0.59.0. The code, the command line and the crate and binary names (`b10x-slot-cli`
  and the others) are those of 0.59.0. Releases up to 0.59.0 stay at `beyond10x/slot`. What moved
  to `entaxis/slot`:
  - the install commands, release downloads and source links of `README.md`, the docs under
    `website/docs`, the docs site's links and the `slot:init` and `slot:upgrade` skills;
  - the Claude Code plugin and its marketplace: `claude plugin marketplace add entaxis/slot`, and
    the owner, author, homepage and repository of the plugin and marketplace manifests;
  - `repository` and a new `homepage` in `Cargo.toml`;
  - commits, tags and releases, now made by the Entaxis bot (`AGENTS.md` § Delivery, § Release).
- Removed, because they need a secret or infrastructure of the `beyond10x` organization: the
  shared source gates (`.github/workflows/shared-gates.yml`, a reusable workflow of
  `beyond10x/gates` with the secrets `B10X_GATES_POLICY` and `B10X_GATES_POLICY_GZ`), the docs
  site publication (`.github/workflows/b10x-docs-site.yml`, beyond10x Pages through
  `beyond10x/website`), and the upload of the built site for that publication from
  `Documentation validation`. The site is still built and checked by `task check` and by
  `Documentation validation`; it is not published.

## 0.59.0 — 2026-12-08

- Fixed: a job that needs a device, run with the `SLOT_HOST` and `SLOT_SPILLED` a node-mode
  wrapper sets (a wrapper older than 0.58.0, or a device named only in `.slot.toml`'s `[needs]`,
  which the wrapper does not see), went to this machine's daemon with `SLOT_SPILLED` and was
  refused with `this host has no bench … and no build node that takes jobs has it; not queued`.
  The client now drops `SLOT_SPILLED` from such a job, and the daemon places it on a node that
  advertises the device. Every other route is as before.

## 0.58.0 — 2026-12-08

- Fixed: a node with `spill = false` took no job that needs a device either, so with a bench
  node registered as the docs say, `slot --needs bench …` was refused with `this host has no
  bench … and no build node that takes jobs has it; not queued` (0.56.1, 0.57.0). A job that
  needs a device now goes to a node that advertises it whatever the node's `spill`; `spill =
  false` keeps off only the queued local jobs that need no device. Every other rule of handing a
  job to a node (room, deadline, holds, the wait of `spill_after_s`, the device count) is as before.

## 0.57.0 — 2026-12-07

- After review: `launch.sh` refuses a plan whose SHA-256 is not 64 hex digits (an empty one
  matched any blank line of the approval file), takes a required `ACCOUNT_ID` that `check` and
  `apply` compare with the caller's identity and that the plan's SHA-256 covers, passes the
  plan's client token to `run-instances` so two applies launch one instance, reports an instance
  not yet listed after its launch as a note, and refuses `SHUTDOWN_BEHAVIOR=terminate` unless
  `NODE_CONF` shows no `IDLE_POWEROFF` or `MAX_UP`. A node that goes back from `ROLE=bench` to
  `build` gets every CPU for its slices, loses the bench files and gets its stopped timers back.
  `PERF_PARANOID` takes 1 only. A `path:` line of the allow list asks git without the caller's
  `GIT_*` variables, admits a worktree only when its git directory's `gitdir` names it back, and
  admits nothing when any configuration git reads there names a remote.
- `IDLE_POWEROFF` and `MAX_UP` in a node's config: the node powers itself off after that long
  without a job of its pool, and that long after each boot. Both are timers of the node
  (`slot-idle-poweroff.timer`, which runs `provision.sh idle` every minute, and
  `slot-max-up.timer`), so they hold after a stop and start; a daemon that gives no answer
  counts as busy, and on a node already up longer than `MAX_UP` the cap starts at the next boot
  instead of at once. Taken out of the config, `apply` removes the timer.
- Fixed on the first bench node: with `STORE_KIND=ebs`, `check` named every bind as drift and
  each `apply` bound it again, because the mount table names a bind's root with its path on the
  root volume (`/srv/slot/state`), not within an instance store (`/state`). The node's CPUs are
  the kernel's online CPUs, not those of the provisioning run's affinity: once `system.slice`
  was on CPU 0, `check` counted 1 CPU of 8 and `apply` set a CPU limit of 1.0. A bench node no
  longer installs the home pins (ess releases, Playwright browsers, runbook's aep, groovy) or
  builds aep, which it does not need and could not build.
- The allow list of remote mode (`remote-allow-origins`) takes a repository that has no remote
  by its path: a line `path:/abs/repo` names the checkout at that path and each linked worktree
  of it, compared after links are resolved. It admits only a checkout git answers for that has no
  remote in its own configuration; one with a remote is judged by its remotes alone, a folder
  without git stays here, and the deny lists still apply. Before, such a repository could reach
  no node at all. A job reads the tree's commit from `SLOT_GIT_HEAD` and `SLOT_GIT_DIRTY`.
- A bench node: a node whose jobs are timed, `ROLE=bench` in its config file
  (`contrib/node/README.md`, A bench node). `provision.sh` sets `kernel.perf_event_paranoid` to
  `PERF_PARANOID` (default 1), requires one thread per core (`smt/active` 0; a failed line
  otherwise, since the launch sets it), runs the pool's jobs on `BENCH_CPUS` in
  `slot-bench.slice` and the system and users on the other CPUs, stops the timers that would wake
  beside a timed job (and does not start its own docker prune and toolchain manifest timers),
  installs valgrind and binutils, and names perf, valgrind or strip missing from a job's PATH.
  `check --canary` prints the CPU model, threads per core, clock control and kernel, the tools'
  releases, and whether perf counts cycles, instructions, cache misses and branch misses for a
  job; a node without hardware counters is reported, not drift. `DEVICES` passes `--devices` to
  the node's `slot serve`: with `DEVICES=bench` the timed jobs (`slot --needs bench`) run one at a
  time. `STORE_KIND=ebs` keeps `STORE` on the root volume of a type without instance storage.
- `contrib/node/launch.sh`: the EC2 instance of a node from a values file. `plan` prints the
  `aws ec2 run-instances` command and its SHA-256 and calls nothing; `check` reads the instance
  with the tag and names each difference; `apply` is the one mode that changes AWS, launches
  only when no instance has the tag, and only when the approval file the values name holds the
  plan's SHA-256, which the node owner's operator writes after the owner approved that plan.
- A node with `zig` in `EXTRA_TOOLS` installs Zig 0.16.0 from its release tarball (SHA-256 of
  ziglang.org's download index), with `xz`; `toolchains.sh` prints `tool zig <release>`.
- A build node's default rust toolchain is an exact release, `RUST_STABLE` in
  `contrib/node/provision.sh` (1.100.1), when its config names `stable`. The default was
  `stable`, which a node installs at the release of the day it installs it, so nodes could run
  different releases. A consumer's test that keeps the order of the toolchain's symbols passes
  only under the release that order was made with, 1.100.1 on 2026-12-07. `apply` installs the
  release with the minimal profile and the configured components and targets, and makes it the
  default; `check` reads its `rustc --version` and the default of the rustup home, and a rustc
  of another release is drift that `apply` does not make the default.
- A build node installs codespec 0.14.0 from its release archive (`ARCHIVE_PINS`, SHA-256
  checked), unpacked whole into `/usr/local/codespec-0.14.0` with `codespec` and its 19 adapters
  linked into `/usr/local/bin`, as the workstation links them. A copy installed on a node by
  hand was in no pin.

## 0.56.1 — 2026-12-06

- A tree's sync without `SLOT_SYNC_IGNORED` (or with `0`) leaves out what git ignores by git's
  own list, and never a file git tracks (#236). It applied rsync's reading of each `.gitignore`
  (`--filter=:- .gitignore`), which takes no `!` line and leaves out a tracked file a pattern
  names: a repository that ignores `.run/` and re-includes `!.run/revisions/`, with tracked
  files there, got none of them on the node. The sync now reads `git ls-files --others
  --ignored --exclude-standard --directory` in each root and leaves out each path it lists
  (`.git/info/exclude` and `core.excludesFile` included). A repository nested in the root that
  git does not ignore adds its own list, and a file it does not track is also left out when an
  outer `.gitignore` names it (`git check-ignore --no-index`), as rsync's reading did. A root
  that is no git work tree, a git call that fails anywhere in the root, or a sync with no
  runtime directory keeps rsync's reading; the rule file is made new, mode 0600, in the
  runtime directory only. On the node the copy of each `.gitignore` still keeps what a job
  wrote below a path it names from `--delete`; a tracked file a pattern names and a file the
  last sync sent are deleted there once they are gone here. No default changed: a node job still sends what git ignores (`SLOT_SYNC_IGNORED=1` from the
  node wrapper, `spill_sync_ignored` for a handed job); `SLOT_SYNC_IGNORED=0` is now a safe way
  to keep large ignored directories off the node.

## 0.56.0 — 2026-12-06

- A root of a node job's workspace named through a symbolic link is at that path on the node
  (#234). `.slot.toml` `roots = ["../core"]` with `<dir>/core -> <elsewhere>/core` synced the
  root to `<elsewhere>/core` only; `../core` did not exist on the node, so a cargo job's fetch
  failed and the job did not start (exit 3), and any other job reading `../core/…` failed. The
  root is still synced once, to its resolved path; the client now also makes each link on the
  path the job names it by below the same-path root, with the same target text, and prints
  `slot: link <path> -> <target> made on <node>`. The request names each root by that path too
  (`root_paths`), and the tree view places the root by it: `../core` is at `<view>/src/core`.
  `--root` paths a daemon passes on when it hands a job to a node keep their links. A root's
  links are made only when its whole chain stays below the same-path root, no link's path is on
  the never-sync list, and the chain still ends at the directory that was checked and synced;
  otherwise none are made and `slot: links of root <path> not made on <node>: …` says why. Each
  link goes after a list-only preflight of its rsync, so an rsync that adds `--copy-links` is
  refused before it sends the target. On the node a link, a file or an empty directory at the
  link's path is replaced; a directory with files stops the job (exit 3).
- A node's `slot shell` refuses a same-path sync into a path through a symbolic link below the
  same-path root, the destination itself included (exit 126, naming the link): a link left on
  the node would have taken the files and the `--delete` into its target. A same-path fetch
  through a link is refused when it leaves the same-path roots. `slot nodes forget <node>
  <path>` removes a stale link at a same-path path, the link only, never its target.

## 0.55.1 — 2026-12-05

- A cargo job in the tree view sees the other roots of its workspace (#231). Since 0.54.0 the
  view held only the job's tree and its target directory: a root that `.slot.toml` `roots` or
  `--root` names reached the node at its own path but was not in the view, and a path relative
  to the tree (`../specs/…`) failed with `No such file or directory`. Each root `../<path>` of the
  tree is now bound at `<view>/src/<path>`, the same position relative to the tree as on the
  caller's machine, read-write from its copy on the node; the job's output names the root's own
  path, and the record's `view.roots` names the places. A job with a root that has no such place
  (one further up than `../`, or `../<repository>` while the tree's own directory has another
  name) runs without the view, at its real path where its roots are, and says so in one line
  (`slot: warning: tree view not used: …`, also in the record's `warnings`).

## 0.55.0 — 2026-12-04

- A same-path node job no longer runs on a stale git directory (#226). When the sync of its git
  directory failed, or its wait for another sync of that directory (a first sync of a large
  `.git` under the upload cap) ran past `SLOT_SYNC_LIMIT`, the job printed `git directory … not
  synced` and ran anyway, so git in it read the node's older refs: a build id, a `git ls-files`
  list or other output derived from git came out old and nothing failed. Such a job now does not
  start on the node: the client exits 3 with the reason, and a job the daemon handed to the
  node goes back to the daemon's queue, as after any other failed sync.
- A second tree on a build node is served its large crates from the compile cache too (#221).
  0.54.0's tree view gave every tree of a repository the same paths, and the small units hit,
  but a crate whose cache entry is over 8 MiB was compiled again in every tree: a job in the view
  stores each entry through the sccache server in one message, and the server took none over
  8 MiB. The node's sccache server now starts with `SCCACHE_MAX_FRAME_LENGTH=1073741824` (the
  node bundle restarts it once no job runs), and a job in the view gets the variable too.
- A cargo job in the tree view has its own compile cache counts in its record: `cache` (`hits`,
  `misses`, `not_cacheable`, `writes`, `errors`) and `view` (the two paths it saw). The job runs
  under `slot __cache-count`, which passes its sccache clients' messages to the server unchanged
  and adds up what each reports for its compile. `compile_server_cpu_s` stays 0 for such a job:
  its compiles run in the job, in `cpu_s`. The cluster specification declares the view and the
  counts (`slot.cluster.TreeView`, `slot.cluster.CacheCounts`).

## 0.54.0 — 2026-12-04

- Placement keeps a tree on the node that holds its newest build (#218). Since 0.53.0 each new
  job went to the node with the most free share and a queued job moved to any node with room,
  so the jobs of one tree alternated between two nodes and, because the target directory is
  per tree per node, built in a stale or empty target on each switch: a library build of 137 to
  251 s against 0.2 s warm. The daemon now reads from the nodes' job records which node ran the
  tree's (repository and working tree) newest job, and a new job goes there while it has room.
  Without room it waits there unless its expected wait (the jobs queued ahead and itself, each a
  median run of that node over its slots, at least as long as it already waited) is longer than
  what a cold build costs over a warm one: the median of the tree's cold runs less the median
  of its warm ones, the repository's without a cold run of the tree, 300 s without any. A job
  queued on another node goes to its tree's node first when that has room. 0.53.0's rules
  still hold: a queued job moves before it starts, never after, never back; a pinned job never
  moves. A job a node takes from this machine's queue goes to its tree's node when that has
  room. `slot status` says why a job stays (`waiting: stays on <node>: holds the newest build
  of its tree: expected wait …`) and why a placed job went where it runs (`placed on <node>:
  …`, from the route's new `SLOT_PLACED_WHY`, or the reason of its move).
- A job that ran on a node has the CPU seconds and peak memory the node measured in this
  machine's record (#218); it showed `cpu_s` 0. The node sends them in a `used` frame before
  the exit; a job this machine handed to a node adds them to its client's own.
- A node job tells its tree's git state from a nested checkout's (#219). `SLOT_GIT_HEAD`,
  `SLOT_GIT_DIRTY` and `SLOT_GIT_BRANCH` describe the tree the job was synced from, and a
  checkout nested in it (a git-ignored tool checkout, sent with `SLOT_SYNC_IGNORED=1`) got the
  same values, so a build script there that read them stamped the outer commit into its binary.
  The daemon that runs a remote job now adds `SLOT_GIT_TOPLEVEL`, the tree's root there without
  links, whenever `SLOT_GIT_HEAD` is set; a forwarded value and the daemon's own are replaced.
  A consumer uses the variables only when `git rev-parse --show-toplevel` prints it or fails
  (a mirror has no `.git`); the remote builds page shows the script.
- A root inside another root (`--root .tools/tool`, or that path in `.slot.toml` `roots`) is no
  longer dropped without a word (#219). It goes with the sync of the root that holds it, under
  that root's rules, and the client now prints `slot: root <path> is not synced on its own: it
  lies in root <path>, …` when it syncs the job.
- The design names the sync mode node jobs get (#219): `docs/design.md` said a tree goes
  through the `.gitignore` filter, while the node wrapper sends what git ignores
  (`SLOT_SYNC_IGNORED=1`, since 0.44.0) so a node builds generated, git-ignored inputs as this
  host does. The default stays; the design, the remote builds page and the `slot:building`
  skill now say so, and that a nested checkout git ignores reaches the node with its `.git` but
  without its cargo build directory. A test in `slot-docs` holds the design to the wrapper's
  default.
- A second tree of a repository on a build node is served from the compile cache (#221). sccache
  keys a Rust compile on the working directory and on `CARGO_MANIFEST_DIR`, `CARGO_TARGET_DIR`
  and `OUT_DIR`, so two trees of one commit at two paths shared no entry: on a node, the second
  tree's `cargo build -p b10x-slot-cli` had 99 Rust misses and no hit (25.8 s). sccache's base
  directories apply to C and C++ only, and `--remap-path-prefix` names the tree in the hashed
  command line; neither changed the key. New `slot serve --tree-view <dir>`: each cargo job of a
  synced tree runs in a mount namespace of its own (bubblewrap) with its tree at
  `<dir>/src/<repository>` and its target directory at `<dir>/target/<repository>`, with
  `SCCACHE_CLIENT_SIDE=1`; the output names the real paths. Each job sees only its own tree
  there. The second tree then had 98 hits and no miss (15.7 s; compiling the binary crate and
  linking alone take 12.3 s). The node's provisioning sets `--tree-view /srv/slot/view`. Jobs
  that are not cargo run at their own paths as before.

## 0.53.0 — 2026-12-04

- Two build nodes: a repository's jobs no longer queue on one node while the other is idle
  (#208). A job went to the one node its repository was routed to and waited there, held at
  that node's CPU mark or behind its full slots, while another node ran nothing; a repository
  could be routed to one node only. Now a repository may be listed under several `[remote.*]`
  entries (the file stays as it was; a repository under two entries was refused before), and
  `slot nodes route` asks the daemon, which places each job on the node it is routed to with
  the most free share by the nodes' last answers, then on the default node or a node that
  spills when none of those has room, and counts each placement against that node's room
  until its answer shows it. A job the route placed (`SLOT_PLACED`, new in the route's
  assignments) and that waits on a node without room moves to a node with room before it
  starts: its client asks every second, takes the job back with a `withdraw` line on its open
  connection (the node gives it back only while it waits, under the lock its start is claimed
  under), syncs the tree there and queues it again; it never moves back to a node it waited
  on. A job pinned by the caller (`SLOT_HOST`, or a `SLOT_NODE` of its own) keeps its node and
  never spills. `slot status` says why a job waits on a node while another has room: pinned,
  moved at the next look, or no client here moves it. A node with a hold file
  (`node-hold`, `node-hold.<name>`) gets no placed job. Without an answer from the daemon the
  route is the file's, as before.

## 0.52.0 — 2026-12-03

- `slot --local <cmd>` runs the command here also while a build node is in the environment
  (#213). With `SLOT_NODE`, `SLOT_HOST`, `SLOT_SSH` and `SLOT_REMOTE` exported (`eval "$(slot
  nodes route)"`), `slot --local cargo build --release` queued, ran on the node and fetched the
  artifact back: the binary ran `cargo` here, but the PATH shim in front of `cargo` and `go`
  sent it through `slot run` again, to the node, or to this machine's daemon without the node
  variables, where the daemon's run-time limit ended it (`--timeout` is ignored with
  `--local`). `--local` now starts the command with `SLOT_SHIM_OFF=1`, so the shim runs what it
  starts directly: no daemon, no sync, no fetch.

## 0.51.0 — 2026-12-03

- A remote job gets the git state of the caller's tree, the same on every node (#209). A
  build that labels its binary from git (`git rev-parse HEAD`, `git status --porcelain`) got
  `clean` or `dirty` on one node and no commit on another: what git found there was a side
  effect of the node's past. A mirror's sync left `.git` out and also kept the mirror's own
  `.git` from `--delete`, so a `.git` an earlier sync or mechanism left there (or the tree a
  same-path job left behind the mirror's link) answered with its old commit; a same-path
  tree's git directory went in a sync whose failure the job ran past, so a node that never
  got it had none and one that got it earlier kept the old one. Now every remote job, by
  `SLOT_HOST` and handed to a node alike, gets `SLOT_GIT_HEAD` (the full sha), `SLOT_GIT_DIRTY`
  (`1` when `git status --porcelain` lists anything, else `0`) and `SLOT_GIT_BRANCH` (not set
  on a detached head), read on the caller's machine; a value forwarded in `SLOT_ENV` or in the
  server daemon's environment is replaced. A mirror's sync deletes the `.git` it holds (the
  rule is the sender's only, `--filter=-s /.git`). The failed git directory sync of a
  same-path job says that git in the job reads what the node held before.

## 0.50.0 — 2026-12-03

- The fetch tests no longer fail a gate now and then (#203). They exec'd a fake `cargo` script
  they had just written, and another test thread's fork could still hold it open for writing,
  so the exec failed with `Text file busy` and the assert printed only the flag. They now run
  the script through `/bin/sh`, and print what the fetch returned when it did not fetch.
- A build node clears its synced workspaces on its own (#200). A node took 248 GB of 344 GB
  used for source mirrors of client worktrees, many of trees the client had deleted: nothing
  deleted a mirror, eviction only started at the disk floor, and a same-path workspace counted 0
  bytes against `--cache-budget`, which the node did not set. Now `slot serve --cache-idle
  <duration>` deletes every workspace, source mirror and target directory, that no job and no
  sync used for that long, and the pass over the workspaces runs once a minute as well as before
  each remote job, so a node clears without a job starting. A workspace's size counts its source
  mirror as well as its target directory, and a same-path workspace's tree and target directory
  count and go with it. Kept: a workspace with a queued or running job, one a process works in,
  one whose tree holds or lies in such a workspace's, a target directory another workspace
  builds into, and every path outside the `--same-path-root` directories. A workspace whose
  removal fails keeps its record and is tried again after the idle age. `slot status` has a line
  `workspaces: …` with the number and size of the synced workspaces, the budget, the idle age
  and what the last pass deleted. The node config gets `WORKSPACE_BUDGET_GB` (default 300, for
  `--cache-budget`) and `WORKSPACE_IDLE` (default `24h`, from `1h`, or `off`, for
  `--cache-idle`); `provision.sh` passes both to `slot serve`, so `check` shows the unit as
  drifted until `apply`.

## 0.49.0 — 2026-12-03

- Jobs that wait for a device get it in the order of the queue (#193). Each waiting job looked
  at the device on its own, and the first to look after a unit came free took it: with three
  jobs that need the one GPU, the third could start before the second (a counterexample of the
  model checker on the device-placement contract). A job now stands in the device's line from
  its first look until it claims its start, and a free unit goes to the job of the line served
  first, by level and then age, as slots do; the others wait with `waiting: device gpu: goes
  to job N first`. A test walks every interleaving of the jobs' looks and claims.
- The web UI's gate no longer fails a change on a loaded build node (#191). A cancel of the UX
  step could leave its command running: `ui/ux/deadline.ts` took SIGINT, SIGTERM and SIGHUP
  only after it had started the command, so a cancel in that moment ended the step and not what
  it ran; the cancel test saw the child alive 2.3 s later. The step now takes the signals before
  the start, and a test holds the step right after the start until the cancel was sent. The
  deadline tests ran on the machine's clock: a command that took longer than 0.3 s to start was
  stopped before it wrote its pid. They now drive the deadline and the grace time with
  node:test's mocked timers and wait for a process by an event (a FIFO written, the step's exit,
  its output closed); a timeout only stops a test that hangs. Under a `sh` that starts 0.5 s late
  the old tests failed 3 of 8; the new ones passed 10 runs of 10 under that and a 2.5 s stall at
  SIGTERM. The UX gate step (`task ui-ux`) took 106.7 s, 114.4 s and once 120.2 s (stopped, 135
  of 145 tests done) of its 120 s on a loaded build node; beside a full `task check` on the same
  node it took 72 to 106 s in 10 runs of 10, median 92 s. No test waits on the clock for what it
  can make happen: the layout gate moves a finite animation to its end before axe-core runs (the
  cluster page's enter transitions held each test about 1.3 s), the screen-only user waits for
  the answer to its action instead of 0.2 to 0.9 s, axe-core reports only violations, and the
  screenshot of each state is taken only in a round (`UX_ALL=1`), its only reader.
- Repeated remote `cargo test --no-run` builds leave one copy of each test binary in the local
  target directory with cargo 1.100 too (#195). cargo 1.100 puts each binary in a build-unit
  directory of its own (`<profile>/build/<pkg>/<hash>/out/`), and the removal of superseded
  copies looked only in the directory the new copy went to, so every new hash added one copy.
  It now looks in the same place of every unit directory of the package, and removes a unit
  directory it left empty. A file fetched with `--fetch target/…` removes the copies it
  supersedes the same way, in both layouts, and its line names what it removed.
- The shared source gates (`common / Security and privacy`) run on `pull_request` instead of
  `pull_request_target`. GitHub has blocked `pull_request_target` on public repositories without
  an Actions event policy since 2026-12-02, so every pull request's run of the required check
  ended in `startup_failure` and no pull request could merge. Push runs on `main` and tags are
  unchanged.
- Every id `slot status` lists is one `slot cancel <id>` acts on, and a job whose client ended
  leaves the lists at once (#192). Before, a remote job's row on the workstation (`direct`, from
  `SLOT_HOST`) was listed and `slot cancel` even printed `slot cancel <id>` for it, but the
  daemon looked only at the jobs it runs and answered `job <id> is not queued or running`; the
  daemon now ends such a job's client with SIGTERM, as from its terminal, which closes its
  connection to the node, whose daemon ends the job, and the row ends as cancelled by
  `slot cancel`. `slot cancel <id>` without `--node` of an id that only a node's job has
  (`#7089 on build-1` in `slot status`) cancels that job on its node, or the handed job here
  that stands for it; an id that two nodes list is refused with the call for each. And a node
  that seeds a new workspace's target directory from a sibling's before the job waits for
  slots, a copy that may take minutes, kept the job listed as queued until the copy was done
  when its client ended meanwhile; the job now ends at once, and the copy finishes on its own.
- A priority rule set on an endpoint reaches the jobs queued on its build nodes. A node orders its
  queue by its own rules, so `slot priority set <repo> low` left every job already queued there at
  `normal`. The `state` step now carries a node's rules, and the endpoint sends a rule a node
  lacks with the new `slot shell` step `priority-rule <pattern> <level|unset>`, at once on a
  change and after that at the next poll; removing a rule removes it from the nodes. A node whose
  `slot` predates this keeps its own rules.
- Waiting raises a job one level per promotion delay, up to `high`. Before, a `normal` or `low`
  job was `high` once it had waited the delay, so with a long queue every `low` job overtook the
  `normal` ones after 5 minutes under `promote-after 300`. A `low` job is now `normal` after one
  delay and `high` after two; `slot priority promote-after` says `goes up a level`, and `slot
  status` shows `normal (waited)` for such a job.
- A repository whose running jobs use its fair share of the CPUs or more while a job of a
  repository under its share waits has its queued jobs stand behind the others of their level.
  A slot bounds jobs, not CPUs: 21 jobs of one repository each holding one slot used 31.8 of 32
  CPUs, and every other repository's job waited. The fair share is the CPUs over the repositories
  with a queued or running job. `slot status` says `behind other repositories: <repo> uses 31.8
  CPUs, its fair share 10.7` under such a job; new job fields `repo_cpus`, `repo_fair_cpus`.
- A remote `cargo test` or `cargo bench` leaves the local target directory as it was (#190).
  The client copied every test binary of the workspace back after a test run, and with cargo
  1.100 each one lands in a build-unit directory of its own (`<profile>/build/<pkg>/<hash>/`),
  where the removal of superseded copies does not look: one release test run of a workspace
  brought 5.7 GB back, a chunked suite 7.6 GB per chunk set, and a shared workstation fell
  below slot's free-disk floor. The tests ran on the node; now only `cargo test --no-run` and
  `cargo bench --no-run` bring their binaries back, and `--fetch target/…` still copies the path
  it names. The return sync also leaves out every directory that holds cargo's `CACHEDIR.TAG`,
  so a target directory of another name in the tree (`CARGO_TARGET_DIR=out`) stays on the node.
- A job that needs a device has a route (#185). Before, a test that runs on the GPU (a Vulkan
  test binary) could be handed to a build node without one and fail there, and the only way to
  keep it on the GPU host was `--here`, whose reason `here: needs this host` was the wrong one.
  `slot --needs gpu <command>` (repeatable, `SLOT_NEEDS`, or `[needs] gpu = ["<command
  prefix>"]` in `.slot.toml`) names the devices a job needs. `slot serve --devices gpu[=N]`
  (`SLOT_DEVICES`, `none`) names a host's devices; without it the daemon counts one `gpu` per
  render node in `/dev/dri`. A node advertises its devices in its row (`devices` in
  `GET /api/nodes`), and the daemon hands a job only to a node that has every device it needs.
  A job that needs a device goes to this machine's daemon whatever `SLOT_HOST` says (the
  node-mode wrapper passes it on), runs here when this host has the device and holds one unit of
  it while it runs, so with one GPU two GPU jobs run one after the other; the second waits
  outside the queue for slots with `waiting: device gpu: in use by job N`, counted as `device`
  in its `waits`. `slot status` shows `local: needs gpu` for such a job when no node advertises
  the device. A job that needs a device no host has is refused with exit 2 before it queues.
- A remote job is shown from before its client scans the tree. In a tree of 3 GB each client
  read 3.4 GB and waited 5 to 8.5 minutes before its job was queued anywhere, and neither
  `slot status`, `/api/state` nor the live view listed it. The client now registers its job on
  the workstation's daemon first: queued with the phase `syncing` and the bytes read so far,
  then `queued on <host>`, running, and ended with its exit code (`direct: N jobs to <host>` in
  `slot status`; not written to the job log). A job the daemon handed to a node shows `syncing`
  while its client syncs. New fields of a job: `phase`, `read_bytes`, `direct`.
- A repeat sync of an unchanged tree reads no file. A sync still compares files by content, and
  rsync read every file of the tree on both sides each time. The client now keeps the size,
  modification time, inode and change time of every file a sync listed; the next sync of that
  mirror runs a dry run that reads nothing, and only files changed here (a change at the same
  size and time has another change time) or missing or of another size on the server go by
  content. Two jobs of one tree that sync at once read it once: the second waits for the first
  and then reads nothing. The sync line says `, 3 of 41200 files read (the others unchanged
  since the last sync)`. A server's `slot shell` now admits the dry run's `--log-format=%i`; a
  server that predates it refuses the dry run, and every file goes by content as before.
- A job that waits for a node whose daemon drains is shown as `queued on <host>` with
  `waiting: node draining` in `slot status`, the live view and its queue heading of the
  workstation; in `/api/state` its `wait_reason` is `node draining` until it is sent again, and
  its `waits` count the time under `node draining`, as `slot usage` does. The node is listed as `Draining` in `slot nodes list` and the live view of
  its endpoint, not `Ready`, and is handed no job: a draining daemon now says so in its own node
  row, and the endpoint keeps that state from its answer.
- A job keeps what held it in the queue (#187). Before, `wait_reason` was cleared when the job
  started, so an ended job's record, the job log and `slot usage` could not say why it had
  waited (such as several seconds under the CPU limit while slots were free). Every job now
  carries `waits`: one entry per kind of reason (`host busy` for the CPU limit, `disk`,
  `memory`, `target directory`, `share`) with the milliseconds it held in all and its last full
  text, in `/api/state` (queued, running and ended jobs), `/api/events` and `jobs.jsonl`. A job
  cancelled while held keeps the hold too, and a queued job's history goes with it across a
  reload. `slot usage` prints a second table, `wait s by reason`, when something besides slots
  held a job: the queue wait of all jobs and of each group split by reason, with `slots` for the
  rest, so the split adds up to the wait; `--json` and `GET /api/usage` have it per row as
  `wait_by_reason_s`.
- `slot --fetch <dir>` replaces what an earlier fetch left in the checkout. rsync refused a local
  directory that is not empty where the node has a file or a link (`cannot delete non-empty
  directory`, exit 23), so a fetched `run/` whose `run/latest` had turned from a directory into a
  link failed until the entry was deleted by hand. The fetch passes `--force`; local entries the
  node lacks still stay.
- `slot cancel` reaches the jobs of build nodes. With no id it lists the queued and running jobs,
  here and on the nodes, each with the call that cancels it. `slot cancel <id> --node <name>`
  cancels the job that node gave the id through the node's `slot cancel <id>` step (the one its
  `slot shell` already admitted), and the node's daemon ends the job's process group.
  `slot cancel --tree <dir>` and `slot cancel --session [<id>]` cancel every job of a directory
  or of an agent session, here and on the nodes; `--node` keeps them to one node. A job handed to
  a node is cancelled here, which ends its client and so the node's job; the node's row of it is
  not cancelled a second time. Before, `slot cancel` took a local id only, and a node's job
  (`#7089 on build-1` in `slot status`) could be stopped only by killing its client.
- `slot cargo clean` (and `slot go clean`) runs here and is no job. In remote mode, and in node
  mode through the `slot` wrapper, it went to the build node, cleaned the node's copy and left
  the local `target/`, so freeing this machine's disk needed `SLOT_SHIM_OFF=1`. The client now
  runs a command that only deletes build output directly and says so on stderr. A plain
  `cargo clean` through the PATH shim already ran here.

## 0.48.0 — 2026-12-02

- A job's workspace is one root or several, and every root is synced alike. `slot --root <path>`
  (repeatable, relative to the working directory) names a root beside the repository of the
  working directory, such as a worktree of another repository the build reads; `.slot.toml`
  `roots` names the roots every job of a repository has (`trees`, its older name, is still read).
  On a build node each root is synced to its own path by the same sync as the job's own tree:
  the same filters and bounds, the same rule while another job runs in it (only what is gone
  here is deleted there; before, a declared tree was always synced with a full delete and under
  a lock of its own, so a parallel job of that tree lost its files on the node), the same return
  sync, and the git dependencies of its lock files. Each prints its own `synced to` line ending
  in `(root <path>)`. A root that another root holds is synced once, with that one. A `--root`
  that does not exist ends the call with exit 2; a job the daemon hands to a node takes the
  `--root` paths with it. `slot status` shows a job's other roots as `roots: …` (was `trees:`).
  The `slot:building` skill says to name another repository as a root and never to mirror one
  repository into another to make slot sync it.
- A remote job no longer fails to start when another job of the same tree writes or deletes a
  file while the sync reads the tree (#175). rsync ended with 24 (`file has vanished`) or 23 (a
  file changed while it was read), in the listing before the sync or in the sync, and slot took
  that as a failed sync: the job did not run. Such a run of rsync now runs again, at most twice
  more within the sync's time limit; a file that still vanishes is taken as gone and the rest is
  on the node. Any other exit code, a stall and the time limit still fail the sync. A fetch
  accepts exit 24 as the return sync already did. The node route sends files git ignores on
  purpose (`SLOT_SYNC_IGNORED=1`), so its syncs read every scratch file other jobs write.

## 0.47.0 — 2026-12-02

- A large deletion in a tree whose other job runs on a build node no longer stops every new job
  of that tree with `rsync: Argument list too long`. The sync beside a running job named each
  path to delete on the node as one rsync argument (`--filter=R /<path>`); with 43,122 deleted
  files the list passed the system's limit. The rules now go to a filter file beside the list of
  sent files, read with one `--filter=merge`, so their number has no limit.
- The daemon log names how long a node's poll took: the first missed poll says `poll missed after
  4.0 s (…)`, and a node that turns `Gone` gets a line of its own with the time of the last missed
  poll, the time the last answer took and the poll timeout (`Gone after 3 missed polls, the last
  after 4.0 s (no answer within 4 s); the last answer took 3.6 s, the poll timeout is 4 s`). A
  node behind a slow link (an ssh `ProxyCommand` through a tunnel) is told apart from one that is
  down. The timeout itself is unchanged.
- The `PreToolUse` hook refuses `cargo run` (and `cargo r`) outside the pool and names
  `slot cargo build` with the same options followed by the binary, so no slot is held while the
  program runs. It also refuses a cargo, go or ignite named by its path
  (`~/.cargo/bin/cargo rustc --lib`) where the PATH shim is installed: such a call never passes
  the shim, and the hook let it through. `contrib/slot-shim.test.sh` pins that the shim sends
  `cargo rustc` and `cargo r` through slot.
- The `slot:building` skill names `slot --fetch target/release/<bin> cargo build --release` for a
  binary that runs here in remote mode, where it said `slot --local`, which left the build node
  idle. It says that parallel agents need one worktree each (jobs of one tree share one target
  directory on the node and run one after the other), and that `cargo run` and `cargo rustc`
  compile too.
- A `--fetch` of a large file over a slow link is no longer killed with "no byte moved for 60 s"
  while the file is still coming. The stall watch read the bytes of the rsync process alone; when
  rsync receives, its forked receiver and its ssh move the bytes and rsync itself waits. It now
  counts every process below rsync too, for a sync, a fetch and the return sync alike.
- `slot shell` refuses a git dependency copy whose cargo home is a link that cannot be resolved
  ("cargo home `…` cannot be resolved"), where it admitted the copy and rsync then failed. rsync
  is handed the resolved entry, so it does not resolve the link a second time after the check.
  A cargo git database that is not `<cargo home>/git/db` is refused, not checked from a guessed
  cargo home.

## 0.46.0 — 2026-12-02

- A build node keeps running when the kernel kills a process of one job for memory: the unit
  that `contrib/node/provision.sh` writes for `slot-node.service` has `OOMPolicy=continue`.
  Before, systemd's default (`stop`) stopped the unit, and every job on the node ended with 143.
- A build node whose cargo home is a symbolic link (a provisioned node keeps it on the instance
  store) takes a job's git dependencies again. `slot shell` refused the copy into the cargo git
  database when the cargo home was a link ("`<home>/.cargo` is a symbolic link", then "git
  dependencies not copied"). It now resolves the cargo home once and refuses a link only below
  it: at the entry, the database or `git/`.
- `slot min-free-disk [GB|default] [--light GB|default]` changes the disk floors on the running
  daemon, without a reload or a restart: the build floor replaces `--min-free-disk`, `--light`
  replaces `--min-free-disk-light`, 0 turns the hold off, `default` forgets them. Without
  arguments it prints both floors in force and where each comes from. A held job looks again at
  its next check (2 s), and the eviction mark follows the floor in force. The light floor is at
  most the build floor; while neither `--light` nor `--min-free-disk-light` names one, it follows
  the build floor. Both are kept in `limits.json` (`min_free_disk_gb`, `min_free_disk_light_gb`,
  absent when unset; a value out of range in the file is dropped) and served at `GET` and `PUT
  /api/min-free-disk`; a value under 0 or over 100000 GB is refused, and only the daemon's own
  page may change them. Before, a changed floor took a full restart, which drains the pool.
- A job that waits for its slots prints its place in the queue at 1, 3, 7 and 15 minutes in the
  queue and every 10 minutes after that (`slot: job N still queued after 3m 00s: place 2 of 5,
  0 slot(s) free`; under admission by share the free CPUs). Before, the client printed nothing
  between `queued` and the start, so a shell that waited 30 minutes looked hung.
- Eviction keeps a target directory built on disk within the idle keep. Before, it knew only the
  job log's time, and a script job records no target directory for the cargo it runs: a target
  directory a `slot task …` job had built into a minute earlier was deleted as "last built 1h51m
  ago", and the job's binary vanished. Now it also reads the newest modification time of the
  directory's profile directories (`debug`, `release`, `<triple>/debug`), their `deps`, `build`,
  `.fingerprint` and `incremental` and the files directly in them (stat calls only), keeps the
  directory when that is within the idle keep (journal: `slot: disk: kept <path>: built on disk
  1m00s ago`, in a dry run too), checks it again just before the removal, and orders the
  candidates and names "last built" by the later of the two times.

## 0.45.0 — 2026-11-28

- Spill: a job the daemon hands to a node whose caller set no `SLOT_SYNC_IGNORED` gets
  `SLOT_SYNC_IGNORED=1`, so its sync sends what git ignores, as a job of the node route does.
  Before, a caller that was not the node route (a script calling the real binary) left ignored
  files out, and the node read them from an earlier sync of its mirror: a generated input from
  before its rebuild. `spill_sync_ignored = false` in `cluster.toml` leaves the choice to the
  caller; a caller's `SLOT_SYNC_IGNORED=0` keeps every `.gitignore` applied. The job record names
  the mode (`sync_ignored`).
- `task architecture` generates the systemd units of both scopes from slot's cloudspec
  architecture (`docs/design/cloudspec/slot.architecture.yaml`, cloudspec 59129eb or later) and
  compares the workstation's with `contrib/slot.service` and
  `contrib/slot-toolchains-refresh@.service` key by key (`contrib/unit-keys.sh`, tested by
  `contrib/unit-keys.test.sh` in `task check`).
- Reload: a second reload right after a handover keeps every queued job with its id and its
  place. The image that took the jobs over holds each queued job from the moment it takes it
  until the job is back in the table, and a handover in that time passes it on again; before, its
  client saw the connection close and submitted it again with a new id at the back of the queue.

## 0.44.0 — 2026-11-28

- Remote mode: every sync leaves out cargo's build directories: `<dir>/target` beside every
  `Cargo.toml` (also a linked one), whether it exists or not, and any directory named `target`
  that holds `CACHEDIR.TAG` or `.rustc_info.json`, also below a source directory named `target`;
  `.git` and `node_modules` are not searched for them. The excludes carry no trailing slash, so a
  `target` that is a link here leaves the node's build directory alone; the rust and other
  toolchains exclude `/target` the same way (before `/target/`).
- Remote mode: `SLOT_SYNC_IGNORED=1` sends what git ignores too (generated files,
  `node_modules`) and leaves out only `.git`, the toolchain's excludes and the cargo build
  directories. Unset or `0`, every `.gitignore` applies as before, so `.env`, local settings and
  nested checkouts stay on this machine. A working directory is synced on its own when the tree's
  sync leaves it out in the mode that runs. Before, a host wrapper of `rsync` replaced the
  `.gitignore` filter, so the sync the repository described was not the sync that ran.
- Remote mode: while another remote job of the same tree runs on this machine, a sync deletes on
  the node only the paths the previous sync of that mirror sent that are gone here, and keeps
  every other file (`slot: sync keeps the server's extra files: job of pid <n> runs in this tree
  (<k> file(s) gone here deleted there)`); the sync of a working directory does the same. The
  list of sent paths is kept in `$XDG_RUNTIME_DIR/slot-sent/`. A remote job names its tree in
  `$XDG_RUNTIME_DIR/slot-tree-jobs/<pid>` only while it runs on the node, not while it waits for
  the node or runs here after a fallback.
- Remote mode: an upload to a node holds one of `SLOT_UPLOAD_SLOTS` slots of this machine
  (default 3; `0`: no limit) and runs with `--bwlimit=<SLOT_UPLOAD_BWLIMIT> --compress` (default
  2000 KiB/s; `0`: no cap, not compressed). The wait for a slot does not count against
  `SLOT_SYNC_LIMIT` or `SLOT_SYNC_STALL`. A copy into the node's cargo git database holds a slot
  without the cap. Before, a host wrapper of `rsync` did both.
- `contrib/slot-wrapper`: the `slot` of agent shells on a workstation whose jobs run on build
  nodes (node route by `slot nodes route`, hold files, the toolchain parity wait, the refusals,
  `--here` and `--local`, the return sync switch), with its helpers `contrib/tree-cd.sh`,
  `contrib/env-names.sh` and `contrib/refusal-log.sh`; `task node-wrapper` installs them and
  `contrib/slot-wrapper.test.sh` tests them in `task check`. It names no default node, puts no
  `rsync` wrapper on `PATH`, sets `SLOT_SYNC_IGNORED=1` (a caller's `0` wins) and keeps a caller's
  `SLOT_RETURN_SYNC=0`.
- Release archives carry `contrib/` besides the binary: the node-mode wrapper and its helpers,
  `slot-shim`, `rustc-gate`, the user units and `contrib/node/` (the build node's provisioning
  scripts), so a workstation and a node install from the archive alone.

## 0.43.0 — 2026-11-27

- Remote mode: the return sync is the client's. After a job that ran on a node, the client lists
  the job's tree there before and after the job and copies back what is new or changed
  (`rsync -a --checksum --update`; nothing under `.git`, `target` or `node_modules`, no path
  that is a symbolic link here, and a file here newer than the node's stays). A regular file the
  job deleted is now deleted here too, when this machine's file still has the size and
  modification time it had when the sync sent it, or those of the node's copy before the job; a
  directory the job removed is removed here when it is then empty. A file that changed here since
  the sync is kept and named on a line `slot: return sync: kept <path>: …`, and one line counts
  it all: `slot: return sync from <host>: 3 back, 1 deleted, 0 kept`. Before, a host wrapper in
  front of `slot` copied back what a job wrote and never deleted: a generator that removes stale
  files left them here. `SLOT_RETURN_SYNC=0` turns it off. A wrapper that exports `SLOT_SHIM_PID`
  keeps its own return sync and the client does none, unless `SLOT_RETURN_SYNC=1`; remove the
  wrapper's return sync and set `SLOT_RETURN_SYNC=1`. A node whose `slot shell` refuses the
  listing costs one line, `slot: return sync skipped: …`, and the job's exit code stays.
## 0.42.0 — 2026-11-27

- Remote mode: an allow list of remotes, `$XDG_CONFIG_HOME/slot/remote-allow-origins` (or the
  absolute path `allow_origins_file` of the host configuration names). When the file exists, a
  tree reaches a node only when one of its own git remotes matches a line (a shell pattern, as an
  `origin:` pattern of the deny lists matches) and no `origin:` deny pattern matches one of its
  remotes. A repository with no remote, a folder without git and a repository whose remotes the
  list does not name run in this machine's pool with `local_reason` `never sync: no allowed
  remote (<tree>)`. The client checks the job's own tree, with or without `SLOT_HOST`, a job the
  daemon hands to a node, and every tree `.slot.toml` declares; a declared tree that is refused
  keeps the whole job here. Before, only the deny lists applied, and a repository without a remote
  matched none of their `origin:` patterns, so it was synced. Without the file nothing changes.
- `slot nodes forget <node> <path>` removes a tree that reached a node: it runs the node's new
  `forget` step of `slot shell`, which removes a workspace mirror `<ws-root>/<id>` or a tree below
  a `--same-path-root` with the workspace root's records of it, and prints what it removed and the
  bytes freed. The step refuses `..`, a root itself, any other path and a symbolic link at or
  below the root (exit 126), and a tree a queued or running job of the node's daemon uses, or any
  tree while that daemon does not answer on `--http` (exit 1). Before, removing a tree from a node
  needed a login of its own, since `slot shell` admitted no delete.

## 0.41.1 — 2026-11-27

- Remote mode: a job a wrapper sends with `SLOT_SPILLED=1` beside `SLOT_HOST` waits for a node
  whose daemon drains or restarts, as any other remote job does since 0.39.0, and runs there once
  it answers. Before, the client took `SLOT_SPILLED` alone for a job this machine's daemon had
  handed to the node and skipped the wait: while the node's daemon drained, every such job ended
  at once with `slot: connection to daemon lost` and exit 3. Only the daemon's own client
  (`SLOT_SPILLED` with `SLOT_PHASES_FILE`) still ends at once, and its daemon queues the job here
  again. The proxy step of the node's `slot shell` whose daemon socket is missing or refuses now
  prints `slot shell: daemon not answering: connect <socket>: <error>` and exits with 75 (it was
  `slot shell: connect …` and 3); any other failure keeps exit 3. A started job is still never
  sent again, and exit 3 still means the job did not run.
- Release binaries carry no path of the build machine's home: the release build remaps the
  home, a cargo home outside it and the checkout with `--remap-path-prefix` (to `/cargo-home`,
  `/cargo` and `/src`), and `.github/scripts/no-home-path.sh` fails the build of a target whose
  binary still names `/home/` or the runner's home. The 0.41.0 binaries named the runner's home
  in the source paths of their panic locations, and the release asset scan of Gates refused
  them; now it passes.

## 0.41.0 — 2026-11-27

- Node provisioning: `EXTRA_TOOLS=jq` installs jq 1.8.2, pinned in `provision.sh` by version
  and the SHA-256 of `jq-linux-amd64` from the release's `sha256sum.txt`, into
  `/usr/local/jq-1.8.2` with a link in `/usr/local/bin`, ahead of the packaged `/usr/bin/jq` on
  a job's PATH. Before, `EXTRA_TOOLS` took only `erlang`, `elixir`, `gleam`, `odin` and
  `firefox`, and a node had the distribution's jq at best. A pin line of `EXTRA_ARCHIVE_PINS`
  may now have the strip field `bin`: the download, once its SHA-256 matches, is the binary.
- Node provisioning: the config key `DOCKER_CONTAINERD_STORE=on` turns on containerd's image
  store of a node's dockerd, so that `docker buildx build --output type=docker,dest=<file>`
  writes a tar with the default builder (driver `docker`), as on a CI runner; before, buildx
  refused it (`Docker exporter is not supported for the docker driver`). `provision.sh apply`
  merges `"features": {"containerd-snapshotter": true}` into `/etc/docker/daemon.json` with `awk`
  (the node may have no `jq`), keeps every other key, checks the result with `dockerd --validate`
  and leaves a file that is no JSON object alone; a second `apply` changes nothing. `check` names
  a file without the key and a dockerd whose `docker info` names another store. The restart of
  docker waits for the jobs: at once with none, in the gap before `slot-node` starts again with
  `apply --drain` (the mark `docker-restart`), else a `pending:` line. `off` or absent leaves the
  file and the store alone; `node.conf.example` has `on`. Images of the old store are not
  visible after the switch (`contrib/node/README.md`).
- A `.slot.toml` `trees` entry follows the variable a gate reads its sibling from:
  `trees = ["${SPECS_DIR:-../../specs}"]`. An entry may use `${NAME}`, `${NAME:-default}` (the
  default when unset or empty) and a leading `~/` (the client's home); nothing else is expanded,
  and `$NAME` without braces stays as it is. The variables are those the job takes to the node
  (its toolchain's and `SLOT_ENV`'s), so the tree synced is the one the job reads there. An
  unset `${NAME}` without a default is a missing tree that names the variable, and a missing
  tree's line names its entry beside the path. Before, a managed worktree elsewhere on disk that
  set `SPECS_DIR` to the checkout still declared `../../specs`, and the remote job ended with
  exit 3.

- The host configuration file is the one registry of build nodes. A `[remote.<name>]` entry
  takes `repositories = ["<name>", …]` (repository names as `slot status` prints them) and the
  file takes `default_node = "<name>"`. `slot nodes route [<dir>]` prints the node a job in
  `<dir>` goes to as shell assignments (`SLOT_NODE` for the entry's name, `SLOT_HOST`,
  `SLOT_SSH`, `SLOT_REMOTE`, `SLOT_NODE_END` for the deadline in Unix seconds, empty without
  one, and an `export` line of all five): the entry that lists the repository,
  else `default_node`; it reads only the file and exits 3 with one line naming it when no node
  matches. A wrapper in front of `slot` sources it instead of a node list of its own: before, a
  wrapper's own repository-to-node map sent a whole day of jobs to a node the file did not name,
  and the daemon never polled it, so its jobs showed nowhere. `slot nodes list` prints each node
  with its state, spill, default and repositories; `slot nodes add <name> --ssh <cmd> …` and
  `slot nodes remove <name>` write and take out an entry and keep the rest of the file (comments
  and order) as it was; a node a move leaves without repositories loses the key. The daemon now
  adds a node new in the file and drops a node taken out of it at the next poll after the
  change, without a restart, also when the file named no node at the start; before, only a known
  node's terms were read again. A repository listed under two nodes is refused. `slot node …`
  still runs Node.js as a build.
- `slot usage` counts the jobs the build nodes ran. When a poll shows a node's job ended for the
  first time, the daemon appends it to `node-jobs.jsonl` beside `jobs.jsonl`, once, also across
  a restart, with `node` set to the node's name and the id the node gave it. `slot usage` and
  `GET /api/usage` read both files and group by node with `--by node` (`by=node`; `local` for
  this host's own jobs); the web view's usage table has a **node** grouping. A job this daemon
  handed to a node counts once, by this host's record: the node's row of it (same node, command
  and directory, started there while it ran here) is left out. Before, `slot usage` read only
  this host's log, and no job a node ran for a caller that named it was counted.
- A remote job takes the sibling trees its repository's `.slot.toml` declares:
  `trees = ["../../specs", "../driver"]`, paths relative to the repository's root or absolute.
  In same-path mode the client syncs each to its own path on the node before the job, with its
  git directory, under the bounds of the job's own tree, so a gate that reads a sibling checkout
  or builds `--manifest-path ../driver/Cargo.toml` runs on a node instead of with `--here`. Each
  declared tree passes the checks of the job's tree (same-path root, one work tree, the
  never-sync list for it, its git directory and its lock files' git dependencies) and the
  `origin:` patterns against its own remotes; a refused one keeps the job here with the rule and
  `(declared tree <path>)` as its reason, and nothing is synced. A declared tree that does not
  exist ends a remote job with exit 3 and its path; without same-path mode a job that declares
  trees does not start (exit 3). The node gets each tree as it is here: a `git fetch` there
  fails. The job's record names the trees (`extra_trees`) and `slot status` shows them as
  `trees: …`. A same-path sync of a tree beside the job's own now takes a lock per path, as a
  git directory's did, so two jobs that share a sibling do not rsync into it at once.

- Node provisioning: the config key `CLANG_VERSION` (a major such as `22`) makes the `clang` on
  a job's PATH that packaged major instead of the distribution's default (clang 15 on Amazon
  Linux 2023, whose JSON syntax tree a consumer could not read). `provision.sh` installs the
  packages `clang<major>` and `clang<major>-libs` and links `clang`, `clang++` and `clang-cpp`
  in `/usr/local/bin` to `/usr/bin/clang-<major>`, `clang++-<major>` and `clang-cpp-<major>`.
  `check` names a missing or wrong link and a `clang --version`, run as the build user, that
  does not name the major; `apply` sets the links, only to a binary that is there, and leaves a
  real file at a link's name (`failed`). `conf.sh` refuses a value that is not digits. Empty or
  absent, the distribution's clang is left alone; a key taken out leaves the links as they are
  (`contrib/node/README.md`). The clang packages go in a dnf transaction of their own: on Amazon
  Linux 2023 `clang21` and `clang22` conflict with the base clang 15's
  `clang-resource-filesystem` (`clang20` does not), and the conflict now fails them alone with
  dnf's conflict line instead of every package missing beside them.

## 0.40.0 — 2026-11-26

- Releases carry static binaries: `slot-<version>-x86_64-unknown-linux-musl.tar.gz` and
  `slot-<version>-aarch64-unknown-linux-musl.tar.gz` beside the two gnu archives, all four in
  `SHA256SUMS`. A gnu binary names the glibc versions of the image it was built on and stops on
  a host with an older one (`version 'GLIBC_…' not found`); a musl binary loads no library and
  runs whatever C library the host has, Alpine included. The release workflow builds each
  musl target on the runner of its architecture, as it builds the gnu one, proves the binary
  static (`.github/scripts/static-binary.sh`: no `NEEDED` entry and no program interpreter in
  its ELF headers) and runs `slot --version` in an Alpine container named by digest; the answer
  must be the tag. The bundle job fails when one of the four archives is missing. Which archive
  a host takes is in Getting started (`website/docs/getting-started.md`). Where a gnu binary
  runs it stays the one to take: with musl's allocator the daemon ended a burst of 400 jobs on
  16 slots at 75 jobs a second, the gnu build at 86.
- Remote mode: a job that a deny list keeps on this machine (a tree on the never-sync list, a
  denied git dependency of a `Cargo.lock`) runs in this machine's pool also when the caller's
  environment carries `SLOT_SPILLED`. The client read that variable alone as the mark of a job
  this machine's daemon had handed to a node: it printed `slot: git dependency denied: <source>:
  the tree is not synced to <host>`, ended with exit 3 and left the job to that daemon to queue
  again. A wrapper that sets `SLOT_SPILLED` beside `SLOT_HOST`, so that a failed remote start
  never runs here, has no such daemon, and the job ran nowhere. Now only the client the daemon
  started itself for a handed job ends that way (it has `SLOT_PHASES_FILE` too); every other
  call prints the line with `; running on this machine` and runs the job here. Its record names
  the deny reason in `local_reason`, also on a daemon with a node, where a request with
  `SLOT_SPILLED` in its environment was labelled `sent back by a node` before any reason the
  client named. Unchanged: a remote start that failed (ssh, the sync, a node that did not start
  the job) ends with exit 3, and `slot --here` says nothing about a node.
- `contrib/cache-key-probe.sh both <package> <tree>`: three new worktrees of the tree's
  repository, each on a branch of its own with a test that prints that branch's name, build in
  generic jobs that bind their own `<worktree>/target` at one absolute path
  (`/mnt/slot-probe-target`, `PROBE_VIEW`) in a mount namespace of the job alone (bwrap, else
  `unshare`; no root, nothing changed on the machine). Worktree 1 builds alone, worktrees 2 and 3
  then build and run the test at the same time. Exit 0 when each of the two ran the test binary
  of its own branch and neither log has a line waiting for a file lock; it prints the package's
  time for each and how many library units were served. `PROBE_SHARE_TARGET=1` is the negative
  control (one directory for all three: exit 1). An sccache server outside the view does not see
  the path in its default mode (`error writing dependencies to …: No such file or directory`),
  so the builds set `SCCACHE_CLIENT_SIDE=1` (`PROBE_VIEW_ENV`). Measured on a build node:
  `serde_json` 0.73 s in the first worktree, 0.17 s and 0.17 s in the next two, where two trees
  without the view took 0.69 s and 0.69 s. Nothing in slot changes; the numbers and the
  proposal are `docs/design.md` § 28.
- Node provisioning: a node whose config names them in the new key `EXTRA_TOOLS` gets
  Erlang/OTP 29.0.6, Elixir 1.20.4 (the precompiled release for OTP 29), Gleam 1.19.0 and Odin
  dev-2026-09, each pinned in `provision.sh` by version and SHA-256, with `erl`, `erlc`,
  `escript`, `elixir`, `elixirc`, `mix`, `iex`, `gleam` and `odin` linked in `/usr/local/bin`,
  which is on the PATH of every job. A node without the key gets none of them. Erlang/OTP is
  built once on the node from the source tarball of its release, as the build user: upstream
  publishes no Linux binary, and the prebuilt builds for Ubuntu did not load their crypto
  library, or did not start, with a node's OpenSSL and glibc. Its build needs `ncurses-devel`,
  which the node names in `EXTRA_PACKAGES`; `check` and `apply` name the package when it is
  missing. Elixir, Gleam and Odin are release archives, installed by the code of the other
  archive pins (Elixir's is a zip). `toolchains.sh` prints `tool erlang`, `tool elixir`,
  `tool gleam` and `tool odin` lines, so `push.sh check` compares the four between the
  workstation and the node (`contrib/node/README.md`).
- Remote mode: a `go build -o <path>` or `go test -c -o <path>` that exits 0 leaves what it built
  at the same path in the caller's checkout, with mode and modification time. Before, the file
  stayed on the server whenever the path lay in a directory the sync leaves out (`target/`,
  anything in `.gitignore`), and the job still ended with exit 0. `-o <path>` and `-o=<path>` are
  read against the directory of the call (after `-C`). For a directory, slot lists it on the
  server before the job and after it and copies the files that are new or whose size or
  modification time changed, and no other file of that directory; the top of the checkout
  (`-o .`) is such a directory. A directory on the path that is a symlink in the checkout stays
  a symlink (the copy goes into the directory as this machine resolves it). A path outside the
  checkout, a job that did not exit 0, `go run`, `go vet`, a `go build` without `-o`, a `go test` without
  `-c`, and a `go test -c` without `-o` (its `<package>.test` stays in the working directory on
  the server) copy nothing and print nothing. `SLOT_NO_PRODUCTS=1` turns it off, as for cargo. A
  listing or a copy that fails prints `slot: artifacts not fetched: <path>: …` and turns exit 0
  into 1; a single file needs no listing before the job, so a failed one is listed again after
  it.
- Remote mode: a cargo job, cargo inside a generic job and the jobs of another tree of the
  repository get the same `CARGO_*` variables, so a compile cache that keys them (sccache keys
  every `CARGO_*` variable of the compiler's environment) can serve a crate one of them built to
  the others. Two changes. For a tree mirrored at the same path, the job gets no
  `CARGO_TARGET_DIR` when it builds into the directory cargo resolves by itself (`target` beside
  the workspace's root manifest); before, it got `CARGO_TARGET_DIR=<tree>/target`, one value per
  tree; the server daemon's own `CARGO_TARGET_DIR` and `CARGO_BUILD_TARGET_DIR` are removed
  from it too. A caller that set `CARGO_TARGET_DIR`, or whose cargo configuration names another
  directory, still gets the variable with that directory, and so does a job for which
  `cargo metadata` failed on the caller's machine (`target` beside the nearest `Cargo.lock` is
  then a guess that a cargo configuration in the tree may contradict). And a cargo job gets no
  `CARGO_NET_OFFLINE=true` after its fetch: cargo inside a generic job never had it. The fetch
  once per `Cargo.lock` stays; its line now ends after the time (`slot: new Cargo.lock on this
  mirror: cargo fetch took 2.1 s`). A job whose crate is missing after the fetch now downloads it
  where it failed before; a `CARGO_NET_OFFLINE` of the caller's own reaches the job. The job's
  record, eviction and the products read the target directory as before. Not changed: a tree
  mirrored below the workspace root gets `CARGO_TARGET_DIR=<cache-root>/target/<id>`, and a
  sandbox with fixed paths `/work/target`. Needs this release on the server and on the client:
  the client says whether the directory is cargo's own (`workspace.target_default`), and a server
  that gets no word exports the variable as before. The environment reference lists what slot
  sets in a job and what that means for the cache key.
- The gate runs its three shell tests through `contrib/shell-tests.sh`: under dash where dash is
  on PATH, else under `sh`, each test once, and its first line says which shell ran them. The
  forge's `sh` is dash and a node's or a workstation's may be bash; a test of
  `toolchains-refresh.sh` passed under bash and failed on the forge. `contrib/node/provision.sh`
  builds dash 0.5.12, the release of the forge's runner image, from its source tarball with a
  pinned SHA-256 and links it as `/usr/local/bin/dash` (never as `sh`); `toolchains.sh` prints
  `tool dash <release>`.
- Node: one `apply --drain` is enough for the core pattern. The pattern was loaded only inside
  an `apply`, and after `apply --drain` the units restart later by themselves, so
  `kernel.core_pattern` stayed a pipe (`drift: core: ...`) until a second `apply`. The step
  before the start of `slot-node.service` now loads `/etc/sysctl.d/60-slot-core.conf` at the end
  of a drain, under the condition `apply` checks: `sccache-node` runs with the soft core limit 0
  and `slot-node.service` starts with it.
- Node: the config key `SLOT_TARGET` names which archive of the slot release
  `contrib/node/provision.sh` installs: `x86_64-unknown-linux-gnu` (the default, as before) or
  `x86_64-unknown-linux-musl`, the static build, checked against its own line of the release's
  `SHA256SUMS`. Both builds print the same version, so `check` and `apply` read the build from
  the binary at each path and from the running daemon, and a change of the key at one version
  installs the other archive and restarts the daemon.
- Node: Firefox. `firefox` is a name of the config key `EXTRA_TOOLS`, beside `erlang`, `elixir`,
  `gleam` and `odin`: one key names every optional tool of a node, and a name with no pin in
  `contrib/node/provision.sh` is refused. `firefox` there installs Mozilla's archive of Firefox
  159.0, checked
  against the SHA-256 of the release's `SHA256SUMS`, into `/usr/local/firefox-159.0`, links
  `/usr/local/bin/firefox`, and installs the packages it loads (`gtk3`, `alsa-lib`, `libX11-xcb`,
  `dbus-libs`, and `xz` for the archive). A consumer's browser tests start `firefox` by name and
  failed on a node, which had none. `check --canary` starts it headless as the build user until
  it listens for WebDriver BiDi; `toolchains.sh` prints `tool firefox <release>`.
- Node: sdkman's `current` link of Groovy. `contrib/node/provision.sh` links
  `~/.sdkman/candidates/groovy/current` to the version of the groovy line of `HOME_PINS`
  (`2.4.10`) as the build user, so a job that carries the workstation's
  `GROOVY_HOME=~/.sdkman/candidates/groovy/current` finds the tree; the path did not exist on a
  node. A missing link or one to another version is drift; a directory there is left alone.

## 0.39.1 — 2026-11-26

- The release workflow installs `ess` before it runs `task check`, as the pull-request gate
  does. The release run of the tag 0.39.0 stopped in its gate with `"ess": executable file not
  found in $PATH` (the UI-spec check), so 0.39.0 has a tag and no release: 0.39.1 is the first
  release with the changes listed under 0.39.0. A test compares what the two workflows do before
  `task check`, step by step.

## 0.39.0 — 2026-11-26

- Remote mode: a job sent to a server whose daemon does not answer waits and is sent again. A
  daemon that was told to stop removes its socket and lets its jobs end before it starts again,
  and a reloading one drops a job it had queued; the call then ended at once with `slot:
  connection to daemon lost` and exit 3. Now the client prints once `slot: waiting for <host>:
  its daemon does not answer (a restart or a drain); the job is sent again when it answers` and
  sends the same request every 5 s, without a second sync, until the daemon takes it. After
  `SLOT_NODE_WAIT` (default `35m`; `0` = no wait, as before) the job did not start: `slot: remote
  build on <host> did not start (its daemon did not answer within 35m)`, with the rules of
  `SLOT_REMOTE_FALLBACK` unchanged. Not sent again: a job whose process had started, a call that
  got a signal (128 + signal), and one whose ssh failed itself (exit status 255). A job this
  machine's daemon handed to a node does not wait, whatever `SLOT_NODE_WAIT` says: its client
  ends with exit 3 at once and the job is queued here again, as before. A request that could not
  be written to the connection no longer counts as a job that ran: nothing is copied back after
  it.
- Eviction on a daemon that runs remote jobs. A job that arrives with a workspace has no
  `target_dir`, only `node_target_dir`, and eviction read `target_dir` alone: a build server's
  daemon knew no target directory and never deleted one (461 GB used on the node where this was
  seen). Now a finished job that arrived with a workspace makes the directory it built into known
  to eviction, under the same rules as a local one; a directory under the daemon's cache root is
  left to the cache's own size limit, and a running job's directory is the one the daemon gave
  it, whatever its client's environment names. A look that knows no target directory that exists
  measured nothing and stored 0 bytes as the free space, which `slot status` printed as `disk:
  0.0 GB free, under 50.0 GB ...: deleted 0 target dir(s), 0.0 GB`. The report now carries
  `unmeasured`, and the line reads `disk: no target dir known, nothing measured (eviction below
  50.0 GB, raised from 40.0 GB to the disk hold's mark)`, or `none of the 3 known target dir(s)
  exists, nothing measured`.
- `contrib/cache-key-probe.sh <mode> <package> <tree A> [<tree B>]`: builds one package twice
  against the live compile cache, each run with a `--cfg` name of its own so that the first build
  is a compile, reads the package's time from cargo's timing report and exits 0 when the second
  build took at most a third of the first, 1 when it compiled again. Modes: two trees (`tree`),
  two values of `CARGO_TARGET_DIR` (`var`), two `--target-dir` values (`flag`), a runner variable
  (`runner`), two profile names (`profile`), a cargo job then cargo inside a generic job
  (`jobkind`). Not part of `task check`: it needs a live cache. Today `flag` passes and `var`
  fails: sccache hashes every `CARGO_*` variable into a Rust key.

- `contrib/node/toolchains-refresh.sh NODE [SECONDS]` and the user unit
  `contrib/slot-toolchains-refresh@.service`: on the workstation, every 60 s, write the
  toolchain manifest of this host (`toolchains.sh`) and fetch the node's into
  `~/.local/state/slot`, each through a temporary file of the run's process and a rename. A
  failed run, a node that does not answer within 60 s, and an empty file or one over 1 MiB keep
  the manifest that is there, and stderr names the reason. One state directory serves one node:
  the loop holds a lock, and a second loop or a run for another node exits 2, after which the
  unit does not start it again. The unit reads its PATH from
  `~/.config/slot/node/toolchains-refresh.env`: a user unit does not get the PATH of a login
  shell, and the `helm` line of the manifest follows the PATH (v3.8.1 against v4.3.0 on one
  host). The script ran as a loop started by hand, which a restart of the machine ended.

- Node drain: `provision.sh apply --drain` (also `bundle CONF apply --drain`) makes a pending
  restart of `slot-node.service` or `sccache-node.service` happen on a node that never has an
  empty pool; on one node `apply` ran 10 times in 29 minutes with 5 to 14 jobs each time, and the
  restart never came. With jobs in the pool it sends SIGTERM to the daemon process alone
  (`systemctl kill --kill-whom=main`) and prints `draining: slot-node: <n> job(s), restart by
  <UTC time>`: the daemon takes no new job, lets its jobs end and exits, and systemd starts the
  unit again with the unit file and groups of that moment. No job is signalled before the bound:
  after `DRAIN_MAX` (new config key, `1m` to `24h`, default `30m`) a transient timer restarts the
  unit if the same daemon process still runs, and leaves another one alone. The unit runs
  `provision.sh start-pre` as root before each start (`ExecStartPre`): a pending restart of
  `sccache-node` happens there, with no daemon of the pool running. During a drain `check` has
  one `drift: drain:` line with the jobs left and the time, `check --canary` no `ok` line for
  the core limit and the load, and a second `apply` prints the `draining:` line and signals
  nothing. Without `--drain` nothing changes.

- Node run-time limit: `provision.sh` sets the run-time limit of the node's pool once
  `slot-node.service` runs, `slot run-limit <duration> --max <duration>` as the build user. A
  node's daemon had no limit and let a job name up to 1 h; jobs ran 23 minutes there. New config
  keys: `RUN_LIMIT` (seconds, or a number with `s`, `m` or `h`; default `10m`; `off`) and
  `RUN_LIMIT_MAX` (the most a job names with `slot --timeout`; default `30m`; not shorter than
  `RUN_LIMIT`). `check` asks the daemon (`GET /api/run-limit` as the build user, 5 s at most)
  and compares seconds (`drift: run-limit:`); a daemon that gives no answer is drift. Setting
  the limit ends no job that runs: the daemon fixes it into a job when the job starts.

- Node `GO_ROOT`: a new config key for the directory the go archive is unpacked into, for a
  node whose `go env GOROOT` must answer the path the workstation's go answers (`/usr/lib/go`
  against the node's `/usr/local/go-<version>`); a consumer whose output carries that path
  could not build on the node. The archive is a real directory there with the mark
  `.slot-archive`, `check` compares what `go env GOROOT` answers the build user, and a path
  that exists without the mark, is a symbolic link or belongs to a package is not written to
  (`failed: archive:go: GO_ROOT ...`). The old `/usr/local/go-<version>` is removed when the
  pool counts no job (`pending: archive:go: ...` until then, which `check` prints too and does
  not count as drift). `toolchains.sh` prints one more line, `goroot <path>`; the `go` line is
  unchanged. Empty, the default, changes nothing.

- Node `musl-gcc`: `provision.sh` builds musl 1.2.6, the release the workstation has, from its
  SHA-256 pinned source tarball (`MUSL_PIN`) into `/usr/local/musl-1.2.6` and links its wrapper
  as `/usr/local/bin/musl-gcc`. Amazon Linux 2023 packages no `musl-gcc`: a build for
  `x86_64-unknown-linux-musl` with `CC_x86_64_unknown_linux_musl=musl-gcc` stopped with `failed
  to find tool "musl-gcc"`. The checksum is compared before anything is unpacked, the build user
  builds (`make -j4`: 31 s on a node of 32 CPUs at a load of 58 to 68, 104 s with one job) and
  root copies the result. The build runs once; `check` reads the link, the release the loader
  names and the wrapper's answer (`drift: musl: ...`), and `check --canary` compiles one C file
  that includes `stdio.h` with `musl-gcc -static` as the build user and runs it (`canary: ok:
  musl: ...`). `toolchains.sh` prints `tool musl <release>`, which `push.sh check` compares, and
  its `c musl-gcc` line reads the wrapper in `/usr/local/bin` too.

- Node CPU limit: `provision.sh` sets the CPU limit of the node's pool once `slot-node.service`
  runs, `slot cpu-limit <CPUs> --pressure <percent>` as the build user, so the daemon holds a
  queued job while the host is busy. On a node of 32 CPUs and 32 slots, 14 jobs ran about 76
  threads at a load of 68 to 97, and no limit was set. New config keys: `CPU_LIMIT` (busy CPUs
  from 1, one decimal; default 80 % of the CPUs found, 25.6 on 32; `off`) and `CPU_PRESSURE`
  (percent over 0, at most 100; default 20; `off`). The pressure default is from 15 rounds
  within 7 minutes on one node of 32 CPUs (16 cores) without a CPU limit, with a fixed CPU
  workload run 8 wide: every round had 31.7 to 32.0 of 32 CPUs busy; in 8 rounds at a pressure
  of 21.8 to 43.5 % (7 to 11 jobs, load 53 to 58) the workload took 455 to 539 ms, median 490
  ms, and in 5 rounds at 65.0 to 76.5 % (12 to 14 jobs, load 72 to 78) 701 to 2186 ms, median
  981 ms. Every CPU was busy at the lowest pressure seen (21.8 %), so the default mark is 20;
  nothing was measured below 21.8 % or with a free CPU. `check` asks the daemon which marks it holds
  (`GET /api/cpu-limit` as the build user, 5 s at most; root opens no file of the build user)
  and compares them as numbers (`drift: cpu-limit:`); a daemon that gives no answer is drift
  with a line that says so. `apply` with `slot-node` not active prints `failed: cpu-limit:`.
  `check --canary` reads the 5-minute load average: over
  2.5 per CPU (80 on 32 CPUs) is drift, else a `canary: ok: cpu-limit:` line; a test step that
  ran 12 to 19 s at a load of 48 to 72 ran 182 s and 258 s at 85 to 97.

- Node credential tools: `glab` and `gh` on a node are scripts in the store's `nodebin`, first
  on a job's PATH, that print one line on stderr and exit 255: the tool works with a credential,
  no credential goes to the node, and the step runs on the workstation (`slot --here <command>`
  or `.slot.toml` `local = [...]`). A consumer's task that called `glab api` on the node went on
  with an empty answer and ended in the stack trace of its next command.

- Node core dumps: `provision.sh` writes `/etc/sysctl.d/60-slot-core.conf`
  (`kernel.core_pattern=core`) and loads it when the pattern is a pipe, and `slot-node.service`
  and `sccache-node.service` get `LimitCORE=0:infinity`: the soft limit is 0, and a job that
  wants a core file raises its own (a process in a container a job starts keeps docker's core
  limit). A bare node pipes every core to `systemd-coredump`, and the kernel runs a pipe handler
  whatever the core limit is: an aborted process was reaped 142 to 256 ms later on an idle node
  and up to 3.5 s later with 24 at once, and a consumer's tests timed out under load. Under the
  pattern `core` a process whose limit is not 0 writes a core file, so the pattern is loaded
  only when both units run with the soft limit 0: `check` names a running unit with another
  limit, `apply` restarts it when no job runs and loads the pattern in the same run, and with a
  job running it prints `pending:` lines and leaves the pipe. A restart of `sccache-node` now
  waits for an empty pool like one of `slot-node`. A pattern that is neither a pipe nor `core`
  stays; with no sysctl file there none is written (`kept: core:`), and a file that is already
  there makes the pattern `core` at the next boot. `check --canary` times an aborted process
  under the soft core limit 0, the quickest of 5, and reads the core limit of the running
  `slot-node`: over 50 ms or a limit that is not 0 is drift, else a `canary: ok: core:` line.

- Node yarn: `provision.sh` installs yarn 1.22.22, the release the workstation has in
  `/usr/bin`, as an archive pin (the npm tarball, SHA-256 pinned), with `bin/yarn.js` linked as
  `/usr/local/bin/yarn` and `yarnpkg`. A consumer's `task install` found no `yarn` on the node.
  `toolchains.sh` prints `tool yarn <version>`, so `push.sh check` compares it. Both read the
  version with `YARN_IGNORE_PATH=1`: a `yarn-path` in a `.yarnrc` does not answer for it.

- Node role: `contrib/node/role.sh` gives a node an IAM role and an instance profile of its own
  (`slot-node-<name>`) with one customer-managed policy, `slot-node-agent`: the 11 actions the
  Systems Manager agent needs for its heartbeat, Run Command and Session Manager, without
  `ssm:GetParameter`, `ssm:GetParameters` and `ssm:GetDocument`, which the managed policy
  `AmazonSSMManagedInstanceCore` allows. It also sets the instance's metadata service to tokens
  required and hop limit 1. `plan` prints the `aws` commands, `check` reads the account, `apply`
  makes what `check` names, except an inline policy of the role and another role in the profile,
  which it names and leaves. `provision.sh` reads the instance profile, the role it gives out and
  the answer to a request without a token from the metadata service, and puts the build user in
  group `docker` only under the node's own profile and role (new config key `INSTANCE_PROFILE`;
  default `slot-node-<NODE_NAME>`) or on an instance without a profile, and only when the service
  refuses a request without a token; otherwise `drift: role:` and, in `apply`, `failed: role:`
  with no group added and no restart of `slot-node` for it.
  `provision.sh check CONF --canary` starts one container as root on the host network that takes
  the role's credentials and asks Systems Manager for a parameter: a refusal of that call, or an
  instance without a role, is `canary: ok`; an allowed call or a run that tested nothing is
  drift. `provision.sh` refuses an option it does not know.

- Node docker: `provision.sh` installs the distribution's `docker` package, enables and starts
  `docker.service` and puts the build user in group `docker`, so a job that starts containers (a
  consumer's OCI lane) runs on the node; `slot-node` restarts when its process started before
  the group change, at a moment no job runs. `slot-imds-containers.service` puts a reject rule
  for the instance metadata service into `DOCKER-USER`, a drop-in makes `docker.service` require
  it, and `check` reads the rule back. `slot-docker-prune.timer` runs every 10 min: with no job
  in the pool it removes every container (a job that ended left it); while docker stores more
  than `DOCKER_GB` (new config key, default 10) it removes old stopped containers and the unused
  build cache, and with no job in the pool every unused image and volume. A member of group
  `docker` is root on the node, and the instance must require IMDSv2 (README). A unit that does
  not start is now a `failed: unit:` line.

- Node Groovy: `provision.sh` installs the Groovy 2.4.10 binary distribution (Maven Central,
  SHA-256 pinned) at `~/.sdkman/candidates/groovy/2.4.10` (`HOME_PINS`, new strip kind `zip1`),
  where a consumer's tasks read `embeddable/groovy-all-2.4.10.jar` and `bin/groovyc`; those tasks
  ran on the workstation because the node had no Groovy. `toolchains.sh` prints
  `tool groovy-all-<version> <digest of the jar>`, so `push.sh check` compares it.

- Node helm: `provision.sh` installs helm v3.8.1, the release the workstation runs, as an archive
  pin (the static binary of `get.helm.sh`, SHA-256 pinned) linked as `/usr/local/bin/helm`. A
  consumer's chart check (`helm lint`, `helm template`) had no helm on the node. `toolchains.sh`
  prints `tool helm <version>` and `tool pnpm <version>`, so `push.sh check` compares both.

- `GET /api/jobs` answers every job the daemon holds as one array, running and queued first,
  then the ended ones newest first; `GET /api/jobs/{id}` answers one job, or 404.

- The web view has a job list (`#/jobs`: running, queued and ended jobs, a search and a state
  filter) and a job detail (`#/jobs/<id>`, with the job's live output). Both pages are generated
  from the UI spec `spec/ui/slot.ui.yaml` by `b10x-slot-docs ui-pages` into
  `ui/src/generated/`; `task check` regenerates and compares them, and checks the spec with
  `ess ui check`. Their column widths, one-line cells, badges and the colour per value come from
  two theme files of the uxui repository (`ui/src/uxui/dense.css`, `slot-jobs.css`, copied at a
  named commit): the pages write the uxui class hooks (`uxui-dense`, `uxui-field-<field>`,
  `uxui-as-<as>`, `uxui-badge`, `data-uxui-value`). The theme draws the toolchain's colour mark,
  so the three toolchain host slots are gone; a toolchain other than rust and go shows grey.

- Node aep for runbook's driver: `provision.sh` installs the aep 0.80.0 release binary at
  `~/.cache/sdc/aep/0.80.0/x86_64-unknown-linux-gnu/aep` (`HOME_PINS`, the archive SHA-256 of
  the driver's `aep-pin.json`), where its tests look; the driver compares the file's digest with
  the pin, so the source-built aep on the node's PATH could not fill it. `toolchains.sh` prints
  `tool sdc-aep-<version> <16 hex digits of the SHA-256>` for each such file, so `push.sh check`
  covers it (copy `toolchains.sh` to `~/.local/share/slot/` after the merge).

- Node pnpm: `provision.sh` installs pnpm 11.9.0, the release the workstation runs, as an archive
  pin (the npm tarball, SHA-256 pinned) and links `pnpm` and `pnpx` in `/usr/local/bin`. A
  repository's `pnpm` step (spindle's `task ui`) exited 201 on the node.

- Node home trees: `provision.sh` installs the ess releases 0.97.4, 0.98.0, 0.99.1 and 0.99.4 in
  `~/.local/share/ess-versions/<version>/ess` and `@types/node` 26.3.0 with `undici-types` 8.3.0 in
  `~/.local/share/ess-node/node_modules` (`HOME_PINS`, SHA-256 pinned). A repository that calls an
  ess release by that path, and the TypeScript cases of ess that read `ESS_TYPES_NODE`, found
  nothing on the node. The Playwright browsers are in the same list: the Chrome for Testing
  headless shell of revision 1254 (Playwright 1.65.0, 158.0.8127.18) and 1234 (1.62.1,
  151.0.7922.34) in `~/.cache/ms-playwright/chromium_headless_shell-<revision>`, from the pinned
  zip with the two marker files Playwright looks for. Playwright's own `install` does not know
  Amazon Linux. `unzip` is a base package.

- Node rust default and `libubsan`: `provision.sh` runs `rustup default stable` when
  `RUST_TOOLCHAINS` has `stable` (rustup had made 1.85.0, the first toolchain installed, the
  default; the workstation's is `stable`); `check` names a different default (`rust:default`).
  `libubsan` is a base package.

- Node `make` 4.4.1: `provision.sh` builds GNU Make 4.4.1 from its SHA-256 pinned tarball and
  links it as `make` and `gmake` in `/usr/local/bin`. The node's make 4.3 does not read the
  `--jobserver-auth=fifo:` form of `MAKEFLAGS`, so cmake and make builds did not use the pool.
  `toolchains.sh` prints a `tool make` line, so `push.sh check` names a difference.

- Node `aep` 0.80.0: `provision.sh` builds it on the node, as the build user, from the commit of
  the release tag (`SOURCE_PINS`: `cargo install --locked --git … --rev …`), because the release
  binary needs glibc 2.39 and the node has 2.34. `check` reads `aep --version`.

- Node jobs started by the workstation's shims: they name the real binary by absolute path, so a
  node without `/usr/bin/cargo` refused every cargo job ("cargo fetch --locked failed:
  /usr/bin/cargo: No such file or directory"). `provision.sh` links `/usr/bin/cargo`,
  `cargo-clippy`, `cargo-fmt`, `clippy-driver`, `rustc`, `rustdoc`, `rustfmt` and `rustup` to the
  build user's rustup proxies and `/usr/bin/go`, `gofmt` to `/usr/local/bin`; it never replaces a
  real file.

- Node CLIs the workstation has on PATH: `provision.sh` installs `ess` 0.99.2 and `cargo-about`
  0.9.1 (tool pins, SHA-256 from the release's checksum file) and `yq` v4.30.8 of mikefarah
  (archive pin, linked as `yq`), the packages `glibc-static`, `bubblewrap` and `socat`, and puts
  `/usr/sbin` in the job PATH. `toolchains.sh` prints a `tool` line for `ess`, `aep`, `yq` and
  `cargo-about`, so `push.sh check` names a difference. `aep` has no archive pin: its release
  binary needs glibc 2.39 and the node has 2.34 (it is built from source, see above).

- Node tools of the consumers' test lanes: `provision.sh` installs `typescript` 6.0.3 (`tsc`),
  `prettier` 3.8.1 and `esbuild` 0.28.2 from their npm tarballs (SHA-256 pinned, into
  `/usr/local/<name>-<version>`, linked in `/usr/local/bin`; `path:name` in an `ARCHIVE_PINS` line
  names the link), and `zstd` and `python3` as base packages. `toolchains.sh` prints a
  `tool <name> <version>` line for each tool and `push.sh check` compares them. `push.sh check`
  no longer reports a rust toolchain that only the node has (1.85.0 for an MSRV job).

- Node parity of rust toolchains: the `rust` line of `toolchains.sh` lists the installed targets and
  `clippy`, `rustfmt`, `rust-src` and `llvm-tools` (sorted, comma separated; `rust-docs` and the
  manifests are left out) in place of a digest, so a difference in `push.sh check` names the
  target. `RUST_TARGETS` and `RUST_COMPONENTS` take `<toolchain>:<name>,<name>` entries beside bare
  names, so a node mirrors the targets and components each workstation toolchain has; the prefix
  must be a word of `RUST_TOOLCHAINS`, and an entry with a comma but no prefix, with two colons or
  with an empty name is refused. A target a toolchain has beyond its entries (the host's aside),
  and a clippy, rustfmt, rust-src or llvm-tools component beyond them, is surplus: `check` names
  it and `apply` removes it (`rustup target remove`, `rustup component remove`).

- Node provisioning, from a review: tests run the real download paths (slot, pinned tools,
  rustup-init, go and node) against a file with the wrong SHA-256 and see nothing unpacked or run;
  `apply` restarts `sccache-node` when its unit changed and `slot-node` when its unit, its
  arguments or the slot binary changed and no job runs (else `pending: running: ...`), and `check`
  names a running unit whose loaded definition (`systemctl show`), process environment or slot
  version is not what its file and the config say; each rust toolchain that is there gets the
  `RUST_COMPONENTS` and `RUST_TARGETS` it lacks (`rustup component add`, `rustup target add`);
  `tar` as root takes no owner from an archive and unpacked trees lose setuid and setgid; commands
  of the build user run with a clean environment (`env -i`, the units' `PATH`) and their own
  session (`setpriv --setsid`); the metadata service is closed and read back before the key,
  rustup or a pinned tool goes in (`failed: imds:` otherwise); the units' `PATH` puts the store's
  `nodebin`, the user's `~/.cargo/bin` and `/usr/local/bin` ahead of `/usr/bin` and drops
  `/usr/local/go/bin`; `push.sh` drops control characters from the node's output and is documented
  as a version parity report, not an integrity check; `EXTRA_PACKAGES` is validated like the
  `RUST_*` keys (letters, digits, `.`, `_`, `+`, `-`, no leading dash).

- A build node starts bare and `provision.sh apply` makes it complete; nothing is copied from the
  workstation to a node any more. `slot-node` and `sccache-node` use the node's own `/usr` and
  `/etc` (no `rootfs` binds, no wait for a copy) and start on the first `apply`. New `p_rust`
  installs rustup 1.29.3 (checked against its SHA-256) for the build user into the store, then
  each toolchain of `RUST_TOOLCHAINS` with `RUST_COMPONENTS` (default `clippy rustfmt`) and
  `RUST_TARGETS`; `check` names `rustup` and `rust:<name>` when missing. `sccache` joins the
  pinned tools and `sccache-node.service` runs it from the store's cargo bin. Everything else
  comes from `EXTRA_PACKAGES`. `toolchains.sh` prints go, node and the C tools by version and
  drops the digests of `/usr`, `/etc` and the mingw sysroot. `push.sh` keeps only `check`
  (the rust, go and node lines and the pinned tools' releases) and `compare`; `apply` and `bins`
  are gone, and so are the config keys `HOME_COPIES`, `ETC_EXTRA` and `SKIP_BINS` (a config file
  that sets one is refused) and `/etc/slot-node/copies`.
- The node carries the workstation's go and node releases: `ARCHIVE_PINS` in `provision.sh` (go
  1.27.1 from go.dev/dl, node v22.23.3 from nodejs.org/dist) are checked with `sha256sum -c
  --strict`, unpacked as root into `/usr/local/<name>-<version>` and linked into `/usr/local/bin`;
  `check` names a missing link or another version. `cargo-nextest` 0.9.143 and `task` 3.54.0 join
  the pinned tools (`task --version` prints the bare version, read as `task <version>`).
  `toolchains.sh` prints the go line as the bare version (`go go1.27.1`, cut at the first `-`) and
  looks in `/usr/local/bin` first. `node.conf.example` lists the consumers' rust toolchains, the
  `wasm32-unknown-unknown` target and the dnf packages; a job that needs a package Amazon Linux
  2023 lacks (mingw, `musl-gcc`, `dash`, `mawk`, `erlang`, `elixir`, `odin`, `gh`) is held by name.
- The git dependencies of a remote job reach the node with it. Before the job is placed (remote
  mode, and a job the daemon hands to a node), the client reads every `Cargo.lock` the sync
  sends, takes the `git+` sources and their locked revisions, maps each to its cargo git
  database entry with `cargo metadata`, runs `cargo fetch --locked` here for a lock file whose
  revision is not in this machine's database, asks the node which entries lack their revision
  (`slot __cargo-git`, answered with entry names only), and copies only those into the node
  account's `~/.cargo/git/db`: `slot: git dependencies: N copied to <host> in S s`. Only
  `objects/`, `refs/`, `packed-refs` and `HEAD` cross, never `config`. A node answer that names
  an entry not asked for refuses the job. A wrapper's inner cargo call on a node without a way to
  a private forge now finds its revision there. `slot shell` admits the probe and a copy into one
  database entry that is not a symbolic link, without options that follow links or delete. A
  node's copy list needs no cargo git entries.
- A `git+` source on a remote deny list keeps the job on this machine with the reason
  `git dependency denied: <source>`. `remote-deny` and `$XDG_CONFIG_HOME/slot/remote-deny-origins`
  may each hold `/abs/path` lines (a `git+file` source under the prefix) and `origin:<pattern>`
  lines, a shell pattern (`*`, `?`, `[...]`, as `case` matches, without regard to case) against
  the URL cargo fetches (without `git+`, query and revision), e.g.
  `origin:*git.example.org[:/]team/*`. The URL is also matched normalised, after git's
  `insteadOf` rewrite and with an ssh alias resolved. ` #` starts a comment; any other line
  keeps every job here, as does a URL that cannot be taken apart, a lock file that does not parse
  or a source without a full revision. The lists are checked again before each entry is copied. The
  tree check of `remote-deny` skips `origin:` lines without a warning. With both files naming
  nothing no lock file is read.
- An `origin:` pattern also matches a URL's host and path without user, port, trailing `/` or
  `.git`: `*git.example.org[:/]team/*` denies `ssh://git@git.example.org:2222/team/x`. A git or
  ssh lookup that fails, prints nothing or runs over 10 s, a relative cargo home, a cargo config
  that replaces a git source, or a cargo config with a top-level `include` keeps the job here. A
  pattern that names a scheme (`https://h/team/*`) also denies the same host and path over
  `ssh`, `git` and `http`, and git's `[user@host:port]:path` form is read with its port. The
  database entry is the first component below this machine's `git/checkouts/`, never a later
  `git/checkouts/` inside a checkout. `slot shell` refuses a copy when the cargo home, its `git/`
  or `git/db` is a symbolic link.
- A remote job whose tree is not one repository's work tree does not run: the same-path root or
  a directory above it, a folder outside git directly under the same-path root, or a folder
  outside git that holds a repository within two levels. `slot` prints `slot: remote build on
  <host> did not start (<dir> is not one repository's work tree (…); nothing is synced)` and
  exits with 3 before any sync. A folder that cannot be read is refused. Why: a `cargo` call
  started in a folder of several repositories synced that whole folder to the build server,
  git-ignored files included.
- The node installs `geckodriver` 0.37.1 (`TOOL_PINS`), the release on the forge runner image of
  browser test lanes that run `wasm-bindgen-test-runner` in headless Firefox; Firefox is the
  workstation's, copied with `/usr` (159.0 on 2026-11-25; the forge image has 160.0). A pin's download directory may name the version with `%s`
  (`…/download/v%s`), its archive may hold the binary at its top, and `check` reads the first
  line of `--version`. `push.sh check` prints `pin <name> <version>` for each pinned tool on the
  node and reports another release or a missing one as drift.
- Breaking: a remote job that cannot start (ssh refused or timed out, a failed sync or fetch)
  no longer runs on this machine's daemon. `slot` prints `slot: remote build on <host> did not
  start (…); the job did not run (set SLOT_REMOTE_FALLBACK=local …)` and exits with 3. The
  fallback documented since 0.8.0 runs only with `SLOT_REMOTE_FALLBACK=local`. Why: a build sent
  to a server ran on the workstation when the server could not be reached, without anyone asking.
- The node's `ess` is the workstation's again: `ess` leaves `TOOL_PINS`, `push.sh` copies it, and
  `push.sh check` compares its SHA-256 (`sum ess …`). ess chooses the release per repository
  itself (an exact `requires` runs that release from its own cache, a line pin the base), so one
  base on both machines gives one choice. A single pinned ess 0.99.1 refused a repository whose
  line pin `0.98` ran under `--strict-requires`.

## 0.38.0 — 2026-11-25

- `slot serve --min-free-disk-light <GB>` is a second disk floor for a job whose last 5 runs of
  the same command in the same repository used no compile server (`compile_server_cpu_s` 0) and
  built into no target directory. Such a job waits only below this floor; every other job, a
  first run included, waits at `--min-free-disk`. No job starts below it: it is at most
  `--min-free-disk`. The default is the value of `--min-free-disk`, so a daemon without the
  option waits as before. A job held for disk says which floor holds it: `builds need 40.0 GB` or
  `this job needs 10.0 GB (no compile in its last 5 runs)`, in its wait reason and `slot status`.
  Why: a test run of a script repository, a profiler or a documentation check writes next to
  nothing, but waited at the floor of a build.
- `contrib/node/provision.sh` installs pinned cargo tools on the node at the release its
  consumers' CI installs, from the release archive checked against its SHA-256: `ess` 0.99.1 and
  `wasm-bindgen` 0.2.130 (with `wasm-bindgen-test-runner` and `wasm2es6js`). `check` reports a
  binary whose `--version` is another release; `provision.sh pins` lists them. `push.sh` no
  longer copies the workstation's binaries of those names; `push.sh bins` lists what it copies.

## 0.37.0 — 2026-11-25

- `slot cache refused [--since 24h] [--by repo|project] [--json]` lists, per repository, the
  compiler calls the sccache servers refused to cache by reason, with hits and misses, from
  `cache.jsonl` and `jobs.jsonl` in the state directory. A minute's calls go to the jobs that ran
  in it with compile-server CPU: to one repository exactly, or split across several by each job's
  compile-server CPU rate times its time in the minute (shared, its own column). Minutes no job
  explains get a line of their own, and every reason a line with its remedy.
- `contrib/node/` provisions a cloud build node and reports where a running one differs from it.
  `provision.sh` (root on the node) sets up the instance store array, the job tmp filesystem,
  the binds of the same-path mirror roots, packages, the build user, the units, the build key and
  the slot release; `push.sh` (workstation) copies the workstation's `/usr`, `/etc` entries, rust
  toolchains and cargo tools to the node. Both have `check` (one `drift:` line per difference,
  exit 1) and `apply`. Everything private is in a config file outside the repository
  (`node.conf.example`). The node's slots follow the CPUs found. A unit rebuilds the instance
  store at boot, so a stop and start no longer leaves bind lines in `/etc/fstab` that point at
  an empty disk. `task check` runs `contrib/node/test.sh`.
- `provision.sh apply` installs the slot release into the instance store and the build user's
  home again, and reads every installed path back: a failed install exits 1 with a `failed:`
  line instead of `changed:`.
- `push.sh check` compares the copied home directories file by file (name and size): a file
  missing or of another size on the node is drift, a file a node job added there (a cache) is
  not. `push.sh compare HERE NODE` runs the comparison on two digest files.
- `push.sh apply` uses an ssh control connection of its own and ends it on exit. A control
  connection shared through the ssh config stayed logged in to the node's setup login after
  `provision.sh apply` had removed the setup key.
- `provision.sh apply` without `--open` ends every login of this boot made with the setup key that
  still runs: its logind session (every process the login started) or, without one, its
  connection; found by the key's fingerprint in the sshd log. `check` reports them.
- `provision.sh apply` writes the approved `HOME_COPIES` to `/etc/slot-node/copies`;
  `push.sh apply` prints its copy list and refuses to copy when it differs from the node's.
- `provision.sh` runs under umask 022, so a bundle's umask 077 no longer leaves `/etc/slot-node`
  at mode 700, where the build user could not read the copy list and `push.sh apply` refused to
  copy. `check` reports the directory at any mode but 755 and `apply` sets it.
- The node's line for a git or ssh call that asks for a credential names `slot --here` only for
  the step that reads a credential while it runs, never for a whole task, and sends a step that
  needs docker or a local service to `.slot.toml` `local`. Before, it offered `--here` for the
  step, and callers sent whole tasks back to the workstation with it.
- The node's cargo config turns incremental compilation off. The compile cache refuses every
  incremental rustc call; on one node 2,929 calls in 3.7 hours were refused for that reason. A
  job that sets `CARGO_INCREMENTAL` itself still overrides it.

## 0.36.0 — 2026-11-24

- Products copied back from a node no longer pile up in the local target directory. After a
  remote cargo job's products are copied back, the client removes, in each directory it copied
  into, every older file of the same target: a file named `<stem>-<16 lowercase hex>`, with or
  without an extension, for a stem it just copied, whose hash is not one it just copied.
  Directories and every other name stay, and nothing is removed for a product that did not
  arrive. Before, each rebuild of a test target under a new hash left the old binary behind, and
  the private target directories of worktrees that built on a node grew by several GB each. The
  products line names what went:
  `slot: fetched 3 artifacts, 41.2 MB, in 0.9 s; removed 2 superseded files, 38.4 MB`.
- `SLOT_NO_PRODUCTS=1` turns the copy-back off for a job: the command runs on the node unchanged
  (no `--message-format` added) and the client prints `slot: artifacts not fetched:
  SLOT_NO_PRODUCTS is set` where it would have copied.
- A changed source is never taken as built on a build node. The sync gave each file on the node
  the modification time it had on the workstation (rsync `-a`). cargo decides by those times, so
  an edit made before a build the node ran on the old content, and synced after that build, was
  older than it: cargo reported the crate fresh and ran the old code. Touching the file on the
  node did not help, because the next sync set the workstation's time again. The sync now leaves
  the node its own times (`--no-times`, with the content comparison `--checksum` as before, and
  the same for a same-path tree's extra directory): a file whose content changed gets the time
  the sync wrote it, and an unchanged one keeps its time on the node. Seeding a new worktree's
  target directory from a sibling's now sets the times of the new mirror after the copy: a
  source file with the sibling's bytes takes the sibling's time, every other one a time after
  every file of the copy, so cargo rebuilds each crate whose sources differ from the sibling's.
  The job's stderr counts those files. The copy stays a copy (`cp -a`), never a hard link into
  the sibling's target; `slot serve --seed-copy copy` takes a byte copy where the filesystem has
  no reflinks (default `reflink`: no seed there, as before).
- A job's record says where its time went. A remote job carries `sync_ms` and `sync_bytes` (the
  tree to the node, as its client measured it) and `back_ms` (the cargo products and `--fetch`
  paths back); a cargo `test`, `nextest` or `bench` job carries `compile_ms` and `test_ms`, split
  where its output shows the first test binary (cargo's `Running …`/`Doc-tests …` line, nextest's
  `Starting N tests across …` line or cargo's `build-finished` message); a remote cargo job
  carries `node_target_dir` and `seeded_from` (the sibling workspace it was seeded from, `kept` or
  `empty`). Each field is absent where it does not apply and in older lines, never 0. The node's
  record gets the sync with the request; the back time arrives after the job in a second request
  (`amend`) and is appended to the node's job log as `{"amend":<id>,"back_ms":<ms>}`, which
  readers of job lines skip and the daemon applies when it reads the log back. A job the daemon
  hands to a node gets the client's figures from the file in the new `SLOT_PHASES_FILE`. The
  `start` frame names `seeded_from`.
- A job on a build node gets a width when it starts: the node's free CPUs at that moment (CPUs
  less the busy ones of the last seconds) divided by the jobs that started in the last 5 s, this
  one counted, at least 1 and at most the node's CPUs. A job is on a node when it was synced from
  another host. It gets the width as the new `SLOT_WIDTH` (for a Playwright or Vitest config),
  `RUST_TEST_THREADS`, `NEXTEST_TEST_THREADS` and `GOMAXPROCS` (a lower count the caller set is
  raised to it) and go's `-p`; while `slot job-parallel` is on, a lower bound per job
  (`CARGO_BUILD_JOBS`, `MAKEFLAGS=-j`) is raised to it. The job record carries it as `width`.
  Before, every job got a quarter of the pool as test threads (16 on a node of 64 CPUs). Local
  jobs keep `--test-threads`, the bound and the caller's counts.
- `slot warm [DIR]`: after a merge to `main`, the checkout tells the daemon, and the daemon builds
  that tree's tests (`cargo test --no-run`, or `warm = "<command>"` in `.slot.toml`; `warm =
  false` switches it off) as a warm-up job without the client. It starts one only for a
  repository a job built on it in the last 24 hours, one at a time per repository. The job is
  queued at `low` over any priority rule and never promoted; a job of a session that still waits
  for its slots 50 ms after it queued cancels every running warm-up, which ends `cancelled` with
  the new `cancel_reason` `preempted by job <id>`. On a node a warm-up that ends with exit 0
  leaves its target directory the most recently used of the repository, the one the next new
  worktree is seeded from. A daemon hands a warm-up to a node as `slot run --warm`; it goes only
  while no other job waits for a node. The request and the job record carry the new `warm`.

## 0.35.0 — 2026-11-24

- A job's output reaches the caller whole when another process sharing the caller's stdout has
  made it non-blocking (a test runner or bundler in the same pipeline). Before, the client gave up
  on the first `EAGAIN` and the rest of that output block was lost mid-line while later lines
  arrived.
- A node reports what only it knows, in its row of `GET /api/nodes`: the machine's boot
  (`booted_at`), the poweroff systemd has scheduled (`poweroff_at`), the CPUs busy on the whole
  machine and its load (`host_cpu_milli`, `load1`; `/api/state` adds `host_busy_cores` and
  `load1`), and the jobs it ended in the last 60 minutes and per hour of the last 25, by result
  (`ended_hour`, `ended_hours`: `ok`, `test`, `timeout`, `infra`, `cancelled`), counted from its
  whole job log. The web view's node cards show those counts for the last 60 minutes and today,
  the same windows on every node (before: the local daemon's kept jobs against a node's last 30),
  and the whole host's CPU and load (before: the pool's CPU only, 0.0 on a busy host). A remote
  node's lease ring counts to its scheduled poweroff, and its card is red when that lies more
  than 5 minutes from the deadline of the cluster file or when none is scheduled. The cloud cost
  runs from the machine's boot to now (before: from the daemon's join to the deadline, so a node
  that outlived a stale deadline cost nothing more). Failed jobs are split by cause in the header
  and on the cards: test, timeout (124), infra (3, 125, 127). UXF-039 to UXF-043.
- The output of a node's job opens in the web view: `GET /api/jobs/<id>/output?node=<name>` reads
  it from the node with the new read-only `slot shell` step `slot output <id> [<from>]` (the node
  daemon's `GET /api/jobs/<id>/output-tail?from=<n>`), every 2 s until the job ended. Before, the
  pane said the output stayed on the node. UXF-044.
- Web view with build nodes: a node job's cell holds its id (up to 7 digits) and its node on a
  line below, clear of the tool column (UXF-050). Panels that count this host only say so ("slots
  in use on this host", the Cores charts, "Share of the pool on this host"); the Running line
  splits node jobs from this host's; Finished keeps the jobs that ended last, so a node's jobs
  appear there (UXF-051). A job's session is its title wherever the daemon resolved one (also
  from `api/usage` grouped by session), "no session" when it has none, and the cluster page's
  job list has a session column (UXF-052). Below 1100 px the cluster page stacks instead of
  scrolling sideways; the layout gates hold it at 800x600 and 1024x768 (UXF-053). With an empty
  queue the endpoint panel lists each node's running jobs and busy slots (UXF-054).
- Remote mode's safety rules are in the `slot` binary, so they hold however it is called (with
  `SLOT_HOST` already set, through a wrapper or without one):
  - The never-sync list: a file of absolute path prefixes (`never_sync_file` of `cluster.toml`,
    default `$XDG_CONFIG_HOME/slot/remote-deny`, `#` comments). A job whose working directory,
    checkout root, git directories or a tree an argument names (`--manifest-path`, `-C`, `--dir`,
    `--directory`) lies under a listed prefix, or whose tree is `/` or holds the home directory,
    is never synced: it runs in the local pool with `local_reason` `never sync: <prefix>`, which
    also keeps the daemon from handing it to a node. Prefixes match whole path components, as
    written and with symlinks resolved. An unreadable list keeps every job local.
  - A variable whose name looks like a credential never crosses, even when `SLOT_ENV` lists it.
    The list grew by `PASS`, `SSH_`, `AWS_SECRET` and the words `PAT`, `DSN` and `KEY`; the
    client names each name it held back on stderr, never the value. Before, any name in
    `SLOT_ENV` crossed.
  - Symlinks stay links: before the sync the client lists the tree with the same `rsync`
    (`--list-only`), counts links that leave the tree on the sync line (`2 symlinks leave the
    tree (sent as links)`), and refuses the sync, running the job here, when that `rsync` would
    send such a link's target in its place (a `PATH` wrapper with `--copy-unsafe-links`).

## 0.34.0 — 2026-11-24

- `slot --version` and a node's `slot_version` name a build that is not of its release tag:
  `0.34.0+g31e76f1`, with `.dirty` when tracked files changed. A build of the tag (or a CI run
  started for it) prints the bare version.
- Same-path remote mode keeps a tree's own path on the server only for a tree under the client's
  home (`SLOT_REMOTE_SAME_PATH_ROOT` names another directory); any other tree (a runner's work directory elsewhere) goes to the server's
  workspace root. Before, the server's `slot shell` refused such a tree's sync (`rsync path … is
  outside`).
- A node's job keeps the id its node gave it: `GET /api/state`, the job events, `slot status`
  and the web view show that positive id, with the node in `node` and `from_node: true`. Before,
  the daemon moved such ids below 0 (`-1000000007499`), and only two tables of the web view
  rewrote them. The web view names a job by node and id together, so a node's job and a local
  job of the same id are two rows; labels read `output of job 7089 on build-1d`; the output pane
  of a node's job says its output stays on that node. `slot status` prints `#7089 on build-1d`.
  UXF-038 holds it in the UX gate.
- The daemon reads the host configuration file again when it changes, at the next node poll: a
  node's deadline, price, place and machine type follow the file without a restart. Before, a
  lease extended in the file kept showing the old deadline until the daemon restarted.

- `contrib/rustc-gate`, set as `rustc-wrapper`, refuses a compile outside a slot job (no
  `SLOT_JOB`) with exit 3 and the `slot run -- …` command that replaces it; `slot --local`,
  `SLOT_SHIM_OFF=1`, `SLOT_EDITOR=1` (rust-analyzer) and queries such as `rustc -vV` pass.
  `contrib/rustc-gate.test.sh` runs in `task check`.
- The PATH shim (`contrib/slot-shim`) sends every `cargo` subcommand through slot except the ones
  that compile nothing (`fmt`, `metadata`, `tree`, `update`, `clean`, `add`, … and `mutants`).
  Before, `cargo run` and aliases such as `cargo xtask` compiled outside the pool.
  `contrib/slot-shim.test.sh` checks the routing and runs in `task check`.
- `slot --here <command>` keeps the job in this host's pool, never on a build node, for a step
  that needs this host's credentials while it runs (a clone, a fetch, a push): the client skips
  remote mode (`SLOT_HOST`) for the call and the job carries the reason `here: needs this host`.
  Unlike `--local` it still goes through the daemon's queue and slots.
- A job that runs or waits on this machine while a remote node is configured names why: the
  job record's new `local_reason` (`/api/state`, job events, UI types) and a `  local: <reason>`
  line under the job in `slot status`. Reasons: `local requested`, `cache rule`, `nested job`,
  `gated job`, `remote job`, `sent back by a node`, `slots free here first`, `sync failed: <first
  line>` (sent by a remote-mode client in the new request field `local_reason` when it falls back
  to the local daemon), or the text of `SLOT_LOCAL_REASON`. A job with a named reason is not
  handed to a node.
- Eviction no longer deletes a target directory a job still uses. It keeps every target directory
  in the tree of a queued or running job (git's top level of its working directory, else the
  working directory; nested ones such as `target/ignite-test/rt` or `driver/target` too), one equal
  to, inside or holding the target its `CARGO_TARGET_DIR` names, one with a `.cargo-lock` a process
  holds locked (`/proc/locks`), and every target directory in the tree of any job that ran in the
  last hour, whatever the idle keep: the steps of one long task run as several jobs in a row.

- Spill-over: the daemon hands every queued local job to a remote node of the host
  configuration file while the node is Ready, before its deadline and has free slots by its last
  answer (less the jobs handed to it in the last 15 s), oldest first. The job's process is
  `slot run -- <command>` in remote mode with `SLOT_HOST`, `SLOT_SSH` and `SLOT_REMOTE` from the
  node's `ssh` line and `slot_path` and `SLOT_REMOTE_SAME_PATH=1`; it holds no local slot, its
  output and exit code pass through, and its record has `node` set. Exit 3 (sync, ssh or
  connection failed) puts the job back in the local queue once. Keys: `spill` per node (default
  `true`) and `spill_after_s` (default 0) at the top of the file. Never handed: nested jobs, `SLOT_NO_REMOTE=1` jobs, a
  remote client's job and a gate's hold. `slot status` prints `spill: N jobs to <node>`.

- The daemon shows remote build nodes: each `[remote.<name>]` table of the host configuration
  file (`$XDG_CONFIG_HOME/slot/cluster.toml`, `slot serve --cluster-file`, `SLOT_CLUSTER_FILE`)
  is polled every 5 s over ssh with the new read-only `slot shell` step `state`, which prints the
  node daemon's own row of `/api/nodes` and its jobs. `GET /api/nodes` lists each node (kind
  Remote; Joining until its first answer, Gone with reason Lost after three missed polls, a poll
  bounded at 4 s); `GET /api/state` and the job events carry its jobs with `node` set and an id
  below 0. The cluster page shows the node's card and jobs; its job list is ordered by queue
  time.
- Same-path mirrors: with `SLOT_REMOTE_SAME_PATH=1` the client syncs the tree to its own absolute
  path on the server and the job runs in the same directory as on the client, so absolute paths
  into the tree and compile-cache keys that include the working directory match. The server
  admits it only below a `--same-path-root DIR` given to `slot serve` and `slot shell`
  (`SLOT_SAME_PATH_ROOTS`, `:`-separated); outside them `slot shell` refuses the sync and the
  daemon the job. `<ws-root>/<id>` links to the tree, so sibling seeding and eviction keep their
  ids; the sandbox binds the tree writable at its path. Without the variable nothing changes.

- A same-path job runs like a CI runner's: its tree with uncommitted and untracked files, its git
  directory, its own target directory, at the client's paths. The git directory is synced at its
  own path (for a linked worktree the repository's common one, which holds the worktree's; one
  sync of it at a time, without `*.lock` files), so `git` works in the job. Cargo builds into the
  client's target directory: `CARGO_TARGET_DIR` when the caller sets it, else the one
  `cargo metadata` names for the command's manifest (`--manifest-path` included), never
  `<cache-root>/target/<id>`; the paths cargo prints and `CARGO_BIN_EXE_*` hold on both machines,
  and products come back to the same paths. A working directory under a path the sync leaves out
  (`target/…`, a git-ignored directory) is synced on its own, with its `.gitignore` files and
  without its `target/`. A directory outside any git checkout is the tree. The sandbox binds the
  target directory writable.

- A remote `cargo build`, `test`, `bench` or `rustc` brings its products back into the local
  target directory, at the same relative paths with modes and mtimes: every executable of the
  workspace's own packages (binaries, unit and integration test binaries, benches, examples)
  and the files of `cdylib` and `staticlib` targets; never a dependency's artifacts. The client
  adds `--message-format=json-render-diagnostics` on the server when the caller named no
  format, reads cargo's `compiler-artifact` messages and takes those lines out of stdout, so the
  caller sees cargo's usual output. A build fetches after exit 0, a test or bench run whatever
  its exit; one rsync copies every path and the client prints
  `slot: fetched N artifacts, X MB, in T s`. A failed copy turns exit 0 into 1. `slot shell`
  admits a fetch of several paths, each under the workspace root or the cache's `target/`.

- Fetch once: before a remote cargo job that builds, the server daemon runs
  `cargo fetch` in the mirror when its `Cargo.lock` digest differs from the one recorded
  for that mirror (`<ws-root>/.cargo-fetch/<id>`), under a lock per repository, and then runs
  the job with `CARGO_NET_OFFLINE=true`. Like cargo on the workstation, the fetch updates a
  `Cargo.lock` that is out of date (a path dependency just added) instead of failing; a job
  whose own options include `--locked` or `--frozen` gets `cargo fetch --locked`, so it fails
  as it would locally. Parallel jobs no longer wait on cargo's package-cache
  lock while one of them downloads. A fetch that fails or runs over 5 minutes sends the job back
  to the client, which runs it on its own machine's daemon (a new `fallback` frame, sent only to
  a client whose request sets `fetch_once`).
- The Claude Code hook lets a task runner (`task`, `make`, `just`, `sh`, `bash`) run with
  `SLOT_ORCHESTRATOR=1` in front. It is for a gate whose own steps call `slot`: run as one
  `slot` job, the whole gate was capped at 30 minutes and its steps shared that job; with
  `SLOT_SHIM_OFF=1` a step that compiled without `slot` ran outside the pool. With the marker each
  step is its own pool job, the gate has no cap, and the shims stay on. A compiler or test runner
  behind the marker is still refused.

## 0.33.1 — 2026-11-24

- Remote mode's sync compares every file by content (`rsync --checksum`), not by size and
  modification time. A file changed at the same size and time was skipped, and through
  `--copy-dest` a sibling mirror's file of the same size and time was taken as it was: a job then
  built an older version of a source file and could pass. The cost is reading every file on both
  sides: on a tree of 10,000 files (99 MB) a sync with nothing to send took 0.33 to 0.68 s instead
  of 0.13 to 0.36 s with the files in the page cache, and up to 30 s on a heavily loaded machine.
- The sync line names what was sent: `slot: synced to <host> in … s, … bytes sent, at 1a2b3c4 +
  3 changed files`, the commit of `HEAD` and the lines of `git status --porcelain` (tracked
  changes and untracked files git does not ignore). Without git it says the sources are not
  named.

## 0.33.0 — 2026-11-24

- `slot serve --sandbox` runs every job under bubblewrap (`bwrap`): the whole filesystem is
  read-only, in a pid and IPC namespace of the job's own. Writable are only the job's checkout
  (its synced workspace, or the git checkout of a local job), its target directory, a private
  `/tmp` (`TMPDIR=/tmp`), cargo's `registry/` and `git/` with their lock files, the Go caches and
  each `--sandbox-write <path>`. Other workspaces, other jobs' target directories, the user's
  runtime directory and the daemon's socket are hidden; the network is the host's. A job can no
  longer delete, replace or install a program in `~/.cargo/bin`, `~/.rustup` or `/usr` that
  another build needs. Without a `bwrap` that can create the sandbox the daemon does not start.
  `SLOT_SANDBOX=bwrap` is set in the job. Off by default; meant first for build nodes
  (`dnf install -y bubblewrap` in the boot script).

- `slot serve --sandbox --sandbox-fixed-paths` mounts each job's checkout at `/work/src` and its
  target directory at `/work/target`, so every worktree of a repository builds at the same paths
  (`CARGO_MANIFEST_DIR`, the working directory, `CARGO_TARGET_DIR`). Off by default: such a job
  runs without a rustc wrapper, because the compile cache server outside the sandbox cannot read
  sources at those paths.

## 0.32.0 — 2026-11-24

- Remote mode seeds a new worktree's mirror from its siblings. Before each sync the client asks
  the server for other mirrors of the same repository (same normalized `origin` URL), through a
  new step `slot __siblings` that `slot shell` admits, and passes up to four of them to rsync as
  `--copy-dest`: unchanged files are copied on the server, changed ones sent as deltas against the
  sibling's. The first sync of a worktree used to send the whole tree; over a link of about
  1 MB/s a 145 MB tree took more than 16 minutes. A server whose slot does not know the step gets
  the plain sync. `slot shell` takes `--copy-dest` only as `../<id>` of a sync, and `--stats`.

- A remote sync that reads and writes no byte for `SLOT_SYNC_STALL` (default 60 s), or runs
  longer than `SLOT_SYNC_LIMIT` (default 5 min), is killed with its ssh, and the job runs on this
  machine's daemon. An rsync killed from outside also sends the job to the local daemon. Before,
  a sync over a stalled link held the job for as long as the link stayed open.

- Every remote sync prints one line with its bytes and seconds, for example `slot: synced to
  buildbox in 0.4 s, 81234 bytes sent, 1 sibling mirror as base`.

- Two clients of one worktree on one workstation sync it one after the other: the second waits
  for the first (a `flock` in the runtime directory, at most `SLOT_SYNC_LIMIT`) and its line says
  how long. Two rsyncs into one mirror at once had ended one of them with exit 23.

## 0.31.1 — 2026-11-24

- The UX gates' accessibility probe waits until every finite animation on the page has ended
  before axe-core runs. The 0.31.0 release gate measured the colour of cluster-view rows while
  they faded in and failed on contrast; 0.31.0 has no published release, and 0.31.1 carries its
  changes.

## 0.31.0 — 2026-11-24

- The web UI opens on a cluster view: headline numbers, the queue, a card per node with its
  slots, CPU over 60 s, memory, free disk and the checkouts with jobs on it, jobs moving from the
  queue to their node, and the newest jobs with their node. Selecting a node shows only its
  jobs; Escape shows all. A dark and a light theme; with reduced motion nothing moves but fades.
  The job tables, charts and output are unchanged at `#jobs`, linked from both views.
- `GET /api/nodes` answers one row per node in the names of the cluster specification
  (`node_id`, `kind`, `state`, `cpus`, `slots`, `slots_in_use`, `memory_gib`, `disk_free_gib`,
  `cpu_busy_milli`, `joined_at` and more); today the one row is the local machine. Every job in
  `/api/state` and in the job log names its `node` (`local`). Against an older daemon the page
  builds the local node from `/api/state`.

## 0.30.0 — 2026-11-23

- `slot evict-below [GB|default] --idle <duration>` sets on the running daemon how long eviction
  keeps a target directory after its last build, from 5 minutes to 7 days; 2 hours until it is
  set. After a host restart every session rebuilt, about 100 target directories were under
  2 hours old, and eviction could free 8 GB. It applies at the next look, is kept in
  `limits.json` (`evict_idle_s`) only when set, and is `evict_idle_s` in the body of
  `PUT /api/evict-below`, where a field left out stays as it is and `null` forgets it.
  `slot evict-below` prints it; `default` forgets it with the mark.

- A target directory whose deletion failed, such as a managed worktree whose session lease is
  live, is left out of eviction for an hour, and the journal says so once. Before, it was
  planned first again every minute and eviction freed nothing.

## 0.29.0 — 2026-11-23

- `slot evict-below [GB|default]` sets the eviction mark on the running daemon: the free space
  below which it deletes idle target directories. `--evict-below` changed only at a full
  restart, which drains the pool. The mark replaces `--evict-below`, is still raised to
  `--min-free-disk`, leaves the wait for disk unchanged, and 0 turns eviction off; `default`
  forgets it. A new mark makes eviction look at once. It is kept in `limits.json` only when set;
  the API is `GET` and `PUT /api/evict-below` with `evict_below_gb`.

- Eviction keeps only what a job uses: a target directory a queued or running job builds into,
  or one in the checkout such a job runs in. Before, any queued or running job of a repository
  kept every target directory of that repository, so on a host with many sessions at work
  nothing of their repositories was deleted.

## 0.28.0 — 2026-11-23

- The compile cache chart's legend gives the share of the last 24 hours beside the newest minute's
  (`26 % · 24 h: 41 %`): a minute swings from 0 to 70 %. The daemon serves the sum at `GET /api/cache-day`.

## 0.27.0 — 2026-11-23

- The CPU limit for starts also holds on CPU pressure: `slot cpu-limit 17 --pressure 80` holds a
  queued job while `some avg10` of `/proc/pressure/cpu` is at 80 % or more and the floor's jobs
  run, and lets it start when the value falls under the mark. On a saturated host the CPU time of
  the pool stops rising at its share while the host keeps getting slower; the pressure keeps
  rising. On one host a mark of 12 CPUs held nothing at a load of 208 on 20 CPUs, because the
  pool read 11.5 CPUs. Off by default; it needs a CPU mark, is kept in `limits.json` only when
  set, and keeps the bound of 10 minutes, its pacing and the pass for short jobs. `slot cpu-limit`
  prints the mark and the current pressure, `slot status` names the mark, and the API field is
  `cpu_pressure_max`.

## 0.26.0 — 2026-11-23

- Eviction no longer deletes a target directory that a process or a service uses. It deleted one
  that a systemd user unit ran its daemon from while a command executed from it; the next run
  failed with exit 127. Before it deletes, eviction now reads `/proc` once per pass and keeps a
  directory that holds a process's executable, working directory, or an open or mapped file, and
  one that an `ExecStart` line of a user unit names, whether or not the unit runs. The journal
  says which and why.

- A job whose command is predicted to run 30 s or less is not held by the CPU limit for starts.
  On one host 51 of 169 jobs in 30 minutes ran under 30 s; they waited 22,180 s in the queue,
  435 s each, for 176 CPU-seconds of work in all, most of it the CPU hold's bound of 10 minutes.
  The prediction is the 90th percentile of the command's last runs in the same repository, with
  at least 3; a command without history is held as before. The client says why the job passed,
  and the census log gets a `cpu_hold_short` line.

## 0.25.2 — 2026-11-23

- With no daemon answering, `slot <command>` no longer runs the command outside the pool and
  exits 0. It waits up to 60 s for the socket, as during a restart, then exits with 125 without
  running the command and names the opt-in. A program that started slot with a cleared
  environment ran every build unpooled and unrecorded this way. `SLOT_LOCAL_FALLBACK=1` restores
  the old behaviour; `slot --local` still runs one command without the daemon. A job dropped by
  an upgrading daemon that does not come back within 10 min also ends with 125 now.

- Without `XDG_RUNTIME_DIR`, the client and the daemon look for the socket in `/run/user/<uid>`
  when that directory exists, where systemd puts it, before the temporary directory. The ssh
  control socket of remote mode follows the same directory.

## 0.25.1 — 2026-11-23

- The CPU limit for starts no longer lets a job through as "held as long as a job is" for time it
  waited for disk or memory. A job held for the host's CPUs and then for disk kept the clock of
  its first CPU hold; when the disk freed, it was past the 10-minute bound and started whatever the
  host's CPUs did. On one host 5 jobs started that way at once after a disk hold of about 44
  minutes, held 812 to 863 s by that clock. The clock now starts again while a job waits for disk
  or memory.

- Held jobs that reach the CPU hold's 10-minute bound together start one by one, 30 s apart,
  not all at once: with the mark lowered on a busy host, 34 jobs held within 5 minutes would have
  started within 5 minutes of each other. Each one waiting for its turn says "held as long as a
  job is; one such job starts every 30 s".

## 0.25.0 — 2026-11-23

- The host's busy CPUs no longer read more than the host has. The daemon divided the CPU time
  between two `/proc` scans by the time between two ticks of its 1-second clock; under load the
  scan starts late on a blocking thread, so a sample covered up to twice the time it was divided
  by. On a host of 20 CPUs, 35 of 2,160 records of 10 samples read over 20, the highest 37.0, all
  at a load of 108 or more; the web view scaled its CPU chart to them ("37 cores") and the CPU
  limit for starts held jobs on them. Every CPU figure of a sample (host, classes, sessions, jobs,
  machine quota) now divides by the time between the two scans, and a failed scan no longer
  shortens the next sample's interval.
- Queue order within a level: `slot serve --pass-for <seconds>` (300 by default). A queued job
  may be passed by later jobs of its own level only until it has waited this long; a job of a
  lower level never passes it, and 0 serves the queue by level, then arrival, as before. Inside
  that bound a job predicted to run 5 s or less (the 90th percentile of its last runs) starts
  ahead of longer jobs of its level, and a job that asks for more slots than are free no longer
  keeps the slots it collected from later jobs of its level that fit. Slots lent to an urgent job
  out of the headroom stay with urgent jobs. The job record has `predicted_ms`, `collected`,
  `ahead` and `queue_class`; `slot status` ends a queued line with `holds N of M` and `moved
  ahead` and its pool line with `N collected by queued jobs`, and both it and the web queue list
  the queue in the order the pool serves it. Why: jobs under 5 s carried half of the queue wait,
  and a job that asked for every slot stalled every job behind it.
- Eviction starts where the disk hold starts: its mark is the larger of `--evict-below` and
  `--min-free-disk` (`--evict-below 0` still turns it off), and a job that starts to wait for disk
  makes the daemon look at once instead of at the next minute. `slot status` prints the mark in
  force and says when the disk hold raised it. Why: with `--min-free-disk 50` and `--evict-below
  40`, up to 38 jobs stood queued for disk for 12 minutes and nothing was deleted.
- The CPU limit for starts (`slot cpu-limit`) counts the CPU of the pool's jobs and of the compile
  cache servers (an `sccache` whose parent is the service manager, and its compilers), not work
  outside both. A held job's reason names the parts (`host busy: pool 12.0 + compile cache 6.0 of
  20 CPUs, mark 17.0`), `slot cpu-limit` prints them and the CPUs outside both, `GET
  /api/cpu-limit` answers `pool`, `compile_cache` and `outside`, and `slot status` reads `starts
  held while the pool and the compile cache use more than N CPUs and M jobs run`. Why: work
  outside the pool held 278 jobs in the first hour the limit was on.
- A job runs with the open-file limit of the process that called `slot`, capped at the daemon's
  hard limit with one `slot: warning:` line. When it differs from the daemon's, the daemon starts
  the job through its own binary (`slot __exec`, hidden), which sets the limit and then executes
  the job's command in its place; the daemon's own limit never changes. Remote jobs keep the build
  server's limit; the stack size and other limits are not passed. Before, a daemon under systemd
  gave every job 1,024.
- A reload no longer drops output lines still queued for a client: the writer hands them on with
  its unsent bytes (a run of 14 to 40 lines went missing in 1 of 6 reloads at a load of about
  100). After a reload the new image puts every running job back in its table before it watches
  any, so a job that ended during the handover no longer makes the daemon add the slots the other
  jobs hold to the pool (+1, +6 and +18 seen).
- The daemon tests wait on the state they assert, not fixed times; the slowest handover test went
  from 44.5 s to 29.4 s at a load of 105 to 134.
- `rust-toolchain.toml` pins rustc 1.99.1 with rustfmt and clippy; the local gate and the gate,
  release and documentation workflows compile with it, and `task check` prints `rustc --version`
  first.
- A pull request whose changed files are all planning or prose files (`.engineering/`, `*.md`
  outside `website/` and `ui/`) passes `gate` and `Build documentation` without building; one that
  changes only `website/` runs the docs checks without the code's build and tests.
  `.github/scripts/pr-scope.sh` decides and prints the paths it saw.
- UX gates: the docs gates load each page once per theme and measure both gating sizes in that
  load (24 loads in place of 48, a third less CPU); both suites serve the built files with
  `ui/ux/serve.ts` in place of `vite preview` and `docusaurus serve`, and the docs gates take a
  free port, so two worktrees run them at once.
- Admission by share, off by default: `slot admission shares|slots [--floor N] [--max N]
  [--pressure P] [--min-budget CPUS]`, `GET` and `PUT /api/admission`, kept in `limits.json`
  beside the headroom; `slots` changes nothing. By share a job asks for the CPUs its earlier runs
  of the same repository and command used (a high percentile plus 15 %, at least 0.1, 1.0 with no
  history) and starts while the CPUs the pool and the compile cache servers used over the last
  5 s, the shares of jobs started in those 5 s and its own share fit a budget. The budget starts at
  three quarters of the host's CPUs, never passes the pool's CPU quota and never falls under its
  lower bound (half the CPUs by default), rises while finished jobs run near their best earlier
  wall time and falls when they run over twice it. At least `--floor` jobs (4) and at most
  `--max` (48) run; over the CPU pressure mark only short jobs start. The jobserver FIFO follows
  the budget; a job holds no slot of its own, and `--tokens N` is read as a share of N, capped at
  the budget. A job that uses almost no CPU lends its share to the queue while it idles; `Job`
  has `lent_s` and `admission`, `slot usage` charges the share less what was lent, and `slot
  status` and the web view show each job's asked and used share, the free share and the budget.
  The saved setting applies before the daemon takes or resumes any job, and until the first CPU
  figure every running job counts with its whole share. Back by slots, a job that started by
  share keeps one slot held back until it ends. Not built: a CPU weight per job, which needs a
  cgroup per job and so root. The budget rule is to be measured with shares on, on one host,
  before it is switched on anywhere else (design section 26).
- An unknown `/api/` path answers 404 for every method, so a newer client tells an older daemon
  from a failed call.

## 0.24.0 — 2026-11-22

- A CPU limit for starts: `slot cpu-limit <CPUs>` holds the start of a queued job while the whole
  host is that many CPUs busy or more and at least `--floor` jobs run (4 until one is named).
  `off` is the default and changes nothing. Why: on a host of 20 CPUs with a pool of 50 slots the
  host was 16.7 to 18.5 CPUs busy for three hours with an empty queue and 35 slots free, so slots
  no longer bounded what started, and about half of the compiler CPU ran in the compile cache
  server, outside the pool's CPU quota. The figure is the CPU time of every process on the host
  as the daemon already samples it once a second, as a mean over 10 seconds; a job that started in
  the last 30 seconds counts with the CPUs its earlier runs used (1 without history) until the
  figure shows it, so a dip under the mark starts only as many jobs as fit, in the queue's order.
  A held job holds no slot and says why (`host busy: 18.4 of 20 CPUs, mark 17.0`) in its client
  and in `slot status`; after 10 minutes it starts whatever the figure says. A mark above the
  host's CPU count never holds, and a mark under 1 is refused. What it costs: with the limit on a
  queue forms while the host is saturated, also when slots are free. The setting reaches
  queued jobs within 2 seconds, is kept in `limits.json` beside the headroom and holds across reloads;
  `GET` and `PUT /api/cpu-limit` read and change it (`{"cpu_busy_max": 17, "cpu_busy_floor": 4}`,
  `null` for off); `slot status` shows `starts held while the host is busier than 17.0 CPUs and 4
  jobs run` while it is on, `/api/state` has `cpu_busy_max` and `cpu_busy_floor`, and the census
  log gets a `cpu_hold` line at a job's first hold and a `cpu_hold_bound` line when the 10 minutes
  ran out.

## 0.23.0 — 2026-11-22

- A limit on build processes per job: `slot job-parallel <N>` makes the daemon start every job
  without the pool's jobserver and with `CARGO_BUILD_JOBS=<P>` and `MAKEFLAGS=-j<P>` instead, where
  P is N, or the slots the job holds when those are more (`slot --tokens`). `cargo` then makes a
  jobserver of its own with P tokens and `make` runs P recipes at once; the job still waits for
  and holds its slots, and only its compilers stop reading the pool's FIFO. `off` is the default
  and changes nothing. Why: with the pool's jobserver a freed slot goes to whoever reads the FIFO
  first, and the `cargo` processes of running jobs read it against the one daemon (on a pool of 50
  slots, 7 `cargo` processes against the daemon, one with 19 compilers, 10 jobs running and 49
  waiting); cargo ignores `CARGO_BUILD_JOBS` and `-j` while it inherits a jobserver, so a bound
  per job exists only outside the pool. What it costs: the pool then bounds jobs, not compilers,
  so S slots can run up to S × N build processes; a job no longer narrows when the pool is full;
  the bound is per `cargo` and per `make`, so a script that runs two at once runs twice as many.
  A `cargo` that is killed takes no slots of the pool with it. The setting applies to the jobs
  that start after the change, is kept in `limits.json` beside the headroom and holds across
  reloads; `GET` and `PUT /api/job-parallel` read and change it (`{"job_parallel": 4}`, `null`
  for off, under 1 refused); `slot status` shows `at most 4 build processes per job, outside the
  pool's slots` while it is on, and `/api/state` has `job_parallel`.

## 0.22.0 — 2026-11-22

- A run-time limit for jobs: `slot run-limit <duration>` makes the daemon end a job that has run
  longer (`10m`, `90s`, `1h` or plain seconds; `off` for no limit, which stays the default). The
  time counts from the job's start, not from when it queued. The job ends as with `slot cancel`
  (SIGTERM to its process group, SIGKILL 5 s later); the client exits 124 after one line with the
  job, its run time, its limit and how to name a longer one, and the job's record has
  `"timed_out":true` and `limit_s`. A job names its own time with `slot --timeout <duration>`,
  `slot run --timeout` or `SLOT_TIMEOUT`, up to the most a job may name (`slot run-limit --max`,
  1 h by default; a longer value is capped and the client is told). A `timeout` command in front
  of the job's command extends nothing: `slot timeout 1800 cargo test` ends at the limit, and
  when such a `timeout` names more than the job's limit the client prints one line at submission
  with the `slot --timeout` to use instead. The limit a job starts with stays its limit, across a
  reload too. The settings are kept in `limits.json`
  beside the headroom; `GET` and `PUT /api/run-limit` read and change them; `slot status` shows
  the limit when one is set.

## 0.21.1 — 2026-11-22

- Lost build slots come back while other processes have the pool open. A process killed with
  jobserver tokens in hand (a cancel, a `timeout`, a watcher that kills by run time) took them
  with it, and the daemon wrote them back only while no process but itself had the pool's FIFO
  open, which a busy pool never reaches: tokens stayed lost for up to 173 minutes, and after 12
  jobs were killed at once at least 19 to 23 of 50 slots were held by no live process while 30
  or more jobs waited. Every 15 s the daemon now counts the most each live process with the FIFO
  open can hold (for `cargo`, `make` and `ninja` its child processes less one, for any other
  process the larger of its child processes and threads less one, and one more for a process
  with several threads) and writes back what is missing beyond that, the smaller of two counts
  in a row: within 45 s. What a live process can hold by that count is never written back,
  however long the process holds it, and whether its children are compilers or clients of a
  compile server.
- More tokens in circulation than the pool has (a slot released twice) are taken out within
  45 s while jobs run; before, only when no job ran. Journal line, census event
  `tokens_removed`.
- `slot status` shows `lost slots: <n> that no job and no live process holds, oldest for <time>`
  between the two counts; `/api/state` carries `tokens_unaccounted` and
  `tokens_unaccounted_since_ms`, `/metrics` the gauge `slot_tokens_unaccounted`. The census
  event `tokens_restored` also names `holders` and `bound`.

## 0.21.0 — 2026-11-22

- The delay after which a waiting `normal` or `low` job counts as `high` changes while the daemon
  runs: `slot priority promote-after <seconds>` (0 never raises a job, `default` returns to
  `slot serve --promote-after`). It applies to the jobs already queued, is kept in
  `priority.json` beside the rules and wins over the option after a reload or a restart.
  `PUT /api/priority` takes `{"promote_after_s": 300}` (`null` for the option's value) beside the
  rule form; `GET /api/priority` and `slot priority list` show the delay in force.
  The option alone took effect only at a full restart, because a reload keeps the daemon's
  arguments.
- A cargo build no longer takes a slot while another job of the pool compiles in its target
  directory, where cargo would only print "Blocking waiting for file lock on build directory"
  and hold the slot idle. It stays queued with the reason `target directory in use by job N`
  (`slot status`, the web view, one line from the client) and the jobs behind it start. It
  goes on when that job has compiled or ended; several builds of one directory start by
  level, then age. A job that waited outside the queue for slots (for its target directory,
  for memory or disk) comes back to the place its age gives it, not to the end.
- Web view: a fourth line chart, **Compile cache**, shows per minute the share of compiler calls
  sccache answered from its cache, of all calls and of the cacheable ones; the daemon serves the
  calls per minute of the last six hours as `GET /api/cache-history`.

## 0.20.0 — 2026-11-22

- Web view: one row of three line charts stands directly under the header (cores used on the
  whole machine, pressure, pool size), and the job tables read Running, Queue, Finished.

- Web view: the job tables come above the host panel, the Sessions table and the timeline. The header counts the jobs that failed in
  the last 60 minutes, and the count opens the output of the newest one. Opening an output by
  keyboard moves the focus into the pane; Escape closes it and returns the focus. A unit row
  opens only by its toggle. The Finished table states a result in words ("failed (101)", "ok",
  "cancelled"), and a build outside the pool is "not on slot" everywhere.

- Web view: the header is 80 px high in every state at 1280 px and wider; a refused change, the
  machine line, a pending upgrade and a call share its second line instead of adding rows. A "?"
  button explains each header item, by pointer or keyboard. The wait percentiles, the cores of
  the jobs, the host CPU, the pressure and the recommended pool size moved from the header to the
  section each belongs to, with their current values.

- Web view: the Queue, Running and Finished tables have one column order and one set of widths,
  so slots, wait, time and cores stand in line down the page. Finished has a result mark and the
  slots a job held. A job's session is named by its title. A queued job that waits for disk space
  or memory says so in a line under its row, and the Queue gives the command the rest of the row.

- Web view: the output pane says the job's state in words ("queued, #4 of 6, waiting 31s",
  "running, output live", "failed (exit 101)") and lists what the tables cut or leave out: the
  whole command, the directory, the session with its id, slots, times, cores and memory.

- Web view: the page title carries the counts ("6 running, 2 queued · slot <host>"), and the
  page has an icon. Text is 14 px, commands and output 13 px, nothing below 12 px. Nothing
  blinks: a running bar of the timeline has a steady edge, and red is left to a failure.

- Web view: the Sessions table shows the id in every row and "no title" for a session without
  one; a timeline bar ends a cut label with "…".

- Once a minute the daemon appends the counters of each running sccache server to
  `<state-dir>/cache.jsonl`: Rust and C/C++ hits and misses, the calls the server refused by
  reason, the cache size and its limit, and `restarted` when a counter went down. sccache keeps
  these counters only since its last start. The daemon reads them only from a server that is
  running, so it never starts one, and not from a server that used no CPU time since its last
  line, so the reading does not keep an idle server from its idle exit.
  `slot serve --sccache-watch false` turns it off.

- The record of a rust job in the job log has `cache_env`: the values of `RUSTC_WRAPPER`,
  `CARGO_BUILD_RUSTC_WRAPPER`, `CARGO_INCREMENTAL`, `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`,
  `SCCACHE_SERVER_PORT`, `SCCACHE_DIR`, `RUSTUP_TOOLCHAIN` and every `CARGO_PROFILE_*` the job
  ran with, and no other variable.

- A rust job whose environment switches the compile cache off (`RUSTC_WRAPPER` empty) or uses
  an sccache server of its own (`SCCACHE_SERVER_PORT` other than 4226, or `SCCACHE_DIR`) is
  warned: the client prints `slot: warning: …` when the job starts, `slot status` lists the
  warning under the job, and the job's record has it in `warnings`. The job runs unchanged.

## 0.19.1 — 2026-11-22

- Jobs show their Git repository and linked worktree name. Directories outside
  Git show **No repository**. Historical jobs keep their recorded names marked
  **Unverified**, or show **Repository unknown** when the name is empty.

- Daemon handovers preserve recent chart samples and job output when the sending daemon supports it.

- The CPU and queue chart uses the saved ten-second census for up to six hours of history after a reload.

- The Claude Code hook refuses a build or test command behind shell syntax that hid it before:
  behind `if`, `then`, `elif`, `else`, `while`, `until`, `do`, `!` or `{`
  (`for p in a b; do task check; done`), behind `timeout -k 5`, `-s KILL` or `--signal KILL`
  and `env -u FOO` or `-C dir`, inside a shell flag cluster that ends in `c` (`bash -euc '…'`,
  `sh -xc '…'`) and inside `eval '…'`. The `slot` command in its advice has the words as they
  were written: quotes stay (`slot pytest -k "a and b" tests`) and a trailing number is no
  longer dropped (`slot make -j 8`, `--workers 2`); a file-descriptor digit before `>` or `<`
  (`2>&1`) is still left out.

## 0.19.0 — 2026-11-19

- Eviction of local target directories deletes by default: `--evict-dry-run` defaults to false.
  `<state-dir>/evict.json` (`{"dry_run": true}`) turns the dry run on or off without changing the
  service's command line; the daemon reads it every minute, no reload needed, and it wins over
  the flag. A dry run under the floor says so plainly in the journal and in `slot status`:
  `eviction is off (dry run), would free <n> GB in <k> dir(s)`.

## 0.18.0 — 2026-11-15

- `slot gate --dir <dir>`: builds in a sandbox that cannot reach the daemon's socket (no
  `AF_UNIX`, no network) queue in the pool through FIFOs in a directory shared with the host, and
  run in the sandbox. The client sets `SLOT_GATE=<dir>`; the daemon starts only `slot hold`, which
  keeps the job's slots until the sandboxed command exits. The gate hard-links the pool's FIFO
  into the directory, so cargo, rustc and make in the sandbox draw from the same jobserver.
  `contrib/slot-gate.service` runs it. The request carries `hold_for`, defaulting, so older
  daemons and clients keep working. Design: `docs/design.md` § 19.
- The lost-token watch counts a process as holding the pool FIFO by device and inode, so a
  sandboxed compiler holding it through the gate's link is seen.
- `contrib/slot-shim` sends `make` through slot when linked as `make`.

## 0.17.0 — 2026-11-13

- `slot usage` and `GET /api/usage`: slot time, CPU time, jobs and median queue wait per project,
  repository or session over a window, from the job log; the web UI shows the same as **Share of
  the pool**. Slot time and CPU time are both shown because jobs that hold slots while idle make
  them differ.
- Every job records its `project`: the namespace of its repository's git remote, or `project =`
  in `.slot.toml`. Several repositories of one project and all their worktrees share it.
- Job priority. Every job has a queue level, `urgent`, `high`, `normal` (the default) or `low`:
  `slot --priority <level> <command…>`, `slot run --priority <level>` or `SLOT_PRIORITY`, the
  flag winning over the variable. Queued `urgent` jobs get free slots first, then `high`,
  `normal` and `low`, first in first out inside a level; a running job is never stopped. An
  `urgent` job, for repair work on the pool, starts with no slot free on one the headroom holds
  back, at most `pool − limit` of them at a time, and they go back to the held-back set when
  it ends.
  `slot priority set <pattern> <level>`, `unset <pattern>` and `list` keep a rule table per
  repository (exact name or a glob with `*`) that wins over the job's own level, changes
  without a restart, re-ranks the queue at once and is saved in `priority.json` beside
  `limits.json`; `GET` and `PUT /api/priority` read and change it. The table starts empty.
  A job queued more than 30 minutes (`slot serve --promote-after`, seconds, 0 off) counts as
  `high`, ahead of every `high` job that arrived after it, so a stream of `high` jobs cannot
  starve a `low` one. The head of the queue still gathers slots until it has all it asked for,
  so a multi-slot job is not overtaken by later 1-slot jobs of its level or below; a later
  higher job overtakes it and takes the slots it gathered. `slot status` ends each queued line
  with the level and lists the queue in the order it is served; the web UI's queue has a
  `level` column and the same order. The request carries `priority` and jobs carry `priority`
  and `promoted`, all defaulting, so older clients and daemons keep working.

## 0.16.0 — 2026-11-13

- `slot --tokens N <command…>` and `slot run --tokens N <command…>`, or `SLOT_TOKENS=N`: the job
  holds N slots in place of its toolchain's count. A script that starts `docker run --cpus 4`
  held one slot while the container, outside the daemon's cgroup, used 4 CPUs. The daemon caps
  N at the slots in circulation and says so, so the job never waits forever. Remote mode
  forwards it; `--local` ignores it. The request carries it in a new field `tokens`, which an
  older daemon ignores.
- Headroom of the machine. `slot headroom --base machine` (or `"headroom_base": "machine"` in
  `PUT /api/limits`) makes the headroom a share of the whole machine instead of the pool: each
  tick the daemon takes the CPUs busy on the host less its own cgroup's CPU as the load outside
  the pool, averages it over 30 s, and sets the pool's `CPUQuota` to the target less that load,
  between 2 CPUs and the target, at most every 10 s and only on a change of half a CPU. The base
  is saved in `limits.json` and changes without a restart; `pool`, the default, keeps the fixed
  quota. The pool's quota alone left a machine at 45 % headroom 93 to 99 % busy: a docker
  container a build started, compile servers outside the unit and the desktop ran outside it.
- `slot status` and the web header show, on the machine base, one line: CPUs busy, the target,
  the pool's quota, the load outside the pool and its five busiest owners (applications,
  login sessions, docker containers, `system.slice`), marked `over target` when the pool is at
  its floor and the machine is still busier. `slot headroom` names the base. State and ticks
  carry `headroom_base`, `busy_cores`, `target_cores`, `outside_cores`, `outside`,
  `quota_floor` and `over_target`; ticks also `cpu_quota_percent`.

## 0.15.0 — 2026-11-13

- Disk-budget eviction of local Cargo target directories. Every 60 s, when the filesystem of a
  target directory that jobs built into has less than `--evict-below` free (GB, default 40, 0
  off), the daemon picks the least recently built target directories until the filesystem would
  have 10 GB more than that. It keeps a directory whose repository has a queued or running job
  or that was built in the last 2 h, and deletes only a directory Cargo tagged with
  `CACHEDIR.TAG` that a logged job built into. A target directory of a managed worktree goes
  through `worktree discard-cache`. `--evict-dry-run` is on by default: the journal and
  `slot status` say what would be deleted and nothing is. Jobs in the log carry `target_dir`.
- A second `systemctl --user reload slot` while a handover runs no longer ends the daemon: it
  is ignored while the new image starts, caught from then on, and runs as one more handover.

## 0.14.0 — 2026-11-12

- The web view shows a pending upgrade in its header, the line `slot status` prints
  (`upgrade pending: no new job starts for 42s, …`). While a reload holds admission, builds
  queue with slots free, and the page did not say why. Every tick carries the line in a new
  field `upgrade`; a page reading an older daemon keeps the line from `/api/state`.
- Below 1100 px the output pane is a sheet along the bottom of the window, 45 % high, and the
  job tables keep the full width. At 960 px the Running, Finished and Sessions tables ran 135,
  90 and 70 px under the pane. Opening an output there scrolls the job's row above the sheet.
- The UX gates serve the built UI on a free port instead of 4317, so two worktrees run
  `task check` at the same time; `UX_PORT` sets the port.

## 0.13.0 — 2026-11-12

- `ignite` toolchain: `ignite test` and `ignite conformance` hold one slot per test job (`--jobs`,
  else 4) and get `IGNITE_TEST_JOBS` set to the slots held (read by ignite 0.16.3 and later);
  `ignite build` and other subcommands hold one slot; the jobserver is passed down so the Rust
  target's cargo shares the pool. Before, a `slot ignite test` held one slot while its runner
  started one test job per core.
- `contrib/slot-shim` also covers `ignite build|test|conformance`; link it as `ignite` next to
  `cargo` and `go`. The LLVM target's `clang` reads no jobserver and had run outside the pool.
- The Claude Code hook also refuses, outside the pool: `tsc`, `vue-tsc`, `eslint`; `vite`,
  `docusaurus`, `webpack`, `next`, `nuxt`, `astro`, `rollup`, `esbuild` with `build`;
  package.json scripts named like a build (`pnpm build`, `yarn typecheck`, `npm run test:unit`);
  `node --test` and `node <script> gate|test|check|…`; `zig build|test|build-exe|build-lib|build-obj`
  (also `zig.sh`); `pytest` and `python -m pytest`; maven and gradle goals that compile or test;
  `ignite build|test|conformance` without the shim. Watch, serve and print-only flags pass.
- The host census counts `ignite`, `zig-compile`, `python-test` and `jvm-build`, so CPU of
  those tools outside the pool shows in the census and `slot sessions`.
- Measured coverage of every toolchain seen on one workstation, and why docker build, helm and
  valgrind stay outside: `docs/design.md` § 17, and the agent integration page.

## 0.12.0 — 2026-11-12

- Lost build slots come back while the pool is busy. A compiler killed while it held jobserver
  tokens (a cancel, a `timeout`) took them with it, and the daemon gave them back only when no job
  ran at all, which a busy machine never reached: on 2026-11-12 8 of 12 slots were gone and 19
  jobs queued while the host used 3 to 4 cores. Every 15 s while jobs wait and the FIFO is empty,
  if no other process has the FIFO open, the daemon writes the shortfall back (the smaller of two
  passes); journal line, census event `tokens_restored`, `/metrics`
  `slot_tokens_restored_total`.
- Call mode no longer counts Claude Code's voice input as a call when Claude Code runs from a
  per-version install (`.../claude/versions/<version>`, process name = the version): the ignore
  list now also matches the names in the executable's path, for PipeWire clients and camera
  holders.

## 0.11.0 — 2026-11-12

- `systemctl --user reload slot` re-executes at once and hands every running and queued job to
  the new binary: processes, slots, output pipes, client connections and unsent output carry
  over, so a long job no longer delays an upgrade and no job waits for one. Clients see no
  change; queued jobs keep their id and place. The journal says `slot: handing N running and M
  queued job(s) …` and `slot: took over …`. A new binary older than 0.11.0, or
  `slot serve --handover false`, gets the bounded hold of 0.5.1. Upgrading from an older daemon
  uses its own rule once.
- The jobserver reader and the output pumps poll, so they stop between two reads; a client's
  frames are written as its socket takes them instead of one write at a time.

## 0.10.0 — 2026-11-12

- `slot shell`: an ssh forced command for a build server. With
  `command="/path/to/slot shell",restrict` on the key in `authorized_keys`, the key runs only
  the steps of remote mode: the sync into the workspace root, a fetch from the workspace root or
  the cache root's `target/`, `slot proxy` and `slot cancel <id>`. Anything else, rsync options
  that name another file or program, `..` in paths and shell operators exit 126 with
  `slot shell: refused: …`. Tested against a KVM guest. It narrows the key; it is not a
  sandbox, since a job is any command.

## 0.9.0 — 2026-11-12

- Build servers seed a new worktree's target directory from the most recently used one of the
  same repository by reflink, so dependencies are not compiled again; on a filesystem without
  reflinks (ext4) nothing is copied. Tested on xfs: the second worktree of ess built in 1 s
  after a 0.4 s reflink, against 140 s cold.
- `slot serve --cache-budget GB`: before a remote job, target directories and their source
  copies are deleted, least recently used first, while together they take more than the budget
  or the disk is under `--min-free-disk`. A worktree with a queued or running job is kept.
  Every deletion and seed is printed on the job's stderr and in the journal.

## 0.8.0 — 2026-11-12

- `slot --fetch PATH <command…>`: with `SLOT_HOST` set, copies PATH back from the build server
  after the job exits 0. PATH is relative to the repository root; `target/…` is read from the
  job's target directory on the server, which the daemon now reports in the job's `start` frame.
  Repeatable; a failed copy makes the exit code 1.
- A remote job that does not start (host down, ssh refused, sync failed) now goes to this
  machine's daemon and waits in the local pool. Before, the command ran directly, outside the
  pool: a full disk on a test server sent a 100-crate build to the workstation unpooled.

## 0.7.0 — 2026-11-12

- Remote mode no longer sends credentials to the build server. The rust toolchain admitted every
  `CARGO_*` variable, so `CARGO_REGISTRY_TOKEN` and `CARGO_REGISTRIES_<name>_TOKEN` reached the
  job on the server. A name that contains `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL`,
  `_KEY` or `AUTH` now crosses only when `SLOT_ENV` names it.
- `.slot.toml` at the repository root: `local = ["cargo test -p integration", …]` lists command
  prefixes that run on this machine's daemon while `SLOT_HOST` sends every other build to the
  server, for tests that need docker, a database or a local port. slot prints one line when it
  applies, and reports and ignores a file that does not parse.
- Remote mode measured against a real server for the first time (a KVM guest, 4 vCPUs): sync,
  build, streaming, exit codes, cancel and a dropped connection, in `docs/design.md` § 16. The
  remote-builds page now covers the disk floor on a small server and `slot` missing from `PATH`
  over ssh.

## 0.6.0 — 2026-11-12

- Web UI: buttons 0 %, 20 % and 40 % beside the headroom slider set the headroom in one click.
- Web UI: a refused headroom change (a daemon older than the page) puts the slider back on the
  daemon's value; before, the caption kept showing the refused value as applied.
- Web UI: the job number in the Queue, Running and Finished tables is a button that opens the
  job's output, so finished and queued jobs open by keyboard too; the output text takes focus and
  scrolls by keyboard; small buttons are at least 24 px.
- Web UI: no sideways scroll at 1280 px, and the job tables no longer run under the output pane:
  the command column takes the width that is left, long repository names are cut with the full
  name in the hover title, below 1150 px the job panel drops the sparkline, memory and session
  columns (the Sessions table its memory and sparkline), and below 900 px the Running table drops
  its live-output button (the job number opens the same output).
- Web UI: the panels appear once the jobs and the history have loaded, so the page no longer
  jumps while it loads.
- `task check` runs UX gates on the web UI (`ui/ux`): layout, axe-core accessibility and a
  screen-only user that completes every scenario task by pointer and by keyboard, at 1366x768
  and 1280x720, in DejaVu Sans on every host, with a ratchet on the measured values. The docs hero screenshots are rendered
  from the same scenarios (`task ui-hero`).

## 0.5.2 — 2026-11-12

- A client that gets SIGINT, SIGTERM or SIGHUP cancels its job and exits with 128 + the signal;
  it no longer sends the job again. Closing the connection on the signal looked to the client
  like a daemon upgrade, so a queued job was sent a second time, which the job log kept as a
  second job (18 of 60 queued jobs under `timeout` in a test against 0.5.1). A job is still
  sent again when the daemon closed the connection before the job started and no signal came.

## 0.5.1 — 2026-11-12

- Upgrades no longer stop every build behind one long job. After `systemctl --user reload
  slot`, admission is held for at most 60 s (`--upgrade-hold`, 0 never holds); if a job still
  runs, jobs start again and the next hold begins when the running jobs are expected to end
  within 60 s (from earlier runs of the same command in the same repository) or none runs. The
  daemon re-executes at the first moment no job runs. `slot status` shows `upgrade pending: …`
  until then. The design document describes a handover re-exec that keeps running jobs (not
  built).
- `slot cancel <id>` cancels a queued or running job: a running job's process group gets
  SIGTERM, then SIGKILL after 5 s, as when its client goes away. Only the user who submitted
  the job may cancel it. Before, `slot cancel 12` was queued as a build running a command named
  `cancel`.
- A command not found on `PATH` is refused at once (`slot: cancle: not found in PATH; not
  queued`, exit 127) instead of waiting in the queue and failing when it starts.

## 0.5.0 — 2026-11-12

- Call mode: while a call uses the microphone or the camera, the headroom goes up to the call
  value (40 % by default) and back to the earlier value 2 minutes after the call. A call is a
  running PipeWire capture stream linked to a microphone or camera node, or a process holding
  `/dev/video*`; level meters, mixers and Claude Code's voice input (process `claude`) are
  ignored (`--call-ignore`), and an ALSA client is named by its process. `slot headroom --call
  N` sets the call value at run time (0 turns call mode off); a headroom set by hand during a
  call stays. `slot headroom`, `slot status`, `/api/limits` and a badge in the web UI show it.
- sccache watchdog: the daemon watches the private jobserver of every sccache server of its
  user and writes back the tokens a server lost, once for 60 s it had none free, fewer compiles
  than its pool, a waiting client and under 5 % CPU. Each refill goes to the journal and
  `census.jsonl`; `slot status` shows the count. `--sccache-watch false` turns it off.
- Admission by disk and memory: a job waits before taking slots while the filesystem of its
  directory or `CARGO_TARGET_DIR` has under 25 GB free (`--min-free-disk`), or while available
  memory does not cover its expected peak (90th percentile of earlier runs of the same command)
  plus 4 GB (`--min-free-memory`). A job is never held for memory while no other job runs. The
  client prints `slot: job N waiting: …`; `slot status` and the web UI queue show the reason
  (`wait_reason` on the job).
- Jobs under `--memory-max` run in `slot.slice`, and the headroom's CPU quota is set there too;
  before, they ran outside the quota.
- The design document records the measurement behind not coalescing identical concurrent jobs:
  0 overlapping pairs from different sessions in 740 jobs.

## 0.4.1 — 2026-11-12

- The pool no longer shrinks when the daemon re-executes under a headroom. The default
  `--tokens` and the core count behind the CPU quota came from
  `std::thread::available_parallelism`, which reads the cgroup's CPU quota: a daemon that
  re-executed inside its own `CPUQuota=1200%` on 20 cores counted 12, sized the pool at 12 and
  set the next quota from 12 (measured: `headroom 40%: 7 of 12 tokens, cpu quota 720%`). They now
  count the CPUs online on the host (`/sys/devices/system/cpu/online`), and so do `node-test`
  percentage worker flags.

## 0.4.0 — 2026-11-12

- The repository is a Claude Code plugin marketplace (`claude plugin marketplace add
  beyond10x/slot`, then `claude plugin install slot@slot`). The plugin in `plugin/` carries the
  skills `slot:building`, `slot:init`, `slot:upgrade` and `/slot:warden`, a `PreToolUse` hook and
  the `slot-warden` agent. The skills also load in Codex.
- `slot hook claude-pre-tool-use`: the hook. It refuses a Bash command that compiles or runs
  tests outside the pool (cargo and go builds unless the PATH shim is installed, `make` and `task`
  targets named like a build, `npm test`, vitest, jest, `playwright test`), with one line naming the `slot` command to run
  instead. `SLOT_HOOK=warn` adds the line as context instead; `SLOT_HOOK=off` allows everything.
- `slot sessions`: agent sessions that build outside the pool, with cores averaged over the
  daemon's history and the commands running outside it now; `--json` for agents.
- Commands named `headroom`, `sessions` or `hook` need `slot run`.

## 0.3.1 — 2026-11-12

- Upgrades finish on a busy machine. After `systemctl --user reload slot` the daemon admits no
  new job and re-executes once no job runs, instead of waiting for a moment with nothing queued.
  A client whose job was still queued sees the connection close before the new `start` frame,
  prints `slot: daemon upgrading, resubmitting job`, waits up to 10 minutes for the socket and
  sends the same command again, once. A job that had started is not resubmitted.
- A 0.3.0 client could not read `/api/state` from an older daemon (`missing field limit`). Every
  field added since 0.1.0 now has a default.
- `slot headroom` and the web UI's slider report an older daemon instead of treating its web
  page as success: an answer that is not JSON is an error, and the daemon now answers an unknown
  `/api/` path with 404.
- A job that asked for more slots than circulate under a headroom released the slots it asked
  for instead of the ones it held, adding tokens to the pool until the next idle moment.

## 0.3.0 — 2026-11-12

- Headroom: a share of the CPU, 0 to 50 %, that builds leave free for interactive work such as a
  video call. Set it with the **headroom for you** slider in the web UI, `slot headroom <percent>`
  or `PUT /api/limits`. The daemon withholds that share of the pool's tokens and, when it runs as a
  systemd user unit, sets `CPUQuota` on its own unit, which caps every job together. The value is
  saved in `limits.json` and applied again after a restart. `slot serve --cpu-quota false` keeps
  the token limit only.
- `/api/state` and the event stream report `limit` (tokens that circulate) and
  `headroom_percent`; `slot status` shows `X of Y slots (H% headroom)` while a headroom is set.
- `PUT /api/limits` needs `Content-Type: application/json` and refuses a browser `Origin` other
  than the daemon's own page.

## 0.2.0 — 2026-11-12

- `contrib/slot-shim`: a `PATH` shim for `cargo` and `go` that sends build, check, test, clippy,
  doc, bench and install through slot and runs every other subcommand directly, so agent shells
  build through the pool without a `slot` prefix. Install steps in the agent-integration guide.
- Test binaries no longer start one thread per core while their job holds one slot:
  `RUST_TEST_THREADS` and `NEXTEST_TEST_THREADS` default to `slot serve --test-threads` (a
  quarter of the pool, at least 2) in rust jobs and in wrapper jobs such as `slot task check` or
  `slot bash script.sh`; `GOMAXPROCS` defaults to the slots held in go jobs and to
  `--test-threads` in wrapper jobs. A value the caller set is kept.
- New toolchain `node-test` for `playwright test`, vitest and jest: the job holds one slot per
  worker, read from `--workers`/`-j` or `--maxWorkers`/`--max-workers`, 4 without a flag.
- `slot status` prints the pool and every queued and running job. A command named `status` now
  needs `slot run status`.

## 0.1.0 — 2026-11-12

- `slot serve`: one GNU-make jobserver FIFO shared by every job, FIFO-ordered admission,
  lost-token reconcile, job log (`jobs.jsonl`), live web UI with timeline, slot usage, cores per
  toolchain and job output.
- `slot <command…>` and `slot run`: run a build through the daemon; local fallback when the
  daemon is unreachable. A queued job prints its place in the queue. `slot` inside a slot job
  runs the command directly instead of queueing a second time.
- Remote mode (`SLOT_HOST`): rsync over ssh, `slot proxy`, server-side target directories,
  output paths rewritten to the client.
- Toolchains: rust (jobserver client), go (fixed slots, `-p` follows), other (one slot, pool
  passed down).
- CPU attribution of work done inside sccache through the `SLOT_JOB` tag.
- Live view of each running job: the crates, build scripts, tests and linkers it runs now.
- Builds run at CPU weight 20 (`--cpu-weight`), so interactive work keeps the CPU.
- Host census: every build process on the host, run by slot or not, by tool family and by agent
  session, with CPU, memory and IO pressure; written to `census.jsonl` every 10 s and shown in
  the UI. `GET /api/history` serves the last 15 minutes.
- Adaptive pool controller in observe mode: it computes a recommended pool size from cores,
  builds slot does not run and CPU pressure, and does not enforce it yet.
- `GET /metrics` in Prometheus text format.
- SIGTERM drains running jobs; SIGHUP re-executes a new binary in place once no job is active.
  `contrib/slot.service` is a systemd user unit that uses both.

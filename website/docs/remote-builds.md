---
title: Remote builds
description: Run builds on a build server over ssh, with the repository synced by rsync and target directories kept on the server.
---

# Remote builds

With `SLOT_HOST` set, `slot <command…>` runs the build on another machine. The repository is
synced there with rsync, the daemon on that machine queues the job on its own pool, and output and
exit code come back as for a local build. Target directories stay on the server, which takes
both the CPU load and the disk use off the workstation.

```text
workstation                               build server
slot cargo test -p foo
  1. rsync repository ──ssh──►            <ws-root>/<workspace-id>/
  2. ssh <host> slot proxy ──►            slot serve: queue, pool
                                            cargo test -p foo
                                            CARGO_TARGET_DIR=<cache-root>/target/<workspace-id>
  3. stdout, stderr, exit code ◄──
```

## Set up the server

1. Install slot on the server ([Getting started](getting-started.md#install)) and run
   `slot serve`, for example with the systemd user unit.
2. Make sure a non-interactive ssh session finds `slot` on `PATH`, or set `SLOT_REMOTE` on the
   workstation to its full path on the server. A stock Debian account does not: `~/.local/bin`
   is on `PATH` only in login shells, and `ssh host cmd` is not one.
3. Install `rsync` on both machines.
4. Give the server what the builds need: the toolchains (rustup, go), and read access to any
   private Go modules. A cargo git dependency needs none: this machine fetches it and copies it
   ([below](#git-dependencies-come-from-this-machine)).
5. Check the disk floor. A job waits while its filesystem has less than `--min-free-disk`
   (default 25 GB) free, and the client prints why. A server with a smaller disk needs a lower
   value, for example `slot serve --min-free-disk 5`, or `slot min-free-disk 5` on the running
   daemon. The memory floor works the same way:
   `--min-free-memory` (default 4 GB) plus a job's expected peak must be available, so on an 8 GB
   server a second large build waits for the first; lower it there.

Jobs on the server start from the daemon's own environment (its `PATH`, `HOME` and toolchain
installs), not from the workstation's. With the systemd unit, that is the unit's `PATH`.

A cloud machine with NVMe instance storage (Amazon Linux 2023) can be set up by the scripts in
[`contrib/node/`](https://github.com/entaxis/slot/tree/main/contrib/node): `provision.sh` on
the machine (a bare image becomes a complete node; nothing is copied from the workstation) and
`push.sh check` on the workstation, which lists where the node's rust, go and node versions
differ from the workstation's (the node installs go and node at pinned releases). That check is a
version parity report, not an integrity check: it runs as the build user, and a job that runs as
that user can alter what the node reports. Every download `provision.sh` makes is checked against
a pinned SHA-256 before anything is unpacked or run, and `provision.sh check` names a running unit
whose definition or slot binary is not the one on disk. `provision.sh apply` ends with a line that
names the slot the daemon runs and the slot installed while its restart still waits for jobs or a
drain, and `apply --wait` ends only once the daemon runs the installed slot (exit 1 when it does
not). Names, keys and paths come from a config
file outside the repository. A node whose jobs are timed, a bench node, is set up by the same
script with `ROLE=bench` (perf counters, one thread per core, the jobs on CPUs of their own, the
timers off, one timed job at a time through the device `bench`), and `launch.sh` makes its
instance from a values file, launching only a plan its owner approved: the
[README](https://github.com/entaxis/slot/blob/main/contrib/node/README.md#a-bench-node) of
`contrib/node/`.

## Use it from the workstation

```console
export SLOT_HOST=buildbox
slot cargo test -p foo
```

`buildbox` is any name `ssh` accepts, including a `Host` entry in `~/.ssh/config`. Key-based
login without a prompt is required.

Remote mode needs a git checkout: the repository root is `git rev-parse --show-toplevel` of the
current directory.

## What happens

1. **Workspace id.** The repository root and the workstation's host name are hashed into a
   16-character id. Each worktree has its own root and therefore its own id, so parallel worktrees
   never share a mirror on the server.
2. **Sync.** rsync copies the repository to `<host>:<SLOT_WSROOT>/<id>/` with `--delete` and
   excludes for `.git` (a `.git` the mirror holds is deleted; the job gets the
   [git state](#git-state-of-the-job) in variables), the toolchain's output directories (`/target`) and cargo's build
   directories: `<dir>/target` beside every `Cargo.toml`, any directory named `target` that
   holds `CACHEDIR.TAG` or `.rustc_info.json`, and any other directory whose `CACHEDIR.TAG`
   cargo wrote (`--target-dir build/tools`). By default what git ignores stays on the
   workstation too (`.env`, a local settings file, a nested checkout). The list is git's own
   (`git ls-files --others --ignored --exclude-standard --directory`): a `!` line of a
   `.gitignore` re-includes what git re-includes (below `.run/*` a `!.run/revisions/` does,
   below an excluded `.run/` nothing does), and a file git tracks is always sent, whatever a
   `.gitignore` names. A repository nested in the tree that git does not ignore applies its own
   `.gitignore`, and a file it does not track also stays here when an outer `.gitignore` names
   it. A root that is no git work tree, or one where a git call fails, gets rsync's reading of
   each `.gitignore`. On the node, the copy of each `.gitignore` keeps what a job wrote below a
   path it names (build output) from the sync's `--delete`; a file that came from here (tracked,
   or sent by the last sync) is deleted there once it is gone here. With
   `SLOT_SYNC_IGNORED=1` what git ignores is sent as well (generated files, `node_modules`) and
   only the excludes above leave files out. A job on a build node gets this mode: the node
   wrapper sets it (a caller's `0` wins), and so does the daemon for a job it
   [hands to a node](#hand-queued-jobs-to-a-node). A nested checkout git ignores is then sent
   with its `.git` but never with its cargo build directory, so a binary built in it here is not
   on the node: build it in the job. Uncommitted changes are included in both modes.
   While another remote job of the same tree runs on the workstation, the sync deletes on the
   server only the paths the previous sync of this mirror sent that are gone here, and keeps
   everything else, so it removes nothing that job wrote; it prints `slot: sync keeps the
   server's extra files: job of pid <n> runs in this tree (<k> file(s) gone here deleted
   there)`. The paths to delete reach rsync in a filter file, not as arguments, so their number
   has no limit. An upload holds one of `SLOT_UPLOAD_SLOTS` (3) slots of the workstation and waits
   at most `SLOT_SYNC_LIMIT` for one; that wait counts against neither the sync's
   `SLOT_SYNC_LIMIT` nor `SLOT_SYNC_STALL`, which start with rsync. It is sent compressed at
   most at `SLOT_UPLOAD_BWLIMIT` (2000 KiB/s), so three at once stay under about 50 Mbit/s.
   rsync compares every file by its content (`--checksum`), not by size and modification time, so a file changed at the same size
   and time is sent too. The first sync of a tree reads every file on both sides. After a sync
   the client keeps, per mirror and server, each file's size, modification time, inode and change
   time; the next sync first runs the same rsync as a dry run, which reads no file, and only the
   files whose stamp changed here, or that the server lacks or holds at another size, go by
   content; the sync line then says `, 3 of 41200 files read (the others unchanged since the
   last sync)`. A repeat sync of an unchanged tree reads no file. A file changed at the same size
   and modification time has another change time, which no program can set back, so it still
   goes. More than 2,000 changed files, or a dry run that fails (a server whose `slot shell`
   predates the dry run refuses it), sync every file by content as before. Not seen: a file a job
   changed on the server at the same size while the return sync is off. The mirror does not
   take the workstation's modification times (`--no-times`): a file whose content changed gets
   the server's time of the sync, and a file whose content did not change keeps the time it has
   on the server. cargo decides by modification time, so a change that was made on the
   workstation before a build the server ran on the old content, and synced after it, is still
   newer than that build and is compiled; and a `touch` on the server outlives the next sync.
   Over a persistent ssh
   connection a rerun only sends the changed files. The client prints one line per sync, for
   example
   `slot: synced to buildbox in 0.4 s, 81234 bytes sent, at 1a2b3c4 + 3 changed files, mirror ~/.local/state/slot/ws/0f3c9a1b2d4e5f60`:
   the commit checked out, the number of files `git status --porcelain` lists, and where the
   tree went on the server, which is the mode the job runs in there: `mirror <dir>` under the
   server's workspace root (`~/…`: relative to the home of the server's account), or `same
   path` ([Mirror at the same path](#mirror-at-the-same-path)). The job's own output does not
   tell the two apart: the server writes the client's path for the mirror's there. Two calls
   from one worktree sync one after the other; the second waits for the first.
   Symlinks stay links. A link whose target lies outside the tree is sent as the link, never as
   the file it points to, so it dangles on the server unless the target exists there too; the
   line counts such links: `2 symlinks leave the tree (sent as links)`. Before the sync, the
   client lists the tree with the same `rsync` it syncs with (`--list-only`, nothing is sent).
   If that `rsync` would send the target in place of such a link (a wrapper on `PATH` that adds
   `--copy-links` or `--copy-unsafe-links`), the sync is refused and the job runs on this
   machine's daemon (see [When the server is unreachable](#when-the-server-is-unreachable)).
3. **Siblings.** Before the sync the client asks the server for other mirrors of the same
   repository (same `origin` URL, so every worktree and clone of it). rsync gets up to four of
   them as `--copy-dest`: a file the new mirror lacks is copied on the server when a sibling has
   the same content, and a changed file is sent as a delta against the sibling's. The first sync
   of a new worktree then sends what differs from its siblings, not the whole tree; the line then
   names `1 sibling mirror as base`. A server whose
   slot does not know the step gets the plain sync; the line then says the bytes were not
   counted.
4. **Run.** `slot` starts `ssh <host> slot proxy`, which connects to the server daemon's socket.
   The daemon runs the command in the mirror, in the same subdirectory you called it from. While
   that daemon does not answer, the job waits and is sent again (see [When the server's daemon
   does not answer](#when-the-servers-daemon-does-not-answer)).
5. **Caches.** rust and other jobs get `CARGO_TARGET_DIR=<cache-root>/target/<id>`; go and other
   jobs get `GOCACHE=<cache-root>/go-build`. The cache root is `slot serve --cache-root`, by
   default `<state-dir>/cache` on the server.
6. **Output.** Paths under the server's mirror in the output are rewritten to the local
   repository path, so `file:line` in compiler errors points at local files. The target
   directory of step 5, or of a [tree view](#one-path-for-every-tree-of-a-repository), is
   rewritten the same way: a path in the output is not where the file lies on the server.
   `sh -c 'echo "$CARGO_TARGET_DIR" | rev'` prints the real one, reversed.
7. **Return.** What the job wrote in its tree comes back, and what it deleted there is deleted
   here (see [What the job wrote or deleted comes back](#what-the-job-wrote-or-deleted-comes-back)).

`SLOT_WSROOT` on the workstation must name the directory the server daemon uses as `--ws-root`.
The defaults agree: `.local/state/slot/ws` relative to the remote home directory, and
`<state-dir>/ws` with the default state directory `~/.local/state/slot`. If you change one,
change the other.

## Environment

Only variables the job's toolchain admits cross to the server: for rust `CARGO_*` (not
`CARGO_TARGET_DIR`, `CARGO_HOME`, `CARGO_BUILD_JOBS`), `RUST*`, `NEXTEST_*`, `INSTA_*`; for go
`GO*` (not the cache and path variables) and `CGO_ENABLED`; for all, terminal and locale variables.
The full lists are on [Toolchains](toolchains.md). `HOME`, `AWS_*` and other variables no
toolchain admits never cross.

To forward more variables, list their names in `SLOT_ENV`, comma-separated:

```console
export SLOT_ENV=DATABASE_URL,FEATURE_FLAGS
```

A name that looks like a credential never crosses, whether a toolchain admits it or `SLOT_ENV`
lists it: one that contains `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `PASS`, `CREDENTIAL`,
`_KEY`, `AUTH`, `SSH_` or `AWS_SECRET`, or that has `PAT`, `DSN` or `KEY` as a word between
underscores (`NPM_PAT`, `SENTRY_DSN`; not `PKG_CONFIG_PATH`). So `CARGO_REGISTRY_TOKEN` and
`DB_PASS` stay on the workstation. The client names each one it held back on stderr, never the
value:

```text
slot: not sent to buildbox, the names look like a credential: DB_PASS, NPM_PAT
```

slot 0.6.0 and older sent such names through a toolchain's prefix; releases before this one sent
any name `SLOT_ENV` listed.

## Git state of the job

Every remote job, on every node and by every route (`SLOT_HOST`, or a job the daemon
[hands to a node](#hand-queued-jobs-to-a-node)), gets the git state of the tree it was synced
from, read on the workstation before the job:

| variable | value |
|---|---|
| `SLOT_GIT_HEAD` | the full sha of `HEAD` |
| `SLOT_GIT_DIRTY` | `1` when `git status --porcelain` lists anything (a change not committed, an untracked file git does not ignore), else `0` |
| `SLOT_GIT_BRANCH` | the branch `HEAD` is on; not set on a detached head |
| `SLOT_GIT_TOPLEVEL` | the root of that tree where the job runs, without links (as `git rev-parse --show-toplevel` prints it); set by the node's daemon with `SLOT_GIT_HEAD` |

None is set for a tree that is no git checkout or has no commit. A value the caller forwards in
`SLOT_ENV`, or one in the server daemon's environment, is replaced.

Each other [root of the job's workspace](#workspace-roots) gets the same state of its own tree,
numbered from 1 in the order of the record's `extra_trees`:

| variable | value |
|---|---|
| `SLOT_GIT_ROOT_<n>_TOPLEVEL` | the root's path where the job runs (in a [tree view](#one-path-for-every-tree-of-a-repository), its place there); always set |
| `SLOT_GIT_ROOT_<n>_HEAD` | the full sha of the root's `HEAD` |
| `SLOT_GIT_ROOT_<n>_DIRTY` | `1` when `git status --porcelain` lists anything there, else `0` |
| `SLOT_GIT_ROOT_<n>_BRANCH` | the root's branch; not set on a detached head |

A root that is no git checkout or has no commit gets only its `TOPLEVEL`. Any `SLOT_GIT_ROOT_*`
the caller forwards or the server daemon holds is replaced. A build in a root finds its own number
by its directory: the `n` whose `TOPLEVEL` holds it.

None of these values comes from git's configuration: they are `HEAD`, the porcelain status and the
branch name. No remote URL, user or other config value reaches the job.

The variables describe the tree the job was synced from and nothing in it: a checkout nested in
the tree (a git-ignored tool checkout, sent with `SLOT_SYNC_IGNORED=1`) gets the outer tree's
values too. A build script that labels its binary with the commit uses them only when git names
`SLOT_GIT_TOPLEVEL` as its toplevel, or names none (a mirror has no `.git`), and asks git
otherwise:

```sh
own=$(git rev-parse --show-toplevel 2>/dev/null)
if [ -n "${SLOT_GIT_HEAD:-}" ] && { [ -z "$own" ] || [ "$own" = "${SLOT_GIT_TOPLEVEL:-}" ]; }; then
  head=$SLOT_GIT_HEAD dirty=$SLOT_GIT_DIRTY
else
  head=$(git rev-parse HEAD)
  dirty=$(test -z "$(git status --porcelain)" && echo 0 || echo 1)
fi
```

A node older than this rule sets no `SLOT_GIT_TOPLEVEL`: the script then takes the variables only
where git finds no checkout.

Read git in the job itself only for what these do not carry. A mirror below the workspace root
has no `.git`: the sync sends none, and deletes one the mirror holds from an earlier sync or
mechanism, so git there finds no repository on any node. A tree
[mirrored at the same path](#mirror-at-the-same-path) has its git directory, synced before every
job. When that sync fails, the job does not start on the node: the client prints `slot: remote
build on <host> did not start (git directory … not synced: …)` and exits 3, and a job the daemon
handed to the node goes back to its queue. This includes a wait for another sync of the same git
directory (a first sync of a large `.git` under the upload cap) that runs longer than
`SLOT_SYNC_LIMIT`. Up to 0.54.0 such a job ran, and git in it read the node's older copy of the
directory. Before 0.51.0 a mirror kept a `.git` that an earlier sync
had left, so git there answered with an old commit on one node and with none on another.

## Trees that never leave this machine

A file of path prefixes lists trees whose content is never synced to a server: one absolute path
per line, `#` starts a comment. Its path is `never_sync_file` in the host configuration
(`$XDG_CONFIG_HOME/slot/cluster.toml`), by default `$XDG_CONFIG_HOME/slot/remote-deny`:

```text
# customer data
/srv/work/customer-a
/srv/work/customer-b/
```

A job is never synced when one of these lies under a listed prefix: its working directory, its
checkout's root, its checkout's git directories (a linked worktree's are in its main
repository), a tree an argument names (`--manifest-path`, `-C`, `--dir`, `--directory`), or a
root of the job's workspace ([Workspace roots](#workspace-roots)). The
same holds for a tree that is `/`, the home directory or a directory above it. A prefix matches
whole path components (`/srv/work/a` does not hold `/srv/work/ab`), on the paths as written and
with their symlinks resolved.

Such a job runs in this machine's pool with the reason `never sync: <prefix>` (`never sync: home
directory`), which also keeps the daemon from handing it to a node. With `SLOT_HOST` set the
client says so:

```text
slot: never sync: /srv/work/customer-a: the tree is not synced to buildbox; running on this machine
```

The check is in the `slot` binary, so it holds however the binary is called: with `SLOT_HOST`
already set, through a wrapper or without one. A list file that cannot be read, or a host
configuration that does not parse, keeps every job on this machine.

Nothing failed, so the job runs here without `SLOT_REMOTE_FALLBACK`, and it runs here whatever
else the caller's environment holds, with one exception: a job whose caller named its node
with a `SLOT_NODE` of its own does not run at all, exit 2
([A job whose caller named its node](#a-job-whose-caller-named-its-node)). When the job
starts here the daemon says so once more, with the job's id
(`slot: job 4812 runs on this machine: never sync: /srv/work/customer-a`). One call ends with
exit 3 instead, and its line has no
`; running on this machine`: the client that this machine's daemon started itself for a job it
handed to a node ([Hand queued jobs to a node](#hand-queued-jobs-to-a-node)). The daemon gives
that client `SLOT_SPILLED` and `SLOT_PHASES_FILE`, and it queues the job here again when the
client ends that way. `SLOT_SPILLED` alone, set by a wrapper beside `SLOT_HOST`, is no such
client: up to 0.39.1 its job ended with exit 3 and ran nowhere; now it runs in this machine's
pool.

The same lists hold for the [git dependencies](#git-dependencies-come-from-this-machine) the
checkout's lock files name, together with a second file,
`$XDG_CONFIG_HOME/slot/remote-deny-origins`. Either file may hold either kind of line:

```text
/srv/work/customer-a
origin:*git.example.org[:/]team/*
```

- `/abs/path`: a path prefix, as above. A `git+file` source whose path lies under it is denied.
- `origin:<pattern>`: a shell pattern, matched as a shell's `case` matches it (`*` any run of
  characters, `/` included; `?` one character; `[...]` and `[!...]` classes), without regard to
  case, against the whole URL cargo fetches: the source without `git+`, its `?query` and its
  `#revision` (`git+https://git.example.org/team/dep.git?branch=main#…` is
  `https://git.example.org/team/dep.git`). The pattern above denies that URL and
  `ssh://git@git.example.org/team/dep`, not `https://git.example.org/teamwork/dep.git`.

`origin` may be written in any case, with spaces around the `:`, and ` #` starts a comment. Any
other line that is neither empty nor a comment keeps every job on this machine, with a reason
naming the file and the line; the tree check above ignores `origin:` lines.

Each URL is matched in several forms, and one denied form is enough: as written; normalised
(scheme and host in lower case, without a trailing dot of the host, a default port or a doubled
`/`, a `file` path percent-decoded, `user@host:path` as `ssh://user@host/path` and
`[user@host:port]:path` as `ssh://user@host:port/path`); bare, without user and port and without
a trailing `/` or `.git`, as `scheme://host/path` for its own scheme and for `https`, `http`,
`ssh`, `git`, `git+ssh` and `ssh+git`, and as `host/path`; the URL git fetches after a
`url.<base>.insteadOf` rule; and for ssh the host name `ssh -G` resolves an alias to. So a URL
is denied when the pattern matches its full form or its host and path:
`*git.example.org[:/]team/*` also denies `ssh://git@git.example.org:2222/team/dep`,
`https://git.example.org/team/*` also denies `https://user@git.example.org/team/dep` and
`ssh://git@git.example.org/team/dep`, and a pattern ending in `dep.git` also denies the URL
ending in `dep`. Write patterns without a user or a port: a pattern that names them matches only
URLs that name them.

Matching does not resolve names: an IP address or another DNS name for a denied host is not
caught by an `origin:` pattern. Nor is an HTTP redirect: git follows one from an allowed host to
a denied one, and the check sees only the URL before it.

A URL that cannot be taken apart is denied, and so is a lock file that does not parse or a `git+`
source without a full revision while either list names anything. For a checkout with a
`Cargo.lock`, the job also stays here when `git` or `ssh` cannot answer the lookup within 10 s,
when the cargo home is not an absolute path (`CARGO_HOME` relative, or neither `CARGO_HOME` nor
`HOME` set), or when a cargo configuration replaces a git source (a `[source.<name>]` table with
`replace-with` where it or its replacement has `git`, in a `.cargo/config.toml` of the checkout,
above it or in the cargo home): cargo would then build another repository than the URL the lock
file names. A cargo configuration with a top-level `include` keeps the job here too: the files
it names are not read. A job stays on this machine when a `git+` source of one of its checkout's
`Cargo.lock` files is denied, with the reason `git dependency denied: <source>`:

```text
slot: git dependency denied: git+https://git.example.org/team/dep.git?branch=main: the tree is not synced to buildbox; running on this machine
```

The job then runs in this machine's pool as the job of a listed tree does: neither the tree nor
the dependency is sent, its exit code is the command's, and its record carries the reason in
`local_reason`. Exit 3 is kept for the one call named above, the client of a job this machine's
daemon handed to a node.

With both files naming nothing no lock file is read.

### Only trees with an allowed remote

The deny lists name what someone thought of in advance: a repository without a remote matches no
`origin:` pattern. An allow list turns that around. When `$XDG_CONFIG_HOME/slot/remote-allow-origins`
exists (`allow_origins_file` in the host configuration names another absolute path), a tree goes
to a node only when one of its own remotes (`remote.<name>.url` of the repository's own
configuration) matches a line, and no `origin:` pattern of the deny lists matches one of its
remotes:

```text
# the forges whose repositories may be built on a node
*git.example.org[:/]team/*
origin:https://forge.example/org/*
```

One shell pattern per line, matched as an `origin:` pattern is (an `origin:` before it is
allowed, ` #` starts a comment), against each remote URL as written, normalised and bare, without
a lookup: `url.<base>.insteadOf` and ssh aliases are not resolved. A repository with no remote, a
folder without git and a repository whose remotes the list does not name run in this machine's
pool with the reason `never sync: no allowed remote (<tree>)`:

```text
slot: never sync: no allowed remote (/srv/work/private): the tree is not synced to buildbox; running on this machine
```

The client checks the job's own tree, with or without `SLOT_HOST`, the tree of a job the daemon
hands to a node, and every other root of the job's workspace ([Workspace roots](#workspace-roots));
a root that is refused keeps the whole job here (`never sync: no allowed remote (root
/srv/u/specs)`). An empty file allows nothing. A file that cannot be read keeps every job here.
Without the file nothing changes.

A repository that has no remote at all is allowed by its path, on a line of its own:

```text
path:/srv/u/bench-tool
```

The line names the checkout at that path (its top is the path and its git directory is
`<path>/.git`) and each linked worktree of it (its git directory is an entry of
`<path>/.git/worktrees/` whose `gitdir` file names the worktree's own `.git`), compared after
links are resolved; git is asked without the caller's `GIT_DIR` and the like, so a folder whose
`.git` file, or whose caller, points into the repository is neither. It allows only a checkout
that has no remote in any configuration git reads there (its own, an included file, a
worktree's, the user's and the system's): a repository with a remote is judged by its remotes
alone, and a folder without git stays here. The deny lists still apply. A `path:` line
without an absolute path allows nothing. The tree reaches the node as any other does; a job that
needs its commit reads it from [`SLOT_GIT_HEAD` and `SLOT_GIT_DIRTY`](#git-state-of-the-job), set
on the caller's machine.

### Remove a tree from a node

A tree that reached a node by mistake is removed there with one command:

```console
$ slot nodes forget build-1 /srv/u/src/private
removed /srv/u/src/private (48213504 bytes freed)
removed /srv/u/.local/state/slot/ws/3fa2c1d09b7e4a11 (its link)
```

It runs the node's `forget` step through the node's `ssh` line and `slot_path` from the host
configuration file (`--cluster-file`, as for the other `slot nodes` commands). The path is the
tree as the node sees it: a workspace mirror `<ws-root>/<id>`, or a tree below one of the node's
`--same-path-root` directories. The node removes the tree and its records in the workspace root
(for a same-path tree, the workspace root's links to it), and prints each with the bytes freed.
It refuses, with exit 126 and `slot shell: refused: …`, a path with `..`, a root itself, any
other path, and a path with a symbolic link below its root. A same-path path that is itself a link
(a stale one, left by a root named through a link) loses the link only, never what it points to,
unless a job uses that directory. It refuses with exit 1 a tree a queued or running job of its
daemon uses (the job's working directory, a root of its workspace or its target directory in it, or
the synced tree that holds them), the checkout that holds the git directory of such a job's linked
worktree, and any tree while its daemon does not answer on
`--http`, since it cannot tell which trees are in use. The target directory a mirror built into
stays; the cache removes it as it removes any other. `journalctl -t slot` on the node shows what
the step removed and the address it came from.

## ssh options

By default `slot` calls ssh with a shared control connection, so the sync and the run reuse one
connection, and it lives for ten minutes after the last call:

```text
ssh -o ControlMaster=auto -o ControlPersist=10m -o ControlPath=$XDG_RUNTIME_DIR/slot-ssh-%C -o ConnectTimeout=3
```

`SLOT_SSH` replaces this whole command, split on whitespace, for both rsync and the run:

```console
export SLOT_SSH="ssh -p 2222 -o ConnectTimeout=3"
```

## When the server is unreachable

If the remote job cannot start (the host is down, ssh is refused, the sync fails, for example
because the server disk is full), the job does not run, and `slot` exits with 3 and prints
`slot: remote build on <host> did not start (…); the job did not run (set SLOT_REMOTE_FALLBACK=local
to run it on this machine's daemon instead)`. A build you sent to a server stays off this machine
unless you ask for it.

With `SLOT_REMOTE_FALLBACK=local`, `slot` sends such a job to this machine's daemon instead and
prints `slot: remote build on <host> did not start (…); running it on this machine's daemon`; the
job then waits for slots in the local pool like any other. From 0.8.0 to 0.38.0 this was the
default; before 0.8.0 the command ran directly, outside the pool. If the connection drops while
the job runs, `slot` prints `slot: connection to daemon lost` and exits with 3; the daemon
cancels the job.

`SLOT_REMOTE_FALLBACK=local` does not apply to a job whose caller named its node with a
`SLOT_NODE` of its own: that job runs on its node or nowhere, and a start that fails ends it
with exit 3 ([A job whose caller named its node](#a-job-whose-caller-named-its-node)).

A slow link gets the same treatment. A sync whose rsync, with the processes it started (its
ssh, its receiver), reads and writes no byte for `SLOT_SYNC_STALL` (default 60 s), or that runs
longer than `SLOT_SYNC_LIMIT` (default 5 min), is killed with its ssh, with
`(sync killed: no byte moved for 60 s)` or `(sync killed: ran over 300 s)` in the line above. An
rsync that someone else kills ends the same way. The job is never sent to the server after a sync
that did not finish. A fetch and the return sync are watched the same way.

Files that other jobs of the same tree write or delete during the sync do not fail it. When rsync
ends because a file vanished (exit 24) or changed while it was read (exit 23), `slot` runs it
again, at most twice more within `SLOT_SYNC_LIMIT`; a file that still vanishes is taken as gone,
and the rest reaches the server. Any other rsync failure fails the sync as above.

## The job on the workstation

From before it scans the tree to the job's end, the client shows its job on the workstation's
daemon, in `slot status`, `/api/state` and the live view. The job is queued with the phase
`syncing` while the client scans and sends the tree, with the bytes it read so far
(`syncing to buildbox, 812.4 MB read`), then `queued on <host>` until the server starts it; it
runs, and ends with its exit code. It holds no slot of the workstation: `slot status` counts such
jobs on a line of their own (`direct: 2 jobs to buildbox`) and the job's `direct` field is set.
The row ends as cancelled when the client goes away before the job ended; `slot cancel <id>` of
the row ends the client. It is not written to
the workstation's job log: the server logs the job. A reload of the workstation's daemon
(`systemctl --user reload slot`) keeps the row, its id and the client's connection, queued or
running, and the ended rows among the kept jobs; the client notices nothing. A row the new
daemon cannot follow is named in the journal
(`slot: handover: remote job <id> on <host> (…) not followed: …`) and ends as cancelled. A job
the workstation's daemon handed to a
node ([Hand queued jobs to a node](#hand-queued-jobs-to-a-node)) shows `syncing` on its own row
while its client syncs. With no daemon on the workstation, or one that predates the step, the job
runs as before, without a row.

## When the server's daemon does not answer

A server can be reached while its daemon takes no job: a daemon that was told to stop removes its
socket and lets its running and queued jobs end before it starts again, and a daemon that
reloads drops a job it had queued. `ssh <host> slot proxy` then ends before the job's process
started. When the daemon's socket is missing or refuses the connection, the server's
[`slot shell`](#restrict-the-key-to-slot) says so in one line and exits with 75:

```text
slot shell: daemon not answering: connect /run/user/1000/slot.sock: No such file or directory (os error 2)
```

The job waits: `slot` prints once

```text
slot: waiting for buildbox: its daemon does not answer (a restart or a drain); the job is sent again when it answers
```

and sends the same request again every 5 s until the daemon takes it. The tree is not synced
again, and the job runs once.

The wait ends after `SLOT_NODE_WAIT`: `35m` by default, given as seconds or a number with `s`,
`m` or `h`. The job then did not start, with `(its daemon did not answer within 35m)` in the line
of [When the server is unreachable](#when-the-server-is-unreachable), and `SLOT_REMOTE_FALLBACK`
decides as it does there. `SLOT_NODE_WAIT=0` turns the wait off: the call ends at once with
`slot: connection to daemon lost` and exit 3, as every release up to 0.38.0 did.

Four calls are never sent again:

- one whose job had started on the server: `slot` prints `slot: connection to daemon lost` and
  exits with 3;
- one that got SIGINT, SIGTERM or SIGHUP: it exits with 128 plus the signal;
- one whose ssh failed itself (exit status 255, which ssh keeps for a host it did not reach or a
  login it did not get): the call ends as it did before the wait;
- one the workstation's daemon handed to the node ([Hand queued jobs to a
  node](#hand-queued-jobs-to-a-node)): it does not wait, whatever `SLOT_NODE_WAIT` says. Its
  client ends with exit 3 at once and the daemon queues the job on the workstation again. A wait
  would count as the job's run time there. That client is known by `SLOT_SPILLED` together with
  `SLOT_PHASES_FILE`, which the daemon sets both. `SLOT_SPILLED` alone, set by a wrapper beside
  `SLOT_HOST` so that a failed start never runs on the workstation, waits like any other call:
  up to 0.40.0 its job ended with exit 3 at once while the node's daemon drained.

While a job waits, `slot status` and the live view on the workstation list it as `queued on
<host>` with `waiting: node draining` ([The job on the workstation](#the-job-on-the-workstation));
its `wait_reason` is `node draining` until it is sent again, and its `waits` and `slot usage`
count the time under `node draining`. A daemon that drains says so in its own node row:
an endpoint lists such a node as `Draining` in `slot nodes list` and the live view, not `Ready`,
and hands it no job until its daemon answers again.

## Target directories on the server

Each worktree has its own target directory on the server, `<cache-root>/target/<workspace-id>`,
next to a record `<workspace-id>.json` of its repository, last use and size.

- **Seeding.** The first job of a new worktree starts from a copy of the most recently used
  target directory of another worktree of the same repository, so dependencies are not compiled
  again. The copy is a reflink (`cp --reflink=always`): instant, and sharing blocks until cargo
  rewrites them. Where the filesystem has no reflinks (ext4), nothing is copied: a plain copy of
  a 4 GB target directory took longer than the compile time it saved. Put the cache root on btrfs
  or xfs to get seeding; the journal says `target directory not seeded: no reflink copy …`
  otherwise. `slot serve --seed-copy copy` takes a byte copy where there are no reflinks. The
  copy is never a hard link: the two worktrees share no file of their target directories.
  After the copy, every source file of the new worktree's mirror that has the same bytes as the
  other worktree's takes that file's modification time, and every other one a time after every
  file of the copy, so cargo builds each crate whose sources differ from the other worktree's
  and takes the rest as built. The job's stderr says `target directory seeded from workspace
  <id> by a copy in 0.4s; 3 source file(s) differ from its sources and build again`, and its
  record names the workspace in `seeded_from`. A client that goes away during the copy ends its
  job at once; the copy finishes on its own.
- **Eviction.** Before a remote job queues, and once a minute without one, the daemon deletes
  synced workspaces, source copy and target directory, least recently used first: every one that
  no job and no sync used for `slot serve --cache-idle` (`24h`), and more while together they
  take more than `--cache-budget` GB, or while the disk has less than `--min-free-disk` free. A
  same-path workspace counts and goes with its tree at the client's path. A worktree with a
  queued or running job, one a process works in, and a target directory another workspace
  builds into are never deleted. A tree that holds what another workspace needs (the git
  directory of its linked worktree, its target directory, a root of its queued or running job)
  stays while that workspace does and counts as used when it was. The journal, and the stderr of a
  job whose start deleted any, name every deleted workspace with the reason and when it was last
  used; `slot status` has a line `workspaces: …` with their number, size and what the last pass
  deleted. `--cache-budget 0` and `--cache-idle off` (the defaults) leave
  only the disk floor; the build node's provisioning sets 300 GB and `24h`.

## One path for every tree of a repository

sccache keys a Rust compile on its working directory, on every `CARGO_*` variable
(`CARGO_MANIFEST_DIR` names the tree, `CARGO_TARGET_DIR` the target directory) and on every
variable rustc records, such as `OUT_DIR`. A second tree of a repository at another path
therefore compiles again what the first compiled, on the same node with the same cache.
sccache's `SCCACHE_BASEDIRS` applies to C and C++ only, and `--remap-path-prefix` names the tree
in the command line, which is part of the key as well.

`slot serve --tree-view <dir>` runs every cargo job of a synced tree in a mount namespace of its
own (bubblewrap, as the daemon's user). There the job's tree is at `<dir>/src/<repository>`
and its target directory at `<dir>/target/<repository>`, whatever their paths on the host, so
every tree of a repository builds at the same two paths and is served what another tree
compiled. Each tree keeps its own files and target directory. `<dir>` is a tmpfs in that
namespace alone: two jobs of one repository that run at once each see their own tree there.

- The job's sccache clients compile themselves (`SCCACHE_CLIENT_SIDE=1`) and use the cache
  server, which runs outside the namespace, only as the store. That costs about 0.1 s for each
  rustc call through the cache.
- The job's output names the real paths: the client's tree and the target directory on the
  node.
- A job whose command is not cargo (`slot task check`, `slot sh -c …`) runs at its own paths,
  as before: a container it starts would get the view's paths, which the container daemon
  outside the namespace does not have.
- The view's target directory is `.slot-view` in the tree's target directory, not the tree's
  target directory itself. A cargo call inside `slot sh -c 'cargo test'` runs at the tree's real
  path and builds into the target directory itself. cargo does not rebuild a binary when only the
  tree's path changed, so a shared directory gave the second call the binary of the first, still
  holding the other path. Each kind of job now builds and runs its own binaries. The output
  names `target/…`, and the client fetches `cargo build`'s products from `.slot-view` on the node
  into its own `target/…`. A client older than this daemon would fetch them from the target
  directory itself: its cargo jobs run at their real path, with
  `slot: warning: tree view not used: the client predates the view's own target directory …`.
- The other roots of the job's workspace (`.slot.toml` `roots`, `--root`) are in the view at the
  same position relative to the tree as on your machine: a root `../specs` of the tree at
  `<dir>/src/core` is at `<dir>/src/specs`, bound read-write from its copy on the node, and the
  record's `view.roots` lists the places. A root named through a link takes its place from the
  path the job names it by: `../core` with `<dir>/core` a link is at `<dir>/src/core`. Only a
  root beside the tree (`../<path>`) has a place.
  A job with a root further up (`../../specs`), or with a root `../<repository>` while the tree's
  own directory has another name, runs without the view, at its real path where its roots are,
  and prints `slot: warning: tree view not used: …` with the root and the place it would have
  had.
- A binary built in the view holds the view's paths where it reads `env!("CARGO_MANIFEST_DIR")`,
  `env!("OUT_DIR")` or `CARGO_TARGET_TMPDIR`: run on the node in a cargo job it finds them, run
  elsewhere (fetched to the workstation, or by hand from `.slot-view` on the node) it does not.
- bubblewrap sets `no_new_privs`: a set-user-id program (`sudo`) does not gain privileges in a
  cargo job.
- The job's clients store each cache entry through the server in one message. sccache's server
  takes none over 8 MiB unless `SCCACHE_MAX_FRAME_LENGTH` names more, and a large crate's entry
  is then never stored: every tree compiles that crate again. The build node's sccache server
  starts with `SCCACHE_MAX_FRAME_LENGTH=1073741824`; a server you start yourself for a daemon with
  `--tree-view` needs it too. A job in the view gets the variable as well, for a server its own
  client starts.

The job's record says what the cache did for it, in `cache`:

```json
"view": {"source": "/srv/slot/view/src/slot", "target": "/srv/slot/view/target/slot"},
"cache": {"hits": 98, "misses": 0, "not_cacheable": 4, "writes": 0, "errors": 0}
```

The daemon starts the job's command under `slot __cache-count`, which points the job's sccache
clients at a socket of its own (`SCCACHE_SERVER_UDS`), passes every message to the server and
back unchanged, and adds up what each client reports for its compile. `hits` and `misses` count
compiles of every language; `errors` counts lookups and stores that failed, a store the server
refused too. `cache` is absent when the server could not be reached as the job started; the
job's clients then use their own address. `compile_server_cpu_s` stays 0 for such a job: its
compiles run in the job, and their CPU time is in `cpu_s`.

Measured on a build node (sccache 0.18.0), `cargo build -p b10x-slot-cli` of this repository in
two trees of one commit: the second tree 25.8 s with 99 Rust misses and no hit at its own path,
15.7 s with 98 hits and no miss in the view, against 12.3 s for compiling the binary crate and
linking alone. The build node's provisioning sets `--tree-view /srv/slot/view`.

## Warm the node after a merge

`slot warm [DIR]` tells the daemon that `main` of a repository moved. Run it in the checkout of
`main` after it took the merge, for example from that checkout's `.git/hooks/post-merge`:

```sh
#!/bin/sh
slot warm
```

It returns at once. The daemon builds the tests of that checkout, from its root, as a warm-up
job: `cargo test --no-run --locked`, or the command `.slot.toml` names. On a node that job
builds into the checkout's own target directory, and when it ends with exit 0 that directory is the most
recently used one of the repository: the next new worktree is seeded from it.

```toml
warm = "task warm"
```

`warm = false` switches it off; `slot warm` then sends nothing. The command is split at
whitespace and runs as written: name `--locked` in a cargo command of your own.

- A warm-up updates no lock file. One that is out of date ends it: with cargo's own line, or
  before the sync to a node with slot's
  ([A lock file that is out of date](#a-lock-file-that-is-out-of-date)).
- The daemon starts one only for a repository a job built on it in the last 24 hours, and one at
  a time per repository; otherwise it answers `slot: <repo> not warmed: <why>`. `slot warm`
  exits 0 either way.
- The job is queued at `low` whatever `slot priority` says, and never promoted.
- A job of a session that still waits for its slots 50 ms after it queued cancels every running
  warm-up. The warm-up's record ends `cancelled` with `cancel_reason` `preempted by job <id>`.
- A daemon that hands jobs to a node hands a warm-up as `slot run --warm -- <command>`, and the
  node runs it as its own warm-up. A warm-up goes only while no other job waits for a node, and
  never holds one back.
- A queued warm-up is dropped at a daemon reload; a running one is handed over.

## Binaries and test binaries come back

A remote `cargo build`, `cargo rustc`, `cargo test --no-run` or `cargo bench --no-run` copies
what it built for the workspace's own packages into the local target directory, at the same
relative paths, with modes and modification times. A `cargo test` or `cargo bench` that runs its
tests ran them on the server and copies nothing back: the local target directory stays as it
was. Name a file with `--fetch target/…` to have it anyway ([Fetch build output back](#fetch-build-output-back)).

```console
slot cargo build -p mytool
./target/debug/mytool --version
slot cargo test --no-run
./target/debug/deps/mytest-1f2e3d4c5b6a7980
```

- **What.** Every executable cargo reports for a package of the workspace (binaries, unit and
  integration test binaries, benches, examples), and the files of `cdylib` and `staticlib`
  targets. Artifacts of dependencies, `.rlib` and `.rmeta` files and the rest of the target
  directory stay on the server.
- **When.** After a build that exits 0; after a `--no-run` test or bench build whatever its
  exit. One line follows, for example
  `slot: fetched 3 artifacts, 41.2 MB, in 0.9 s`. A copy that fails prints
  `slot: artifacts not fetched: …` and turns exit 0 into 1.
- **How.** slot adds `--message-format=json-render-diagnostics` to the command on the server and
  reads cargo's `compiler-artifact` messages from its standard output. It takes those lines out
  again, so you see what cargo would have shown: its diagnostics on stderr, a test's output on
  stdout. If you pass `--message-format json…` yourself, your stream reaches you unchanged and
  slot reads the same messages from it. With `--message-format short` or `human` nothing comes
  back. One `rsync` copies every path.
- **Where to.** `CARGO_TARGET_DIR` of your environment, else `target/` beside the nearest
  `Cargo.lock` above the directory you called from. A `build.target-dir` in a cargo config file
  and `--target-dir` are not read.
- **Freshness.** A file that already matches in size and time is not sent again; a file cargo
  reports as fresh but that is missing here is sent.
- **Older copies.** cargo names a test binary `<name>-<hash>`, and a new version, feature set or
  profile gives it a new hash. After the copy, slot removes from the same local directory every
  file named `<name>-<16 hex digits>`, with or without an extension (`.d`, `.dwp`), whose hash
  is not one it just copied, for each `<name>` it just copied. With cargo 1.100 each binary lies
  in a build-unit directory of its own, `<profile>/build/<pkg>/<hash>/out/`: there slot looks in
  the same place of every unit directory of that package, and removes a unit directory it left
  empty. Other files and directories stay.
  The products line then ends with, for example, `; removed 2 superseded files, 38.4 MB`.
- **Off.** `SLOT_NO_PRODUCTS=1` in your environment copies nothing back and runs your command
  unchanged; slot prints `slot: artifacts not fetched: SLOT_NO_PRODUCTS is set` instead.

### What a go build wrote

A remote `go build -o <path>` or `go test -c -o <path>` that exits 0 leaves the file it built at
the same path in your checkout, with its mode and modification time, also when the path lies
under `target/` or another directory the sync leaves out:

```console
slot go build -o target/tools/mytool ./cmd/mytool
./target/tools/mytool --version
slot go test -c -o target/tools/pkg.test ./pkg
```

- **Which path.** The value of `-o`, written as `-o <path>` or `-o=<path>`; a relative path is
  read against the directory you called from (after `-C <dir>`). A path outside the checkout
  brings nothing back and prints nothing. An absolute path counts as inside the checkout only
  for a tree [mirrored at the same path](#mirror-at-the-same-path).
- **A directory.** When the path is a directory on the server before the job, or `-o` ends in
  `/`, slot lists it on the server before the job and after it and copies the files the job
  wrote: those that are new, or whose size or modification time changed. Any other file of that
  directory stays on the server. The top of the checkout is such a directory too
  (`go build -o . ./cmd/...` called there). Both listings are the server's, so no clock of this
  machine is compared with the server's. The times are compared to the second: a file written
  again with the same size within the second of its earlier time counts as not written.
- **Links.** A directory on the path that is a symlink in your checkout (`out -> /data/out`)
  stays a symlink: the file arrives where it points.
- **When.** After exit 0 only. The line is the same, for example
  `slot: fetched 1 artifact, 2.1 MB, in 0.2 s`. A listing or a copy that fails prints
  `slot: artifacts not fetched: <path>: …` and turns exit 0 into 1. A single file needs no
  listing before the job: when that listing fails, slot lists the path again after the job and
  copies the file when it is no directory.
- **Not touched.** `go run`, `go vet`, `go install`, a `go build` without `-o` and a `go test`
  without `-c` run as before: no listing, no copy. A `go test -c` without `-o` writes
  `<package>.test` into the working directory on the server, and it stays there: name the file
  with `-o` to get it back.
- **Off.** `SLOT_NO_PRODUCTS=1`, as for cargo.

## Crates are fetched once per Cargo.lock

Parallel cargo jobs on one server wait in turn on cargo's package-cache lock while one of them
downloads crates. Before a cargo job that builds (`build`, `check`, `clippy`, `test`, `bench`,
`doc`, `rustc`, `nextest`, `llvm-cov`), the server daemon compares the digest of the mirror's
`Cargo.lock` with the one it recorded for that mirror. When they differ it runs
`cargo fetch` once, under a lock per repository, records the digest, and prints
`slot: new Cargo.lock on this mirror: cargo fetch took 2.1 s`. The job then finds every crate in
the server's cargo home and downloads nothing.

The job's environment is not changed. Releases up to 0.39.1 set `CARGO_NET_OFFLINE=true` for
such a job. A compile cache keys every `CARGO_*` variable, so a cargo job shared no cache entry
with cargo inside a generic job (`slot sh -c 'cargo build'`), which gets no fetch and no
variable ([Cargo variables and the compile
cache](reference/environment.md#cargo-variables-and-the-compile-cache)). What the variable
guarded is now different: when a crate is missing after the fetch (the server's cargo home was
cleaned), the job downloads it and holds the package-cache lock for that long, where it failed
before; and a job whose `Cargo.lock` is out of date asks the registry's index. Set
`CARGO_NET_OFFLINE=true` yourself for a job that must not use the network: your value reaches
the job.

Like cargo on your machine, the fetch updates a `Cargo.lock` that is out of date, for example
after you add a path dependency. A job that passes `--locked` or `--frozen` itself gets
`cargo fetch --locked` instead, so it fails on the server as it would locally.

A fetch that fails (a `Cargo.toml` cargo cannot resolve, an unreachable registry, an out-of-date
`Cargo.lock` under `--locked`) or takes longer than 5 minutes is a job that did not start:
`slot: remote build on <host> did not start (cargo fetch failed …)`, exit 3, or this machine's
daemon with `SLOT_REMOTE_FALLBACK=local` ([When the server is
unreachable](#when-the-server-is-unreachable)). A mirror without a `Cargo.lock` gets no fetch,
and neither do commands that need the network themselves (`cargo update`, `add`, `install`,
`fetch`).

The digests live in `<ws-root>/.cargo-fetch/` on the server and go with their mirror when it is
evicted. Both features need this release of slot on the server and on the workstation.

## Git dependencies come from this machine

A `git+` source in a `Cargo.lock` may be reachable only from your machine: a private forge the
server holds no credential for, or no network to. The fetch above runs on the server, and only for
a cargo command slot sends itself; a wrapper's inner cargo call (`task check`, `make`) fetches on
the server too. So the server never fetches a git dependency: this machine does, and slot copies
what cargo needs.

Before the tree of every remote job is synced, the client reads each `Cargo.lock` of the checkout
that the sync sends, and takes the `git+` sources and their locked revisions. A lock file that
names no `git+` source counts too when a workspace member has a git dependency: you added one to a
`Cargo.toml` and no cargo has updated the lock file yet. `cargo metadata --locked --offline` in
that lock file's directory names the database entry (`<name>-<hash>`) cargo keeps for each
source, so an entry of another URL with the same name and revision is never taken. A revision
missing from this machine's cargo git database (`$CARGO_HOME/git/db`), or a lock file that is out
of date, gets `cargo fetch` there, outside the pool:

- It writes a lock file only in the job's own tree, and only for a job whose own command is a
  cargo command that passes neither `--locked` nor `--frozen`: `slot cargo build` and the shim's
  `cargo test`. There cargo updates a lock file that is out of date, and says so; the sync then
  sends the new lock file:

  ```text
  slot: git dependencies: cargo fetch updated /srv/work/app/Cargo.lock
  ```

  That is every such cargo command, also one that writes no lock file itself
  (`slot cargo fmt`), and every lock file of the tree that the sync sends and that has a git
  dependency, also one the command does not read (a nested workspace's).

  Everywhere else the fetch runs with `--locked` and writes no file of the checkout: in a root
  the job names ([Workspace roots](#workspace-roots)), which the job only reads; for a job whose
  command is no cargo command (`task`, `make`, `npx`), whose own `--locked` check has to see the
  lock file as it is; for a cargo command that passes `--locked` or `--frozen`; and for a
  [warm-up](#warm-the-node-after-a-merge), which nobody typed. A lock file that is out of date
  there ends the job
  ([A lock file that is out of date](#a-lock-file-that-is-out-of-date)).

- With git (`CARGO_NET_GIT_FETCH_WITH_CLI=true`) and only the checkout's own `credential.*` and
  `url.*` settings (`git config --local`), passed to git as configuration of its command
  (`GIT_CONFIG_COUNT`). git reads no configuration of your account or the system
  (`GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`), none of the caller's command
  configuration, and asks no program or terminal for a password (`GIT_ASKPASS=`,
  `GIT_TERMINAL_PROMPT=0`). So the fetch uses the checkout's credential helper and URL rewrites
  and never your account's: a rewrite of the forge to ssh in `~/.gitconfig` does not apply, a
  source the checkout has no helper for is fetched without a credential, and one that needs a
  credential the checkout does not give fails. Only this fetch gets this environment; the job's
  environment does not.

The client then asks the server which of those entries lack their revision, and copies only those
into the server account's `~/.cargo/git/db` over the same ssh and rsync:

```text
slot: git dependencies: 1 copied to buildbox in 0.4 s
```

cargo on the server then finds every locked revision in its database and does not fetch it: the
server needs no credential and no way to the forge. A job whose entries are all on the server
copies nothing and prints nothing. Only `objects/`, `refs/`, `packed-refs` and `HEAD` of an entry
cross: no `config` (it may hold a credential or an `http.extraHeader`), no hooks, no
`FETCH_HEAD`, no `objects/info/alternates` (it names a path of this machine). Your cargo home's
`credentials.toml` and your git credentials never cross. The deny lists are read again before
each entry is copied, and after the fetch updated a lock file; a source on them keeps the job here
([above](#trees-that-never-leave-this-machine)).

The server's answer names entries only, never a path. An answer that names an entry the client
did not ask for, or a line it does not know, keeps the job here. On the server the copy goes into
the account's own `~/.cargo/git/db`, whatever `CARGO_HOME` the ssh session sets.

A git dependency that cannot reach the server stops the job before anything is sent: a fetch that
fails, a revision that is still missing after it, a server that does not answer the probe (an
older slot) and a copy that fails. The reason names each source:

```text
slot: remote build on buildbox did not start (git dependency not here: git+https://git.example.org/team/dep.git#3f2a…: cargo fetch --locked in /srv/work/app failed: …); the job did not run (set SLOT_REMOTE_FALLBACK=local to run it on this machine's daemon instead)
```

The job gets no `CARGO_NET_OFFLINE`: it would change the compile cache's key (see the
[environment reference](reference/environment.md#cargo-variables-and-the-compile-cache)), and
cargo on the server still downloads registry crates it lacks. The server needs slot 0.39.0 or
later for `slot shell` to admit the probe (`slot __cargo-git`) and the copy.

### A lock file that is out of date

A lock file the fetch may not update (a root's, a wrapper's job, a `--locked` job) and that is
out of date against its manifest ends the job. The file stays as it is, no tree is sent, and the
job runs nowhere: not on the server, and not on this machine's daemon with
`SLOT_REMOTE_FALLBACK=local`. `slot` exits with 2 and one line that names the file, why it is not
updated, and the command that brings it up to date:

```text
slot: /srv/u/specs/tools/Cargo.lock is out of date against its manifest and is not updated for this job (the job only reads that checkout): `slot cargo fetch` in /srv/u/specs/tools, run by the owner of that checkout, brings it up to date; the job did not run
```

The reason in brackets is one of `the job only reads that checkout`,
`its command is no cargo command` and `its command passes --locked or --frozen`. Several such
files of one checkout are named in one line. The roots are read before the job's own tree: a
cargo job that ends for a root's lock file has not updated its own.

The step reads every lock file with a git dependency that the sync sends, in the job's tree and
in each root the job names, whether the job's command reads that file or not. One of them that
is out of date therefore stops every remote job of that tree whose fetch may not update it
(`task`, `make`, `npx`, `go test`, a cargo command with `--locked`), also a job that never
reads it: the lock file of a nested workspace, a root the job names for other files.

Whoever owns the checkout runs `slot cargo fetch` in the directory the line names and commits the
lock file; then the job starts. With `slot` in front that is a remote cargo job of its own tree
without `--locked`: the one case in which the fetch here updates the file, with the checkout's
own git settings (above). `cargo fetch` without `slot` in front runs directly, also where the
[PATH shim](agent-integration.md) is installed, with your account's git settings: it fails for a
source only the checkout's credential helper reaches. So does a `slot cargo fetch` that stays on
this machine (`--here`, a tree that never leaves), which is cargo's own fetch.

One job still runs: a job whose caller named no node and that this machine's daemon
[handed to a node](#hand-queued-jobs-to-a-node). Its start on the node prints the same line,
ending with the host the tree did not go to (the node's `SLOT_HOST`, the last word of its `ssh`
line; the daemon's own line names the node), and the daemon queues the job here again, where it
runs as it would without a node:

```text
slot: /srv/work/app/Cargo.lock is out of date against its manifest and is not updated for this job (its command is no cargo command): `slot cargo fetch` in /srv/work/app, run by the owner of that checkout, brings it up to date; the tree is not synced to build-2.example
slot: node build-2 did not run job 4812 (exit 3); queued here again
slot: job 4812 runs on this machine: sent back by a node
```

A [warm-up](#warm-the-node-after-a-merge) the daemon handed to a node does not come back. It
exists to warm the node's cache, and on this machine it would only add load: its job ends with
the line of the lock file, ending `; the job did not run`, and exit 2 on the node's name in its
record, and nothing is built on either machine.

Up to 0.65.1 the fetch updated every such file itself. A root, which is another checkout, was
left with uncommitted changes, and a `task` whose recipe checks the lock file
(`cargo metadata --locked`) passed on a commit whose lock file was out of date, because the
client had rewritten the file before the sync. No setting brings that back.

Only a lock file with a git dependency is read here: one that names a `git+` source, or one
whose workspace has a git dependency it does not name yet. Any other lock file reaches the server
as it is, and a `--locked` check there fails on it by itself.

slot takes a lock file for out of date when cargo says so under `--locked`: cargo 1.98 to 1.100
print `cannot update the lock file … because --locked was passed to prevent this`, older ones
`the lock file … needs to be updated but --locked was passed to prevent this`. A cargo that words
it another way still leaves the file as it is and its job still does not start, with cargo's own
lines as the reason and exit 3
(`git dependency not here: …: cargo fetch --locked in <dir> failed: …`).

### `cargo install --git`

`cargo install --git` has no lock file in the tree: cargo fetches the repository it names, and the
git sources of that repository's own `Cargo.lock`, where it runs. Sent to a server, that is a
fetch on the server, which fails for a private forge (`failed to authenticate when downloading
repository`). So the client fetches here, before the tree is synced:

```sh
slot cargo install --git https://github.com/org/tool.git --rev 3f2a9c1 --locked tool --root .run/tool
```

- The repository, at the revision `--rev` names, through a scratch workspace whose one dependency
  is the crate (`$XDG_STATE_HOME/slot/install-git/`): `cargo fetch` there fetches it into the
  database entry `cargo install` uses, with the checkout's own git settings, as above.
- With `--locked`, every `git+` source of the repository's own `Cargo.lock` (the lock file of the
  package's workspace in its checkout), with `cargo fetch --locked`. A lock file names the whole
  graph, so the source of a dependency of a dependency is in it.
- cargo here runs in the job's directory with `--manifest-path`: it reads the cargo configuration
  and toolchain the install reads, not the repository's.

The entries the server lacks are copied, as above. A source that cannot be fetched here stops
the job before anything is sent, named with its revision (`git dependency not here: …`); a source
on a deny list keeps the job here.

cargo resolves the revision of `cargo install --git` again on every run, and finds it in its
database without asking the forge only when it is a commit id (`--rev` with at least 7 hex
digits) of a github.com repository. For a tag, a branch, no revision, or a repository on another
host it asks the forge whatever its database holds, and fails on a server without a credential.
Such a job does not leave, and says why:

```text
slot: remote build on buildbox did not start (cargo install --git: https://github.com/org/tool.git --tag v1: cargo on the node asks the forge where --tag v1 points whatever its database holds; name a commit of a github.com repository with --rev); the job did not run (…)
```

So does `--git` with `--path`, `--registry`, `--index` or `--list`, more than one of `--rev`,
`--tag` and `--branch`, or no crate. Without `--locked` cargo on the server resolves the
package's dependencies again, and each git source it resolves passes the same rule.

Here, in this machine's pool or inside a job (the [PATH shim](agent-integration.md) sends a
`cargo install --git` inside a job through `slot`, which runs it in that job), cargo fetches
itself, with the same environment as the fetch above: git with the checkout's own credential
helper and URL rewrites, and none of your account's or the system's git configuration.

An install gets no target directory, on a server, in this machine's pool and inside a job: not
the tree's on the server, not a tree view's, and not the one `CARGO_TARGET_DIR` or
`CARGO_BUILD_TARGET_DIR` names. cargo then builds it in a temporary directory of that one run, as
it does without slot. In a directory that is kept, cargo takes a workspace member of the
repository that it compiled at one commit as fresh at every other commit: the member's build
unit has the same name at each, and cargo compares no file below `$CARGO_HOME/git` with what it
built. The install of a second commit then came out with the first commit's code, without an
error unless a dependency changed too. The compile cache still serves an install. A directory
the command names itself with `--target-dir` is used as cargo uses it.

That is cargo's behaviour, with or without slot, and slot only keeps from the install what the
server, a tree view, a sandbox or the environment would name. Three ways of naming a kept
directory still reach cargo, and each gives a later commit the first commit's code (cargo
1.100.1):

- `--target-dir <dir>` on the command,
- `--config build.target-dir=<dir>` on the command,
- `build.target-dir` in `$CARGO_HOME/config.toml`. `cargo install --git` does not read a
  `.cargo/config.toml` of the directory it runs in.

Three commits of one repository show it, in an empty directory and without slot. Each changes
only the library `fx-lib` that the installed `fx-cli` prints:

```sh
w=$PWD
mkdir -p repo/lib/src repo/cli/src && cd repo && git init -q
printf '[workspace]\nresolver = "2"\nmembers = ["lib", "cli"]\n' > Cargo.toml
printf '[package]\nname = "fx-lib"\nversion = "0.1.0"\nedition = "2021"\n' > lib/Cargo.toml
printf '[package]\nname = "fx-cli"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\nfx-lib = { path = "../lib" }\n' > cli/Cargo.toml
printf 'fn main() {\n    println!("{}", fx_lib::SAYS);\n}\n' > cli/src/main.rs
for r in a b c; do
  printf 'pub const SAYS: &str = "revision %s";\n' "$r" > lib/src/lib.rs
  git add . && git commit -qm "$r"
  rev=$(git rev-parse HEAD)
  CARGO_TARGET_DIR=$w/kept cargo install -q --git "file://$w/repo" --rev "$rev" fx-cli --root "$w/kept-$r"
  cargo install -q --git "file://$w/repo" --rev "$rev" fx-cli --root "$w/own-$r"
  echo "$r: kept directory: $("$w/kept-$r/bin/fx-cli"), cargo's own: $("$w/own-$r/bin/fx-cli")"
done
```

```text
a: kept directory: revision a, cargo's own: revision a
b: kept directory: revision a, cargo's own: revision b
c: kept directory: revision a, cargo's own: revision c
```

In the kept directory cargo compiles nothing for `b` and `c` and exits 0. When a later commit
also changes what a member depends on, that member is compiled again, against the library of the
first commit, and the install fails instead (`error[E0432]: unresolved import` of an item the
first commit lacks). Give `cargo install --git` no kept target directory, or one per commit.

## What the job wrote or deleted comes back

After a job on the server, the tree here holds what the job left in its tree there, so a
generator that writes and removes files gives the same tree as on this machine:

- **Listed twice.** The client lists the job's tree on the server after the sync and again after
  the job, with an rsync that `slot shell` admits as a fetch. The times are the server's own and
  are only compared with each other.
- **Written.** A file or directory that is new after the job, or whose size or time changed,
  comes back (`rsync -a --checksum --update`), also under a directory `.gitignore` names. A file
  here that is newer than the server's stays.
- **Deleted.** A regular file that was in the tree before the job and is missing after it is
  deleted here when this machine's file is still the one the server had: it has the size and
  modification time it had when the sync sent it, or the size and modification time (to the
  second) of the server's file before the job, as a file that came back from an earlier job has.
  A directory the job removed is removed here when it is empty after that.
- **Kept.** A file the job deleted that changed here since the sync, or that was never sent and
  is not the server's copy, is kept, and so is anything a symbolic link of this tree leads to;
  each is named on a line of its own: `slot: return sync: kept notes.txt: changed here since the
  sync`.
- **Never touched.** Nothing under `.git`, `target` or `node_modules` is listed, copied or
  deleted, nor anything in a directory that holds cargo's `CACHEDIR.TAG` (a target or build
  directory of any name), and no path that is a symbolic link here is written.
- **One line.** `slot: return sync from buildbox: 3 back, 1 deleted, 0 kept`: files that came
  back, files and directories deleted, files kept.

The return sync runs after every job that ran, whatever its exit code; a job that did not start
(exit 3) gets none. When a listing fails, for example on a server whose `slot shell` refuses it,
the client prints `slot: return sync skipped: could not list the tree on <host> before the job
(…)` and leaves the tree as it is; the job's exit code does not change.

`SLOT_RETURN_SYNC=0` turns it off. A wrapper script in front of `slot` that did a return sync of
its own and exports `SLOT_SHIM_PID` keeps it: then the client does none, so the two do not run
twice, unless `SLOT_RETURN_SYNC=1` is set. Such a wrapper's return sync never deleted a file;
remove it from the wrapper and set `SLOT_RETURN_SYNC=1`.

## Fetch build output back

Build output stays on the server. `--fetch PATH` copies a path back into the checkout after the
job exits 0:

```console
slot --fetch target/debug/mytool cargo build -p mytool
./target/debug/mytool --version
```

`PATH` is relative to the repository root. A path under `target/` is read from the job's target
directory on the server (the server sets `CARGO_TARGET_DIR` per workspace); any other path from
the server's copy of the repository, for output a build writes into the source tree. In
same-path mode a path in the job's own target directory, such as `sub/target/release/tool` after
`cargo build --manifest-path sub/Cargo.toml`, is read where the job built there; in a
[tree view](#one-path-for-every-tree-of-a-repository) that is `.slot-view` of that directory. Repeat
`--fetch` for more paths. A fetched file under `target/` removes the older copies it supersedes,
as [binaries that come back](#binaries-and-test-binaries-come-back) do. A fetched directory takes the server's content over what is already
here, an entry that changed from a directory to a file or a link (or back) included; local entries
the server lacks stay. A failed copy prints `slot: fetch …` and makes the exit code 1. With no
`SLOT_HOST`, or for a command `.slot.toml` keeps local, the output is already here and `--fetch`
does nothing. Fetching from `target/` needs slot 0.8.0 or later on the server, which reports the
target directory when the job starts.

## Mirror at the same path

Tests and scripts that name an absolute path into the checkout (`/srv/u/src/app/scripts/check`)
fail in `<ws-root>/<id>`, and the compile cache sees another working directory. When the server's
account has the same home directory as the workstation's, the tree can be mirrored at its own
absolute path instead:

```console
export SLOT_REMOTE_SAME_PATH=1
```

The sync then goes to the checkout's absolute path on the server and the job runs in the same
directory as here. The server admits such a tree only below a directory it names, given to both
`slot serve` and `slot shell` (repeat the option, or list them in `SLOT_SAME_PATH_ROOTS`
separated by `:`):

```text
slot serve --same-path-root /srv/u
command="/usr/local/bin/slot shell --same-path-root /srv/u",restrict ssh-ed25519 AAAA… workstation
```

A node of the host configuration file runs every job this way: the daemon sets the variable
for a job it hands to the node, and `slot nodes route` exports it with the node's route
([Placement over several nodes](#placement-over-several-nodes)). Such a node needs the roots.

The client's `slot: synced to …` line ends with the mode of every remote job: `same path`, or
`mirror <dir>` with the directory under the server's workspace root. A client whose
environment has no `SLOT_REMOTE_SAME_PATH=1` (a caller that set `SLOT_HOST` by hand), and one
whose tree lies outside `SLOT_REMOTE_SAME_PATH_ROOT`, sends a mirror job without an error: the
job runs in `<ws-root>/<id>` and gets `CARGO_TARGET_DIR=<cache>/target/<id>`, so its build is
not in the tree's own `target`. That line is where it shows.

A tree outside those roots is refused: `slot shell` refuses the sync, so the job runs on this
machine's daemon, and a daemon without the root ends the job with exit 2 and `not below a
--same-path-root`. `<ws-root>/<id>` becomes a link to the tree, so the next worktree of the same
repository is still seeded from it (`--copy-dest=<ws-root>/<id>`). Eviction deletes the link,
never the tree. Needs this release of slot on both machines.

The job then runs as on a CI runner, with everything at the workstation's paths:

- The tree, with uncommitted and untracked files that git does not ignore.
- The git directory, synced at its own path, so `git` works in the job. For a linked worktree
  that is the repository's common git directory, which holds the worktree's own; it is shared by
  every worktree, so after the first sync only changes move. `*.lock` files stay behind. Its
  `config` goes on its own, without credential configuration: no `credential` section, no
  `http.extraHeader`, no section or key whose URL carries a user or token
  (`https://user:token@…`). The node gets no credential helper of this machine. When its sync
  fails, or another sync of it runs longer than `SLOT_SYNC_LIMIT`, the job does not start on the
  node ([Git state of the job](#git-state-of-the-job)).
- The target directory: `CARGO_TARGET_DIR` when it is set here, else the one `cargo metadata`
  names for the command's manifest (`--manifest-path driver/Cargo.toml` builds into
  `driver/target`). A nested workspace can set `build.target-dir = "../../target/example"`
  in `tools/example/.cargo/config.toml`. If Cargo metadata retains the parent components,
  slot resolves them within the client's worktree. Every directory traversed before a
  parent step must exist. The path cannot cross a symlink, leave the tree even temporarily,
  or finish at its root. The output directory itself may be new. An explicit
  `CARGO_TARGET_DIR` with parent components still fails the server's path check.
  The paths cargo prints, and `CARGO_BIN_EXE_*` in tests, are valid on both
  machines, and a build's products come back to the same paths. It must lie below a
  `--same-path-root` too. When it is the directory cargo resolves by itself (`target` beside
  the workspace's root manifest), the job gets no `CARGO_TARGET_DIR`: the variable is part of a
  compile cache's key and would differ in every tree, so a crate built in one worktree would be
  compiled again in the next ([Cargo variables and the compile
  cache](reference/environment.md#cargo-variables-and-the-compile-cache)). When you set
  `CARGO_TARGET_DIR`, or `CARGO_BUILD_TARGET_DIR` or a `build.target-dir` of a cargo
  configuration on this machine names another directory, the job gets `CARGO_TARGET_DIR` with
  that directory's absolute path. So does a job for which `cargo metadata` fails here: slot
  then takes `target` beside the nearest `Cargo.lock`, which a cargo configuration might have
  moved, and names it to cargo rather than leave it to cargo. The job's record names the
  directory either way. Where the job gets no `CARGO_TARGET_DIR` it gets no
  `CARGO_BUILD_TARGET_DIR` either, also not one of the server daemon's own environment. A
  server whose own cargo configuration sets `build.target-dir` would build elsewhere than the
  record says: keep it off the server.
- A working directory the sync leaves out is synced on its own, without its `target` and its
  cargo build directories: one inside a cargo build directory or a toolchain output directory,
  such as `target/scratch/cli`, in both modes, and a git-ignored one in the default mode only
  (with `SLOT_SYNC_IGNORED=1` the tree's sync sends it already). While another remote job of the
  same tree runs, that sync deletes only the paths gone here, as the tree's sync does.
- A directory outside any git checkout (a scratch copy) is the tree itself, unless it is the
  same-path root or above it, lies directly under the same-path root, or holds a repository
  within two levels (`a/.git`, `a/b/.git`). Such a job does not run: `slot: remote build on
  <host> did not start (<dir> is not one repository's work tree (…); nothing is synced)`, exit 3.
  A folder that cannot be read is refused too. Start the job in the repository.

With `--sandbox`, the tree and the target directory are bound writable at their own paths; the
git directory is read-only. Files the command names outside the tree are not synced: a job that
reads them fails on the server, unless their tree is a root of the job (below).

### Workspace roots

A job's workspace is one root or several. With one, it is the repository of the working
directory, as above. A gate that reads a checkout beside its own (`../../specs`), or a build that
runs `cargo build --manifest-path ../driver/Cargo.toml` or reads another worktree, needs that tree
on the server too: name it as a root of the job, on the command line or in `.slot.toml`.

```console
$ slot --root ../connectors cargo test -p consumer
$ slot --root ../../specs --root ../driver task check
```

`--root` repeats; a relative path is relative to the working directory. A `--root` that does not
exist or is no directory ends the call with exit 2 before anything runs
(``slot: --root ../nope: root /srv/u/nope does not exist``). For roots every job of a repository
has, list them in `.slot.toml` at the repository root:

```toml
roots = ["../../specs", "../driver"]
```

`trees` is the older name of `roots` and is still read. Each entry is a path relative to the
repository's root (the worktree's root in a linked worktree), or an absolute path. In a linked
worktree elsewhere on disk `../../specs` may lead nowhere; a gate that finds its sibling through a
variable names the root through the same one:

```toml
roots = ["${SPECS_DIR:-../../specs}"]
```

An entry may use `${NAME}` and `${NAME:-default}` (the default when `NAME` is unset or empty, as
in POSIX sh), and a leading `~/` for the home directory; a relative result is relative to the
repository's root. Nothing else is expanded: `$NAME` without braces, a `~` elsewhere and the text
of a default are taken as they are, and `${NAME-default}` or `${NAME:=default}` is an error. The
variables are those the job takes to the server: the ones its [toolchain](toolchains.md) sends
and the names in `SLOT_ENV` ([environment](reference/environment.md)). So the root synced is the
one the job reads there; run `SLOT_ENV=SPECS_DIR slot task check`, or the entry and the job on
the server both get the default. An unset `${NAME}` without a default is a missing root (below)
that names the variable.

A root brings the roots its own `.slot.toml` names, and those bring theirs. A job started in
`app` with `--root ../adapters`, whose `.slot.toml` names `../systems`, has `../systems` as a root
too, and `app` needs no `.slot.toml` for it. That file is the one in the root's directory; its
entries are relative to that directory (with links resolved) and are expanded as above. Each root
is synced once, where it was first named, and each `.slot.toml` is read once, so roots that name
each other, or name the job's tree, end there. The job stays the job of the directory it was
started in: its repository, checkout and project are those of the working directory, whichever
roots come with it.

Every root is synced alike: in same-path mode the client syncs each to its own path on the server
before the job, by the same sync as the repository of the working directory. Files git does not
ignore, without `target/` and cargo's build directories, compared by content, within the same
stall and time bounds, its git directory beside it so that `git` reads work there, and the git
dependencies of its lock files. The client writes no file of a root that is not the job's own
tree: the fetch of those dependencies runs with `--locked` there, and a lock file of a root that
is out of date ends the job ([A lock file that is out of
date](#a-lock-file-that-is-out-of-date)). A root another job runs in keeps what that job wrote on the
server, as the job's own tree does, and with the return sync on, what the job changes in any root
comes back. Each root prints its own `slot: synced to …` line, ending in `same path (root <path>)`
for every root after the first. A root that lies in another root is synced once, with that one, under its
rules: not by its own sync, its git directory or the git dependencies of its lock files. The
client says so when it syncs the job: `slot: root <path> is not synced on its own: it lies in
root <path>, …`. A root inside the job's tree that git ignores reaches the node only with
`SLOT_SYNC_IGNORED=1`. The job's
record names the roots after the first (`extra_trees`) and `slot status` shows them under the job
as `roots: …`. A job this machine's daemon hands to a node takes the `--root` paths with it.

- A root named through a symbolic link (`roots = ["../core"]` with `<dir>/core ->
  <elsewhere>/core`) is synced once, to the path the link resolves to, where its checks apply.
  The server then gets the links on the path the job names it by, each with the same target text
  (`slot: link <dir>/core -> <elsewhere>/core made on <host>`), so `../core` resolves there as
  here. A root's links are made only when every link on its path lies below the same-path root
  in a directory below it, every target resolves below that root, no link's path is on the
  never-sync list, and the path still ends at the directory that was checked and synced.
  Otherwise none of that root's links are made and one line says why (`slot: links of root
  <path> not made on <host>: …`); the root is still synced. Each link is sent after a list-only
  run of the same rsync, so an rsync that would send what the link points to (a wrapper adding
  `--copy-links`) is refused first. On the server a link, a file or an empty directory at the
  link's path is replaced; a directory with files ends the job's start (exit 3) with a line naming
  the link. The server never syncs into a path through a link below its same-path root (exit 126,
  naming the link): remove a stale link with `slot nodes forget <node> <path>`.
- The server gets each root as it is on this machine, uncommitted files included. It reaches
  none of the root's remotes: a `git fetch` in the job fails there for want of credentials. Fetch
  here before the job, or keep such a gate here with `--here`.
- Every root passes the same checks: it lies under the same-path root, is one repository's work
  tree or a plain folder, and neither it, its git directory nor a git dependency of its lock files
  is on the [never-sync list](#trees-that-never-leave-this-machine). It is also refused when one of
  its own remotes matches an `origin:` pattern of the list or of `remote-deny-origins`. A refused
  root keeps the job on this machine's daemon with the rule and the root as its reason
  (`never sync: /srv/u/specs (root /srv/u/specs)`); nothing is synced.
- A root `.slot.toml` names that does not exist, or is no directory, ends a remote job:
  ``slot: remote build on <host> did not start (root /srv/u/specs does not exist
  (.slot.toml `roots`)); the job did not run``, exit 3. An entry with a variable is named beside
  its path (``root /srv/u/specs (`${SPECS_DIR:-../../specs}`) does not exist``). A root that
  another root's `.slot.toml` names is named with that file (``root /srv/u/systems does not
  exist (/srv/u/adapters/.slot.toml `roots`)``), and a root's `.slot.toml` that does not parse
  ends the job the same way: the roots it would bring are not skipped. A local job runs, and
  carries that line as its reason, so no node takes it.
- Without `SLOT_REMOTE_SAME_PATH=1` a tree is mirrored under `<ws-root>/<id>`, where a relative
  path to another root leads nowhere: a job with more than one root does not start there (exit 3)
  and says so.
- Never copy or link one repository into another to get it synced: a copy is scanned and sent
  again with every job, races the jobs that run in it, and comes back with the return sync. Name
  it as a root.

### Replace a root for one job

A gate that reads a sibling checkout (`roots = ["../cir"]`) checks it as that checkout is. To
run the gate against a branch of the sibling before it merges, give the root the files of a
worktree of that branch, for this job only:

```console
$ slot --root-from ../cir=../worktrees/cir/topic task check
slot: synced to buildbox in 0.6 s, …, same path (root /srv/u/cir, files of /srv/u/worktrees/cir/topic)
```

`--root-from PATH=DIR` repeats, one per root; both paths are relative to the working directory.
PATH is the root: the node holds it at PATH and the job reads it there. DIR is what is synced
there, by the root's sync with DIR's files, filters and `.gitignore`. PATH becomes a root of the
job if neither `.slot.toml` nor `--root` names it. No `.slot.toml` changes.

- DIR's `.slot.toml` names the roots the replaced root brings, relative to PATH.
- DIR passes the checks of what a root sends (its work tree, its git directories, the git
  dependencies of its lock files, its remotes against the deny and allow lists), and PATH those
  of where a root lies (below the same-path root, not on the never-sync list).
- DIR's git directories are not synced, and no `.git` is sent. The node keeps what it holds at
  `PATH/.git`, the git directory of the checkout at PATH, which other worktrees of that
  repository share there: git in the job at PATH describes that checkout, not DIR. The job
  gets DIR's commit, dirty marker and branch in the root's
  [`SLOT_GIT_ROOT_<n>_*`](#git-state-of-the-job) variables.
- What the job writes or deletes at PATH comes back to DIR with the return sync.
- The job's record names the replaced root and DIR in `root_from` beside `extra_trees`, and
  `slot status` shows `roots: /srv/u/cir (from /srv/u/worktrees/cir/topic)`.

Fails before anything is sent, exit 2:

- a PATH or DIR that does not exist or is no directory
  (``slot: --root-from ../cir=../nope: directory /srv/u/nope does not exist``), an entry
  without `=`, DIR the same as PATH, a PATH named twice, a PATH that is the job's own tree,
  lies in it or holds it;
- a job that would run on this machine: no build node (`SLOT_HOST`), `--here`, `--local`, a
  command `.slot.toml` lists as local, a device the job needs, a gate's sandbox, a tree or root
  refused by a deny list. The replacement exists only on a node, so the job does not run.

A remote start that fails ends with exit 3 and the job does not run, also with
`SLOT_REMOTE_FALLBACK=local`. So does a PATH that lies in another root of the job: that root's
sync would bring its own copy there.

While the job runs, PATH on that node holds DIR's files. A remote job of this machine that would
sync other files to PATH on the same node in that time, the checkout at PATH itself or another
replacement, waits in the queue before its sync, as a job waits for a slot, until that job
ended. The same holds the other way round: a `--root-from` job waits while a plain job holds
PATH with its own files. Its client says so on stderr, again each time the reason changes:

```console
$ slot echo ran
slot: queued: root /srv/u/cir on buildbox holds the files of /srv/u/worktrees/cir/topic for the job of pid 4242 on this machine; this job lands the files of /srv/u/cir there after it
```

In `slot status` and the live view the job is `queued`, with the phase
`queued for a root on buildbox` and the reason after `waiting:`; the time it waited counts in
its `waits` under `root`. Jobs that land the same files at PATH do not wait for each other.

No job is passed over. A waiting job holds its place in the queue: a later job that would land
other files at one of its paths queues behind it (`root /srv/u/cir on buildbox goes first to the
job of pid 4243 on this machine, queued to land the files of /srv/u/worktrees/cir/topic there`),
also when PATH holds that later job's files now. So a stream of plain jobs does not keep a
`--root-from` job waiting, nor the reverse.

Every remote job names the trees it lands, from before its first sync to its end, in
`$XDG_RUNTIME_DIR/slot-landing/<pid>`, and a waiting one its place in `wait-<pid>` there. The
queue covers the jobs of one machine; a job of another machine that syncs PATH to the same node
is not held back.

## Tests that need local services

Tests that talk to docker, a database, a local cluster or a port on localhost fail on the server.
List them in `.slot.toml` at the repository root:

```toml
local = ["cargo test -p integration", "go test ./e2e/..."]
```

A command whose first words are one of the entries runs on this machine's daemon, through the
local pool, and slot prints `slot: .slot.toml lists `cargo test -p integration` as local: running
on this machine`. For a one-off, `slot --local <command>` runs the command here without the
daemon. With a node the caller named (`SLOT_NODE` of its own) a listed command is refused, not
run here ([A job whose caller named its node](#a-job-whose-caller-named-its-node)).

## Jobs that need a device

A test that runs on a GPU (a Vulkan test binary, say) fails on a node without one. Name the
device the job needs:

```sh
slot --needs gpu cargo test -p render
```

or, for every run of such a command, in `.slot.toml`:

```toml
[needs]
gpu = ["cargo test -p render", "./target/debug/vk-check"]
```

A host has the devices `slot serve --devices` names (`gpu`, `gpu=2`, `gpu,fpga=1`, `none`;
`SLOT_DEVICES` sets the default); without the option the daemon counts one `gpu` per render node
in `/dev/dri` (`renderD*`) when it starts. A node advertises its devices in its row of
`GET /api/nodes` (`devices`), and the endpoint reads them from the node's answer.

- The job goes to this machine's daemon whatever `SLOT_HOST` says (the node-mode wrapper passes
  it on too), without the `SLOT_SPILLED` a wrapper sets beside `SLOT_HOST`, and the daemon
  places it: here when this host has the device, else on a node of
  the [host configuration file](#hand-queued-jobs-to-a-node) that advertises it, one with
  `spill = false` included. It is never handed to a node without the device, however much room
  that node has.
- While it runs it holds one unit of each device it needs. With `gpu` (one unit) a second job
  that needs the GPU waits, outside the queue for slots, until the first ended; jobs that need
  no device start meanwhile. `gpu=2` lets two share it. The node's daemon does the same for the
  jobs it is handed.
- Jobs that wait for a device get it in the order of the queue: by level, then the oldest
  first, as for slots. A unit that comes free goes to the job served first, whichever job
  looks first.
- `slot status` prints the reason under the job: `local: needs gpu` when no node that takes
  jobs advertises the device, `waiting: device gpu: in use by job 12` while it waits for a
  unit, and `waiting: device gpu: goes to job 13 first` while the free unit goes to a job served
  before it (`device gpu: not on this host; waiting for a build node with it` while it waits
  for a node). The job's `waits` counts that time as `device`.
- A job that needs a device neither this host nor a node has (nor a node that has not answered
  yet) is refused before it queues, with exit 2: `slot: the job needs gpu: this host has no gpu
  (slot serve --devices: none) and no build node that takes jobs has it; not queued`.
- With a node the caller named (`SLOT_NODE` of its own) the job is refused, exit 2: the daemon
  places it by the device, which may be on another host than the one the caller named
  ([A job whose caller named its node](#a-job-whose-caller-named-its-node)).

Use `--needs` for a device, and `--here` only for a step that needs this host's credentials.

## Show the server in the web view

The workstation's daemon shows a build server as a node of its web view when the host
configuration file names it, `~/.config/slot/cluster.toml` (`$XDG_CONFIG_HOME/slot/cluster.toml`;
`slot serve --cluster-file` or `SLOT_CLUSTER_FILE` names another, `off` none):

```toml
[remote.build-1]
ssh = "ssh -o BatchMode=yes build-1.example"
slot_path = "/usr/local/bin/slot"
deadline = "2030-01-01T18:00:00Z"
price_per_hour_cents = 250
location = "region-a"
machine_type = "64-vcpu"
```

Only `ssh` is required. The daemon reads the file at start. Every 5 s it runs `<ssh> <slot_path>
state` for each node: the server's `slot shell` answers with its daemon's own row of
`/api/nodes` and its queued, running and last 30 finished jobs. `GET /api/nodes` then lists the
node (kind `Remote`, its CPUs, slots, memory, disk and load as the server reports them, the
deadline and price from the file; the machine's boot, its scheduled poweroff, its whole-host CPU and
load, and the jobs it ended in the last 60 minutes and per hour of the last 25, by result, as the
server reports them), and `GET /api/state` and the job events carry its jobs with
`node` set to the node's name, the id the node gave the job, and `from_node: true`: a
node's job is named by its node and its id together, since the id may repeat a local one
(`slot status` prints `#7089 on build-1d`). The output of a node's job is
`GET /api/jobs/<id>/output?node=<name>`: the daemon reads it from the node with `<ssh> <slot_path>
output <id> <from>` every 2 s until the job ended. The file is read again when it changes, at the
next poll, without a restart: a node's new terms (ssh line, deadline, price, `spill`) are taken
in, a node new in the file joins, and a node taken out of it is dropped with its jobs. A node is
`Joining` until its first answer; a poll that fails or takes longer than 4 s is missed, and after
three misses in a row the node is `Gone` (reason `Lost`) with its last row; the next answer makes
it `Ready` again. A node whose answer says its daemon drains (stopped or restarted, its running
jobs still ending) is `Draining` and is handed no job; an answer of its new daemon makes it
`Ready` again. The daemon log names the time each first miss took, and at `Gone` also the
time the last answer took against the 4 s timeout: `slot: node build-1: Gone after 3 missed
polls, the last after 4.0 s (no answer within 4 s); the last answer took 3.6 s, the poll timeout
is 4 s`. A last answer close to 4 s points at a slow link rather than a node that is down. A key
of the file that the shape does not declare is refused, and the daemon then polls no node.

`slot status` names the slot version each daemon runs, under the pool's lines: its own build, as
the daemon answers it, not the `slot` installed on the node's disk. An upgrade installs the new
binary first, and the daemon runs the old release until it restarts:

```text
daemon: slot 0.63.0
node build-1: daemon slot 0.56.1, Ready, 5 running, 0 queued
```

A node before its first answer is `node build-1: Joining, no answer yet`; a node that is `Gone`
shows the version of its last answer. The node's row in `GET /api/nodes` carries the same
version (`slot_version`), never the version of the `slot` that answered the poll. On a node,
`provision.sh apply` says when its daemon still runs another slot than the one installed, and
`apply --wait` waits for the restart: the paragraph "Which slot the daemon runs" in the section
[What check compares](https://github.com/entaxis/slot/blob/main/contrib/node/README.md#what-check-compares)
of the README of `contrib/node/`.

## One registry of build nodes

The host configuration file is the one list of a host's build nodes: the daemon, `slot
status`, the web view and `slot usage` read their nodes from it. A node a job can run on is a
`[remote.<name>]` entry; a node that is not one is polled by nobody, and its jobs appear
nowhere. Two keys route a repository's jobs:

```toml
default_node = "build-1"

[remote.build-1]
ssh = "ssh -o BatchMode=yes build-1.example"
repositories = ["repo-a"]

[remote.build-2]
ssh = "ssh -o BatchMode=yes build-2.example"
spill = false
repositories = ["repo-b", "repo-c"]
```

- `repositories`: the repositories whose jobs go to the node, by the name `slot status`
  prints (the directory of the checkout's common git directory, without `.git`; a linked
  worktree has its main repository's name). A repository may be listed under several nodes.
- `default_node`: the node of every repository no entry lists.

### Placement over several nodes

The nodes a repository is *routed* to are the entries that list it, else `default_node`. The
default node and every node without `spill = false` also take a repository's jobs when none of
its routed nodes has room. A node has room while it is `Ready`, before its deadline, has free
slots by its last answer and no queue: a node held at its CPU mark or for disk queues its jobs,
so it has none. A node with a hold file beside the cluster file (`node-hold`, or
`node-hold.<name>`) takes no job.

- A job's *tree* (its repository and working tree) builds into a target directory of its own
  on each node, so the node that ran the tree's newest job holds its warm build: a library
  that builds in under a second there takes minutes on a node whose target is stale or empty.
  The daemon reads that node from the nodes' job records, and a new job goes there while it
  has room. When it has none, the job still waits there unless its expected wait there is
  longer than what a cold build costs over a warm one. The expected wait is the jobs queued
  ahead of it, and the job itself, each a median run of that node spread over its slots; a
  job that already waited counts as waiting at least that long again. The cost of a cold build
  is the median run of the tree's cold jobs less the median of its warm ones (a job is cold
  when its node said its target directory held no build, or when the tree's job before it ran
  on another node), the repository's when the tree has no cold job, and 300 s without any.
- Else a new job goes to the routed node with room that has the most free share (free slots
  over slots); with none, to the overflow node with room that has the most. With no room
  anywhere it waits on the routed node with the shortest queue for its size, or on its tree's
  node. The daemon counts each job it places against that node's room until the node's answer
  shows it, so a burst of jobs is spread rather than sent to one node.
- A job queued on a node without room moves to a node with room, before it starts: its client
  asks the daemon every second, and on an answer takes the job back from its node, syncs the
  tree to the other node and queues it there. The node gives the job back only while it waits;
  once it claimed its start, the job runs where it is. A job never moves back to a node it
  waited on, so two nodes do not hand it back and forth. The move happens within one poll of
  the nodes (5 s) of the other node's room showing. A job that waits on its tree's node moves
  only past the threshold above; one that waits elsewhere goes to its tree's node first when
  that one has room.
- A job pinned to a node stays there. A caller pins a node with `SLOT_HOST` (no route at all)
  or with a `SLOT_NODE` of its own: `slot nodes route` then prints that node without the
  placement mark. A job whose caller named its node with `SLOT_NODE` also never runs on this
  machine instead ([A job whose caller named its node](#a-job-whose-caller-named-its-node)).
  A pinned job does not spill, even when its node is full and its repository
  may go elsewhere: the caller named the node, for a reason the daemon cannot see (a warm cache,
  a file only that node has, a test of the node itself). `slot status` says so on the job:
  `waiting: pinned to build-2 while build-1 has room: its caller named the node (SLOT_HOST or
  SLOT_NODE), or its client predates moving`. A job that waits on a node while another has
  room says why in the same place: its client moves it at its next look, it stays where its
  tree's newest build is (`waiting: stays on build-1: holds the newest build of its tree:
  expected wait 40 s here, not more than the 210 s a cold build on build-2 costs over a warm
  one`), or no client on this host moves it (a nested job runs where its parent runs). A job
  the route placed says why it went to its node on a line of its own (`placed on build-2:
  …`), and after a move why it left its tree's node.

`slot nodes` reads and writes the file (`--cluster-file`, else `SLOT_CLUSTER_FILE`, else
`$XDG_CONFIG_HOME/slot/cluster.toml`, the file the daemon reads):

- `slot nodes list` prints each node: name, state as the daemon sees it (`-` when the daemon
  does not answer), spill, whether it is the default, and its repositories.
- `slot nodes route [<dir>]` prints the node a job in `<dir>` (default: the working directory)
  goes to, as shell assignments. It asks the daemon where the job goes (above); without an
  answer it takes the first entry that lists the repository, else `default_node`.

  ```sh
  $ slot nodes route ~/src/repo-b
  SLOT_NODE=build-2
  SLOT_HOST=build-2.example
  SLOT_SSH='ssh -o BatchMode=yes'
  SLOT_REMOTE=slot
  SLOT_REMOTE_SAME_PATH=1
  SLOT_SYNC_IGNORED=1
  SLOT_NODE_END=
  SLOT_PLACED=build-2
  SLOT_PLACED_WHY='holds the newest build of its tree'
  SLOT_NODE_VERSION=0.63.0
  export SLOT_NODE SLOT_HOST SLOT_SSH SLOT_REMOTE SLOT_REMOTE_SAME_PATH SLOT_SYNC_IGNORED SLOT_NODE_END SLOT_PLACED SLOT_PLACED_WHY
  ```

  `SLOT_NODE` is the entry's name, `SLOT_HOST` the last word of its `ssh` line, `SLOT_SSH` the
  words before it, `SLOT_REMOTE` its `slot_path` (`slot` when absent) and `SLOT_NODE_END` its
  `deadline` in Unix seconds, empty without a deadline, so a value from an earlier `eval` does
  not stay set. `SLOT_REMOTE_SAME_PATH` is `1` for every node: a job that takes the route runs
  on the node at the path its tree has here and builds into the tree's own target directory
  ([Mirror at the same path](#mirror-at-the-same-path)), as a job the daemon hands to the node
  does ([Hand queued jobs to a node](#hand-queued-jobs-to-a-node)). Up to 0.65.2 the route did
  not name the mode: a job of a shell that had evaluated it was mirrored under the node's
  `<ws-root>/<id>` and built into the node's cache (`CARGO_TARGET_DIR=<cache>/target/<id>`),
  and its `pwd` printed the tree's own path all the same, since the node writes the client's
  path for the mirror's in a job's output.

  `SLOT_SYNC_IGNORED=1` is printed and exported when `spill_sync_ignored` of the file is on
  (the default) and the caller's environment has no `SLOT_SYNC_IGNORED`: the job's sync then
  sends what git ignores too. With the key off, or with a value of the caller's own (`0`
  keeps ignored files here), the route does not name the variable and the caller's value
  stays. From `SLOT_HOST` to `SLOT_SYNC_IGNORED` the route exports what the daemon sets for a
  job it hands to the node, from one list: a job of a shell that evaluated the route runs
  where a handed job runs and sends what a handed job sends. A value an earlier `eval`
  exported counts as the caller's own from then on: it stays when the key is turned off
  later, until the shell unsets it.

  `SLOT_PLACED` is the node's name when the route placed the job, so its client
  may move it; it is empty when the caller's own `SLOT_NODE` pinned the node. `SLOT_PLACED_WHY`
  is the daemon's reason for the node, shown on the job's row; empty when the file's route or
  the caller chose it. `SLOT_NODE_VERSION` is the slot version the node's daemon runs, its own
  build as its last answer to this machine's daemon named it (`GET /api/nodes` at `--http` or
  `SLOT_HTTP`, 2 s at most), not the `slot` installed on the node; it is empty when the daemon
  does not answer or the node has not answered yet, and it is not exported. With no entry
  for the repository and no `default_node`, or a `default_node` without an entry, it prints
  one line naming the file and exits 3. A wrapper in front of `slot` sources it and names no
  node of its own: `eval "$(slot nodes route)" && exec slot "$@"`.

  The route does not name the variables a job takes to the node: a caller names them in
  `SLOT_ENV`, as for any remote job. `contrib/slot-wrapper` adds its own for the jobs it sends,
  and holds a job while its node is held or its toolchains differ. It passes a call on as it is
  when its caller exported `SLOT_HOST`, so the jobs of a shell that evaluated the route get
  none of that.
- `slot nodes add <name> --ssh <cmd> [--slot-path <path>] [--deadline <rfc3339>]
  [--price-per-hour-cents <n>] [--spill true|false] [--repository <name>]… [--default]` writes
  the entry at the end of the file. A repository listed under another node moves to the new
  one (a node left without repositories loses the key); to route a repository to several nodes,
  list it under each entry in the file. `--default` makes it `default_node`.
- `slot nodes remove <name>` takes the entry out; its repositories then go to `default_node`,
  and removing the default node clears `default_node`.

`add` and `remove` keep the rest of the file as it was, comments and order included, and refuse
a file that does not parse. The daemon takes the change in at its next poll, within 5 s.

When a poll shows a node's job ended for the first time, the daemon appends it to
`node-jobs.jsonl` in its state directory, beside `jobs.jsonl`, once (also across a restart),
with `node` set to the node's name and the id the node gave it. `slot usage` and
`GET /api/usage` read both files; `slot usage --by node` and the **node** grouping of the web
view's usage table show each node's share, `local` for this host's own jobs.

### A job whose caller named its node

A caller names the node of a job with a `SLOT_NODE` of its own (`SLOT_NODE=build-2 slot task
gate`, through a wrapper that reads the route). Such a job runs on that node or nowhere: slot
moves it to no other node, and it never runs it on this machine instead.

A job that does not go to a node ends before it starts, with exit 2 and one line. The line
names the node, the reason as slot has it, and the two ways on:

```text
slot: SLOT_NODE names build-2, and this job does not go to a node: never sync: no allowed remote (/srv/work/notes); the job did not run. It goes to build-2 once that no longer holds; without SLOT_NODE slot routes it itself
```

Nothing ran, and no daemon was asked. The reasons are the ones that keep a job of any caller
on this machine:

- `never sync: <prefix>` and `never sync: home directory`: the tree is on the never-sync list
  ([Trees that never leave this machine](#trees-that-never-leave-this-machine)).
- `never sync: no allowed remote (<tree>)` and `never sync: origin <url> (<tree>)`: the allow
  list does not let the tree leave ([Only trees with an allowed
  remote](#only-trees-with-an-allowed-remote)).
- `git dependency denied: <source>`: a deny list names a git dependency of a lock file, or the
  repository of a `cargo install --git`.
- `never sync: <path> (root <path>)`: a list refuses a root of the job
  ([Workspace roots](#workspace-roots)).
- ``root <path> does not exist (.slot.toml `roots`)``: a root `.slot.toml` names is not there,
  in a call without `SLOT_HOST`. With `SLOT_HOST` such a job ends as a remote start that failed.
- ``local requested (.slot.toml lists `<entry>` as local)``: the checkout lists the command as
  local ([Tests that need local services](#tests-that-need-local-services)).
- `needs gpu: this machine's daemon places a job that needs a device, where the device is`:
  with `--needs` the daemon picks the host by the device, not the caller
  ([Jobs that need a device](#jobs-that-need-a-device)).
- The text of `SLOT_LOCAL_REASON`: a wrapper kept the job from its route, for a rule of its own
  (`cache rule`).
- ``SLOT_HOST is not set, so no route to a node was read (`eval "$(slot nodes route)"` reads
  it)``: the call names a node and read no route. `SLOT_NODE` alone sends a job nowhere:
  `SLOT_HOST`, `SLOT_SSH` and `SLOT_REMOTE` of the route do.

The node is a name; the machine a job goes to is the one of `SLOT_HOST`, reached by `SLOT_SSH`,
with the `slot` of `SLOT_REMOTE`. A job that names a node goes there only when the two are the
same machine: the entry of the node in the host configuration file the client reads
(`SLOT_CLUSTER_FILE`, else `~/.config/slot/cluster.toml`) agrees with everything
`slot nodes route` exports for the machine. `SLOT_HOST` is the last word of the entry's `ssh`
line, `SLOT_SSH` the words before it, and `SLOT_REMOTE` its `slot_path` (`slot` without one).
The host name alone proves nothing: two entries may reach two machines under one name, through
another port or jump host. `eval "$(slot nodes route)"` sets the three that way. A shell that
exported a route earlier and then names another node, or a name without an entry, would send
the job to the machine of `SLOT_HOST` under the other name; a wrapper passes such a call on as
it is. That job ends the same way, with exit 2 and one line that names both:

```text
slot: SLOT_NODE names build-2, and SLOT_HOST names build-1.example: the host of build-2 is build-2.example (/srv/u/.config/slot/cluster.toml); the job did not run. `eval "$(SLOT_NODE=build-2 slot nodes route)"` reads the route of build-2; without SLOT_NODE the job goes to build-1.example
```

The command in the line carries the name. `slot nodes route` alone would not do in a shell whose
route slot placed (`SLOT_NODE` equal to `SLOT_PLACED`): it reads no name there and answers with
the repository's node again.

The reason, and the way on the line names for it, is one of:

| Reason | Way on |
|---|---|
| `the host of <node> is <host> (<file>)` | `` `eval "$(SLOT_NODE=<node> slot nodes route)"` reads the route of <node> `` |
| `SLOT_SSH is "<words>", and the ssh command of <node> is "<words>" (<file>)`: the host is the same and the words before it differ | the same command |
| `SLOT_REMOTE is <path>, and slot on <node> is <path> (<file>)`: host and ssh command are the same and the path of `slot` differs | the same command |
| `no [remote.<node>] entry says that this is its host (<file>)`, also when the file is not there | ``Add a [remote.<node>] entry with its ssh line to that file (`slot nodes add`), or name a node the file has`` |
| `the host of <node> cannot be read (<file>: …)` | `Mend that file` |
| `no host configuration file says that this is its host (SLOT_CLUSTER_FILE=off)` | `Set SLOT_CLUSTER_FILE to the host configuration file that has [remote.<node>], or unset it` |

In the last three cases no route to the node can be read, so the line names what to add or mend
in place of that command.

A start that fails on the named node ends the job as well. `SLOT_REMOTE_FALLBACK=local` does
not send it to this machine's daemon, and the exit is 3, as for every remote start that failed:

```text
slot: remote build on build-2.example did not start (rsync exited with exit status: 255); the job did not run: SLOT_NODE names build-2, so it runs nowhere else (SLOT_REMOTE_FALLBACK=local does not apply). It runs on build-2 once the cause in brackets is mended; without SLOT_NODE slot routes it itself
```

The line promises nothing of a second try. The cause in brackets may pass by itself (a node
that does not answer now) or stay until it is mended: a root that is missing, a git dependency
that cannot be fetched here.

`--here` is the caller's own word for this machine and wins over the name. The job runs in
this machine's pool and says so before it is queued:

```text
slot: --here keeps this job on this machine: SLOT_NODE=build-2 is not used
```

`slot --local` runs the command here without the daemon, as it does without `SLOT_NODE`, and so
does a command slot runs here as no job (`cargo clean`).

A node counts as named when `SLOT_NODE` is set and is not the node of `SLOT_PLACED`. A node
`slot nodes route` chose by itself carries its name in `SLOT_PLACED`: its job keeps slot's
routing, and when it stays on this machine it says why
([Hand queued jobs to a node](#hand-queued-jobs-to-a-node)). `SLOT_HOST` without `SLOT_NODE`
names a host and no node of the registry; its job keeps slot's routing too. The rule does not
reach a client the daemon starts itself (for a job it hands to a node, for a warm-up), a job
in a gate's sandbox or a job nested in another.

Up to 0.65.1 a client read `SLOT_NODE` for nothing. A job that could not leave, or whose
wrapper kept it from the route, ran on this machine's daemon with the reason in its record
and no line in its output, so a release build its caller had sent to a node compiled on the
workstation.

## Hand queued jobs to a node

A node of the host configuration file also takes jobs from the workstation's queue: while it is
`Ready`, before its deadline and has free slots, the daemon hands it queued local jobs, oldest
first, without a `SLOT_HOST` in the caller's environment. The job's process is then
`slot run -- <command>` in remote mode, started by the daemon with the job's directory and
environment and `SLOT_HOST`, `SLOT_SSH` and `SLOT_REMOTE` from the node's `ssh` line (its last
word is the host, the words before it the ssh command) and `slot_path`, and
`SLOT_REMOTE_SAME_PATH=1`: the node runs it at the same path as here. It holds no local slot;
its output and exit code reach the caller as before, `slot status` prints `spill: N jobs to
<node>`, and the job's record in `GET /api/state` has `node` set to the node. The node's own
row of the same job appears beside it, with the node's id and `from_node: true`.

`slot cancel` reaches the jobs of the nodes too. With no id it lists the queued and running jobs,
here and on the nodes, each with the call that cancels it. `slot cancel 12` cancels a local job,
a handed one included: the daemon ends its client, the connection to the node closes and the node
ends the job. `slot cancel 7089 --node build-1` cancels the job the node `build-1` gave the id
7089, through `<ssh> <slot_path> cancel 7089` from the host configuration file (a step the
node's `slot shell` admits); the node's daemon ends the job's process group. `slot cancel --tree
<dir>` and `slot cancel --session [<id>]` cancel every job of a directory (and below it) or of an
agent session, here and on the nodes; `--node <name>` keeps them to one node. A node's row of a
handed job is cancelled through the handed job.

Every id `slot status` lists is one `slot cancel <id>` acts on. A job of this machine's daemon goes
first, the row of a client that sent its job to a node itself (`SLOT_HOST`) included: the daemon
ends that client with SIGTERM, as from its terminal, the connection to the node closes and the
node ends the job. An id only a node's job has (`#7089 on build-1`) is cancelled on that node
without `--node`; an id two nodes list is refused, exit 2, with the call for each.

The rows of a node's jobs are the node's answer to the daemon's last poll, every 5 s. When a
client here ends before its job on a node (`slot cancel`, a signal, a killed client), the daemon
polls that node at once, and `slot cancel <id>` of the client's row answers after that poll.
Until an answer of the node no longer lists the job, its row reads `gone` with the phase
`client gone: its client on this host ended; build-1 still lists it`. After the step on a node,
`slot cancel` has the daemon poll that node too: a job the node no longer has (its client
ended, or it was cancelled there) answers `slot: job 7089 on build-1: gone on node; it is off
this host's list`, exit 0, and leaves the list with the call.

```toml
spill_after_s = 0

[remote.build-1]
ssh = "ssh -o BatchMode=yes build-1.example"
spill = true
```

- `spill` (default `true`): `false` keeps the node out of it for a job that needs no device; a
  job that needs a device the node advertises still goes to it (a bench node).
- `spill_after_s` (default 0): seconds a job waits in the local queue first.
- `spill_sync_ignored` (default `true`): a handed job whose caller set no `SLOT_SYNC_IGNORED`
  gets `SLOT_SYNC_IGNORED=1`, so its sync sends what git ignores. `slot nodes route` exports
  the variable by the same key and the same rule, so a job of a shell that evaluated the route
  sends what a handed job sends. Without
  it, a node would read an ignored file (a generated input) from an earlier sync of
  its mirror. A caller's `SLOT_SYNC_IGNORED=0` leaves out what git ignores, as git reads it. The job's record
  names the mode in `sync_ignored`.

A node takes at most its free slots from its last answer, less the jobs handed to it in the last
15 s, and none while it has a queue of its own. A job that needs a device goes only to a node
that advertises it ([Jobs that need a device](#jobs-that-need-a-device)). Every job goes but a job nested in another, one
submitted with `slot --local` (which never reaches the daemon) or with `SLOT_NO_REMOTE=1` in its
environment, a remote client's job and a gate's hold. When the client ends with exit 3 (the sync
or ssh failed, or the connection to the node was lost) the job goes back to the local queue once
and runs here. A command that itself exits 3 is run a second time here too. A job handed to a node
whose daemon does not answer does not wait for it, whatever `SLOT_NODE_WAIT` says ([When the
server's daemon does not answer](#when-the-servers-daemon-does-not-answer)): its client ends
with exit 3 at once and the job is queued here again.

A job that runs or waits here while a node takes jobs carries the reason in `local_reason`
(`/api/state`), and `slot status` prints it under the job's line as `  local: <reason>`:
`local requested` (`SLOT_NO_REMOTE=1`, or a command `.slot.toml` lists as local), `cache rule`
(the working directory or an argument under the caller's `~/.cache`), `nested job`, `gated job`,
`remote job`, `sent back by a node`, `slots free here first` (it got slots here before a node
took it), `needs gpu` (a [job that needs a device](#jobs-that-need-a-device) no node
advertises), or `sync failed: <first line of the error>` from a remote-mode client whose start
failed and that ran the job on this machine's daemon instead (`SLOT_REMOTE_FALLBACK=local`). A wrapper sets its own reason with
`SLOT_LOCAL_REASON=<text>`; a job with a reason is not handed to a node.
`slot --here <command>` keeps a job that needs this host's credentials while it runs (a clone, a
fetch, a push) in this host's pool, whatever `SLOT_HOST` says, with the reason `here: needs this
host`; unlike `--local` it still waits for slots in the daemon's queue. It also wins over a
node the caller named ([A job whose caller named its node](#a-job-whose-caller-named-its-node)).

A job that starts on this machine with a reason is told the reason, in one line ahead of
anything its command prints:

```text
slot: job 4812 runs on this machine: slots free here first
```

The reason is the `local_reason` of the job's record as it is at the start. One the client
named comes on any daemon: `never sync: …`, `git dependency denied: …`, `sync failed: …`,
`here: needs this host`, `local requested` for a command `.slot.toml` lists as local, a
wrapper's `SLOT_LOCAL_REASON`. The daemon's own come while a node takes jobs:
`slots free here first`, `sent back by a node`, `cache rule`, `local requested` for
`SLOT_NO_REMOTE=1`, `nested job`, `gated job`, `needs gpu`. The daemon sends the line, so it
comes with a daemon of this version; a client prints it whatever its own version. `remote job`
has no line: that job came from another machine's client, and for its caller this machine is
the node. A job that runs here for no reason (no node takes jobs, nothing kept it) has none
either. Up to 0.65.1 the reason was in the record and in `slot status` only, and a job that ran
here although a node was to take it showed no sign of it in its output.

## Security

Build scripts and tests run arbitrary code on the server. slot assumes the workstation and the
server are one trust domain: one user, a private network (LAN or a VPN overlay), not exposed
publicly.

### Restrict the key to slot

`slot shell` is a forced command for the server's `~/.ssh/authorized_keys`:

```text
command="/usr/local/bin/slot shell",restrict ssh-ed25519 AAAA… workstation
```

ssh then runs `slot shell` for every connection with that key, and it runs only the steps of
remote mode: the sync (`rsync --server` into the workspace root), a fetch (`rsync --server
--sender` of one or more paths, each in the workspace root or the cache root's `target/`),
`slot proxy`, `slot cancel <id>`, the sibling step (`slot __siblings` on the server's own
workspace root), the read-only git dependency probe (`slot __cargo-git <entry>:<rev>…`) and the
copy of one [git dependency](#git-dependencies-come-from-this-machine) (`rsync --server` into
one entry directly under the account's `~/.cargo/git/db`, never read back; the entry may not be a
symbolic link, and `-l`, `-L`, `-k`, `-K`, `-R`, `--copy-unsafe-links`, `--safe-links`,
`--force`, `--inplace` and every `--delete…` option are refused for it) and the read-only `state` step (`slot state`: the server daemon's own row of
`/api/nodes` and its jobs, read from `--http`, for the
[node poll](#show-the-server-in-the-web-view)) and the read-only `output` step (`slot output <id>
[<from>]`: the kept output of one job from its chunk `<from>` on, read from `--http`) and the
`forget` step (`slot forget <path>`: removes one mirror or same-path tree, [Remove a tree from a
node](#remove-a-tree-from-a-node)) and the `priority-rule` step (`slot priority-rule <pattern>
<level|unset>`: sets or removes one priority rule through `--http`, as the endpoint passes its
rules on, [Priority](how-it-works.md#priority); a pattern of letters, digits, `._-+@/` and `*`).
Anything else
exits 126 with `slot shell: refused: …`. rsync options that name another file or program (`-e`,
`--rsync-path`, `--log-file`, `--files-from`, `-T`, `--write-batch`) are refused,
`--log-format` is taken only as `%i` (the dry run of a sync), and `--copy-dest` only as `../<id>`,
a sibling mirror in the workspace root. Also refused:
`..` in paths, shell operators and quotes that would expand. `restrict` turns off
port, agent and X11 forwarding and the terminal. Pass `--ws-root`, `--cache-root` or
`--state-dir` to `slot shell` when `slot serve` uses other values.

This narrows the key to slot's protocol. It is not a sandbox: a job is any command, so whoever
holds the key can still run code on the server as that user through `slot proxy`. What that code
can write is what `--sandbox` below confines.

### Run every job in a sandbox

`slot serve --sandbox` runs each job under bubblewrap (`bwrap`), so one build cannot delete,
replace or install a program another build needs, or change another build's tree:

- The whole filesystem is read-only to the job: the home directory, `~/.rustup`, `~/.cargo/bin`,
  `/usr`, `/usr/local`.
- Writable: the job's workspace (or, for a local job, the git checkout it runs in), its target
  directory, a private `/tmp` (`TMPDIR=/tmp`), cargo's `registry/` and `git/` with their lock
  files, the Go build and module caches, and each path given with `--sandbox-write <path>`.
  Two jobs that run at the same time in one checkout both write it: they are not protected
  from each other.
- Hidden: the other workspaces, the other jobs' target directories, the user's runtime directory
  with the user bus, and the daemon's socket.
- The job has its own pid namespace: it sees and signals only its own processes. A process it
  leaves running ends with the job: a server the job started, also one in a session of its
  own, has ended when the job is finished. A compile cache server or another server that is
  to outlive a job is started outside the jobs. The daemon holds the first process of the
  sandbox from before the job's command starts. A job whose sandbox it cannot hold does not
  start: it ends with exit code 127 and the line `slot: job <id>: the sandbox did not start:
  …`. When the daemon ends while a job's sandbox starts, the job's command does not start:
  what stays is a `bwrap` that waits and has run nothing. Under the units slot ships
  (`contrib/slot.service` with `KillMode=mixed`, the `slot-node.service` of a build node
  with `KillMode=control-group`), systemd ends it with the rest of the unit. Without such a
  unit (a daemon started by hand, `KillMode=process`), and for a job under
  [`--memory-max`](how-it-works.md#memory-limit), whose scope is outside the daemon's unit,
  it stays until its process group is ended. Until then, when the job is the check of an
  [order](agent-integration.md#a-program-orders-a-check), the order reads `running`, and an
  order for the same tree is refused with `service-failed` after at most 10 min.
- The network is the host's: the compile cache server answers on TCP and cargo may fetch.
- `SLOT_SANDBOX=bwrap` is set in the job's environment.

Install bubblewrap first (`dnf install -y bubblewrap` on Amazon Linux and Fedora,
`apt install bubblewrap`, `pacman -S bubblewrap`). Without a `bwrap` that can create the
sandbox, `slot serve --sandbox` does not start; it never runs a job outside it. It needs Linux
5.3 or newer (`pidfd_open`). `bwrap` starts behind a line of `/bin/sh` that opens two pipes of
the daemon under `/proc/<daemon>/fd`: on a host where `/bin/sh` cannot open them, the daemon
starts and each job in a sandbox ends with exit code 127 and the line `slot: job <id>: the
sandbox did not start: …`.

```sh
slot serve --sandbox --sandbox-write /srv/pnpm-store
```

A build that writes somewhere else (a package manager's store, a browser download) fails with
`Read-only file system` until that path is named with `--sandbox-write`. Every path and its
reason: the repository's `docs/design.md` § 27.

A job whose target directory lies in its checkout does not start when `target`, or a directory
between the checkout and it, is a symbolic link: it ends with exit code 127 and
`slot: refused: … is a symbolic link on the way to the job's target directory …`. To build into
another directory, name it with `CARGO_TARGET_DIR` or `--target-dir`: a target directory outside
the checkout is bound as it is named. The same holds for cargo's home (`CARGO_HOME`), a Go cache
(`GOCACHE`, `GOMODCACHE`, `GOPATH`) and a `--sandbox-write` path: named in the checkout behind a
symbolic link, the job does not start; named outside the checkout, it is bound as it is named.

With `--sandbox-fixed-paths` as well, a job sees its checkout at `/work/src` and its target
directory at `/work/target` (`CARGO_TARGET_DIR=/work/target`), so every worktree of a repository
builds at the same paths and `CARGO_MANIFEST_DIR` is the same in each. Off by default: the job
then runs without a rustc wrapper, because the compile cache server outside the sandbox cannot
read sources at those paths.

## Measured

Against a 4-vCPU KVM guest on the workstation (numbers and method in the repository's
`docs/design.md` § 16), for a workspace of 66 crates and 132 MB of source:

- first sync 1.75 s; a sync with nothing or one file changed 0.29 s;
- cold `cargo build -p ess-cli` 160.7 s; no-op rebuild 0.61 s; one changed file 4.5 s;
- output arrives line by line; `slot cancel`, SIGTERM to the client and a dropped ssh connection
  each end the job on the server.

//! A job whose caller named its node runs on that node or nowhere.
//!
//! A caller names a node with a `SLOT_NODE` of its own. `slot nodes route`
//! then answers with that node's `SLOT_HOST` and leaves `SLOT_PLACED`
//! empty; a node the route chose carries its name there
//! ([`crate::hostconfig::pinned_node`]). Only the caller's own name counts
//! here: a job the route placed keeps slot's routing.
//!
//! Up to 0.65.1 a client read `SLOT_NODE` for nothing. A job it kept from
//! its build node (a never-sync rule, a root a list refuses, a command
//! `.slot.toml` lists as local), a job a wrapper kept from its route (no
//! `SLOT_HOST` in the client's environment) and a job whose start on the
//! node failed under `SLOT_REMOTE_FALLBACK=local` all ran on this
//! machine's daemon, and no line of the job's output said so. Now the
//! client refuses such a job before it asks a daemon ([`verdict`],
//! [`refusal`], exit [`REFUSED_EXIT`]), and a start that fails on the named
//! node ends the job ([`not_started`]). `--here` is the caller's own word
//! for this machine: it wins over the name, and the job says so
//! ([`here_wins`]).
//!
//! The node is a name; the machine a job goes to is the one of `SLOT_HOST`,
//! reached by `SLOT_SSH`, with the `slot` of `SLOT_REMOTE`. A job that goes
//! to a build server is therefore refused the same way unless the
//! registry's entry of the named node is that machine in all three
//! ([`other_host`], [`host_refusal`]).

use std::path::Path;

use crate::hostconfig;
use crate::server::spill;

/// The variable a caller names its node with.
pub const ENV: &str = "SLOT_NODE";

/// The exit of a job that is refused because it does not go to the node
/// its caller named. Nothing ran, as for an option slot refuses; it is not
/// the exit of a failed remote start, on which a daemon queues a job again.
pub const REFUSED_EXIT: i32 = 2;

/// What a client without a build node in its environment says: its
/// caller's wrapper kept the job from the route, or nothing read one.
pub const NO_ROUTE: &str = "SLOT_HOST is not set, so no route to a node was read (`eval \"$(slot \
                            nodes route)\"` reads it)";

/// The node the caller of this process named: its `SLOT_NODE`, unless a
/// route placed the job there (`SLOT_PLACED`).
pub fn of_env() -> Option<String> {
    let var = |k: &str| std::env::var(k).ok();
    hostconfig::pinned_node(var(ENV).as_deref(), var(hostconfig::PLACED_ENV).as_deref())
}

/// What a client knows of a job that does not go to a build node.
#[derive(Debug, Clone, Copy, Default)]
pub struct Kept<'a> {
    /// `--here`.
    pub here: bool,
    /// The reason in the request: a never-sync rule, a root a list refuses,
    /// a root `.slot.toml` names that is not there.
    pub reason: &'a str,
    /// `SLOT_LOCAL_REASON`: the reason of a wrapper that kept the job from
    /// its route.
    pub wrapper: &'a str,
    /// The entry of `.slot.toml` that lists the command as local.
    pub listed: Option<&'a str>,
    /// The devices the job needs.
    pub needs: &'a [String],
}

/// What becomes of a job that does not go to a build node although its
/// caller named one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The caller asked for this machine with `--here`: the job runs here.
    Here,
    /// The job runs nowhere, for this reason.
    Refused(String),
}

/// The verdict on the job of `k`. `--here` wins, as a flag of this client
/// and as the reason a wrapper passes on for the flag it took. Else the
/// reason is the most specific one the client has: the entry that lists
/// the command as local, the request's reason, the wrapper's, that the job
/// needs a device (this machine's daemon places such a job, with or
/// without a build node set), and last the one case left, a client
/// without a build node.
pub fn verdict(k: &Kept) -> Verdict {
    let wrapper = spill::first_line(k.wrapper);
    if k.here || wrapper == spill::HERE {
        return Verdict::Here;
    }
    let reason = spill::first_line(k.reason);
    Verdict::Refused(if let Some(entry) = k.listed {
        format!(
            "{} ({} lists `{entry}` as local)",
            spill::LOCAL_REQUESTED,
            crate::repo_config::FILE
        )
    } else if !reason.is_empty() {
        reason
    } else if !wrapper.is_empty() {
        wrapper
    } else if !k.needs.is_empty() {
        format!(
            "{}: this machine's daemon places a job that needs a device, where the device is",
            crate::devices::reason(k.needs)
        )
    } else {
        NO_ROUTE.into()
    })
}

/// The line, after `slot: `, of a job that does not go to a build node for
/// `why` although its caller named `node`: what it names, why the job does
/// not go, that nothing ran, and the two ways on.
pub fn refusal(node: &str, why: &str) -> String {
    format!(
        "{ENV} names {node}, and this job does not go to a node: {why}; the job did not run. It \
         goes to {node} once that no longer holds; without {ENV} slot routes it itself"
    )
}

/// Why the build server a job goes to (`route`: `SLOT_HOST`, `SLOT_SSH` and
/// `SLOT_REMOTE` of its environment) is not known to be the node `node` its
/// caller named, or `None` when it is: the entry of `node` in the host
/// configuration file `file` is that machine. `file` is the one a client
/// reads ([`hostconfig::client_path`]; `None`: it reads none), and `load`
/// reads it ([`hostconfig::load_registry`]).
///
/// A caller's environment may hold a route already when its command adds
/// `SLOT_NODE`: `SLOT_HOST`, `SLOT_SSH` and `SLOT_REMOTE` of an earlier
/// `eval`, which a wrapper in front of the binary passes on as they are.
/// The job would then run on the machine of `SLOT_HOST`, and every line
/// would name the other node. Only the registry says which host a node is,
/// so a name it has no entry for, a registry that cannot be read and a
/// client that reads none are no match either: nothing says that `host` is
/// that node, and `slot nodes route` refuses the same name.
///
/// The machine is everything `slot nodes route` exports of the entry for it
/// ([`hostconfig::assignments`]): the host, the ssh command before it and
/// the path of `slot` there. The last word of the ssh line alone proves
/// nothing: two entries may reach two machines under one host name, through
/// another port or another jump host. The first of the three that differs
/// from the entry is the reason, named by its variable.
pub fn other_host(
    node: &str,
    route: Route,
    file: Option<&Path>,
    load: impl FnOnce(&Path) -> Result<hostconfig::Registry, String>,
) -> Option<Unproven> {
    let Some(file) = file else {
        return Some(Unproven::NoFile);
    };
    let at = file.display();
    let unread = |e: &str| Unproven::Unread(format!("the host of {node} cannot be read ({e})"));
    let registry = match load(file) {
        Ok(registry) => registry,
        Err(e) => return Some(unread(&spill::first_line(&e))),
    };
    let no_entry = || {
        Unproven::NoEntry(format!(
            "no [remote.{node}] entry says that this is its host ({at})"
        ))
    };
    let Some(entry) = registry.nodes.iter().find(|n| n.name == node) else {
        return Some(no_entry());
    };
    let Some((host, ssh)) = entry.ssh.split_last().filter(|(_, ssh)| !ssh.is_empty()) else {
        return Some(no_entry());
    };
    // No route exports such a line (`hostconfig::assignments`).
    if let Some(w) = ssh.iter().find(|w| w.contains(char::is_whitespace)) {
        return Some(unread(&format!(
            "{at}: [remote.{node}] ssh: the word `{w}` holds a space"
        )));
    }
    let remote = entry.table.slot_path.as_deref().unwrap_or("slot");
    let differs = if host != route.host {
        format!("the host of {node} is {host} ({at})")
    } else if ssh != route.ssh {
        format!(
            "SLOT_SSH is \"{}\", and the ssh command of {node} is \"{}\" ({at})",
            route.ssh.join(" "),
            ssh.join(" ")
        )
    } else if remote != route.remote {
        format!(
            "SLOT_REMOTE is {}, and slot on {node} is {remote} ({at})",
            route.remote
        )
    } else {
        return None;
    };
    Some(Unproven::Other(differs))
}

/// The route to a build server that a client's environment holds: what
/// `slot nodes route` exports for a machine, as the client reads it
/// ([`crate::client::Settings`]).
#[derive(Debug, Clone, Copy)]
pub struct Route<'a> {
    /// `SLOT_HOST`.
    pub host: &'a str,
    /// `SLOT_SSH`, as words; without it the client's own ssh command.
    pub ssh: &'a [String],
    /// `SLOT_REMOTE`, `slot` on the server; without it `slot`.
    pub remote: &'a str,
}

/// Why the build server of a job is not known to be the node its caller
/// named ([`other_host`]). The cases differ in what mends them: only where
/// the registry has the node can a route to it be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unproven {
    /// The registry's entry of the node is another machine than the one
    /// the environment holds a route to; the reason, as the line has it.
    Other(String),
    /// The registry has no entry of the node with a host; the reason.
    NoEntry(String),
    /// The registry cannot be read; the reason.
    Unread(String),
    /// The client reads no registry (`SLOT_CLUSTER_FILE=off`).
    NoFile,
}

impl Unproven {
    /// The reason, as the line has it.
    pub fn why(&self) -> &str {
        match self {
            Self::Other(why) | Self::NoEntry(why) | Self::Unread(why) => why,
            Self::NoFile => {
                "no host configuration file says that this is its host (SLOT_CLUSTER_FILE=off)"
            }
        }
    }

    /// What lets a job that names `node` run. Where the registry has the
    /// node it is the command that reads the node's route: with the name
    /// in front, since `slot nodes route` in a shell that exported a route
    /// slot placed (`SLOT_NODE` equal to `SLOT_PLACED`) reads no name and
    /// answers with the repository's node again. In the other cases that
    /// command fails for the same cause, so the line names what to add or
    /// mend.
    pub fn way_on(&self, node: &str) -> String {
        match self {
            Self::Other(_) => {
                format!("`eval \"$({ENV}={node} slot nodes route)\"` reads the route of {node}")
            }
            Self::NoEntry(_) => format!(
                "Add a [remote.{node}] entry with its ssh line to that file (`slot nodes add`), \
                 or name a node the file has"
            ),
            Self::Unread(_) => "Mend that file".into(),
            Self::NoFile => format!(
                "Set SLOT_CLUSTER_FILE to the host configuration file that has [remote.{node}], \
                 or unset it"
            ),
        }
    }
}

/// The line, after `slot: `, of a job whose caller named `node` beside the
/// build server `host`, which is not known to be that node for `why`
/// ([`other_host`]): it names both, says that nothing ran, and the two
/// ways on ([`Unproven::way_on`]).
pub fn host_refusal(node: &str, host: &str, why: &Unproven) -> String {
    format!(
        "{ENV} names {node}, and SLOT_HOST names {host}: {}; the job did not run. {}; without \
         {ENV} the job goes to {host}",
        why.why(),
        why.way_on(node)
    )
}

/// The line, after `slot: `, of a job that runs here by `--here` although
/// its caller named `node`.
pub fn here_wins(node: &str) -> String {
    format!("--here keeps this job on this machine: {ENV}={node} is not used")
}

/// The line, after `slot: `, of a job whose start on `host` failed with
/// `why` and whose caller named `node`: it runs nowhere else, whatever
/// `SLOT_REMOTE_FALLBACK` says. It promises nothing of a second try: `why`
/// may be a node that answers again later or a cause that stays until the
/// caller mends it (a root that is missing).
pub fn not_started(host: &str, why: &str, node: &str) -> String {
    format!(
        "remote build on {host} did not start ({why}); the job did not run: {ENV} names {node}, \
         so it runs nowhere else ({}=local does not apply). It runs on {node} once the cause in \
         brackets is mended; without {ENV} slot routes it itself",
        crate::client::FALLBACK_ENV
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(k: &Kept) -> String {
        match verdict(k) {
            Verdict::Refused(why) => why,
            Verdict::Here => panic!("{k:?}: runs here"),
        }
    }

    /// A route to `build.example` by the ssh command `ssh`, with `remote`
    /// as the `slot` there.
    fn route<'a>(ssh: &'a [String], remote: &'a str) -> Route<'a> {
        Route {
            host: "build.example",
            ssh,
            remote,
        }
    }

    /// `--here` keeps the job here whatever else holds, as a flag and as
    /// the reason a wrapper passes on for it.
    #[test]
    fn here_wins_over_every_reason() {
        let flag = Kept {
            here: true,
            reason: "never sync: /srv/work/customer-a",
            ..Kept::default()
        };
        assert_eq!(verdict(&flag), Verdict::Here);
        let passed_on = Kept {
            wrapper: spill::HERE,
            reason: "never sync: no allowed remote (/srv/work/notes)",
            ..Kept::default()
        };
        assert_eq!(verdict(&passed_on), Verdict::Here);
    }

    /// Each reason a client has, the most specific first.
    #[test]
    fn a_job_that_stays_is_refused_with_the_most_specific_reason() {
        let gpu = ["gpu".to_string()];
        let all = Kept {
            here: false,
            reason: spill::LOCAL_REQUESTED,
            wrapper: "cache rule",
            listed: Some("task e2e"),
            needs: &gpu,
        };
        assert_eq!(
            refused(&all),
            "local requested (.slot.toml lists `task e2e` as local)"
        );
        let never = Kept {
            reason: "never sync: /srv/work/customer-a\nsecond line",
            listed: None,
            ..all
        };
        assert_eq!(refused(&never), "never sync: /srv/work/customer-a");
        let wrapped = Kept {
            reason: "",
            ..never
        };
        assert_eq!(refused(&wrapped), "cache rule");
        let device = Kept {
            wrapper: "",
            ..wrapped
        };
        assert_eq!(
            refused(&device),
            "needs gpu: this machine's daemon places a job that needs a device, where the device \
             is"
        );
        let bare = Kept {
            needs: &[],
            ..device
        };
        assert_eq!(refused(&bare), NO_ROUTE);
    }

    /// The host of a named job is the one the registry has for the node: a
    /// name with another host, without an entry, with an entry whose ssh
    /// line has no command before the host, in a registry that cannot be
    /// read or with none read, is no match.
    #[test]
    fn the_host_of_a_named_job_is_the_registrys_host_of_that_node() {
        let file = Path::new("/etc/slot/cluster.toml");
        let text = "[remote.build-1]\nssh = \"ssh -o BatchMode=yes build-1.example\"\n\
                    [remote.build-2]\nssh = \"ssh build-2.example\"\n\
                    [remote.bare]\nssh = \"bare.example\"\n";
        let load = |_: &Path| hostconfig::parse_registry(text);
        let ssh = ["ssh".to_string()];
        let to = |host: &'static str| Route {
            host,
            ssh: &ssh,
            remote: "slot",
        };
        assert_eq!(
            other_host("build-2", to("build-2.example"), Some(file), load),
            None
        );
        assert_eq!(
            other_host("build-2", to("build-1.example"), Some(file), load),
            Some(Unproven::Other(
                "the host of build-2 is build-2.example (/etc/slot/cluster.toml)".into()
            ))
        );
        for missing in ["build-9", "bare"] {
            assert_eq!(
                other_host(missing, to("bare.example"), Some(file), load),
                Some(Unproven::NoEntry(format!(
                    "no [remote.{missing}] entry says that this is its host \
                     (/etc/slot/cluster.toml)"
                )))
            );
        }
        let unread = |_: &Path| Err("/etc/slot/cluster.toml: no access\nsecond line".to_string());
        assert_eq!(
            other_host("build-2", to("build-2.example"), Some(file), unread),
            Some(Unproven::Unread(
                "the host of build-2 cannot be read (/etc/slot/cluster.toml: no access)".into()
            ))
        );
        assert_eq!(
            other_host("build-2", to("build-2.example"), None, |_| panic!(
                "no file is read"
            )),
            Some(Unproven::NoFile)
        );
    }

    /// The machine of a node is more than the last word of its ssh line.
    /// Two entries with one host name and another port are two machines: a
    /// route to the first is no route to the second. Each value a route
    /// exports for the machine is held against the entry, and the reason
    /// names the first that differs: the ssh command, then the path of
    /// `slot` on the node (`slot` where the entry names none). An entry
    /// whose ssh line no route exports is not read as a machine.
    #[test]
    fn a_route_is_the_named_nodes_only_when_all_it_exports_for_the_machine_agrees() {
        let file = Path::new("/etc/slot/cluster.toml");
        let text = "[remote.build-1]\nssh = \"ssh -p 2201 build.example\"\n\
                    [remote.build-2]\nssh = \"ssh -p 2202 build.example\"\n\
                    slot_path = \"/opt/slot/bin/slot\"\n\
                    [remote.spaced]\nssh = \"ssh -o 'ProxyCommand=ssh -W %h:%p jump' \
                    build.example\"\n";
        let load = |_: &Path| hostconfig::parse_registry(text);
        let words =
            |line: &str| -> Vec<String> { line.split_whitespace().map(String::from).collect() };
        let (first, second) = (words("ssh -p 2201"), words("ssh -p 2202"));
        let (first, second) = (first.as_slice(), second.as_slice());
        assert_eq!(
            other_host("build-1", route(first, "slot"), Some(file), load),
            None
        );
        assert_eq!(
            other_host(
                "build-2",
                route(second, "/opt/slot/bin/slot"),
                Some(file),
                load
            ),
            None
        );
        // The route to build-1, under the name of build-2.
        assert_eq!(
            other_host("build-2", route(first, "slot"), Some(file), load),
            Some(Unproven::Other(
                "SLOT_SSH is \"ssh -p 2201\", and the ssh command of build-2 is \"ssh -p 2202\" \
                 (/etc/slot/cluster.toml)"
                    .into()
            ))
        );
        assert_eq!(
            other_host("build-2", route(second, "slot"), Some(file), load),
            Some(Unproven::Other(
                "SLOT_REMOTE is slot, and slot on build-2 is /opt/slot/bin/slot \
                 (/etc/slot/cluster.toml)"
                    .into()
            ))
        );
        assert_eq!(
            other_host(
                "build-1",
                route(first, "/opt/slot/bin/slot"),
                Some(file),
                load
            ),
            Some(Unproven::Other(
                "SLOT_REMOTE is /opt/slot/bin/slot, and slot on build-1 is slot \
                 (/etc/slot/cluster.toml)"
                    .into()
            ))
        );
        assert_eq!(
            other_host("spaced", route(first, "slot"), Some(file), load),
            Some(Unproven::Unread(
                "the host of spaced cannot be read (/etc/slot/cluster.toml: [remote.spaced] \
                 ssh: the word `ProxyCommand=ssh -W %h:%p jump` holds a space)"
                    .into()
            ))
        );
    }

    /// The way on of a job beside a host that is not its node's: the
    /// command that reads the node's route, with the name in front, where
    /// the registry has the node; where it has not, that command fails, and
    /// the line names what to add or mend.
    #[test]
    fn the_way_on_is_a_command_only_where_the_registry_has_the_node() {
        let line = |why: &Unproven| host_refusal("build-2", "build-1.example", why);
        let head = "SLOT_NODE names build-2, and SLOT_HOST names build-1.example: ";
        let tail = "; without SLOT_NODE the job goes to build-1.example";
        assert_eq!(
            line(&Unproven::Other(
                "the host of build-2 is build-2.example (/etc/slot/cluster.toml)".into()
            )),
            format!(
                "{head}the host of build-2 is build-2.example (/etc/slot/cluster.toml); the job \
                 did not run. `eval \"$(SLOT_NODE=build-2 slot nodes route)\"` reads the route \
                 of build-2{tail}"
            )
        );
        assert_eq!(
            line(&Unproven::NoEntry(
                "no [remote.build-2] entry says that this is its host (/etc/slot/cluster.toml)"
                    .into()
            )),
            format!(
                "{head}no [remote.build-2] entry says that this is its host \
                 (/etc/slot/cluster.toml); the job did not run. Add a [remote.build-2] entry \
                 with its ssh line to that file (`slot nodes add`), or name a node the file \
                 has{tail}"
            )
        );
        assert_eq!(
            line(&Unproven::Unread(
                "the host of build-2 cannot be read (/etc/slot/cluster.toml: no access)".into()
            )),
            format!(
                "{head}the host of build-2 cannot be read (/etc/slot/cluster.toml: no access); \
                 the job did not run. Mend that file{tail}"
            )
        );
        assert_eq!(
            line(&Unproven::NoFile),
            format!(
                "{head}no host configuration file says that this is its host \
                 (SLOT_CLUSTER_FILE=off); the job did not run. Set SLOT_CLUSTER_FILE to the host \
                 configuration file that has [remote.build-2], or unset it{tail}"
            )
        );
        for no_command in [
            Unproven::NoEntry(String::new()),
            Unproven::Unread(String::new()),
            Unproven::NoFile,
        ] {
            assert!(!no_command.way_on("build-2").contains("nodes route"));
        }
    }

    /// The lines name the node, the reason and what lets the job run.
    #[test]
    fn the_lines_name_the_node_the_reason_and_the_way_on() {
        assert_eq!(
            refusal("build-9", "never sync: no allowed remote (/srv/work/notes)"),
            "SLOT_NODE names build-9, and this job does not go to a node: never sync: no allowed \
             remote (/srv/work/notes); the job did not run. It goes to build-9 once that no \
             longer holds; without SLOT_NODE slot routes it itself"
        );
        assert_eq!(
            here_wins("build-9"),
            "--here keeps this job on this machine: SLOT_NODE=build-9 is not used"
        );
        assert_eq!(
            not_started("build-9.example", "ssh: connect timed out", "build-9"),
            "remote build on build-9.example did not start (ssh: connect timed out); the job did \
             not run: SLOT_NODE names build-9, so it runs nowhere else \
             (SLOT_REMOTE_FALLBACK=local does not apply). It runs on build-9 once the cause in \
             brackets is mended; without SLOT_NODE slot routes it itself"
        );
    }
}

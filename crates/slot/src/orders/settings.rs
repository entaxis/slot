//! The settings of the order service: the file `orders.toml`.
//!
//! ```toml
//! listen = "127.0.0.1:7412"
//! certificate = "/etc/slot/orders/service.pem"
//! key = "/etc/slot/orders/service.key"
//! client_ca = "/etc/slot/orders/callers-ca.pem"
//! client_name = "checks.callers.example"
//! open_orders = 16
//! output_octets = 262144
//! kept_outputs = 256
//!
//! [repository.app]
//! trees = "/srv/trees/app"
//!
//! [repository.app.check.clippy]
//! argv = ["cargo", "clippy", "--workspace", "--locked", "--", "-D", "warnings"]
//! sandbox = true
//! env = ["PATH", "HOME"]
//! timeout = "45m"
//! priority = "low"
//! ```
//!
//! The listener is off without the file. A file that does not load leaves
//! it off as well, and the daemon says why. The file and the file of the
//! authorities are regular files that others than their owner and their
//! group cannot write.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::frame::is_id;
use crate::types::Priority;

/// The file as it is written.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileTable {
    listen: String,
    certificate: PathBuf,
    key: PathBuf,
    client_ca: PathBuf,
    client_name: String,
    #[serde(default)]
    open_orders: Option<usize>,
    #[serde(default)]
    output_octets: Option<usize>,
    #[serde(default)]
    kept_outputs: Option<usize>,
    #[serde(default)]
    repository: BTreeMap<String, RepositoryTable>,
}

/// One `[repository.<name>]` table.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RepositoryTable {
    trees: PathBuf,
    #[serde(default)]
    check: BTreeMap<String, CheckTable>,
}

/// One `[repository.<name>.check.<check>]` table.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckTable {
    argv: Vec<String>,
    /// Said by every check: the key has no default.
    sandbox: bool,
    #[serde(default)]
    env: Vec<String>,
    #[serde(default)]
    timeout: Option<String>,
    #[serde(default)]
    priority: Option<Priority>,
    #[serde(default)]
    needs: Vec<String>,
}

/// The settings of the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Where the service listens: a loopback address.
    pub listen: SocketAddr,
    /// The file of the service's certificate chain, PEM.
    pub certificate: PathBuf,
    /// The file of the service's key, PEM.
    pub key: PathBuf,
    /// The file of the authorities that sign callers, PEM.
    pub client_ca: PathBuf,
    /// The DNS name a caller's certificate carries.
    pub client_name: String,
    /// The orders for a check the daemon carries out at a time, the ones
    /// that wait for their tree among them.
    pub open_orders: usize,
    /// The most octets of the output of one check that are kept: its end.
    pub output_octets: usize,
    /// The outputs that are kept at a time; one more removes the oldest.
    pub kept_outputs: usize,
    /// The repositories by name.
    pub repositories: BTreeMap<String, Repository>,
}

/// A repository whose trees take orders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    /// The folder whose direct children are the trees.
    pub trees: PathBuf,
    /// The checks by name.
    pub checks: BTreeMap<String, Check>,
}

/// A named check: its command and how its job is queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// The command, started without a shell.
    pub argv: Vec<String>,
    /// Whether the check runs under a daemon that runs every job in a
    /// sandbox, and under no other.
    pub sandbox: bool,
    /// The names of the variables the command takes over from the
    /// daemon's environment. It gets no other of them.
    pub env: Vec<String>,
    /// The run-time limit of the job in seconds; the daemon's when `None`.
    pub timeout_s: Option<u64>,
    /// The priority of the job.
    pub priority: Priority,
    /// The devices the job needs.
    pub needs: Vec<String>,
}

/// Whether a file with the metadata `meta` says what its owner wrote: a
/// regular file that others than its owner and its group cannot write. So
/// are the settings file and the file of the authorities.
pub fn owners_alone(meta: &std::fs::Metadata) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    if !meta.is_file() {
        return Err("it is no regular file".into());
    }
    let mode = meta.permissions().mode() & 0o7777;
    if mode & 0o002 != 0 {
        return Err(format!("others may write it (mode {mode:04o})"));
    }
    Ok(())
}

/// The open orders of a settings file that names no number.
pub const OPEN_ORDERS: usize = 16;

/// The octets kept of one output when the settings file names no number.
pub const OUTPUT_OCTETS: usize = 256 << 10;

/// The most octets of one output a settings file may name: the daemon
/// holds that many in memory for each check that runs.
pub const OUTPUT_OCTETS_MOST: usize = 16 << 20;

/// The outputs kept at a time when the settings file names no number.
pub const KEPT_OUTPUTS: usize = 256;

/// The default path: `orders.toml` in slot's configuration directory.
pub fn default_path() -> PathBuf {
    crate::hostconfig::config_dir().join("orders.toml")
}

impl Settings {
    /// The first check that asks for a sandbox, as the key of its table.
    pub fn wants_sandbox(&self) -> Option<String> {
        self.repositories.iter().find_map(|(name, repository)| {
            let wants = repository.checks.iter().find(|(_, check)| check.sandbox);
            wants.map(|(check, _)| format!("repository.{name}.check.{check}"))
        })
    }

    /// Reads the settings file `path`.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        Self::parse(&text)
    }

    /// The settings the text of a settings file names.
    pub fn parse(text: &str) -> Result<Self, String> {
        let file: FileTable = toml::from_str(text).map_err(|e| e.to_string())?;
        let listen: SocketAddr = file
            .listen
            .parse()
            .map_err(|_| format!("listen: `{}` is no address and port", file.listen))?;
        if !listen.ip().is_loopback() {
            return Err(format!("listen: {listen} is no loopback address"));
        }
        absolute("certificate", &file.certificate)?;
        absolute("key", &file.key)?;
        absolute("client_ca", &file.client_ca)?;
        if !is_dns_name(&file.client_name) {
            let name = &file.client_name;
            return Err(format!("client_name: `{name}` is no DNS name"));
        }
        let open_orders = file.open_orders.unwrap_or(OPEN_ORDERS);
        if open_orders == 0 {
            return Err("open_orders: 0 takes no order".into());
        }
        let output_octets = file.output_octets.unwrap_or(OUTPUT_OCTETS);
        if output_octets == 0 {
            return Err("output_octets: 0 keeps no output".into());
        }
        if output_octets > OUTPUT_OCTETS_MOST {
            return Err(format!(
                "output_octets: {output_octets} is more than {OUTPUT_OCTETS_MOST}"
            ));
        }
        let kept_outputs = file.kept_outputs.unwrap_or(KEPT_OUTPUTS);
        if kept_outputs == 0 {
            return Err("kept_outputs: 0 keeps no output".into());
        }
        let mut repositories = BTreeMap::new();
        for (name, table) in file.repository {
            if !is_id(&name) {
                return Err(format!("repository `{name}`: {NAME_FORM}"));
            }
            absolute(&format!("repository.{name}.trees"), &table.trees)?;
            let mut checks = BTreeMap::new();
            for (check, table) in table.check {
                let at = format!("repository.{name}.check.{check}");
                if !is_id(&check) {
                    return Err(format!("{at}: {NAME_FORM}"));
                }
                checks.insert(check, table.check(&at)?);
            }
            let repository = Repository {
                trees: table.trees,
                checks,
            };
            repositories.insert(name, repository);
        }
        Ok(Self {
            listen,
            certificate: file.certificate,
            key: file.key,
            client_ca: file.client_ca,
            client_name: file.client_name,
            open_orders,
            output_octets,
            kept_outputs,
            repositories,
        })
    }
}

/// What a name of the settings must be to be named in an order.
const NAME_FORM: &str = "a name is 1 to 64 of a-z, 0-9 and -, not starting with -";

impl CheckTable {
    /// The check of the table at `at`.
    fn check(self, at: &str) -> Result<Check, String> {
        if self.argv.is_empty() || self.argv[0].is_empty() {
            return Err(format!("{at}.argv: names no program"));
        }
        if let Some(bad) = self.argv.iter().find(|a| a.contains('\0')) {
            return Err(format!("{at}.argv: `{}` has a NUL", bad.escape_default()));
        }
        if let Some(bad) = self.env.iter().find(|n| !is_variable(n)) {
            let bad = bad.escape_default();
            return Err(format!("{at}.env: `{bad}` is no name of a variable"));
        }
        let timeout_s = match &self.timeout {
            Some(t) => {
                let s = crate::run_limit::parse_duration(t);
                Some(s.map_err(|e| format!("{at}.timeout: {e}"))?)
            }
            None => None,
        };
        let needs = crate::devices::parse_needs(&self.needs);
        Ok(Check {
            argv: self.argv,
            sandbox: self.sandbox,
            env: self.env,
            timeout_s,
            priority: self.priority.unwrap_or_default(),
            needs: needs.map_err(|e| format!("{at}.needs: {e}"))?,
        })
    }
}

/// `path` of the key `key` must be absolute.
fn absolute(key: &str, path: &Path) -> Result<(), String> {
    if path.is_absolute() {
        return Ok(());
    }
    Err(format!("{key}: {} is no absolute path", path.display()))
}

/// Whether `name` can be the name of an environment variable.
fn is_variable(name: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0'])
}

/// Whether `name` is a DNS name: labels of letters, digits and `-`, at
/// most 253 octets, and no IP address.
fn is_dns_name(name: &str) -> bool {
    let label = |l: &str| {
        (1..=63).contains(&l.len())
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    name.len() <= 253 && name.split('.').all(label) && name.parse::<std::net::IpAddr>().is_err()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "listen = \"127.0.0.1:7412\"\ncertificate = \"/c/service.pem\"\n\
                        key = \"/c/service.key\"\nclient_ca = \"/c/ca.pem\"\n\
                        client_name = \"caller.test\"\n";

    #[test]
    fn a_settings_file_names_the_listener_and_the_checks_of_each_repository() {
        let text = format!(
            "{HEAD}\n[repository.app]\ntrees = \"/srv/trees/app\"\n\n\
             [repository.app.check.clippy]\nargv = [\"cargo\", \"clippy\"]\n\
             env = [\"PATH\", \"HOME\"]\ntimeout = \"45m\"\npriority = \"low\"\n\
             needs = [\"gpu\"]\nsandbox = true\n\n\
             [repository.app.check.unit]\nargv = [\"cargo\", \"test\"]\nsandbox = false\n"
        );
        let s = Settings::parse(&text).unwrap();
        assert_eq!(
            s.wants_sandbox().as_deref(),
            Some("repository.app.check.clippy")
        );
        assert_eq!(s.listen, "127.0.0.1:7412".parse().unwrap());
        assert_eq!(s.client_name, "caller.test");
        let app = &s.repositories["app"];
        assert_eq!(app.trees, Path::new("/srv/trees/app"));
        let clippy = &app.checks["clippy"];
        assert_eq!(clippy.argv, ["cargo", "clippy"]);
        assert_eq!(clippy.env, ["PATH", "HOME"]);
        assert_eq!(clippy.timeout_s, Some(45 * 60));
        assert_eq!(clippy.priority, Priority::Low);
        assert_eq!(clippy.needs, ["gpu"]);
        assert!(clippy.sandbox);
        // A check without them takes over no variable and has the job's
        // defaults.
        let unit = &app.checks["unit"];
        assert_eq!(unit.env, [""; 0]);
        assert_eq!((unit.timeout_s, unit.priority), (None, Priority::Normal));
        assert!(!unit.sandbox);
    }

    #[test]
    fn the_limits_of_the_outputs_have_defaults_and_keep_at_least_one() {
        let s = Settings::parse(HEAD).unwrap();
        assert_eq!((s.output_octets, s.kept_outputs), (256 << 10, 256));
        let named = format!("output_octets = 4096\nkept_outputs = 3\n{HEAD}");
        let s = Settings::parse(&named).unwrap();
        assert_eq!((s.output_octets, s.kept_outputs), (4096, 3));
        let most = format!("output_octets = {OUTPUT_OCTETS_MOST}\n{HEAD}");
        assert_eq!(Settings::parse(&most).unwrap().output_octets, 16 << 20);
        let refused = [
            ("output_octets = 0", "output_octets: 0 keeps no output"),
            ("output_octets = 16777217", "is more than 16777216"),
            ("output_octets = -1", "output_octets"),
            ("kept_outputs = 0", "kept_outputs: 0 keeps no output"),
        ];
        for (line, why) in refused {
            let said = Settings::parse(&format!("{line}\n{HEAD}")).unwrap_err();
            assert!(said.contains(why), "{line}: {said}");
        }
    }

    #[test]
    fn a_check_says_whether_it_needs_a_sandbox() {
        let check = |body: &str| {
            let text = format!(
                "{HEAD}[repository.app]\ntrees = \"/t\"\n[repository.app.check.unit]\n\
                 argv = [\"true\"]\n{body}"
            );
            Settings::parse(&text)
        };
        let why = check("").unwrap_err();
        assert!(why.contains("missing field `sandbox`"), "{why}");
        assert!(check("sandbox = \"yes\"\n").is_err());
        assert_eq!(check("sandbox = false\n").unwrap().wants_sandbox(), None);
        let wants = check("sandbox = true\n").unwrap().wants_sandbox();
        assert_eq!(wants.as_deref(), Some("repository.app.check.unit"));
    }

    #[test]
    fn a_file_others_may_write_is_not_the_owners_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("orders.toml");
        std::fs::write(&file, "").unwrap();
        let with = |mode: u32| {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            owners_alone(&std::fs::metadata(&file).unwrap())
        };
        for mode in [0o600, 0o640, 0o644, 0o664] {
            assert_eq!(with(mode), Ok(()), "{mode:o}");
        }
        for mode in [0o602, 0o646, 0o666] {
            let why = with(mode).unwrap_err();
            assert!(why.contains("others may write it"), "{mode:o}: {why}");
        }
        let why = owners_alone(&std::fs::metadata(d.path()).unwrap()).unwrap_err();
        assert!(why.contains("no regular file"), "{why}");
    }

    #[test]
    fn a_listener_off_this_machine_is_refused() {
        for listen in ["0.0.0.0:7412", "192.0.2.1:7412", "[::]:7412"] {
            let text = HEAD.replace("127.0.0.1:7412", listen);
            let why = Settings::parse(&text).unwrap_err();
            assert!(why.contains("no loopback address"), "{why}");
        }
        let text = HEAD.replace("127.0.0.1:7412", "[::1]:7412");
        assert!(Settings::parse(&text).is_ok());
        let text = HEAD.replace("127.0.0.1:7412", "localhost");
        let why = Settings::parse(&text).unwrap_err();
        assert!(why.contains("no address and port"), "{why}");
    }

    #[test]
    fn a_file_with_a_key_or_a_name_out_of_form_is_refused() {
        let unknown = format!("{HEAD}shell = true\n");
        assert!(Settings::parse(&unknown).is_err());
        let relative = HEAD.replace("/c/service.key", "service.key");
        let why = Settings::parse(&relative).unwrap_err();
        assert!(
            why.contains("key: service.key is no absolute path"),
            "{why}"
        );
        let address = HEAD.replace("caller.test", "127.0.0.1");
        assert!(Settings::parse(&address).is_err());
        let check = |name: &str, body: &str| {
            let text = format!(
                "{HEAD}[repository.app]\ntrees = \"/t\"\n[repository.app.check.{name}]\n{body}\n"
            );
            Settings::parse(&text)
        };
        let check = |name: &str, body: &str| check(name, &format!("sandbox = false\n{body}"));
        assert!(check("unit", "argv = [\"true\"]").is_ok());
        // A name that no order could carry.
        assert!(check("Unit", "argv = [\"true\"]").is_err());
        assert!(check("unit", "argv = []").is_err());
        assert!(check("unit", "argv = [\"true\"]\nenv = [\"A=b\"]").is_err());
        assert!(check("unit", "argv = [\"true\"]\ntimeout = \"soon\"").is_err());
        assert!(check("unit", "argv = [\"true\"]\nshell = \"true\"").is_err());
    }
}

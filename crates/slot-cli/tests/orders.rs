//! Orders from a program: a caller that can only open a TLS connection and
//! send and receive octets orders a named check by an id of its own, a
//! tree and the full commit, and reads the result with the job.
//!
//! An order and its answer are one JSON object on one line each. The answer
//! to the order of a check is its result, given when the check ended; while
//! it runs, the same order and the question about its id read `running`.
//! The lines of the orders are written here by hand, as such a caller
//! writes them.
//!
//! The daemon reads the settings of the service from the file
//! `SLOT_ORDERS_FILE` names: the listener, its certificates, the name a
//! caller's certificate carries, and for a repository the folder of its
//! trees and the command of each named check with the variables it takes
//! over from the daemon's environment.
//!
//! The certificates of a test are made new for it, in its own directory.
//!
//! The settings of a test name port 0 for the listener: the system gives
//! the service a free port, and the test reads the address from the line
//! its daemon says (`slot: orders: listening on <address>`).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

const SLOT: &str = env!("CARGO_BIN_EXE_slot");

/// The longest a test waits for one thing to happen.
const WAIT: Duration = Duration::from_secs(10);

/// The DNS name the caller's certificate carries and the settings ask for.
const CALLER: &str = "caller.orders.test";

/// The address of the service in the settings of a test: with port 0 the
/// system gives the listener a free port.
const LISTEN: &str = "127.0.0.1:0";

/// What the daemon says before the address its order listener has.
const LISTENING: &str = "slot: orders: listening on ";

/// The command of a check that notes its run in the file `runs`.
const NOTED: &str = r#"echo run >> "$d/runs""#;

/// A command that notes its run in the file `note`, then runs until the
/// file `go` is there or the test's directory is gone. The `sleep 0.01`
/// paces the loop; no assertion waits on it.
fn held(note: &str) -> String {
    format!(
        r#"echo run >> "$d/{note}"; until [ -e "$d/go" ] || [ ! -d "$d" ]; do sleep 0.01; done"#
    )
}

/// `script` with `$d` set to the test's directory `root`.
fn in_dir(root: &Path, script: &str) -> String {
    format!("d=\"{}\"; {script}", root.display())
}

/// The caller's side of TLS and the certificates of a test, made new for
/// it.
mod tls {
    use std::io::{self, Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, TcpStream};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use rcgen::{
        BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer,
        KeyPair, KeyUsagePurpose, SanType,
    };
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};

    /// The name in the certificate of the caller the settings do not name.
    pub const OTHER: &str = "other.test";

    /// The files of one test's certificates.
    pub struct Files {
        /// The authority that signed every certificate.
        pub ca: PathBuf,
        /// The service's certificate, for `127.0.0.1`.
        pub certificate: PathBuf,
        /// The service's key.
        pub key: PathBuf,
        /// The caller's certificate.
        pub caller_certificate: PathBuf,
        /// The caller's key.
        pub caller_key: PathBuf,
        /// A certificate of the same authority with the name [`OTHER`].
        pub other_certificate: PathBuf,
        /// Its key.
        pub other_key: PathBuf,
        /// A certificate of the same authority with a wildcard that stands
        /// for the caller's name.
        pub wildcard_certificate: PathBuf,
        /// Its key.
        pub wildcard_key: PathBuf,
        /// A certificate of the same authority with the caller's name and,
        /// beside it, that wildcard.
        pub beside_certificate: PathBuf,
        /// Its key.
        pub beside_key: PathBuf,
        /// A certificate of the same authority with the caller's name in
        /// capital letters.
        pub capital_certificate: PathBuf,
        /// Its key.
        pub capital_key: PathBuf,
        /// A certificate with the caller's name that another authority
        /// signed.
        pub foreign_certificate: PathBuf,
        /// Its key.
        pub foreign_key: PathBuf,
    }

    impl Files {
        /// The names of the files in `dir`; none is written.
        pub fn in_dir(dir: &Path) -> Self {
            Self {
                ca: dir.join("ca.pem"),
                certificate: dir.join("service.pem"),
                key: dir.join("service.key"),
                caller_certificate: dir.join("caller.pem"),
                caller_key: dir.join("caller.key"),
                other_certificate: dir.join("other.pem"),
                other_key: dir.join("other.key"),
                wildcard_certificate: dir.join("wildcard.pem"),
                wildcard_key: dir.join("wildcard.key"),
                beside_certificate: dir.join("beside.pem"),
                beside_key: dir.join("beside.key"),
                capital_certificate: dir.join("capital.pem"),
                capital_key: dir.join("capital.key"),
                foreign_certificate: dir.join("foreign.pem"),
                foreign_key: dir.join("foreign.key"),
            }
        }
    }

    /// What a caller has: octets out and octets in.
    pub trait Stream: Read + Write + Send {}

    impl<T: Read + Write + Send> Stream for T {}

    fn failed(e: impl std::fmt::Display) -> io::Error {
        io::Error::other(e.to_string())
    }

    /// Writes the key `pem` to `path`, for its owner alone.
    fn write_key(path: &Path, pem: &str) -> io::Result<()> {
        std::fs::write(path, pem)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    }

    /// Makes a certificate that `issuer` signs for `purpose`, with the names
    /// `names`, and writes it and its key to the two files.
    fn certificate(
        issuer: &Issuer<'_, KeyPair>,
        names: Vec<SanType>,
        purpose: ExtendedKeyUsagePurpose,
        files: (&Path, &Path),
    ) -> io::Result<()> {
        let key = KeyPair::generate().map_err(failed)?;
        let mut params = CertificateParams::new(Vec::<String>::new()).map_err(failed)?;
        params.subject_alt_names = names;
        params.extended_key_usages = vec![purpose];
        let certificate = params.signed_by(&key, issuer).map_err(failed)?;
        std::fs::write(files.0, certificate.pem())?;
        write_key(files.1, &key.serialize_pem())
    }

    /// Makes an authority, the service's certificate for `127.0.0.1`, the
    /// caller's with the DNS name `caller` and one with the name [`OTHER`],
    /// and writes them with their keys to `files`.
    pub fn generate(files: &Files, caller: &str) -> io::Result<()> {
        if let Some(dir) = files.ca.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let key = KeyPair::generate().map_err(failed)?;
        let mut authority = CertificateParams::new(Vec::<String>::new()).map_err(failed)?;
        authority.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        authority.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        authority
            .distinguished_name
            .push(DnType::CommonName, "the authority of a test");
        let signed = authority.self_signed(&key).map_err(failed)?;
        std::fs::write(&files.ca, signed.pem())?;
        let issuer = Issuer::new(authority, key);
        let dns = |name: &str| name.to_string().try_into().map(SanType::DnsName);
        certificate(
            &issuer,
            vec![SanType::IpAddress(Ipv4Addr::LOCALHOST.into())],
            ExtendedKeyUsagePurpose::ServerAuth,
            (&files.certificate, &files.key),
        )?;
        certificate(
            &issuer,
            vec![dns(caller).map_err(failed)?],
            ExtendedKeyUsagePurpose::ClientAuth,
            (&files.caller_certificate, &files.caller_key),
        )?;
        certificate(
            &issuer,
            vec![dns(OTHER).map_err(failed)?],
            ExtendedKeyUsagePurpose::ClientAuth,
            (&files.other_certificate, &files.other_key),
        )?;
        // A wildcard in the place of the first label of the caller's name.
        let rest = caller.split_once('.').map_or(caller, |(_, rest)| rest);
        let wildcard = format!("*.{rest}");
        certificate(
            &issuer,
            vec![dns(&wildcard).map_err(failed)?],
            ExtendedKeyUsagePurpose::ClientAuth,
            (&files.wildcard_certificate, &files.wildcard_key),
        )?;
        // The caller's name, and that wildcard beside it.
        let both = vec![
            dns(caller).map_err(failed)?,
            dns(&wildcard).map_err(failed)?,
        ];
        certificate(
            &issuer,
            both,
            ExtendedKeyUsagePurpose::ClientAuth,
            (&files.beside_certificate, &files.beside_key),
        )?;
        // The caller's name in capital letters.
        certificate(
            &issuer,
            vec![dns(&caller.to_ascii_uppercase()).map_err(failed)?],
            ExtendedKeyUsagePurpose::ClientAuth,
            (&files.capital_certificate, &files.capital_key),
        )?;
        // An authority the settings do not name signs the caller's name.
        let key = KeyPair::generate().map_err(failed)?;
        let mut foreign = CertificateParams::new(Vec::<String>::new()).map_err(failed)?;
        foreign.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        foreign.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        foreign
            .distinguished_name
            .push(DnType::CommonName, "another authority");
        let issuer = Issuer::new(foreign, key);
        certificate(
            &issuer,
            vec![dns(caller).map_err(failed)?],
            ExtendedKeyUsagePurpose::ClientAuth,
            (&files.foreign_certificate, &files.foreign_key),
        )
    }

    /// Opens a connection to `addr` as a caller with the certificate and
    /// the key of the two files, or with none: TLS 1.3, the service's
    /// certificate checked against the authority. A read that gets nothing
    /// for 30 s is an error.
    pub fn connect_as(
        addr: SocketAddr,
        files: &Files,
        own: Option<(&Path, &Path)>,
    ) -> io::Result<Box<dyn Stream>> {
        let provider = slot::orders::tls::provider();
        let mut roots = rustls::RootCertStore::empty();
        for authority in CertificateDer::pem_file_iter(&files.ca).map_err(failed)? {
            roots.add(authority.map_err(failed)?).map_err(failed)?;
        }
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(failed)?
            .with_root_certificates(roots);
        let config = match own {
            Some((certificate, key)) => {
                let chain = CertificateDer::pem_file_iter(certificate).map_err(failed)?;
                let chain = chain.collect::<Result<Vec<_>, _>>().map_err(failed)?;
                let key = PrivateKeyDer::from_pem_file(key).map_err(failed)?;
                config.with_client_auth_cert(chain, key).map_err(failed)?
            }
            None => config.with_no_client_auth(),
        };
        let name = ServerName::IpAddress(addr.ip().into());
        let connection = rustls::ClientConnection::new(Arc::new(config), name);
        let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
        tcp.set_read_timeout(Some(Duration::from_secs(30)))?;
        let stream = rustls::StreamOwned::new(connection.map_err(failed)?, tcp);
        Ok(Box::new(stream))
    }

    /// Opens a connection to `addr` as the caller the settings name.
    pub fn connect(addr: SocketAddr, files: &Files) -> io::Result<Box<dyn Stream>> {
        let own = (&*files.caller_certificate, &*files.caller_key);
        connect_as(addr, files, Some(own))
    }
}

/// The line of the order for a check.
fn check(id: &str, tree: &str, commit: &str, name: &str) -> String {
    let head = format!(r#"{{"version":1,"order":"check","id":"{id}","tree":"{tree}","#);
    let rest = format!(r#""commit":"{commit}","name":"{name}"}}"#);
    format!("{head}{rest}\n")
}

/// The line of the order that asks what became of an id.
fn look(id: &str) -> String {
    format!(r#"{{"version":1,"order":"look","id":"{id}"}}"#) + "\n"
}

/// The JSON object of a line of the service.
fn parsed(line: &str) -> Value {
    match serde_json::from_str(line) {
        Ok(object) => object,
        Err(e) => panic!("no JSON object in {line:?}: {e}"),
    }
}

/// The job a line of the service names.
fn job_of(line: &str) -> i64 {
    let job = parsed(line)["job"].as_i64();
    job.unwrap_or_else(|| panic!("no job in {line:?}"))
}

/// The state a line of the service names; empty without one.
fn state_of(line: &str) -> String {
    let answer = parsed(line);
    answer["state"].as_str().unwrap_or_default().to_string()
}

/// What the service answers while the check of the order `id` has not
/// ended. `order` is the order of the line it answers.
fn running(order: &str, id: &str, job: i64) -> Value {
    serde_json::json!({
        "version": 1,
        "service": "slot",
        "ok": true,
        "order": order,
        "id": id,
        "state": "running",
        "job": job,
    })
}

/// What the service answers when the check of the order `id` ended: the
/// job, the commit, the changed files at the start and at the end, and the
/// exit code.
fn ended(order: &str, id: &str, job: i64, commit: &str, start: u32, end: u32, exit: i32) -> Value {
    serde_json::json!({
        "version": 1,
        "service": "slot",
        "ok": true,
        "order": order,
        "id": id,
        "state": "ended",
        "job": job,
        "commit": commit,
        "changed_at_start": start,
        "changed_at_end": end,
        "exit": exit,
    })
}

/// What the service answers for an order that was saved and did not end,
/// when nothing works on it.
fn interrupted(order: &str, id: &str, job: i64) -> Value {
    serde_json::json!({
        "version": 1,
        "service": "slot",
        "ok": true,
        "order": order,
        "id": id,
        "state": "interrupted",
        "job": job,
    })
}

/// The refusal `refusal` of the order `order` with the id `id`: its name
/// and nothing else.
fn refused(order: &str, id: &str, refusal: &str) -> Value {
    serde_json::json!({
        "version": 1,
        "service": "slot",
        "ok": false,
        "order": order,
        "id": id,
        "refusal": refusal,
    })
}

/// One connection of a caller.
struct Caller {
    stream: Box<dyn tls::Stream>,
    /// Octets read after the last line.
    pending: Vec<u8>,
}

impl Caller {
    /// Sends the line of an order and reads nothing.
    fn send(&mut self, order: &str) {
        self.stream.write_all(order.as_bytes()).unwrap();
        self.stream.flush().unwrap();
    }

    /// The next line of the service, with its line feed.
    fn line(&mut self) -> String {
        loop {
            if let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
                let rest = self.pending.split_off(end + 1);
                let line = std::mem::replace(&mut self.pending, rest);
                return String::from_utf8(line).expect("UTF-8 from the service");
            }
            let mut buf = [0u8; 1024];
            let n = self.stream.read(&mut buf).expect("read a line");
            assert!(
                n > 0,
                "the service closed before the end of a line: {:?}",
                String::from_utf8_lossy(&self.pending)
            );
            self.pending.extend_from_slice(&buf[..n]);
        }
    }

    /// Sends the line of an order and reads the one answer to it.
    fn ask(&mut self, order: &str) -> String {
        self.send(order);
        self.line()
    }
}

/// A repository with two commits and its linked work tree `t1` in the
/// folder `trees` of `root`, which holds the second: the first commit and
/// the second.
fn tree(root: &Path) -> (String, String) {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "1\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-q", "-m", "one"]);
    let parent = git(&repo, &["rev-parse", "HEAD"]);
    std::fs::write(repo.join("a.txt"), "2\n").unwrap();
    git(&repo, &["commit", "-q", "-a", "-m", "two"]);
    let commit = git(&repo, &["rev-parse", "HEAD"]);
    let trees = root.join("trees");
    std::fs::create_dir_all(&trees).unwrap();
    let t1 = trees.join("t1");
    let t1 = t1.to_str().unwrap();
    git(&repo, &["worktree", "add", "-q", "--detach", t1, "HEAD"]);
    (parent, commit)
}

/// The trimmed output of `git args…` in `dir`.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args([
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A variable of the daemon's environment that every check takes over.
const TAKEN: &str = "SLOT_TEST_TAKEN";

/// A variable of the daemon's environment that no check takes over.
const NOT_TAKEN: &str = "SLOT_TEST_NOT_TAKEN";

/// The settings of the service: its listener at `listen`, its certificates
/// and the name of the caller, and the repository `demo` with the folder of
/// its trees and its checks, each a name and a shell command. A check takes
/// over `PATH` and [`TAKEN`] from the daemon's environment and says that it
/// runs without a sandbox, unless the lines of the options for it name its
/// variables or its sandbox.
fn settings(
    root: &Path,
    listen: &str,
    files: &tls::Files,
    checks: &[(&str, &str)],
    options: &Options,
) -> String {
    let service = format!(
        "listen = \"{listen}\"\ncertificate = \"{}\"\nkey = \"{}\"\nclient_ca = \"{}\"\n\
         client_name = \"{CALLER}\"\n\n[repository.demo]\ntrees = \"{}\"\n",
        files.certificate.display(),
        files.key.display(),
        files.ca.display(),
        root.join("trees").display()
    );
    let checks: Vec<String> = checks
        .iter()
        .map(|(name, script)| {
            // `program:<name>` is a command of one word, started as it is.
            let argv = match script.strip_prefix("program:") {
                Some(program) => format!("[{program:?}]"),
                None => format!("[\"sh\", \"-c\", {:?}]", in_dir(root, script)),
            };
            let more = options
                .check_lines
                .iter()
                .filter(|(check, _)| check == name);
            let mut more: String = more.map(|(_, lines)| lines.as_str()).collect();
            // A check runs without a sandbox unless its lines say otherwise.
            if !more.contains("sandbox") {
                more.push_str("sandbox = false\n");
            }
            // And it takes over `PATH` and [`TAKEN`] unless they name its
            // variables.
            let env = if more.contains("env =") {
                String::new()
            } else {
                format!("env = [\"PATH\", \"{TAKEN}\"]\n")
            };
            format!("\n[repository.demo.check.{name}]\nargv = {argv}\n{env}{more}")
        })
        .collect();
    let last = options.last.replace("{root}", &root.to_string_lossy());
    options.first.clone() + &service + &checks.concat() + &last
}

/// What a test changes in the start of its daemon.
#[derive(Default, Clone)]
struct Options {
    /// Lines of the settings before the first table.
    first: String,
    /// More lines of the table of a check, by its name.
    check_lines: Vec<(String, String)>,
    /// Lines of the settings behind the last table; `{root}` in them is
    /// the test's directory.
    last: String,
    /// The open files the daemon may have.
    open_files: Option<u32>,
    /// Variables of the daemon's environment; `None` takes one away, and
    /// `{root}` in a value is the test's directory.
    env: Vec<(String, Option<String>)>,
    /// More arguments of `slot serve`.
    args: Vec<String>,
    /// Where the daemon's web view listens; `None` is a daemon without it.
    http: Option<SocketAddr>,
}

impl Options {
    /// Settings that begin with `lines`.
    fn first(lines: &str) -> Self {
        Self {
            first: lines.to_string(),
            ..Self::default()
        }
    }

    /// With the variable `name` in the daemon's environment.
    fn env(mut self, name: &str, value: &str) -> Self {
        self.env.push((name.to_string(), Some(value.to_string())));
        self
    }

    /// Without the variable `name` in the daemon's environment.
    fn without(mut self, name: &str) -> Self {
        self.env.push((name.to_string(), None));
        self
    }

    /// With `lines` in the table of the check `name`.
    fn check(mut self, name: &str, lines: &str) -> Self {
        self.check_lines.push((name.to_string(), lines.to_string()));
        self
    }

    /// With `lines` behind the last table of the settings.
    fn last(mut self, lines: &str) -> Self {
        self.last.push_str(lines);
        self
    }

    /// With one more argument of `slot serve`.
    fn arg(mut self, arg: &str) -> Self {
        self.args.push(arg.to_string());
        self
    }

    /// With the daemon's web view, on a port of this machine that is free.
    fn web(mut self) -> Self {
        let bind = TcpListener::bind("127.0.0.1:0").unwrap();
        self.http = Some(bind.local_addr().unwrap());
        self
    }
}

/// A program named `git` for the daemon of a test. It notes the directory,
/// the arguments and the environment of each call in the file `git-calls`.
/// While the file `git-stall` names one of its arguments, and its directory
/// ends as the file `git-stall-in` says, it notes its process in the file
/// `git-stalled` and waits. Then it becomes git. The `sleep 0.01` paces the
/// loop; no assertion waits on it.
const GIT: &str = r#"#!/bin/sh
d='ROOT'
printf '%s\t%s\t%s\n' "$PWD" "$*" "$(env | tr '\n' ' ')" >> "$d/git-calls"
if [ -e "$d/git-stall" ]; then
  word=$(cat "$d/git-stall")
  within=$(cat "$d/git-stall-in" 2>/dev/null)
  case "$PWD" in
    *"$within")
      case " $* " in
        *" $word "*)
          echo $$ >> "$d/git-stalled"
          while [ -e "$d/git-stall" ] && [ -d "$d" ]; do sleep 0.01; done ;;
      esac ;;
  esac
fi
exec 'REAL' "$@"
"#;

/// Puts [`GIT`] first on the `PATH` of the daemon of the test in `root`.
fn wrap_git(root: &Path) {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut found = std::env::split_paths(&path).map(|dir| dir.join("git"));
    let real = found.find(|git| git.is_file()).expect("git on PATH");
    let script = GIT
        .replace("ROOT", root.to_str().unwrap())
        .replace("REAL", real.to_str().unwrap());
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("git"), script).unwrap();
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(bin.join("git"), mode).unwrap();
}

/// Starts `slot serve` in the test's directory `root`, with the settings of
/// the service there. The directory `bin` of the test comes first on the
/// daemon's `PATH`. With a limit of open files, a shell sets the limit and
/// then becomes the daemon.
fn serve_with(root: &Path, options: &Options) -> Child {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("daemon.log"))
        .unwrap();
    let mut daemon = match options.open_files {
        Some(limit) => {
            let mut shell = Command::new("sh");
            let script = format!("ulimit -n {limit} && exec \"$0\" \"$@\"");
            shell.arg("-c").arg(script).arg(SLOT);
            shell
        }
        None => Command::new(SLOT),
    };
    let own = std::env::var_os("PATH").unwrap_or_default();
    let own = std::env::split_paths(&own).filter(|dir| dir.is_absolute());
    let path: Vec<PathBuf> = std::iter::once(root.join("bin")).chain(own).collect();
    let http = match options.http {
        Some(addr) => addr.to_string(),
        None => "off".to_string(),
    };
    daemon
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("SLOT_CLUSTER_FILE", "off")
        .env("SLOT_ORDERS_FILE", root.join("orders.toml"))
        .env(TAKEN, "taken")
        .env(NOT_TAKEN, "not taken")
        .args(["serve", "--http", http.as_str(), "--cpu-quota", "false"])
        .args(["--tokens", "2"])
        .args(["--cpu-weight", "0", "--evict-below", "0"])
        .args(["--call-headroom", "0", "--sccache-watch", "false"])
        .args(["--min-free-disk", "0", "--min-free-memory", "0"])
        .args(&options.args)
        .arg("--socket")
        .arg(root.join("sock"))
        .arg("--state-dir")
        .arg(root.join("state"))
        .env_remove("SLOT_JOB")
        .stdout(Stdio::null())
        .stderr(log);
    // `{root}` in a value is the test's directory.
    let dir = root.to_string_lossy();
    for (name, value) in &options.env {
        match value {
            Some(value) => daemon.env(name, value.replace("{root}", &dir)),
            None => daemon.env_remove(name),
        };
    }
    daemon.spawn().unwrap()
}

/// A daemon that takes orders for one repository and its tree `t1`.
struct Service {
    daemon: Child,
    dir: tempfile::TempDir,
    /// The length of the daemon's log when the daemon that runs now was
    /// started or told to reload: what it says stands behind that.
    said_from: AtomicUsize,
    tls: tls::Files,
    /// The commit `t1` holds.
    commit: String,
    /// The commit before it.
    parent: String,
    /// How its daemon is started, each time.
    options: Options,
}

impl Service {
    /// Starts a daemon whose settings name `checks`, each a name and a
    /// shell command, for the repository of `t1`, and waits for its
    /// listener.
    fn start(checks: &[(&str, &str)]) -> Self {
        let s = Self::start_after(checks, |_| {});
        s.ready();
        s
    }

    /// Starts such a daemon after `arrange` changed the files of the
    /// certificates, and waits for its socket alone.
    fn start_after(checks: &[(&str, &str)], arrange: impl FnOnce(&tls::Files)) -> Self {
        Self::start_with(checks, Options::default(), |_, files| arrange(files))
    }

    /// Starts such a daemon with [`GIT`] as its git, and waits for its
    /// listener.
    fn start_wrapped(checks: &[(&str, &str)], options: Options) -> Self {
        let s = Self::start_with(checks, options, |root, _| wrap_git(root));
        s.ready();
        s
    }

    /// Starts such a daemon as `options` say, after `arrange` changed the
    /// test's directory and the files of the certificates, and waits for
    /// its socket alone.
    fn start_with(
        checks: &[(&str, &str)],
        options: Options,
        arrange: impl FnOnce(&Path, &tls::Files),
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (parent, commit) = tree(&root);
        let files = tls::Files::in_dir(&root.join("tls"));
        tls::generate(&files, CALLER).expect("the test's certificates");
        let text = settings(&root, LISTEN, &files, checks, &options);
        std::fs::write(root.join("orders.toml"), text).unwrap();
        arrange(&root, &files);
        let daemon = serve_with(&root, &options);
        let s = Self {
            daemon,
            dir,
            said_from: AtomicUsize::new(0),
            tls: files,
            commit,
            parent,
            options,
        };
        // The daemon takes a connection at its socket: `bind` makes the
        // file of the socket, and `listen` is a call of its own after it.
        s.until("the daemon's socket", || {
            UnixStream::connect(s.socket()).is_ok()
        });
        s
    }

    /// Makes [`GIT`] wait in each call that has the argument `word`, in a
    /// directory that ends with `within`.
    fn stall_git(&self, word: &str, within: &str) {
        std::fs::write(self.root().join("git-stall-in"), within).unwrap();
        std::fs::write(self.root().join("git-stall"), word).unwrap();
    }

    /// Lets every call of [`GIT`] go on.
    fn release_git(&self) {
        let _ = std::fs::remove_file(self.root().join("git-stall"));
    }

    /// The calls [`GIT`] noted: the directory, the arguments and the
    /// environment of each.
    fn git_calls(&self) -> Vec<(String, String, String)> {
        let noted = std::fs::read_to_string(self.root().join("git-calls"));
        let noted = noted.unwrap_or_default();
        let calls = noted.lines().filter_map(|line| {
            let mut parts = line.splitn(3, '\t').map(str::to_string);
            Some((parts.next()?, parts.next()?, parts.next()?))
        });
        calls.collect()
    }

    /// A second tree `t2` of the repository, at the commit of `t1`.
    fn second_tree(&self) {
        self.tree_named("t2");
    }

    /// One more tree `name` of the repository, at the commit of `t1`.
    fn tree_named(&self, name: &str) {
        let tree = self.root().join("trees").join(name);
        let args = [
            "worktree",
            "add",
            "-q",
            "--detach",
            tree.to_str().unwrap(),
            "HEAD",
        ];
        git(&self.root().join("repo"), &args);
    }

    /// One more commit of the repository, with what `change` does in its
    /// directory, and the tree `name` that holds it: the commit.
    fn tree_with(&self, name: &str, change: impl FnOnce(&Path)) -> String {
        let repo = self.root().join("repo");
        change(&repo);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", name]);
        self.tree_named(name);
        git(&repo, &["rev-parse", "HEAD"])
    }

    /// The arguments of each call [`SANDBOX`] noted from the copy of a
    /// commit.
    fn sandbox_calls(&self) -> Vec<String> {
        let noted = std::fs::read_to_string(self.root().join("sandbox-calls"));
        let noted = noted.unwrap_or_default();
        let calls = noted.lines().filter_map(|line| {
            let (dir, arguments) = line.split_once('\t')?;
            dir.ends_with("/copy").then(|| arguments.to_string())
        });
        calls.collect()
    }

    /// The processes [`GIT`] noted as waiting that are there.
    fn stalled(&self) -> usize {
        let noted = std::fs::read_to_string(self.root().join("git-stalled"));
        let noted = noted.unwrap_or_default();
        let there = noted.lines().filter(|pid| {
            let mut alive = Command::new("kill");
            alive.args(["-0", *pid]).stderr(Stdio::null());
            alive.status().unwrap().success()
        });
        there.count()
    }

    /// Starts a daemon again after the one before ended, with the same
    /// state directory and settings. Its service listens at an address of
    /// its own.
    fn start_again(&mut self) {
        let _ = std::fs::remove_file(self.socket());
        self.mark();
        self.daemon = serve_with(&self.root(), &self.options);
        self.ready();
    }

    /// Waits until `child` ended by itself, at most [`WAIT`].
    fn exit_of(&self, what: &str, child: &mut Child) -> std::process::ExitStatus {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "{what} within {WAIT:?}:\n{}",
                self.log()
            );
            // The poll interval of a bounded wait.
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The daemon said `why` its settings do not load: it takes no order
    /// and names no address of a listener, and its pool takes jobs.
    fn assert_no_order_is_taken(&self, why: &str) {
        self.until("the daemon to say why", || self.log().contains(why));
        assert!(self.log().contains("no order is taken"), "{}", self.log());
        let said = self.log();
        assert!(!said.contains(LISTENING), "a listener:\n{said}");
        let mut job = self.job(r#"echo run >> "$d/job""#);
        assert!(self.exit_of("a job of the pool", &mut job).success());
        assert_eq!(self.lines("job"), 1);
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn socket(&self) -> PathBuf {
        self.root().join("sock")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root().join("daemon.log")).unwrap_or_default()
    }

    /// From here on [`Service::said`] is what the daemon says after this
    /// call.
    fn mark(&self) {
        self.said_from.store(self.log().len(), Ordering::SeqCst);
    }

    /// What the daemon that runs now said: its log from its start, or from
    /// the reload that puts the next process in its place.
    fn said(&self) -> String {
        let log = self.log();
        let from = self.said_from.load(Ordering::SeqCst);
        log.get(from..).unwrap_or_default().to_string()
    }

    /// The address the daemon that runs now says its order listener has;
    /// `None` before it said so. Whole lines alone are read: the daemon may
    /// be writing its last one.
    fn listening(&self) -> Option<SocketAddr> {
        let said = self.said();
        let (whole, _) = said.rsplit_once('\n')?;
        let mut lines = whole.lines().rev();
        let addr = lines.find_map(|l| l.strip_prefix(LISTENING))?;
        addr.parse().ok()
    }

    /// Where the service listens, as its daemon said.
    fn addr(&self) -> SocketAddr {
        let said = self.listening();
        said.expect("the daemon said where its order listener is")
    }

    /// Polls `ok` until it holds, at most [`WAIT`].
    fn until(&self, what: &str, ok: impl Fn() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !ok() {
            assert!(
                Instant::now() < deadline,
                "{what} within {WAIT:?}:\n{}",
                self.log()
            );
            // The poll interval of a bounded wait.
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits for the daemon's socket and until the daemon says where the
    /// service listens: the listener is bound then, at an address the
    /// system gave to this daemon alone.
    fn ready(&self) {
        self.until("the daemon's socket", || self.socket().exists());
        self.until("the listener for orders", || self.listening().is_some());
    }

    /// Kills the daemon outright, then starts one with the same state
    /// directory and settings.
    fn kill_and_start_again(&mut self) {
        self.daemon.kill().unwrap();
        self.daemon.wait().unwrap();
        self.start_again();
    }

    /// Tells the daemon to stop: it takes no job from then on and ends when
    /// its jobs have ended.
    fn stop(&self) {
        let pid = self.daemon.id().to_string();
        let status = Command::new("kill").arg("-TERM").arg(&pid).status();
        assert!(status.unwrap().success(), "kill -TERM {pid}");
    }

    /// Tells the daemon to reload: it hands its jobs to a process that
    /// takes its place. The service of that process listens at an address
    /// of its own, which [`Service::await_next`] waits for.
    fn reload(&self) {
        self.mark();
        let pid = self.daemon.id().to_string();
        let status = Command::new("kill").arg("-HUP").arg(&pid).status();
        assert!(status.unwrap().success(), "kill -HUP {pid}");
    }

    /// Waits until the process that takes the daemon's place said so and
    /// listens for orders.
    fn await_next(&self) {
        self.until("the next process", || self.said().contains("took over"));
        self.ready();
    }

    /// Waits until the daemon ended by itself.
    fn await_end(&mut self) {
        let deadline = Instant::now() + WAIT;
        while self.daemon.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "the daemon to end within {WAIT:?}:\n{}",
                self.log()
            );
            // The poll interval of a bounded wait.
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Opens a connection as the caller.
    fn caller(&self) -> Caller {
        let stream = tls::connect(self.addr(), &self.tls).expect("TLS to the service");
        Caller {
            stream,
            pending: Vec::new(),
        }
    }

    /// The answer to the line `order`, on a connection of its own that ends
    /// after it.
    fn ask(&self, order: &str) -> String {
        self.caller().ask(order)
    }

    /// Waits until the question about the id `id` reads the state `state`.
    fn await_state(&self, id: &str, state: &str) {
        let what = format!("the state `{state}` of {id}");
        self.until(&what, || state_of(&self.ask(&look(id))) == state);
    }

    /// A job of the pool that runs `script`, sent through the daemon's
    /// socket as `slot <command…>` sends it.
    fn job(&self, script: &str) -> Child {
        Command::new(SLOT)
            .args(["sh", "-c", &in_dir(&self.root(), script)])
            .env("SLOT_SOCKET", self.socket())
            .env_remove("SLOT_JOB")
            .env_remove("SLOT_HOST")
            // A node the caller of the tests named and the mark of its
            // route are not a test's: a client with a node named and no
            // `SLOT_HOST` runs nothing.
            .env_remove("SLOT_NODE")
            .env_remove("SLOT_PLACED")
            .current_dir(self.root())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// The lines of the daemon's job log: one for each job that ended.
    fn job_log(&self) -> Vec<Value> {
        let log = self.root().join("state").join("jobs.jsonl");
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|job| job.get("argv").is_some())
            .collect()
    }

    /// What the daemon's web view answers to `GET path`, as JSON; `None`
    /// without such an answer.
    fn web(&self, path: &str) -> Option<Value> {
        let addr = self.options.http?;
        let timeout = Duration::from_secs(5);
        let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
        stream.set_read_timeout(Some(timeout)).ok()?;
        stream.set_write_timeout(Some(timeout)).ok()?;
        let get = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(get.as_bytes()).ok()?;
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).ok()?;
        let answer = String::from_utf8_lossy(&answer);
        let (head, body) = answer.split_once("\r\n\r\n")?;
        if !head.starts_with("HTTP/1.1 200 ") {
            return None;
        }
        serde_json::from_str(body).ok()
    }

    /// The open files the daemon may have: the limit in force, and the one
    /// it may raise that to.
    fn open_files(&self) -> (u64, u64) {
        let limits = format!("/proc/{}/limits", self.daemon.id());
        let limits = std::fs::read_to_string(limits).unwrap();
        let line = limits.lines().find(|l| l.starts_with("Max open files"));
        let mut numbers = line.unwrap().split_whitespace().skip(3);
        let mut number = || numbers.next().unwrap().parse::<u64>().unwrap();
        (number(), number())
    }

    /// Sets the open files the running daemon may have from now on, with
    /// the program `prlimit`.
    fn limit_open_files(&self, soft: u64, hard: u64) {
        let pid = self.daemon.id().to_string();
        let limit = format!("--nofile={soft}:{hard}");
        let mut set = Command::new("prlimit");
        set.args(["--pid", &pid, &limit]);
        assert!(set.status().unwrap().success(), "prlimit {limit} of {pid}");
    }

    /// The lines of the file `name` in the test's directory; 0 without it.
    fn lines(&self, name: &str) -> usize {
        std::fs::read_to_string(self.root().join(name)).map_or(0, |t| t.lines().count())
    }

    /// Lets every held command of the test end.
    fn release(&self) {
        std::fs::write(self.root().join("go"), "").unwrap();
    }

    /// After a refusal: no command ran and no job was made, so the next
    /// order gets job 1, the first of a daemon with a new state directory.
    fn assert_nothing_ran(&self) {
        assert_eq!(self.lines("runs"), 0, "a command ran");
        assert!(self.job_log().is_empty(), "{:?}", self.job_log());
        let next = self.ask(&check("o-2", "t1", &self.commit, "noted"));
        let want = ended("check", "o-2", 1, &self.commit, 0, 0, 0);
        assert_eq!(parsed(&next), want, "{}", self.log());
        assert_eq!(self.lines("runs"), 1);
        assert_eq!(self.job_log().len(), 1);
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        // A command that is still held ends with this file, or with the
        // directory.
        let _ = std::fs::write(self.dir.path().join("go"), "");
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

#[test]
fn a_program_orders_a_check_and_reads_the_result_with_the_job() {
    // The command leaves one file in its working directory and ends with 7.
    let probe = format!("{NOTED}; echo x > left; exit 7");
    let s = Service::start(&[("probe", probe.as_str())]);
    let ask = check("o-1", "t1", &s.commit, "probe");
    let mut caller = s.caller();
    // The one answer to the order is the result: the job, the commit, no
    // changed file at the start and one at the end, and the exit code.
    let first = caller.ask(&ask);
    let job = job_of(&first);
    let want = ended("check", "o-1", job, &s.commit, 0, 1, 7);
    assert_eq!(parsed(&first), want, "{}", s.log());
    // The job is one of the pool's: the job log has it by then, with the
    // command of the check and its exit code.
    let logged = s.job_log();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert_eq!(logged[0]["id"].as_i64(), Some(job), "{logged:?}");
    assert_eq!(logged[0]["exit"].as_i64(), Some(7), "{logged:?}");
    assert_eq!(logged[0]["argv"][0].as_str(), Some("sh"), "{logged:?}");
    // The next order on the connection is the question about the id: it
    // reads the same result. An id that no order named is unknown.
    let looked = ended("look", "o-1", job, &s.commit, 0, 1, 7);
    assert_eq!(parsed(&caller.ask(&look("o-1"))), looked);
    let unknown = refused("look", "o-0", "id-unknown");
    assert_eq!(parsed(&caller.ask(&look("o-0"))), unknown);
    // The same order again reads the first answer, octet for octet, and
    // runs nothing.
    assert_eq!(caller.ask(&ask), first);
    assert_eq!(s.lines("runs"), 1);
}

#[test]
fn the_same_order_after_a_kill_of_the_caller_gives_the_same_job() {
    let script = held("runs");
    let s = Service::start(&[("held", script.as_str()), ("other", NOTED)]);
    let ask = check("o-1", "t1", &s.commit, "held");
    // A killed caller: its connection ends without a word while the check
    // runs.
    let mut first = s.caller();
    first.send(&ask);
    s.until("the check to start", || s.lines("runs") == 1);
    drop(first);
    // The same order then reads `running` with the job, and so does the
    // question about the id. The check runs on and no second one starts.
    let again = s.ask(&ask);
    let job = job_of(&again);
    let want = running("check", "o-1", job);
    assert_eq!(parsed(&again), want, "{}", s.log());
    let looked = running("look", "o-1", job);
    assert_eq!(parsed(&s.ask(&look("o-1"))), looked);
    // The same id with other content is refused, and the first order stands.
    let other = s.ask(&check("o-1", "t1", &s.commit, "other"));
    let want = refused("check", "o-1", "id-has-other-content");
    assert_eq!(parsed(&other), want);
    s.release();
    s.await_state("o-1", "ended");
    // The same order reads the result with the same job, each time the
    // same octets, after one run of the command.
    let last = s.ask(&ask);
    let want = ended("check", "o-1", job, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&last), want, "{}", s.log());
    assert_eq!(s.ask(&ask), last);
    assert_eq!(s.lines("runs"), 1);
    assert_eq!(s.job_log().len(), 1);
}

#[test]
fn the_same_order_after_a_kill_of_the_daemon_gives_the_same_job() {
    let script = held("runs");
    let mut s = Service::start(&[("held", script.as_str()), ("noted", NOTED)]);
    let ask = check("o-1", "t1", &s.commit, "held");
    let mut first = s.caller();
    first.send(&ask);
    s.until("the check to start", || s.lines("runs") == 1);
    let before = s.ask(&look("o-1"));
    let job = job_of(&before);
    let looked = running("look", "o-1", job);
    assert_eq!(parsed(&before), looked, "{}", s.log());
    s.kill_and_start_again();
    drop(first);
    // The command outlived its daemon. The daemon that starts reads the id
    // back: while that command lives the same order reads `running` with
    // the same job, and no second one starts.
    let again = s.ask(&ask);
    let want = running("check", "o-1", job);
    assert_eq!(parsed(&again), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
    // When it ended nothing works on the order, and the daemon starts
    // nothing by itself: the question reads `interrupted`, with the job.
    s.release();
    s.await_state("o-1", "interrupted");
    let looked = interrupted("look", "o-1", job);
    assert_eq!(parsed(&s.ask(&look("o-1"))), looked, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
    // The same order goes on: the check runs as the same job, and the
    // answer is its result.
    let last = s.ask(&ask);
    let want = ended("check", "o-1", job, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&last), want, "{}", s.log());
    assert_eq!(s.ask(&ask), last);
    assert_eq!(s.lines("runs"), 2);
    // The number stays that job's: the next order gets the next one.
    let next = s.ask(&check("o-2", "t1", &s.commit, "noted"));
    let want = ended("check", "o-2", job + 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&next), want, "{}", s.log());
    let logged = s.job_log();
    let jobs: Vec<i64> = logged.iter().filter_map(|j| j["id"].as_i64()).collect();
    assert_eq!(jobs, [job, job + 1], "{logged:?}");
}

#[test]
fn an_unknown_check_is_refused_by_name_and_nothing_runs() {
    let s = Service::start(&[("noted", NOTED)]);
    let ask = check("o-1", "t1", &s.commit, "absent");
    let refusal = s.ask(&ask);
    let want = refused("check", "o-1", "check-unknown");
    assert_eq!(parsed(&refusal), want, "{}", s.log());
    // The same order may be sent again and reads the same. The refusal is
    // not a lasting one: nothing is saved under the id.
    assert_eq!(s.ask(&ask), refusal);
    let unknown = refused("look", "o-1", "id-unknown");
    assert_eq!(parsed(&s.ask(&look("o-1"))), unknown);
    s.assert_nothing_ran();
}

#[test]
fn another_commit_than_the_tree_holds_is_refused_by_name_and_nothing_runs() {
    let s = Service::start(&[("noted", NOTED)]);
    // The commit before the one the tree holds: the repository has it, the
    // tree does not hold it.
    let ask = check("o-1", "t1", &s.parent, "noted");
    let refusal = s.ask(&ask);
    let want = refused("check", "o-1", "commit-not-held");
    assert_eq!(parsed(&refusal), want, "{}", s.log());
    // A lasting refusal: it is the first answer of the id, which the same
    // order reads again and the question about the id names.
    assert_eq!(s.ask(&ask), refusal);
    let looked = serde_json::json!({
        "version": 1,
        "service": "slot",
        "ok": true,
        "order": "look",
        "id": "o-1",
        "state": "refused",
        "refusal": "commit-not-held",
    });
    assert_eq!(parsed(&s.ask(&look("o-1"))), looked);
    s.assert_nothing_ran();
}

#[test]
fn a_pool_that_cannot_take_the_job_refuses_by_name_and_nothing_runs() {
    let mut s = Service::start(&[("noted", NOTED)]);
    // A job of the pool that runs until the test lets it go: a daemon that
    // is told to stop closes its socket, takes no job and waits for it.
    let mut job = s.job(&held("job"));
    s.until("the job to start", || s.lines("job") == 1);
    s.stop();
    s.until("the socket to go", || !s.socket().exists());
    let ask = check("o-1", "t1", &s.commit, "noted");
    let refusal = s.ask(&ask);
    let want = refused("check", "o-1", "pool-cannot-take");
    assert_eq!(parsed(&refusal), want, "{}", s.log());
    // The same order may be sent again and reads the same. The refusal is
    // not a lasting one: nothing is saved under the id.
    assert_eq!(s.ask(&ask), refusal);
    let unknown = refused("look", "o-1", "id-unknown");
    assert_eq!(parsed(&s.ask(&look("o-1"))), unknown);
    assert_eq!(s.lines("runs"), 0, "a command ran");
    // The daemon ends when the job did. Its job log has that job and none
    // for the check: nothing ran in the pool, and nothing outside it.
    s.release();
    assert!(job.wait().unwrap().success(), "{}", s.log());
    s.await_end();
    assert_eq!(s.lines("runs"), 0, "a command ran");
    assert_eq!(s.job_log().len(), 1, "{:?}", s.job_log());
}

#[test]
fn a_caller_without_the_certificate_the_settings_name_reads_no_line() {
    let s = Service::start(&[("noted", NOTED)]);
    let ask = check("o-1", "t1", &s.commit, "noted");
    // A certificate of the same authority with another name, and none.
    let other = (&*s.tls.other_certificate, &*s.tls.other_key);
    for own in [Some(other), None] {
        // The caller's side can look open until its first read: the order
        // is sent, and what comes back is the end of the connection.
        let read = tls::connect_as(s.addr(), &s.tls, own).and_then(|mut stream| {
            stream.write_all(ask.as_bytes())?;
            stream.flush()?;
            let mut read = Vec::new();
            stream.read_to_end(&mut read)?;
            Ok(read)
        });
        if let Ok(read) = read {
            assert!(read.is_empty(), "{:?}", String::from_utf8_lossy(&read));
        }
    }
    // The order was not read: its id is unknown, and nothing ran.
    let unknown = refused("look", "o-1", "id-unknown");
    assert_eq!(parsed(&s.ask(&look("o-1"))), unknown, "{}", s.log());
    s.assert_nothing_ran();
}

#[test]
fn a_key_file_that_others_may_read_leaves_the_listener_off() {
    let s = Service::start_after(&[("noted", NOTED)], |files| {
        let mode = std::fs::Permissions::from_mode(0o644);
        std::fs::set_permissions(&files.key, mode).unwrap();
    });
    s.assert_no_order_is_taken("others may read or write it");
}

#[test]
fn a_key_that_is_no_regular_file_leaves_the_listener_off() {
    // A pipe nobody writes to: reading it would not end.
    let s = Service::start_after(&[("noted", NOTED)], |files| {
        std::fs::remove_file(&files.key).unwrap();
        let made = Command::new("mkfifo").arg(&files.key).status();
        assert!(made.unwrap().success(), "mkfifo");
    });
    s.assert_no_order_is_taken("it is no regular file");
}

#[test]
fn a_check_has_the_variables_it_takes_over_and_no_other_of_the_daemon() {
    let s = Service::start(&[("env", r#"env > "$d/env""#)]);
    let answer = s.ask(&check("o-1", "t1", &s.commit, "env"));
    let want = ended("check", "o-1", job_of(&answer), &s.commit, 0, 0, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
    let env = std::fs::read_to_string(s.root().join("env")).unwrap();
    let has = |name: &str| env.lines().any(|l| l.starts_with(&format!("{name}=")));
    // The two names of its settings, with the daemon's values.
    assert!(env.lines().any(|l| l == format!("{TAKEN}=taken")), "{env}");
    assert!(has("PATH"), "{env}");
    // The daemon has these three, and the check has none of them.
    for name in [NOT_TAKEN, "SLOT_ORDERS_FILE", "SLOT_CLUSTER_FILE"] {
        assert!(!has(name), "{name} in:\n{env}");
    }
}

#[test]
fn a_tree_whose_settings_and_files_name_programs_starts_none_of_them() {
    let s = Service::start(&[("seen", r#"cat a.txt > "$d/seen""#)]);
    let root = s.root();
    let (repo, t1) = (root.join("repo"), root.join("trees").join("t1"));
    // A file of the commit names a filter for the files of the tree.
    std::fs::write(repo.join(".gitattributes"), "*.txt filter=trap\n").unwrap();
    git(&repo, &["add", ".gitattributes"]);
    git(&repo, &["commit", "-q", "-m", "three"]);
    git(&t1, &["checkout", "-q", "--detach", "main"]);
    let commit = git(&t1, &["rev-parse", "HEAD"]);
    // The settings of the tree's repository name a program for that
    // filter, one that watches the files, and a folder of hooks. Each is
    // the same program: it notes how it was started in the file `trapped`.
    let trapped = root.join("trapped");
    let trap = root.join("trap");
    let noted = format!("echo \"$0 $*\" >> \"{}\"", trapped.display());
    std::fs::write(&trap, format!("#!/bin/sh\n{noted}\nexec cat\n")).unwrap();
    std::fs::set_permissions(&trap, std::fs::Permissions::from_mode(0o755)).unwrap();
    let hooks = root.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    for hook in [
        "post-checkout",
        "post-index-change",
        "reference-transaction",
    ] {
        std::fs::copy(&trap, hooks.join(hook)).unwrap();
    }
    let trap = trap.to_str().unwrap();
    git(&repo, &["config", "core.fsmonitor", trap]);
    git(
        &repo,
        &["config", "core.hooksPath", hooks.to_str().unwrap()],
    );
    git(&repo, &["config", "filter.trap.clean", trap]);
    git(&repo, &["config", "filter.trap.smudge", trap]);
    git(&repo, &["config", "filter.trap.required", "true"]);
    // git with the tree's own settings starts them: a look at the tree's
    // files is enough.
    std::fs::write(t1.join("a.txt"), "2\n").unwrap();
    let looked = Command::new("git")
        .arg("-C")
        .arg(&t1)
        .arg("status")
        .output();
    assert!(looked.unwrap().status.success());
    assert!(s.lines("trapped") > 0, "git started no program of the tree");
    std::fs::remove_file(&trapped).unwrap();
    // The order: the daemon finds the tree, reads its commit and makes the
    // copy in which the check runs.
    let answer = s.ask(&check("o-1", "t1", &commit, "seen"));
    let want = ended("check", "o-1", job_of(&answer), &commit, 0, 0, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
    let started = std::fs::read_to_string(&trapped).unwrap_or_default();
    assert_eq!(started, "", "a program of the tree was started");
    // The check read the file of the commit.
    assert_eq!(std::fs::read_to_string(root.join("seen")).unwrap(), "2\n");
}

#[test]
fn an_order_beyond_the_open_orders_of_the_settings_is_refused_by_name() {
    let script = held("held");
    let checks = [("held", script.as_str()), ("noted", NOTED)];
    let s = Service::start_with(&checks, Options::first("open_orders = 2\n"), |_, _| {});
    s.ready();
    // Two orders whose callers went away: each is open until its check
    // ended, the second behind the first in their tree.
    for id in ["o-1", "o-2"] {
        let mut caller = s.caller();
        caller.send(&check(id, "t1", &s.commit, "held"));
        s.await_state(id, "running");
        drop(caller);
    }
    // A third is refused by name, and nothing is saved under its id.
    let third = check("o-3", "t1", &s.commit, "noted");
    let want = refused("check", "o-3", "pool-cannot-take");
    assert_eq!(parsed(&s.ask(&third)), want, "{}", s.log());
    let unknown = refused("look", "o-3", "id-unknown");
    assert_eq!(parsed(&s.ask(&look("o-3"))), unknown);
    // An order that is open is answered as before.
    let first = s.ask(&check("o-1", "t1", &s.commit, "held"));
    assert_eq!(state_of(&first), "running", "{}", s.log());
    // When the open orders ended, the same third order is taken.
    s.release();
    s.await_state("o-1", "ended");
    s.await_state("o-2", "ended");
    assert_eq!(state_of(&s.ask(&third)), "ended", "{}", s.log());
    assert_eq!(s.lines("held"), 2);
    assert_eq!(s.lines("runs"), 1);
}

/// The error number of Linux for a process that has no free file
/// descriptor (`EMFILE`).
const EMFILE: i32 = 24;

#[test]
fn a_connection_beyond_the_open_files_waits_at_the_socket() {
    // A daemon that may have 96 open files, and more connections to its
    // socket than that.
    let few = Options {
        open_files: Some(96),
        ..Options::default()
    };
    let mut s = Service::start_with(&[("noted", NOTED)], few, |_, _| {});
    let flood: Vec<UnixStream> = (0..160)
        .filter_map(|_| UnixStream::connect(s.socket()).ok())
        .collect();
    // Each of them is taken or waits; none finds the socket gone.
    assert_eq!(flood.len(), 160, "connections:\n{}", s.log());
    // The daemon says so with the text of the system for that error.
    let why = std::io::Error::from_raw_os_error(EMFILE).to_string();
    s.until("the daemon to meet its limit", || s.log().contains(&why));
    drop(flood);
    // The daemon is there and takes a job.
    let mut job = s.job(r#"echo run >> "$d/job""#);
    assert!(s.exit_of("a job of the pool", &mut job).success());
    assert_eq!(s.job_log().len(), 1, "{}", s.log());
    assert!(s.daemon.try_wait().unwrap().is_none(), "{}", s.log());
}

#[test]
fn a_certificate_of_another_authority_or_with_a_wildcard_reads_no_line() {
    let s = Service::start(&[("noted", NOTED)]);
    let ask = check("o-1", "t1", &s.commit, "noted");
    // The caller's name signed by an authority the settings do not name,
    // and a wildcard of the settings' authority that stands for the name.
    let foreign = (&*s.tls.foreign_certificate, &*s.tls.foreign_key);
    let wildcard = (&*s.tls.wildcard_certificate, &*s.tls.wildcard_key);
    for (what, own) in [("another authority", foreign), ("a wildcard", wildcard)] {
        let read = tls::connect_as(s.addr(), &s.tls, Some(own)).and_then(|mut stream| {
            stream.write_all(ask.as_bytes())?;
            stream.flush()?;
            let mut buf = [0u8; 256];
            let n = stream.read(&mut buf)?;
            Ok(buf[..n].to_vec())
        });
        if let Ok(read) = read {
            let read = String::from_utf8_lossy(&read);
            assert!(read.is_empty(), "{what} read {read:?}");
        }
        // The order was not read: its id is unknown.
        let unknown = refused("look", "o-1", "id-unknown");
        assert_eq!(parsed(&s.ask(&look("o-1"))), unknown, "{what}");
    }
    s.assert_nothing_ran();
}

/// What a caller with the certificate and the key of the two files `own`
/// reads first after it sent the line `order`: nothing when the handshake
/// failed or the service closed its connection unread.
fn read_as(s: &Service, own: (&Path, &Path), order: &str) -> String {
    let read = tls::connect_as(s.addr(), &s.tls, Some(own)).and_then(|mut stream| {
        stream.write_all(order.as_bytes())?;
        stream.flush()?;
        let mut buf = [0u8; 512];
        let n = stream.read(&mut buf)?;
        Ok(String::from_utf8_lossy(&buf[..n]).into_owned())
    });
    read.unwrap_or_default()
}

#[test]
fn a_certificate_with_a_wildcard_beside_the_right_name_reads_no_line() {
    let s = Service::start(&[("noted", NOTED)]);
    // The name the settings ask for, and beside it a wildcard that stands
    // for that name.
    let beside = (&*s.tls.beside_certificate, &*s.tls.beside_key);
    let read = read_as(&s, beside, &check("o-1", "t1", &s.commit, "noted"));
    assert!(read.is_empty(), "{read:?}");
    // The order was not read: its id is unknown.
    let unknown = refused("look", "o-1", "id-unknown");
    assert_eq!(parsed(&s.ask(&look("o-1"))), unknown, "{}", s.log());
    s.assert_nothing_ran();
}

#[test]
fn a_certificate_with_the_name_in_capital_letters_is_served() {
    // The settings name the caller in small letters.
    let s = Service::start(&[("noted", NOTED)]);
    let capital = (&*s.tls.capital_certificate, &*s.tls.capital_key);
    let read = read_as(&s, capital, &check("o-1", "t1", &s.commit, "noted"));
    let want = ended("check", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&read), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
}

#[test]
fn a_check_that_finds_the_files_a_killed_git_leaves_runs_in_a_copy_made_new() {
    let s = Service::start(&[("noted", NOTED)]);
    let first = s.ask(&check("o-1", "t1", &s.commit, "noted"));
    assert_eq!(state_of(&first), "ended", "{}", s.log());
    // What git leaves when it is killed while it writes the copy: the lock
    // of its index, and an index that is not whole.
    let own = s.root().join("state/orders-1/trees/t1/git");
    std::fs::write(own.join("index.lock"), "half").unwrap();
    std::fs::write(own.join("index"), "half").unwrap();
    let next = s.ask(&check("o-2", "t1", &s.commit, "noted"));
    let want = ended("check", "o-2", job_of(&first) + 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&next), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 2);
}

/// The command of a check that notes its run in the file `runs` and, in its
/// first run, makes [`GIT`] wait in the call that counts the changed files
/// after it.
const LAST: &str = r#"[ -e "$d/runs" ] || echo status > "$d/git-stall"; echo run >> "$d/runs""#;

#[test]
fn a_daemon_that_stops_ends_when_the_answer_of_a_check_is_saved() {
    let mut s = Service::start_wrapped(&[("last", LAST)], Options::default());
    let mut caller = s.caller();
    caller.send(&check("o-1", "t1", &s.commit, "last"));
    // The command ended, and the changed files after it are being counted.
    s.until("git to count the changed files", || {
        s.lines("git-stalled") == 1
    });
    s.stop();
    s.until("the daemon to say that it stops", || {
        s.log().contains("drain")
    });
    s.release_git();
    s.await_end();
    // The daemon that starts reads the result: the command ran once.
    s.start_again();
    let want = ended("look", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&s.ask(&look("o-1"))), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
}

/// The command of a check that notes its run in the file `runs`, runs
/// until the file `go` is there, and then makes [`GIT`] wait in the call
/// that counts the changed files after it. The `sleep 0.01` paces the
/// loop; no assertion waits on it.
const HELD_THEN_LAST: &str = r#"echo run >> "$d/runs"
until [ -e "$d/go" ] || [ ! -d "$d" ]; do sleep 0.01; done
echo status > "$d/git-stall""#;

#[test]
fn a_daemon_that_stops_ends_when_the_answer_of_a_handed_over_check_is_saved() {
    let checks = [("held", HELD_THEN_LAST)];
    let mut s = Service::start_wrapped(&checks, Options::default());
    let mut caller = s.caller();
    caller.send(&check("o-1", "t1", &s.commit, "held"));
    s.until("the check to start", || s.lines("runs") == 1);
    // The check goes over with its job to the process that takes the
    // daemon's place.
    s.reload();
    s.await_next();
    // Its command ends there, and the changed files after it are being
    // counted.
    s.release();
    s.until("git to count the changed files", || {
        s.lines("git-stalled") == 1
    });
    s.stop();
    // The job of the check has ended and its answer is not saved: the
    // daemon waits for that one order.
    s.until("the daemon to wait for the answer", || {
        s.log().contains("slot: draining, 1 job(s)")
    });
    s.release_git();
    s.await_end();
    // The daemon that starts reads the result: the command ran once.
    s.start_again();
    let want = ended("look", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&s.ask(&look("o-1"))), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
}

#[test]
fn the_same_order_after_a_kill_of_the_daemon_during_the_copy_gives_the_same_job() {
    let mut s = Service::start_wrapped(&[("noted", NOTED)], Options::default());
    let ask = check("o-1", "t1", &s.commit, "noted");
    s.stall_git("read-tree", "");
    let mut caller = s.caller();
    caller.send(&ask);
    s.until("git to make the copy", || s.lines("git-stalled") == 1);
    s.kill_and_start_again();
    // git of the daemon before still works on the copy: the order reads
    // `running`, and the same order starts nothing.
    let looked = running("look", "o-1", 1);
    assert_eq!(parsed(&s.ask(&look("o-1"))), looked, "{}", s.log());
    let again = running("check", "o-1", 1);
    assert_eq!(parsed(&s.ask(&ask)), again, "{}", s.log());
    assert_eq!(s.lines("runs"), 0);
    // When it ended nothing works on the order. The same order then runs
    // the check as the same job.
    s.release_git();
    s.await_state("o-1", "interrupted");
    let want = ended("check", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&s.ask(&ask)), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
}

#[test]
fn the_same_order_after_a_kill_of_the_daemon_while_its_job_is_queued_gives_the_same_job() {
    let mut s = Service::start(&[("noted", NOTED)]);
    // Two jobs hold the two slots of the pool.
    let (a, b) = (held("held-a"), held("held-b"));
    let mut jobs = [s.job(&a), s.job(&b)];
    s.until("the two jobs to run", || {
        s.lines("held-a") == 1 && s.lines("held-b") == 1
    });
    let ask = check("o-1", "t1", &s.commit, "noted");
    let mut caller = s.caller();
    caller.send(&ask);
    s.await_state("o-1", "running");
    let job = job_of(&s.ask(&look("o-1")));
    assert_eq!(s.lines("runs"), 0);
    // The daemon is killed, and with it the two clients of the jobs.
    s.daemon.kill().unwrap();
    s.daemon.wait().unwrap();
    for job in &mut jobs {
        let _ = job.kill();
        let _ = job.wait();
    }
    s.start_again();
    let looked = interrupted("look", "o-1", job);
    assert_eq!(parsed(&s.ask(&look("o-1"))), looked, "{}", s.log());
    assert_eq!(s.lines("runs"), 0);
    // The same order runs the check as the same job.
    let want = ended("check", "o-1", job, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&s.ask(&ask)), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
}

#[test]
fn the_same_order_after_a_kill_of_the_daemon_before_the_answer_is_saved_gives_the_same_job() {
    let mut s = Service::start_wrapped(&[("last", LAST)], Options::default());
    let ask = check("o-1", "t1", &s.commit, "last");
    let mut caller = s.caller();
    caller.send(&ask);
    s.until("git to count the changed files", || {
        s.lines("git-stalled") == 1
    });
    s.kill_and_start_again();
    s.release_git();
    // Nothing was saved but the row: the question reads `interrupted`, and
    // the same order runs the check again from its start, as the same job.
    s.await_state("o-1", "interrupted");
    let looked = interrupted("look", "o-1", 1);
    assert_eq!(parsed(&s.ask(&look("o-1"))), looked, "{}", s.log());
    let want = ended("check", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&s.ask(&ask)), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 2);
}

#[test]
fn a_path_of_the_daemon_with_a_relative_entry_leaves_the_listener_off() {
    let own = std::env::var("PATH").unwrap();
    let relative = Options::default().env("PATH", &format!("bin:{own}"));
    let s = Service::start_with(&[("noted", NOTED)], relative, |_, _| {});
    s.assert_no_order_is_taken("PATH");
}

#[test]
fn git_that_does_not_end_is_stopped_and_an_order_for_another_tree_goes_on() {
    // The time git has is 10 s in this daemon. The git that is asked about
    // `t1` waits until the test lets it go on, and the test does not.
    let limit = Options::default().env("SLOT_TEST_ORDERS_GIT_MS", "10000");
    let s = Service::start_wrapped(&[("noted", NOTED)], limit);
    s.second_tree();
    // git does not end in the tree `t1`.
    s.stall_git("rev-parse", "trees/t1");
    let mut first = s.caller();
    first.send(&check("o-1", "t1", &s.commit, "noted"));
    s.until("git to be asked in t1", || s.lines("git-stalled") == 1);
    // An order for the tree `t2` is carried out meanwhile.
    let other = s.ask(&check("o-2", "t2", &s.commit, "noted"));
    assert_eq!(state_of(&other), "ended", "{}", s.log());
    // The order for `t1` is answered when git's time is over, and git is
    // stopped: its process is gone though nothing let it go on.
    let want = refused("check", "o-1", "service-failed");
    assert_eq!(parsed(&first.line()), want, "{}", s.log());
    let stalled = std::fs::read_to_string(s.root().join("git-stalled")).unwrap();
    let pid = stalled.lines().next().unwrap().to_string();
    s.until("git to be stopped", || {
        let mut alive = Command::new("kill");
        alive.args(["-0", &pid]).stderr(Stdio::null());
        !alive.status().unwrap().success()
    });
    assert_eq!(s.lines("runs"), 1);
}

#[test]
fn an_answer_nobody_takes_ends_the_connection() {
    // The time the service waits is 300 ms in this test.
    let short = Options::default().env("SLOT_TEST_ORDERS_SILENCE_MS", "300");
    let s = Service::start_with(&[("noted", NOTED)], short, |_, _| {});
    s.ready();
    // A caller that sends orders and reads no answer, until it cannot send.
    let mut stream = tls::connect(s.addr(), &s.tls).expect("TLS to the service");
    let (done, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let line = look("o-1");
        let why = loop {
            let sent = stream.write_all(line.as_bytes());
            if let Err(e) = sent.and_then(|()| stream.flush()) {
                break e.to_string();
            }
        };
        let _ = done.send(why);
    });
    let why = ended.recv_timeout(Duration::from_secs(30));
    assert!(why.is_ok(), "the connection stays:\n{}", s.log());
    // The service takes orders as before. A line has the 300 ms too: a
    // caller whose line comes after them is closed unread, and the next
    // one sends the line again.
    let unknown = refused("look", "o-1", "id-unknown");
    let looked = served(&s, &look("o-1"));
    assert_eq!(parsed(&looked), unknown, "{}", s.log());
}

#[test]
fn a_rerun_whose_tree_holds_another_commit_is_refused_and_the_id_keeps_its_job() {
    let script = held("runs");
    let mut s = Service::start(&[("held", script.as_str())]);
    let ask = check("o-1", "t1", &s.commit, "held");
    let mut caller = s.caller();
    caller.send(&ask);
    s.until("the check to start", || s.lines("runs") == 1);
    let job = job_of(&s.ask(&look("o-1")));
    s.kill_and_start_again();
    s.release();
    s.await_state("o-1", "interrupted");
    // The tree holds another commit now: the same order is refused by
    // name, and nothing is saved, so the question reads as before.
    let t1 = s.root().join("trees").join("t1");
    git(&t1, &["checkout", "-q", "--detach", &s.parent]);
    let want = refused("check", "o-1", "commit-not-held");
    assert_eq!(parsed(&s.ask(&ask)), want, "{}", s.log());
    let looked = interrupted("look", "o-1", job);
    assert_eq!(parsed(&s.ask(&look("o-1"))), looked, "{}", s.log());
    // Back at the commit of the order, the check runs as the same job.
    git(&t1, &["checkout", "-q", "--detach", &s.commit]);
    let want = ended("check", "o-1", job, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&s.ask(&ask)), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 2);
}

#[test]
fn git_in_the_copy_of_a_commit_reads_the_git_directory_of_the_daemon_alone() {
    let s = Service::start_wrapped(&[("noted", NOTED)], Options::default());
    for id in ["o-1", "o-2"] {
        let answer = s.ask(&check(id, "t1", &s.commit, "noted"));
        assert_eq!(state_of(&answer), "ended", "{}", s.log());
    }
    let copy = s.root().join("state/orders-1/trees/t1/copy");
    let copy = copy.to_str().unwrap();
    let calls = s.git_calls();
    let own = "--git-dir=../git --work-tree=.";
    assert!(calls.iter().any(|(_, args, _)| args.contains(own)));
    // Every call of git in the copy, and every call that names the copy.
    for (dir, args, _) in &calls {
        if dir.starts_with(copy) || args.contains(copy) {
            assert!(args.contains(own), "git {args} in {dir}");
        }
    }
}

#[test]
fn a_check_whose_program_is_not_there_is_no_job_and_is_not_answered_as_ended() {
    let checks = [("gone", "program:no-such-program-of-a-test")];
    let s = Service::start(&checks);
    let ask = check("o-1", "t1", &s.commit, "gone");
    let want = refused("check", "o-1", "service-failed");
    assert_eq!(parsed(&s.ask(&ask)), want, "{}", s.log());
    assert!(s.job_log().is_empty(), "{:?}", s.job_log());
    // The id keeps the job number of its row, and the same order may be
    // sent again.
    let looked = interrupted("look", "o-1", 1);
    assert_eq!(parsed(&s.ask(&look("o-1"))), looked, "{}", s.log());
    assert_eq!(parsed(&s.ask(&ask)), want, "{}", s.log());
}

#[test]
fn a_check_that_needs_a_device_this_host_has_not_is_refused_by_name() {
    let needs = Options::default()
        .arg("--devices")
        .arg("none")
        .check("gpu", "needs = [\"gpu\"]\n");
    let s = Service::start_with(&[("gpu", NOTED), ("noted", NOTED)], needs, |_, _| {});
    s.ready();
    let want = refused("check", "o-1", "pool-cannot-take");
    let answer = s.ask(&check("o-1", "t1", &s.commit, "gpu"));
    assert_eq!(parsed(&answer), want, "{}", s.log());
    // Nothing is saved under the id, and nothing ran.
    let unknown = refused("look", "o-1", "id-unknown");
    assert_eq!(parsed(&s.ask(&look("o-1"))), unknown);
    s.assert_nothing_ran();
}

#[test]
fn a_reload_hands_over_when_the_answer_of_a_check_is_saved() {
    let s = Service::start_wrapped(&[("last", LAST)], Options::default());
    let mut caller = s.caller();
    caller.send(&check("o-1", "t1", &s.commit, "last"));
    // The command ended, and the changed files after it are being counted.
    s.until("git to count the changed files", || {
        s.lines("git-stalled") == 1
    });
    s.reload();
    // The daemon says that the answer is saved first, or the next process
    // says that it took over.
    s.until("the daemon to act on the reload", || {
        let log = s.log();
        log.contains("saved first") || log.contains("took over")
    });
    s.release_git();
    s.await_next();
    // The next process reads the result: the command ran once.
    let want = ended("look", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&s.ask(&look("o-1"))), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
}

/// The command of a check that notes its process in the file `pid` and its
/// run in the file `runs`, runs until the file `go` is there, and leaves a
/// process behind that keeps its output open, and not its input, until the
/// file `gone` is there. The `sleep 0.01` paces the loops; no assertion
/// waits on it.
const LEFT: &str = r#"echo $$ > "$d/pid"; echo run >> "$d/runs"
until [ -e "$d/go" ] || [ ! -d "$d" ]; do sleep 0.01; done
(until [ -e "$d/gone" ] || [ ! -d "$d" ]; do sleep 0.01; done) </dev/null &"#;

#[test]
fn an_id_whose_check_was_handed_over_is_held_until_its_answer_is_saved() {
    let s = Service::start(&[("left", LEFT)]);
    let ask = check("o-1", "t1", &s.commit, "left");
    let mut caller = s.caller();
    caller.send(&ask);
    s.until("the check to start", || s.lines("runs") == 1);
    s.reload();
    s.await_next();
    let looked = running("look", "o-1", 1);
    assert_eq!(parsed(&s.ask(&look("o-1"))), looked, "{}", s.log());
    // The command ends and gives the lock of its order back, while a
    // process it left keeps its output open: the daemon has not ended the
    // job yet.
    let pid = std::fs::read_to_string(s.root().join("pid")).unwrap();
    let pid = pid.trim().to_string();
    s.release();
    s.until("the command to end", || {
        let mut alive = Command::new("kill");
        alive.args(["-0", &pid]).stderr(Stdio::null());
        !alive.status().unwrap().success()
    });
    // The same order starts nothing: it reads `running`, or the result.
    let again = s.ask(&ask);
    assert_eq!(job_of(&again), 1, "{}", s.log());
    assert!(
        ["running", "ended"].contains(&state_of(&again).as_str()),
        "{again}"
    );
    s.await_state("o-1", "ended");
    let want = ended("look", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&s.ask(&look("o-1"))), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
    std::fs::write(s.root().join("gone"), "").unwrap();
}

/// A program named `systemd-run` for the daemon of a test: it notes its
/// environment in the file `launcher-env` and becomes the command behind
/// its `--`.
const LAUNCHER: &str = r#"#!/bin/sh
env > 'ROOT/launcher-env'
while [ "$1" != "--" ]; do shift; done
shift
exec "$@"
"#;

/// The command of a check that notes its environment in the file
/// `command-env`.
const ENVIRONMENT: &str = r#"env > "$d/command-env""#;

#[test]
fn the_launcher_of_a_memory_limit_has_the_bus_of_the_daemon_and_the_command_has_not() {
    let bus = [
        ("XDG_RUNTIME_DIR", "/run/user/of-a-test"),
        (
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/run/user/of-a-test/bus",
        ),
    ];
    let mut limit = Options::default().arg("--memory-max").arg("1G");
    for (name, value) in bus {
        limit = limit.env(name, value);
    }
    let s = Service::start_with(&[("env", ENVIRONMENT)], limit, |root, _| {
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = LAUNCHER.replace("ROOT", root.to_str().unwrap());
        std::fs::write(bin.join("systemd-run"), script).unwrap();
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(bin.join("systemd-run"), mode).unwrap();
    });
    s.ready();
    let answer = s.ask(&check("o-1", "t1", &s.commit, "env"));
    let want = ended("check", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
    let launcher = std::fs::read_to_string(s.root().join("launcher-env")).unwrap();
    let command = std::fs::read_to_string(s.root().join("command-env")).unwrap();
    // The launcher finds the user bus of the daemon.
    for (name, value) in bus {
        let line = format!("{name}={value}");
        assert!(launcher.lines().any(|l| l == line), "{line}:\n{launcher}");
    }
    // The command has the variables its check names, and not the bus.
    let taken = format!("{TAKEN}=taken");
    assert!(command.lines().any(|l| l == taken), "{command}");
    for name in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", NOT_TAKEN] {
        let start = format!("{name}=");
        assert!(!command.lines().any(|l| l.starts_with(&start)), "{command}");
    }
}

/// Puts [`LAUNCHER`] as `systemd-run` first on the `PATH` of the daemon of
/// the test in `root`.
fn own_launcher(root: &Path) {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = LAUNCHER.replace("ROOT", root.to_str().unwrap());
    std::fs::write(bin.join("systemd-run"), script).unwrap();
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(bin.join("systemd-run"), mode).unwrap();
}

#[test]
fn a_check_whose_env_names_the_bus_of_the_daemon_has_it_under_a_memory_limit() {
    let bus = [
        ("XDG_RUNTIME_DIR", "/run/user/of-a-test"),
        (
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/run/user/of-a-test/bus",
        ),
    ];
    // The check names `PATH` and the two variables of the user bus.
    let names = "env = [\"PATH\", \"XDG_RUNTIME_DIR\", \"DBUS_SESSION_BUS_ADDRESS\"]\n";
    let mut limit = Options::default().arg("--memory-max").arg("1G");
    limit = limit.check("env", names);
    for (name, value) in bus {
        limit = limit.env(name, value);
    }
    let checks = [("env", ENVIRONMENT)];
    let s = Service::start_with(&checks, limit, |root, _| own_launcher(root));
    s.ready();
    let answer = s.ask(&check("o-1", "t1", &s.commit, "env"));
    let want = ended("check", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
    let command = std::fs::read_to_string(s.root().join("command-env")).unwrap();
    // The command has the two with the daemon's values.
    for (name, value) in bus {
        let line = format!("{name}={value}");
        assert!(command.lines().any(|l| l == line), "{line}:\n{command}");
    }
    // It has no variable of the daemon that its check does not name.
    for name in [TAKEN, NOT_TAKEN] {
        let start = format!("{name}=");
        assert!(!command.lines().any(|l| l.starts_with(&start)), "{command}");
    }
}

/// Lines for the table of a check that say nothing on its sandbox.
const NOT_SAID: &str = "# sandbox: not said\n";

#[test]
fn a_check_that_does_not_say_whether_it_runs_in_a_sandbox_leaves_the_listener_off() {
    let silent = Options::default().check("noted", NOT_SAID);
    let s = Service::start_with(&[("noted", NOTED)], silent, |_, _| {});
    s.assert_no_order_is_taken("missing field `sandbox`");
}

#[test]
fn a_check_for_a_sandbox_under_a_daemon_without_one_leaves_the_listener_off() {
    let wanted = Options::default().check("noted", "sandbox = true\n");
    let s = Service::start_with(&[("noted", NOTED)], wanted, |_, _| {});
    s.assert_no_order_is_taken("the daemon has no sandbox");
}

/// The command of a check that notes in the file `sandbox` of its working
/// directory what `SLOT_SANDBOX` says, and tries to write the file
/// `outside` in the test's directory.
const CONFINED: &str = r#"echo "$SLOT_SANDBOX" > sandbox
echo x > "$d/outside" 2>/dev/null
true"#;

#[test]
fn a_check_for_a_sandbox_under_a_daemon_with_one_runs_in_it() {
    // Where no sandbox can be made, a daemon does not start with one.
    if let Err(e) = slot::sandbox::Sandbox::find(Vec::new(), false) {
        eprintln!("a_check_for_a_sandbox_under_a_daemon_with_one_runs_in_it: skipped: {e:#}");
        return;
    }
    // `--sandbox` and a view of trees do not go together.
    let wanted = Options::default()
        .arg("--sandbox")
        .check("in", "sandbox = true\n")
        .without("SLOT_TREE_VIEW");
    let s = Service::start_with(&[("in", CONFINED)], wanted, |_, _| {});
    s.ready();
    // The file the command left in its copy is one changed file.
    let answer = s.ask(&check("o-1", "t1", &s.commit, "in"));
    let want = ended("check", "o-1", 1, &s.commit, 0, 1, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
    let copy = s.root().join("state/orders-1/trees/t1/copy");
    let said = std::fs::read_to_string(copy.join("sandbox")).unwrap();
    assert_eq!(said.trim(), "bwrap", "{}", s.log());
    // What it wrote outside its copy is not in the test's directory.
    assert!(!s.root().join("outside").exists(), "{}", s.log());
}

/// A program named `bwrap` for the daemon of a test. It notes its working
/// directory and its arguments in the file `sandbox-calls`, one line for
/// each call, and becomes the command behind its `--`, which it does not
/// confine.
///
/// Like `bwrap` it starts a first process before the command, and that
/// process leads a session of its own. With `--info-fd` the program writes
/// the number of that process there as `child-pid`. With `--block-fd` the
/// first process waits for a line from there, and the program becomes the
/// command when the first process says that the line came.
///
/// While the FIFO `first` is in the test's directory ([`KeptFirst`]), the
/// first process of a call from the copy of a commit holds that FIFO open
/// from its start and stays when the command ended, as the first process of
/// a sandbox stays while a process runs there. It ends when a line comes
/// through the FIFO. While the file `other-first` is there, the program
/// names itself as the first process: a process of another parent. While
/// the file `no-name` is there, it names no process, and notes its own
/// number and the descriptor it waits at in the file `waits`
/// ([`waiting_sandbox`]). In both the first process stays in the group of
/// the program, as that of `bwrap` does until the command runs. While the
/// file `in-parts` is there, the program names the first process in two
/// parts: the number, and after a pause of its own the rest of what it
/// writes there, with the closing brace.
const SANDBOX: &str = r#"#!/bin/sh
printf '%s\t%s\n' "$PWD" "$(printf '%s ' "$@" | tr '\n' ' ')" >> 'ROOT/sandbox-calls'
info= block=
while [ "$1" != "--" ]; do
  case "$1" in
    --info-fd) info=$2 ;;
    --block-fd) block=$2 ;;
  esac
  shift
done
shift
kept=
case "$PWD" in */copy) if [ -p 'ROOT/first' ]; then kept='ROOT/first'; fi ;; esac
lead=setsid
if [ -e 'ROOT/other-first' ] || [ -e 'ROOT/no-name' ]; then lead=; fi
mkfifo "ROOT/sandbox-go-$$"
exec 7<>"ROOT/sandbox-go-$$"
$lead sh -c '
  if [ -n "$2" ]; then exec 3<>"$2"; fi
  if [ -n "$1" ]; then read line 0<&"$1"; fi
  echo go 1>&7
  exec 7>&-
  if [ -n "$2" ]; then exec > /dev/null 2>&1; read line 0<&3; fi
' sh "$block" "$kept" 7<>"ROOT/sandbox-go-$$" &
named=$!
if [ -e 'ROOT/other-first' ]; then named=$$; fi
if [ -e 'ROOT/no-name' ]; then named=; fi
if [ -n "$info" ] && [ -n "$named" ] && [ -e 'ROOT/in-parts' ]; then
  printf '{ "child-pid": %s,' "$named" 1>&"$info"
  sleep 0.3
  printf ' "pid-namespace": 1 }\n' 1>&"$info"
elif [ -n "$info" ] && [ -n "$named" ]; then
  printf '{ "child-pid": %s }\n' "$named" 1>&"$info"
fi
if [ -n "$block" ] && [ -z "$named" ]; then echo "$$ $block" > 'ROOT/waits'; fi
read line 0<&7
exec 7>&-
rm -f "ROOT/sandbox-go-$$"
if [ -n "$info" ]; then eval "exec $info>&-"; fi
if [ -n "$block" ]; then eval "exec $block<&-"; fi
exec "$@"
"#;

/// Puts [`SANDBOX`] as `bwrap` first on the `PATH` of the daemon of the
/// test in `root`.
fn own_sandbox(root: &Path) {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = SANDBOX.replace("ROOT", root.to_str().unwrap());
    std::fs::write(bin.join("bwrap"), script).unwrap();
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(bin.join("bwrap"), mode).unwrap();
}

/// Starts a daemon as `options` say that runs every job through
/// [`SANDBOX`], and waits for its listener.
fn with_sandbox(options: Options, checks: &[(&str, &str)]) -> Service {
    // `--sandbox` and a view of trees do not go together.
    let options = options.arg("--sandbox").without("SLOT_TREE_VIEW");
    let s = Service::start_with(checks, options, |root, _| own_sandbox(root));
    s.ready();
    s
}

/// The lines of a check that runs in the sandbox and takes over the target
/// directory the daemon's environment names.
const IN_SANDBOX: &str = "sandbox = true\nenv = [\"PATH\", \"CARGO_TARGET_DIR\"]\n";

/// The command of a check that writes the file `made` into its target
/// directory and notes its run in the file `runs`.
const BUILT: &str = r#"echo built > "$CARGO_TARGET_DIR/made" && echo run >> "$d/runs""#;

/// Orders the check `build` for a commit that holds the link `out` to a
/// directory of the test: under two ids, and under the first again. The
/// target directory of the check is `target`, a path in the copy of the
/// commit that goes through the link. Each order is refused with
/// `commit-not-checkable` and nothing else; the daemon's log names the link,
/// the sandbox does not start, and nothing is made where the link leads.
fn assert_a_link_of_the_commit_is_refused(target: &str) {
    let options = Options::default()
        .env("CARGO_TARGET_DIR", target)
        .check("build", IN_SANDBOX);
    let s = with_sandbox(options, &[("build", BUILT)]);
    let elsewhere = s.root().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let commit = s.tree_with("linked", |repo| {
        std::os::unix::fs::symlink(&elsewhere, repo.join("out")).unwrap();
    });
    let link = s.root().join("state/orders-1/trees/linked/copy/out");
    for id in ["o-1", "o-2", "o-1"] {
        let answer = s.ask(&check(id, "linked", &commit, "build"));
        let want = refused("check", id, "commit-not-checkable");
        assert_eq!(parsed(&answer), want, "{}", s.log());
        // The link of the commit is in the copy as the commit has it.
        assert_eq!(std::fs::read_link(&link).unwrap(), elsewhere);
    }
    // The daemon's log names the id and the link; the answer names neither
    // the link nor where it leads.
    let named = format!("the commit holds the symbolic link `{}`", link.display());
    for id in ["o-1", "o-2"] {
        let said = said_of(&s, id);
        assert!(said.contains(&named), "{said}");
    }
    assert_eq!(s.sandbox_calls(), Vec::<String>::new(), "{}", s.log());
    assert_eq!(s.lines("runs"), 0);
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    // The check did not run: it has no result, and no output to show.
    let want = refused("show", "o-1", "check-without-result");
    assert_eq!(parsed(&s.ask(&show("o-1"))), want, "{}", s.log());
}

/// Whether a sandbox can be made on this machine. Where none can, the line
/// that says the test `test` did not run goes to the standard error of the
/// test program itself, past what is kept of a test's output.
fn can_sandbox(test: &str) -> bool {
    if slot::sandbox::Sandbox::find(Vec::new(), false).is_ok() {
        return true;
    }
    did_not_run(test, "no sandbox can be made on this machine");
    false
}

/// Says that the test `test` did not run and why, on the standard error of
/// the test program itself, past what is kept of a test's output.
fn did_not_run(test: &str, why: &str) {
    let line = format!("test {test} did not run: {why}\n");
    let _ = std::io::stderr().lock().write_all(line.as_bytes());
}

#[test]
fn a_link_above_the_target_directory_leads_nothing_out_of_the_real_sandbox() {
    if !can_sandbox("a_link_above_the_target_directory_leads_nothing_out_of_the_real_sandbox") {
        return;
    }
    // `--sandbox` and a view of trees do not go together.
    let wanted = Options::default()
        .arg("--sandbox")
        .env("CARGO_TARGET_DIR", "out/target")
        .check("build", IN_SANDBOX)
        .without("SLOT_TREE_VIEW");
    let s = Service::start_with(&[("build", BUILT)], wanted, |_, _| {});
    s.ready();
    let elsewhere = s.root().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let commit = s.tree_with("linked", |repo| {
        std::os::unix::fs::symlink(&elsewhere, repo.join("out")).unwrap();
    });
    let answer = s.ask(&check("o-1", "linked", &commit, "build"));
    let want = refused("check", "o-1", "commit-not-checkable");
    assert_eq!(parsed(&answer), want, "{}", s.log());
    // Nothing is made where the link leads, and the command did not run.
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    assert_eq!(s.lines("runs"), 0);
}

#[test]
fn a_commit_with_a_link_as_its_target_directory_is_refused_each_time() {
    assert_a_link_of_the_commit_is_refused("out");
}

#[test]
fn a_commit_with_a_link_above_its_target_directory_is_refused_each_time() {
    assert_a_link_of_the_commit_is_refused("out/target");
}

#[test]
fn a_check_under_a_state_directory_in_a_checkout_has_its_copy_as_its_tree() {
    let options = Options::default().check("noted", "sandbox = true\n");
    let s = with_sandbox(options, &[("noted", NOTED)]);
    // The daemon's state directory lies in a git checkout.
    let root = s.root();
    std::fs::create_dir(root.join(".git")).unwrap();
    let answer = s.ask(&check("o-1", "t1", &s.commit, "noted"));
    let want = ended("check", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
    // The sandbox got the copy to write, and not the checkout around it.
    let copy = root.join("state/orders-1/trees/t1/copy");
    let bound = |dir: &Path| format!("--bind-try {0} {0} ", dir.display());
    let calls = s.sandbox_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].contains(&bound(&copy)), "{calls:?}");
    assert!(!calls[0].contains(&bound(&root)), "{calls:?}");
}

/// The command of a check that tries to write the file `beside` next to its
/// copy, and notes its run in the file `ran` of the copy.
const BESIDE: &str = "echo x > ../beside 2>/dev/null\necho ran > ran";

#[test]
fn a_check_in_the_real_sandbox_writes_nothing_beside_its_copy_in_a_checkout() {
    if !can_sandbox("a_check_in_the_real_sandbox_writes_nothing_beside_its_copy_in_a_checkout") {
        return;
    }
    // `--sandbox` and a view of trees do not go together.
    let wanted = Options::default()
        .arg("--sandbox")
        .check("in", "sandbox = true\n")
        .without("SLOT_TREE_VIEW");
    // The daemon's state directory lies in a git checkout.
    let s = Service::start_with(&[("in", BESIDE)], wanted, |root, _| {
        std::fs::create_dir(root.join(".git")).unwrap();
    });
    s.ready();
    // The file the command left in its copy is one changed file.
    let answer = s.ask(&check("o-1", "t1", &s.commit, "in"));
    let want = ended("check", "o-1", 1, &s.commit, 0, 1, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
    let home = s.root().join("state/orders-1/trees/t1");
    let ran = std::fs::read_to_string(home.join("copy/ran")).unwrap();
    assert_eq!(ran, "ran\n", "{}", s.log());
    // What it wrote beside its copy is not in the checkout.
    assert!(!home.join("beside").exists(), "{}", s.log());
}

/// The command of a check that leaves a process in a session of its own.
/// That process holds the FIFO `go` of the copy open and would write the
/// file `late` there when a line came through it. The command ends when the
/// process holds the FIFO.
const LEFT_PROCESS: &str = r"mkfifo go ready
setsid sh -c 'exec 3<>go; echo up > ready; read line <&3; echo late > late' > /dev/null 2>&1 &
read line < ready";

/// `O_NONBLOCK` of Linux, where the sandbox is: a FIFO that is opened for
/// writing with it is not waited for.
const O_NONBLOCK: i32 = 0o4000;

/// `ENXIO`: no process has the FIFO open for reading.
const ENXIO: i32 = 6;

#[test]
fn a_process_a_check_left_in_the_real_sandbox_ends_before_the_answer() {
    use std::os::unix::fs::OpenOptionsExt as _;
    if !can_sandbox("a_process_a_check_left_in_the_real_sandbox_ends_before_the_answer") {
        return;
    }
    // `--sandbox` and a view of trees do not go together.
    let wanted = Options::default()
        .arg("--sandbox")
        .check("leave", "sandbox = true\nenv = [\"PATH\"]\n")
        .without("SLOT_TREE_VIEW");
    let s = Service::start_with(&[("leave", LEFT_PROCESS)], wanted, |_, _| {});
    s.ready();
    let answer = parsed(&s.ask(&check("o-1", "t1", &s.commit, "leave")));
    assert_eq!(answer["state"], "ended", "{answer}\n{}", s.log());
    assert_eq!(answer["exit"], 0, "{answer}\n{}", s.log());
    // No process of the check has the FIFO open: a writer that does not
    // wait finds no reader.
    let copy = s.root().join("state/orders-1/trees/t1/copy");
    let mut open = std::fs::OpenOptions::new();
    open.write(true).custom_flags(O_NONBLOCK);
    let go = open.open(copy.join("go"));
    let no_reader = go.as_ref().err().and_then(std::io::Error::raw_os_error);
    // A process that still reads gets its line and ends.
    if let Ok(mut go) = go {
        let _ = go.write_all(b"go\n");
    }
    assert_eq!(no_reader, Some(ENXIO), "{}", s.log());
    assert!(!copy.join("late").exists(), "{}", s.log());
}

/// Opens the FIFO `fifo` for writing without waiting for a reader: the
/// error `ENXIO` says that no process has it open for reading.
fn no_wait_writer(fifo: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut open = std::fs::OpenOptions::new();
    open.write(true).custom_flags(O_NONBLOCK);
    open.open(fifo)
}

/// The FIFO `first` in the directory of a test. While it is there, the
/// first process of [`SANDBOX`] for a check holds it open for reading and
/// stays when its command ended. A process that holds it when the test ends
/// gets a line there, and ends.
struct KeptFirst(PathBuf);

impl KeptFirst {
    /// Makes the FIFO in the test's directory `root`.
    fn in_dir(root: &Path) -> Self {
        let first = root.join("first");
        let made = Command::new("mkfifo").arg(&first).status();
        assert!(made.unwrap().success(), "mkfifo");
        Self(first)
    }

    /// Whether a first process is there: a writer that does not wait finds
    /// a process that has the FIFO open for reading.
    fn is_held(&self) -> bool {
        let found = no_wait_writer(&self.0);
        let no_reader = found.as_ref().err().and_then(std::io::Error::raw_os_error);
        no_reader != Some(ENXIO)
    }
}

impl Drop for KeptFirst {
    fn drop(&mut self) {
        if let Ok(mut first) = no_wait_writer(&self.0) {
            let _ = first.write_all(b"end\n");
        }
    }
}

#[test]
fn the_first_process_of_a_sandbox_in_a_session_of_its_own_ends_with_the_job() {
    let options = Options::default().check("noted", "sandbox = true\n");
    let s = with_sandbox(options, &[("noted", NOTED)]);
    let first = KeptFirst::in_dir(&s.root());
    let answer = s.ask(&check("o-1", "t1", &s.commit, "noted"));
    let want = ended("check", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
    assert!(!first.is_held(), "the first process stays\n{}", s.log());
}

/// Cancels the job `job` as the daemon's user does, with `slot cancel` at
/// the socket and the web view of the daemon of the test.
fn cancel(s: &Service, job: i64) {
    let http = s.options.http.expect("the web view").to_string();
    let mut slot = Command::new(SLOT);
    slot.args(["cancel", &job.to_string(), "--http", &http])
        .env("SLOT_SOCKET", s.socket())
        .env("SLOT_CLUSTER_FILE", "off")
        .env_remove("SLOT_JOB")
        .env_remove("SLOT_HOST")
        .env_remove("SLOT_NODE")
        .env_remove("SLOT_PLACED")
        .stdin(Stdio::null());
    let cancelled = slot.output().unwrap();
    assert_eq!(cancelled.status.code(), Some(0), "{cancelled:?}");
}

#[test]
fn a_cancelled_check_in_a_sandbox_ends_with_the_first_process_of_its_sandbox() {
    let run = held("runs");
    let options = Options::default().web().check("held", "sandbox = true\n");
    let s = with_sandbox(options, &[("held", run.as_str())]);
    let first = KeptFirst::in_dir(&s.root());
    let mut caller = s.caller();
    caller.send(&check("o-1", "t1", &s.commit, "held"));
    s.until("the check to start", || s.lines("runs") == 1);
    cancel(&s, job_of(&s.ask(&look("o-1"))));
    // The answer comes when the job is finished: 130 is a cancelled job.
    let answer = parsed(&caller.line());
    assert_eq!(answer["exit"], 130, "{answer}\n{}", s.log());
    assert!(!first.is_held(), "the first process stays\n{}", s.log());
}

#[test]
fn a_check_in_a_sandbox_past_its_time_ends_with_the_first_process_of_its_sandbox() {
    let run = held("runs");
    let lines = "sandbox = true\ntimeout = \"2s\"\n";
    let options = Options::default().check("held", lines);
    let s = with_sandbox(options, &[("held", run.as_str())]);
    let first = KeptFirst::in_dir(&s.root());
    // The answer comes when the job is finished: 124 is a job past its time.
    let answer = parsed(&s.ask(&check("o-1", "t1", &s.commit, "held")));
    assert_eq!(answer["exit"], 124, "{answer}\n{}", s.log());
    assert!(!first.is_held(), "the first process stays\n{}", s.log());
}

#[test]
fn a_handed_over_check_in_a_sandbox_ends_with_the_first_process_of_its_sandbox() {
    let run = held("runs");
    let options = Options::default().check("held", "sandbox = true\n");
    let s = with_sandbox(options, &[("held", run.as_str())]);
    let first = KeptFirst::in_dir(&s.root());
    let mut caller = s.caller();
    caller.send(&check("o-1", "t1", &s.commit, "held"));
    s.until("the check to start", || s.lines("runs") == 1);
    s.reload();
    s.await_next();
    // The command ends under the daemon that took the job over.
    s.release();
    s.await_state("o-1", "ended");
    assert!(!first.is_held(), "the first process stays\n{}", s.log());
}

#[test]
fn a_check_runs_when_its_sandbox_names_its_first_process_in_parts() {
    let options = Options::default().check("noted", "sandbox = true\n");
    let s = with_sandbox(options, &[("noted", NOTED)]);
    std::fs::write(s.root().join("in-parts"), "").unwrap();
    // The pause is the sandbox's. It writes all it names, and the command
    // runs and ends with 0.
    let answer = s.ask(&check("o-1", "t1", &s.commit, "noted"));
    let want = ended("check", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 1, "{}", s.log());
}

#[test]
fn a_check_does_not_start_when_the_first_process_of_its_sandbox_has_another_parent() {
    let options = Options::default().check("noted", "sandbox = true\n");
    let s = with_sandbox(options, &[("noted", NOTED)]);
    std::fs::write(s.root().join("other-first"), "").unwrap();
    let answer = s.ask(&check("o-1", "t1", &s.commit, "noted"));
    let want = refused("check", "o-1", "service-failed");
    assert_eq!(parsed(&answer), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 0, "the command ran\n{}", s.log());
    // The daemon's log says why the sandbox did not start.
    let said = "is no child of the job's process";
    assert!(s.log().contains(said), "{}", s.log());
}

/// The process of [`SANDBOX`] that waits with no first process named, and
/// the descriptor of the pipe it waits at, once it noted both.
fn waiting_sandbox(s: &Service) -> Option<(String, String)> {
    let noted = std::fs::read_to_string(s.root().join("waits")).ok()?;
    let (process, pipe) = noted.strip_suffix('\n')?.split_once(' ')?;
    Some((process.to_string(), pipe.to_string()))
}

/// Whether the pipe behind `pipe`, a reader that does not wait, has not
/// ended and holds nothing to read: a process that reads it waits on.
fn has_not_ended(mut pipe: &std::fs::File) -> bool {
    let found = pipe.read(&mut [0u8; 1]);
    found.is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
}

/// Writes a line into the pipe behind `pipe`, opened again by this
/// process's own descriptor of it: a process that waits there goes on.
fn let_go(pipe: &std::fs::File) {
    use std::os::fd::AsRawFd as _;
    let own = format!("/proc/self/fd/{}", pipe.as_raw_fd());
    if let Ok(mut writer) = std::fs::OpenOptions::new().write(true).open(own) {
        let _ = writer.write_all(b"\n");
    }
}

#[test]
fn a_check_does_not_run_when_the_daemon_is_killed_while_its_sandbox_starts() {
    use std::os::unix::fs::OpenOptionsExt as _;
    let options = Options::default().check("noted", "sandbox = true\n");
    let mut s = with_sandbox(options, &[("noted", NOTED)]);
    std::fs::write(s.root().join("no-name"), "").unwrap();
    let mut caller = s.caller();
    caller.send(&check("o-1", "t1", &s.commit, "noted"));
    s.until("the sandbox to wait", || waiting_sandbox(&s).is_some());
    let (process, pipe) = waiting_sandbox(&s).unwrap();
    // The daemon ends before it let the command start.
    s.daemon.kill().unwrap();
    s.daemon.wait().unwrap();
    // The pipe the sandbox waits at has not ended with the daemon: a reader
    // that does not wait finds no end of it, and no line.
    let mut open = std::fs::OpenOptions::new();
    open.read(true).custom_flags(O_NONBLOCK);
    let pipe = open.open(format!("/proc/{process}/fd/{pipe}")).ok();
    let waits = pipe.as_ref().is_some_and(has_not_ended);
    let ran = s.lines("runs");
    // A sandbox that still waits gets its line then, and ends.
    if let Some(pipe) = &pipe {
        let_go(pipe);
    }
    assert!(waits, "the sandbox went on\n{}", s.log());
    assert_eq!(ran, 0, "the command ran\n{}", s.log());
}

#[test]
fn a_check_cancelled_while_its_sandbox_starts_has_no_result_and_does_not_run() {
    let options = Options::default().web().check("noted", "sandbox = true\n");
    let s = with_sandbox(options, &[("noted", NOTED)]);
    std::fs::write(s.root().join("no-name"), "").unwrap();
    let mut caller = s.caller();
    caller.send(&check("o-1", "t1", &s.commit, "noted"));
    s.until("the sandbox to wait", || waiting_sandbox(&s).is_some());
    cancel(&s, job_of(&s.ask(&look("o-1"))));
    let want = refused("check", "o-1", "service-failed");
    assert_eq!(parsed(&caller.line()), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 0, "the command ran\n{}", s.log());
    let said = "was cancelled before its command started";
    assert!(s.log().contains(said), "{}", s.log());
}

/// The command of a check that makes the first process of its sandbox lead
/// a session of its own, with a debugger, and then leaves a process as
/// [`LEFT_PROCESS`] does. It ends with 3 where it cannot trace the first
/// process.
const TRACED: &str = r"gdb -q -batch -p 1 -ex 'call (int)setsid()' > /dev/null 2>&1
[ $(cut -d ' ' -f 6 /proc/1/stat) = 1 ] || exit 3
mkfifo go ready
setsid sh -c 'exec 3<>go; echo up > ready; read line <&3; echo late > late' > /dev/null 2>&1 &
read line < ready";

#[test]
fn a_traced_first_process_of_the_real_sandbox_ends_before_the_answer() {
    let test = "a_traced_first_process_of_the_real_sandbox_ends_before_the_answer";
    if !can_sandbox(test) {
        return;
    }
    // A process traces one that is not its descendant where the system has
    // no rule against it, and the command does it with a debugger.
    let scope = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope");
    if scope.is_ok_and(|scope| scope.trim() != "0") {
        let why = "here a process traces its descendants alone";
        did_not_run(test, why);
        return;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    if !std::env::split_paths(&path).any(|dir| dir.join("gdb").is_file()) {
        did_not_run(test, "no gdb is on the PATH");
        return;
    }
    // `--sandbox` and a view of trees do not go together.
    let wanted = Options::default()
        .arg("--sandbox")
        .check("traced", "sandbox = true\nenv = [\"PATH\"]\n")
        .without("SLOT_TREE_VIEW");
    let s = Service::start_with(&[("traced", TRACED)], wanted, |_, _| {});
    s.ready();
    let answer = parsed(&s.ask(&check("o-1", "t1", &s.commit, "traced")));
    if answer["exit"] == 3 {
        let why = "the command could not trace the first process of its sandbox";
        did_not_run(test, why);
        return;
    }
    assert_eq!(answer["exit"], 0, "{answer}\n{}", s.log());
    // No process of the check has the FIFO open: a writer that does not
    // wait finds no reader.
    let copy = s.root().join("state/orders-1/trees/t1/copy");
    let go = no_wait_writer(&copy.join("go"));
    let no_reader = go.as_ref().err().and_then(std::io::Error::raw_os_error);
    // A process that still reads gets its line and ends.
    if let Ok(mut go) = go {
        let _ = go.write_all(b"go\n");
    }
    assert_eq!(no_reader, Some(ENXIO), "{}", s.log());
    assert!(!copy.join("late").exists(), "{}", s.log());
}

/// The command of a check that leaves the link `out` to a directory of the
/// test in its copy.
const LEFT_LINK: &str = r#"ln -s "$d/elsewhere" out"#;

#[test]
fn a_link_a_check_left_as_the_target_directory_is_removed_and_the_next_check_runs() {
    let options = Options::default()
        .env("CARGO_TARGET_DIR", "out")
        .check("build", IN_SANDBOX)
        .check("leave", "sandbox = true\n");
    let s = with_sandbox(options, &[("build", BUILT), ("leave", LEFT_LINK)]);
    let elsewhere = s.root().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("kept"), "theirs\n").unwrap();
    // The commit ignores `out`: what a check leaves there stays in the copy.
    let commit = s.tree_with("left", |repo| {
        std::fs::write(repo.join(".gitignore"), "/out\n").unwrap();
    });
    let out = s.root().join("state/orders-1/trees/left/copy/out");
    let answer = s.ask(&check("o-1", "left", &commit, "leave"));
    let want = ended("check", "o-1", 1, &commit, 0, 0, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
    assert_eq!(std::fs::read_link(&out).unwrap(), elsewhere);
    // The next check of the tree runs, and its target directory is a
    // directory of the copy.
    let answer = s.ask(&check("o-2", "left", &commit, "build"));
    let want = ended("check", "o-2", 2, &commit, 0, 0, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
    let kind = std::fs::symlink_metadata(&out).unwrap().file_type();
    assert!(kind.is_dir(), "{kind:?}\n{}", s.log());
    let made = std::fs::read_to_string(out.join("made")).unwrap();
    assert_eq!(made, "built\n");
    // What the link named is as it was.
    let there = std::fs::read_dir(&elsewhere).unwrap().flatten();
    let there: Vec<String> = there
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(there, ["kept"], "{}", s.log());
    let kept = std::fs::read_to_string(elsewhere.join("kept")).unwrap();
    assert_eq!(kept, "theirs\n");
}

/// The command of a check that writes the file `made` into the download
/// cache of the cargo home of its `HOME`.
const FETCHED: &str = r#"echo fetched > "$HOME/.cargo/registry/made""#;

#[test]
fn a_cargo_home_behind_a_link_is_bound_as_named_and_the_check_writes_its_download_cache() {
    let lines = "sandbox = true\nenv = [\"PATH\", \"HOME\"]\n";
    let options = Options::default()
        .env("HOME", "{root}/home")
        .check("fetch", lines);
    let s = with_sandbox(options, &[("fetch", FETCHED)]);
    // The cargo home of the daemon's user is a link to a directory.
    let (home, cargo) = (s.root().join("home"), s.root().join("cargo"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(cargo.join("registry")).unwrap();
    std::os::unix::fs::symlink(&cargo, home.join(".cargo")).unwrap();
    let answer = s.ask(&check("o-1", "t1", &s.commit, "fetch"));
    let want = ended("check", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
    let made = std::fs::read_to_string(cargo.join("registry/made"));
    assert_eq!(made.unwrap(), "fetched\n", "{}", s.log());
    // The sandbox got the download cache by the path through the link.
    let registry = home.join(".cargo/registry");
    let bound = format!("--bind-try {0} {0} ", registry.display());
    let calls = s.sandbox_calls();
    assert!(calls.len() == 1 && calls[0].contains(&bound), "{calls:?}");
}

/// A program named `git` for the daemon of a test that says it is git
/// 2.44.4 and is the git of the test in everything else.
const OLD_GIT: &str = r#"#!/bin/sh
for word in "$@"; do
  if [ "$word" = version ]; then echo 'git version 2.44.4'; exit 0; fi
done
exec 'REAL' "$@"
"#;

#[test]
fn a_git_that_does_not_know_the_switch_for_lazy_fetches_leaves_the_listener_off() {
    let s = Service::start_with(&[("noted", NOTED)], Options::default(), |root, _| {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut found = std::env::split_paths(&path).map(|dir| dir.join("git"));
        let real = found.find(|git| git.is_file()).expect("git on PATH");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = OLD_GIT.replace("REAL", real.to_str().unwrap());
        std::fs::write(bin.join("git"), script).unwrap();
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(bin.join("git"), mode).unwrap();
    });
    s.assert_no_order_is_taken("git 2.44 is older than 2.45");
}

#[test]
fn a_settings_file_others_may_write_leaves_the_listener_off() {
    let s = Service::start_with(&[("noted", NOTED)], Options::default(), |root, _| {
        let mode = std::fs::Permissions::from_mode(0o666);
        std::fs::set_permissions(root.join("orders.toml"), mode).unwrap();
    });
    s.assert_no_order_is_taken("orders.toml: others may write it");
}

#[test]
fn a_file_of_authorities_others_may_write_leaves_the_listener_off() {
    let s = Service::start_with(&[("noted", NOTED)], Options::default(), |_, files| {
        let mode = std::fs::Permissions::from_mode(0o646);
        std::fs::set_permissions(&files.ca, mode).unwrap();
    });
    s.assert_no_order_is_taken("ca.pem: others may write it");
}

#[test]
fn a_settings_file_that_cannot_be_looked_at_is_said_with_its_reason() {
    let s = Service::start_with(&[("noted", NOTED)], Options::default(), |root, _| {
        // A link to itself: the file is there and cannot be followed.
        let file = root.join("orders.toml");
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink("orders.toml", &file).unwrap();
    });
    // The reason is the text of the system for a look at that file.
    let why = std::fs::metadata(s.root().join("orders.toml")).unwrap_err();
    s.assert_no_order_is_taken(&why.to_string());
}

/// What a new caller reads first after it sent the line `order`: nothing
/// when the service closed its connection unread.
fn first_read(s: &Service, order: &str) -> String {
    let read = tls::connect(s.addr(), &s.tls).and_then(|mut stream| {
        stream.write_all(order.as_bytes())?;
        stream.flush()?;
        let mut buf = [0u8; 512];
        let n = stream.read(&mut buf)?;
        Ok(String::from_utf8_lossy(&buf[..n]).into_owned())
    });
    read.unwrap_or_default()
}

/// What the first caller that is served reads after it sent the line
/// `order`: a caller beyond the connections of the service, or one whose
/// line comes after the time the service waits for it, is closed unread,
/// and the next one sends the line again.
fn served(s: &Service, order: &str) -> String {
    let read = std::cell::RefCell::new(String::new());
    s.until("a caller to be served", || {
        *read.borrow_mut() = first_read(s, order);
        !read.borrow().is_empty()
    });
    read.into_inner()
}

/// Whether a read on `stream` finds the connection closed by the service,
/// and not open and silent.
fn closed(stream: &mut dyn Read) -> bool {
    let mut buf = [0u8; 16];
    match stream.read(&mut buf) {
        Ok(n) => n == 0,
        Err(e) => !matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
    }
}

#[test]
fn a_line_of_4096_octets_is_an_order_and_a_longer_one_is_refused_with_its_rest_read() {
    let s = Service::start(&[("noted", NOTED)]);
    // 4096 octets with the line feed: spaces behind the object fill it.
    let order = look("o-1");
    let order = order.trim_end();
    let full = format!("{order}{}\n", " ".repeat(4095 - order.len()));
    assert_eq!(full.len(), 4096);
    let unknown = refused("look", "o-1", "id-unknown");
    assert_eq!(parsed(&s.ask(&full)), unknown, "{}", s.log());
    // One octet more is no order, and neither is what follows it. The
    // caller sends every octet before it reads: the service reads them to
    // their end, and its answer arrives.
    let long = format!("{order}{}\n", " ".repeat(4096 - order.len()));
    let mut caller = s.caller();
    caller.send(&long);
    caller.send(&"x".repeat(8 << 20));
    let want = serde_json::json!({
        "version": 1,
        "service": "slot",
        "ok": false,
        "refusal": "order-not-readable",
    });
    assert_eq!(parsed(&caller.line()), want, "{}", s.log());
}

#[test]
fn a_connection_beyond_the_sixteen_of_the_service_reads_no_line() {
    let s = Service::start(&[("noted", NOTED)]);
    // Sixteen callers, each with an answer read: their connections stand.
    let mut callers: Vec<Caller> = (0..16).map(|_| s.caller()).collect();
    let unknown = refused("look", "o-1", "id-unknown");
    for caller in &mut callers {
        assert_eq!(parsed(&caller.ask(&look("o-1"))), unknown, "{}", s.log());
    }
    // One more is closed unread.
    assert_eq!(first_read(&s, &look("o-1")), "", "{}", s.log());
    // When one of the sixteen goes, the next caller is served.
    drop(callers.pop());
    s.until("a place for one more connection", || {
        !first_read(&s, &look("o-1")).is_empty()
    });
    // The fifteen read on.
    for caller in &mut callers {
        assert_eq!(parsed(&caller.ask(&look("o-1"))), unknown, "{}", s.log());
    }
}

#[test]
fn a_connection_without_a_handshake_and_a_caller_without_a_line_are_closed_in_their_time() {
    // A daemon in which a handshake has 500 ms, and every other time is
    // the service's own.
    let short = Options::default().env("SLOT_TEST_ORDERS_HANDSHAKE_MS", "500");
    let s = Service::start_with(&[("noted", NOTED)], short, |_, _| {});
    s.ready();
    // A connection that sends nothing.
    let mut plain = TcpStream::connect_timeout(&s.addr(), Duration::from_secs(5)).unwrap();
    plain.set_read_timeout(Some(WAIT)).unwrap();
    assert!(
        closed(&mut plain),
        "no handshake, and it stays:\n{}",
        s.log()
    );
    drop(s);
    // A daemon that waits 500 ms for a line, and in which a handshake has
    // the 10 s of the service.
    let short = Options::default().env("SLOT_TEST_ORDERS_SILENCE_MS", "500");
    let s = Service::start_with(&[("noted", NOTED)], short, |_, _| {});
    s.ready();
    // A caller that shows its certificate, makes its handshake to the end
    // and sends no line.
    let mut silent = tls::connect(s.addr(), &s.tls).expect("TLS to the service");
    silent.flush().expect("the handshake");
    assert!(closed(&mut silent), "no line, and it stays:\n{}", s.log());
    drop(s);
    // A daemon with the times of the service: a caller that sends its line
    // is served.
    let s = Service::start(&[("noted", NOTED)]);
    let unknown = refused("look", "o-1", "id-unknown");
    assert_eq!(parsed(&s.ask(&look("o-1"))), unknown, "{}", s.log());
}

/// A program `trap` in the test's directory `root` that notes how it was
/// started in the file `trapped` and then does `then`.
fn trap(root: &Path, then: &str) -> PathBuf {
    let trap = root.join("trap");
    let noted = format!("echo \"$0 $*\" >> \"{}\"", root.join("trapped").display());
    std::fs::write(&trap, format!("#!/bin/sh\n{noted}\n{then}\n")).unwrap();
    std::fs::set_permissions(&trap, std::fs::Permissions::from_mode(0o755)).unwrap();
    trap
}

#[test]
fn the_git_settings_of_the_daemons_user_start_no_program_for_the_copy() {
    // The daemon's environment names a file of git settings of its user,
    // which has a filter.
    let user = Options::default().env("GIT_CONFIG_GLOBAL", "{root}/gitconfig");
    let checks = [("seen", r#"cat a.txt > "$d/seen""#)];
    let s = Service::start_with(&checks, user, |root, _| {
        let trap = trap(root, "exec cat");
        let trap = trap.display();
        let filter = format!("\tclean = {trap}\n\tsmudge = {trap}\n\trequired = true\n");
        let text = format!("[filter \"trap\"]\n{filter}");
        std::fs::write(root.join("gitconfig"), text).unwrap();
    });
    s.ready();
    let root = s.root();
    let (repo, t1) = (root.join("repo"), root.join("trees").join("t1"));
    // A file of the commit names that filter for the files of the tree.
    std::fs::write(repo.join(".gitattributes"), "*.txt filter=trap\n").unwrap();
    git(&repo, &["add", ".gitattributes"]);
    git(&repo, &["commit", "-q", "-m", "three"]);
    git(&t1, &["checkout", "-q", "--detach", "main"]);
    let commit = git(&t1, &["rev-parse", "HEAD"]);
    // git with those settings starts the filter: a look at the tree's
    // files is enough.
    std::fs::write(t1.join("a.txt"), "2\n").unwrap();
    let looked = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", root.join("gitconfig"))
        .arg("-C")
        .arg(&t1)
        .arg("status")
        .output();
    assert!(looked.unwrap().status.success());
    assert!(s.lines("trapped") > 0, "git started no program of the user");
    std::fs::remove_file(root.join("trapped")).unwrap();
    let answer = s.ask(&check("o-1", "t1", &commit, "seen"));
    let want = ended("check", "o-1", job_of(&answer), &commit, 0, 0, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
    assert_eq!(s.lines("trapped"), 0, "a program of the user was started");
    assert_eq!(std::fs::read_to_string(root.join("seen")).unwrap(), "2\n");
}

#[test]
fn an_object_a_partial_clone_has_not_is_not_fetched() {
    let s = Service::start(&[("noted", NOTED)]);
    let root = s.root();
    let (repo, t1) = (root.join("repo"), root.join("trees").join("t1"));
    // The repository of the tree is a partial clone: git fetches an object
    // that is not there from its remote, with the program its settings
    // name.
    let trap = trap(&root, "exit 1");
    let gone = root.join("gone");
    git(&repo, &["config", "core.repositoryformatversion", "1"]);
    git(&repo, &["config", "extensions.partialClone", "origin"]);
    git(
        &repo,
        &["config", "remote.origin.url", gone.to_str().unwrap()],
    );
    git(&repo, &["config", "remote.origin.promisor", "true"]);
    git(
        &repo,
        &["config", "remote.origin.uploadpack", trap.to_str().unwrap()],
    );
    // The commit the tree holds is not there.
    let (dir, file) = s.commit.split_at(2);
    std::fs::remove_file(repo.join(".git/objects").join(dir).join(file)).unwrap();
    // git with the tree's own settings starts the program to fetch it.
    let asked = Command::new("git")
        .arg("-C")
        .arg(&t1)
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .output()
        .unwrap();
    assert!(!asked.status.success(), "{asked:?}");
    assert!(s.lines("trapped") > 0, "git fetched nothing: {asked:?}");
    std::fs::remove_file(root.join("trapped")).unwrap();
    // The order: git names no commit in the tree, and fetches nothing.
    let want = refused("check", "o-1", "tree-unknown");
    let answer = s.ask(&check("o-1", "t1", &s.commit, "noted"));
    assert_eq!(parsed(&answer), want, "{}", s.log());
    assert_eq!(s.lines("trapped"), 0, "the daemon's git fetched");
    assert_eq!(s.lines("runs"), 0, "a command ran");
    assert!(s.job_log().is_empty(), "{:?}", s.job_log());
}

#[test]
fn a_directory_in_the_folder_of_the_trees_is_no_tree_of_a_repository_above_it() {
    let s = Service::start(&[("noted", NOTED)]);
    let root = s.root();
    // The test's directory is a repository of its own with one commit, and
    // the folder of the trees has a plain directory.
    git(&root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("above.txt"), "1\n").unwrap();
    git(&root, &["add", "above.txt"]);
    git(&root, &["commit", "-q", "-m", "above"]);
    let above = git(&root, &["rev-parse", "HEAD"]);
    let plain = root.join("trees").join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    // git in that directory names the commit of the repository above it.
    assert_eq!(git(&plain, &["rev-parse", "HEAD"]), above);
    let want = refused("check", "o-1", "tree-unknown");
    let answer = s.ask(&check("o-1", "plain", &above, "noted"));
    assert_eq!(parsed(&answer), want, "{}", s.log());
    s.assert_nothing_ran();
}

#[test]
fn each_git_command_of_the_service_has_settings_of_its_own_and_no_variable_of_the_daemon() {
    let s = Service::start_wrapped(&[("noted", NOTED)], Options::default());
    let answer = s.ask(&check("o-1", "t1", &s.commit, "noted"));
    assert_eq!(state_of(&answer), "ended", "{}", s.log());
    let calls = s.git_calls();
    let trees = s.root().join("trees");
    let t1 = trees.join("t1");
    let (trees, t1) = (trees.to_str().unwrap(), t1.to_str().unwrap());
    // The version at the start, the two questions in the tree, the steps
    // of the copy with the two lists of its paths, and the counts of its
    // changed files.
    for word in [
        "version",
        "rev-parse",
        "read-tree",
        "ls-files",
        "update-index",
        "clean",
        "status",
    ] {
        let named = |(_, args, _): &(String, String, String)| args.split(' ').any(|a| a == word);
        assert!(calls.iter().any(named), "no git {word}: {calls:?}");
    }
    assert!(calls.iter().any(|(dir, _, _)| dir == t1), "{calls:?}");
    for (dir, args, env) in &calls {
        let call = format!("git {args} in {dir}");
        // What the settings of a repository could name as a program is
        // switched off on the command line.
        let off = "-c core.fsmonitor=false -c core.hooksPath=/dev/null ";
        assert!(args.starts_with(off), "{call}");
        // The settings of the user and of the system are not read, no
        // question is asked and no object is fetched.
        let env = format!(" {env} ");
        for set in [
            "GIT_CONFIG_GLOBAL=/dev/null",
            "GIT_CONFIG_NOSYSTEM=1",
            "GIT_ATTR_NOSYSTEM=1",
            "GIT_TERMINAL_PROMPT=0",
            "GIT_NO_LAZY_FETCH=1",
        ] {
            assert!(env.contains(&format!(" {set} ")), "{set}: {call}");
        }
        // No variable of the daemon but its `PATH`.
        assert!(env.contains(" PATH="), "{call}");
        for name in [TAKEN, NOT_TAKEN, "HOME", "SLOT_ORDERS_FILE"] {
            assert!(!env.contains(&format!(" {name}=")), "{name}: {call}");
        }
        // In the tree git looks for no repository above it.
        if dir == t1 {
            let ceiling = format!(" GIT_CEILING_DIRECTORIES={trees} ");
            assert!(env.contains(&ceiling), "{call}: {env}");
        }
    }
}

/// As [`LEFT`], and the process it leaves keeps the lock of the order: the
/// standard input of the command, held as its descriptor 3.
const LEFT_WITH_THE_LOCK: &str = r#"echo run >> "$d/runs"
until [ -e "$d/go" ] || [ ! -d "$d" ]; do sleep 0.01; done
exec 3<&0
(until [ -e "$d/gone" ] || [ ! -d "$d" ]; do sleep 0.01; done) &"#;

#[test]
fn the_result_of_a_handed_over_check_is_saved_while_a_process_it_left_holds_the_lock() {
    let s = Service::start(&[("left", LEFT_WITH_THE_LOCK)]);
    let ask = check("o-1", "t1", &s.commit, "left");
    let mut caller = s.caller();
    caller.send(&ask);
    s.until("the check to start", || s.lines("runs") == 1);
    s.reload();
    s.await_next();
    // The command ends; the process it left runs on and holds the lock.
    s.release();
    s.await_state("o-1", "ended");
    let want = ended("look", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&s.ask(&look("o-1"))), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
    std::fs::write(s.root().join("gone"), "").unwrap();
}

#[test]
fn a_tree_in_the_folders_of_two_repositories_is_unknown_and_the_daemon_says_why() {
    // A second repository of the settings with the same folder of trees.
    let two = Options::default().last("\n[repository.other]\ntrees = \"{root}/trees\"\n");
    let s = Service::start_with(&[("noted", NOTED)], two, |_, _| {});
    s.ready();
    let want = refused("check", "o-1", "tree-unknown");
    let answer = s.ask(&check("o-1", "t1", &s.commit, "noted"));
    assert_eq!(parsed(&answer), want, "{}", s.log());
    let said = "tree t1: in the folders of more than one repository (demo, other)";
    assert!(s.log().contains(said), "{}", s.log());
    assert_eq!(s.lines("runs"), 0, "a command ran");
    assert!(s.job_log().is_empty(), "{:?}", s.job_log());
}

#[test]
fn a_caller_that_cuts_while_git_is_asked_about_its_tree_leaves_one_git_there() {
    let s = Service::start_wrapped(&[("noted", NOTED)], Options::default());
    s.second_tree();
    // git does not end in the tree `t1`.
    s.stall_git("rev-parse", "trees/t1");
    // Twenty callers send an order for `t1`, and each is gone when the next
    // one has sent.
    let mut before: Option<Caller> = None;
    for n in 1..=20 {
        let mut caller = s.caller();
        caller.send(&check(&format!("o-{n}"), "t1", &s.commit, "noted"));
        if n == 1 {
            s.until("git to be asked in t1", || s.lines("git-stalled") == 1);
        }
        drop(before.replace(caller));
    }
    drop(before);
    // One more stays and waits for its answer.
    let mut last = s.caller();
    last.send(&check("o-21", "t1", &s.commit, "noted"));
    // An order for the tree `t2` is carried out meanwhile, and a job of the
    // pool ends and is in the job log.
    let other = s.ask(&check("o-22", "t2", &s.commit, "noted"));
    assert_eq!(state_of(&other), "ended", "{}", s.log());
    let mut job = s.job(r#"echo run >> "$d/job""#);
    assert!(s.exit_of("a job of the pool", &mut job).success());
    assert_eq!(s.job_log().len(), 2, "{:?}", s.job_log());
    // One git process asks about `t1`: the one of the first order.
    assert_eq!(s.stalled(), 1, "{}", s.log());
    // When it goes on, the order that stayed is carried out. The callers
    // that went away left nothing under their ids.
    s.release_git();
    let answer = last.line();
    let want = ended("check", "o-21", job_of(&answer), &s.commit, 0, 0, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
    for id in ["o-1", "o-20"] {
        let unknown = refused("look", id, "id-unknown");
        assert_eq!(parsed(&s.ask(&look(id))), unknown, "{}", s.log());
    }
    assert_eq!(s.lines("runs"), 2);
}

#[test]
fn an_order_beyond_the_sixteen_questions_about_trees_is_refused_by_name() {
    let s = Service::start_wrapped(&[("noted", NOTED)], Options::default());
    // Seventeen trees, and git that does not end in any of them.
    for n in 2..=17 {
        s.tree_named(&format!("t{n}"));
    }
    s.stall_git("rev-parse", "");
    // Sixteen callers, each with an order for a tree of its own, are gone
    // while git is asked.
    let mut callers = Vec::new();
    for n in 1..=16 {
        let mut caller = s.caller();
        let (id, tree) = (format!("o-{n}"), format!("t{n}"));
        caller.send(&check(&id, &tree, &s.commit, "noted"));
        callers.push(caller);
    }
    s.until("git to be asked in sixteen trees", || {
        s.lines("git-stalled") == 16
    });
    drop(callers);
    // An order for one more tree is refused by name, and nothing is saved
    // under its id.
    let ask = check("o-17", "t17", &s.commit, "noted");
    let want = refused("check", "o-17", "pool-cannot-take");
    assert_eq!(parsed(&served(&s, &ask)), want, "{}", s.log());
    let unknown = refused("look", "o-17", "id-unknown");
    let looked = served(&s, &look("o-17"));
    assert_eq!(parsed(&looked), unknown, "{}", s.log());
    assert_eq!(s.lines("runs"), 0, "a command ran");
    // When git has ended in the sixteen trees, the same order is taken.
    s.release_git();
    s.until("a place among the questions", || {
        state_of(&served(&s, &ask)) == "ended"
    });
    assert_eq!(s.lines("runs"), 1);
}

/// A program named `systemd-run` for the daemon of a test that becomes the
/// command behind its `--` and starts no other program.
const BARE_LAUNCHER: &str = r#"#!/bin/sh
while [ "$1" != "--" ]; do shift; done
shift
exec "$@"
"#;

/// Makes the directory `bin` of the test in `root` one that can be the
/// whole `PATH` of a daemon: it gets `git` and `sh`, each a link to the
/// program of that name on the `PATH` of the test.
fn own_programs(root: &Path) {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["git", "sh"] {
        let mut found = std::env::split_paths(&path).map(|dir| dir.join(name));
        let real = found.find(|program| program.is_file()).expect(name);
        std::os::unix::fs::symlink(real, bin.join(name)).unwrap();
    }
}

/// The line of the daemon's log that names the order `id`.
fn said_of(s: &Service, id: &str) -> String {
    let log = s.log();
    let named = format!("order {id}:");
    let said = log.lines().find(|line| line.contains(&named));
    let said = said.unwrap_or_else(|| panic!("no line for {id}:\n{log}"));
    said.to_string()
}

#[test]
fn a_check_whose_launcher_is_not_there_is_refused_and_the_same_order_runs_it() {
    // A daemon that starts each command through `systemd-run`, with a
    // `PATH` of one directory that has no such program.
    let limit = Options::default()
        .arg("--memory-max")
        .arg("1G")
        .env("PATH", "{root}/bin");
    let s = Service::start_with(&[("noted", NOTED)], limit, |root, _| own_programs(root));
    s.ready();
    let ask = check("o-1", "t1", &s.commit, "noted");
    // The job ends before its command started: the order has no result,
    // and nothing is saved but its row.
    let want = refused("check", "o-1", "service-failed");
    assert_eq!(parsed(&s.ask(&ask)), want, "{}", s.log());
    let looked = interrupted("look", "o-1", 1);
    assert_eq!(parsed(&s.ask(&look("o-1"))), looked, "{}", s.log());
    assert_eq!(s.lines("runs"), 0, "a command ran");
    // The daemon's log names the id and the reason.
    let said = said_of(&s, "o-1");
    assert!(said.contains("systemd-run: not found in PATH"), "{said}");
    // With the launcher there, the same order runs the check as the same
    // job.
    let launcher = s.root().join("bin").join("systemd-run");
    std::fs::write(&launcher, BARE_LAUNCHER).unwrap();
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(&launcher, mode).unwrap();
    let want = ended("check", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&s.ask(&ask)), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
}

#[test]
fn a_check_without_a_free_descriptor_at_its_start_is_refused_and_the_same_order_runs_it() {
    let web = Options::default().web();
    let s = Service::start_with(&[("noted", NOTED)], web, |_, _| {});
    s.ready();
    // Two jobs hold the two slots of the pool, and the job of the check
    // waits for one.
    let (a, b) = (held("held-a"), held("held-b"));
    let mut jobs = [s.job(&a), s.job(&b)];
    s.until("the two jobs to run", || {
        s.lines("held-a") == 1 && s.lines("held-b") == 1
    });
    let ask = check("o-1", "t1", &s.commit, "noted");
    let mut caller = s.caller();
    caller.send(&ask);
    s.await_state("o-1", "running");
    let job = job_of(&s.ask(&look("o-1")));
    let queued = format!("/api/jobs/{job}");
    s.until("the job of the check to wait for its slots", || {
        let found = s.web(&queued);
        found.is_some_and(|row| row["state"] == "queued")
    });
    // From now on the daemon gets no descriptor: none for the lock of the
    // order, which the command has as its standard input.
    let (soft, hard) = s.open_files();
    s.limit_open_files(0, hard);
    // Under that limit the system refuses the pool's look at its tokens as
    // well. The pool says so, and the slots come to the job of the check
    // by the read without a look: the held jobs end after that line.
    s.until("the pool to say that its look is refused", || {
        s.log().contains("slot: jobserver: poll: ")
    });
    s.release();
    let answer = caller.line();
    s.limit_open_files(soft, hard);
    let want = refused("check", "o-1", "service-failed");
    assert_eq!(parsed(&answer), want, "{}", s.log());
    for held in &mut jobs {
        assert!(s.exit_of("a job of the pool", held).success());
    }
    // The daemon's log names the id and the reason: the job ended before
    // its command started, for the lock that could not be handed to it.
    let said = said_of(&s, "o-1");
    assert!(said.contains("ended before its command started"), "{said}");
    assert!(said.contains("the lock of the order"), "{said}");
    let looked = interrupted("look", "o-1", job);
    assert_eq!(parsed(&s.ask(&look("o-1"))), looked, "{}", s.log());
    assert_eq!(s.lines("runs"), 0, "a command ran");
    // The same order runs the check as the same job.
    let want = ended("check", "o-1", job, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&s.ask(&ask)), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
}

#[test]
fn a_check_cancelled_in_the_queue_is_refused_and_the_same_order_runs_it() {
    let web = Options::default().web();
    let s = Service::start_with(&[("noted", NOTED)], web, |_, _| {});
    s.ready();
    // Two jobs hold the two slots of the pool, and the job of the check
    // waits for one.
    let (a, b) = (held("held-a"), held("held-b"));
    let mut jobs = [s.job(&a), s.job(&b)];
    s.until("the two jobs to run", || {
        s.lines("held-a") == 1 && s.lines("held-b") == 1
    });
    let ask = check("o-1", "t1", &s.commit, "noted");
    let mut caller = s.caller();
    caller.send(&ask);
    s.await_state("o-1", "running");
    let job = job_of(&s.ask(&look("o-1")));
    let queued = format!("/api/jobs/{job}");
    s.until("the job of the check to wait for its slots", || {
        let found = s.web(&queued);
        found.is_some_and(|row| row["state"] == "queued")
    });
    // The daemon's user cancels the job there, with `slot cancel` at the
    // socket and the web view of the daemon of the test.
    let http = s.options.http.expect("the web view").to_string();
    let mut cancel = Command::new(SLOT);
    cancel
        .args(["cancel", &job.to_string(), "--http", &http])
        .env("SLOT_SOCKET", s.socket())
        .env("SLOT_CLUSTER_FILE", "off")
        .env_remove("SLOT_JOB")
        .env_remove("SLOT_HOST")
        .env_remove("SLOT_NODE")
        .env_remove("SLOT_PLACED")
        .stdin(Stdio::null());
    let cancelled = cancel.output().unwrap();
    assert_eq!(cancelled.status.code(), Some(0), "{cancelled:?}");
    // The order has no result: it is refused, and nothing is saved but its
    // row.
    let want = refused("check", "o-1", "service-failed");
    assert_eq!(parsed(&caller.line()), want, "{}", s.log());
    let looked = interrupted("look", "o-1", job);
    assert_eq!(parsed(&s.ask(&look("o-1"))), looked, "{}", s.log());
    assert_eq!(s.lines("runs"), 0, "a command ran");
    // The daemon's log names the id and the cancel.
    let said = said_of(&s, "o-1");
    let named = "was cancelled before its command started";
    assert!(said.contains(named), "{said}");
    // With a slot free, the same order runs the check as the same job.
    s.release();
    for held in &mut jobs {
        assert!(s.exit_of("a job of the pool", held).success());
    }
    let want = ended("check", "o-1", job, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&s.ask(&ask)), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
}

/// The command of a check that leaves in its copy a directory without the
/// right to write and one without any right, each with a file in it.
const CLOSED: &str = r#"echo run >> "$d/runs"
mkdir closed dark
echo x > closed/in
echo x > dark/in
chmod 555 closed
chmod 000 dark"#;

#[test]
fn a_check_after_one_that_left_directories_without_rights_runs_in_a_copy_of_the_commit() {
    let s = Service::start(&[("closed", CLOSED), ("noted", NOTED)]);
    let first = s.ask(&check("o-1", "t1", &s.commit, "closed"));
    let copy = s.root().join("state/orders-1/trees/t1/copy");
    let (closed, dark) = (copy.join("closed"), copy.join("dark"));
    let left = closed.is_dir() && dark.is_dir();
    let next = s.ask(&check("o-2", "t1", &s.commit, "noted"));
    // The directory of the test can be removed, whatever became of the two.
    for dir in [&closed, &dark] {
        if dir.is_dir() {
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(dir, mode).unwrap();
        }
    }
    assert_eq!(state_of(&first), "ended", "{}", s.log());
    assert!(left, "the first check left no such directories");
    // The next check runs in a copy that is the commit again.
    let want = ended("check", "o-2", job_of(&first) + 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&next), want, "{}", s.log());
    assert!(!closed.exists() && !dark.exists());
    assert_eq!(s.lines("runs"), 2);
}

#[test]
fn a_daemon_that_started_after_a_check_runs_no_git_for_the_usage_by_project() {
    let web = Options::default().web();
    let mut s = Service::start_with(&[("noted", NOTED)], web, |root, _| wrap_git(root));
    s.ready();
    let first = s.ask(&check("o-1", "t1", &s.commit, "noted"));
    assert_eq!(state_of(&first), "ended", "{}", s.log());
    s.kill_and_start_again();
    s.until("the web view", || s.web("/api/jobs").is_some());
    // The daemon that started asked git for its version. From here on
    // [`GIT`] notes no call.
    let before = s.git_calls().len();
    let usage = s.web("/api/usage?by=project");
    let usage = usage.expect("the usage of the web view");
    // One row: the job of the check, under the repository of the settings.
    assert_eq!(usage["rows"].as_array().map(Vec::len), Some(1), "{usage}");
    assert_eq!(usage["rows"][0]["key"], "demo", "{usage}");
    // A call more is named by its directory and its arguments.
    let calls = s.git_calls();
    let more = calls.iter().skip(before);
    let more: Vec<_> = more.map(|(dir, args, _)| (dir, args)).collect();
    assert_eq!(calls.len(), before, "{more:?}");
}

/// The command of a check that notes its run in the file `runs`, runs until
/// the file `go` is there, and leaves a process behind that keeps the lock
/// of the order, as its descriptor 3, until the file `gone` is there. The
/// command notes that process in the file `left-pid`. The `sleep 0.01`
/// paces the loops; no assertion waits on it.
const LEFT_BEHIND: &str = r#"echo run >> "$d/runs"
until [ -e "$d/go" ] || [ ! -d "$d" ]; do sleep 0.01; done
exec 3<&0
(until [ -e "$d/gone" ] || [ ! -d "$d" ]; do sleep 0.01; done) >/dev/null 2>&1 &
echo $! > "$d/left-pid""#;

#[test]
fn an_order_whose_tree_is_kept_by_a_process_that_a_check_left_is_refused_in_its_time() {
    // git has 10 s for a command on the copy, and an order has as long for
    // a lock that no check holds.
    let short = Options::default().env("SLOT_TEST_ORDERS_GIT_MS", "10000");
    let checks = [("left", LEFT_BEHIND), ("noted", NOTED)];
    let mut s = Service::start_with(&checks, short, |_, _| {});
    s.ready();
    let mut caller = s.caller();
    caller.send(&check("o-1", "t1", &s.commit, "left"));
    s.until("the check to start", || s.lines("runs") == 1);
    // The daemon is killed. The command ends after it and leaves a process
    // that holds the lock of its order.
    s.kill_and_start_again();
    s.release();
    s.until("the process the command left", || s.lines("left-pid") == 1);
    let left = std::fs::read_to_string(s.root().join("left-pid")).unwrap();
    let left = left.trim().to_string();
    assert_eq!(state_of(&s.ask(&look("o-1"))), "running", "{}", s.log());
    // An order for that tree waits for the lock, and not for good.
    let ask = check("o-2", "t1", &s.commit, "noted");
    let want = refused("check", "o-2", "service-failed");
    assert_eq!(parsed(&s.ask(&ask)), want, "{}", s.log());
    // The daemon's log names the order whose lock is held, and the process
    // that holds it.
    let said = said_of(&s, "o-2");
    assert!(said.contains("the lock of the order o-1"), "{said}");
    assert!(said.contains(&format!("process {left} ")), "{said}");
    // Nothing but the row of the order is saved, and its check did not run.
    let looked = s.ask(&look("o-2"));
    assert_eq!(state_of(&looked), "interrupted", "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
    // With the lock given back, the same order runs its check as the same
    // job.
    std::fs::write(s.root().join("gone"), "").unwrap();
    s.await_state("o-1", "interrupted");
    let want = ended("check", "o-2", job_of(&looked), &s.commit, 0, 0, 0);
    assert_eq!(parsed(&s.ask(&ask)), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 2);
}

#[test]
fn a_daemon_with_a_test_variable_says_its_name_and_the_limit_that_results() {
    // Without one of the three the daemon says no such line.
    let s = Service::start(&[("noted", NOTED)]);
    assert!(!s.log().contains("SLOT_TEST_ORDERS_"), "{}", s.log());
    drop(s);
    // With the three it says one line each before the service listens. A
    // shorter time is the limit; a longer one leaves the limit as it is.
    let set = Options::default()
        .env("SLOT_TEST_ORDERS_GIT_MS", "10000")
        .env("SLOT_TEST_ORDERS_HANDSHAKE_MS", "2500")
        .env("SLOT_TEST_ORDERS_SILENCE_MS", "86400000");
    let s = Service::start_with(&[("noted", NOTED)], set, |_, _| {});
    s.ready();
    let log = s.log();
    let head = log.split("slot: orders: listening on").next();
    let named = head.unwrap_or_default().lines();
    let named = named.filter(|line| line.contains("SLOT_TEST_ORDERS_"));
    let said: Vec<&str> = named.collect();
    let git = "git has 10000 ms for a question about a tree and 10000 ms on the copy";
    let handshake = "a handshake has 2500 ms";
    let silence = "a line of an order and the taking of an answer have 600000 ms each";
    let want = [
        format!("slot: orders: SLOT_TEST_ORDERS_GIT_MS is set: {git}"),
        format!("slot: orders: SLOT_TEST_ORDERS_HANDSHAKE_MS is set: {handshake}"),
        format!("slot: orders: SLOT_TEST_ORDERS_SILENCE_MS is set: {silence}"),
    ];
    assert_eq!(said, want, "{log}");
}

#[test]
fn a_copy_that_is_a_link_is_refused_and_nothing_is_removed_where_it_leads() {
    let s = Service::start_wrapped(&[("noted", NOTED)], Options::default());
    // A repository of the test with a commit and a file that no commit
    // holds. The copy of `t1` is a link to it.
    let other = s.root().join("other");
    std::fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q", "-b", "main"]);
    std::fs::write(other.join("a.txt"), "1\n").unwrap();
    git(&other, &["add", "a.txt"]);
    git(&other, &["commit", "-q", "-m", "one"]);
    let kept = git(&other, &["rev-parse", "HEAD"]);
    std::fs::write(other.join("left.txt"), "left\n").unwrap();
    let home = s.root().join("state/orders-1/trees/t1");
    std::fs::create_dir_all(&home).unwrap();
    let link = home.join("copy");
    std::os::unix::fs::symlink(&other, &link).unwrap();
    let before = s.git_calls().len();
    let answer = s.ask(&check("o-1", "t1", &s.commit, "noted"));
    // That repository has its `.git`, its commit and that file.
    assert!(other.join(".git").is_dir(), "{}", s.log());
    assert_eq!(git(&other, &["rev-parse", "HEAD"]), kept);
    let left = std::fs::read_to_string(other.join("left.txt"));
    assert_eq!(left.ok().as_deref(), Some("left\n"));
    // The order is refused, and the daemon's log names the id and the link.
    let want = refused("check", "o-1", "service-failed");
    assert_eq!(parsed(&answer), want, "{}", s.log());
    let said = said_of(&s, "o-1");
    assert!(said.contains(link.to_str().unwrap()), "{said}");
    // git was asked about the tree and started for nothing else, and no
    // command ran.
    let calls = s.git_calls();
    let more = calls.iter().skip(before);
    let more: Vec<_> = more.map(|(dir, args, _)| (dir, args)).collect();
    let asked = more.iter().all(|(_, args)| args.contains("rev-parse"));
    assert!(asked, "{more:?}");
    assert_eq!(s.lines("runs"), 0, "a command ran");
    assert!(s.job_log().is_empty(), "{:?}", s.job_log());
}

#[test]
fn a_link_with_the_name_of_the_count_at_the_start_is_replaced_and_not_written() {
    let s = Service::start(&[("noted", NOTED)]);
    // The home of `t1` has a link with the name of the file that keeps the
    // changed files at the start of a check. It leads to a file of the
    // test.
    let target = s.root().join("target");
    std::fs::write(&target, "kept\n").unwrap();
    let home = s.root().join("state/orders-1/trees/t1");
    std::fs::create_dir_all(&home).unwrap();
    let count = home.join("changed-at-start");
    std::os::unix::fs::symlink(&target, &count).unwrap();
    let answer = s.ask(&check("o-1", "t1", &s.commit, "noted"));
    // The file of the test is as it was.
    let found = std::fs::read_to_string(&target);
    assert_eq!(found.ok().as_deref(), Some("kept\n"), "{}", s.log());
    // The check ran, and its result has no changed file at the start.
    let want = ended("check", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
    // The count is kept in a file of its own, which has the name now.
    let kept = std::fs::symlink_metadata(&count).unwrap();
    assert!(kept.is_file(), "{kept:?}");
    assert_eq!(std::fs::read_to_string(&count).unwrap(), "0\n");
}

/// The settings name port 0 ([`LISTEN`]): the system gives the service a
/// free port, the daemon says on its standard error which one, and a caller
/// orders a check there.
#[test]
fn a_service_on_port_0_says_the_port_the_system_gave_it() {
    let s = Service::start(&[("noted", NOTED)]);
    assert_ne!(s.addr().port(), 0, "{}", s.log());
    let answer = s.ask(&check("o-1", "t1", &s.commit, "noted"));
    let want = ended("check", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&answer), want, "{}", s.log());
}

/// The line of the order that asks for the output of an ended check.
fn show(id: &str) -> String {
    format!(r#"{{"version":1,"order":"show","id":"{id}"}}"#) + "\n"
}

/// The SHA-256 of the file `path` as the program `sha256sum` says it;
/// empty without the file.
fn sha256_of(path: &Path) -> String {
    let mut sum = Command::new("sha256sum");
    let out = sum.arg(path).stderr(Stdio::null()).output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    let sum = said.split_whitespace().next();
    sum.unwrap_or_default().to_string()
}

/// The file the daemon of `s` keeps the output of the order `id` in.
fn output_of(s: &Service, id: &str) -> PathBuf {
    s.root().join("state/orders-1/output").join(id)
}

/// The line that answers the order `show` of the id `id` with the file
/// `path` as it is now, of whose output the limit left out `left_out`
/// octets: the fields in their order, without a space.
fn shown(id: &str, path: &Path, left_out: usize) -> String {
    let length = std::fs::metadata(path).map_or(0, |meta| meta.len());
    let (at, sha256) = (path.display(), sha256_of(path));
    let head = format!(r#"{{"version":1,"service":"slot","ok":true,"order":"show","id":"{id}","#);
    let file = format!(r#""state":"shown","path":"{at}","length":{length},"sha256":"{sha256}","#);
    format!("{head}{file}\"left_out\":{left_out}}}\n")
}

/// The command of a check that notes its run in the file `runs`, says two
/// lines on its standard output and the name of a case that failed on its
/// standard error, and ends with 1.
const SAID: &str = r#"echo run >> "$d/runs"; echo "first line"; echo "second line"
echo "test cases::red ... FAILED" >&2; exit 1"#;

/// What [`SAID`] says on its two outputs, line for line.
const SAID_LINES: [&str; 3] = [
    "first line\n",
    "second line\n",
    "test cases::red ... FAILED\n",
];

#[test]
fn the_show_of_an_ended_check_names_the_file_of_its_output_and_holds_none_of_its_text() {
    let s = Service::start(&[("said", SAID)]);
    let first = s.ask(&check("o-1", "t1", &s.commit, "said"));
    let want = ended("check", "o-1", 1, &s.commit, 0, 0, 1);
    assert_eq!(parsed(&first), want, "{}", s.log());
    // The answer names the file, its length and its SHA-256, and how many
    // octets the limit left out: one line, the fields in their order.
    let path = output_of(&s, "o-1");
    let answer = s.ask(&show("o-1"));
    assert_eq!(answer, shown("o-1", &path, 0), "{}", s.log());
    assert!(answer.len() <= 4096, "{answer}");
    // The file is below the daemon's state directory, outside the tree and
    // the copy of its commit, a regular file for its owner alone.
    let meta = std::fs::symlink_metadata(&path).unwrap();
    assert!(meta.is_file(), "{meta:?}");
    assert_eq!(meta.permissions().mode() & 0o7777, 0o600);
    // It holds what the command said on its two outputs, each in its order.
    let text = std::fs::read_to_string(&path).unwrap();
    let at = SAID_LINES.map(|line| text.find(line));
    assert!(at.iter().all(Option::is_some), "{text:?}");
    assert!(at[0] < at[1], "{text:?}");
    assert_eq!(text.len(), SAID_LINES.concat().len(), "{text:?}");
    // No text of the output is in an answer or in what the daemon says.
    let said = s.log();
    for word in ["first line", "second line", "cases::red", "FAILED"] {
        assert!(!answer.contains(word), "{answer}");
        assert!(!first.contains(word), "{first}");
        assert!(!said.contains(word), "{said}");
    }
    // The same order again reads the same answer, octet for octet, on a
    // connection of its own and on one that had another order before.
    assert_eq!(s.ask(&show("o-1")), answer);
    let mut caller = s.caller();
    caller.ask(&look("o-1"));
    assert_eq!(caller.ask(&show("o-1")), answer);
    assert_eq!(s.lines("runs"), 1);
}

/// The command of a check that says 100 numbered lines and the name of a
/// case that failed on its standard output, and ends with 1.
const LONG: &str = r#"i=0; while [ $i -lt 100 ]; do echo "line $i of the output"; i=$((i+1)); done
echo "test cases::red ... FAILED"; exit 1"#;

#[test]
fn an_output_over_the_limit_of_the_settings_keeps_its_end_and_says_what_was_left_out() {
    let limit = Options::first("output_octets = 64\n");
    let s = Service::start_with(&[("long", LONG)], limit, |_, _| {});
    s.ready();
    let first = s.ask(&check("o-1", "t1", &s.commit, "long"));
    let want = ended("check", "o-1", 1, &s.commit, 0, 0, 1);
    assert_eq!(parsed(&first), want, "{}", s.log());
    let mut all = String::new();
    for i in 0..100 {
        all.push_str("line ");
        all.push_str(&i.to_string());
        all.push_str(" of the output\n");
    }
    all.push_str("test cases::red ... FAILED\n");
    // The file has the last 64 octets of the output: the name of the case
    // that failed stands at its end. The answer says how many were left out.
    let path = output_of(&s, "o-1");
    let answer = s.ask(&show("o-1"));
    assert_eq!(answer, shown("o-1", &path, all.len() - 64), "{}", s.log());
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text, all[all.len() - 64..]);
    assert!(text.ends_with("test cases::red ... FAILED\n"), "{text:?}");
}

#[test]
fn the_same_show_after_a_kill_of_the_daemon_gives_the_same_answer_and_the_same_file() {
    let mut s = Service::start(&[("said", SAID)]);
    let first = s.ask(&check("o-1", "t1", &s.commit, "said"));
    let path = output_of(&s, "o-1");
    let answer = s.ask(&show("o-1"));
    assert_eq!(answer, shown("o-1", &path, 0), "{}", s.log());
    let text = std::fs::read(&path).unwrap();
    let written = std::fs::metadata(&path).unwrap().modified().unwrap();
    s.kill_and_start_again();
    // The daemon that starts reads the same answer for the same order, and
    // the file is the one that was written: nothing wrote it again.
    assert_eq!(s.ask(&show("o-1")), answer, "{}", s.log());
    assert_eq!(std::fs::read(&path).unwrap(), text);
    let found = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert_eq!(found, written);
    // The check did not run again, and its result reads as before.
    assert_eq!(s.ask(&check("o-1", "t1", &s.commit, "said")), first);
    assert_eq!(s.lines("runs"), 1);
}

#[test]
fn an_output_that_somebody_changed_or_removed_is_gone_and_is_not_written_again() {
    let mut s = Service::start(&[("said", SAID)]);
    s.ask(&check("o-1", "t1", &s.commit, "said"));
    let path = output_of(&s, "o-1");
    let answer = s.ask(&show("o-1"));
    assert_eq!(answer, shown("o-1", &path, 0), "{}", s.log());
    let text = std::fs::read(&path).unwrap();
    let gone = refused("show", "o-1", "output-gone");
    // Other octets of the same length, and other octets of another length:
    // the file is not the one of the answer, and it stays as it was left.
    for other in ["x".repeat(text.len()), "another text\n".to_string()] {
        std::fs::write(&path, &other).unwrap();
        assert_eq!(parsed(&s.ask(&show("o-1"))), gone, "{}", s.log());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), other);
    }
    // With the octets of the answer in it again, it is that file again.
    std::fs::write(&path, &text).unwrap();
    assert_eq!(s.ask(&show("o-1")), answer, "{}", s.log());
    // A file that is removed is gone, also for the daemon that starts next:
    // the output cannot be made again, and no file is written.
    std::fs::remove_file(&path).unwrap();
    assert_eq!(parsed(&s.ask(&show("o-1"))), gone, "{}", s.log());
    s.kill_and_start_again();
    assert_eq!(parsed(&s.ask(&show("o-1"))), gone, "{}", s.log());
    assert!(!path.exists(), "{}", s.log());
    assert_eq!(s.lines("runs"), 1);
}

#[test]
fn an_output_beyond_the_kept_outputs_of_the_settings_is_removed_and_its_show_is_refused() {
    let kept = Options::first("kept_outputs = 2\n");
    let mut s = Service::start_with(&[("said", SAID)], kept, |_, _| {});
    s.ready();
    for (id, job) in [("o-1", 1), ("o-2", 2)] {
        let first = s.ask(&check(id, "t1", &s.commit, "said"));
        let want = ended("check", id, job, &s.commit, 0, 0, 1);
        assert_eq!(parsed(&first), want, "{}", s.log());
        let path = output_of(&s, id);
        assert_eq!(s.ask(&show(id)), shown(id, &path, 0), "{}", s.log());
    }
    // The third output is one more than the settings keep: the oldest goes.
    s.ask(&check("o-3", "t1", &s.commit, "said"));
    let gone = refused("show", "o-1", "output-gone");
    for _ in 0..2 {
        assert_eq!(parsed(&s.ask(&show("o-1"))), gone, "{}", s.log());
        assert!(!output_of(&s, "o-1").exists(), "{}", s.log());
        for id in ["o-2", "o-3"] {
            let path = output_of(&s, id);
            assert_eq!(s.ask(&show(id)), shown(id, &path, 0), "{}", s.log());
        }
        // The daemon that starts next reads the same.
        s.kill_and_start_again();
    }
    // The result of the check whose output is gone reads as before.
    let want = ended("look", "o-1", 1, &s.commit, 0, 0, 1);
    assert_eq!(parsed(&s.ask(&look("o-1"))), want, "{}", s.log());
}

#[test]
fn a_check_that_runs_an_unknown_id_and_another_caller_are_each_refused_by_name() {
    let script = format!("echo \"a line of the output\"; {}", held("runs"));
    let s = Service::start(&[("held", script.as_str())]);
    // An id that no order had.
    let unknown = refused("show", "o-0", "id-unknown");
    assert_eq!(parsed(&s.ask(&show("o-0"))), unknown, "{}", s.log());
    // A check that runs.
    let mut first = s.caller();
    first.send(&check("o-1", "t1", &s.commit, "held"));
    s.until("the check to start", || s.lines("runs") == 1);
    let runs = refused("show", "o-1", "check-not-ended");
    assert_eq!(parsed(&s.ask(&show("o-1"))), runs, "{}", s.log());
    // A caller with another certificate that the service takes: it did not
    // order that check, while it runs and when it ended.
    let capital = (&*s.tls.capital_certificate, &*s.tls.capital_key);
    let other = refused("show", "o-1", "id-of-other-caller");
    assert_eq!(parsed(&read_as(&s, capital, &show("o-1"))), other);
    s.release();
    let want = ended("check", "o-1", 1, &s.commit, 0, 0, 0);
    assert_eq!(parsed(&first.line()), want, "{}", s.log());
    assert_eq!(parsed(&read_as(&s, capital, &show("o-1"))), other);
    // An id that no order had is unknown to that caller too.
    assert_eq!(parsed(&read_as(&s, capital, &show("o-0"))), unknown);
    // The caller that ordered the check reads the file, on the connection
    // of its order and on another one.
    let path = output_of(&s, "o-1");
    let answer = shown("o-1", &path, 0);
    assert_eq!(first.ask(&show("o-1")), answer, "{}", s.log());
    assert_eq!(s.ask(&show("o-1")), answer, "{}", s.log());
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text, "a line of the output\n");
    // The question about the id is every caller's, as before.
    let looked = read_as(&s, capital, &look("o-1"));
    assert_eq!(state_of(&looked), "ended", "{looked}");
}

#[test]
fn a_check_without_a_result_has_no_output_to_show() {
    let gone = ("gone", "program:no-such-program-of-a-test");
    let s = Service::start(&[gone, ("noted", NOTED)]);
    // A check whose command did not start: the order has no result.
    let failed = refused("check", "o-1", "service-failed");
    let answer = s.ask(&check("o-1", "t1", &s.commit, "gone"));
    assert_eq!(parsed(&answer), failed, "{}", s.log());
    let none = refused("show", "o-1", "check-without-result");
    assert_eq!(parsed(&s.ask(&show("o-1"))), none, "{}", s.log());
    // An order whose first answer is a lasting refusal: no check ran.
    let lasting = refused("check", "o-2", "commit-not-held");
    let answer = s.ask(&check("o-2", "t1", &s.parent, "noted"));
    assert_eq!(parsed(&answer), lasting, "{}", s.log());
    let none = refused("show", "o-2", "check-without-result");
    assert_eq!(parsed(&s.ask(&show("o-2"))), none, "{}", s.log());
    // No file is kept for either.
    for id in ["o-1", "o-2"] {
        assert!(!output_of(&s, id).exists(), "{id}");
    }
    assert_eq!(s.lines("runs"), 0);
}

#[test]
fn the_output_of_a_check_that_a_reload_handed_over_is_shown_whole() {
    let script = format!(
        "echo \"before the reload\"; {}; echo \"after the reload\"; exit 1",
        held("runs")
    );
    let s = Service::start(&[("held", script.as_str())]);
    let mut caller = s.caller();
    caller.send(&check("o-1", "t1", &s.commit, "held"));
    s.until("the check to start", || s.lines("runs") == 1);
    s.reload();
    s.await_next();
    let runs = refused("show", "o-1", "check-not-ended");
    assert_eq!(parsed(&s.ask(&show("o-1"))), runs, "{}", s.log());
    s.release();
    s.await_state("o-1", "ended");
    let want = ended("look", "o-1", 1, &s.commit, 0, 0, 1);
    assert_eq!(parsed(&s.ask(&look("o-1"))), want, "{}", s.log());
    // The file holds what the command said before the reload and after it.
    let path = output_of(&s, "o-1");
    assert_eq!(s.ask(&show("o-1")), shown("o-1", &path, 0), "{}", s.log());
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text, "before the reload\nafter the reload\n");
    assert_eq!(s.lines("runs"), 1);
}

#[test]
fn a_limit_of_the_outputs_that_keeps_none_leaves_the_listener_off() {
    let limits = [
        ("output_octets = 0\n", "output_octets: 0 keeps no output"),
        ("kept_outputs = 0\n", "kept_outputs: 0 keeps no output"),
    ];
    for (line, why) in limits {
        let s = Service::start_with(&[("noted", NOTED)], Options::first(line), |_, _| {});
        s.assert_no_order_is_taken(why);
    }
}

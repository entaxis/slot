//! What the compile cache did for one job (`slot __cache-count`).
//!
//! A cargo job in a tree view ([`crate::view`]) compiles in its own sccache
//! clients (`SCCACHE_CLIENT_SIDE=1`). Each client looks its entry up in the
//! server's store, compiles on a miss, stores the result, and ends by
//! sending the server what it counted for that one compile (sccache's
//! `RecordStats` request). The server only adds that to its totals, which
//! every job on the machine shares.
//!
//! `slot __cache-count` runs the job's command with the clients pointed at a
//! socket of its own (`SCCACHE_SERVER_UDS`). It passes every byte between
//! that socket and the real server unchanged, adds up the `RecordStats`
//! requests on the way, and when the command ends writes the sums
//! ([`CacheCounts`]) to a file the daemon puts into the job's record. When
//! the server cannot be reached as the job starts, the clients keep their
//! own address and no file is written.
//!
//! sccache frames each request as a 4-byte big-endian length and the
//! request in bincode 1 (`src/protocol.rs`, `src/server.rs` `ServerStats`
//! of sccache 0.18): [`record_stats`] reads the counters at the front of the
//! request and nothing after them. A request it cannot read is passed on
//! and not counted.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// The variable that points an sccache client at a Unix socket.
pub const UDS_ENV: &str = "SCCACHE_SERVER_UDS";
/// The variable that names the port of an sccache server.
pub const PORT_ENV: &str = "SCCACHE_SERVER_PORT";

/// `RecordStats`, the twelfth variant of sccache's `Request`.
const RECORD_STATS: u32 = 11;
/// The largest `RecordStats` request read whole; a larger frame is passed
/// on without being read.
const MAX_STATS_FRAME: usize = 1 << 20;

/// What the compile cache did for a job's compiles, as its sccache clients
/// reported each compile to the server ([`Job::cache`](crate::types::Job)).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(default)]
pub struct CacheCounts {
    /// Compiles answered from the cache, every language.
    #[ts(type = "number")]
    pub hits: u64,
    /// Compiles that ran after a miss, every language.
    #[ts(type = "number")]
    pub misses: u64,
    /// Calls sccache cannot cache (its arguments say so, or the compile's
    /// result).
    #[ts(type = "number")]
    pub not_cacheable: u64,
    /// Entries stored after a miss.
    #[ts(type = "number")]
    pub writes: u64,
    /// Lookups and stores that failed or timed out.
    #[ts(type = "number")]
    pub errors: u64,
}

impl std::ops::AddAssign for CacheCounts {
    fn add_assign(&mut self, o: Self) {
        self.hits += o.hits;
        self.misses += o.misses;
        self.not_cacheable += o.not_cacheable;
        self.writes += o.writes;
        self.errors += o.errors;
    }
}

/// bincode 1 with its default options: fixed-width little-endian integers,
/// `u64` lengths, `u32` enum variants.
struct Bincode<'a> {
    b: &'a [u8],
}

impl Bincode<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.b.len() < n {
            return None;
        }
        let (h, t) = self.b.split_at(n);
        self.b = t;
        Some(h)
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    /// A `HashMap<String, u64>`: the sum of its values.
    fn map_sum(&mut self) -> Option<u64> {
        let n = self.u64()?;
        let mut sum = 0u64;
        for _ in 0..n {
            let len = usize::try_from(self.u64()?).ok()?;
            std::str::from_utf8(self.take(len)?).ok()?;
            sum = sum.saturating_add(self.u64()?);
        }
        Some(sum)
    }

    /// sccache's `PerLanguageCount`: `counts` by language, then
    /// `adv_counts` by language and compiler; the sum of `counts`.
    fn per_language(&mut self) -> Option<u64> {
        let all = self.map_sum()?;
        self.map_sum()?;
        Some(all)
    }
}

/// The counters of one sccache request, when it is `RecordStats`: the
/// payload of one frame, without its length.
pub fn record_stats(frame: &[u8]) -> Option<CacheCounts> {
    let mut r = Bincode { b: frame };
    if r.u32()? != RECORD_STATS {
        return None;
    }
    let _compile_requests = r.u64()?;
    let _unsupported_compiler = r.u64()?;
    let _not_compile = r.u64()?;
    let not_cacheable_calls = r.u64()?;
    let _executed = r.u64()?;
    let cache_errors = r.per_language()?;
    let hits = r.per_language()?;
    let misses = r.per_language()?;
    let timeouts = r.u64()?;
    let read_errors = r.u64()?;
    let not_cacheable_compiles = r.u64()?;
    let _forced_recaches = r.u64()?;
    let write_errors = r.u64()?;
    let writes = r.u64()?;
    Some(CacheCounts {
        hits,
        misses,
        not_cacheable: not_cacheable_calls + not_cacheable_compiles,
        writes,
        errors: cache_errors + timeouts + read_errors + write_errors,
    })
}

/// Where the job's sccache server listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Upstream {
    /// A TCP port on the loopback address.
    Port(u16),
    /// A Unix socket.
    Uds(PathBuf),
}

impl Upstream {
    /// The server a job with environment `env` (`KEY=VALUE`) would use: its
    /// `SCCACHE_SERVER_UDS`, else its `SCCACHE_SERVER_PORT`, else sccache's
    /// default port.
    pub fn of(env: &[String]) -> Self {
        let get = |k: &str| {
            env.iter()
                .rev()
                .find_map(|e| e.strip_prefix(k)?.strip_prefix('='))
                .filter(|v| !v.is_empty())
        };
        if let Some(p) = get(UDS_ENV) {
            return Self::Uds(p.into());
        }
        Self::Port(crate::sccache::port_number(get(PORT_ENV).unwrap_or("")))
    }

    /// `--upstream`'s text: the port, or the socket's absolute path.
    pub fn arg(&self) -> String {
        match self {
            Self::Port(p) => p.to_string(),
            Self::Uds(p) => p.display().to_string(),
        }
    }

    /// Reads [`Upstream::arg`]'s text.
    pub fn parse(s: &str) -> Result<Self, String> {
        if s.starts_with('/') {
            return Ok(Self::Uds(s.into()));
        }
        s.parse()
            .map(Self::Port)
            .map_err(|_| format!("{s}: neither a port nor an absolute socket path"))
    }

    fn connect(&self) -> io::Result<Stream> {
        match self {
            Self::Port(p) => TcpStream::connect(("127.0.0.1", *p)).map(Stream::Tcp),
            Self::Uds(p) => UnixStream::connect(p).map(Stream::Unix),
        }
    }
}

enum Stream {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::Unix(s) => s.flush(),
        }
    }
}

/// Reads exactly `buf.len()` bytes; `Ok(false)` at a clean end before the
/// first byte.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    let mut at = 0;
    while at < buf.len() {
        match r.read(&mut buf[at..]) {
            Ok(0) if at == 0 => return Ok(false),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => at += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// Copies exactly `n` bytes from `r` to `w`.
fn copy_exact(r: &mut impl Read, w: &mut impl Write, n: u64) -> io::Result<()> {
    if io::copy(&mut r.take(n), w)? < n {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// One frame of sccache's protocol, as far as the relay reads it: its
/// length, its first bytes (the whole frame when it is small) and the
/// variant those name.
struct Head {
    len: [u8; 4],
    bytes: Vec<u8>,
}

impl Head {
    /// Reads a frame's length and its first bytes; `Ok(None)` at a clean
    /// end.
    fn read(r: &mut impl Read, whole_up_to: usize) -> io::Result<Option<Self>> {
        let mut len = [0u8; 4];
        if !read_full(r, &mut len)? {
            return Ok(None);
        }
        let n = u32::from_be_bytes(len) as usize;
        let mut bytes = vec![0u8; if n <= whole_up_to { n } else { 8.min(n) }];
        if !read_full(r, &mut bytes)? && n > 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(Some(Self { len, bytes }))
    }

    fn rest(&self) -> u64 {
        u64::from(u32::from_be_bytes(self.len)) - self.bytes.len() as u64
    }

    /// The `u32` at `at`, a bincode variant.
    fn word(&self, at: usize) -> Option<u32> {
        Some(u32::from_le_bytes(
            self.bytes.get(at..at + 4)?.try_into().ok()?,
        ))
    }

    /// Writes the frame to `w`, its rest copied from `r`.
    fn pass(&self, r: &mut impl Read, w: &mut impl Write) -> io::Result<()> {
        w.write_all(&self.len)?;
        w.write_all(&self.bytes)?;
        copy_exact(r, w, self.rest())?;
        w.flush()
    }
}

/// sccache's `Request::Compile`: answered by `Response::Compile`, and by a
/// second frame when that says the compile started.
const COMPILE: u32 = 4;
/// sccache's `Request::StoragePutRaw`.
const PUT_RAW: u32 = 8;

/// The answer the relay gives in the server's place once the server is
/// gone: an error to a store, so the client counts a write error, and the
/// acknowledgement of `RecordStats`, so the client's counts still arrive.
/// `None` for every other request.
fn answer_without_server(request: Option<u32>) -> Option<Vec<u8>> {
    let mut b = Vec::new();
    match request {
        Some(PUT_RAW) => {
            let msg = b"slot: the compile cache server ended the connection";
            b.extend_from_slice(&9u32.to_le_bytes());
            b.extend_from_slice(&1u32.to_le_bytes());
            b.extend_from_slice(&(msg.len() as u64).to_le_bytes());
            b.extend_from_slice(msg);
        }
        Some(RECORD_STATS) => b.extend_from_slice(&12u32.to_le_bytes()),
        _ => return None,
    }
    let mut frame = (b.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(&b);
    Some(frame)
}

/// Passes one client's requests to the server and each answer back, one
/// request at a time as sccache's client sends them, every frame unchanged.
/// A `RecordStats` is counted before it goes on. When the server ends the
/// connection, a store and a `RecordStats` are answered in its place
/// ([`answer_without_server`]) and any other request ends the client's
/// connection.
fn relay(mut client: UnixStream, upstream: &Upstream, counts: &Mutex<CacheCounts>) {
    let mut up = upstream.connect().ok();
    while let Ok(Some(req)) = Head::read(&mut client, MAX_STATS_FRAME) {
        if let Some(c) = record_stats(&req.bytes) {
            *counts.lock().expect("cache counts lock") += c;
        }
        let tag = req.word(0);
        // The whole request is read from the client, whether or not the
        // server takes it.
        match send(&req, &mut client, up.as_mut()) {
            Ok(true) => {}
            Ok(false) => up = None,
            Err(_) => break,
        }
        if let Some(u) = up.as_mut() {
            // Nothing reached the client yet when the answer's head cannot
            // be read: the relay may still answer in the server's place.
            if let Ok(Some(first)) = Head::read(u, 0) {
                let more =
                    tag == Some(COMPILE) && first.word(0) == Some(0) && first.word(4) == Some(0);
                let sent = first.pass(u, &mut client).is_ok()
                    && (!more
                        || Head::read(u, 0)
                            .ok()
                            .flatten()
                            .is_some_and(|h| h.pass(u, &mut client).is_ok()));
                if sent {
                    continue;
                }
                break;
            }
            up = None;
        }
        match answer_without_server(tag) {
            Some(a) if client.write_all(&a).is_ok() => {}
            _ => break,
        }
    }
    let _ = client.shutdown(Shutdown::Both);
}

/// Reads request `req`'s rest from the client and writes the request to
/// the server while it takes it. `Ok(false)` when there is no server or it
/// stopped taking the request; `Err` when the client's side broke.
fn send(req: &Head, client: &mut UnixStream, mut up: Option<&mut Stream>) -> io::Result<bool> {
    let mut put = |b: &[u8]| {
        if let Some(u) = up.as_mut()
            && u.write_all(b).is_err()
        {
            up = None;
        }
    };
    put(&req.len);
    put(&req.bytes);
    let mut left = req.rest();
    let mut buf = vec![0u8; 64 << 10];
    while left > 0 {
        let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = match client.read(&mut buf[..want]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        put(&buf[..n]);
        left -= n as u64;
    }
    drop(put);
    Ok(up.is_some_and(|u| u.flush().is_ok()))
}

/// A socket that passes sccache clients on to their server and counts
/// what they report.
pub struct Counter {
    listen: PathBuf,
    counts: Arc<Mutex<CacheCounts>>,
}

impl Counter {
    /// Listens at `listen` for clients of `upstream`; `None` when
    /// `upstream` cannot be reached or `listen` cannot be made.
    pub fn start(listen: &Path, upstream: &Upstream) -> Option<Self> {
        upstream.connect().ok()?;
        let _ = std::fs::remove_file(listen);
        let l = UnixListener::bind(listen).ok()?;
        let counts = Arc::new(Mutex::new(CacheCounts::default()));
        let (up, c) = (upstream.clone(), Arc::clone(&counts));
        std::thread::spawn(move || {
            for client in l.incoming().flatten() {
                let (up, c) = (up.clone(), Arc::clone(&c));
                std::thread::spawn(move || relay(client, &up, &c));
            }
        });
        Some(Self {
            listen: listen.to_path_buf(),
            counts,
        })
    }

    /// The sums so far.
    pub fn counts(&self) -> CacheCounts {
        *self.counts.lock().expect("cache counts lock")
    }
}

impl Drop for Counter {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.listen);
    }
}

/// Runs `command` with its sccache clients counted through a socket at
/// `listen` that leads to `upstream` ([`Counter`]), then writes the counts
/// to `out` as JSON. Returns the command's exit code (128 + the signal that
/// ended it). Without a counter the command runs with its own sccache
/// address and `out` is not written.
pub fn run(listen: &Path, upstream: &Upstream, out: &Path, command: &[OsString]) -> i32 {
    let Some((program, args)) = command.split_first() else {
        eprintln!("slot: __cache-count: no command");
        return 2;
    };
    let counter = Counter::start(listen, upstream);
    let mut cmd = Command::new(program);
    cmd.args(args);
    if counter.is_some() {
        cmd.env(UDS_ENV, listen);
    }
    let code = match cmd.status() {
        Ok(s) => s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0)),
        Err(e) => {
            eprintln!("slot: {}: {e}", program.to_string_lossy());
            127
        }
    };
    if let Some(c) = counter {
        let tmp = out.with_extension("tmp");
        if let Ok(text) = serde_json::to_vec(&c.counts())
            && std::fs::write(&tmp, text).is_ok()
        {
            let _ = std::fs::rename(&tmp, out);
        }
    }
    code
}

/// The path of the running binary `exe` (`std::env::current_exe`) without
/// the ` (deleted)` Linux appends once an upgrade replaced the file: the
/// new binary at that path then runs the counter.
pub fn live_path(exe: &Path) -> PathBuf {
    let s = exe.to_string_lossy();
    PathBuf::from(s.strip_suffix(" (deleted)").unwrap_or(&s).to_string())
}

/// The counts `run` wrote to `path`, and the file removed.
pub fn take(path: &Path) -> Option<CacheCounts> {
    let text = std::fs::read(path).ok()?;
    let _ = std::fs::remove_file(path);
    serde_json::from_slice(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// bincode 1 of sccache 0.18's `Request::RecordStats` with these
    /// counters, every other one 0, then the rest of `ServerStats`.
    fn stats_frame(c: &CacheCounts, langs: &[(&str, u64, u64)]) -> Vec<u8> {
        let mut b = Vec::new();
        let u64 = |b: &mut Vec<u8>, v: u64| b.extend_from_slice(&v.to_le_bytes());
        let map = |b: &mut Vec<u8>, kv: &[(String, u64)]| {
            b.extend_from_slice(&(kv.len() as u64).to_le_bytes());
            for (k, v) in kv {
                b.extend_from_slice(&(k.len() as u64).to_le_bytes());
                b.extend_from_slice(k.as_bytes());
                b.extend_from_slice(&v.to_le_bytes());
            }
        };
        let per = |b: &mut Vec<u8>, pick: &dyn Fn(&(&str, u64, u64)) -> u64| {
            let counts: Vec<(String, u64)> =
                langs.iter().map(|l| (l.0.to_string(), pick(l))).collect();
            let adv: Vec<(String, u64)> = langs
                .iter()
                .map(|l| (format!("{} [x]", l.0), pick(l)))
                .collect();
            map(b, &counts);
            map(b, &adv);
        };
        b.extend_from_slice(&RECORD_STATS.to_le_bytes());
        u64(&mut b, 0);
        u64(&mut b, 0);
        u64(&mut b, 0);
        u64(&mut b, c.not_cacheable);
        u64(&mut b, c.misses);
        per(&mut b, &|_| 0);
        per(&mut b, &|l| l.1);
        per(&mut b, &|l| l.2);
        for v in [0, 0, 0, 0, c.errors, c.writes, 3, 0, 4, 0] {
            u64(&mut b, v);
        }
        b.extend_from_slice(b"rest of the stats");
        b
    }

    #[test]
    fn a_record_stats_request_gives_its_counters() {
        let want = CacheCounts {
            hits: 5,
            misses: 3,
            not_cacheable: 1,
            writes: 3,
            errors: 2,
        };
        let frame = stats_frame(&want, &[("Rust", 4, 3), ("C/C++", 1, 0)]);
        assert_eq!(record_stats(&frame), Some(want));
    }

    #[test]
    fn other_requests_and_cut_frames_give_nothing() {
        let frame = stats_frame(&CacheCounts::default(), &[("Rust", 1, 0)]);
        let mut other = frame.clone();
        other[0] = 8;
        assert_eq!(record_stats(&other), None);
        assert_eq!(record_stats(&frame[..40]), None);
        assert_eq!(record_stats(&[]), None);
    }

    #[test]
    fn the_server_of_a_job_is_its_socket_else_its_port_else_the_default() {
        let env = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        assert_eq!(Upstream::of(&env(&[])), Upstream::Port(4226));
        assert_eq!(
            Upstream::of(&env(&["SCCACHE_SERVER_PORT=4300"])),
            Upstream::Port(4300)
        );
        assert_eq!(
            Upstream::of(&env(&[
                "SCCACHE_SERVER_PORT=4300",
                "SCCACHE_SERVER_UDS=/run/s"
            ])),
            Upstream::Uds("/run/s".into())
        );
        for u in [Upstream::Port(4300), Upstream::Uds("/run/s".into())] {
            assert_eq!(Upstream::parse(&u.arg()), Ok(u));
        }
        assert!(Upstream::parse("run/s").is_err());
    }

    /// A stand-in server at `path` that answers every frame with sccache's
    /// `RecordStats` answer and returns the frames it got.
    fn server(path: &Path) -> std::thread::JoinHandle<Vec<Vec<u8>>> {
        let l = UnixListener::bind(path).unwrap();
        serve(move || l.accept().unwrap().0)
    }

    /// [`server`] over the connections `accept` gives.
    fn serve<S: Read + Write>(
        accept: impl Fn() -> S + Send + 'static,
    ) -> std::thread::JoinHandle<Vec<Vec<u8>>> {
        std::thread::spawn(move || {
            // The first connection is `Counter::start`'s probe.
            drop(accept());
            let mut s = accept();
            let mut all = Vec::new();
            let mut len = [0u8; 4];
            while read_full(&mut s, &mut len).unwrap() {
                let mut f = vec![0u8; u32::from_be_bytes(len) as usize];
                read_full(&mut s, &mut f).unwrap();
                s.write_all(&4u32.to_be_bytes()).unwrap();
                s.write_all(&12u32.to_le_bytes()).unwrap();
                all.push(f);
            }
            all
        })
    }

    /// Through the socket a client's frames reach the server unchanged, a
    /// frame too large to read whole too, and the server's answers come
    /// back; the `RecordStats` among them is counted.
    #[test]
    fn clients_are_counted_on_their_way_to_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let got = server(&dir.path().join("server"));
        let counter = Counter::start(
            &dir.path().join("listen"),
            &Upstream::Uds(dir.path().join("server")),
        )
        .unwrap();
        let want = CacheCounts {
            hits: 1,
            misses: 1,
            writes: 1,
            ..CacheCounts::default()
        };
        let stats = stats_frame(&want, &[("Rust", 1, 1)]);
        let big = vec![7u8; MAX_STATS_FRAME + 10];
        let mut c = UnixStream::connect(dir.path().join("listen")).unwrap();
        let mut answers = Vec::new();
        for f in [&big, &stats] {
            c.write_all(&(f.len() as u32).to_be_bytes()).unwrap();
            c.write_all(f).unwrap();
            let mut a = [0u8; 8];
            read_full(&mut c, &mut a).unwrap();
            answers.push(a);
        }
        assert_eq!(counter.counts(), want);
        c.shutdown(Shutdown::Write).unwrap();
        assert_eq!(got.join().unwrap(), [big, stats]);
        assert_eq!(answers, [[0, 0, 0, 4, 12, 0, 0, 0]; 2]);
        drop(counter);
        assert!(!dir.path().join("listen").exists());
    }

    /// A server at a port, as a node's is, is reached and counted like one
    /// at a socket.
    #[test]
    fn clients_of_a_server_at_a_port_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let got = serve(move || l.accept().unwrap().0);
        let counter = Counter::start(&dir.path().join("listen"), &Upstream::Port(port)).unwrap();
        let want = CacheCounts {
            hits: 2,
            ..CacheCounts::default()
        };
        let stats = stats_frame(&want, &[("Rust", 2, 0)]);
        let mut c = UnixStream::connect(dir.path().join("listen")).unwrap();
        c.write_all(&(stats.len() as u32).to_be_bytes()).unwrap();
        c.write_all(&stats).unwrap();
        let mut a = [0u8; 8];
        read_full(&mut c, &mut a).unwrap();
        assert_eq!(a, [0, 0, 0, 4, 12, 0, 0, 0]);
        assert_eq!(counter.counts(), want);
        c.shutdown(Shutdown::Write).unwrap();
        assert_eq!(got.join().unwrap(), [stats]);
    }

    /// A server that refuses a frame over its limit, as sccache's does over
    /// 8 MiB, ends the connection: the store gets an error in its place and
    /// the client's `RecordStats` after it is still counted and answered.
    #[test]
    fn a_store_the_server_refuses_is_an_error_and_the_counts_still_arrive() {
        let dir = tempfile::tempdir().unwrap();
        let l = UnixListener::bind(dir.path().join("server")).unwrap();
        let limit = 1000;
        std::thread::spawn(move || {
            for s in l.incoming() {
                let mut s = s.unwrap();
                let mut len = [0u8; 4];
                while read_full(&mut s, &mut len).unwrap_or(false) {
                    let n = u32::from_be_bytes(len) as usize;
                    if n > limit {
                        break;
                    }
                    let mut f = vec![0u8; n];
                    read_full(&mut s, &mut f).unwrap();
                    s.write_all(&4u32.to_be_bytes()).unwrap();
                    s.write_all(&9u32.to_le_bytes()).unwrap();
                }
            }
        });
        let counter = Counter::start(
            &dir.path().join("listen"),
            &Upstream::Uds(dir.path().join("server")),
        )
        .unwrap();
        let mut c = UnixStream::connect(dir.path().join("listen")).unwrap();
        let mut put = PUT_RAW.to_le_bytes().to_vec();
        put.extend(vec![1u8; 300_000]);
        let report = CacheCounts {
            misses: 1,
            errors: 1,
            ..CacheCounts::default()
        };
        let stats = stats_frame(&report, &[("Rust", 0, 1)]);
        let mut answers = Vec::new();
        for f in [&put, &stats] {
            c.write_all(&(f.len() as u32).to_be_bytes()).unwrap();
            c.write_all(f).unwrap();
            let mut len = [0u8; 4];
            read_full(&mut c, &mut len).unwrap();
            let mut a = vec![0u8; u32::from_be_bytes(len) as usize];
            read_full(&mut c, &mut a).unwrap();
            answers.push(a);
        }
        assert_eq!(&answers[0][..8], &[9, 0, 0, 0, 1, 0, 0, 0], "{answers:?}");
        assert_eq!(answers[1], [12, 0, 0, 0]);
        assert_eq!(counter.counts(), report);
    }

    /// The command finds its clients' socket in its environment, its exit
    /// code is `run`'s, and the counts are in the file once it ended.
    #[test]
    fn a_command_runs_with_its_clients_counted() {
        let dir = tempfile::tempdir().unwrap();
        let _server = UnixListener::bind(dir.path().join("server")).unwrap();
        let out = dir.path().join("counts.json");
        let code = run(
            &dir.path().join("listen"),
            &Upstream::Uds(dir.path().join("server")),
            &out,
            &[
                "sh".into(),
                "-c".into(),
                format!("test -S \"${UDS_ENV}\" && exit 5").into(),
            ],
        );
        assert_eq!(code, 5);
        assert_eq!(take(&out), Some(CacheCounts::default()));
        assert!(!out.exists());
    }

    /// The command keeps the sccache address it had: this process's, which
    /// is a socket of the job's own when the tests run in a counted job.
    #[test]
    fn without_a_server_the_command_runs_uncounted() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("counts.json");
        let had = std::env::var(UDS_ENV).unwrap_or_default();
        let code = run(
            &dir.path().join("listen"),
            &Upstream::Uds(dir.path().join("none")),
            &out,
            &[
                "sh".into(),
                "-c".into(),
                format!("test \"${UDS_ENV}\" = \"$1\" && exit 3").into(),
                "sh".into(),
                had.into(),
            ],
        );
        assert_eq!(code, 3);
        assert!(!out.exists());
    }
}

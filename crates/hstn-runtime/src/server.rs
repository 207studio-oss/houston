use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use hstn_core::Digest;
use hstn_sys::write_atomic;

use crate::protocol::{BearerToken, MAX_BLOB_BYTES, MAX_HEADER_BYTES, ProbeIndex};
use crate::store::{VerifiedBytes, intact_len_or_evict, read_intact_or_evict};

const MAX_ACTIVE_CONNS: usize = 64;
const MAX_REQUESTS_PER_CONN: usize = 1024;

#[derive(Clone)]
pub struct CasServerConfig {
    bind: Vec<SocketAddr>,
    dir: PathBuf,
    token: Option<BearerToken>,
}

impl CasServerConfig {
    pub fn new(
        bind: &str,
        dir: impl Into<PathBuf>,
        token: Option<BearerToken>,
    ) -> io::Result<Self> {
        let addrs: Vec<SocketAddr> = bind.to_socket_addrs()?.collect();
        if token.is_none() && addrs.iter().any(|addr| !addr.ip().is_loopback()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing to serve on non-loopback address {bind} without a token"),
            ));
        }
        Ok(Self {
            bind: addrs,
            dir: dir.into(),
            token,
        })
    }
}

struct ServerState {
    dir: PathBuf,
    token: Option<BearerToken>,
    index_lock: Mutex<()>,
    active_conns: AtomicUsize,
}

pub struct RunningCasServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<io::Result<()>>>,
}

impl RunningCasServer {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn stop(mut self) -> io::Result<()> {
        self.stop_inner()
    }

    fn stop_inner(&mut self) -> io::Result<()> {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        match self.handle.take() {
            Some(handle) => handle
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("CAS server accept loop panicked"))),
            None => Ok(()),
        }
    }
}

impl Drop for RunningCasServer {
    fn drop(&mut self) {
        let _ = self.stop_inner();
    }
}

pub fn spawn_cas_server(config: CasServerConfig) -> io::Result<RunningCasServer> {
    fs::create_dir_all(&config.dir)?;
    let listener = TcpListener::bind(config.bind.as_slice())?;
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_loop = Arc::clone(&stop);
    let state = Arc::new(ServerState {
        dir: config.dir,
        token: config.token,
        index_lock: Mutex::new(()),
        active_conns: AtomicUsize::new(0),
    });

    let handle = thread::spawn(move || accept_loop(listener, state, stop_loop));

    Ok(RunningCasServer {
        addr,
        stop,
        handle: Some(handle),
    })
}

pub fn serve_cas_blocking(config: CasServerConfig) -> io::Result<()> {
    fs::create_dir_all(&config.dir)?;
    let listener = TcpListener::bind(config.bind.as_slice())?;
    let addr = listener.local_addr()?;
    eprintln!(
        "hstn serve: listening on http://{addr} (dir={}, auth={})",
        config.dir.display(),
        if config.token.is_some() {
            "bearer"
        } else {
            "none"
        }
    );
    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(ServerState {
        dir: config.dir,
        token: config.token,
        index_lock: Mutex::new(()),
        active_conns: AtomicUsize::new(0),
    });
    accept_loop(listener, state, stop)
}

fn accept_loop(
    listener: TcpListener,
    state: Arc<ServerState>,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let prev = state.active_conns.fetch_add(1, Ordering::AcqRel);
                if prev >= MAX_ACTIVE_CONNS {
                    state.active_conns.fetch_sub(1, Ordering::AcqRel);
                    let mut s = stream;
                    let _ = s.set_nonblocking(false);
                    let _ = write_response(&mut s, 503, "Service Unavailable", &[], false);
                    continue;
                }
                let st = Arc::clone(&state);
                let stop_conn = Arc::clone(&stop);
                thread::spawn(move || {
                    handle_connection(stream, &st, &stop_conn);
                    st.active_conns.fetch_sub(1, Ordering::AcqRel);
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

enum Op {
    Health {
        with_body: bool,
    },
    Serve {
        path: PathBuf,
        digest: Digest,
        with_body: bool,
    },
    Store {
        path: PathBuf,
        digest: Digest,
    },
    IndexGet(PathBuf),
    IndexPut(PathBuf),
}

enum Target {
    Health,
    Object { path: PathBuf, digest: Digest },
    Index(PathBuf),
}

impl Target {
    fn parse(root: &Path, raw_target: &str) -> Option<Self> {
        let clean = raw_target.split('?').next().unwrap_or(raw_target);
        let parts: Vec<&str> = clean.trim_start_matches('/').split('/').collect();
        let v1_pos = parts.iter().position(|&p| p == "v1")?;
        match &parts[v1_pos + 1..] {
            ["health"] => Some(Self::Health),
            ["blobs", hex] => {
                let digest = Digest::from_hex(hex).ok()?;
                let name = digest.to_hex();
                Some(Self::Object {
                    path: root.join("v1").join("blobs").join(&name[..2]).join(&name),
                    digest,
                })
            }
            [kind @ ("probes" | "scripts"), key_hex, name] => {
                let key = Digest::from_hex(key_hex).ok()?.to_hex();
                let dir = root.join("v1").join(kind).join(&key[..2]).join(&key);
                if *name == "index" {
                    return Some(Self::Index(dir.join("index")));
                }
                let digest = Digest::from_hex(name).ok()?;
                Some(Self::Object {
                    path: dir.join(digest.to_hex()),
                    digest,
                })
            }
            _ => None,
        }
    }

    fn op(self, method: &str) -> Option<Op> {
        match (method, self) {
            ("GET" | "HEAD", Self::Health) => Some(Op::Health {
                with_body: method == "GET",
            }),
            ("GET" | "HEAD", Self::Object { path, digest }) => Some(Op::Serve {
                path,
                digest,
                with_body: method == "GET",
            }),
            ("PUT", Self::Object { path, digest }) => Some(Op::Store { path, digest }),
            ("GET", Self::Index(path)) => Some(Op::IndexGet(path)),
            ("PUT", Self::Index(path)) => Some(Op::IndexPut(path)),
            _ => None,
        }
    }
}

struct RequestHead<'a> {
    method: &'a str,
    target: &'a str,
    content_length: usize,
    authorization: Option<&'a str>,
    keep_alive: bool,
}

impl<'a> RequestHead<'a> {
    fn parse(head: &'a [u8]) -> Option<Self> {
        let mut lines = std::str::from_utf8(head).ok()?.split("\r\n");
        let mut parts = lines.next()?.split_whitespace();
        let method = parts.next()?;
        let target = parts.next()?;
        let mut parsed = Self {
            method,
            target,
            content_length: 0,
            authorization: None,
            keep_alive: parts.next() != Some("HTTP/1.0"),
        };
        for line in lines {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                parsed.content_length = value.parse().ok()?;
            } else if name.eq_ignore_ascii_case("authorization") {
                parsed.authorization = Some(value);
            } else if name.eq_ignore_ascii_case("connection") {
                if value.eq_ignore_ascii_case("close") {
                    parsed.keep_alive = false;
                } else if value.eq_ignore_ascii_case("keep-alive") {
                    parsed.keep_alive = true;
                }
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                return None;
            }
        }
        Some(parsed)
    }

    fn is_authorized(&self, token: Option<&BearerToken>) -> bool {
        token.is_none_or(|expected| {
            self.authorization
                .and_then(|value| value.strip_prefix("Bearer "))
                .is_some_and(|got| ct_eq(got.as_bytes(), expected.as_str().as_bytes()))
        })
    }

    fn resolve(&self, state: &ServerState) -> Result<Op, (u16, &'static str)> {
        if !self.is_authorized(state.token.as_ref()) {
            return Err((401, "Unauthorized"));
        }
        let target = Target::parse(&state.dir, self.target).ok_or((404, "Not Found"))?;
        let op = target.op(self.method).ok_or((405, "Method Not Allowed"))?;
        if self.content_length > MAX_BLOB_BYTES {
            return Err((413, "Payload Too Large"));
        }
        Ok(op)
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn handle_connection(mut stream: TcpStream, state: &ServerState, stop: &AtomicBool) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let mut pending: Vec<u8> = Vec::with_capacity(4096);
    let mut tmp = [0u8; 16 * 1024];

    for _ in 0..MAX_REQUESTS_PER_CONN {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let end = loop {
            if let Some(pos) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            if pending.len() >= MAX_HEADER_BYTES {
                let _ = write_response(&mut stream, 431, "Headers Too Large", &[], false);
                return;
            }
            match stream.read(&mut tmp) {
                Ok(0) => return,
                Ok(n) => pending.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            }
        };
        let head_bytes = pending[..end].to_vec();
        pending.drain(..end + 4);

        let Some(head) = RequestHead::parse(&head_bytes) else {
            let _ = write_response(&mut stream, 400, "Bad Request", &[], false);
            return;
        };
        let op = match head.resolve(state) {
            Ok(op) => op,
            Err((status, reason)) => {
                let keep_alive = head.keep_alive && head.content_length == 0;
                if write_response(&mut stream, status, reason, &[], keep_alive).is_err()
                    || !keep_alive
                {
                    return;
                }
                continue;
            }
        };

        let mut body = Vec::with_capacity(head.content_length.min(64 * 1024));
        let take_now = pending.len().min(head.content_length);
        body.extend(pending.drain(..take_now));
        while body.len() < head.content_length {
            let need = (head.content_length - body.len()).min(tmp.len());
            match stream.read(&mut tmp[..need]) {
                Ok(0) => return,
                Ok(n) => body.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            }
        }

        if execute(&mut stream, state, op, &body, head.keep_alive).is_err() || !head.keep_alive {
            return;
        }
    }
}

fn execute(
    stream: &mut TcpStream,
    state: &ServerState,
    op: Op,
    body: &[u8],
    keep_alive: bool,
) -> io::Result<()> {
    match op {
        Op::Health { with_body: true } => write_response(stream, 200, "OK", b"ok\n", keep_alive),
        Op::Health { with_body: false } => write_head_response(stream, 200, "OK", 3, keep_alive),
        Op::Serve {
            path,
            digest,
            with_body: true,
        } => match read_intact_or_evict(&path, &digest) {
            Ok(Some(bytes)) => write_response(stream, 200, "OK", &bytes, keep_alive),
            Ok(None) => write_response(stream, 404, "Not Found", &[], keep_alive),
            Err(_) => write_response(stream, 500, "Internal Server Error", &[], keep_alive),
        },
        Op::Serve {
            path,
            digest,
            with_body: false,
        } => match intact_len_or_evict(&path, &digest) {
            Ok(Some(len)) => write_head_response(stream, 200, "OK", len, keep_alive),
            Ok(None) => write_head_response(stream, 404, "Not Found", 0, keep_alive),
            Err(_) => write_head_response(stream, 500, "Internal Server Error", 0, keep_alive),
        },
        Op::Store { path, digest } => {
            let Ok(object) = VerifiedBytes::check(&digest, body) else {
                return write_response(stream, 400, "Digest Mismatch", &[], keep_alive);
            };
            match object.install_beside(&path) {
                Ok(true) => write_response(stream, 201, "Created", &[], keep_alive),
                Ok(false) => write_response(stream, 200, "OK", &[], keep_alive),
                Err(_) => write_response(stream, 500, "Internal Server Error", &[], keep_alive),
            }
        }
        Op::IndexGet(path) => match fs::read(&path) {
            Ok(bytes) => write_response(stream, 200, "OK", &bytes, keep_alive),
            Err(_) => write_response(stream, 404, "Not Found", &[], keep_alive),
        },
        Op::IndexPut(path) => {
            let Some(incoming) =
                ProbeIndex::parse(body).filter(|index| !index.entries().is_empty())
            else {
                return write_response(stream, 400, "Bad Index", &[], keep_alive);
            };
            let _guard = state.index_lock.lock().unwrap_or_else(|e| e.into_inner());
            let existing = fs::read(&path)
                .ok()
                .and_then(|bytes| ProbeIndex::parse(&bytes))
                .unwrap_or_default();
            match write_atomic(&path, incoming.merge(&existing).encode().as_bytes()) {
                Ok(()) => write_response(stream, 200, "OK", &[], keep_alive),
                Err(_) => write_response(stream, 500, "Internal Server Error", &[], keep_alive),
            }
        }
    }
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &[u8],
    keep_alive: bool,
) -> io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let hdr = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
        body.len()
    );
    stream.write_all(hdr.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    Ok(())
}

fn write_head_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    len: u64,
    keep_alive: bool,
) -> io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let hdr = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {len}\r\nConnection: {conn}\r\n\r\n"
    );
    stream.write_all(hdr.as_bytes())
}

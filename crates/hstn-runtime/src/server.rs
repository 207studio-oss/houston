use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use hstn_core::Digest;
use hstn_sys::write_atomic;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const DEFAULT_MAX_BODY_BYTES: usize = 512 * 1024 * 1024;
const MAX_ACTIVE_CONNS: usize = 64;
const MAX_REQUESTS_PER_CONN: usize = 1024;
const MAX_INDEX_ENTRIES: usize = 16;
const INDEX_HEADER: &str = "HSTN-INDEX-1";

#[derive(Clone)]
pub struct CasServerConfig {
    pub bind: String,
    pub dir: PathBuf,
    pub token: Option<String>,
    pub max_body_bytes: usize,
}

impl CasServerConfig {
    pub fn new(bind: impl Into<String>, dir: impl Into<PathBuf>) -> Self {
        Self {
            bind: bind.into(),
            dir: dir.into(),
            token: None,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }

    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = token.filter(|t| !t.is_empty());
        self
    }
}

struct ServerState {
    dir: PathBuf,
    token: Option<String>,
    max_body_bytes: usize,
    index_lock: Mutex<()>,
    active_conns: AtomicUsize,
}

pub struct RunningCasServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RunningCasServer {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RunningCasServer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

pub fn spawn_cas_server(config: CasServerConfig) -> io::Result<RunningCasServer> {
    fs::create_dir_all(&config.dir)?;
    let listener = TcpListener::bind(&config.bind)?;
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_loop = Arc::clone(&stop);
    let state = Arc::new(ServerState {
        dir: config.dir,
        token: config.token,
        max_body_bytes: config.max_body_bytes,
        index_lock: Mutex::new(()),
        active_conns: AtomicUsize::new(0),
    });

    let handle = thread::spawn(move || {
        accept_loop(listener, state, stop_loop);
    });

    Ok(RunningCasServer {
        addr,
        stop,
        handle: Some(handle),
    })
}

pub fn serve_cas_blocking(config: CasServerConfig) -> io::Result<()> {
    fs::create_dir_all(&config.dir)?;
    let listener = TcpListener::bind(&config.bind)?;
    let addr = listener.local_addr()?;
    eprintln!(
        "hstn serve: listening on http://{addr} (dir={}, auth={})",
        config.dir.display(),
        if config.token.is_some() { "bearer" } else { "none" }
    );
    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(ServerState {
        dir: config.dir,
        token: config.token,
        max_body_bytes: config.max_body_bytes,
        index_lock: Mutex::new(()),
        active_conns: AtomicUsize::new(0),
    });
    accept_loop(listener, state, stop);
    Ok(())
}

fn accept_loop(listener: TcpListener, state: Arc<ServerState>, stop: Arc<AtomicBool>) {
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
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

enum Route {
    Health,
    Blob(Digest),
    Index { kind: &'static str, key: Digest },
    Object {
        kind: &'static str,
        key: Digest,
        digest: Digest,
    },
}

fn parse_route(raw_target: &str) -> Option<Route> {
    let clean = raw_target.split('?').next().unwrap_or(raw_target);
    let parts: Vec<&str> = clean.trim_start_matches('/').split('/').collect();
    let v1_pos = parts.iter().position(|&p| p == "v1")?;
    let segs = &parts[v1_pos + 1..];
    match segs {
        ["health"] => Some(Route::Health),
        ["blobs", hex] => Some(Route::Blob(Digest::from_hex(hex).ok()?)),
        ["probes", key_hex, "index"] => Some(Route::Index {
            kind: "probes",
            key: Digest::from_hex(key_hex).ok()?,
        }),
        ["probes", key_hex, gen_hex] => Some(Route::Object {
            kind: "probes",
            key: Digest::from_hex(key_hex).ok()?,
            digest: Digest::from_hex(gen_hex).ok()?,
        }),
        ["scripts", key_hex, "index"] => Some(Route::Index {
            kind: "scripts",
            key: Digest::from_hex(key_hex).ok()?,
        }),
        ["scripts", key_hex, entry_hex] => Some(Route::Object {
            kind: "scripts",
            key: Digest::from_hex(key_hex).ok()?,
            digest: Digest::from_hex(entry_hex).ok()?,
        }),
        _ => None,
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

fn blob_disk_path(root: &Path, digest: &Digest) -> PathBuf {
    let hex = digest.to_hex();
    root.join("v1").join("blobs").join(&hex[..2]).join(hex)
}

fn object_disk_path(root: &Path, kind: &str, key: &Digest, name: &str) -> PathBuf {
    let key_hex = key.to_hex();
    root.join("v1")
        .join(kind)
        .join(&key_hex[..2])
        .join(key_hex)
        .join(name)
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
        let header_end = loop {
            if let Some(pos) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                break Some(pos);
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
        let Some(end) = header_end else {
            return;
        };
        let head_bytes = pending[..end].to_vec();
        pending.drain(..end + 4);

        let Ok(head_str) = std::str::from_utf8(&head_bytes) else {
            let _ = write_response(&mut stream, 400, "Bad Request", &[], false);
            return;
        };
        let mut lines = head_str.split("\r\n");
        let Some(req_line) = lines.next() else {
            let _ = write_response(&mut stream, 400, "Bad Request", &[], false);
            return;
        };
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or_default();
        let target = parts.next().unwrap_or_default();
        let version = parts.next().unwrap_or("HTTP/1.1");

        let mut content_length: usize = 0;
        let mut auth_header: Option<&str> = None;
        let mut conn_close = version == "HTTP/1.0";
        let mut bad_headers = false;
        for line in lines {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("content-length") {
                match val.parse::<usize>() {
                    Ok(n) => content_length = n,
                    Err(_) => bad_headers = true,
                }
            } else if key.eq_ignore_ascii_case("authorization") {
                auth_header = Some(val);
            } else if key.eq_ignore_ascii_case("connection") {
                if val.eq_ignore_ascii_case("close") {
                    conn_close = true;
                } else if val.eq_ignore_ascii_case("keep-alive") {
                    conn_close = false;
                }
            } else if key.eq_ignore_ascii_case("transfer-encoding") {
                bad_headers = true;
            }
        }
        if bad_headers {
            let _ = write_response(&mut stream, 400, "Bad Request", &[], false);
            return;
        }
        if content_length > state.max_body_bytes {
            let _ = write_response(&mut stream, 413, "Payload Too Large", &[], false);
            return;
        }

        let mut body = Vec::with_capacity(content_length.min(64 * 1024));
        let take_now = pending.len().min(content_length);
        if take_now > 0 {
            body.extend_from_slice(&pending[..take_now]);
            pending.drain(..take_now);
        }
        while body.len() < content_length {
            let need = (content_length - body.len()).min(tmp.len());
            match stream.read(&mut tmp[..need]) {
                Ok(0) => return,
                Ok(n) => body.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            }
        }

        let keep_alive = !conn_close;
        if let Some(expected_tok) = &state.token {
            let authed = auth_header
                .and_then(|h| h.strip_prefix("Bearer "))
                .is_some_and(|got| ct_eq(got.as_bytes(), expected_tok.as_bytes()));
            if !authed {
                let _ = write_response(&mut stream, 401, "Unauthorized", &[], keep_alive);
                if !keep_alive {
                    return;
                }
                continue;
            }
        }

        let Some(route) = parse_route(target) else {
            let _ = write_response(&mut stream, 404, "Not Found", &[], keep_alive);
            if !keep_alive {
                return;
            }
            continue;
        };

        let ok = dispatch_route(&mut stream, state, method, route, &body, keep_alive);
        if !ok || !keep_alive {
            return;
        }
    }
}

fn dispatch_route(
    stream: &mut TcpStream,
    state: &ServerState,
    method: &str,
    route: Route,
    body: &[u8],
    keep_alive: bool,
) -> bool {
    match (method, route) {
        ("GET", Route::Health) => write_response(stream, 200, "OK", b"ok\n", keep_alive).is_ok(),
        ("HEAD", Route::Health) => write_head_response(stream, 200, "OK", 3, keep_alive).is_ok(),
        ("HEAD", Route::Blob(digest)) => {
            let path = blob_disk_path(&state.dir, &digest);
            match fs::metadata(&path) {
                Ok(m) if m.is_file() => {
                    write_head_response(stream, 200, "OK", m.len() as usize, keep_alive).is_ok()
                }
                _ => write_head_response(stream, 404, "Not Found", 0, keep_alive).is_ok(),
            }
        }
        ("GET", Route::Blob(digest)) => {
            let path = blob_disk_path(&state.dir, &digest);
            match fs::read(&path) {
                Ok(bytes) => write_response(stream, 200, "OK", &bytes, keep_alive).is_ok(),
                Err(_) => write_response(stream, 404, "Not Found", &[], keep_alive).is_ok(),
            }
        }
        ("PUT", Route::Blob(digest)) => {
            if Digest::hash_bytes(body) != digest {
                return write_response(stream, 400, "Digest Mismatch", &[], keep_alive).is_ok();
            }
            let path = blob_disk_path(&state.dir, &digest);
            if path.is_file() {
                return write_response(stream, 200, "OK", &[], keep_alive).is_ok();
            }
            match write_atomic(&path, body) {
                Ok(()) => write_response(stream, 201, "Created", &[], keep_alive).is_ok(),
                Err(_) => {
                    write_response(stream, 500, "Internal Server Error", &[], keep_alive).is_ok()
                }
            }
        }
        ("GET", Route::Object { kind, key, digest }) => {
            let path = object_disk_path(&state.dir, kind, &key, &digest.to_hex());
            match fs::read(&path) {
                Ok(bytes) => write_response(stream, 200, "OK", &bytes, keep_alive).is_ok(),
                Err(_) => write_response(stream, 404, "Not Found", &[], keep_alive).is_ok(),
            }
        }
        ("PUT", Route::Object { kind, key, digest }) => {
            if Digest::hash_bytes(body) != digest {
                return write_response(stream, 400, "Digest Mismatch", &[], keep_alive).is_ok();
            }
            let path = object_disk_path(&state.dir, kind, &key, &digest.to_hex());
            if path.is_file() {
                return write_response(stream, 200, "OK", &[], keep_alive).is_ok();
            }
            match write_atomic(&path, body) {
                Ok(()) => write_response(stream, 201, "Created", &[], keep_alive).is_ok(),
                Err(_) => {
                    write_response(stream, 500, "Internal Server Error", &[], keep_alive).is_ok()
                }
            }
        }
        ("GET", Route::Index { kind, key }) => {
            let path = object_disk_path(&state.dir, kind, &key, "index");
            match fs::read(&path) {
                Ok(bytes) => write_response(stream, 200, "OK", &bytes, keep_alive).is_ok(),
                Err(_) => write_response(stream, 404, "Not Found", &[], keep_alive).is_ok(),
            }
        }
        ("PUT", Route::Index { kind, key }) => {
            let incoming = parse_index_lines(body);
            if incoming.is_empty() {
                return write_response(stream, 400, "Bad Index", &[], keep_alive).is_ok();
            }
            let _guard = state.index_lock.lock().unwrap_or_else(|e| e.into_inner());
            let path = object_disk_path(&state.dir, kind, &key, "index");
            let existing = fs::read(&path)
                .ok()
                .map(|b| parse_index_lines(&b))
                .unwrap_or_default();
            let merged = merge_index_lines(&incoming, &existing);
            match write_atomic(&path, merged.as_bytes()) {
                Ok(()) => write_response(stream, 200, "OK", &[], keep_alive).is_ok(),
                Err(_) => {
                    write_response(stream, 500, "Internal Server Error", &[], keep_alive).is_ok()
                }
            }
        }
        _ => write_response(stream, 405, "Method Not Allowed", &[], keep_alive).is_ok(),
    }
}

fn parse_index_lines(bytes: &[u8]) -> Vec<Digest> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let mut lines = text.lines();
    if lines.next() != Some(INDEX_HEADER) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for line in lines {
        let s = line.trim();
        if s.len() == 64
            && let Ok(d) = Digest::from_hex(s)
            && !out.contains(&d)
        {
            out.push(d);
            if out.len() >= MAX_INDEX_ENTRIES {
                break;
            }
        }
    }
    out
}

fn merge_index_lines(incoming: &[Digest], existing: &[Digest]) -> String {
    let mut out = String::from(INDEX_HEADER);
    out.push('\n');
    let mut seen: Vec<Digest> = Vec::with_capacity(MAX_INDEX_ENTRIES);
    for &d in incoming.iter().chain(existing.iter()) {
        if !seen.contains(&d) {
            seen.push(d);
            out.push_str(&d.to_hex());
            out.push('\n');
            if seen.len() >= MAX_INDEX_ENTRIES {
                break;
            }
        }
    }
    out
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
    len: usize,
    keep_alive: bool,
) -> io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let hdr = format!("HTTP/1.1 {status} {reason}\r\nContent-Length: {len}\r\nConnection: {conn}\r\n\r\n");
    stream.write_all(hdr.as_bytes())
}

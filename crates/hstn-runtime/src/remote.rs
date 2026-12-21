use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use hstn_core::{
    Digest, Generation, InputOracle, ProbeId, ValidatedGeneration, decode_generation,
    encode_generation, validate, validate_inputs,
};
use hstn_sys::{FileLock, write_atomic};

use crate::store::CasStore;

const INDEX_HEADER: &str = "HSTN-INDEX-1";
const MAX_INDEX_ENTRIES: usize = 16;
const MAX_INDEX_BYTES: usize = 4 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_GEN_BYTES: usize = 8 * 1024 * 1024;
const MAX_BLOB_BYTES: usize = 512 * 1024 * 1024;
const MAX_GENERATION_TOTAL_BYTES: usize = 512 * 1024 * 1024;
const MAX_CANDIDATE_ATTEMPTS: usize = 4;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
const DEFAULT_OVERALL_TIMEOUT: Duration = Duration::from_secs(3);
const COOLDOWN_WINDOW: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteEndpoint {
    File(PathBuf),
    Http {
        host: String,
        port: u16,
        prefix: String,
    },
}

impl RemoteEndpoint {
    pub fn display_sanitized(&self) -> String {
        match self {
            RemoteEndpoint::File(p) => format!("file://{}", p.display()),
            RemoteEndpoint::Http { host, port, prefix } => {
                if prefix.is_empty() {
                    format!("http://{host}:{port}")
                } else {
                    format!("http://{host}:{port}/{prefix}")
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct RemoteConfig {
    pub endpoint: RemoteEndpoint,
    pub writable: bool,
    pub connect_timeout: Duration,
    pub overall_timeout: Duration,
    token: Option<String>,
}

impl fmt::Debug for RemoteConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteConfig")
            .field("endpoint", &self.endpoint)
            .field("writable", &self.writable)
            .field("connect_timeout", &self.connect_timeout)
            .field("overall_timeout", &self.overall_timeout)
            .field("has_token", &self.token.is_some())
            .finish()
    }
}

impl RemoteConfig {
    pub fn parse_url(raw: &str, writable: bool, token: Option<String>) -> io::Result<Self> {
        let allow_insecure_token = std::env::var("HSTN_REMOTE_ALLOW_INSECURE_TOKEN")
            .is_ok_and(|v| v == "1" || v == "true");
        Self::parse_url_with_policy(raw, writable, token, allow_insecure_token)
    }

    pub fn parse_url_with_policy(
        raw: &str,
        writable: bool,
        token: Option<String>,
        allow_insecure_token: bool,
    ) -> io::Result<Self> {
        let trimmed = raw.trim();
        let clean_token = match token {
            Some(t) if t.is_empty() => None,
            Some(t) if t.bytes().any(|b| b == b'\r' || b == b'\n' || b < 0x20 || b == 0x7f) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "remote token contains control characters",
                ));
            }
            Some(t) => Some(t),
            None => None,
        };

        let endpoint = if let Some(rest) = trimmed.strip_prefix("file://") {
            let normalized = if hstn_sys::host_profile().os == "windows"
                && rest.len() >= 3
                && rest.as_bytes()[0] == b'/'
                && rest.as_bytes()[1].is_ascii_alphabetic()
                && rest.as_bytes()[2] == b':'
            {
                &rest[1..]
            } else {
                rest
            };
            let path = PathBuf::from(normalized);
            if path.as_os_str().is_empty() || !path.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "file:// remote path must be non-empty and absolute",
                ));
            }
            RemoteEndpoint::File(path)
        } else if let Some(rest) = trimmed.strip_prefix("http://") {
            let (authority, prefix_raw) = match rest.split_once('/') {
                Some((a, p)) => (a, p),
                None => (rest, ""),
            };
            if authority.is_empty() || authority.contains('@') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid http:// authority (do not embed credentials in URL)",
                ));
            }
            let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
                let (h, after) = bracketed.split_once(']').ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "unclosed IPv6 host")
                })?;
                if !is_valid_ipv6_host(h) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid IPv6 host characters",
                    ));
                }
                let p = if let Some(p_str) = after.strip_prefix(':') {
                    p_str.parse::<u16>().map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidInput, "invalid port")
                    })?
                } else if after.is_empty() {
                    80
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid IPv6 authority",
                    ));
                };
                (h.to_string(), p)
            } else if let Some((h, p_str)) = authority.rsplit_once(':') {
                let p = p_str.parse::<u16>().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid port")
                })?;
                if !is_valid_dns_or_ipv4_host(h) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid host characters",
                    ));
                }
                (h.to_string(), p)
            } else {
                if !is_valid_dns_or_ipv4_host(authority) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid host characters",
                    ));
                }
                (authority.to_string(), 80)
            };
            if host.is_empty() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty host"));
            }
            let prefix = prefix_raw.trim_matches('/').to_string();
            if !is_valid_http_prefix(&prefix) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid HTTP path prefix",
                ));
            }
            if clean_token.is_some() && !is_loopback_host(&host) && !allow_insecure_token {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "refusing bearer token over non-loopback plaintext HTTP without HSTN_REMOTE_ALLOW_INSECURE_TOKEN=1",
                ));
            }
            RemoteEndpoint::Http { host, port, prefix }
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported remote URL scheme (supported: file://, http://)",
            ));
        };

        Ok(Self {
            endpoint,
            writable,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            overall_timeout: DEFAULT_OVERALL_TIMEOUT,
            token: clean_token,
        })
    }

    pub fn from_env() -> Option<io::Result<Self>> {
        let url = std::env::var("HSTN_REMOTE_URL").ok()?;
        if url.trim().is_empty() {
            return None;
        }
        let writable = std::env::var("HSTN_REMOTE_WRITE").is_ok_and(|v| v == "1" || v == "true");
        let token = std::env::var("HSTN_REMOTE_TOKEN").ok();
        Some(Self::parse_url(&url, writable, token))
    }

    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteHealth {
    Reachable,
    Unreachable,
    Cooldown,
}

#[derive(Clone, Debug)]
pub struct RemoteCas {
    config: RemoteConfig,
    cooldown_file: Option<PathBuf>,
}

impl RemoteCas {
    pub fn new(config: RemoteConfig) -> Self {
        Self {
            config,
            cooldown_file: None,
        }
    }

    pub fn with_local_home(mut self, local_home: &Path) -> Self {
        let ep_id = Digest::hash_bytes(self.config.endpoint.display_sanitized().as_bytes()).to_hex();
        self.cooldown_file = Some(
            local_home
                .join("leases")
                .join(format!("remote-cooldown-{}.ts", &ep_id[..16])),
        );
        self
    }

    pub fn from_env(local_home: &Path) -> Option<Self> {
        match RemoteConfig::from_env()? {
            Ok(cfg) => Some(Self::new(cfg).with_local_home(local_home)),
            Err(_) => None,
        }
    }

    pub fn config(&self) -> &RemoteConfig {
        &self.config
    }

    pub fn is_in_cooldown(&self) -> bool {
        let Some(path) = &self.cooldown_file else {
            return false;
        };
        let Ok(meta) = fs::metadata(path) else {
            return false;
        };
        let Ok(modified) = meta.modified() else {
            return false;
        };
        SystemTime::now()
            .duration_since(modified)
            .is_ok_and(|elapsed| elapsed < COOLDOWN_WINDOW)
    }

    fn mark_cooldown(&self) {
        if let Some(path) = &self.cooldown_file {
            let _ = write_atomic(path, b"1");
        }
    }

    fn clear_cooldown(&self) {
        if let Some(path) = &self.cooldown_file {
            let _ = fs::remove_file(path);
        }
    }

    pub fn probe_health(&self) -> RemoteHealth {
        if self.is_in_cooldown() {
            return RemoteHealth::Cooldown;
        }
        let deadline = Instant::now() + self.config.overall_timeout;
        match &self.config.endpoint {
            RemoteEndpoint::File(dir) => {
                if dir.is_dir() {
                    RemoteHealth::Reachable
                } else {
                    RemoteHealth::Unreachable
                }
            }
            RemoteEndpoint::Http { host, port, .. } => {
                if connect_bounded(host, *port, self.config.connect_timeout, deadline).is_ok() {
                    RemoteHealth::Reachable
                } else {
                    RemoteHealth::Unreachable
                }
            }
        }
    }

    pub fn pull_validated(
        &self,
        store: &CasStore,
        probe: ProbeId,
        oracle: &impl InputOracle,
    ) -> Option<ValidatedGeneration> {
        if self.is_in_cooldown() {
            return None;
        }
        let deadline = Instant::now() + self.config.overall_timeout;
        let probe_hex = probe.0.to_hex();
        let index_bytes = match self.get_object(&format!("v1/probes/{probe_hex}/index"), MAX_INDEX_BYTES, deadline) {
            Ok(Some(b)) => {
                self.clear_cooldown();
                b
            }
            Ok(None) => {
                self.clear_cooldown();
                return None;
            }
            Err(_) => {
                self.mark_cooldown();
                return None;
            }
        };
        let candidates = parse_index(&index_bytes);
        for gen_digest in candidates.into_iter().take(MAX_CANDIDATE_ATTEMPTS) {
            if Instant::now() >= deadline {
                return None;
            }
            let gen_hex = gen_digest.to_hex();
            let gen_bytes = match self.get_object(
                &format!("v1/probes/{probe_hex}/{gen_hex}"),
                MAX_GEN_BYTES,
                deadline,
            ) {
                Ok(Some(b)) => b,
                Ok(None) => continue,
                Err(_) => {
                    self.mark_cooldown();
                    return None;
                }
            };
            if Digest::hash_bytes(&gen_bytes) != gen_digest {
                continue;
            }
            let Ok(mut generation) = decode_generation(&gen_bytes) else {
                continue;
            };
            if generation.probe != probe {
                continue;
            }
            generation.session = None;
            if validate_inputs(&generation, oracle).is_err() {
                continue;
            }

            let Ok(_gc) = store.shared_gc_lease() else {
                return None;
            };
            let mut required: BTreeSet<Digest> = BTreeSet::new();
            for b in generation.required_blobs() {
                required.insert(b);
            }
            let mut fetched: Vec<(Digest, Vec<u8>)> = Vec::new();
            let mut total_fetched_bytes: usize = 0;
            let mut all_ok = true;
            for blob_digest in &required {
                if store.has_blob(blob_digest) && store.verify_blob(blob_digest) {
                    continue;
                }
                if Instant::now() >= deadline {
                    return None;
                }
                let remaining_budget = MAX_GENERATION_TOTAL_BYTES.saturating_sub(total_fetched_bytes);
                if remaining_budget == 0 {
                    all_ok = false;
                    break;
                }
                let blob_hex = blob_digest.to_hex();
                let bytes = match self.get_object(
                    &format!("v1/blobs/{blob_hex}"),
                    MAX_BLOB_BYTES.min(remaining_budget),
                    deadline,
                ) {
                    Ok(Some(b)) => b,
                    Ok(None) => {
                        all_ok = false;
                        break;
                    }
                    Err(_) => {
                        self.mark_cooldown();
                        return None;
                    }
                };
                total_fetched_bytes = total_fetched_bytes.saturating_add(bytes.len());
                fetched.push((*blob_digest, bytes));
            }
            if !all_ok {
                continue;
            }

            let mut install_ok = true;
            for (digest, bytes) in fetched {
                if store.put_verified_blob_bytes(&digest, &bytes).is_err() {
                    install_ok = false;
                    break;
                }
            }
            if !install_ok {
                continue;
            }
            let Ok(valid) = validate(generation.clone(), oracle) else {
                continue;
            };
            if store.publish_generation(&generation).is_err() {
                continue;
            }
            return Some(valid);
        }
        None
    }

    pub fn push_generation(&self, store: &CasStore, generation: &Generation) -> io::Result<()> {
        if !self.config.writable || self.is_in_cooldown() {
            return Ok(());
        }
        let deadline = Instant::now() + self.config.overall_timeout;
        let mut portable = generation.clone();
        portable.session = None;

        let mut uploaded: BTreeSet<Digest> = BTreeSet::new();
        for blob in portable.required_blobs() {
            if !uploaded.insert(blob) {
                continue;
            }
            let bytes = store.read_blob(&blob)?;
            let blob_hex = blob.to_hex();
            if let Err(err) = self.put_object(&format!("v1/blobs/{blob_hex}"), &bytes, deadline) {
                self.mark_cooldown();
                return Err(err);
            }
        }

        let encoded = encode_generation(&portable);
        let gen_digest = Digest::hash_bytes(&encoded);
        let probe_hex = portable.probe.0.to_hex();
        let gen_hex = gen_digest.to_hex();
        if let Err(err) = self.put_object(
            &format!("v1/probes/{probe_hex}/{gen_hex}"),
            &encoded,
            deadline,
        ) {
            self.mark_cooldown();
            return Err(err);
        }

        if let Err(err) = self.update_index(&probe_hex, gen_digest, deadline) {
            self.mark_cooldown();
            return Err(err);
        }
        self.clear_cooldown();
        Ok(())
    }

    fn update_index(&self, probe_hex: &str, new_gen: Digest, deadline: Instant) -> io::Result<()> {
        let rel = format!("v1/probes/{probe_hex}/index");
        match &self.config.endpoint {
            RemoteEndpoint::File(base) => {
                let lock_path = base.join("v1").join("probes").join(probe_hex).join("index.lock");
                let _lock = FileLock::acquire_exclusive(&lock_path)?;
                let existing = self
                    .get_object(&rel, MAX_INDEX_BYTES, deadline)?
                    .map(|b| parse_index(&b))
                    .unwrap_or_default();
                let updated = format_index(new_gen, &existing);
                self.put_object(&rel, updated.as_bytes(), deadline)
            }
            RemoteEndpoint::Http { .. } => {
                let existing = self
                    .get_object(&rel, MAX_INDEX_BYTES, deadline)?
                    .map(|b| parse_index(&b))
                    .unwrap_or_default();
                let updated = format_index(new_gen, &existing);
                self.put_object(&rel, updated.as_bytes(), deadline)
            }
        }
    }

    fn get_object(
        &self,
        rel_path: &str,
        max_bytes: usize,
        deadline: Instant,
    ) -> io::Result<Option<Vec<u8>>> {
        match &self.config.endpoint {
            RemoteEndpoint::File(base) => {
                let full = base.join(rel_path);
                let file = match fs::File::open(&full) {
                    Ok(f) => f,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(e) => return Err(e),
                };
                let meta = file.metadata()?;
                if !meta.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "remote file target is not a regular file",
                    ));
                }
                if meta.len() > max_bytes as u64 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "remote object exceeds size limit",
                    ));
                }
                let mut buf = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
                file.take((max_bytes as u64).saturating_add(1))
                    .read_to_end(&mut buf)?;
                if buf.len() > max_bytes {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "remote object exceeds size limit",
                    ));
                }
                Ok(Some(buf))
            }
            RemoteEndpoint::Http { host, port, prefix } => {
                let target = if prefix.is_empty() {
                    format!("/{rel_path}")
                } else {
                    format!("/{prefix}/{rel_path}")
                };
                http_get(
                    host,
                    *port,
                    &target,
                    self.config.token.as_deref(),
                    max_bytes,
                    self.config.connect_timeout,
                    deadline,
                )
            }
        }
    }

    fn put_object(&self, rel_path: &str, body: &[u8], deadline: Instant) -> io::Result<()> {
        match &self.config.endpoint {
            RemoteEndpoint::File(base) => {
                let full = base.join(rel_path);
                write_atomic(&full, body)
            }
            RemoteEndpoint::Http { host, port, prefix } => {
                let target = if prefix.is_empty() {
                    format!("/{rel_path}")
                } else {
                    format!("/{prefix}/{rel_path}")
                };
                http_put(
                    host,
                    *port,
                    &target,
                    self.config.token.as_deref(),
                    body,
                    self.config.connect_timeout,
                    deadline,
                )
            }
        }
    }
}

fn parse_index(bytes: &[u8]) -> Vec<Digest> {
    if bytes.len() > MAX_INDEX_BYTES {
        return Vec::new();
    }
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
        if s.len() != 64 {
            continue;
        }
        if let Ok(d) = Digest::from_hex(s)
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

fn format_index(head: Digest, existing: &[Digest]) -> String {
    let mut out = String::from(INDEX_HEADER);
    out.push('\n');
    out.push_str(&head.to_hex());
    out.push('\n');
    let mut count = 1usize;
    for d in existing {
        if *d == head {
            continue;
        }
        if count >= MAX_INDEX_ENTRIES {
            break;
        }
        out.push_str(&d.to_hex());
        out.push('\n');
        count += 1;
    }
    out
}

fn is_valid_dns_or_ipv4_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
}

fn is_valid_ipv6_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 64
        && host
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.'))
}

fn is_valid_http_prefix(prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    prefix.split('/').all(|seg| {
        !seg.is_empty()
            && seg != "."
            && seg != ".."
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-'))
    })
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host == "::1"
        || host.starts_with("127.")
}

fn remaining_timeout(deadline: Instant) -> io::Result<Duration> {
    let now = Instant::now();
    if now >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "remote CAS deadline exceeded",
        ));
    }
    Ok(deadline.saturating_duration_since(now))
}

fn connect_bounded(
    host: &str,
    port: u16,
    connect_timeout: Duration,
    deadline: Instant,
) -> io::Result<TcpStream> {
    let _ = remaining_timeout(deadline)?;
    let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no addresses resolved for remote host",
        ));
    }
    let mut last_err = None;
    for addr in addrs {
        let eff = connect_timeout.min(remaining_timeout(deadline)?);
        match TcpStream::connect_timeout(&addr, eff) {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("connect failed")))
}

fn format_host_header(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else if port == 80 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    }
}

fn http_get(
    host: &str,
    port: u16,
    target: &str,
    token: Option<&str>,
    max_bytes: usize,
    connect_timeout: Duration,
    deadline: Instant,
) -> io::Result<Option<Vec<u8>>> {
    let mut stream = connect_bounded(host, port, connect_timeout, deadline)?;
    let rem = remaining_timeout(deadline)?;
    stream.set_write_timeout(Some(rem))?;
    stream.set_read_timeout(Some(rem))?;

    let mut req = format!(
        "GET {target} HTTP/1.1\r\nHost: {}\r\nAccept: application/octet-stream\r\nConnection: close\r\n",
        format_host_header(host, port)
    );
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;

    let (status, content_length, mut body_prefix) = read_http_headers(&mut stream, deadline)?;
    if status == 404 {
        return Ok(None);
    }
    if status != 200 {
        return Err(io::Error::other(format!("remote GET status {status}")));
    }
    let expected = content_length.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header")
    })?;
    if expected > max_bytes || body_prefix.len() > expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "remote response exceeds limit",
        ));
    }
    let mut body = Vec::with_capacity(expected.min(64 * 1024));
    body.append(&mut body_prefix);
    let mut buf = [0u8; 16 * 1024];
    while body.len() < expected {
        let rem = remaining_timeout(deadline)?;
        stream.set_read_timeout(Some(rem))?;
        let need = (expected - body.len()).min(buf.len());
        let n = stream.read(&mut buf[..need])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated remote HTTP body",
            ));
        }
        body.extend_from_slice(&buf[..n]);
    }
    Ok(Some(body))
}

fn http_put(
    host: &str,
    port: u16,
    target: &str,
    token: Option<&str>,
    body: &[u8],
    connect_timeout: Duration,
    deadline: Instant,
) -> io::Result<()> {
    let mut stream = connect_bounded(host, port, connect_timeout, deadline)?;
    let rem = remaining_timeout(deadline)?;
    stream.set_write_timeout(Some(rem))?;
    stream.set_read_timeout(Some(rem))?;

    let mut req = format!(
        "PUT {target} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n",
        format_host_header(host, port),
        body.len()
    );
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    write_all_bounded(&mut stream, req.as_bytes(), deadline)?;
    write_all_bounded(&mut stream, body, deadline)?;

    let (status, _, _) = read_http_headers(&mut stream, deadline)?;
    if matches!(status, 200 | 201 | 204) {
        Ok(())
    } else {
        Err(io::Error::other(format!("remote PUT status {status}")))
    }
}

fn write_all_bounded(stream: &mut TcpStream, mut data: &[u8], deadline: Instant) -> io::Result<()> {
    while !data.is_empty() {
        let rem = remaining_timeout(deadline)?;
        stream.set_write_timeout(Some(rem))?;
        let chunk = &data[..data.len().min(64 * 1024)];
        match stream.write(chunk) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "remote HTTP write zero",
                ));
            }
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_http_headers(
    stream: &mut TcpStream,
    deadline: Instant,
) -> io::Result<(u16, Option<usize>, Vec<u8>)> {
    let mut raw = Vec::with_capacity(1024);
    let mut buf = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if raw.len() >= MAX_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "remote HTTP headers exceed limit",
            ));
        }
        let rem = remaining_timeout(deadline)?;
        stream.set_read_timeout(Some(rem))?;
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF before end of HTTP headers",
            ));
        }
        raw.extend_from_slice(&buf[..n]);
    };

    let head_str = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 HTTP headers"))?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "empty HTTP response"))?;
    let mut parts = status_line.split_whitespace();
    let proto = parts.next().unwrap_or_default();
    if !proto.starts_with("HTTP/1.") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported HTTP version",
        ));
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP status"))?;

    let mut content_length: Option<usize> = None;
    for line in lines {
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        let key = name.trim();
        let val = val.trim();
        if key.eq_ignore_ascii_case("transfer-encoding") || key.eq_ignore_ascii_case("content-encoding") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported HTTP transfer/content encoding",
            ));
        }
        if key.eq_ignore_ascii_case("content-length") {
            let parsed: usize = val.parse().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length")
            })?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "conflicting Content-Length headers",
                ));
            }
            content_length = Some(parsed);
        }
    }

    let body_prefix = raw[header_end + 4..].to_vec();
    Ok((status, content_length, body_prefix))
}

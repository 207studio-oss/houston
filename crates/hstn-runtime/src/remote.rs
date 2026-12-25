use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use hstn_core::{
    Digest, Generation, InputOracle, ProbeId, ValidatedGeneration, decode_generation,
    encode_generation, validate, validate_inputs,
};
use hstn_sys::{FileLock, write_atomic};

use crate::config::{REMOTE_ALLOW_INSECURE_TOKEN, REMOTE_TOKEN, REMOTE_URL, REMOTE_WRITE};
use crate::protocol::{BearerToken, MAX_BLOB_BYTES, MAX_HEADER_BYTES, MAX_INDEX_BYTES, ProbeIndex};
use crate::script::{ScriptEntry, ScriptKey};
use crate::store::{CasStore, VerifiedBytes, object_is_intact};

const MAX_GEN_BYTES: usize = 8 * 1024 * 1024;
const MAX_GENERATION_TOTAL_BYTES: usize = 512 * 1024 * 1024;
const MAX_CANDIDATE_ATTEMPTS: usize = 4;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
const DEFAULT_OVERALL_TIMEOUT: Duration = Duration::from_secs(10);
const COOLDOWN_WINDOW: Duration = Duration::from_secs(15);
const PARALLEL_FETCH_WORKERS: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteHost {
    Ip(IpAddr),
    Dns(String),
}

impl RemoteHost {
    fn parse_bracketed(raw: &str) -> io::Result<Self> {
        raw.parse::<Ipv6Addr>()
            .map(|ip| Self::Ip(IpAddr::V6(ip)))
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid IPv6 host"))
    }

    fn parse_bare(raw: &str) -> io::Result<Self> {
        if let Ok(ip) = raw.parse::<Ipv4Addr>() {
            return Ok(Self::Ip(IpAddr::V4(ip)));
        }
        let valid_dns = !raw.is_empty()
            && raw.len() <= 253
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
        if !valid_dns {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid host characters",
            ));
        }
        Ok(Self::Dns(raw.to_string()))
    }

    pub fn is_loopback(&self) -> bool {
        match self {
            Self::Ip(ip) => ip.is_loopback(),
            Self::Dns(name) => name.eq_ignore_ascii_case("localhost"),
        }
    }

    fn socket_addrs(&self, port: u16) -> io::Result<Vec<SocketAddr>> {
        match self {
            Self::Ip(ip) => Ok(vec![SocketAddr::new(*ip, port)]),
            Self::Dns(name) => Ok((name.as_str(), port).to_socket_addrs()?.collect()),
        }
    }
}

impl fmt::Display for RemoteHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ip(IpAddr::V6(ip)) => write!(f, "[{ip}]"),
            Self::Ip(IpAddr::V4(ip)) => write!(f, "{ip}"),
            Self::Dns(name) => f.write_str(name),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteEndpoint {
    File(PathBuf),
    Http {
        host: RemoteHost,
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
    token: Option<BearerToken>,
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
    pub fn parse_url(raw: &str, writable: bool, token: Option<BearerToken>) -> io::Result<Self> {
        let allow_insecure_token = REMOTE_ALLOW_INSECURE_TOKEN.read()?.unwrap_or(false);
        Self::parse_url_with_policy(raw, writable, token, allow_insecure_token)
    }

    pub fn parse_url_with_policy(
        raw: &str,
        writable: bool,
        token: Option<BearerToken>,
        allow_insecure_token: bool,
    ) -> io::Result<Self> {
        let trimmed = raw.trim();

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
                let p = if let Some(p_str) = after.strip_prefix(':') {
                    p_str
                        .parse::<u16>()
                        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid port"))?
                } else if after.is_empty() {
                    80
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid IPv6 authority",
                    ));
                };
                (RemoteHost::parse_bracketed(h)?, p)
            } else if let Some((h, p_str)) = authority.rsplit_once(':') {
                let p = p_str
                    .parse::<u16>()
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid port"))?;
                (RemoteHost::parse_bare(h)?, p)
            } else {
                (RemoteHost::parse_bare(authority)?, 80)
            };
            let prefix = prefix_raw.trim_matches('/').to_string();
            if !is_valid_http_prefix(&prefix) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid HTTP path prefix",
                ));
            }
            if token.is_some() && !host.is_loopback() && !allow_insecure_token {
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
            token,
        })
    }

    pub fn from_env() -> io::Result<Option<Self>> {
        let Some(url) = REMOTE_URL.read()? else {
            return Ok(None);
        };
        let writable = REMOTE_WRITE.read()?.unwrap_or(false);
        let token = REMOTE_TOKEN
            .read()?
            .map(|raw| BearerToken::parse(&raw))
            .transpose()?;
        Self::parse_url(&url, writable, token).map(Some)
    }

    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteHealth {
    Reachable,
    Unauthorized,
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
        let ep_id =
            Digest::hash_bytes(self.config.endpoint.display_sanitized().as_bytes()).to_hex();
        self.cooldown_file = Some(
            local_home
                .join("leases")
                .join(format!("remote-cooldown-{}.ts", &ep_id[..16])),
        );
        self
    }

    pub fn from_env(local_home: &Path) -> io::Result<Option<Self>> {
        Ok(RemoteConfig::from_env()?.map(|cfg| Self::new(cfg).with_local_home(local_home)))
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
            RemoteEndpoint::Http { host, port, prefix } => {
                let target = Self::http_target(prefix, "v1/health");
                let status = connect_bounded(host, *port, self.config.connect_timeout, deadline)
                    .and_then(|mut stream| {
                        send_get(
                            &mut stream,
                            host,
                            *port,
                            &target,
                            self.config.token.as_ref(),
                            deadline,
                        )
                    })
                    .map(|head| head.0);
                match status {
                    Ok(200) => RemoteHealth::Reachable,
                    Ok(401) => RemoteHealth::Unauthorized,
                    _ => RemoteHealth::Unreachable,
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
        let mut session = self.open_session();
        let index_bytes = match self.get_object_with(
            &mut session,
            &format!("v1/probes/{probe_hex}/index"),
            MAX_INDEX_BYTES,
            deadline,
        ) {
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
        let candidates = ProbeIndex::parse(&index_bytes).unwrap_or_default();
        for &gen_digest in candidates.entries().iter().take(MAX_CANDIDATE_ATTEMPTS) {
            if Instant::now() >= deadline {
                return None;
            }
            let gen_hex = gen_digest.to_hex();
            let gen_bytes = match self.get_object_with(
                &mut session,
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
            let Ok(generation) = decode_generation(&gen_bytes) else {
                continue;
            };
            if generation.probe != probe {
                continue;
            }
            if validate_inputs(&generation, oracle).is_err() {
                continue;
            }

            let Ok(_gc) = store.shared_gc_lease() else {
                return None;
            };
            let required: Vec<Digest> = generation.required_blobs().into_iter().collect();
            match self.fetch_blobs_into_store_inner(store, &required, &mut session, deadline) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => {
                    self.mark_cooldown();
                    return None;
                }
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

    pub fn pull_script_candidates(&self, key: ScriptKey) -> Vec<ScriptEntry> {
        if self.is_in_cooldown() {
            return Vec::new();
        }
        let deadline = Instant::now() + self.config.overall_timeout;
        let key_hex = key.0.to_hex();
        let mut session = self.open_session();
        let index_bytes = match self.get_object_with(
            &mut session,
            &format!("v1/scripts/{key_hex}/index"),
            MAX_INDEX_BYTES,
            deadline,
        ) {
            Ok(Some(b)) => {
                self.clear_cooldown();
                b
            }
            Ok(None) => {
                self.clear_cooldown();
                return Vec::new();
            }
            Err(_) => {
                self.mark_cooldown();
                return Vec::new();
            }
        };
        let mut out = Vec::new();
        let candidates = ProbeIndex::parse(&index_bytes).unwrap_or_default();
        for &entry_digest in candidates.entries().iter().take(MAX_CANDIDATE_ATTEMPTS) {
            if Instant::now() >= deadline {
                break;
            }
            let entry_hex = entry_digest.to_hex();
            match self.get_object_with(
                &mut session,
                &format!("v1/scripts/{key_hex}/{entry_hex}"),
                MAX_GEN_BYTES,
                deadline,
            ) {
                Ok(Some(b)) => {
                    if let Ok(object) = VerifiedBytes::check(&entry_digest, &b)
                        && let Ok(entry) = ScriptEntry::parse(object.bytes())
                    {
                        out.push(entry);
                    }
                }
                Ok(None) => continue,
                Err(_) => {
                    self.mark_cooldown();
                    break;
                }
            }
        }
        out
    }

    pub fn fetch_blobs_into_store(&self, store: &CasStore, digests: &[Digest]) -> bool {
        if self.is_in_cooldown() {
            return false;
        }
        let deadline = Instant::now() + self.config.overall_timeout;
        let mut session = self.open_session();
        match self.fetch_blobs_into_store_inner(store, digests, &mut session, deadline) {
            Ok(ok) => ok,
            Err(_) => {
                self.mark_cooldown();
                false
            }
        }
    }

    fn fetch_blobs_into_store_inner(
        &self,
        store: &CasStore,
        digests: &[Digest],
        session: &mut HttpSession,
        deadline: Instant,
    ) -> io::Result<bool> {
        let mut missing: Vec<Digest> = Vec::new();
        for &d in digests {
            if !(store.has_blob(&d) && store.verify_blob(&d)) && !missing.contains(&d) {
                missing.push(d);
            }
        }
        if missing.is_empty() {
            return Ok(true);
        }

        if missing.len() >= PARALLEL_FETCH_WORKERS
            && matches!(self.config.endpoint, RemoteEndpoint::Http { .. })
        {
            return self.fetch_blobs_parallel(store, &missing, deadline);
        }

        let mut total_fetched_bytes: usize = 0;
        let mut fetched: Vec<(Digest, Vec<u8>)> = Vec::with_capacity(missing.len());
        for blob_digest in missing {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            let remaining_budget = MAX_GENERATION_TOTAL_BYTES.saturating_sub(total_fetched_bytes);
            if remaining_budget == 0 {
                return Ok(false);
            }
            let blob_hex = blob_digest.to_hex();
            let Some(bytes) = self.get_object_with(
                session,
                &format!("v1/blobs/{blob_hex}"),
                MAX_BLOB_BYTES.min(remaining_budget),
                deadline,
            )?
            else {
                return Ok(false);
            };
            total_fetched_bytes = total_fetched_bytes.saturating_add(bytes.len());
            fetched.push((blob_digest, bytes));
        }

        for (digest, bytes) in fetched {
            if store.put_verified_blob_bytes(&digest, &bytes).is_err() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn fetch_blobs_parallel(
        &self,
        store: &CasStore,
        missing: &[Digest],
        deadline: Instant,
    ) -> io::Result<bool> {
        let next_idx = AtomicUsize::new(0);
        let total_bytes = AtomicUsize::new(0);
        let missing_or_corrupt = AtomicBool::new(false);
        let transport_err = AtomicBool::new(false);
        let workers = PARALLEL_FETCH_WORKERS.min(missing.len());

        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    let mut sess = self.open_session();
                    loop {
                        if missing_or_corrupt.load(Ordering::Relaxed)
                            || transport_err.load(Ordering::Relaxed)
                            || Instant::now() >= deadline
                        {
                            break;
                        }
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= missing.len() {
                            break;
                        }
                        let digest = missing[idx];
                        let used = total_bytes.load(Ordering::Relaxed);
                        let rem_budget = MAX_GENERATION_TOTAL_BYTES.saturating_sub(used);
                        if rem_budget == 0 {
                            missing_or_corrupt.store(true, Ordering::Relaxed);
                            break;
                        }
                        let blob_hex = digest.to_hex();
                        match self.get_object_with(
                            &mut sess,
                            &format!("v1/blobs/{blob_hex}"),
                            MAX_BLOB_BYTES.min(rem_budget),
                            deadline,
                        ) {
                            Ok(Some(bytes)) => {
                                let new_total = total_bytes
                                    .fetch_add(bytes.len(), Ordering::Relaxed)
                                    + bytes.len();
                                if new_total > MAX_GENERATION_TOTAL_BYTES
                                    || store.put_verified_blob_bytes(&digest, &bytes).is_err()
                                {
                                    missing_or_corrupt.store(true, Ordering::Relaxed);
                                    break;
                                }
                            }
                            Ok(None) => {
                                missing_or_corrupt.store(true, Ordering::Relaxed);
                                break;
                            }
                            Err(_) => {
                                transport_err.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                });
            }
        });

        if transport_err.load(Ordering::Relaxed) {
            return Err(io::Error::other("parallel remote blob fetch failed"));
        }
        if missing_or_corrupt.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return Ok(false);
        }
        Ok(missing.iter().all(|d| store.has_blob(d)))
    }

    pub fn push_generation(&self, store: &CasStore, generation: &Generation) -> io::Result<()> {
        if !self.config.writable || self.is_in_cooldown() {
            return Ok(());
        }
        let deadline = Instant::now() + self.config.overall_timeout;
        let mut session = self.open_session();

        for blob in generation.required_blobs() {
            if let Err(err) = self.push_blob_if_missing(&mut session, store, blob, deadline) {
                self.mark_cooldown();
                return Err(err);
            }
        }

        let encoded = encode_generation(generation);
        let object = VerifiedBytes::hash(&encoded);
        let gen_digest = object.digest();
        let probe_hex = generation.probe.0.to_hex();
        let gen_hex = gen_digest.to_hex();
        if let Err(err) = self.put_object_with(
            &mut session,
            &format!("v1/probes/{probe_hex}/{gen_hex}"),
            &RemoteWrite::Verified(object),
            deadline,
        ) {
            self.mark_cooldown();
            return Err(err);
        }

        if let Err(err) =
            self.update_named_index(&mut session, "probes", &probe_hex, gen_digest, deadline)
        {
            self.mark_cooldown();
            return Err(err);
        }
        self.clear_cooldown();
        Ok(())
    }

    pub fn push_script_entry(
        &self,
        store: &CasStore,
        key: ScriptKey,
        entry: &ScriptEntry,
    ) -> io::Result<()> {
        if !self.config.writable || self.is_in_cooldown() {
            return Ok(());
        }
        let result = store.load_script_result(entry)?;
        let deadline = Instant::now() + self.config.overall_timeout;
        let key_hex = key.0.to_hex();
        let mut session = self.open_session();

        for blob in entry.required_blobs(&result) {
            if let Err(err) = self.push_blob_if_missing(&mut session, store, blob, deadline) {
                self.mark_cooldown();
                return Err(err);
            }
        }

        let encoded = entry.encode();
        let object = VerifiedBytes::hash(&encoded);
        let entry_digest = object.digest();
        let entry_hex = entry_digest.to_hex();
        if let Err(err) = self.put_object_with(
            &mut session,
            &format!("v1/scripts/{key_hex}/{entry_hex}"),
            &RemoteWrite::Verified(object),
            deadline,
        ) {
            self.mark_cooldown();
            return Err(err);
        }

        if let Err(err) =
            self.update_named_index(&mut session, "scripts", &key_hex, entry_digest, deadline)
        {
            self.mark_cooldown();
            return Err(err);
        }
        self.clear_cooldown();
        Ok(())
    }

    fn push_blob_if_missing(
        &self,
        session: &mut HttpSession,
        store: &CasStore,
        blob: Digest,
        deadline: Instant,
    ) -> io::Result<()> {
        let blob_hex = blob.to_hex();
        let rel = format!("v1/blobs/{blob_hex}");
        if self
            .has_intact_object_with(session, &rel, &blob, deadline)
            .unwrap_or(false)
        {
            return Ok(());
        }
        let bytes = store.read_blob(&blob)?;
        let object = VerifiedBytes::check(&blob, &bytes)?;
        self.put_object_with(session, &rel, &RemoteWrite::Verified(object), deadline)
    }

    fn update_named_index(
        &self,
        session: &mut HttpSession,
        kind: &str,
        key_hex: &str,
        new_entry: Digest,
        deadline: Instant,
    ) -> io::Result<()> {
        let rel = format!("v1/{kind}/{key_hex}/index");
        let update = ProbeIndex::from(new_entry);
        let (_lock, index) = match &self.config.endpoint {
            RemoteEndpoint::File(base) => {
                let lock = FileLock::acquire_exclusive(
                    &base.join("v1").join(kind).join(key_hex).join("index.lock"),
                )?;
                let existing = self
                    .get_object_with(session, &rel, MAX_INDEX_BYTES, deadline)?
                    .and_then(|bytes| ProbeIndex::parse(&bytes))
                    .unwrap_or_default();
                (Some(lock), update.merge(&existing))
            }
            RemoteEndpoint::Http { .. } => (None, update),
        };
        self.put_object_with(
            session,
            &rel,
            &RemoteWrite::Mutable(index.encode().as_bytes()),
            deadline,
        )
    }

    fn open_session(&self) -> HttpSession {
        HttpSession { stream: None }
    }

    fn http_target(prefix: &str, rel_path: &str) -> String {
        if prefix.is_empty() {
            format!("/{rel_path}")
        } else {
            format!("/{prefix}/{rel_path}")
        }
    }

    fn has_intact_object_with(
        &self,
        session: &mut HttpSession,
        rel_path: &str,
        digest: &Digest,
        deadline: Instant,
    ) -> io::Result<bool> {
        match &self.config.endpoint {
            RemoteEndpoint::File(base) => Ok(object_is_intact(&base.join(rel_path), digest)),
            RemoteEndpoint::Http { host, port, prefix } => {
                let target = Self::http_target(prefix, rel_path);
                session.head(
                    host,
                    *port,
                    &target,
                    self.config.token.as_ref(),
                    self.config.connect_timeout,
                    deadline,
                )
            }
        }
    }

    fn get_object_with(
        &self,
        session: &mut HttpSession,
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
                let target = Self::http_target(prefix, rel_path);
                session.get(
                    host,
                    *port,
                    &target,
                    self.config.token.as_ref(),
                    max_bytes,
                    self.config.connect_timeout,
                    deadline,
                )
            }
        }
    }

    fn put_object_with(
        &self,
        session: &mut HttpSession,
        rel_path: &str,
        write: &RemoteWrite<'_>,
        deadline: Instant,
    ) -> io::Result<()> {
        match &self.config.endpoint {
            RemoteEndpoint::File(base) => {
                let full = base.join(rel_path);
                match write {
                    RemoteWrite::Verified(object) => object.install_beside(&full).map(drop),
                    RemoteWrite::Mutable(bytes) => write_atomic(&full, bytes),
                }
            }
            RemoteEndpoint::Http { host, port, prefix } => {
                let target = Self::http_target(prefix, rel_path);
                session.put(
                    host,
                    *port,
                    &target,
                    self.config.token.as_ref(),
                    write.bytes(),
                    self.config.connect_timeout,
                    deadline,
                )
            }
        }
    }
}

enum RemoteWrite<'a> {
    Verified(VerifiedBytes<'a>),
    Mutable(&'a [u8]),
}

impl RemoteWrite<'_> {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Verified(object) => object.bytes(),
            Self::Mutable(bytes) => bytes,
        }
    }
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
    host: &RemoteHost,
    port: u16,
    connect_timeout: Duration,
    deadline: Instant,
) -> io::Result<TcpStream> {
    let _ = remaining_timeout(deadline)?;
    let addrs = host.socket_addrs(port)?;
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
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("connect failed")))
}

fn format_host_header(host: &RemoteHost, port: u16) -> String {
    if port == 80 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    }
}

struct HttpSession {
    stream: Option<TcpStream>,
}

impl HttpSession {
    fn ensure_stream(
        &mut self,
        host: &RemoteHost,
        port: u16,
        connect_timeout: Duration,
        deadline: Instant,
    ) -> io::Result<TcpStream> {
        if let Some(s) = self.stream.take() {
            return Ok(s);
        }
        connect_bounded(host, port, connect_timeout, deadline)
    }

    #[allow(clippy::too_many_arguments)]
    fn get(
        &mut self,
        host: &RemoteHost,
        port: u16,
        target: &str,
        token: Option<&BearerToken>,
        max_bytes: usize,
        connect_timeout: Duration,
        deadline: Instant,
    ) -> io::Result<Option<Vec<u8>>> {
        let had_cached = self.stream.is_some();
        match self.get_once(
            host,
            port,
            target,
            token,
            max_bytes,
            connect_timeout,
            deadline,
        ) {
            Ok(res) => Ok(res),
            Err(_) if had_cached && Instant::now() < deadline => {
                self.stream = None;
                self.get_once(
                    host,
                    port,
                    target,
                    token,
                    max_bytes,
                    connect_timeout,
                    deadline,
                )
            }
            Err(e) => {
                self.stream = None;
                Err(e)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn get_once(
        &mut self,
        host: &RemoteHost,
        port: u16,
        target: &str,
        token: Option<&BearerToken>,
        max_bytes: usize,
        connect_timeout: Duration,
        deadline: Instant,
    ) -> io::Result<Option<Vec<u8>>> {
        let mut stream = self.ensure_stream(host, port, connect_timeout, deadline)?;
        let (status, content_length, keep_alive, mut body_prefix) =
            send_get(&mut stream, host, port, target, token, deadline)?;
        if status == 404 {
            let drain_len = content_length.unwrap_or(0);
            if keep_alive && drain_body(&mut stream, drain_len, &body_prefix, deadline).is_ok() {
                self.stream = Some(stream);
            }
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
        if keep_alive {
            self.stream = Some(stream);
        }
        Ok(Some(body))
    }

    fn head(
        &mut self,
        host: &RemoteHost,
        port: u16,
        target: &str,
        token: Option<&BearerToken>,
        connect_timeout: Duration,
        deadline: Instant,
    ) -> io::Result<bool> {
        let had_cached = self.stream.is_some();
        match self.head_once(host, port, target, token, connect_timeout, deadline) {
            Ok(res) => Ok(res),
            Err(_) if had_cached && Instant::now() < deadline => {
                self.stream = None;
                self.head_once(host, port, target, token, connect_timeout, deadline)
            }
            Err(e) => {
                self.stream = None;
                Err(e)
            }
        }
    }

    fn head_once(
        &mut self,
        host: &RemoteHost,
        port: u16,
        target: &str,
        token: Option<&BearerToken>,
        connect_timeout: Duration,
        deadline: Instant,
    ) -> io::Result<bool> {
        let mut stream = self.ensure_stream(host, port, connect_timeout, deadline)?;
        let rem = remaining_timeout(deadline)?;
        stream.set_write_timeout(Some(rem))?;
        stream.set_read_timeout(Some(rem))?;

        let mut req = format!(
            "HEAD {target} HTTP/1.1\r\nHost: {}\r\nConnection: keep-alive\r\n",
            format_host_header(host, port)
        );
        if let Some(tok) = token {
            req.push_str(&format!("Authorization: Bearer {}\r\n", tok.as_str()));
        }
        req.push_str("\r\n");
        write_all_bounded(&mut stream, req.as_bytes(), deadline)?;

        let (status, _, keep_alive, body_prefix) = read_http_headers(&mut stream, deadline)?;
        if keep_alive && body_prefix.is_empty() {
            self.stream = Some(stream);
        }
        match status {
            200 => Ok(true),
            404 | 405 => Ok(false),
            _ => Err(io::Error::other(format!("remote HEAD status {status}"))),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn put(
        &mut self,
        host: &RemoteHost,
        port: u16,
        target: &str,
        token: Option<&BearerToken>,
        body: &[u8],
        connect_timeout: Duration,
        deadline: Instant,
    ) -> io::Result<()> {
        let had_cached = self.stream.is_some();
        match self.put_once(host, port, target, token, body, connect_timeout, deadline) {
            Ok(()) => Ok(()),
            Err(_) if had_cached && Instant::now() < deadline => {
                self.stream = None;
                self.put_once(host, port, target, token, body, connect_timeout, deadline)
            }
            Err(e) => {
                self.stream = None;
                Err(e)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn put_once(
        &mut self,
        host: &RemoteHost,
        port: u16,
        target: &str,
        token: Option<&BearerToken>,
        body: &[u8],
        connect_timeout: Duration,
        deadline: Instant,
    ) -> io::Result<()> {
        let mut stream = self.ensure_stream(host, port, connect_timeout, deadline)?;
        let rem = remaining_timeout(deadline)?;
        stream.set_write_timeout(Some(rem))?;
        stream.set_read_timeout(Some(rem))?;

        let mut req = format!(
            "PUT {target} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: keep-alive\r\n",
            format_host_header(host, port),
            body.len()
        );
        if let Some(tok) = token {
            req.push_str(&format!("Authorization: Bearer {}\r\n", tok.as_str()));
        }
        req.push_str("\r\n");
        write_all_bounded(&mut stream, req.as_bytes(), deadline)?;
        write_all_bounded(&mut stream, body, deadline)?;

        let (status, content_length, keep_alive, body_prefix) =
            read_http_headers(&mut stream, deadline)?;
        if matches!(status, 200 | 201 | 204) {
            let drain_len = content_length.unwrap_or(0);
            if keep_alive && drain_body(&mut stream, drain_len, &body_prefix, deadline).is_ok() {
                self.stream = Some(stream);
            }
            Ok(())
        } else {
            Err(io::Error::other(format!("remote PUT status {status}")))
        }
    }
}

fn send_get(
    stream: &mut TcpStream,
    host: &RemoteHost,
    port: u16,
    target: &str,
    token: Option<&BearerToken>,
    deadline: Instant,
) -> io::Result<(u16, Option<usize>, bool, Vec<u8>)> {
    let rem = remaining_timeout(deadline)?;
    stream.set_write_timeout(Some(rem))?;
    stream.set_read_timeout(Some(rem))?;

    let mut req = format!(
        "GET {target} HTTP/1.1\r\nHost: {}\r\nAccept: application/octet-stream\r\nConnection: keep-alive\r\n",
        format_host_header(host, port)
    );
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {}\r\n", tok.as_str()));
    }
    req.push_str("\r\n");
    write_all_bounded(stream, req.as_bytes(), deadline)?;
    read_http_headers(stream, deadline)
}

fn drain_body(
    stream: &mut TcpStream,
    expected: usize,
    prefix: &[u8],
    deadline: Instant,
) -> io::Result<()> {
    if prefix.len() > expected || expected > 64 * 1024 {
        return Err(io::Error::other("response body too large to drain"));
    }
    let mut left = expected - prefix.len();
    let mut buf = [0u8; 2048];
    while left > 0 {
        let rem = remaining_timeout(deadline)?;
        stream.set_read_timeout(Some(rem))?;
        let need = left.min(buf.len());
        let n = stream.read(&mut buf[..need])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF draining HTTP response",
            ));
        }
        left -= n;
    }
    Ok(())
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
) -> io::Result<(u16, Option<usize>, bool, Vec<u8>)> {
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
    let mut keep_alive = proto == "HTTP/1.1";
    for line in lines {
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        let key = name.trim();
        let val = val.trim();
        if key.eq_ignore_ascii_case("transfer-encoding")
            || key.eq_ignore_ascii_case("content-encoding")
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported HTTP transfer/content encoding",
            ));
        }
        if key.eq_ignore_ascii_case("connection") {
            if val.eq_ignore_ascii_case("close") {
                keep_alive = false;
            } else if val.eq_ignore_ascii_case("keep-alive") {
                keep_alive = true;
            }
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
    Ok((status, content_length, keep_alive, body_prefix))
}

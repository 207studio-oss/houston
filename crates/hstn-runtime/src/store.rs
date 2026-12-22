use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use hstn_core::{
    Digest, Generation, ProbeId, Root, Session, SessionId, View, decode_generation, decode_session,
    decode_view, encode_generation, encode_session, encode_view,
};
use hstn_sys::{
    FileLock, PlacementKind, install_new_inode_atomic, os_bytes_to_path, remove_read_only_file,
    set_read_only, try_clone_new_inode, unique_staging_path, write_atomic,
};
use memchr::memmem;
use serde_json::{Value, json};

pub const DEFAULT_CAP_BYTES: u64 = 8 << 30;
pub const DEFAULT_MIN_FREE_DISK_BYTES: u64 = 1 << 30;
const IO_BUF_BYTES: usize = 256 * 1024;
const STATS_DELTA_COMPACT_BYTES: u64 = 64 * 1024;

pub fn parse_byte_size(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let num: f64 = s[..split].parse().ok()?;
    if !num.is_finite() || num < 0.0 {
        return None;
    }
    let mult: u64 = match s[split..].trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        _ => return None,
    };
    Some((num * mult as f64) as u64)
}

pub fn configured_cap_bytes() -> u64 {
    std::env::var("HSTN_CAP")
        .ok()
        .and_then(|v| parse_byte_size(&v))
        .unwrap_or(DEFAULT_CAP_BYTES)
}

pub fn configured_min_free_disk_bytes() -> u64 {
    std::env::var("HSTN_MIN_FREE_DISK")
        .ok()
        .and_then(|v| parse_byte_size(&v))
        .unwrap_or(DEFAULT_MIN_FREE_DISK_BYTES)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreUsage {
    pub blob_bytes: u64,
    pub blob_count: usize,
    pub generation_count: usize,
    pub session_count: usize,
    pub view_count: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub removed_generations: usize,
    pub removed_sessions: usize,
    pub removed_buildscripts: usize,
    pub removed_blobs: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IntegrityReport {
    pub checked_blobs: usize,
    pub corrupt_blobs: Vec<Digest>,
    pub checked_generations: usize,
    pub corrupt_generations: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct CasStore {
    root: PathBuf,
}

impl CasStore {
    pub fn open(root: PathBuf) -> io::Result<Self> {
        let fresh = !root.join("probes").is_dir();
        if fresh {
            for sub in ["blobs", "generations", "sessions", "views", "leases", "probes"] {
                fs::create_dir_all(root.join(sub))?;
            }
        }
        let store = Self { root };
        if fresh && !store.stats_path().is_file() {
            store.write_stats_hint(StoreUsage::default(), None, true);
        }
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn shared_gc_lease(&self) -> io::Result<FileLock> {
        FileLock::acquire_shared(&self.gc_lock_path())
    }

    pub fn blob_path(&self, digest: &Digest) -> PathBuf {
        let hex = digest.to_hex();
        self.root.join("blobs").join(&hex[..2]).join(hex)
    }

    pub fn has_blob(&self, digest: &Digest) -> bool {
        self.blob_path(digest).is_file()
    }

    pub fn verify_blob(&self, digest: &Digest) -> bool {
        hash_file_streaming(&self.blob_path(digest)).is_ok_and(|actual| actual == *digest)
    }

    pub fn put_bytes(&self, bytes: &[u8]) -> io::Result<Digest> {
        let digest = Digest::hash_bytes(bytes);
        self.install_verified_bytes(&digest, bytes)?;
        Ok(digest)
    }

    pub fn put_verified_blob_bytes(&self, expected: &Digest, bytes: &[u8]) -> io::Result<()> {
        let actual = Digest::hash_bytes(bytes);
        if &actual != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("remote blob digest mismatch: expected {expected}, got {actual}"),
            ));
        }
        self.install_verified_bytes(expected, bytes)
    }

    pub fn put_bytes_and_scan<T: Copy + Eq>(
        &self,
        bytes: &[u8],
        needles: &[(T, Vec<u8>)],
    ) -> io::Result<(Digest, Vec<T>)> {
        let digest = Digest::hash_bytes(bytes);
        let mut matched: Vec<T> = Vec::new();
        for (tag, needle) in needles {
            if !needle.is_empty()
                && !matched.contains(tag)
                && memmem::find(bytes, needle).is_some()
            {
                matched.push(*tag);
            }
        }
        self.install_verified_bytes(&digest, bytes)?;
        Ok((digest, matched))
    }

    fn install_verified_bytes(&self, digest: &Digest, bytes: &[u8]) -> io::Result<()> {
        let dst = self.blob_path(digest);
        if dst.is_file() {
            if self.verify_blob(digest) {
                return Ok(());
            }
            let _ = remove_read_only_file(&dst);
        }
        let parent = dst.parent().unwrap_or(&self.root);
        fs::create_dir_all(parent)?;
        let staged = unique_staging_path(parent);
        if let Err(err) = fs::write(&staged, bytes) {
            let _ = fs::remove_file(&staged);
            return Err(err);
        }
        if let Err(err) = set_read_only(&staged) {
            let _ = fs::remove_file(&staged);
            return Err(err);
        }
        if let Err(err) = fs::rename(&staged, &dst) {
            let _ = remove_read_only_file(&staged);
            if !self.verify_blob(digest) {
                return Err(err);
            }
            return Ok(());
        }
        self.append_stats_delta(i64::try_from(bytes.len()).unwrap_or(i64::MAX), 1, 0, 0, 0);
        Ok(())
    }

    pub fn put_file(&self, src: &Path) -> io::Result<Digest> {
        self.put_file_and_scan::<()>(src, &[]).map(|(digest, _)| digest)
    }

    pub fn put_file_and_scan<T: Copy + Eq>(
        &self,
        src: &Path,
        needles: &[(T, Vec<u8>)],
    ) -> io::Result<(Digest, Vec<T>)> {
        let staging_dir = self.root.join("blobs").join(".staging");
        fs::create_dir_all(&staging_dir)?;
        let staged = unique_staging_path(&staging_dir);
        let (digest, matched, size) = match try_clone_new_inode(src, &staged) {
            Ok(Some(_)) => {
                let size = fs::metadata(&staged).map(|m| m.len()).unwrap_or(0);
                match scan_file_streaming(&staged, needles) {
                    Ok((digest, matched)) => (digest, matched, size),
                    Err(err) => {
                        let _ = fs::remove_file(&staged);
                        return Err(err);
                    }
                }
            }
            Ok(None) => match copy_and_scan_streaming(src, &staged, needles) {
                Ok(v) => v,
                Err(err) => {
                    let _ = fs::remove_file(&staged);
                    return Err(err);
                }
            },
            Err(err) => {
                let _ = fs::remove_file(&staged);
                return Err(err);
            }
        };
        let dst = self.blob_path(&digest);
        if dst.is_file() {
            if self.verify_blob(&digest) {
                let _ = fs::remove_file(&staged);
                return Ok((digest, matched));
            }
            let _ = remove_read_only_file(&dst);
        }
        let parent = dst.parent().unwrap_or(&self.root);
        fs::create_dir_all(parent)?;
        if let Err(err) = set_read_only(&staged) {
            let _ = fs::remove_file(&staged);
            return Err(err);
        }
        if let Err(err) = fs::rename(&staged, &dst) {
            let _ = remove_read_only_file(&staged);
            if !self.verify_blob(&digest) {
                return Err(err);
            }
            return Ok((digest, matched));
        }
        self.append_stats_delta(i64::try_from(size).unwrap_or(i64::MAX), 1, 0, 0, 0);
        Ok((digest, matched))
    }

    pub fn read_blob(&self, digest: &Digest) -> io::Result<Vec<u8>> {
        let bytes = fs::read(self.blob_path(digest))?;
        let actual = Digest::hash_bytes(&bytes);
        if &actual != digest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("corrupt blob {digest}"),
            ));
        }
        Ok(bytes)
    }

    pub fn publish_generation(&self, generation: &Generation) -> io::Result<Digest> {
        for blob in generation.required_blobs() {
            if !self.has_blob(&blob) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("missing required blob {blob}"),
                ));
            }
        }
        let input_id = generation.input_id();
        let path = self.generation_path(generation.probe, input_id);
        let existed = path.is_file();
        let encoded = encode_generation(generation);
        write_atomic(&path, &encoded)?;
        if !existed {
            self.append_stats_delta(0, 0, 1, 0, 0);
        }
        Ok(input_id)
    }

    pub fn has_probe_dir(&self, probe: ProbeId) -> bool {
        self.probe_generations_dir(probe).is_dir()
    }

    pub fn generations_for_probe(&self, probe: ProbeId) -> io::Result<Vec<Generation>> {
        let dir = self.probe_generations_dir(probe);
        let Ok(rd) = fs::read_dir(&dir) else {
            return Ok(Vec::new());
        };
        let mut entries: Vec<(SystemTime, Generation)> = Vec::new();
        for entry in rd.filter_map(Result::ok) {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("gen") {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(generation) = decode_generation(&bytes) else {
                continue;
            };
            if generation.probe != probe {
                continue;
            }
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            entries.push((mtime, generation));
        }
        entries.sort_by_key(|a| std::cmp::Reverse(a.0));
        Ok(entries.into_iter().map(|(_, g)| g).collect())
    }

    pub fn publish_session(&self, session: &Session) -> io::Result<SessionId> {
        for blob in [session.depgraph, session.qcache]
            .into_iter()
            .chain(session.products.iter().copied())
        {
            if !self.has_blob(&blob) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("missing session blob {blob}"),
                ));
            }
        }
        let id = session.id();
        let path = self.session_path(id);
        let existed = path.is_file();
        write_atomic(&path, &encode_session(session))?;
        if !existed {
            self.append_stats_delta(0, 0, 0, 1, 0);
        }
        Ok(id)
    }

    pub(crate) fn remove_session_file(&self, id: SessionId) -> bool {
        let path = self.session_path(id);
        if fs::remove_file(&path).is_ok() {
            self.append_stats_delta(0, 0, 0, -1, 0);
            true
        } else {
            false
        }
    }

    pub fn load_session(&self, id: SessionId) -> io::Result<Session> {
        let bytes = fs::read(self.session_path(id))?;
        decode_session(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn save_view(&self, name: &str, view: &View) -> io::Result<PathBuf> {
        let safe = Digest::hash_bytes(name.as_bytes()).to_hex();
        let path = self.root.join("views").join(format!("{safe}.view"));
        let existed = path.is_file();
        write_atomic(&path, &encode_view(view))?;
        if !existed {
            self.append_stats_delta(0, 0, 0, 0, 1);
        }
        Ok(path)
    }

    pub fn load_view(&self, name: &str) -> io::Result<View> {
        let safe = Digest::hash_bytes(name.as_bytes()).to_hex();
        let bytes = fs::read(self.root.join("views").join(format!("{safe}.view")))?;
        decode_view(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn materialize_view(
        &self,
        target_root: &Path,
        view: &View,
    ) -> io::Result<Vec<PlacementKind>> {
        let mut placements = Vec::with_capacity(view.entries().len());
        for entry in view.entries() {
            if entry.target_rel.root() != Root::Target {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "view entry must target Root::Target",
                ));
            }
            let src = self.blob_path(&entry.blob);
            if !src.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("missing view blob {}", entry.blob),
                ));
            }
            let rel = os_bytes_to_path(entry.target_rel.rel_bytes())?;
            let dst = target_root.join(rel);
            let kind = install_new_inode_atomic(&src, &dst, entry.executable)?;
            placements.push(kind);
        }
        Ok(placements)
    }

    pub fn usage_fast(&self) -> io::Result<StoreUsage> {
        if let Some((usage, _, delta_bytes)) = self.read_stats_hint_raw()
            && delta_bytes <= STATS_DELTA_COMPACT_BYTES
        {
            return Ok(usage);
        }
        self.usage()
    }

    pub fn estimated_blob_bytes(&self) -> Option<u64> {
        self.read_stats_hint().map(|(u, _)| u.blob_bytes)
    }

    pub fn usage(&self) -> io::Result<StoreUsage> {
        let blobs = self.scan_blobs()?;
        let blob_bytes = blobs.values().map(|(_, sz)| *sz).sum();
        let generation_count = self.scan_generation_files()?.len();
        let session_count = count_files_with_ext(&self.root.join("sessions"), "sess");
        let view_count = count_files_with_ext(&self.root.join("views"), "view");
        let usage = StoreUsage {
            blob_bytes,
            blob_count: blobs.len(),
            generation_count,
            session_count,
            view_count,
        };
        let last_gc = self.read_stats_hint().and_then(|(_, g)| g);
        self.write_stats_hint(usage, last_gc, true);
        Ok(usage)
    }

    pub fn verify_integrity(&self) -> io::Result<IntegrityReport> {
        let mut report = IntegrityReport::default();
        for (digest, (path, _)) in self.scan_blobs()? {
            report.checked_blobs += 1;
            match hash_file_streaming(&path) {
                Ok(actual) if actual == digest => {}
                _ => report.corrupt_blobs.push(digest),
            }
        }
        for (_, path) in self.scan_generation_files()? {
            report.checked_generations += 1;
            let ok = fs::read(&path)
                .ok()
                .and_then(|b| decode_generation(&b).ok())
                .is_some_and(|g| g.required_blobs().into_iter().all(|d| self.has_blob(&d)));
            if !ok {
                report.corrupt_generations.push(path);
            }
        }
        Ok(report)
    }

    pub fn gc(&self, cap_bytes: u64, active_roots: &[Digest]) -> io::Result<GcReport> {
        let _lock = FileLock::acquire_exclusive(&self.gc_lock_path())?;
        self.gc_locked(cap_bytes, active_roots)
    }

    pub fn try_gc_nonblocking(
        &self,
        cap_bytes: u64,
        active_roots: &[Digest],
    ) -> io::Result<Option<GcReport>> {
        let Some(_lock) = FileLock::try_exclusive(&self.gc_lock_path())? else {
            return Ok(None);
        };
        self.gc_locked(cap_bytes, active_roots).map(Some)
    }

    fn gc_locked(&self, cap_bytes: u64, active_roots: &[Digest]) -> io::Result<GcReport> {
        let blobs = self.scan_blobs()?;
        let bytes_before: u64 = blobs.values().map(|(_, sz)| *sz).sum();

        let views = self.scan_views();
        let view_count = views.len();
        let mut hard_pinned: BTreeSet<Digest> = active_roots.iter().copied().collect();
        for view in views {
            for entry in view.entries() {
                hard_pinned.insert(entry.blob);
            }
        }

        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum GcRootKind {
            Session(SessionId),
            BuildScript,
            Generation,
        }

        struct GcRoot {
            kind: GcRootKind,
            mtime: SystemTime,
            path: PathBuf,
            blobs: Vec<Digest>,
            pinned: bool,
        }

        let mut roots: Vec<GcRoot> = Vec::new();
        let mut live_generations = 0usize;

        for (mtime, path) in self.scan_generation_files()? {
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(generation) = decode_generation(&bytes) else {
                let _ = fs::remove_file(&path);
                continue;
            };
            live_generations += 1;
            let is_pinned = generation_is_hard_pinned(&generation, &hard_pinned);
            let unique_blobs: Vec<Digest> = generation
                .required_blobs()
                .into_iter()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            roots.push(GcRoot {
                kind: GcRootKind::Generation,
                mtime,
                path,
                blobs: unique_blobs,
                pinned: is_pinned,
            });
        }

        let mut live_sessions: BTreeSet<SessionId> = BTreeSet::new();
        for (mtime, path, id, sess_blobs) in self.scan_session_entries() {
            live_sessions.insert(id);
            roots.push(GcRoot {
                kind: GcRootKind::Session(id),
                mtime,
                path,
                blobs: sess_blobs,
                pinned: false,
            });
        }

        for (mtime, path, bs_blobs) in self.scan_buildscript_entries() {
            roots.push(GcRoot {
                kind: GcRootKind::BuildScript,
                mtime,
                path,
                blobs: bs_blobs,
                pinned: false,
            });
        }

        roots.sort_by_key(|r| (r.mtime, r.kind));

        let mut refcounts: BTreeMap<Digest, usize> = BTreeMap::new();
        for b in &hard_pinned {
            *refcounts.entry(*b).or_insert(0) += 1;
        }
        for r in &roots {
            for b in &r.blobs {
                *refcounts.entry(*b).or_insert(0) += 1;
            }
        }

        let mut bytes_after = bytes_before;
        let mut removed_blobs = 0usize;
        let mut removed_generations = 0usize;
        let mut removed_sessions = 0usize;
        let mut removed_buildscripts = 0usize;

        for (digest, (path, sz)) in &blobs {
            if !refcounts.contains_key(digest) && remove_read_only_file(path).is_ok() {
                bytes_after = bytes_after.saturating_sub(*sz);
                removed_blobs += 1;
            }
        }

        if bytes_after > cap_bytes {
            let target = cap_bytes / 10 * 8;
            for r in &roots {
                if bytes_after <= target {
                    break;
                }
                if r.pinned {
                    continue;
                }
                if fs::remove_file(&r.path).is_err() {
                    continue;
                }
                match r.kind {
                    GcRootKind::Generation => removed_generations += 1,
                    GcRootKind::Session(sid) => {
                        removed_sessions += 1;
                        live_sessions.remove(&sid);
                    }
                    GcRootKind::BuildScript => removed_buildscripts += 1,
                }
                for b in &r.blobs {
                    if let Some(count) = refcounts.get_mut(b) {
                        *count = count.saturating_sub(1);
                        if *count == 0
                            && let Some((path, sz)) = blobs.get(b)
                            && remove_read_only_file(path).is_ok()
                        {
                            bytes_after = bytes_after.saturating_sub(*sz);
                            removed_blobs += 1;
                        }
                    }
                }
            }
        }

        self.prune_dead_session_fork_records(&live_sessions);
        self.clean_staging_dir();

        let now_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let post_usage = StoreUsage {
            blob_bytes: bytes_after,
            blob_count: blobs.len().saturating_sub(removed_blobs),
            generation_count: live_generations.saturating_sub(removed_generations),
            session_count: live_sessions.len(),
            view_count,
        };
        self.write_stats_hint(post_usage, Some(now_s), true);

        Ok(GcReport {
            bytes_before,
            bytes_after,
            removed_generations,
            removed_sessions,
            removed_buildscripts,
            removed_blobs,
        })
    }

    fn stats_path(&self) -> PathBuf {
        self.root.join("stats.json")
    }

    fn stats_delta_path(&self) -> PathBuf {
        self.root.join("stats.delta")
    }

    fn read_stats_hint(&self) -> Option<(StoreUsage, Option<u64>)> {
        let (usage, last_gc, _) = self.read_stats_hint_raw()?;
        Some((usage, last_gc))
    }

    fn read_stats_hint_raw(&self) -> Option<(StoreUsage, Option<u64>, u64)> {
        let bytes = fs::read(self.stats_path()).ok()?;
        let doc: Value = serde_json::from_slice(&bytes).ok()?;
        let mut usage = StoreUsage {
            blob_bytes: doc["blob_bytes"].as_u64()?,
            blob_count: usize::try_from(doc["blob_count"].as_u64()?).ok()?,
            generation_count: usize::try_from(doc["generation_count"].as_u64()?).ok()?,
            session_count: usize::try_from(doc["session_count"].as_u64()?).ok()?,
            view_count: usize::try_from(doc["view_count"].as_u64()?).ok()?,
        };
        let last_gc = doc["last_gc_unix_s"].as_u64();
        let mut delta_len = 0u64;
        if let Ok(delta_bytes) = fs::read(self.stats_delta_path()) {
            delta_len = delta_bytes.len() as u64;
            if let Ok(text) = std::str::from_utf8(&delta_bytes) {
                for line in text.lines() {
                    let mut parts = line.split_ascii_whitespace();
                    let (Some(bb), Some(bc), Some(gd), Some(sd), Some(vd), None) = (
                        parts.next().and_then(|s| s.parse::<i64>().ok()),
                        parts.next().and_then(|s| s.parse::<i64>().ok()),
                        parts.next().and_then(|s| s.parse::<i64>().ok()),
                        parts.next().and_then(|s| s.parse::<i64>().ok()),
                        parts.next().and_then(|s| s.parse::<i64>().ok()),
                        parts.next(),
                    ) else {
                        continue;
                    };
                    usage.blob_bytes = apply_delta_u64(usage.blob_bytes, bb);
                    usage.blob_count = apply_delta_usize(usage.blob_count, bc);
                    usage.generation_count = apply_delta_usize(usage.generation_count, gd);
                    usage.session_count = apply_delta_usize(usage.session_count, sd);
                    usage.view_count = apply_delta_usize(usage.view_count, vd);
                }
            }
        }
        Some((usage, last_gc, delta_len))
    }

    fn write_stats_hint(&self, usage: StoreUsage, last_gc_unix_s: Option<u64>, exact: bool) {
        let doc = json!({
            "blob_bytes": usage.blob_bytes,
            "blob_count": usage.blob_count,
            "generation_count": usage.generation_count,
            "session_count": usage.session_count,
            "view_count": usage.view_count,
            "last_gc_unix_s": last_gc_unix_s,
            "exact": exact,
        });
        if let Ok(bytes) = serde_json::to_vec(&doc) {
            let _ = write_atomic(&self.stats_path(), &bytes);
            if exact && fs::remove_file(self.stats_delta_path()).is_err() {
                let _ = OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(self.stats_delta_path());
            }
        }
    }

    fn append_stats_delta(
        &self,
        blob_bytes: i64,
        blob_count: i64,
        gen_delta: i64,
        sess_delta: i64,
        view_delta: i64,
    ) {
        let line = format!("{blob_bytes} {blob_count} {gen_delta} {sess_delta} {view_delta}\n");
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.stats_delta_path())
        {
            let _ = f.write_all(line.as_bytes());
        }
    }

    fn clean_staging_dir(&self) {
        let staging_dir = self.root.join("blobs").join(".staging");
        let Ok(rd) = fs::read_dir(&staging_dir) else {
            return;
        };
        for entry in rd.filter_map(Result::ok) {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(".hstn-stage-"))
            {
                let _ = remove_read_only_file(&entry.path());
            }
        }
    }

    pub(crate) fn probe_lock_path(&self, probe: ProbeId) -> PathBuf {
        let hex = probe.0.to_hex();
        self.root.join("probes").join(&hex[..2]).join(format!("{hex}.lock"))
    }

    fn gc_lock_path(&self) -> PathBuf {
        self.root.join("leases").join("gc.lock")
    }

    fn probe_generations_dir(&self, probe: ProbeId) -> PathBuf {
        let hex = probe.0.to_hex();
        self.root.join("generations").join(&hex[..2]).join(hex)
    }

    fn generation_path(&self, probe: ProbeId, input_id: Digest) -> PathBuf {
        self.probe_generations_dir(probe)
            .join(format!("{}.gen", input_id.to_hex()))
    }

    fn session_path(&self, id: SessionId) -> PathBuf {
        let hex = id.0.to_hex();
        self.root
            .join("sessions")
            .join(&hex[..2])
            .join(format!("{hex}.sess"))
    }

    fn scan_blobs(&self) -> io::Result<BTreeMap<Digest, (PathBuf, u64)>> {
        let mut out = BTreeMap::new();
        let dir = self.root.join("blobs");
        let Ok(shards) = fs::read_dir(&dir) else {
            return Ok(out);
        };
        for shard in shards.filter_map(Result::ok) {
            if !shard.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            if shard.file_name().to_str().is_some_and(|n| n.starts_with('.')) {
                continue;
            }
            let Ok(files) = fs::read_dir(shard.path()) else {
                continue;
            };
            for file in files.filter_map(Result::ok) {
                let name = file.file_name();
                let Some(hex) = name.to_str() else {
                    continue;
                };
                if hex.starts_with('.') {
                    continue;
                }
                let Ok(digest) = Digest::from_hex(hex) else {
                    continue;
                };
                let size = file.metadata().map(|m| m.len()).unwrap_or(0);
                out.insert(digest, (file.path(), size));
            }
        }
        Ok(out)
    }

    fn scan_generation_files(&self) -> io::Result<Vec<(SystemTime, PathBuf)>> {
        let mut out = Vec::new();
        let dir = self.root.join("generations");
        let Ok(shards) = fs::read_dir(&dir) else {
            return Ok(out);
        };
        for shard in shards.filter_map(Result::ok) {
            let Ok(probes) = fs::read_dir(shard.path()) else {
                continue;
            };
            for probe in probes.filter_map(Result::ok) {
                let Ok(files) = fs::read_dir(probe.path()) else {
                    continue;
                };
                for file in files.filter_map(Result::ok) {
                    let path = file.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("gen") {
                        continue;
                    }
                    let mtime = file
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    out.push((mtime, path));
                }
            }
        }
        Ok(out)
    }

    fn scan_views(&self) -> Vec<View> {
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir(self.root.join("views")) else {
            return out;
        };
        for entry in rd.filter_map(Result::ok) {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("view") {
                continue;
            }
            if let Ok(bytes) = fs::read(&path)
                && let Ok(view) = decode_view(&bytes)
            {
                out.push(view);
            }
        }
        out
    }

    fn scan_session_entries(&self) -> Vec<(SystemTime, PathBuf, SessionId, Vec<Digest>)> {
        let mut out = Vec::new();
        let dir = self.root.join("sessions");
        let Ok(shards) = fs::read_dir(&dir) else {
            return out;
        };
        for shard in shards.filter_map(Result::ok) {
            if shard.file_name().to_str() == Some("index") {
                continue;
            }
            let Ok(files) = fs::read_dir(shard.path()) else {
                continue;
            };
            for file in files.filter_map(Result::ok) {
                let path = file.path();
                if path.extension().and_then(|e| e.to_str()) != Some("sess") {
                    continue;
                }
                let Ok(bytes) = fs::read(&path) else {
                    continue;
                };
                let Ok(sess) = decode_session(&bytes) else {
                    let _ = fs::remove_file(&path);
                    continue;
                };
                let mtime = file
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                let mut set = BTreeSet::new();
                set.insert(sess.depgraph);
                set.insert(sess.qcache);
                for p in &sess.products {
                    set.insert(*p);
                }
                out.push((mtime, path, sess.id(), set.into_iter().collect()));
            }
        }
        out
    }

    fn prune_dead_session_fork_records(&self, live_sessions: &BTreeSet<SessionId>) {
        let index_dir = self.root.join("sessions").join("index");
        let Ok(shards) = fs::read_dir(&index_dir) else {
            return;
        };
        for shard in shards.filter_map(Result::ok) {
            let Ok(units) = fs::read_dir(shard.path()) else {
                continue;
            };
            for unit_dir in units.filter_map(Result::ok) {
                let Ok(files) = fs::read_dir(unit_dir.path()) else {
                    continue;
                };
                for file in files.filter_map(Result::ok) {
                    let path = file.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("json") {
                        continue;
                    }
                    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    let keep = Digest::from_hex(stem)
                        .ok()
                        .map(SessionId)
                        .is_some_and(|sid| live_sessions.contains(&sid));
                    if !keep {
                        let _ = fs::remove_file(&path);
                    }
                }
            }
        }
    }

    fn scan_buildscript_entries(&self) -> Vec<(SystemTime, PathBuf, Vec<Digest>)> {
        let mut out = Vec::new();
        let dir = self.root.join("buildscripts");
        let Ok(shards) = fs::read_dir(&dir) else {
            return out;
        };
        for shard in shards.filter_map(Result::ok) {
            let Ok(keys) = fs::read_dir(shard.path()) else {
                continue;
            };
            for key_dir in keys.filter_map(Result::ok) {
                let Ok(entries) = fs::read_dir(key_dir.path()) else {
                    continue;
                };
                for entry in entries.filter_map(Result::ok) {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("json") {
                        continue;
                    }
                    let Ok(bytes) = fs::read(&path) else {
                        continue;
                    };
                    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
                        let _ = fs::remove_file(&path);
                        continue;
                    };
                    let mtime = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    let mut set = BTreeSet::new();
                    if let Some(res_hex) = doc["result"].as_str()
                        && let Ok(res_digest) = Digest::from_hex(res_hex)
                    {
                        set.insert(res_digest);
                        if let Ok(res_bytes) = fs::read(self.blob_path(&res_digest))
                            && let Ok(res_doc) = serde_json::from_slice::<Value>(&res_bytes)
                            && let Some(items) = res_doc["out"].as_array()
                        {
                            for item in items {
                                if let Some(bhex) = item["blob"].as_str()
                                    && let Ok(bd) = Digest::from_hex(bhex)
                                {
                                    set.insert(bd);
                                }
                            }
                        }
                    }
                    out.push((mtime, path, set.into_iter().collect()));
                }
            }
        }
        out
    }
}

fn generation_is_hard_pinned(generation: &Generation, hard_pinned: &BTreeSet<Digest>) -> bool {
    if hard_pinned.is_empty() {
        return false;
    }
    hard_pinned.contains(&generation.interface.rmeta)
        || generation
            .body
            .members
            .iter()
            .any(|m| hard_pinned.contains(&m.digest))
        || generation.body.debug.iter().any(|d| hard_pinned.contains(d))
        || generation.debug_roots.iter().any(|d| hard_pinned.contains(d))
}

fn apply_delta_u64(base: u64, delta: i64) -> u64 {
    if delta >= 0 {
        base.saturating_add(delta as u64)
    } else {
        base.saturating_sub(delta.unsigned_abs())
    }
}

fn apply_delta_usize(base: usize, delta: i64) -> usize {
    if delta >= 0 {
        base.saturating_add(usize::try_from(delta as u64).unwrap_or(usize::MAX))
    } else {
        base.saturating_sub(usize::try_from(delta.unsigned_abs()).unwrap_or(usize::MAX))
    }
}

pub(crate) fn copy_and_scan_streaming<T: Copy + Eq>(
    src: &Path,
    dst: &Path,
    needles: &[(T, Vec<u8>)],
) -> io::Result<(Digest, Vec<T>, u64)> {
    let finders: Vec<(T, memmem::Finder<'_>)> = needles
        .iter()
        .filter(|(_, b)| !b.is_empty())
        .map(|(tag, b)| (*tag, memmem::Finder::new(b)))
        .collect();
    let max_needle = needles
        .iter()
        .map(|(_, b)| b.len())
        .max()
        .unwrap_or(0);
    let overlap = max_needle.saturating_sub(1);

    let mut reader = File::open(src)?;
    let mut writer = OpenOptions::new().write(true).create_new(true).open(dst)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; overlap + IO_BUF_BYTES];
    let mut carry = 0usize;
    let mut matched: Vec<T> = Vec::new();
    let mut written: u64 = 0;
    loop {
        let n = reader.read(&mut buf[carry..])?;
        if n == 0 {
            break;
        }
        let chunk = &buf[carry..carry + n];
        writer.write_all(chunk)?;
        written = written.saturating_add(n as u64);
        hasher.update(chunk);
        if !finders.is_empty() {
            let window = &buf[..carry + n];
            for (tag, finder) in &finders {
                if !matched.contains(tag) && finder.find(window).is_some() {
                    matched.push(*tag);
                }
            }
        }
        if overlap > 0 {
            let total = carry + n;
            let keep = total.min(overlap);
            buf.copy_within(total - keep..total, 0);
            carry = keep;
        }
    }
    Ok((Digest::from_bytes(*hasher.finalize().as_bytes()), matched, written))
}

pub fn scan_file_streaming<T: Copy + Eq>(
    path: &Path,
    needles: &[(T, Vec<u8>)],
) -> io::Result<(Digest, Vec<T>)> {
    let finders: Vec<(T, memmem::Finder<'_>)> = needles
        .iter()
        .filter(|(_, b)| !b.is_empty())
        .map(|(tag, b)| (*tag, memmem::Finder::new(b)))
        .collect();
    let max_needle = needles
        .iter()
        .map(|(_, b)| b.len())
        .max()
        .unwrap_or(0);
    let overlap = max_needle.saturating_sub(1);

    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; overlap + IO_BUF_BYTES];
    let mut carry = 0usize;
    let mut matched: Vec<T> = Vec::new();
    loop {
        let n = file.read(&mut buf[carry..])?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[carry..carry + n]);
        if !finders.is_empty() {
            let window = &buf[..carry + n];
            for (tag, finder) in &finders {
                if !matched.contains(tag) && finder.find(window).is_some() {
                    matched.push(*tag);
                }
            }
        }
        if overlap > 0 {
            let total = carry + n;
            let keep = total.min(overlap);
            buf.copy_within(total - keep..total, 0);
            carry = keep;
        }
    }
    Ok((Digest::from_bytes(*hasher.finalize().as_bytes()), matched))
}

pub fn hash_file_streaming(path: &Path) -> io::Result<Digest> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; IO_BUF_BYTES];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(Digest::from_bytes(*hasher.finalize().as_bytes()))
}

fn count_files_with_ext(root: &Path, ext: &str) -> usize {
    let Ok(rd) = fs::read_dir(root) else {
        return 0;
    };
    let mut count = 0usize;
    for entry in rd.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            count += count_files_with_ext(&path, ext);
        } else if path.extension().and_then(|e| e.to_str()) == Some(ext) {
            count += 1;
        }
    }
    count
}

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use hstn_core::{
    Digest, RPath, Root, Session, SessionForkCandidate, SessionId, UnitId, select_fork_base,
};
use hstn_sys::{FileLock, install_new_inode_atomic, write_atomic};
use serde_json::{Value, json};

use crate::digest_cache::DigestCache;
use crate::oracle::RootBindings;
use crate::store::{CasStore, hash_file_streaming};

const DEFAULT_MAX_UNIT_SESSIONS: usize = 3;

fn configured_max_unit_sessions() -> usize {
    std::env::var("HSTN_MAX_UNIT_SESSIONS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_UNIT_SESSIONS)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionForkRecord {
    pub id: SessionId,
    pub unit: UnitId,
    pub crate_dir_name: String,
    pub session_stem: String,
    pub files: BTreeMap<RPath, Digest>,
    pub session_files: BTreeMap<String, Digest>,
}

pub fn crate_dir_has_active_lock(crate_dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(crate_dir) else {
        return false;
    };
    rd.filter_map(Result::ok).any(|e| {
        let p = e.path();
        p.extension().and_then(|ext| ext.to_str()) == Some("lock")
            && FileLock::is_held_by_other(&p)
    })
}

pub fn has_active_unit_lock(store: &CasStore, inc_dir: &Path, unit: UnitId) -> bool {
    load_fork_records(store, unit)
        .iter()
        .any(|rec| crate_dir_has_active_lock(&inc_dir.join(&rec.crate_dir_name)))
}

pub fn snapshot_crate_dir_stamps(
    inc_dir: &Path,
    crate_name: &str,
) -> BTreeMap<String, (SystemTime, String)> {
    let prefix = format!("{crate_name}-");
    let mut out = BTreeMap::new();
    let Ok(rd) = fs::read_dir(inc_dir) else {
        return out;
    };
    for entry in rd.filter_map(Result::ok) {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(String::from) else {
            continue;
        };
        if !name.starts_with(&prefix) {
            continue;
        }
        if let Some((mtime, stem, _)) = newest_session_in_crate_dir(&entry.path()) {
            out.insert(name, (mtime, stem));
        }
    }
    out
}

pub fn find_updated_crate_dir(
    inc_dir: &Path,
    crate_name: &str,
    before: &BTreeMap<String, (SystemTime, String)>,
) -> Option<String> {
    let prefix = format!("{crate_name}-");
    let rd = fs::read_dir(inc_dir).ok()?;
    let mut best: Option<(SystemTime, String, String)> = None;
    for entry in rd.filter_map(Result::ok) {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(String::from) else {
            continue;
        };
        if !name.starts_with(&prefix) {
            continue;
        }
        let path = entry.path();
        if crate_dir_has_active_lock(&path) {
            continue;
        }
        let Some((mtime, stem, _)) = newest_session_in_crate_dir(&path) else {
            continue;
        };
        let changed = match before.get(&name) {
            None => true,
            Some((prev_mtime, prev_stem)) => mtime > *prev_mtime || stem != *prev_stem,
        };
        if !changed {
            continue;
        }
        let replace = match &best {
            None => true,
            Some((best_time, best_stem, _)) => {
                mtime > *best_time || (mtime == *best_time && stem > *best_stem)
            }
        };
        if replace {
            best = Some((mtime, stem, name));
        }
    }
    best.map(|(_, _, name)| name)
}

pub fn snapshot_incremental_session(
    store: &CasStore,
    inc_dir: &Path,
    crate_name: &str,
    unit: UnitId,
    files: BTreeMap<RPath, Digest>,
) -> io::Result<Option<SessionId>> {
    snapshot_incremental_session_for_dir(store, inc_dir, crate_name, None, unit, files)
}

pub fn snapshot_incremental_session_for_dir(
    store: &CasStore,
    inc_dir: &Path,
    crate_name: &str,
    target_crate_dir: Option<&str>,
    unit: UnitId,
    files: BTreeMap<RPath, Digest>,
) -> io::Result<Option<SessionId>> {
    let _gc_lease = store.shared_gc_lease()?;
    let Some((crate_dir_name, session_stem, session_dir)) =
        find_newest_committed_session_in(inc_dir, crate_name, target_crate_dir)
    else {
        return Ok(None);
    };

    let mut session_files: BTreeMap<String, Digest> = BTreeMap::new();
    for entry in fs::read_dir(&session_dir)?.filter_map(Result::ok) {
        let path = entry.path();
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(String::from) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let digest = store.put_file(&path)?;
        session_files.insert(name, digest);
    }

    let Some(&depgraph) = session_files.get("dep-graph.bin") else {
        return Ok(None);
    };
    let qcache = session_files
        .get("query-cache.bin")
        .copied()
        .unwrap_or(depgraph);
    let products: Vec<Digest> = session_files
        .iter()
        .filter(|(k, _)| k.as_str() != "dep-graph.bin" && k.as_str() != "query-cache.bin")
        .map(|(_, d)| *d)
        .collect();

    let session = Session {
        base: None,
        depgraph,
        qcache,
        products,
    };
    let id = store.publish_session(&session)?;

    let record = SessionForkRecord {
        id,
        unit,
        crate_dir_name,
        session_stem,
        files,
        session_files,
    };
    write_fork_record(store, &record)?;
    let _ = prune_unit_fork_records(store, unit, configured_max_unit_sessions());
    Ok(Some(id))
}

pub fn hydrate_best_fork_session(
    store: &CasStore,
    inc_dir: &Path,
    unit: UnitId,
    bindings: &RootBindings,
) -> io::Result<Option<SessionId>> {
    hydrate_best_fork_session_cached(store, inc_dir, unit, bindings, None)
}

pub fn hydrate_best_fork_session_cached(
    store: &CasStore,
    inc_dir: &Path,
    unit: UnitId,
    bindings: &RootBindings,
    digest_cache: Option<&DigestCache>,
) -> io::Result<Option<SessionId>> {
    let _gc_lease = store.shared_gc_lease()?;
    let records = load_fork_records(store, unit);
    if records.is_empty() {
        return Ok(None);
    }

    for rec in &records {
        let dir = inc_dir.join(&rec.crate_dir_name);
        if crate_dir_has_active_lock(&dir) || crate_dir_has_committed_session(&dir) {
            return Ok(None);
        }
    }

    let verify_blob = |d: &Digest| match digest_cache {
        Some(cache) => cache
            .hash_file(&store.blob_path(d))
            .is_ok_and(|actual| actual == *d),
        None => store.verify_blob(d),
    };
    let verified: Vec<SessionForkRecord> = records
        .into_iter()
        .filter(|rec| {
            !rec.session_files.is_empty() && rec.session_files.values().all(&verify_blob)
        })
        .collect();
    if verified.is_empty() {
        return Ok(None);
    }

    let mut probed_paths: BTreeSet<RPath> = BTreeSet::new();
    for rec in &verified {
        for path in rec.files.keys() {
            probed_paths.insert(path.clone());
        }
    }
    let mut current_files: BTreeMap<RPath, Digest> = BTreeMap::new();
    for rp in probed_paths {
        if let Ok(abs) = bindings.resolve(&rp) {
            let hashed = match digest_cache {
                Some(cache) => cache.hash_file(&abs),
                None => hash_file_streaming(&abs),
            };
            if let Ok(digest) = hashed {
                current_files.insert(rp, digest);
            }
        }
    }

    let candidates: Vec<SessionForkCandidate> = verified
        .iter()
        .map(|rec| SessionForkCandidate {
            id: rec.id,
            unit: rec.unit,
            files: rec.files.clone(),
        })
        .collect();
    let Some(chosen_id) = select_fork_base(unit, &current_files, &candidates) else {
        return Ok(None);
    };
    let Some(chosen) = verified.into_iter().find(|r| r.id == chosen_id) else {
        return Ok(None);
    };

    let crate_dir = inc_dir.join(&chosen.crate_dir_name);
    if crate_dir_has_active_lock(&crate_dir) {
        return Ok(None);
    }
    let session_dir = crate_dir.join(format!("{}-final", chosen.session_stem));
    fs::create_dir_all(&session_dir)?;

    for (name, digest) in &chosen.session_files {
        let src = store.blob_path(digest);
        let dst = session_dir.join(name);
        install_new_inode_atomic(&src, &dst, false)?;
    }

    let lock_path = crate_dir.join(format!("{}.lock", chosen.session_stem));
    write_atomic(&lock_path, b"")?;
    Ok(Some(chosen.id))
}

pub fn hydrate_fork_session_with_files(
    store: &CasStore,
    inc_dir: &Path,
    unit: UnitId,
    current_files: &BTreeMap<RPath, Digest>,
) -> io::Result<Option<SessionId>> {
    let records = load_fork_records(store, unit);
    if records.is_empty() {
        return Ok(None);
    }
    for rec in &records {
        let dir = inc_dir.join(&rec.crate_dir_name);
        if crate_dir_has_active_lock(&dir) || crate_dir_has_committed_session(&dir) {
            return Ok(None);
        }
    }
    let verified: Vec<SessionForkRecord> = records
        .into_iter()
        .filter(|rec| {
            !rec.session_files.is_empty()
                && rec.session_files.values().all(|d| store.verify_blob(d))
        })
        .collect();
    let candidates: Vec<SessionForkCandidate> = verified
        .iter()
        .map(|rec| SessionForkCandidate {
            id: rec.id,
            unit: rec.unit,
            files: rec.files.clone(),
        })
        .collect();
    let Some(chosen_id) = select_fork_base(unit, current_files, &candidates) else {
        return Ok(None);
    };
    let Some(chosen) = verified.into_iter().find(|r| r.id == chosen_id) else {
        return Ok(None);
    };

    let crate_dir = inc_dir.join(&chosen.crate_dir_name);
    if crate_dir_has_active_lock(&crate_dir) {
        return Ok(None);
    }
    let session_dir = crate_dir.join(format!("{}-final", chosen.session_stem));
    fs::create_dir_all(&session_dir)?;
    for (name, digest) in &chosen.session_files {
        install_new_inode_atomic(&store.blob_path(digest), &session_dir.join(name), false)?;
    }
    write_atomic(&crate_dir.join(format!("{}.lock", chosen.session_stem)), b"")?;
    Ok(Some(chosen.id))
}

pub fn prune_incremental_crate_dir(inc_dir: &Path, crate_dir_name: &str, keep: usize) -> usize {
    prune_crate_dir(&inc_dir.join(crate_dir_name), keep)
}

pub fn prune_incremental_sessions(inc_dir: &Path, crate_name: &str, keep: usize) -> usize {
    let prefix = format!("{crate_name}-");
    let Ok(rd) = fs::read_dir(inc_dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in rd.filter_map(Result::ok) {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(&prefix) {
            continue;
        }
        removed += prune_crate_dir(&entry.path(), keep);
    }
    removed
}

fn prune_crate_dir(crate_dir: &Path, keep: usize) -> usize {
    if crate_dir_has_active_lock(crate_dir) {
        return 0;
    }
    let Ok(rd) = fs::read_dir(crate_dir) else {
        return 0;
    };
    let mut committed: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    for entry in rd.filter_map(Result::ok) {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let fname = entry.file_name();
        let Some(s) = fname.to_str() else {
            continue;
        };
        let Some(stem) = s.strip_suffix("-final") else {
            continue;
        };
        if !stem.starts_with("s-") {
            continue;
        }
        let lock_path = crate_dir.join(format!("{stem}.lock"));
        if FileLock::is_held_by_other(&lock_path) {
            continue;
        }
        let mtime = entry
            .path()
            .join("dep-graph.bin")
            .metadata()
            .or_else(|_| entry.metadata())
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        committed.push((mtime, stem.to_string(), entry.path()));
    }
    committed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let mut removed = 0usize;
    for (_, stem, path) in committed.into_iter().skip(keep) {
        let lock_path = crate_dir.join(format!("{stem}.lock"));
        if FileLock::is_held_by_other(&lock_path) {
            continue;
        }
        if fs::remove_dir_all(&path).is_ok() {
            let _ = fs::remove_file(&lock_path);
            removed += 1;
        }
    }
    removed
}

fn crate_dir_has_committed_session(crate_dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(crate_dir) else {
        return false;
    };
    rd.filter_map(Result::ok).any(|e| {
        e.file_type().is_ok_and(|t| t.is_dir())
            && e.file_name()
                .to_str()
                .is_some_and(|s| s.starts_with("s-") && s.ends_with("-final"))
            && e.path().join("dep-graph.bin").is_file()
    })
}

fn newest_session_in_crate_dir(crate_dir: &Path) -> Option<(SystemTime, String, PathBuf)> {
    let sessions = fs::read_dir(crate_dir).ok()?;
    let mut best: Option<(SystemTime, String, PathBuf)> = None;
    for sess_entry in sessions.filter_map(Result::ok) {
        if !sess_entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Some(sess_name) = sess_entry.file_name().to_str().map(String::from) else {
            continue;
        };
        let Some(stem) = sess_name.strip_suffix("-final") else {
            continue;
        };
        if !stem.starts_with("s-") {
            continue;
        }
        let dg = sess_entry.path().join("dep-graph.bin");
        if !dg.is_file() {
            continue;
        }
        let mtime = dg
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let replace = match &best {
            None => true,
            Some((best_time, best_stem, _)) => {
                mtime > *best_time || (mtime == *best_time && stem > best_stem.as_str())
            }
        };
        if replace {
            best = Some((mtime, stem.to_string(), sess_entry.path()));
        }
    }
    best
}

fn find_newest_committed_session_in(
    inc_dir: &Path,
    crate_name: &str,
    target_crate_dir: Option<&str>,
) -> Option<(String, String, PathBuf)> {
    if let Some(exact) = target_crate_dir {
        let dir = inc_dir.join(exact);
        if !dir.is_dir() || crate_dir_has_active_lock(&dir) {
            return None;
        }
        let (_, stem, path) = newest_session_in_crate_dir(&dir)?;
        return Some((exact.to_string(), stem, path));
    }
    let prefix = format!("{crate_name}-");
    let rd = fs::read_dir(inc_dir).ok()?;
    let mut best: Option<(SystemTime, String, String, PathBuf)> = None;
    for crate_entry in rd.filter_map(Result::ok) {
        if !crate_entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let crate_dir_name = crate_entry.file_name().to_str()?.to_string();
        if !crate_dir_name.starts_with(&prefix) {
            continue;
        }
        let crate_path = crate_entry.path();
        if crate_dir_has_active_lock(&crate_path) {
            continue;
        }
        let Some((mtime, stem, sess_path)) = newest_session_in_crate_dir(&crate_path) else {
            continue;
        };
        let replace = match &best {
            None => true,
            Some((best_time, _, best_stem, _)) => {
                mtime > *best_time || (mtime == *best_time && stem > *best_stem)
            }
        };
        if replace {
            best = Some((mtime, crate_dir_name, stem, sess_path));
        }
    }
    best.map(|(_, dir, stem, path)| (dir, stem, path))
}

pub fn prune_unit_fork_records(store: &CasStore, unit: UnitId, keep: usize) -> usize {
    let dir = fork_index_dir(store, unit);
    let Ok(rd) = fs::read_dir(&dir) else {
        return 0;
    };
    let mut entries: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    for entry in rd.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(String::from) else {
            continue;
        };
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        entries.push((mtime, stem, path));
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut removed = 0usize;
    for (_, stem, path) in entries.into_iter().skip(keep) {
        if fs::remove_file(&path).is_ok() {
            removed += 1;
            if let Ok(digest) = Digest::from_hex(&stem) {
                store.remove_session_file(SessionId(digest));
            }
        }
    }
    removed
}

fn fork_index_dir(store: &CasStore, unit: UnitId) -> PathBuf {
    let hex = unit.0.to_hex();
    store
        .root()
        .join("sessions")
        .join("index")
        .join(&hex[..2])
        .join(hex)
}

fn write_fork_record(store: &CasStore, record: &SessionForkRecord) -> io::Result<()> {
    let files_json: Vec<Value> = record
        .files
        .iter()
        .map(|(rp, digest)| {
            json!([
                rp.root().as_u8(),
                encode_hex(rp.rel_bytes()),
                digest.to_hex()
            ])
        })
        .collect();
    let session_files_json: Vec<Value> = record
        .session_files
        .iter()
        .map(|(name, digest)| json!([name, digest.to_hex()]))
        .collect();
    let doc = json!({
        "session_id": record.id.0.to_hex(),
        "unit_id": record.unit.0.to_hex(),
        "crate_dir_name": record.crate_dir_name,
        "session_stem": record.session_stem,
        "files": files_json,
        "session_files": session_files_json,
    });
    let bytes = serde_json::to_vec(&doc)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let path = fork_index_dir(store, record.unit).join(format!("{}.json", record.id.0.to_hex()));
    write_atomic(&path, &bytes)
}

fn load_fork_records(store: &CasStore, unit: UnitId) -> Vec<SessionForkRecord> {
    let dir = fork_index_dir(store, unit);
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        if let Some(rec) = parse_fork_record(&bytes)
            && rec.unit == unit
        {
            out.push(rec);
        }
    }
    out
}

fn parse_fork_record(bytes: &[u8]) -> Option<SessionForkRecord> {
    let doc: Value = serde_json::from_slice(bytes).ok()?;
    let id = SessionId(Digest::from_hex(doc["session_id"].as_str()?).ok()?);
    let unit = UnitId(Digest::from_hex(doc["unit_id"].as_str()?).ok()?);
    let crate_dir_name = doc["crate_dir_name"].as_str()?.to_string();
    let session_stem = doc["session_stem"].as_str()?.to_string();

    let mut files = BTreeMap::new();
    for item in doc["files"].as_array()? {
        let root = Root::from_u8(item[0].as_u64()? as u8)?;
        let rel = decode_hex(item[1].as_str()?)?;
        let rp = RPath::new(root, rel).ok()?;
        let digest = Digest::from_hex(item[2].as_str()?).ok()?;
        files.insert(rp, digest);
    }

    let mut session_files = BTreeMap::new();
    for item in doc["session_files"].as_array()? {
        let name = item[0].as_str()?.to_string();
        let digest = Digest::from_hex(item[1].as_str()?).ok()?;
        session_files.insert(name, digest);
    }

    Some(SessionForkRecord {
        id,
        unit,
        crate_dir_name,
        session_stem,
        files,
        session_files,
    })
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        let hi = hex_nibble(bytes[i])?;
        let lo = hex_nibble(bytes[i + 1])?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

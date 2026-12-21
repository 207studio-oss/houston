use std::fs;
use std::io::{self, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use hstn_core::{
    AdmissionDecision, AdmissionRequest, Budget, CanonicalHasher, Digest, Lease, Phase, RssKey,
    RssPredictor, UnitId, WaitReason, Warmth, evaluate_admission,
};
use hstn_sys::{FileLock, memory_snapshot, write_atomic};

const DEFAULT_HEADROOM_BYTES: u64 = 2 << 30;
const DEFAULT_SWAP_CEILING_BYTES: u64 = 4 << 30;
const LEASE_MAGIC: &[u8; 4] = b"HLSE";
const LEASE_VERSION: u8 = 1;
const RSS_MAGIC: &[u8; 4] = b"HRSS";
const RSS_VERSION: u32 = 1;
const RSS_RECORD_LEN: usize = 16;

pub struct LeaseGuard {
    lock: Option<FileLock>,
    path: PathBuf,
    lease: Lease,
}

impl LeaseGuard {
    pub fn lease(&self) -> &Lease {
        &self.lease
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        drop(self.lock.take());
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Clone, Debug)]
pub struct LeaseTable {
    dir: PathBuf,
    active_dir: PathBuf,
}

impl LeaseTable {
    pub fn open(root: &Path) -> io::Result<Self> {
        let dir = root.join("leases");
        let active_dir = dir.join("active");
        if !active_dir.is_dir() {
            fs::create_dir_all(&active_dir)?;
        }
        Ok(Self { dir, active_dir })
    }

    pub fn active_leases(&self) -> io::Result<Vec<Lease>> {
        let _coord = FileLock::acquire_exclusive(&self.coord_lock_path())?;
        self.active_leases_locked()
    }

    fn active_leases_locked(&self) -> io::Result<Vec<Lease>> {
        let mut active = Vec::new();
        let Ok(rd) = fs::read_dir(&self.active_dir) else {
            return Ok(active);
        };
        for entry in rd.filter_map(Result::ok) {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("active-") || !name.ends_with(".lease") {
                continue;
            }
            if !FileLock::is_held_by_other(&path) {
                let _ = fs::remove_file(&path);
                continue;
            }
            if let Ok(bytes) = fs::read(&path)
                && let Some(lease) = decode_lease_bin(&bytes)
            {
                active.push(lease);
            }
        }
        Ok(active)
    }

    pub fn active_thread_count(&self) -> usize {
        self.active_leases()
            .map(|leases| leases.iter().map(|l| l.threads.max(1)).sum())
            .unwrap_or(0)
    }

    pub fn try_admit(
        &self,
        req: &AdmissionRequest,
        budget: &Budget,
    ) -> io::Result<Result<(LeaseGuard, AdmissionDecision), AdmissionDecision>> {
        let _coord = FileLock::acquire_exclusive(&self.coord_lock_path())?;
        let active = self.active_leases_locked()?;
        let decision = evaluate_admission(budget, &active, req);
        match decision {
            AdmissionDecision::Admit | AdmissionDecision::AdmitOversizedSolo => {
                let lease = Lease {
                    unit: req.unit,
                    package_family: req.package_family.clone(),
                    phase: req.phase,
                    bytes: req.predicted_bytes,
                    threads: req.threads.max(1),
                };
                let guard = self.create_lease_file(lease)?;
                Ok(Ok((guard, decision)))
            }
            AdmissionDecision::Wait(_) => Ok(Err(decision)),
        }
    }

    pub fn admit_blocking(
        &self,
        req: &AdmissionRequest,
        budget_fn: impl Fn() -> io::Result<Budget>,
        poll_interval: Duration,
    ) -> io::Result<(LeaseGuard, AdmissionDecision, Duration)> {
        self.admit_blocking_with_timeout(req, budget_fn, poll_interval, None)
    }

    pub fn admit_blocking_with_timeout(
        &self,
        req: &AdmissionRequest,
        budget_fn: impl Fn() -> io::Result<Budget>,
        poll_interval: Duration,
        timeout: Option<Duration>,
    ) -> io::Result<(LeaseGuard, AdmissionDecision, Duration)> {
        let (guard, decision, _, elapsed) =
            self.admit_adaptive(req, budget_fn, poll_interval, timeout)?;
        Ok((guard, decision, elapsed))
    }

    pub fn admit_adaptive(
        &self,
        req: &AdmissionRequest,
        budget_fn: impl Fn() -> io::Result<Budget>,
        poll_interval: Duration,
        timeout: Option<Duration>,
    ) -> io::Result<(LeaseGuard, AdmissionDecision, usize, Duration)> {
        let started = Instant::now();
        let mut backoff_ms = 2u64;
        let max_ms = poll_interval.as_millis().max(2) as u64;
        let mut effective = req.clone();
        effective.threads = effective.threads.max(1);
        loop {
            let budget = budget_fn()?;
            let cap_threads = budget.admission_cpu_slots().max(1);
            if effective.threads > cap_threads {
                effective.threads = cap_threads;
            }
            match self.try_admit(&effective, &budget)? {
                Ok((guard, decision)) => {
                    return Ok((guard, decision, effective.threads, started.elapsed()));
                }
                Err(decision) => {
                    if decision == AdmissionDecision::Wait(WaitReason::CpuSlotsFull)
                        && effective.threads > 1
                    {
                        effective.threads = (effective.threads / 2).max(1);
                        continue;
                    }
                    if timeout.is_some_and(|limit| started.elapsed() >= limit) {
                        effective.threads = 1;
                        let _coord = FileLock::acquire_exclusive(&self.coord_lock_path())?;
                        let lease = Lease {
                            unit: effective.unit,
                            package_family: effective.package_family.clone(),
                            phase: effective.phase,
                            bytes: effective.predicted_bytes,
                            threads: 1,
                        };
                        let guard = self.create_lease_file(lease)?;
                        return Ok((
                            guard,
                            AdmissionDecision::AdmitOversizedSolo,
                            1,
                            started.elapsed(),
                        ));
                    }
                    let wait = match decision {
                        AdmissionDecision::Wait(WaitReason::CpuSlotsFull) => {
                            let d = Duration::from_millis(backoff_ms.min(max_ms));
                            backoff_ms = (backoff_ms * 2).min(max_ms);
                            d
                        }
                        _ => poll_interval,
                    };
                    thread::sleep(wait);
                }
            }
        }
    }

    fn coord_lock_path(&self) -> PathBuf {
        self.dir.join("coord.lock")
    }

    fn create_lease_file(&self, lease: Lease) -> io::Result<LeaseGuard> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = self
            .active_dir
            .join(format!("active-{}-{id}.lease", std::process::id()));
        let payload = encode_lease_bin(&lease);
        let lock = FileLock::acquire_exclusive(&path)?;
        let mut f = lock.file();
        f.set_len(0)?;
        f.rewind()?;
        f.write_all(&payload)?;
        Ok(LeaseGuard {
            lock: Some(lock),
            path,
            lease,
        })
    }
}

pub fn live_host_budget() -> io::Result<Budget> {
    let snap = memory_snapshot()?;
    let cpu_slots = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    Ok(Budget {
        total_bytes: snap.total_bytes,
        limit_bytes: snap.limit_bytes,
        available_bytes: snap.available_bytes,
        headroom_bytes: DEFAULT_HEADROOM_BYTES.min(snap.total_bytes / 4),
        swap_used_bytes: snap.swap_used_bytes,
        swap_ceiling_bytes: (snap.total_bytes.saturating_mul(3) / 4).max(DEFAULT_SWAP_CEILING_BYTES),
        pressure: snap.pressure,
        cpu_slots,
    })
}

pub struct RssStore {
    dir: PathBuf,
}

impl RssStore {
    pub fn open(root: &Path) -> io::Result<Self> {
        let dir = root.join("rss").join("v1");
        if !dir.is_dir() {
            fs::create_dir_all(&dir)?;
        }
        Ok(Self { dir })
    }

    pub fn predict(&self, key: RssKey, default_bytes: u64) -> u64 {
        let path = self.record_path(key);
        fs::read(&path)
            .ok()
            .and_then(|b| decode_rss_record_with_key(&b))
            .filter(|&(decoded_key, v)| decoded_key == key && v > 0)
            .map(|(_, v)| v)
            .unwrap_or(default_bytes)
    }

    pub fn load(&self) -> RssPredictor {
        let mut pred = RssPredictor::default();
        let Ok(buckets) = fs::read_dir(&self.dir) else {
            return pred;
        };
        for bucket in buckets.filter_map(Result::ok) {
            let Ok(entries) = fs::read_dir(bucket.path()) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) != Some("rss") {
                    continue;
                }
                if let Ok(bytes) = fs::read(&p)
                    && let Some((key, val)) = decode_rss_record_with_key(&bytes)
                {
                    pred.record(key, val);
                }
            }
        }
        pred
    }

    pub fn record(&self, key: RssKey, observed_bytes: u64) -> io::Result<u64> {
        if observed_bytes == 0 {
            return Ok(self.predict(key, 0));
        }
        let path = self.record_path(key);
        let lock_path = self.shard_lock_path(key);
        let _lock = FileLock::acquire_exclusive(&lock_path)?;
        let prev_val = fs::read(&path)
            .ok()
            .and_then(|b| decode_rss_record_with_key(&b))
            .filter(|&(decoded_key, v)| decoded_key == key && v > 0)
            .map(|(_, v)| v);
        let mut pred = RssPredictor::default();
        if let Some(prev) = prev_val {
            pred.record(key, prev);
        }
        pred.record(key, observed_bytes);
        let updated = pred.predict(key, observed_bytes);
        if let Some(prev) = prev_val
            && updated.abs_diff(prev) <= prev / 10
        {
            return Ok(prev);
        }
        write_atomic(&path, &encode_rss_record(key, updated))?;
        Ok(updated)
    }

    pub fn entry_count(&self) -> usize {
        let mut count = 0usize;
        let Ok(buckets) = fs::read_dir(&self.dir) else {
            return 0;
        };
        for bucket in buckets.filter_map(Result::ok) {
            let Ok(entries) = fs::read_dir(bucket.path()) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                if entry.path().extension().and_then(|e| e.to_str()) == Some("rss") {
                    count += 1;
                }
            }
        }
        count
    }

    fn key_hex(&self, key: RssKey) -> String {
        let mut h = CanonicalHasher::new("hstn.rss.v1");
        h.digest(&key.unit.0);
        h.u8(key.phase as u8);
        match key.warmth {
            Warmth::Cold => {
                h.u8(0);
            }
            Warmth::Warm { dirty_cgu_bucket } => {
                h.u8(1).u8(dirty_cgu_bucket);
            }
        }
        h.finalize().to_hex()
    }

    fn record_path(&self, key: RssKey) -> PathBuf {
        let hex = self.key_hex(key);
        self.dir.join(&hex[..2]).join(format!("{hex}.rss"))
    }

    fn shard_lock_path(&self, key: RssKey) -> PathBuf {
        let hex = self.key_hex(key);
        self.dir.join(&hex[..2]).join("shard.lock")
    }
}

fn encode_lease_bin(lease: &Lease) -> Vec<u8> {
    let fam = lease.package_family.as_bytes();
    let mut out = Vec::with_capacity(4 + 1 + 32 + 1 + 8 + 4 + 4 + fam.len());
    out.extend_from_slice(LEASE_MAGIC);
    out.push(LEASE_VERSION);
    out.extend_from_slice(lease.unit.0.as_bytes());
    out.push(lease.phase as u8);
    out.extend_from_slice(&lease.bytes.to_le_bytes());
    out.extend_from_slice(&(lease.threads.max(1) as u32).to_le_bytes());
    out.extend_from_slice(&(fam.len() as u32).to_le_bytes());
    out.extend_from_slice(fam);
    out
}

fn decode_lease_bin(bytes: &[u8]) -> Option<Lease> {
    if bytes.len() < 54 || &bytes[0..4] != LEASE_MAGIC || bytes[4] != LEASE_VERSION {
        return None;
    }
    let unit_bytes: [u8; 32] = bytes[5..37].try_into().ok()?;
    let phase = match bytes[37] {
        0 => Phase::Front,
        1 => Phase::Back,
        2 => Phase::Link,
        _ => return None,
    };
    let mem_bytes = u64::from_le_bytes(bytes[38..46].try_into().ok()?);
    let threads = u32::from_le_bytes(bytes[46..50].try_into().ok()?).max(1) as usize;
    let fam_len = u32::from_le_bytes(bytes[50..54].try_into().ok()?) as usize;
    if bytes.len() != 54 + fam_len {
        return None;
    }
    let package_family = std::str::from_utf8(&bytes[54..]).ok()?.to_string();
    Some(Lease {
        unit: UnitId(Digest::from_bytes(unit_bytes)),
        package_family,
        phase,
        bytes: mem_bytes,
        threads,
    })
}

fn encode_rss_record(key: RssKey, bytes: u64) -> [u8; RSS_RECORD_LEN + 35] {
    let mut buf = [0u8; RSS_RECORD_LEN + 35];
    buf[0..4].copy_from_slice(RSS_MAGIC);
    buf[4..8].copy_from_slice(&RSS_VERSION.to_le_bytes());
    buf[8..16].copy_from_slice(&bytes.to_le_bytes());
    buf[16..48].copy_from_slice(key.unit.0.as_bytes());
    buf[48] = key.phase as u8;
    match key.warmth {
        Warmth::Cold => {
            buf[49] = 0;
            buf[50] = 0;
        }
        Warmth::Warm { dirty_cgu_bucket } => {
            buf[49] = 1;
            buf[50] = dirty_cgu_bucket;
        }
    }
    buf
}

fn decode_rss_record(bytes: &[u8]) -> Option<u64> {
    if bytes.len() < RSS_RECORD_LEN || &bytes[0..4] != RSS_MAGIC {
        return None;
    }
    let ver = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    if ver != RSS_VERSION {
        return None;
    }
    Some(u64::from_le_bytes(bytes[8..16].try_into().ok()?))
}

fn decode_rss_record_with_key(bytes: &[u8]) -> Option<(RssKey, u64)> {
    let val = decode_rss_record(bytes)?;
    if bytes.len() != RSS_RECORD_LEN + 35 {
        return None;
    }
    let unit_bytes: [u8; 32] = bytes[16..48].try_into().ok()?;
    let phase = match bytes[48] {
        0 => Phase::Front,
        1 => Phase::Back,
        2 => Phase::Link,
        _ => return None,
    };
    let warmth = match bytes[49] {
        0 => Warmth::Cold,
        1 => Warmth::Warm {
            dirty_cgu_bucket: bytes[50],
        },
        _ => return None,
    };
    Some((
        RssKey {
            unit: UnitId(Digest::from_bytes(unit_bytes)),
            phase,
            warmth,
        },
        val,
    ))
}

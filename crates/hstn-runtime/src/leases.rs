use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use hstn_core::{
    AdmissionDecision, AdmissionRequest, Budget, Digest, Lease, Phase, RssKey, RssPredictor,
    UnitId, Warmth, evaluate_admission,
};
use hstn_sys::{FileLock, memory_snapshot, write_atomic};
use serde_json::{Value, json};

const DEFAULT_HEADROOM_BYTES: u64 = 2 << 30;
const DEFAULT_SWAP_CEILING_BYTES: u64 = 4 << 30;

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
}

impl LeaseTable {
    pub fn open(root: &Path) -> io::Result<Self> {
        let dir = root.join("leases");
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    pub fn active_leases(&self) -> io::Result<Vec<Lease>> {
        let mut active = Vec::new();
        let Ok(rd) = fs::read_dir(&self.dir) else {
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
                && let Some(lease) = decode_lease_json(&bytes)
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
        let active = self.active_leases()?;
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
        let started = Instant::now();
        loop {
            let budget = budget_fn()?;
            match self.try_admit(req, &budget)? {
                Ok((guard, decision)) => return Ok((guard, decision, started.elapsed())),
                Err(_) => {
                    if timeout.is_some_and(|limit| started.elapsed() >= limit) {
                        let lease = Lease {
                            unit: req.unit,
                            package_family: req.package_family.clone(),
                            phase: req.phase,
                            bytes: req.predicted_bytes,
                            threads: req.threads.max(1),
                        };
                        let guard = self.create_lease_file(lease)?;
                        return Ok((guard, AdmissionDecision::AdmitOversizedSolo, started.elapsed()));
                    }
                    thread::sleep(poll_interval);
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
            .dir
            .join(format!("active-{}-{id}.lease", std::process::id()));
        let payload = encode_lease_json(&lease);
        fs::write(&path, payload)?;
        let lock = FileLock::acquire_exclusive(&path)?;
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
        swap_ceiling_bytes: (snap.total_bytes / 2).max(DEFAULT_SWAP_CEILING_BYTES),
        pressure: snap.pressure,
        cpu_slots,
    })
}

pub struct RssStore {
    path: PathBuf,
    lock_path: PathBuf,
}

impl RssStore {
    pub fn open(root: &Path) -> io::Result<Self> {
        fs::create_dir_all(root.join("leases"))?;
        Ok(Self {
            path: root.join("rss-peaks.json"),
            lock_path: root.join("leases").join("rss-peaks.lock"),
        })
    }

    pub fn load(&self) -> RssPredictor {
        let mut pred = RssPredictor::default();
        let Ok(bytes) = fs::read(&self.path) else {
            return pred;
        };
        let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) else {
            return pred;
        };
        for (k, v) in map {
            if let Some(key) = parse_rss_key(&k)
                && let Some(bytes) = v.as_u64()
            {
                pred.record(key, bytes);
            }
        }
        pred
    }

    pub fn record(&self, key: RssKey, observed_bytes: u64) -> io::Result<u64> {
        let _lock = FileLock::acquire_exclusive(&self.lock_path)?;
        let mut raw = match fs::read(&self.path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        {
            Some(Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        let key_str = format_rss_key(key);
        let prev_val = raw.get(&key_str).and_then(Value::as_u64);
        let mut pred = RssPredictor::default();
        if let Some(prev) = prev_val {
            pred.record(key, prev);
        }
        pred.record(key, observed_bytes);
        let updated = pred.predict(key, observed_bytes);
        if let Some(prev) = prev_val
            && updated <= prev.saturating_add(prev / 10)
        {
            return Ok(prev);
        }
        raw.insert(key_str, json!(updated));
        let encoded = serde_json::to_vec_pretty(&Value::Object(raw))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        write_atomic(&self.path, &encoded)?;
        Ok(updated)
    }

    pub fn entry_count(&self) -> usize {
        fs::read(&self.path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v.as_object().map(|m| m.len()))
            .unwrap_or(0)
    }
}

fn encode_lease_json(lease: &Lease) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "unit": lease.unit.0.to_hex(),
        "family": lease.package_family,
        "phase": lease.phase as u8,
        "bytes": lease.bytes,
        "threads": lease.threads.max(1),
    }))
    .unwrap_or_default()
}

fn decode_lease_json(bytes: &[u8]) -> Option<Lease> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    let unit = UnitId(Digest::from_hex(v["unit"].as_str()?).ok()?);
    let package_family = v["family"].as_str()?.to_string();
    let phase = match v["phase"].as_u64()? {
        0 => Phase::Front,
        1 => Phase::Back,
        2 => Phase::Link,
        _ => return None,
    };
    let bytes = v["bytes"].as_u64()?;
    let threads = v["threads"].as_u64().unwrap_or(1).max(1) as usize;
    Some(Lease {
        unit,
        package_family,
        phase,
        bytes,
        threads,
    })
}

fn format_rss_key(key: RssKey) -> String {
    let phase = match key.phase {
        Phase::Front => "front",
        Phase::Back => "back",
        Phase::Link => "link",
    };
    let warmth = match key.warmth {
        Warmth::Cold => "cold".to_string(),
        Warmth::Warm { dirty_cgu_bucket } => format!("warm:{dirty_cgu_bucket}"),
    };
    format!("{}:{phase}:{warmth}", key.unit.0.to_hex())
}

fn parse_rss_key(s: &str) -> Option<RssKey> {
    let mut parts = s.splitn(3, ':');
    let unit = UnitId(Digest::from_hex(parts.next()?).ok()?);
    let phase = match parts.next()? {
        "front" => Phase::Front,
        "back" => Phase::Back,
        "link" => Phase::Link,
        _ => return None,
    };
    let warmth = match parts.next()? {
        "cold" => Warmth::Cold,
        rest => {
            let bucket = rest.strip_prefix("warm:")?.parse::<u8>().ok()?;
            Warmth::Warm {
                dirty_cgu_bucket: bucket,
            }
        }
    };
    Some(RssKey {
        unit,
        phase,
        warmth,
    })
}

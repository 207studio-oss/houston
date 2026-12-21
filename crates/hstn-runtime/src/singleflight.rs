use std::io;

use hstn_core::{InputOracle, ProbeId, ValidatedGeneration, validate};
use hstn_sys::FileLock;

use crate::store::CasStore;

pub struct ProducerGuard {
    _lock: FileLock,
    probe: ProbeId,
}

impl ProducerGuard {
    pub fn probe(&self) -> ProbeId {
        self.probe
    }
}

pub enum SingleflightOutcome {
    Replayed(Box<ValidatedGeneration>),
    Produce(ProducerGuard),
}

pub fn lookup_validated(
    store: &CasStore,
    probe: ProbeId,
    oracle: &impl InputOracle,
) -> io::Result<Option<ValidatedGeneration>> {
    let _gc = store.shared_gc_lease()?;
    for candidate in store.generations_for_probe(probe)? {
        if let Ok(valid) = validate(candidate, oracle) {
            return Ok(Some(valid));
        }
    }
    Ok(None)
}

pub fn enter_singleflight(
    store: &CasStore,
    probe: ProbeId,
    oracle: &impl InputOracle,
) -> io::Result<SingleflightOutcome> {
    if let Some(valid) = lookup_validated(store, probe, oracle)? {
        return Ok(SingleflightOutcome::Replayed(Box::new(valid)));
    }
    let lock = FileLock::acquire_exclusive(&store.probe_lock_path(probe))?;
    if let Some(valid) = lookup_validated(store, probe, oracle)? {
        drop(lock);
        return Ok(SingleflightOutcome::Replayed(Box::new(valid)));
    }
    Ok(SingleflightOutcome::Produce(ProducerGuard {
        _lock: lock,
        probe,
    }))
}

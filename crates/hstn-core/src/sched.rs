use std::collections::BTreeMap;

use crate::model::UnitId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Phase {
    Front = 0,
    Back = 1,
    Link = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Warmth {
    Cold,
    Warm { dirty_cgu_bucket: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum MemoryPressure {
    Normal = 0,
    Warn = 1,
    Critical = 2,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub unit: UnitId,
    pub package_family: String,
    pub phase: Phase,
    pub bytes: u64,
    pub threads: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub total_bytes: u64,
    pub limit_bytes: Option<u64>,
    pub available_bytes: u64,
    pub headroom_bytes: u64,
    pub swap_used_bytes: u64,
    pub swap_ceiling_bytes: u64,
    pub pressure: MemoryPressure,
    pub cpu_slots: usize,
}

impl Budget {
    pub fn effective_limit(&self) -> u64 {
        let cap = match self.limit_bytes {
            Some(limit) => self.total_bytes.min(limit),
            None => self.total_bytes,
        };
        cap.saturating_sub(self.headroom_bytes)
    }

    pub fn effective_available(&self) -> u64 {
        self.available_bytes
            .min(self.effective_limit())
            .saturating_sub(self.headroom_bytes / 2)
    }

    pub fn is_squeezed(&self) -> bool {
        self.pressure == MemoryPressure::Critical
            || self.available_bytes <= self.headroom_bytes / 2
            || (self.swap_used_bytes > self.swap_ceiling_bytes
                && self.available_bytes < self.headroom_bytes)
    }

    pub fn admission_cpu_slots(&self) -> usize {
        let slots = self.cpu_slots.max(1);
        if self.is_squeezed() {
            return 1;
        }
        match self.pressure {
            MemoryPressure::Normal => slots,
            MemoryPressure::Warn => {
                if self.available_bytes < self.headroom_bytes.saturating_mul(2) {
                    (slots / 2).max(2).min(slots)
                } else {
                    (slots.saturating_mul(3) / 4).max(2).min(slots)
                }
            }
            MemoryPressure::Critical => 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmissionRequest {
    pub unit: UnitId,
    pub package_family: String,
    pub phase: Phase,
    pub predicted_bytes: u64,
    pub threads: usize,
    pub priority: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitReason {
    CpuSlotsFull,
    MemoryBudget,
    PressureSqueeze,
    SiblingSerialized,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionDecision {
    Admit,
    AdmitOversizedSolo,
    Wait(WaitReason),
}

pub fn evaluate_admission(
    budget: &Budget,
    active: &[Lease],
    req: &AdmissionRequest,
) -> AdmissionDecision {
    let limit = budget.effective_limit();
    if active.is_empty() {
        if req.predicted_bytes > limit {
            return AdmissionDecision::AdmitOversizedSolo;
        }
        return AdmissionDecision::Admit;
    }
    if budget.is_squeezed() {
        return AdmissionDecision::Wait(WaitReason::PressureSqueeze);
    }
    let cpu_slots = budget.admission_cpu_slots();
    let active_threads: usize = active.iter().map(|l| l.threads.max(1)).sum();
    let req_threads = req.threads.max(1);
    if active_threads.saturating_add(req_threads) > cpu_slots {
        return AdmissionDecision::Wait(WaitReason::CpuSlotsFull);
    }
    let reserved: u64 = active.iter().fold(0u64, |acc, l| acc.saturating_add(l.bytes));
    let sibling_bytes: u64 = active
        .iter()
        .filter(|l| l.package_family == req.package_family && l.unit != req.unit)
        .fold(0u64, |acc, l| acc.saturating_add(l.bytes));
    if sibling_bytes > 0
        && sibling_bytes.saturating_add(req.predicted_bytes) > limit
    {
        return AdmissionDecision::Wait(WaitReason::SiblingSerialized);
    }
    if reserved.saturating_add(req.predicted_bytes) > limit {
        return AdmissionDecision::Wait(WaitReason::MemoryBudget);
    }
    if !req.priority && req.predicted_bytes > budget.effective_available() {
        return AdmissionDecision::Wait(WaitReason::MemoryBudget);
    }
    AdmissionDecision::Admit
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RssKey {
    pub unit: UnitId,
    pub phase: Phase,
    pub warmth: Warmth,
}

#[derive(Clone, Debug, Default)]
pub struct RssPredictor {
    estimates: BTreeMap<RssKey, u64>,
}

impl RssPredictor {
    pub fn record(&mut self, key: RssKey, observed_bytes: u64) {
        self.estimates
            .entry(key)
            .and_modify(|prev| {
                let ewma = prev.saturating_mul(3).saturating_add(observed_bytes) / 4;
                *prev = ewma.max(observed_bytes);
            })
            .or_insert(observed_bytes);
    }

    pub fn predict(&self, key: RssKey, default_bytes: u64) -> u64 {
        self.estimates.get(&key).copied().unwrap_or(default_bytes)
    }

    pub fn dirty_cgu_bucket(dirty_cgus: usize) -> u8 {
        match dirty_cgus {
            0 => 0,
            1..=2 => 1,
            3..=8 => 2,
            9..=32 => 3,
            _ => 4,
        }
    }
}

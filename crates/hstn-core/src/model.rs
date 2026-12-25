use std::collections::{BTreeMap, BTreeSet};

use crate::digest::{CanonicalHasher, Digest};
use crate::path::{ArgToken, RPath, Root};

pub const SCHEMA_VERSION: &str = "hstn-4";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum TargetKind {
    Lib = 0,
    Bin = 1,
    Test = 2,
    BuildScript = 5,
}

impl TargetKind {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum CrateType {
    Lib = 0,
    Rlib = 1,
    Dylib = 2,
    Cdylib = 3,
    Staticlib = 4,
    ProcMacro = 5,
    Bin = 6,
}

impl CrateType {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UnitId(pub Digest);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InterfaceId(pub Digest);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProbeId(pub Digest);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(pub Digest);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackageIdentity {
    Cargo { name: String, version: String },
    Raw { metadata: Option<String> },
}

impl PackageIdentity {
    fn hash_into(&self, hasher: &mut CanonicalHasher) {
        match self {
            PackageIdentity::Cargo { name, version } => {
                hasher.u8(0).str(name).str(version);
            }
            PackageIdentity::Raw { metadata: None } => {
                hasher.u8(1).u8(0);
            }
            PackageIdentity::Raw {
                metadata: Some(metadata),
            } => {
                hasher.u8(1).u8(1).str(metadata);
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitSpec {
    pub pkg: String,
    pub package: PackageIdentity,
    pub target_kind: TargetKind,
    pub demanded_crate_types: BTreeSet<CrateType>,
    pub profile: String,
    pub features: BTreeSet<String>,
    pub target_spec: String,
}

impl UnitSpec {
    pub fn unit_id(&self) -> UnitId {
        let mut h = CanonicalHasher::new("hstn-unit-v3");
        h.str(&self.pkg);
        self.package.hash_into(&mut h);
        h.u8(self.target_kind.as_u8())
            .u64(self.demanded_crate_types.len() as u64);
        for ct in &self.demanded_crate_types {
            h.u8(ct.as_u8());
        }
        h.str(&self.profile).u64(self.features.len() as u64);
        for feat in &self.features {
            h.str(feat);
        }
        h.str(&self.target_spec);
        UnitId(h.finalize())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExternMap(pub BTreeMap<String, InterfaceId>);

impl ExternMap {
    pub fn insert(&mut self, crate_name: impl Into<String>, interface: InterfaceId) {
        self.0.insert(crate_name.into(), interface);
    }

    pub fn hash_into(&self, hasher: &mut CanonicalHasher) {
        hasher.u64(self.0.len() as u64);
        for (name, iface) in &self.0 {
            hasher.str(name).digest(&iface.0);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeSpec {
    pub bundle: Digest,
    pub host: String,
    pub linker_id: Digest,
    pub unit_id: UnitId,
    pub args: Vec<ArgToken>,
    pub externs: ExternMap,
}

impl ProbeSpec {
    pub fn probe_id(&self) -> ProbeId {
        let mut h = CanonicalHasher::new(SCHEMA_VERSION);
        h.digest(&self.bundle)
            .str(&self.host)
            .digest(&self.linker_id)
            .digest(&self.unit_id.0)
            .u64(self.args.len() as u64);
        for arg in &self.args {
            arg.hash_into(&mut h);
        }
        self.externs.hash_into(&mut h);
        ProbeId(h.finalize())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Read {
    File { path: RPath, digest: Digest },
    Absent { path: RPath },
    Env { name: String, value: Option<Digest> },
    RootValue { root: Root, digest: Digest },
}

impl Read {
    pub fn hash_into(&self, hasher: &mut CanonicalHasher) {
        match self {
            Read::File { path, digest } => {
                hasher.u8(0);
                path.hash_into(hasher);
                hasher.digest(digest);
            }
            Read::Absent { path } => {
                hasher.u8(1);
                path.hash_into(hasher);
            }
            Read::Env { name, value } => {
                hasher.u8(2).str(name).opt_digest(value.as_ref());
            }
            Read::RootValue { root, digest } => {
                hasher.u8(4).u8(root.as_u8()).digest(digest);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MemberKind {
    Data = 0,
    Text = 1,
    Executable = 2,
}

impl MemberKind {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Data),
            1 => Some(Self::Text),
            2 => Some(Self::Executable),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveMember {
    pub name: String,
    pub digest: Digest,
    pub kind: MemberKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Body {
    pub members: Vec<ArchiveMember>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub depgraph: Digest,
    pub qcache: Digest,
    pub products: Vec<Digest>,
}

impl Session {
    pub fn id(&self) -> SessionId {
        let mut h = CanonicalHasher::new("hstn-session-v3");
        h.digest(&self.depgraph)
            .digest(&self.qcache)
            .u64(self.products.len() as u64);
        for p in &self.products {
            h.digest(p);
        }
        SessionId(h.finalize())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Generation {
    pub probe: ProbeId,
    pub reads: Vec<Read>,
    pub body: Body,
    pub diagnostics: Digest,
}

impl Generation {
    pub fn input_id(&self) -> Digest {
        let mut h = CanonicalHasher::new("hstn-input-v2");
        h.digest(&self.probe.0).u64(self.reads.len() as u64);
        for read in &self.reads {
            read.hash_into(&mut h);
        }
        h.finalize()
    }

    pub fn required_blobs(&self) -> BTreeSet<Digest> {
        std::iter::once(self.diagnostics)
            .chain(self.body.members.iter().map(|m| m.digest))
            .collect()
    }
}

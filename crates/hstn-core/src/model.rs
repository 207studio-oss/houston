use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::digest::{CanonicalHasher, Digest};
use crate::path::{ArgToken, RPath, Root};

pub const SCHEMA_VERSION: &str = "hstn-2";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum TargetKind {
    Lib = 0,
    Bin = 1,
    Test = 2,
    Example = 3,
    Bench = 4,
    BuildScript = 5,
    ProcMacro = 6,
}

impl TargetKind {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Lib),
            1 => Some(Self::Bin),
            2 => Some(Self::Test),
            3 => Some(Self::Example),
            4 => Some(Self::Bench),
            5 => Some(Self::BuildScript),
            6 => Some(Self::ProcMacro),
            _ => None,
        }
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

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Lib),
            1 => Some(Self::Rlib),
            2 => Some(Self::Dylib),
            3 => Some(Self::Cdylib),
            4 => Some(Self::Staticlib),
            5 => Some(Self::ProcMacro),
            6 => Some(Self::Bin),
            _ => None,
        }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LinkActionId(pub Digest);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitSpec {
    pub pkg: String,
    pub target_kind: TargetKind,
    pub demanded_crate_types: BTreeSet<CrateType>,
    pub profile: String,
    pub features: BTreeSet<String>,
    pub target_spec: String,
}

impl UnitSpec {
    pub fn unit_id(&self) -> UnitId {
        let mut h = CanonicalHasher::new("hstn-unit-v2");
        h.str(&self.pkg)
            .u8(self.target_kind.as_u8())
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
    Tree { path: RPath, digest: Digest },
    RootValue { root: Root, digest: Digest },
    Spans { interface: InterfaceId, digest: Digest },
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
            Read::Tree { path, digest } => {
                hasher.u8(3);
                path.hash_into(hasher);
                hasher.digest(digest);
            }
            Read::RootValue { root, digest } => {
                hasher.u8(4).u8(root.as_u8()).digest(digest);
            }
            Read::Spans { interface, digest } => {
                hasher.u8(5).digest(&interface.0).digest(digest);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interface {
    pub rmeta: Digest,
}

impl Interface {
    pub const fn id(&self) -> InterfaceId {
        InterfaceId(self.rmeta)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveMember {
    pub name: String,
    pub digest: Digest,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Body {
    pub members: Vec<ArchiveMember>,
    pub spans: Digest,
    pub debug: Vec<Digest>,
}

impl Body {
    pub fn digest(&self) -> Digest {
        let mut h = CanonicalHasher::new("hstn-body-v2");
        h.u64(self.members.len() as u64);
        for member in &self.members {
            h.str(&member.name).digest(&member.digest);
        }
        h.digest(&self.spans).u64(self.debug.len() as u64);
        for d in &self.debug {
            h.digest(d);
        }
        h.finalize()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub base: Option<SessionId>,
    pub depgraph: Digest,
    pub qcache: Digest,
    pub products: Vec<Digest>,
}

impl Session {
    pub fn id(&self) -> SessionId {
        let mut h = CanonicalHasher::new("hstn-session-v2");
        h.opt_digest(self.base.as_ref().map(|b| &b.0))
            .digest(&self.depgraph)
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
    pub interface: Interface,
    pub body: Body,
    pub diagnostics: Digest,
    pub session: Option<SessionId>,
    pub debug_roots: Vec<Digest>,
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

    pub fn required_blobs(&self) -> Vec<Digest> {
        let mut out = Vec::with_capacity(
            2 + self.body.members.len() + self.body.debug.len() + self.debug_roots.len(),
        );
        out.push(self.interface.rmeta);
        out.push(self.body.spans);
        out.push(self.diagnostics);
        out.extend(self.body.members.iter().map(|m| m.digest));
        out.extend(self.body.debug.iter().copied());
        out.extend(self.debug_roots.iter().copied());
        out
    }

    pub fn pins_workspace_root(&self) -> bool {
        self.reads
            .iter()
            .any(|r| matches!(r, Read::RootValue { root: Root::Ws, .. }))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkAction {
    pub linker_id: Digest,
    pub args: Vec<ArgToken>,
    pub own_objects: Vec<Digest>,
    pub ordered_bodies: Vec<Digest>,
    pub native_libs: Vec<Digest>,
}

impl LinkAction {
    pub fn id(&self) -> LinkActionId {
        let mut h = CanonicalHasher::new("hstn-link-v2");
        h.digest(&self.linker_id).u64(self.args.len() as u64);
        for arg in &self.args {
            arg.hash_into(&mut h);
        }
        h.u64(self.own_objects.len() as u64);
        for d in &self.own_objects {
            h.digest(d);
        }
        h.u64(self.ordered_bodies.len() as u64);
        for d in &self.ordered_bodies {
            h.digest(d);
        }
        h.u64(self.native_libs.len() as u64);
        for d in &self.native_libs {
            h.digest(d);
        }
        LinkActionId(h.finalize())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewEntry {
    pub target_rel: RPath,
    pub blob: Digest,
    pub executable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewError {
    NonTargetRoot(Root),
    DuplicatePath(RPath),
}

impl fmt::Display for ViewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ViewError::NonTargetRoot(r) => write!(f, "view entry must live under Target, got {r:?}"),
            ViewError::DuplicatePath(p) => write!(f, "duplicate view destination {p:?}"),
        }
    }
}

impl std::error::Error for ViewError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    entries: Vec<ViewEntry>,
}

impl View {
    pub fn new(entries: Vec<ViewEntry>) -> Result<Self, ViewError> {
        let mut seen = BTreeSet::new();
        for entry in &entries {
            if entry.target_rel.root() != Root::Target {
                return Err(ViewError::NonTargetRoot(entry.target_rel.root()));
            }
            if !seen.insert(entry.target_rel.clone()) {
                return Err(ViewError::DuplicatePath(entry.target_rel.clone()));
            }
        }
        Ok(Self { entries })
    }

    pub fn entries(&self) -> &[ViewEntry] {
        &self.entries
    }
}

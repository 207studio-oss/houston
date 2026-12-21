use std::collections::BTreeMap;
use std::fmt;

use crate::digest::Digest;
use crate::model::{Generation, InterfaceId, Read, SessionId, UnitId};
use crate::path::{RPath, Root};

pub trait InputOracle {
    fn read_file(&self, path: &RPath) -> Option<Digest>;
    fn exists(&self, path: &RPath) -> bool;
    fn env_digest(&self, name: &str) -> Option<Digest>;
    fn tree_digest(&self, path: &RPath) -> Option<Digest>;
    fn root_value_digest(&self, root: Root) -> Option<Digest>;
    fn spans_digest(&self, interface: InterfaceId) -> Option<Digest>;
    fn has_blob(&self, digest: &Digest) -> bool;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValidationError {
    FileMismatch(RPath),
    UnexpectedFile(RPath),
    EnvMismatch(String),
    TreeMismatch(RPath),
    RootValueMismatch(Root),
    SpansMismatch(InterfaceId),
    MissingBlob(Digest),
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ValidationError::FileMismatch(p) => write!(f, "file read mismatch: {p:?}"),
            ValidationError::UnexpectedFile(p) => write!(f, "absent probe now exists: {p:?}"),
            ValidationError::EnvMismatch(k) => write!(f, "environment variable mismatch: {k}"),
            ValidationError::TreeMismatch(p) => write!(f, "directory tree digest mismatch: {p:?}"),
            ValidationError::RootValueMismatch(r) => write!(f, "root value spelling mismatch: {r:?}"),
            ValidationError::SpansMismatch(i) => write!(f, "upstream spans sidecar mismatch: {i:?}"),
            ValidationError::MissingBlob(d) => write!(f, "missing store blob: {d}"),
        }
    }
}

impl std::error::Error for ValidationError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedGeneration {
    inner: Generation,
}

impl ValidatedGeneration {
    pub fn generation(&self) -> &Generation {
        &self.inner
    }

    pub fn into_inner(self) -> Generation {
        self.inner
    }
}

pub fn validate_inputs(
    generation: &Generation,
    oracle: &impl InputOracle,
) -> Result<(), ValidationError> {
    for read in &generation.reads {
        match read {
            Read::File { path, digest } => {
                if oracle.read_file(path).as_ref() != Some(digest) {
                    return Err(ValidationError::FileMismatch(path.clone()));
                }
            }
            Read::Absent { path } => {
                if oracle.exists(path) {
                    return Err(ValidationError::UnexpectedFile(path.clone()));
                }
            }
            Read::Env { name, value } => {
                if oracle.env_digest(name).as_ref() != value.as_ref() {
                    return Err(ValidationError::EnvMismatch(name.clone()));
                }
            }
            Read::Tree { path, digest } => {
                if oracle.tree_digest(path).as_ref() != Some(digest) {
                    return Err(ValidationError::TreeMismatch(path.clone()));
                }
            }
            Read::RootValue { root, digest } => {
                if oracle.root_value_digest(*root).as_ref() != Some(digest) {
                    return Err(ValidationError::RootValueMismatch(*root));
                }
            }
            Read::Spans { interface, digest } => {
                if oracle.spans_digest(*interface).as_ref() != Some(digest) {
                    return Err(ValidationError::SpansMismatch(*interface));
                }
            }
        }
    }
    Ok(())
}

pub fn validate(
    generation: Generation,
    oracle: &impl InputOracle,
) -> Result<ValidatedGeneration, ValidationError> {
    validate_inputs(&generation, oracle)?;
    for blob in generation.required_blobs() {
        if !oracle.has_blob(&blob) {
            return Err(ValidationError::MissingBlob(blob));
        }
    }
    Ok(ValidatedGeneration { inner: generation })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionForkCandidate {
    pub id: SessionId,
    pub unit: UnitId,
    pub files: BTreeMap<RPath, Digest>,
}

pub fn select_fork_base(
    unit: UnitId,
    current_files: &BTreeMap<RPath, Digest>,
    candidates: &[SessionForkCandidate],
) -> Option<SessionId> {
    if current_files.is_empty() {
        return None;
    }
    candidates
        .iter()
        .filter(|c| c.unit == unit)
        .map(|c| {
            let matches = current_files
                .iter()
                .filter(|(path, digest)| c.files.get(*path) == Some(*digest))
                .count();
            (matches, c.id)
        })
        .filter(|(matches, _)| *matches > 0)
        .max_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)))
        .map(|(_, id)| id)
}

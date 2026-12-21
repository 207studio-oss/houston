use std::fmt;

use crate::digest::CanonicalHasher;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Root {
    Ws = 0,
    Target = 1,
    CargoHome = 2,
    Sysroot = 3,
    Sdk = 4,
    Tmp = 5,
}

impl Root {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Ws),
            1 => Some(Self::Target),
            2 => Some(Self::CargoHome),
            3 => Some(Self::Sysroot),
            4 => Some(Self::Sdk),
            5 => Some(Self::Tmp),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RPathError {
    InteriorNul,
    AbsolutePath,
    ParentTraversal,
    EmptyComponent,
}

impl fmt::Display for RPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RPathError::InteriorNul => f.write_str("relative path contains NUL byte"),
            RPathError::AbsolutePath => f.write_str("expected relative path under symbolic root"),
            RPathError::ParentTraversal => f.write_str("relative path contains parent traversal"),
            RPathError::EmptyComponent => f.write_str("relative path contains empty or trailing separator"),
        }
    }
}

impl std::error::Error for RPathError {}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RPath {
    root: Root,
    rel: Vec<u8>,
}

impl RPath {
    pub fn new(root: Root, rel: impl Into<Vec<u8>>) -> Result<Self, RPathError> {
        let rel = rel.into();
        validate_relative_bytes(&rel)?;
        Ok(Self { root, rel })
    }

    pub fn from_utf8(root: Root, rel: &str) -> Result<Self, RPathError> {
        Self::new(root, rel.as_bytes().to_vec())
    }

    pub const fn root(&self) -> Root {
        self.root
    }

    pub fn rel_bytes(&self) -> &[u8] {
        &self.rel
    }

    pub fn hash_into(&self, hasher: &mut CanonicalHasher) {
        hasher.u8(self.root.as_u8()).bytes(&self.rel);
    }
}

fn validate_relative_bytes(bytes: &[u8]) -> Result<(), RPathError> {
    if bytes.contains(&0) {
        return Err(RPathError::InteriorNul);
    }
    if bytes.is_empty() {
        return Ok(());
    }
    if matches!(bytes[0], b'/' | b'\\') {
        return Err(RPathError::AbsolutePath);
    }
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(RPathError::AbsolutePath);
    }
    for segment in bytes.split(|&b| b == b'/' || b == b'\\') {
        if segment.is_empty() {
            return Err(RPathError::EmptyComponent);
        }
        if segment == b".." || segment == b"." {
            return Err(RPathError::ParentTraversal);
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArgToken {
    Literal(Vec<u8>),
    Path(RPath),
}

impl ArgToken {
    pub fn literal(text: &str) -> Self {
        Self::Literal(text.as_bytes().to_vec())
    }

    pub fn hash_into(&self, hasher: &mut CanonicalHasher) {
        match self {
            ArgToken::Literal(bytes) => {
                hasher.u8(0).bytes(bytes);
            }
            ArgToken::Path(path) => {
                hasher.u8(1);
                path.hash_into(hasher);
            }
        }
    }
}

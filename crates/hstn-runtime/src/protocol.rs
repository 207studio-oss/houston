use std::fmt;
use std::io;

use hstn_core::Digest;

pub(crate) const INDEX_HEADER: &str = "HSTN-INDEX-1";
pub(crate) const MAX_INDEX_ENTRIES: usize = 16;
pub(crate) const MAX_INDEX_BYTES: usize = 4 * 1024;
pub(crate) const MAX_HEADER_BYTES: usize = 16 * 1024;
pub(crate) const MAX_BLOB_BYTES: usize = 512 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub struct BearerToken(String);

impl BearerToken {
    pub fn parse(raw: &str) -> io::Result<Self> {
        if raw.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bearer token is empty",
            ));
        }
        if raw.chars().any(char::is_control) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bearer token contains control characters",
            ));
        }
        Ok(Self(raw.to_string()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BearerToken(<redacted>)")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProbeIndex(Vec<Digest>);

impl ProbeIndex {
    pub(crate) fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_INDEX_BYTES {
            return None;
        }
        let mut lines = std::str::from_utf8(bytes).ok()?.lines();
        if lines.next() != Some(INDEX_HEADER) {
            return None;
        }
        let mut index = Self::default();
        for digest in lines.filter_map(|line| Digest::from_hex(line.trim()).ok()) {
            index.push(digest);
        }
        Some(index)
    }

    pub(crate) fn merge(mut self, older: &Self) -> Self {
        for &digest in &older.0 {
            self.push(digest);
        }
        self
    }

    pub(crate) fn encode(&self) -> String {
        let mut out = String::with_capacity(INDEX_HEADER.len() + 1 + self.0.len() * 65);
        out.push_str(INDEX_HEADER);
        out.push('\n');
        for digest in &self.0 {
            out.push_str(&digest.to_hex());
            out.push('\n');
        }
        out
    }

    pub(crate) fn entries(&self) -> &[Digest] {
        &self.0
    }

    fn push(&mut self, digest: Digest) {
        if self.0.len() < MAX_INDEX_ENTRIES && !self.0.contains(&digest) {
            self.0.push(digest);
        }
    }
}

impl From<Digest> for ProbeIndex {
    fn from(head: Digest) -> Self {
        Self(vec![head])
    }
}

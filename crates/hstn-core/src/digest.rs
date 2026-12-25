use std::fmt;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Digest([u8; 32]);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DigestError {
    InvalidLength(usize),
    InvalidHexByte(u8),
}

impl fmt::Display for DigestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DigestError::InvalidLength(n) => write!(f, "invalid hex length {n}"),
            DigestError::InvalidHexByte(b) => write!(f, "invalid hex byte 0x{b:02x}"),
        }
    }
}

impl std::error::Error for DigestError {}

impl Digest {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn hash_bytes(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }

    pub fn to_hex(&self) -> String {
        encode_hex(&self.0)
    }

    pub fn from_hex(hex: &str) -> Result<Self, DigestError> {
        decode_hex(hex)?
            .try_into()
            .map(Self)
            .map_err(|_| DigestError::InvalidLength(hex.len()))
    }
}

pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn decode_hex(hex: &str) -> Result<Vec<u8>, DigestError> {
    if !hex.len().is_multiple_of(2) {
        return Err(DigestError::InvalidLength(hex.len()));
    }
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[hi, lo]| Ok((decode_nibble(hi)? << 4) | decode_nibble(lo)?))
        .collect()
}

fn decode_nibble(b: u8) -> Result<u8, DigestError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(DigestError::InvalidHexByte(b)),
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

pub struct CanonicalHasher {
    inner: blake3::Hasher,
}

impl CanonicalHasher {
    pub fn new(domain: &str) -> Self {
        let mut inner = blake3::Hasher::new();
        inner.update(&(domain.len() as u64).to_le_bytes());
        inner.update(domain.as_bytes());
        Self { inner }
    }

    pub fn u8(&mut self, value: u8) -> &mut Self {
        self.inner.update(&[value]);
        self
    }

    pub fn u64(&mut self, value: u64) -> &mut Self {
        self.inner.update(&value.to_le_bytes());
        self
    }

    pub fn bytes(&mut self, data: &[u8]) -> &mut Self {
        self.u64(data.len() as u64);
        self.inner.update(data);
        self
    }

    pub fn str(&mut self, text: &str) -> &mut Self {
        self.bytes(text.as_bytes())
    }

    pub fn digest(&mut self, value: &Digest) -> &mut Self {
        self.inner.update(value.as_bytes());
        self
    }

    pub fn opt_digest(&mut self, value: Option<&Digest>) -> &mut Self {
        match value {
            Some(d) => self.u8(1).digest(d),
            None => self.u8(0),
        }
    }

    pub fn finalize(&self) -> Digest {
        Digest(*self.inner.finalize().as_bytes())
    }
}

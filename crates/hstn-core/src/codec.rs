use std::fmt;

use crate::digest::Digest;
use crate::model::{
    ArchiveMember, Body, Generation, Interface, InterfaceId, ProbeId, Read, Session, SessionId,
    View, ViewEntry, ViewError,
};
use crate::path::{RPath, RPathError, Root};

const MAGIC: &[u8; 6] = b"HSTN2\0";
const TAG_GENERATION: u8 = 1;
const TAG_SESSION: u8 = 2;
const TAG_VIEW: u8 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodecError {
    BadMagic,
    UnexpectedTag(u8),
    Truncated,
    TrailingBytes(usize),
    InvalidUtf8,
    InvalidEnum(u8),
    InvalidPath(RPathError),
    InvalidView(ViewError),
    LengthOverflow,
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "codec error: {self:?}")
    }
}

impl std::error::Error for CodecError {}

struct Encoder {
    buf: Vec<u8>,
}

impl Encoder {
    fn new(kind: u8) -> Self {
        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(MAGIC);
        buf.push(kind);
        Self { buf }
    }

    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }

    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn bytes(&mut self, data: &[u8]) {
        self.u32(data.len() as u32);
        self.buf.extend_from_slice(data);
    }

    fn str(&mut self, text: &str) {
        self.bytes(text.as_bytes());
    }

    fn digest(&mut self, d: &Digest) {
        self.buf.extend_from_slice(d.as_bytes());
    }

    fn opt_digest(&mut self, d: Option<&Digest>) {
        match d {
            Some(d) => {
                self.u8(1);
                self.digest(d);
            }
            None => self.u8(0),
        }
    }

    fn rpath(&mut self, p: &RPath) {
        self.u8(p.root().as_u8());
        self.bytes(p.rel_bytes());
    }

    fn read(&mut self, r: &Read) {
        match r {
            Read::File { path, digest } => {
                self.u8(0);
                self.rpath(path);
                self.digest(digest);
            }
            Read::Absent { path } => {
                self.u8(1);
                self.rpath(path);
            }
            Read::Env { name, value } => {
                self.u8(2);
                self.str(name);
                self.opt_digest(value.as_ref());
            }
            Read::Tree { path, digest } => {
                self.u8(3);
                self.rpath(path);
                self.digest(digest);
            }
            Read::RootValue { root, digest } => {
                self.u8(4);
                self.u8(root.as_u8());
                self.digest(digest);
            }
            Read::Spans { interface, digest } => {
                self.u8(5);
                self.digest(&interface.0);
                self.digest(digest);
            }
        }
    }

    fn finish(self) -> Vec<u8> {
        self.buf
    }
}

struct Decoder<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn new(input: &'a [u8], expected_kind: u8) -> Result<Self, CodecError> {
        if input.len() < MAGIC.len() + 1 || &input[..MAGIC.len()] != MAGIC {
            return Err(CodecError::BadMagic);
        }
        let kind = input[MAGIC.len()];
        if kind != expected_kind {
            return Err(CodecError::UnexpectedTag(kind));
        }
        Ok(Self {
            input,
            pos: MAGIC.len() + 1,
        })
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], CodecError> {
        let end = self.pos.checked_add(n).ok_or(CodecError::LengthOverflow)?;
        if end > self.input.len() {
            return Err(CodecError::Truncated);
        }
        let slice = &self.input[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, CodecError> {
        Ok(self.take(1)?[0])
    }

    fn bool(&mut self) -> Result<bool, CodecError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(CodecError::InvalidEnum(v)),
        }
    }

    fn u32(&mut self) -> Result<u32, CodecError> {
        let b: [u8; 4] = self.take(4)?.try_into().map_err(|_| CodecError::Truncated)?;
        Ok(u32::from_le_bytes(b))
    }

    fn bytes(&mut self) -> Result<Vec<u8>, CodecError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }

    fn str(&mut self) -> Result<String, CodecError> {
        let b = self.bytes()?;
        String::from_utf8(b).map_err(|_| CodecError::InvalidUtf8)
    }

    fn digest(&mut self) -> Result<Digest, CodecError> {
        let b: [u8; 32] = self.take(32)?.try_into().map_err(|_| CodecError::Truncated)?;
        Ok(Digest::from_bytes(b))
    }

    fn opt_digest(&mut self) -> Result<Option<Digest>, CodecError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.digest()?)),
            v => Err(CodecError::InvalidEnum(v)),
        }
    }

    fn root(&mut self) -> Result<Root, CodecError> {
        let tag = self.u8()?;
        Root::from_u8(tag).ok_or(CodecError::InvalidEnum(tag))
    }

    fn rpath(&mut self) -> Result<RPath, CodecError> {
        let root = self.root()?;
        let rel = self.bytes()?;
        RPath::new(root, rel).map_err(CodecError::InvalidPath)
    }

    fn read(&mut self) -> Result<Read, CodecError> {
        match self.u8()? {
            0 => Ok(Read::File {
                path: self.rpath()?,
                digest: self.digest()?,
            }),
            1 => Ok(Read::Absent {
                path: self.rpath()?,
            }),
            2 => Ok(Read::Env {
                name: self.str()?,
                value: self.opt_digest()?,
            }),
            3 => Ok(Read::Tree {
                path: self.rpath()?,
                digest: self.digest()?,
            }),
            4 => Ok(Read::RootValue {
                root: self.root()?,
                digest: self.digest()?,
            }),
            5 => Ok(Read::Spans {
                interface: InterfaceId(self.digest()?),
                digest: self.digest()?,
            }),
            v => Err(CodecError::InvalidEnum(v)),
        }
    }

    fn finish(self) -> Result<(), CodecError> {
        let rem = self.input.len().saturating_sub(self.pos);
        if rem != 0 {
            return Err(CodecError::TrailingBytes(rem));
        }
        Ok(())
    }
}

pub fn encode_generation(generation: &Generation) -> Vec<u8> {
    let mut enc = Encoder::new(TAG_GENERATION);
    enc.digest(&generation.probe.0);
    enc.u32(generation.reads.len() as u32);
    for r in &generation.reads {
        enc.read(r);
    }
    enc.digest(&generation.interface.rmeta);
    enc.u32(generation.body.members.len() as u32);
    for m in &generation.body.members {
        enc.str(&m.name);
        enc.digest(&m.digest);
    }
    enc.digest(&generation.body.spans);
    enc.u32(generation.body.debug.len() as u32);
    for d in &generation.body.debug {
        enc.digest(d);
    }
    enc.digest(&generation.diagnostics);
    enc.opt_digest(generation.session.as_ref().map(|s| &s.0));
    enc.u32(generation.debug_roots.len() as u32);
    for d in &generation.debug_roots {
        enc.digest(d);
    }
    enc.finish()
}

pub fn decode_generation(bytes: &[u8]) -> Result<Generation, CodecError> {
    let mut dec = Decoder::new(bytes, TAG_GENERATION)?;
    let probe = ProbeId(dec.digest()?);
    let read_cnt = dec.u32()? as usize;
    let mut reads = Vec::with_capacity(read_cnt.min(1024));
    for _ in 0..read_cnt {
        reads.push(dec.read()?);
    }
    let interface = Interface {
        rmeta: dec.digest()?,
    };
    let member_cnt = dec.u32()? as usize;
    let mut members = Vec::with_capacity(member_cnt.min(1024));
    for _ in 0..member_cnt {
        members.push(ArchiveMember {
            name: dec.str()?,
            digest: dec.digest()?,
        });
    }
    let spans = dec.digest()?;
    let debug_cnt = dec.u32()? as usize;
    let mut debug = Vec::with_capacity(debug_cnt.min(1024));
    for _ in 0..debug_cnt {
        debug.push(dec.digest()?);
    }
    let diagnostics = dec.digest()?;
    let session = dec.opt_digest()?.map(SessionId);
    let root_cnt = dec.u32()? as usize;
    let mut debug_roots = Vec::with_capacity(root_cnt.min(1024));
    for _ in 0..root_cnt {
        debug_roots.push(dec.digest()?);
    }
    dec.finish()?;
    Ok(Generation {
        probe,
        reads,
        interface,
        body: Body {
            members,
            spans,
            debug,
        },
        diagnostics,
        session,
        debug_roots,
    })
}

pub fn encode_session(session: &Session) -> Vec<u8> {
    let mut enc = Encoder::new(TAG_SESSION);
    enc.opt_digest(session.base.as_ref().map(|b| &b.0));
    enc.digest(&session.depgraph);
    enc.digest(&session.qcache);
    enc.u32(session.products.len() as u32);
    for p in &session.products {
        enc.digest(p);
    }
    enc.finish()
}

pub fn decode_session(bytes: &[u8]) -> Result<Session, CodecError> {
    let mut dec = Decoder::new(bytes, TAG_SESSION)?;
    let base = dec.opt_digest()?.map(SessionId);
    let depgraph = dec.digest()?;
    let qcache = dec.digest()?;
    let count = dec.u32()? as usize;
    let mut products = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        products.push(dec.digest()?);
    }
    dec.finish()?;
    Ok(Session {
        base,
        depgraph,
        qcache,
        products,
    })
}

pub fn encode_view(view: &View) -> Vec<u8> {
    let mut enc = Encoder::new(TAG_VIEW);
    enc.u32(view.entries().len() as u32);
    for e in view.entries() {
        enc.rpath(&e.target_rel);
        enc.digest(&e.blob);
        enc.bool(e.executable);
    }
    enc.finish()
}

pub fn decode_view(bytes: &[u8]) -> Result<View, CodecError> {
    let mut dec = Decoder::new(bytes, TAG_VIEW)?;
    let count = dec.u32()? as usize;
    let mut entries = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        entries.push(ViewEntry {
            target_rel: dec.rpath()?,
            blob: dec.digest()?,
            executable: dec.bool()?,
        });
    }
    dec.finish()?;
    View::new(entries).map_err(CodecError::InvalidView)
}

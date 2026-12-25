use std::io;
use std::path::PathBuf;

use hstn_core::Digest;
use hstn_sys::{os_bytes_to_path, path_to_os_bytes};

const TRACE_MAGIC: &[u8; 8] = b"HSTNTR02";
#[allow(dead_code)]
const ARGS_MAGIC: &[u8; 8] = b"HSTNAR01";
const MAX_ENTRIES: usize = 512_000;
const MAX_ITEM_LEN: usize = 1024 * 1024;
#[allow(dead_code)]
pub const MAX_TRACE_BYTES: u64 = 64 * 1024 * 1024;
#[allow(dead_code)]
pub const MAX_ARGS_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeLibKind {
    Static = 0,
    Dylib = 1,
    Framework = 2,
    Default = 3,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeLibSpec {
    pub name: String,
    pub kind: NativeLibKind,
    pub verbatim: bool,
    pub bundle: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TracedOutput {
    Binary(PathBuf),
    DepInfo(PathBuf),
    Stdout,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompileTrace {
    pub files: Vec<(PathBuf, Digest)>,
    pub inputs: Vec<(PathBuf, Option<Digest>)>,
    pub absents: Vec<PathBuf>,
    pub envs: Vec<(String, Option<Digest>)>,
    pub native_libs: Vec<NativeLibSpec>,
    pub outputs: Vec<TracedOutput>,
}

#[allow(dead_code)]
fn push_u32(out: &mut Vec<u8>, len: usize) -> io::Result<()> {
    let v = u32::try_from(len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "trace length overflow"))?;
    out.extend_from_slice(&v.to_le_bytes());
    Ok(())
}

#[allow(dead_code)]
fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_ITEM_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "trace item too large",
        ));
    }
    push_u32(out, bytes.len())?;
    out.extend_from_slice(bytes);
    Ok(())
}

#[allow(dead_code)]
fn push_opt_digest(out: &mut Vec<u8>, digest: Option<&Digest>) {
    match digest {
        Some(d) => {
            out.push(1);
            out.extend_from_slice(d.as_bytes());
        }
        None => out.push(0),
    }
}

#[allow(dead_code)]
pub fn encode_trace(trace: &CompileTrace) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(4096);
    out.extend_from_slice(TRACE_MAGIC);
    push_u32(&mut out, trace.files.len())?;
    for (path, digest) in &trace.files {
        push_bytes(&mut out, &path_to_os_bytes(path))?;
        out.extend_from_slice(digest.as_bytes());
    }
    push_u32(&mut out, trace.inputs.len())?;
    for (path, digest) in &trace.inputs {
        push_bytes(&mut out, &path_to_os_bytes(path))?;
        push_opt_digest(&mut out, digest.as_ref());
    }
    push_u32(&mut out, trace.absents.len())?;
    for path in &trace.absents {
        push_bytes(&mut out, &path_to_os_bytes(path))?;
    }
    push_u32(&mut out, trace.envs.len())?;
    for (name, val) in &trace.envs {
        push_bytes(&mut out, name.as_bytes())?;
        push_opt_digest(&mut out, val.as_ref());
    }
    push_u32(&mut out, trace.native_libs.len())?;
    for lib in &trace.native_libs {
        push_bytes(&mut out, lib.name.as_bytes())?;
        out.extend_from_slice(&[lib.kind as u8, lib.verbatim as u8, lib.bundle as u8]);
    }
    push_u32(&mut out, trace.outputs.len())?;
    for output in &trace.outputs {
        match output {
            TracedOutput::Binary(path) => {
                out.push(0);
                push_bytes(&mut out, &path_to_os_bytes(path))?;
            }
            TracedOutput::DepInfo(path) => {
                out.push(1);
                push_bytes(&mut out, &path_to_os_bytes(path))?;
            }
            TracedOutput::Stdout => out.push(2),
        }
    }
    Ok(out)
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "trace overflow"))?;
        if end > self.buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated trace",
            ));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> io::Result<u32> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
    }

    fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let len = self.u32()? as usize;
        if len > MAX_ITEM_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "trace item too large",
            ));
        }
        self.take(len)
    }

    fn text(&mut self) -> io::Result<String> {
        std::str::from_utf8(self.bytes()?)
            .map(str::to_string)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 trace text"))
    }

    fn path(&mut self) -> io::Result<PathBuf> {
        os_bytes_to_path(self.bytes()?)
    }

    fn digest(&mut self) -> io::Result<Digest> {
        let bytes: [u8; 32] = self.take(32)?.try_into().unwrap();
        Ok(Digest::from_bytes(bytes))
    }

    fn flag(&mut self) -> io::Result<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid trace flag",
            )),
        }
    }

    fn opt_digest(&mut self) -> io::Result<Option<Digest>> {
        self.flag()?.then(|| self.digest()).transpose()
    }

    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> io::Result<T>) -> io::Result<Vec<T>> {
        let count = self.u32()? as usize;
        if count > MAX_ENTRIES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many trace entries",
            ));
        }
        (0..count).map(|_| item(self)).collect()
    }

    fn finish(&self) -> io::Result<()> {
        if self.pos != self.buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "trailing bytes in trace",
            ));
        }
        Ok(())
    }
}

#[allow(dead_code)]
pub fn decode_trace(bytes: &[u8]) -> io::Result<CompileTrace> {
    if bytes.len() as u64 > MAX_TRACE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trace exceeds size limit",
        ));
    }
    let mut cur = Cursor { buf: bytes, pos: 0 };
    if cur.take(8)? != TRACE_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad trace magic",
        ));
    }
    let trace = CompileTrace {
        files: cur.list(|c| Ok((c.path()?, c.digest()?)))?,
        inputs: cur.list(|c| Ok((c.path()?, c.opt_digest()?)))?,
        absents: cur.list(Cursor::path)?,
        envs: cur.list(|c| Ok((c.text()?, c.opt_digest()?)))?,
        native_libs: cur.list(|c| {
            let name = c.text()?;
            let kind = match c.u8()? {
                0 => NativeLibKind::Static,
                1 => NativeLibKind::Dylib,
                2 => NativeLibKind::Framework,
                3 => NativeLibKind::Default,
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid native library kind",
                    ));
                }
            };
            Ok(NativeLibSpec {
                name,
                kind,
                verbatim: c.flag()?,
                bundle: c.flag()?,
            })
        })?,
        outputs: cur.list(|c| match c.u8()? {
            0 => Ok(TracedOutput::Binary(c.path()?)),
            1 => Ok(TracedOutput::DepInfo(c.path()?)),
            2 => Ok(TracedOutput::Stdout),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid output tag",
            )),
        })?,
    };
    cur.finish()?;
    Ok(trace)
}

#[allow(dead_code)]
pub fn encode_args(args: &[String]) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(args.iter().map(|a| a.len() + 4).sum::<usize>() + 12);
    out.extend_from_slice(ARGS_MAGIC);
    push_u32(&mut out, args.len())?;
    for arg in args {
        push_bytes(&mut out, arg.as_bytes())?;
    }
    if out.len() as u64 > MAX_ARGS_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "encoded args exceed size limit",
        ));
    }
    Ok(out)
}

#[allow(dead_code)]
pub fn decode_args(bytes: &[u8]) -> io::Result<Vec<String>> {
    if bytes.len() as u64 > MAX_ARGS_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "args file exceeds size limit",
        ));
    }
    let mut cur = Cursor { buf: bytes, pos: 0 };
    if cur.take(8)? != ARGS_MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad args magic"));
    }
    let args = cur.list(Cursor::text)?;
    cur.finish()?;
    Ok(args)
}

use std::io;
use std::path::PathBuf;

use hstn_core::Digest;
use hstn_sys::{os_bytes_to_path, path_to_os_bytes};

const TRACE_MAGIC: &[u8; 8] = b"HSTNTR01";
#[allow(dead_code)]
const ARGS_MAGIC: &[u8; 8] = b"HSTNAR01";
const MAX_ENTRIES: usize = 512_000;
const MAX_ITEM_LEN: usize = 1024 * 1024;
#[allow(dead_code)]
pub const MAX_TRACE_BYTES: u64 = 64 * 1024 * 1024;
#[allow(dead_code)]
pub const MAX_ARGS_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompileTrace {
    pub files: Vec<(PathBuf, Digest)>,
    pub absents: Vec<PathBuf>,
    pub envs: Vec<(String, Option<Digest>)>,
    pub outputs: Vec<PathBuf>,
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
pub fn encode_trace(trace: &CompileTrace) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(4096);
    out.extend_from_slice(TRACE_MAGIC);
    push_u32(&mut out, trace.files.len())?;
    for (path, digest) in &trace.files {
        push_bytes(&mut out, &path_to_os_bytes(path))?;
        out.extend_from_slice(digest.as_bytes());
    }
    push_u32(&mut out, trace.absents.len())?;
    for path in &trace.absents {
        push_bytes(&mut out, &path_to_os_bytes(path))?;
    }
    push_u32(&mut out, trace.envs.len())?;
    for (name, val) in &trace.envs {
        push_bytes(&mut out, name.as_bytes())?;
        match val {
            Some(d) => {
                out.push(1);
                out.extend_from_slice(d.as_bytes());
            }
            None => out.push(0),
        }
    }
    push_u32(&mut out, trace.outputs.len())?;
    for path in &trace.outputs {
        push_bytes(&mut out, &path_to_os_bytes(path))?;
    }
    Ok(out)
}

#[allow(dead_code)]
struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

#[allow(dead_code)]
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
        let b: [u8; 4] = self.take(4)?.try_into().unwrap();
        Ok(u32::from_le_bytes(b))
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

    fn digest(&mut self) -> io::Result<Digest> {
        let b: [u8; 32] = self.take(32)?.try_into().unwrap();
        Ok(Digest::from_bytes(b))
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
    let file_count = cur.u32()? as usize;
    if file_count > MAX_ENTRIES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "too many traced files",
        ));
    }
    let mut files = Vec::with_capacity(file_count);
    for _ in 0..file_count {
        let path = os_bytes_to_path(cur.bytes()?)?;
        let digest = cur.digest()?;
        files.push((path, digest));
    }

    let absent_count = cur.u32()? as usize;
    if absent_count > MAX_ENTRIES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "too many traced absents",
        ));
    }
    let mut absents = Vec::with_capacity(absent_count);
    for _ in 0..absent_count {
        absents.push(os_bytes_to_path(cur.bytes()?)?);
    }

    let env_count = cur.u32()? as usize;
    if env_count > MAX_ENTRIES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "too many traced envs",
        ));
    }
    let mut envs = Vec::with_capacity(env_count);
    for _ in 0..env_count {
        let name = std::str::from_utf8(cur.bytes()?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 env name"))?
            .to_string();
        let val = match cur.u8()? {
            0 => None,
            1 => Some(cur.digest()?),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid env presence tag",
                ));
            }
        };
        envs.push((name, val));
    }

    let output_count = cur.u32()? as usize;
    if output_count > MAX_ENTRIES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "too many traced outputs",
        ));
    }
    let mut outputs = Vec::with_capacity(output_count);
    for _ in 0..output_count {
        outputs.push(os_bytes_to_path(cur.bytes()?)?);
    }

    if cur.pos != bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trailing bytes in trace",
        ));
    }
    Ok(CompileTrace {
        files,
        absents,
        envs,
        outputs,
    })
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
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad args magic",
        ));
    }
    let count = cur.u32()? as usize;
    if count > MAX_ENTRIES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "too many args",
        ));
    }
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        let s = std::str::from_utf8(cur.bytes()?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 arg"))?
            .to_string();
        args.push(s);
    }
    if cur.pos != bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trailing bytes in args",
        ));
    }
    Ok(args)
}

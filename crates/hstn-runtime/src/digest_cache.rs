use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use hstn_core::Digest;
use hstn_sys::{FileStamp, file_stamp, path_to_os_bytes, write_atomic};

use crate::store::hash_file_streaming;

const STAMP_RECORD_LEN: usize = 8 + 8 + 8 + 16 + 16 + 32;

#[derive(Clone, Debug)]
pub struct DigestCache {
    dir: PathBuf,
}

impl DigestCache {
    pub fn open(root: &Path) -> Self {
        Self {
            dir: root.join("stamps"),
        }
    }

    pub fn hash_file(&self, path: &Path) -> io::Result<Digest> {
        let stamp = file_stamp(path)?;
        if !stamp_cacheable(&stamp) {
            return hash_file_streaming(path);
        }
        let slot = self.slot_path(path);
        if let Ok(bytes) = fs::read(&slot)
            && let Some((cached_stamp, digest)) = decode_record(&bytes)
            && cached_stamp == stamp
        {
            return Ok(digest);
        }
        let digest = hash_file_streaming(path)?;
        if let Ok(after) = file_stamp(path)
            && after == stamp
        {
            let _ = write_atomic(&slot, &encode_record(&stamp, &digest));
        }
        Ok(digest)
    }

    pub fn seed(&self, path: &Path, digest: Digest) {
        let Ok(stamp) = file_stamp(path) else {
            return;
        };
        if !stamp_cacheable(&stamp) {
            return;
        }
        let slot = self.slot_path(path);
        let record = encode_record(&stamp, &digest);
        if fs::read(&slot).is_ok_and(|existing| existing == record) {
            return;
        }
        let _ = write_atomic(&slot, &record);
    }

    pub fn seed_if_unchanged(&self, path: &Path, before: FileStamp, digest: Digest) {
        if !stamp_cacheable(&before) {
            return;
        }
        let Ok(after) = file_stamp(path) else {
            return;
        };
        if after != before {
            return;
        }
        let slot = self.slot_path(path);
        let record = encode_record(&after, &digest);
        if fs::read(&slot).is_ok_and(|existing| existing == record) {
            return;
        }
        let _ = write_atomic(&slot, &record);
    }

    fn slot_path(&self, path: &Path) -> PathBuf {
        let key = Digest::hash_bytes(&path_to_os_bytes(path)).to_hex();
        self.dir.join(&key[..2]).join(format!("{key}.stamp"))
    }
}

fn stamp_cacheable(stamp: &FileStamp) -> bool {
    !stamp.coarse_time && stamp.ctime_ns != 0 && stamp.ino != 0
}

fn encode_record(stamp: &FileStamp, digest: &Digest) -> [u8; STAMP_RECORD_LEN] {
    let mut buf = [0u8; STAMP_RECORD_LEN];
    buf[0..8].copy_from_slice(&stamp.dev.to_le_bytes());
    buf[8..16].copy_from_slice(&stamp.ino.to_le_bytes());
    buf[16..24].copy_from_slice(&stamp.size.to_le_bytes());
    buf[24..40].copy_from_slice(&stamp.mtime_ns.to_le_bytes());
    buf[40..56].copy_from_slice(&stamp.ctime_ns.to_le_bytes());
    buf[56..88].copy_from_slice(digest.as_bytes());
    buf
}

fn decode_record(bytes: &[u8]) -> Option<(FileStamp, Digest)> {
    if bytes.len() != STAMP_RECORD_LEN {
        return None;
    }
    let dev = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
    let ino = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    let size = u64::from_le_bytes(bytes[16..24].try_into().ok()?);
    let mtime_ns = u128::from_le_bytes(bytes[24..40].try_into().ok()?);
    let ctime_ns = u128::from_le_bytes(bytes[40..56].try_into().ok()?);
    let digest_bytes: [u8; 32] = bytes[56..88].try_into().ok()?;
    Some((
        FileStamp {
            dev,
            ino,
            size,
            mtime_ns,
            ctime_ns,
            coarse_time: false,
        },
        Digest::from_bytes(digest_bytes),
    ))
}

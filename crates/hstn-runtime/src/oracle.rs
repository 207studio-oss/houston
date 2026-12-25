use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use hstn_core::{CanonicalHasher, Digest, InputOracle, RPath, Root};
use hstn_sys::{os_bytes_to_path, path_to_os_bytes, walk_regular_files};

use crate::digest_cache::DigestCache;
use crate::store::{CasStore, hash_file_streaming};

#[derive(Clone, Debug, Default)]
pub struct RootBindings {
    roots: BTreeMap<Root, PathBuf>,
    virtual_ws_root: Option<Vec<u8>>,
}

impl RootBindings {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_root(mut self, root: Root, path: impl Into<PathBuf>) -> Self {
        self.roots.insert(root, path.into());
        self
    }

    pub fn with_virtual_ws_root(mut self, virtual_bytes: impl Into<Vec<u8>>) -> Self {
        self.virtual_ws_root = Some(virtual_bytes.into());
        self
    }

    pub fn has_virtual_ws_root(&self) -> bool {
        self.virtual_ws_root.is_some()
    }

    pub fn normalize_env_digest(&self, name: &str, value: &Path) -> Digest {
        if self.virtual_ws_root.is_some()
            && name == "OUT_DIR"
            && let Some(target) = self.get(Root::Target)
        {
            if let Ok(rel) = value.strip_prefix(target) {
                let mut h = CanonicalHasher::new("hstn.virt_out_dir.v1");
                h.bytes(&path_to_os_bytes(rel));
                return h.finalize();
            }
            if let (Ok(c_val), Ok(c_tgt)) = (fs::canonicalize(value), fs::canonicalize(target))
                && let Ok(rel) = c_val.strip_prefix(&c_tgt)
            {
                let mut h = CanonicalHasher::new("hstn.virt_out_dir.v1");
                h.bytes(&path_to_os_bytes(rel));
                return h.finalize();
            }
        }
        Digest::hash_bytes(&path_to_os_bytes(value))
    }

    pub fn get(&self, root: Root) -> Option<&Path> {
        self.roots.get(&root).map(PathBuf::as_path)
    }

    pub fn resolve(&self, rpath: &RPath) -> io::Result<PathBuf> {
        let base = self.roots.get(&rpath.root()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("unbound symbolic root {:?}", rpath.root()),
            )
        })?;
        if rpath.rel_bytes().is_empty() {
            return Ok(base.clone());
        }
        let rel = os_bytes_to_path(rpath.rel_bytes())?;
        Ok(base.join(rel))
    }

    pub fn root_value_digest(&self, root: Root) -> Option<Digest> {
        if root == Root::Ws
            && let Some(virt) = &self.virtual_ws_root
        {
            return Some(Digest::hash_bytes(virt));
        }
        let path = self.roots.get(&root)?;
        Some(Digest::hash_bytes(&path_to_os_bytes(path)))
    }
}

pub struct FsOracle<'a> {
    bindings: RootBindings,
    store: &'a CasStore,
    digest_cache: Option<&'a DigestCache>,
}

impl<'a> FsOracle<'a> {
    pub fn new(bindings: RootBindings, store: &'a CasStore) -> Self {
        Self {
            bindings,
            store,
            digest_cache: None,
        }
    }

    pub fn with_digest_cache(mut self, cache: &'a DigestCache) -> Self {
        self.digest_cache = Some(cache);
        self
    }

    pub fn bindings(&self) -> &RootBindings {
        &self.bindings
    }
}

impl InputOracle for FsOracle<'_> {
    fn read_file(&self, path: &RPath) -> Option<Digest> {
        let abs = self.bindings.resolve(path).ok()?;
        match self.digest_cache {
            Some(cache) => cache.hash_file(&abs).ok(),
            None => hash_file_streaming(&abs).ok(),
        }
    }

    fn exists(&self, path: &RPath) -> bool {
        self.bindings
            .resolve(path)
            .is_ok_and(|abs| fs::symlink_metadata(&abs).is_ok())
    }

    fn env_digest(&self, name: &str) -> Option<Digest> {
        let value = std::env::var_os(name)?;
        Some(self.bindings.normalize_env_digest(name, Path::new(&value)))
    }

    fn root_value_digest(&self, root: Root) -> Option<Digest> {
        self.bindings.root_value_digest(root)
    }

    fn has_blob(&self, digest: &Digest) -> bool {
        match self.digest_cache {
            Some(cache) => cache
                .hash_file(&self.store.blob_path(digest))
                .is_ok_and(|actual| actual == *digest),
            None => self.store.verify_blob(digest),
        }
    }
}

pub fn hash_tree(root: &Path) -> io::Result<Digest> {
    let mut entries = walk_regular_files(root, &|_| false)?
        .into_iter()
        .map(|abs| {
            let rel = abs.strip_prefix(root).map_err(io::Error::other)?;
            Ok((path_to_os_bytes(rel), abs))
        })
        .collect::<io::Result<Vec<(Vec<u8>, PathBuf)>>>()?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = CanonicalHasher::new("hstn-tree-1");
    hasher.u64(entries.len() as u64);
    for (rel_bytes, abs) in entries {
        let file_digest = hash_file_streaming(&abs)?;
        hasher.bytes(&rel_bytes).digest(&file_digest);
    }
    Ok(hasher.finalize())
}

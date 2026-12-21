use std::collections::BTreeSet;
use std::env::consts::EXE_SUFFIX;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::SystemTime;

use hstn_core::{CanonicalHasher, Digest};
use hstn_runtime::{CasStore, DigestCache, RemoteCas, hash_file_streaming, hash_tree};
use hstn_sys::{
    FileLock, host_profile, install_new_inode_atomic, is_executable_file, path_to_os_bytes,
    unique_staging_path, write_atomic,
};
use serde_json::{Value, json};

const KEY_VERSION: &str = "hstn.buildscript.v2";
const REAL_TAG: &str = ".hstn-real";

const KEYED_ENV: &[&str] = &[
    "TARGET",
    "HOST",
    "PROFILE",
    "OPT_LEVEL",
    "DEBUG",
    "NUM_JOBS",
    "RUSTC",
    "RUSTDOC",
    "RUSTC_LINKER",
    "OUT_DIR",
];

const TOOLCHAIN_ENV: &[&str] = &[
    "CC",
    "CXX",
    "CFLAGS",
    "CXXFLAGS",
    "LDFLAGS",
    "AR",
    "SDKROOT",
    "DEVELOPER_DIR",
    "MACOSX_DEPLOYMENT_TARGET",
    "PKG_CONFIG_PATH",
];

const CARGO_PREFIXES: &[&str] = &[
    "CARGO_FEATURE_",
    "CARGO_CFG_",
    "CARGO_PKG_",
    "CARGO_MANIFEST_",
];

const CARGO_EXACT: &[&str] = &["CARGO", "CARGO_ENCODED_RUSTFLAGS", "CARGO_PRIMARY_PACKAGE"];

pub fn real_path_for(exe: &Path) -> PathBuf {
    let name = exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("build_script");
    let stem = name.strip_suffix(EXE_SUFFIX).unwrap_or(name);
    let real_name = format!("{stem}{REAL_TAG}{EXE_SUFFIX}");
    match exe.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(real_name),
        _ => PathBuf::from(real_name),
    }
}

pub fn find_real_executable(argv0: &Path) -> Option<PathBuf> {
    let direct = real_path_for(argv0);
    if direct.is_file() {
        return Some(direct);
    }
    if let Ok(cur) = std::env::current_exe() {
        let cur_direct = real_path_for(&cur);
        if cur_direct.is_file() {
            return Some(cur_direct);
        }
    }
    let dir = argv0.parent().filter(|p| !p.as_os_str().is_empty())?;
    let mut matches = fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| s.contains(REAL_TAG))
        });
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

pub fn is_trampoline_invocation(argv0: &Path) -> bool {
    let name = argv0
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if name.starts_with("build_script_") || name.starts_with("build-script-") {
        return find_real_executable(argv0).is_some();
    }
    real_path_for(argv0).is_file()
}

pub fn install_trampoline(exe: &Path) -> io::Result<()> {
    if !exe.is_file() {
        return Ok(());
    }
    let me = std::env::current_exe()?;
    let real = real_path_for(exe);
    if hash_file_streaming(exe)? == hash_file_streaming(&me)? && real.is_file() {
        return Ok(());
    }
    let parent = exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let staged = unique_staging_path(parent);
    if let Err(err) = install_new_inode_atomic(&me, &staged, true) {
        let _ = fs::remove_file(&staged);
        return Err(err);
    }
    if real.is_file() {
        let _ = fs::remove_file(&real);
    }
    if let Err(err) = fs::rename(exe, &real) {
        let _ = fs::remove_file(&staged);
        return Err(err);
    }
    if let Err(err) = fs::rename(&staged, exe) {
        let _ = fs::rename(&real, exe);
        let _ = fs::remove_file(&staged);
        return Err(err);
    }
    Ok(())
}

fn log_script_event(kind: &str, pkg: &str) {
    if let Some(path) = std::env::var_os("HSTN_RUN_LOG")
        && !path.is_empty()
        && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path)
    {
        let line = format!("{kind} {pkg}\n");
        let _ = f.write_all(line.as_bytes());
    }
}

fn set_by_cargo(var: &str) -> bool {
    CARGO_EXACT.contains(&var) || CARGO_PREFIXES.iter().any(|p| var.starts_with(p))
}

fn is_toolchain_env(var: &str) -> bool {
    let bare = var
        .strip_prefix("TARGET_")
        .or_else(|| var.strip_prefix("HOST_"))
        .unwrap_or(var);
    TOOLCHAIN_ENV.iter().any(|t| {
        bare.strip_prefix(t)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('_'))
    })
}

fn cargo_home() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|h| PathBuf::from(h).join(".cargo"))
        })
}

fn find_target_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|a| a.join("CACHEDIR.TAG").is_file())
        .map(Path::to_path_buf)
}

fn is_vcs_or_target(dir: &Path) -> bool {
    dir.file_name().is_some_and(|n| n == ".git") || dir.join("CACHEDIR.TAG").is_file()
}

fn walk_files(dir: &Path, skip_vcs_and_targets: bool, out: &mut Vec<PathBuf>) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() {
            if skip_vcs_and_targets && is_vcs_or_target(&path) {
                continue;
            }
            walk_files(&path, skip_vcs_and_targets, out)?;
        } else if kind.is_symlink() {
            return Err(io::Error::other("symlink in hashed tree"));
        } else {
            out.push(path);
        }
    }
    Ok(())
}

fn hash_pkg_tree(root: &Path) -> io::Result<Digest> {
    let mut files = Vec::new();
    walk_files(root, true, &mut files)?;
    let mut h = CanonicalHasher::new("hstn.bs_tree.v1");
    h.u64(files.len() as u64);
    for f in files {
        let rel = f.strip_prefix(root).unwrap_or(&f);
        let d = hash_file_streaming(&f)?;
        h.bytes(&path_to_os_bytes(rel)).digest(&d);
    }
    Ok(h.finalize())
}

fn hash_watch_path(path: &Path) -> io::Result<String> {
    match fs::metadata(path) {
        Ok(m) if m.is_dir() => Ok(format!("dir:{}", hash_tree(path)?.to_hex())),
        Ok(_) => Ok(hash_file_streaming(path)?.to_hex()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok("missing".to_string()),
        Err(e) => Err(e),
    }
}

fn strip_verbatim(s: &str) -> Option<String> {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        Some(format!(r"\\{rest}"))
    } else {
        s.strip_prefix(r"\\?\").map(String::from)
    }
}

fn push_unique_pair(pairs: &mut Vec<(String, &'static str)>, s: String, tok: &'static str) {
    if s.len() > 1 && !pairs.iter().any(|(existing, _)| existing == &s) {
        pairs.push((s, tok));
    }
}

fn push_unique_needle(needles: &mut Vec<(&'static str, Vec<u8>)>, tok: &'static str, b: Vec<u8>) {
    if b.len() > 1
        && !needles
            .iter()
            .any(|(existing_tok, existing)| *existing_tok == tok && existing == &b)
    {
        needles.push((tok, b));
    }
}

struct RootMap {
    primary: Vec<(&'static str, String)>,
    pairs: Vec<(String, &'static str)>,
    baked_needles: Vec<(&'static str, Vec<u8>)>,
    pkg: PathBuf,
}

impl RootMap {
    fn new(pkg: PathBuf, out_dir: PathBuf, target: PathBuf, cargo: PathBuf) -> Self {
        let mut primary: Vec<(&'static str, String)> = Vec::new();
        let mut pairs: Vec<(String, &'static str)> = Vec::new();
        let mut baked_needles: Vec<(&'static str, Vec<u8>)> = Vec::new();
        for (p, tok) in [
            (&out_dir, "$HSTN_BS_OUT"),
            (&target, "$HSTN_BS_TARGET"),
            (&pkg, "$HSTN_BS_PKG"),
            (&cargo, "$HSTN_BS_CARGO"),
        ] {
            let mut variants: Vec<String> = Vec::new();
            if let Some(s) = p.to_str().map(|s| s.trim_end_matches(['/', '\\']))
                && s.len() > 1
            {
                let clean = strip_verbatim(s).unwrap_or_else(|| s.to_string());
                primary.push((tok, clean.clone()));
                variants.push(s.to_string());
                if clean != s {
                    variants.push(clean);
                }
            }
            if let Ok(c) = fs::canonicalize(p)
                && let Some(cs) = c.to_str().map(|s| s.trim_end_matches(['/', '\\']))
                && cs.len() > 1
            {
                variants.push(cs.to_string());
                if let Some(stripped) = strip_verbatim(cs) {
                    variants.push(stripped);
                }
            }
            for v in variants {
                if v.contains('\\') {
                    let fwd = v.replace('\\', "/");
                    let esc = v.replace('\\', r"\\");
                    push_unique_pair(&mut pairs, fwd.clone(), tok);
                    push_unique_needle(&mut baked_needles, tok, fwd.into_bytes());
                    push_unique_needle(&mut baked_needles, tok, esc.into_bytes());
                }
                push_unique_pair(&mut pairs, v.clone(), tok);
                push_unique_needle(&mut baked_needles, tok, v.into_bytes());
            }
        }
        pairs.sort_by_key(|(s, _)| std::cmp::Reverse(s.len()));
        Self {
            primary,
            pairs,
            baked_needles,
            pkg,
        }
    }

    fn normalize(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (root, tok) in &self.pairs {
            out = out.replace(root, tok);
        }
        out
    }

    fn restore(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (tok, root) in &self.primary {
            out = out.replace(tok, root);
        }
        out
    }

    fn resolve(&self, raw: &str) -> PathBuf {
        let restored = self.restore(raw);
        let p = PathBuf::from(&restored);
        if p.is_absolute() {
            p
        } else {
            self.pkg.join(p)
        }
    }

    fn root_for(&self, tok: &str) -> Option<&str> {
        self.primary
            .iter()
            .find(|(t, _)| *t == tok)
            .map(|(_, s)| s.as_str())
    }

    #[cfg(test)]
    fn baked_tokens(&self, bytes: &[u8]) -> Vec<&'static str> {
        let mut out = Vec::new();
        for (tok, needle) in &self.baked_needles {
            if !out.contains(tok) && memchr::memmem::find(bytes, needle).is_some() {
                out.push(*tok);
            }
        }
        out
    }
}

struct BuildScriptRun {
    real: PathBuf,
    args: Vec<OsString>,
    out_dir: PathBuf,
    manifest: PathBuf,
    pkg_name: String,
    path_package: bool,
    roots: RootMap,
}

impl BuildScriptRun {
    fn from_env(argv0: &Path, args: Vec<OsString>) -> Option<Self> {
        let real = find_real_executable(argv0)?;
        let out_dir = PathBuf::from(std::env::var_os("OUT_DIR")?);
        let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR")?);
        let cargo = cargo_home()?;
        let target = find_target_root(&out_dir)?;
        let pkg_name = std::env::var("CARGO_PKG_NAME").unwrap_or_else(|_| "build_script".into());
        let path_package = !manifest.starts_with(&cargo);
        let roots = RootMap::new(manifest.clone(), out_dir.clone(), target, cargo);
        Some(Self {
            real,
            args,
            out_dir,
            manifest,
            pkg_name,
            path_package,
            roots,
        })
    }

    fn key(&self, bundle: Digest, digest_cache: &DigestCache) -> io::Result<String> {
        let mut h = CanonicalHasher::new(KEY_VERSION);
        h.digest(&bundle);
        let real_digest = digest_cache.hash_file(&self.real)?;
        h.digest(&real_digest);
        let profile = host_profile();
        h.str(profile.os).str(profile.arch);
        h.u64(self.args.len() as u64);
        for a in &self.args {
            h.str(&self.roots.normalize(&a.to_string_lossy()));
        }
        let identity = if let Some(cargo) = cargo_home()
            && let Ok(rel) = self.manifest.strip_prefix(&cargo)
        {
            format!("registry:{}", rel.display())
        } else {
            "path".to_string()
        };
        h.str(&identity);

        let mut vars: Vec<(String, String)> = std::env::vars()
            .filter(|(k, _)| {
                set_by_cargo(k)
                    || k.starts_with("DEP_")
                    || KEYED_ENV.contains(&k.as_str())
                    || is_toolchain_env(k)
            })
            .collect();
        vars.sort();
        h.u64(vars.len() as u64);
        for (k, v) in vars {
            h.str(&k);
            if k == "RUSTC" {
                h.str("$HSTN_RUSTC");
                continue;
            }
            h.str(&self.roots.normalize(&v));
        }
        Ok(h.finalize().to_hex())
    }

    fn scan(&self) -> io::Result<Value> {
        if self.path_package {
            Ok(Value::String(hash_pkg_tree(&self.manifest)?.to_hex()))
        } else {
            Ok(Value::Null)
        }
    }

    fn matches(&self, entry: &Value) -> bool {
        let env_ok = entry["env"].as_array().is_some_and(|vars| {
            vars.iter().all(|v| {
                let name = v[0].as_str().unwrap_or_default();
                match (std::env::var(name), &v[1]) {
                    (Ok(cur), Value::String(want)) => self.roots.normalize(&cur) == *want,
                    (Err(std::env::VarError::NotPresent), Value::Null) => true,
                    _ => false,
                }
            })
        });
        if !env_ok {
            return false;
        }
        let pinned_ok = entry["pinned"].as_array().is_some_and(|pins| {
            pins.iter().all(|pin| {
                let tok = pin[0].as_str().unwrap_or_default();
                let want = pin[1].as_str();
                self.roots.root_for(tok) == want
            })
        });
        if !pinned_ok {
            return false;
        }
        let files_ok = entry["files"].as_array().is_some_and(|files| {
            files.iter().all(|f| {
                let raw = f[0].as_str().unwrap_or_default();
                let want = f[1].as_str();
                let abs = self.roots.resolve(raw);
                hash_watch_path(&abs).is_ok_and(|got| Some(got.as_str()) == want)
            })
        });
        if !files_ok {
            return false;
        }
        self.scan().is_ok_and(|s| s == entry["scan"])
    }

    fn replay(&self, store: &CasStore, result_hex: &str) -> io::Result<()> {
        let result_digest = Digest::from_hex(result_hex)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let raw = store.read_blob(&result_digest)?;
        let doc: Value = serde_json::from_slice(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let out_items = doc["out"]
            .as_array()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing out"))?;

        struct PlannedBsOut {
            dest: PathBuf,
            blob: Digest,
            executable: bool,
        }
        let mut planned: Vec<PlannedBsOut> = Vec::with_capacity(out_items.len());
        for item in out_items {
            let rel = item["rel"]
                .as_str()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing out rel"))?;
            if rel.is_empty()
                || rel.contains('\0')
                || rel.starts_with('/')
                || rel.starts_with('\\')
                || Path::new(rel)
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::RootDir | std::path::Component::Prefix(_)))
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unsafe build-script output path",
                ));
            }
            let blob_hex = item["blob"].as_str().unwrap_or_default();
            let blob = Digest::from_hex(blob_hex)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if !store.verify_blob(&blob) {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "corrupt blob"));
            }
            let executable = item["executable"].as_bool().unwrap_or(false);
            let dest = self.out_dir.join(rel);
            planned.push(PlannedBsOut {
                dest,
                blob,
                executable,
            });
        }
        for out in planned {
            install_new_inode_atomic(&store.blob_path(&out.blob), &out.dest, out.executable)?;
        }

        let stdout = self
            .roots
            .restore(doc["stdout"].as_str().unwrap_or_default());
        let stderr = self
            .roots
            .restore(doc["stderr"].as_str().unwrap_or_default());
        io::stdout().write_all(stdout.as_bytes())?;
        io::stderr().write_all(stderr.as_bytes())?;
        Ok(())
    }

    fn ingest(
        &self,
        store: &CasStore,
        key: &str,
        started: SystemTime,
        stdout: &str,
        stderr: &str,
    ) -> io::Result<Option<(Vec<u8>, Vec<Digest>)>> {
        let mut files = Vec::new();
        let mut env = Vec::new();
        for line in stdout.lines() {
            let Some(directive) = line
                .strip_prefix("cargo::")
                .or_else(|| line.strip_prefix("cargo:"))
            else {
                continue;
            };
            if let Some(p) = directive.strip_prefix("rerun-if-changed=") {
                let abs = self.roots.resolve(p);
                if fs::metadata(&abs)
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| t >= started)
                {
                    return Err(io::Error::other("input modified during script run"));
                }
                files.push(json!([self.roots.normalize(p), hash_watch_path(&abs)?]));
            } else if let Some(name) = directive.strip_prefix("rerun-if-env-changed=") {
                match std::env::var(name) {
                    Ok(v) => env.push(json!([name, self.roots.normalize(&v)])),
                    Err(std::env::VarError::NotPresent) => env.push(json!([name, null])),
                    Err(e) => return Err(io::Error::other(e)),
                }
            }
        }

        let mut produced = Vec::new();
        if self.out_dir.is_dir() {
            walk_files(&self.out_dir, false, &mut produced)?;
        }
        let mut out_items = Vec::with_capacity(produced.len());
        let mut required_blobs: Vec<Digest> = Vec::with_capacity(produced.len() + 1);
        let mut baked: BTreeSet<&'static str> = BTreeSet::new();
        for p in produced {
            let (blob, tokens) = store.put_file_and_scan(&p, &self.roots.baked_needles)?;
            for tok in tokens {
                baked.insert(tok);
            }
            required_blobs.push(blob);
            let executable = is_executable_file(&p);
            let rel = p.strip_prefix(&self.out_dir).map_err(io::Error::other)?;
            let rel_str = rel
                .to_str()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 out file"))?;
            out_items.push(json!({
                "rel": rel_str,
                "blob": blob.to_hex(),
                "executable": executable,
            }));
        }

        let result_doc = json!({
            "out": out_items,
            "stdout": self.roots.normalize(stdout),
            "stderr": self.roots.normalize(stderr),
        });
        let result_bytes = serde_json::to_vec(&result_doc)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let result_digest = store.put_bytes(&result_bytes)?;
        required_blobs.push(result_digest);

        let pinned: Vec<Value> = baked
            .into_iter()
            .filter_map(|tok| self.roots.root_for(tok).map(|r| json!([tok, r])))
            .collect();
        let is_portable = pinned.is_empty();
        let entry = json!({
            "files": files,
            "env": env,
            "scan": self.scan()?,
            "pinned": pinned,
            "result": result_digest.to_hex(),
        });
        let entry_bytes = serde_json::to_vec(&entry)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let entry_id = Digest::hash_bytes(&entry_bytes).to_hex();
        let entry_path = bs_key_dir(store, key).join(format!("{entry_id}.json"));
        write_atomic(&entry_path, &entry_bytes)?;
        if is_portable {
            Ok(Some((entry_bytes, required_blobs)))
        } else {
            Ok(None)
        }
    }
}

fn bs_key_dir(store: &CasStore, key: &str) -> PathBuf {
    store
        .root()
        .join("buildscripts")
        .join(&key[..2])
        .join(key)
}

fn bs_lock_path(store: &CasStore, key: &str) -> PathBuf {
    store
        .root()
        .join("probes")
        .join("bs")
        .join(&key[..2])
        .join(format!("{key}.lock"))
}

fn load_bs_entries(store: &CasStore, key: &str) -> Vec<Value> {
    let dir = bs_key_dir(store, key);
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(bytes) = fs::read(&path)
            && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
        {
            out.push(val);
        }
    }
    out
}

fn try_replay_bs(run: &BuildScriptRun, store: &CasStore, key: &str) -> bool {
    let _gc = store.shared_gc_lease().ok();
    for entry in load_bs_entries(store, key) {
        if run.matches(&entry)
            && let Some(res_hex) = entry["result"].as_str()
            && run.replay(store, res_hex).is_ok()
        {
            return true;
        }
    }
    false
}

fn try_remote_replay_bs(
    run: &BuildScriptRun,
    store: &CasStore,
    remote: &RemoteCas,
    key: &str,
) -> bool {
    let Ok(_gc) = store.shared_gc_lease() else {
        return false;
    };
    for (entry_digest, entry_bytes) in remote.pull_script_candidates(key) {
        let Ok(entry) = serde_json::from_slice::<Value>(&entry_bytes) else {
            continue;
        };
        if !run.matches(&entry) {
            continue;
        }
        let Some(res_hex) = entry["result"].as_str() else {
            continue;
        };
        let Ok(res_digest) = Digest::from_hex(res_hex) else {
            continue;
        };
        if !remote.fetch_blobs_into_store(store, &[res_digest]) {
            continue;
        }
        let Ok(res_raw) = store.read_blob(&res_digest) else {
            continue;
        };
        let Ok(res_doc) = serde_json::from_slice::<Value>(&res_raw) else {
            continue;
        };
        let Some(out_items) = res_doc["out"].as_array() else {
            continue;
        };
        let mut out_digests = Vec::with_capacity(out_items.len());
        let mut valid_digests = true;
        for item in out_items {
            if let Some(hex) = item["blob"].as_str()
                && let Ok(d) = Digest::from_hex(hex)
            {
                out_digests.push(d);
            } else {
                valid_digests = false;
                break;
            }
        }
        if !valid_digests || !remote.fetch_blobs_into_store(store, &out_digests) {
            continue;
        }
        if run.replay(store, res_hex).is_ok() {
            let entry_path = bs_key_dir(store, key).join(format!("{}.json", entry_digest.to_hex()));
            let _ = write_atomic(&entry_path, &entry_bytes);
            return true;
        }
    }
    false
}

fn tee(mut from: impl Read, mut to: impl Write) -> io::Result<String> {
    let mut reader = BufReader::new(&mut from);
    let mut line = Vec::new();
    let mut all = Vec::new();
    while reader.read_until(b'\n', &mut line)? > 0 {
        to.write_all(&line)?;
        to.flush()?;
        all.extend_from_slice(&line);
        line.clear();
    }
    String::from_utf8(all).map_err(io::Error::other)
}

fn run_real_passthrough(real: &Path, args: &[OsString]) -> ExitCode {
    match Command::new(real).args(args).status() {
        Ok(status) => ExitCode::from(status.code().unwrap_or(1) as u8),
        Err(err) => {
            eprintln!("hstn: failed to execute build script {}: {err}", real.display());
            ExitCode::from(127)
        }
    }
}

pub fn run_trampoline(argv0: &Path, args: Vec<OsString>, home: PathBuf, bundle: Digest) -> ExitCode {
    if std::env::var_os("HSTN_NO_REUSE").is_some_and(|v| v == "1") {
        let Some(real) = find_real_executable(argv0) else {
            eprintln!("hstn: missing real build script next to {}", argv0.display());
            return ExitCode::from(127);
        };
        return run_real_passthrough(&real, &args);
    }

    let Some(run) = BuildScriptRun::from_env(argv0, args.clone()) else {
        let Some(real) = find_real_executable(argv0) else {
            eprintln!("hstn: missing real build script next to {}", argv0.display());
            return ExitCode::from(127);
        };
        return run_real_passthrough(&real, &args);
    };

    let Ok(store) = CasStore::open(home.clone()) else {
        log_script_event("script-miss", &run.pkg_name);
        return run_real_passthrough(&run.real, &run.args);
    };
    let digest_cache = DigestCache::open(&home);
    let Ok(key) = run.key(bundle, &digest_cache) else {
        log_script_event("script-miss", &run.pkg_name);
        return run_real_passthrough(&run.real, &run.args);
    };

    if try_replay_bs(&run, &store, &key) {
        log_script_event("script-hit", &run.pkg_name);
        return ExitCode::SUCCESS;
    }

    let lock = FileLock::acquire_exclusive(&bs_lock_path(&store, &key)).ok();
    if try_replay_bs(&run, &store, &key) {
        log_script_event("script-hit", &run.pkg_name);
        return ExitCode::SUCCESS;
    }

    let remote = RemoteCas::from_env(&home);
    if let Some(remote_cas) = remote.as_ref()
        && try_remote_replay_bs(&run, &store, remote_cas, &key)
    {
        log_script_event("script-hit", &run.pkg_name);
        return ExitCode::SUCCESS;
    }

    let started = SystemTime::now();
    let mut child = match Command::new(&run.real)
        .args(&run.args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            eprintln!("hstn: build script spawn failed: {err}");
            return ExitCode::from(127);
        }
    };
    let err_pipe = child.stderr.take().unwrap();
    let out_pipe = child.stdout.take().unwrap();
    let err_thread = std::thread::spawn(move || tee(err_pipe, io::stderr()));
    let out = tee(out_pipe, io::stdout());
    let err = err_thread
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("stderr thread panicked")));
    let status = match child.wait() {
        Ok(s) => s,
        Err(err) => {
            eprintln!("hstn: build script wait failed: {err}");
            return ExitCode::from(127);
        }
    };
    log_script_event("script-miss", &run.pkg_name);
    let mut push_payload: Option<(Vec<u8>, Vec<Digest>)> = None;
    if status.success()
        && let (Ok(out_s), Ok(err_s)) = (&out, &err)
    {
        push_payload = store
            .shared_gc_lease()
            .and_then(|_gc| run.ingest(&store, &key, started, out_s, err_s))
            .ok()
            .flatten();
    }
    drop(lock);
    if let (Some(remote_cas), Some((entry_bytes, required_blobs))) =
        (remote.as_ref(), push_payload.as_ref())
    {
        let _ = remote_cas.push_script_entry(&store, &key, entry_bytes, required_blobs);
    }
    ExitCode::from(status.code().unwrap_or(1) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_map_detects_windows_escaped_mixed_and_verbatim_baked_paths() {
        let pkg = PathBuf::from(r"D:\work\WS~1\pkg_a");
        let target = PathBuf::from(r"D:\work\WS~1\target-a");
        let out_dir = PathBuf::from(r"D:\work\WS~1\target-a\debug\build\bs_taint/28a2cccb993d10d8\out");
        let cargo = PathBuf::from(r"D:\work\cargo");
        let roots = RootMap::new(pkg, out_dir.clone(), target.clone(), cargo);

        let rust_escaped = format!("pub const BAKED: &str = {:?};\n", out_dir.to_str().unwrap());
        let tokens = roots.baked_tokens(rust_escaped.as_bytes());
        assert!(tokens.contains(&"$HSTN_BS_OUT"), "missing OUT token: {tokens:?}");
        assert!(tokens.contains(&"$HSTN_BS_TARGET"), "missing TARGET token: {tokens:?}");

        let fwd_slash = r#"const P: &str = "D:/work/WS~1/target-a/debug/build/bs_taint";"#;
        assert!(roots.baked_tokens(fwd_slash.as_bytes()).contains(&"$HSTN_BS_TARGET"));
        assert_eq!(roots.root_for("$HSTN_BS_TARGET"), target.to_str());
        assert_eq!(
            roots.restore("cargo:rustc-link-search=native=$HSTN_BS_OUT"),
            format!("cargo:rustc-link-search=native={}", out_dir.to_str().unwrap())
        );

        let verbatim = RootMap::new(
            PathBuf::from(r"\\?\D:\work\longname\pkg"),
            PathBuf::from(r"\\?\D:\work\longname\target-a\out"),
            PathBuf::from(r"\\?\D:\work\longname\target-a"),
            PathBuf::from(r"\\?\D:\work\cargo"),
        );
        let stripped_escaped = r#"pub const P: &str = "D:\\work\\longname\\target-a\\out";"#;
        assert!(
            verbatim
                .baked_tokens(stripped_escaped.as_bytes())
                .contains(&"$HSTN_BS_TARGET")
        );
        assert_eq!(verbatim.root_for("$HSTN_BS_TARGET"), Some(r"D:\work\longname\target-a"));
    }
}

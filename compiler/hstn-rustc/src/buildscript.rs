use std::collections::BTreeSet;
use std::env::consts::EXE_SUFFIX;
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use hstn_core::{CanonicalHasher, Digest};
use hstn_runtime::{
    CasStore, DigestCache, RemoteCas, RunEvent, ScriptEntry, ScriptKey, ScriptOutput, ScriptResult,
    WatchDigest, cargo_home, hash_file_streaming, hash_tree,
};
use hstn_sys::{
    FileLock, host_profile, install_new_inode_atomic, is_executable_file, path_to_os_bytes,
    unique_staging_path, walk_regular_files,
};

use crate::freshness::{changed_since, start_marker};
use crate::paths::{find_target_root, strip_verbatim};
use crate::settings::Settings;
use crate::tools::hash_c_toolchain;
use crate::{EXIT_FAILURE, EXIT_SUCCESS, child_exit_code};

const KEY_VERSION: &str = "hstn.buildscript.v3";
const REAL_TAG: &str = ".hstn-real";
const EXIT_NOT_EXECUTED: i32 = 127;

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

fn is_vcs_or_target(dir: &Path) -> bool {
    dir.file_name().is_some_and(|n| n == ".git") || dir.join("CACHEDIR.TAG").is_file()
}

fn hash_pkg_tree(root: &Path) -> io::Result<Digest> {
    let files = walk_regular_files(root, &is_vcs_or_target)?;
    let mut h = CanonicalHasher::new("hstn.bs_tree.v1");
    h.u64(files.len() as u64);
    for f in files {
        let rel = f.strip_prefix(root).unwrap_or(&f);
        let d = hash_file_streaming(&f)?;
        h.bytes(&path_to_os_bytes(rel)).digest(&d);
    }
    Ok(h.finalize())
}

fn hash_watch_path(path: &Path) -> io::Result<WatchDigest> {
    match fs::metadata(path) {
        Ok(m) if m.is_dir() => Ok(WatchDigest::Dir(hash_tree(path)?)),
        Ok(_) => Ok(WatchDigest::File(hash_file_streaming(path)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(WatchDigest::Missing),
        Err(e) => Err(e),
    }
}

fn ensure_untouched(
    path: &Path,
    marker: SystemTime,
    skip: &dyn Fn(&Path) -> bool,
) -> io::Result<()> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if changed_since(&meta, marker)? {
        return Err(io::Error::other(format!(
            "input modified during script run: {}",
            path.display()
        )));
    }
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            let child = entry?.path();
            if !(child.is_dir() && skip(&child)) {
                ensure_untouched(&child, marker, skip)?;
            }
        }
    }
    Ok(())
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
        if p.is_absolute() { p } else { self.pkg.join(p) }
    }

    fn root_for(&self, tok: &str) -> Option<&str> {
        self.primary
            .iter()
            .find(|(t, _)| *t == tok)
            .map(|(_, s)| s.as_str())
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
        let cargo = cargo_home().ok()?;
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

    fn key(&self, bundle: Digest, digest_cache: &DigestCache) -> io::Result<ScriptKey> {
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
        let identity = if let Ok(cargo) = cargo_home()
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
        hash_c_toolchain(&mut h, &self.manifest, digest_cache).map_err(io::Error::other)?;
        Ok(ScriptKey(h.finalize()))
    }

    fn scan(&self) -> io::Result<Option<Digest>> {
        if self.path_package {
            hash_pkg_tree(&self.manifest).map(Some)
        } else {
            Ok(None)
        }
    }

    fn matches(&self, entry: &ScriptEntry) -> bool {
        entry
            .env
            .iter()
            .all(|(name, want)| match (std::env::var(name), want) {
                (Ok(cur), Some(want)) => self.roots.normalize(&cur) == *want,
                (Err(std::env::VarError::NotPresent), None) => true,
                _ => false,
            })
            && entry
                .pinned
                .iter()
                .all(|(tok, want)| self.roots.root_for(tok) == Some(want.as_str()))
            && entry.files.iter().all(|(raw, want)| {
                hash_watch_path(&self.roots.resolve(raw)).is_ok_and(|got| got == *want)
            })
            && self.scan().is_ok_and(|scan| scan == entry.scan)
    }

    fn replay(&self, store: &CasStore, result: &ScriptResult) -> io::Result<()> {
        for item in &result.out {
            if !store.verify_blob(&item.blob) {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "corrupt blob"));
            }
        }
        for item in &result.out {
            install_new_inode_atomic(
                &store.blob_path(&item.blob),
                &self.out_dir.join(&item.rel),
                item.executable,
            )?;
        }

        io::stdout().write_all(self.roots.restore(&result.stdout).as_bytes())?;
        io::stderr().write_all(self.roots.restore(&result.stderr).as_bytes())?;
        Ok(())
    }

    fn ingest(
        &self,
        store: &CasStore,
        key: ScriptKey,
        marker: SystemTime,
        stdout: &str,
        stderr: &str,
    ) -> io::Result<Option<ScriptEntry>> {
        let mut files = Vec::new();
        let mut env = Vec::new();
        let mut watched = Vec::new();
        for line in stdout.lines() {
            let Some(directive) = line
                .strip_prefix("cargo::")
                .or_else(|| line.strip_prefix("cargo:"))
            else {
                continue;
            };
            if let Some(p) = directive.strip_prefix("rerun-if-changed=") {
                let abs = self.roots.resolve(p);
                files.push((self.roots.normalize(p), hash_watch_path(&abs)?));
                watched.push(abs);
            } else if let Some(name) = directive.strip_prefix("rerun-if-env-changed=") {
                match std::env::var(name) {
                    Ok(v) => env.push((name.to_string(), Some(self.roots.normalize(&v)))),
                    Err(std::env::VarError::NotPresent) => env.push((name.to_string(), None)),
                    Err(e) => return Err(io::Error::other(e)),
                }
            }
        }

        let scan = self.scan()?;
        for path in &watched {
            ensure_untouched(path, marker, &|_| false)?;
        }
        if self.path_package {
            ensure_untouched(&self.manifest, marker, &is_vcs_or_target)?;
        }

        let produced = if self.out_dir.is_dir() {
            walk_regular_files(&self.out_dir, &|_| false)?
        } else {
            Vec::new()
        };
        let mut out = Vec::with_capacity(produced.len());
        let mut baked: BTreeSet<&'static str> = BTreeSet::new();
        for p in produced {
            let (blob, tokens) = store.put_file_and_scan(&p, &self.roots.baked_needles)?;
            for tok in tokens {
                baked.insert(tok);
            }
            let executable = is_executable_file(&p);
            let rel = p.strip_prefix(&self.out_dir).map_err(io::Error::other)?;
            let rel_str = rel
                .to_str()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 out file"))?;
            out.push(ScriptOutput {
                rel: rel_str.to_string(),
                blob,
                executable,
            });
        }

        let result = ScriptResult {
            out,
            stdout: self.roots.normalize(stdout),
            stderr: self.roots.normalize(stderr),
        };
        let entry = ScriptEntry {
            files,
            env,
            scan,
            pinned: baked
                .into_iter()
                .filter_map(|tok| Some((tok.to_string(), self.roots.root_for(tok)?.to_string())))
                .collect(),
            result: store.put_bytes(&result.encode())?,
        };
        store.publish_script_entry(key, &entry)?;
        Ok(entry.pinned.is_empty().then_some(entry))
    }
}

fn bs_lock_path(store: &CasStore, key: ScriptKey) -> PathBuf {
    let hex = key.0.to_hex();
    store
        .root()
        .join("probes")
        .join("bs")
        .join(&hex[..2])
        .join(format!("{hex}.lock"))
}

fn try_replay_bs(run: &BuildScriptRun, store: &CasStore, key: ScriptKey) -> bool {
    let _gc = store.shared_gc_lease().ok();
    for (entry_id, entry) in store.load_script_entries(key) {
        if run.matches(&entry)
            && let Ok(result) = store.load_script_result(&entry)
            && store.mark_script_used(key, entry_id).is_ok()
            && run.replay(store, &result).is_ok()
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
    key: ScriptKey,
) -> bool {
    let Ok(_gc) = store.shared_gc_lease() else {
        return false;
    };
    for entry in remote.pull_script_candidates(key) {
        if !run.matches(&entry) || !remote.fetch_blobs_into_store(store, &[entry.result]) {
            continue;
        }
        let Ok(result) = store.load_script_result(&entry) else {
            continue;
        };
        let required: Vec<Digest> = entry.required_blobs(&result).into_iter().collect();
        if !remote.fetch_blobs_into_store(store, &required) {
            continue;
        }
        if run.replay(store, &result).is_ok() {
            let _ = store.publish_script_entry(key, &entry);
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

fn run_real_passthrough(real: &Path, args: &[OsString]) -> i32 {
    match Command::new(real).args(args).status() {
        Ok(status) => child_exit_code(status),
        Err(err) => {
            eprintln!(
                "hstn: failed to execute build script {}: {err}",
                real.display()
            );
            EXIT_NOT_EXECUTED
        }
    }
}

pub fn run_trampoline(
    argv0: &Path,
    args: Vec<OsString>,
    home: PathBuf,
    bundle: Digest,
    settings: &Settings,
) -> i32 {
    if settings.no_reuse {
        let Some(real) = find_real_executable(argv0) else {
            eprintln!(
                "hstn: missing real build script next to {}",
                argv0.display()
            );
            return EXIT_NOT_EXECUTED;
        };
        return run_real_passthrough(&real, &args);
    }

    let Some(run) = BuildScriptRun::from_env(argv0, args.clone()) else {
        let Some(real) = find_real_executable(argv0) else {
            eprintln!(
                "hstn: missing real build script next to {}",
                argv0.display()
            );
            return EXIT_NOT_EXECUTED;
        };
        return run_real_passthrough(&real, &args);
    };

    let remote = match RemoteCas::from_env(&home) {
        Ok(remote) => remote,
        Err(err) => {
            eprintln!("hstn: {err}");
            return EXIT_FAILURE;
        }
    };
    let store = match CasStore::open(home.clone()) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("hstn: cannot open store {}: {err}", home.display());
            return EXIT_FAILURE;
        }
    };
    let script_hit = || settings.log(RunEvent::ScriptHit(run.pkg_name.clone()));
    let script_miss = || settings.log(RunEvent::ScriptMiss(run.pkg_name.clone()));
    let digest_cache = DigestCache::open(&home);
    let Ok(key) = run.key(bundle, &digest_cache) else {
        script_miss();
        return run_real_passthrough(&run.real, &run.args);
    };

    if try_replay_bs(&run, &store, key) {
        script_hit();
        return EXIT_SUCCESS;
    }

    let lock = FileLock::acquire_exclusive(&bs_lock_path(&store, key)).ok();
    if try_replay_bs(&run, &store, key) {
        script_hit();
        return EXIT_SUCCESS;
    }

    if let Some(remote_cas) = remote.as_ref()
        && try_remote_replay_bs(&run, &store, remote_cas, key)
    {
        script_hit();
        return EXIT_SUCCESS;
    }

    let marker = start_marker(&home.join("leases"));
    let mut child = match Command::new(&run.real)
        .args(&run.args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            eprintln!("hstn: build script spawn failed: {err}");
            return EXIT_NOT_EXECUTED;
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
            return EXIT_NOT_EXECUTED;
        }
    };
    script_miss();
    let mut portable_entry: Option<ScriptEntry> = None;
    if status.success()
        && let (Ok(out_s), Ok(err_s)) = (&out, &err)
    {
        portable_entry = store
            .shared_gc_lease()
            .and_then(|_gc| run.ingest(&store, key, marker?, out_s, err_s))
            .ok()
            .flatten();
    }
    drop(lock);
    if let (Some(remote_cas), Some(entry)) = (remote.as_ref(), portable_entry.as_ref()) {
        let _ = remote_cas.push_script_entry(&store, key, entry);
    }
    child_exit_code(status)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn script_run(name: &str) -> (PathBuf, BuildScriptRun, CasStore) {
        let dir = std::env::temp_dir().join(format!("hstn-bs-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let pkg = dir.join("pkg");
        let target = dir.join("target");
        let out_dir = target
            .join("debug")
            .join("build")
            .join("demo-0000")
            .join("out");
        fs::create_dir_all(&pkg).unwrap();
        fs::create_dir_all(&out_dir).unwrap();
        let store = CasStore::open(dir.join("home")).unwrap();
        let run = BuildScriptRun {
            real: dir.join("build-script-build"),
            args: Vec::new(),
            roots: RootMap::new(pkg.clone(), out_dir.clone(), target, dir.join("cargo")),
            out_dir,
            manifest: pkg,
            pkg_name: "demo".into(),
            path_package: true,
        };
        (dir, run, store)
    }

    #[cfg(unix)]
    #[test]
    fn watched_directory_containing_a_symlink_is_never_cached() {
        let (dir, run, store) = script_run("watch-symlink");
        let watched = dir.join("watched");
        fs::create_dir_all(&watched).unwrap();
        fs::write(watched.join("real.txt"), b"data").unwrap();
        let stdout = format!("cargo:rerun-if-changed={}\n", watched.display());

        let clean_key = ScriptKey(Digest::hash_bytes(b"clean"));
        run.ingest(&store, clean_key, SystemTime::now(), &stdout, "")
            .unwrap();
        assert_eq!(store.load_script_entries(clean_key).len(), 1);
        assert!(try_replay_bs(&run, &store, clean_key));

        std::os::unix::fs::symlink(watched.join("real.txt"), watched.join("link.txt")).unwrap();
        assert!(!try_replay_bs(&run, &store, clean_key));

        let linked_key = ScriptKey(Digest::hash_bytes(b"linked"));
        assert!(
            run.ingest(&store, linked_key, SystemTime::now(), &stdout, "")
                .is_err()
        );
        assert!(store.load_script_entries(linked_key).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn published_script_entry_blobs_survive_gc_and_replay() {
        let (dir, run, store) = script_run("gc-roots");
        let generated = run.out_dir.join("gen").join("generated.rs");
        fs::create_dir_all(generated.parent().unwrap()).unwrap();
        fs::write(&generated, b"pub const N: u32 = 7;\n").unwrap();

        let key = ScriptKey(Digest::hash_bytes(b"gc-roots"));
        let entry = run
            .ingest(&store, key, SystemTime::now(), "cargo:rustc-cfg=demo\n", "")
            .unwrap()
            .expect("portable entry");
        let result = store.load_script_result(&entry).unwrap();
        let orphan = store.put_bytes(b"unreferenced").unwrap();

        store.gc(u64::MAX).unwrap();
        assert!(!store.has_blob(&orphan));
        assert_eq!(result.out.len(), 1);
        for blob in entry.required_blobs(&result) {
            assert!(store.verify_blob(&blob));
        }

        fs::remove_file(&generated).unwrap();
        assert!(try_replay_bs(&run, &store, key));
        assert_eq!(fs::read(&generated).unwrap(), b"pub const N: u32 = 7;\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replayed_script_entry_outlives_a_newer_unused_one_under_gc() {
        let (dir, run, store) = script_run("gc-recency");
        let payload = run.out_dir.join("payload.bin");
        let publish = |tag: u8| {
            fs::write(&payload, vec![tag; 32 * 1024]).unwrap();
            let key = ScriptKey(Digest::hash_bytes(&[tag]));
            run.ingest(&store, key, SystemTime::now(), "", "").unwrap();
            std::thread::sleep(Duration::from_millis(30));
            key
        };
        let old_key = publish(0x01);
        let new_key = publish(0x02);

        assert!(try_replay_bs(&run, &store, old_key));
        assert_eq!(fs::read(&payload).unwrap(), vec![0x01; 32 * 1024]);

        let report = store.gc(48 * 1024).unwrap();
        assert_eq!(report.removed_buildscripts, 1);
        assert_eq!(store.load_script_entries(old_key).len(), 1);
        assert!(store.load_script_entries(new_key).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn root_map_detects_windows_escaped_mixed_and_verbatim_baked_paths() {
        let pkg = PathBuf::from(r"D:\work\WS~1\pkg_a");
        let target = PathBuf::from(r"D:\work\WS~1\target-a");
        let out_dir =
            PathBuf::from(r"D:\work\WS~1\target-a\debug\build\bs_taint/28a2cccb993d10d8\out");
        let cargo = PathBuf::from(r"D:\work\cargo");
        let roots = RootMap::new(pkg, out_dir.clone(), target.clone(), cargo);

        let dir = std::env::temp_dir().join(format!("hstn-bs-{}-baked", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = CasStore::open(dir.join("home")).unwrap();
        let baked_tokens = |roots: &RootMap, bytes: &[u8]| {
            let file = dir.join("baked.rs");
            fs::write(&file, bytes).unwrap();
            store
                .put_file_and_scan(&file, &roots.baked_needles)
                .unwrap()
                .1
        };

        let rust_escaped = format!("pub const BAKED: &str = {:?};\n", out_dir.to_str().unwrap());
        let tokens = baked_tokens(&roots, rust_escaped.as_bytes());
        assert!(
            tokens.contains(&"$HSTN_BS_OUT"),
            "missing OUT token: {tokens:?}"
        );
        assert!(
            tokens.contains(&"$HSTN_BS_TARGET"),
            "missing TARGET token: {tokens:?}"
        );

        let fwd_slash = r#"const P: &str = "D:/work/WS~1/target-a/debug/build/bs_taint";"#;
        assert!(baked_tokens(&roots, fwd_slash.as_bytes()).contains(&"$HSTN_BS_TARGET"));
        assert_eq!(roots.root_for("$HSTN_BS_TARGET"), target.to_str());
        assert_eq!(
            roots.restore("cargo:rustc-link-search=native=$HSTN_BS_OUT"),
            format!(
                "cargo:rustc-link-search=native={}",
                out_dir.to_str().unwrap()
            )
        );

        let verbatim = RootMap::new(
            PathBuf::from(r"\\?\D:\work\longname\pkg"),
            PathBuf::from(r"\\?\D:\work\longname\target-a\out"),
            PathBuf::from(r"\\?\D:\work\longname\target-a"),
            PathBuf::from(r"\\?\D:\work\cargo"),
        );
        let stripped_escaped = r#"pub const P: &str = "D:\\work\\longname\\target-a\\out";"#;
        assert!(baked_tokens(&verbatim, stripped_escaped.as_bytes()).contains(&"$HSTN_BS_TARGET"));
        assert_eq!(
            verbatim.root_for("$HSTN_BS_TARGET"),
            Some(r"D:\work\longname\target-a")
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

mod buildscript;
mod plan;
mod trace;

use std::collections::BTreeMap;
use std::env::consts::EXE_SUFFIX;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read as IoRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use hstn_core::{
    AdmissionRequest, ArchiveMember, Body, CanonicalHasher, Digest, Generation, Interface, Phase,
    RPath, Read, Root, RssKey, SessionId, ValidatedGeneration, Warmth,
};
use hstn_runtime::{
    CasStore, DigestCache, FsOracle, LeaseTable, RemoteCas, RssStore, SingleflightOutcome,
    configured_cap_bytes, configured_min_free_disk_bytes, enter_singleflight_with_remote,
    find_updated_crate_dir, has_active_unit_lock, hydrate_best_fork_session_cached,
    live_host_budget, prune_incremental_crate_dir, snapshot_crate_dir_stamps,
    snapshot_incremental_session_for_dir,
};
use hstn_sys::{
    available_disk_bytes, configure_driver_environment, file_stamp, install_new_inode_atomic,
    is_executable_file, os_bytes_to_path, unique_staging_path, wait_with_maxrss, write_atomic,
};
use serde_json::{Value, json};

use plan::{
    CompilePlan, DebugSharing, EmitClass, ParsedJob, absolutize, classify,
    collect_root_byte_variants, path_to_rpath, prepare_compile_args, replace_roots_with_tokens,
    restore_root_tokens,
};
use trace::{CompileTrace, MAX_TRACE_BYTES, decode_trace};

const INTERNAL_TRACE_ENV: &str = "HSTN_INTERNAL_TRACE";
const INTERNAL_ARGS_FILE_ENV: &str = "HSTN_INTERNAL_ARGS_FILE";
const INLINE_DRIVER_ARGS_LIMIT: usize = 8 * 1024;
const INLINE_RMETA_SCAN_CAP: u64 = 16 * 1024 * 1024;

fn hstn_home() -> PathBuf {
    if let Some(v) = std::env::var_os("HSTN_HOME")
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    let base = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(".cache").join("hstn")
}

#[cfg(target_os = "macos")]
fn pinned_sysroot() -> io::Result<PathBuf> {
    let compiled = Path::new(env!("HSTN_PINNED_SYSROOT"));
    let root = std::env::var_os("HSTN_SYSROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            if compiled.parent()?.file_name()? != "toolchains" {
                return None;
            }
            let home = std::env::var_os("RUSTUP_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::home_dir().map(|p| p.join(".rustup")))?;
            Some(home.join("toolchains").join(compiled.file_name()?))
        })
        .unwrap_or_else(|| compiled.to_owned());
    for name in [env!("HSTN_DRIVER_DYLIB"), "libLLVM.dylib"] {
        let lib = root.join("lib").join(name);
        if !lib.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing {}. Set HSTN_SYSROOT to the matching nightly", lib.display()),
            ));
        }
    }
    Ok(root)
}

#[cfg(not(target_os = "macos"))]
fn pinned_sysroot() -> PathBuf {
    if let Some(v) = std::env::var_os("HSTN_SYSROOT")
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    let compiled = PathBuf::from(env!("HSTN_PINNED_SYSROOT"));
    if compiled.is_dir() {
        return compiled;
    }
    if let Ok(out) = Command::new("rustc").args(["--print", "sysroot"]).output()
        && out.status.success()
        && let Ok(text) = String::from_utf8(out.stdout)
    {
        let p = PathBuf::from(text.trim());
        if p.is_dir() {
            return p;
        }
    }
    compiled
}

fn bundle_digest() -> Digest {
    Digest::from_hex(env!("HSTN_BUNDLE_HEX")).unwrap_or_else(|_| Digest::hash_bytes(b"hstn-rustc"))
}

fn driver_executable() -> io::Result<PathBuf> {
    if let Some(v) = std::env::var_os("HSTN_RUSTC_DRIVER")
        && !v.is_empty()
    {
        return Ok(PathBuf::from(v));
    }
    let exe = std::env::current_exe()?;
    let sibling = exe
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing parent dir"))?
        .join(format!("hstn-rustc-driver{EXE_SUFFIX}"));
    if sibling.is_file() {
        return Ok(sibling);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("sibling hstn-rustc-driver not found at {}", sibling.display()),
    ))
}

fn with_default_sysroot(raw_args: &[String], sysroot: &Path) -> Vec<String> {
    let has_sysroot = raw_args
        .iter()
        .any(|a| a == "--sysroot" || a.starts_with("--sysroot="));
    if has_sysroot {
        return raw_args.to_vec();
    }
    let mut out = Vec::with_capacity(raw_args.len() + 2);
    out.extend_from_slice(raw_args);
    out.push("--sysroot".to_string());
    out.push(sysroot.display().to_string());
    out
}

fn log_event(line: &str) {
    if let Some(path) = std::env::var_os("HSTN_RUN_LOG")
        && !path.is_empty()
        && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path)
    {
        let mut buf = String::with_capacity(line.len() + 1);
        buf.push_str(line);
        buf.push('\n');
        let _ = f.write_all(buf.as_bytes());
    }
}

struct DriverArgsFile(Option<PathBuf>);

impl Drop for DriverArgsFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn estimated_cmdline_len(args: &[String]) -> usize {
    args.iter().map(|a| a.len().saturating_add(4)).sum()
}

fn attach_driver_args_with_limit(
    cmd: &mut Command,
    full_args: &[String],
    staging_dir: &Path,
    inline_limit: usize,
) -> io::Result<DriverArgsFile> {
    let tail = full_args.get(1..).unwrap_or(&[]);
    if estimated_cmdline_len(tail) <= inline_limit {
        cmd.env_remove(INTERNAL_ARGS_FILE_ENV);
        cmd.args(tail);
        return Ok(DriverArgsFile(None));
    }
    fs::create_dir_all(staging_dir)?;
    let path = unique_staging_path(staging_dir);
    let encoded = trace::encode_args(full_args)?;
    fs::write(&path, encoded)?;
    cmd.env(INTERNAL_ARGS_FILE_ENV, &path);
    Ok(DriverArgsFile(Some(path)))
}

fn attach_driver_args(cmd: &mut Command, full_args: &[String]) -> io::Result<DriverArgsFile> {
    attach_driver_args_with_limit(
        cmd,
        full_args,
        &hstn_home().join("leases"),
        INLINE_DRIVER_ARGS_LIMIT,
    )
}

fn driver_command(driver: &Path, sysroot: &Path) -> io::Result<Command> {
    let mut cmd = Command::new(driver);
    configure_driver_environment(&mut cmd, sysroot)?;
    Ok(cmd)
}

fn run_driver_passthrough(effective_args: &[String], sysroot: &Path) -> ExitCode {
    let Ok(driver) = driver_executable() else {
        eprintln!("hstn-rustc: sibling hstn-rustc-driver binary not found");
        return ExitCode::FAILURE;
    };
    let Ok(mut cmd) = driver_command(&driver, sysroot) else {
        eprintln!("hstn-rustc: failed to configure driver environment");
        return ExitCode::FAILURE;
    };
    let Ok(_args_file) = attach_driver_args(&mut cmd, effective_args) else {
        eprintln!("hstn-rustc: failed to stage driver arguments");
        return ExitCode::FAILURE;
    };
    match cmd.status() {
        Ok(status) => ExitCode::from(status.code().unwrap_or(1) as u8),
        Err(err) => {
            eprintln!("hstn-rustc: failed to launch hstn-rustc-driver: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_cached_probe(effective_args: &[String], bundle: Digest, sysroot: &Path) -> ExitCode {
    let reads_stdin = effective_args[1..].iter().any(|a| a == "-");
    let stdin_bytes = if reads_stdin {
        let mut buf = Vec::new();
        if io::stdin().read_to_end(&mut buf).is_err() {
            return run_driver_passthrough(effective_args, sysroot);
        }
        Some(buf)
    } else {
        None
    };

    if stdin_bytes.as_ref().is_some_and(|b| b.len() > 64 * 1024) {
        return run_driver_with_stdin(effective_args, sysroot, stdin_bytes.as_deref());
    }

    let mut h = CanonicalHasher::new("hstn.probe_cache.v1");
    h.digest(&bundle);
    h.str(&sysroot.to_string_lossy());
    h.u64(effective_args.len().saturating_sub(1) as u64);
    for a in &effective_args[1..] {
        h.str(a);
    }
    if let Some(ref data) = stdin_bytes {
        h.u8(1);
        h.bytes(data);
    } else {
        h.u8(0);
    }
    if let Ok(bootstrap) = std::env::var("RUSTC_BOOTSTRAP") {
        h.u8(1);
        h.str(&bootstrap);
    } else {
        h.u8(0);
    }
    let key = h.finalize().to_hex();
    let cache_path = hstn_home()
        .join("probes-cache")
        .join(&key[..2])
        .join(format!("{key}.json"));

    if let Ok(bytes) = fs::read(&cache_path)
        && let Ok(doc) = serde_json::from_slice::<Value>(&bytes)
        && let (Some(stdout), Some(stderr)) = (doc["stdout"].as_str(), doc["stderr"].as_str())
    {
        let _ = io::stdout().write_all(stdout.as_bytes());
        let _ = io::stderr().write_all(stderr.as_bytes());
        return ExitCode::SUCCESS;
    }

    let Ok(driver) = driver_executable() else {
        eprintln!("hstn-rustc: sibling hstn-rustc-driver binary not found");
        return ExitCode::FAILURE;
    };
    let Ok(mut cmd) = driver_command(&driver, sysroot) else {
        eprintln!("hstn-rustc: failed to configure driver environment");
        return ExitCode::FAILURE;
    };
    let Ok(_args_file) = attach_driver_args(&mut cmd, effective_args) else {
        eprintln!("hstn-rustc: failed to stage driver arguments");
        return ExitCode::FAILURE;
    };
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let Ok(mut child) = cmd.spawn() else {
        return ExitCode::FAILURE;
    };
    if let Some(ref data) = stdin_bytes
        && let Some(mut stdin_pipe) = child.stdin.take()
    {
        let _ = stdin_pipe.write_all(data);
    }
    let Ok(output) = child.wait_with_output() else {
        return ExitCode::FAILURE;
    };
    let _ = io::stdout().write_all(&output.stdout);
    let _ = io::stderr().write_all(&output.stderr);
    if output.status.success()
        && let (Ok(out_str), Ok(err_str)) = (
            std::str::from_utf8(&output.stdout),
            std::str::from_utf8(&output.stderr),
        )
    {
        let doc = json!({ "stdout": out_str, "stderr": err_str });
        if let Ok(bytes) = serde_json::to_vec(&doc) {
            let _ = write_atomic(&cache_path, &bytes);
        }
    }
    ExitCode::from(output.status.code().unwrap_or(1) as u8)
}

fn run_driver_with_stdin(
    effective_args: &[String],
    sysroot: &Path,
    stdin_bytes: Option<&[u8]>,
) -> ExitCode {
    let Ok(driver) = driver_executable() else {
        eprintln!("hstn-rustc: sibling hstn-rustc-driver binary not found");
        return ExitCode::FAILURE;
    };
    let Ok(mut cmd) = driver_command(&driver, sysroot) else {
        eprintln!("hstn-rustc: failed to configure driver environment");
        return ExitCode::FAILURE;
    };
    let Ok(_args_file) = attach_driver_args(&mut cmd, effective_args) else {
        eprintln!("hstn-rustc: failed to stage driver arguments");
        return ExitCode::FAILURE;
    };
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let Ok(mut child) = cmd.spawn() else {
        return ExitCode::FAILURE;
    };
    if let Some(data) = stdin_bytes
        && let Some(mut pipe) = child.stdin.take()
    {
        let _ = pipe.write_all(data);
    }
    match child.wait() {
        Ok(status) => ExitCode::from(status.code().unwrap_or(1) as u8),
        Err(_) => ExitCode::FAILURE,
    }
}

fn rcgu_objects_for(job: &ParsedJob) -> Vec<PathBuf> {
    if !job.has_debuginfo && !job.is_linked {
        return Vec::new();
    }
    let prefix = format!("{}{}.{}.", job.crate_name, job.extra_filename, job.crate_name);
    let Ok(rd) = fs::read_dir(&job.out_dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name();
            let s = name.to_str()?;
            (s.starts_with(&prefix) && s.ends_with(".rcgu.o")).then(|| e.path())
        })
        .collect();
    out.sort();
    out
}

fn verify_destination_within_root(dest: &Path, root: &Path) -> io::Result<()> {
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut ancestor = dest;
    while !ancestor.exists() {
        let Some(parent) = ancestor.parent() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "replay destination has no existing ancestor",
            ));
        };
        ancestor = parent;
    }
    let canon_ancestor = fs::canonicalize(ancestor)?;
    if !canon_ancestor.starts_with(&canon_root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "replay destination escapes target root",
        ));
    }
    Ok(())
}

struct PlannedOutput {
    dest: PathBuf,
    blob: Digest,
    executable: bool,
    is_text: bool,
}

fn replay_generation(
    store: &CasStore,
    digest_cache: &DigestCache,
    job: &ParsedJob,
    valid: &ValidatedGeneration,
) -> io::Result<()> {
    let generation = valid.generation();
    let diag_bytes = store.read_blob(&generation.diagnostics)?;
    let doc: Value = serde_json::from_slice(&diag_bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let outputs = doc["outputs"]
        .as_array()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing outputs"))?;
    let target_root = job.bindings.get(Root::Target).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing target root binding")
    })?;
    let allow_executable = job.is_linked || job.is_build_script;

    let mut planned: Vec<PlannedOutput> = Vec::with_capacity(outputs.len());
    for item in outputs {
        let root_u8 = item["root"]
            .as_u64()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing output root"))?
            as u8;
        let root = Root::from_u8(root_u8)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad root"))?;
        if root != Root::Target {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "replay output root must be Target",
            ));
        }
        let raw_rel = item["rel"]
            .as_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing output rel"))?;
        let blob_hex = item["blob"]
            .as_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing output blob"))?;
        let blob = Digest::from_hex(blob_hex)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let declared = generation
            .body
            .members
            .iter()
            .any(|m| m.name == raw_rel && m.digest == blob);
        if !declared {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "replay output not declared in generation members",
            ));
        }
        let executable = item["executable"].as_bool().unwrap_or(false);
        let is_text = item["text"].as_bool().unwrap_or(false);
        if executable && (!allow_executable || is_text) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unexpected executable output in replay manifest",
            ));
        }
        let rel_str = restore_root_tokens(raw_rel, &job.bindings, &job.extra_filename);
        let rpath = RPath::from_utf8(root, &rel_str)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let dest = job.bindings.resolve(&rpath)?;
        verify_destination_within_root(&dest, target_root)?;
        planned.push(PlannedOutput {
            dest,
            blob,
            executable,
            is_text,
        });
    }

    for out in planned {
        if out.is_text {
            let raw = store.read_blob(&out.blob)?;
            let restored = restore_root_tokens(
                &String::from_utf8_lossy(&raw),
                &job.bindings,
                &job.extra_filename,
            );
            write_atomic(&out.dest, restored.as_bytes())?;
        } else {
            let blob_path = store.blob_path(&out.blob);
            install_new_inode_atomic(&blob_path, &out.dest, out.executable)?;
            digest_cache.seed(&out.dest, out.blob);
        }
    }

    let stdout = restore_root_tokens(
        doc["stdout"].as_str().unwrap_or_default(),
        &job.bindings,
        &job.extra_filename,
    );
    let stderr = restore_root_tokens(
        doc["stderr"].as_str().unwrap_or_default(),
        &job.bindings,
        &job.extra_filename,
    );
    io::stdout().write_all(stdout.as_bytes())?;
    io::stderr().write_all(stderr.as_bytes())?;
    Ok(())
}

fn extract_traced_ws_files(trace: &CompileTrace, job: &ParsedJob) -> BTreeMap<RPath, Digest> {
    let mut files = BTreeMap::new();
    for (path, digest) in &trace.files {
        if let Some(rpath) = path_to_rpath(path, &job.bindings)
            && rpath.root() == Root::Ws
        {
            files.insert(rpath, *digest);
        }
    }
    files
}

fn ingest_traced_compile(
    store: &CasStore,
    digest_cache: &DigestCache,
    job: &ParsedJob,
    trace: &CompileTrace,
    stdout: &[u8],
    stderr: &[u8],
    session: Option<SessionId>,
) -> io::Result<Option<Generation>> {
    let _gc_lease = store.shared_gc_lease()?;

    let mut reads: Vec<Read> = Vec::with_capacity(trace.files.len() + trace.absents.len() + trace.envs.len());
    let mut root_tainted: Vec<Root> = Vec::new();

    for (path, digest) in &trace.files {
        let Some(rpath) = path_to_rpath(path, &job.bindings) else {
            return Ok(None);
        };
        reads.push(Read::File {
            path: rpath,
            digest: *digest,
        });
    }

    for path in &trace.absents {
        if let Some(rpath) = path_to_rpath(path, &job.bindings) {
            reads.push(Read::Absent { path: rpath });
        }
    }

    for (name, val) in &trace.envs {
        let value = if name == "OUT_DIR"
            && job.bindings.has_virtual_ws_root()
            && val.is_some()
            && let Some(raw_out) = std::env::var_os("OUT_DIR")
        {
            Some(job.bindings.normalize_env_digest("OUT_DIR", Path::new(&raw_out)))
        } else {
            *val
        };
        if matches!(
            name.as_str(),
            "CARGO_MANIFEST_DIR" | "CARGO_MANIFEST_PATH" | "OUT_DIR"
        ) && !root_tainted.contains(&Root::Ws)
        {
            root_tainted.push(Root::Ws);
        }
        reads.push(Read::Env {
            name: name.clone(),
            value,
        });
    }

    let mut artifact_paths: Vec<PathBuf> = Vec::new();
    let Ok(stdout_str) = std::str::from_utf8(stdout) else {
        return Ok(None);
    };
    let Ok(stderr_str) = std::str::from_utf8(stderr) else {
        return Ok(None);
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    for line in stderr_str
        .lines()
        .filter(|l| l.contains("\"$message_type\":\"artifact\""))
    {
        if let Ok(v) = serde_json::from_str::<Value>(line)
            && let Some(p) = v["artifact"].as_str()
        {
            let abs = absolutize(&cwd, Path::new(p));
            if abs.is_file() && !artifact_paths.contains(&abs) {
                artifact_paths.push(abs);
            }
        }
    }
    for path in &trace.outputs {
        let abs = absolutize(&cwd, path);
        if abs.is_file() && !artifact_paths.contains(&abs) {
            artifact_paths.push(abs);
        }
    }
    if let Some(explicit) = &job.explicit_output
        && explicit.is_file()
        && !artifact_paths.contains(explicit)
    {
        artifact_paths.push(explicit.clone());
    }
    if job.emit_class != EmitClass::CheckMetadata {
        for obj in rcgu_objects_for(job) {
            if obj.is_file() && !artifact_paths.contains(&obj) {
                artifact_paths.push(obj);
            }
        }
    }
    if artifact_paths.is_empty() {
        return Ok(None);
    }

    let root_bytes = collect_root_byte_variants(&job.bindings);
    let mut members: Vec<ArchiveMember> = Vec::new();
    let mut debug_roots: Vec<Digest> = Vec::new();
    let mut output_records: Vec<Value> = Vec::new();
    let mut primary_blob: Option<Digest> = None;

    for abs in &artifact_paths {
        let Some(rpath) = path_to_rpath(abs, &job.bindings) else {
            return Ok(None);
        };
        let is_dep_info = abs.extension().and_then(|e| e.to_str()) == Some("d");
        let executable = is_executable_file(abs);
        let blob = if is_dep_info {
            let text = fs::read_to_string(abs)?;
            let norm = replace_roots_with_tokens(&text, &job.bindings, &job.extra_filename);
            store.put_bytes(norm.as_bytes())?
        } else {
            let before_stamp = file_stamp(abs).ok();
            let inline_eligible = job.emit_class == EmitClass::CheckMetadata
                && before_stamp.is_some_and(|s| s.size <= INLINE_RMETA_SCAN_CAP);
            let (digest, tainted) = if inline_eligible {
                let bytes = fs::read(abs)?;
                store.put_bytes_and_scan(&bytes, &root_bytes)?
            } else {
                store.put_file_and_scan(abs, &root_bytes)?
            };
            for root in tainted {
                if !root_tainted.contains(&root) {
                    root_tainted.push(root);
                }
            }
            if let Some(before) = before_stamp {
                digest_cache.seed_if_unchanged(abs, before, digest);
            }
            digest
        };
        digest_cache.seed(&store.blob_path(&blob), blob);
        if primary_blob.is_none() && !is_dep_info {
            primary_blob = Some(blob);
        }
        let name = os_bytes_to_path(rpath.rel_bytes())
            .ok()
            .and_then(|p| p.to_str().map(String::from))
            .unwrap_or_default();
        let norm_name = replace_roots_with_tokens(&name, &job.bindings, &job.extra_filename);
        if name.ends_with(".rcgu.o") || name.ends_with(".dwo") || name.ends_with(".pdb") {
            debug_roots.push(blob);
        }
        members.push(ArchiveMember {
            name: norm_name.clone(),
            digest: blob,
        });
        output_records.push(json!({
            "root": rpath.root().as_u8(),
            "rel": norm_name,
            "blob": blob.to_hex(),
            "executable": executable,
            "text": is_dep_info,
        }));
    }

    if job.debug_sharing == DebugSharing::PinTarget && !root_tainted.contains(&Root::Target) {
        root_tainted.push(Root::Target);
    }
    for root in root_tainted {
        if let Some(digest) = job.bindings.root_value_digest(root) {
            reads.push(Read::RootValue { root, digest });
        }
    }

    let rmeta = primary_blob.unwrap_or_else(|| members[0].digest);
    let spans = store.put_bytes(b"")?;
    digest_cache.seed(&store.blob_path(&spans), spans);
    let diag_doc = json!({
        "stdout": replace_roots_with_tokens(stdout_str, &job.bindings, &job.extra_filename),
        "stderr": replace_roots_with_tokens(stderr_str, &job.bindings, &job.extra_filename),
        "outputs": output_records,
    });
    let diag_bytes = serde_json::to_vec(&diag_doc)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let diagnostics = store.put_bytes(&diag_bytes)?;
    digest_cache.seed(&store.blob_path(&diagnostics), diagnostics);

    let generation = Generation {
        probe: job.probe_id,
        reads,
        interface: Interface { rmeta },
        body: Body {
            members,
            spans,
            debug: debug_roots.clone(),
        },
        diagnostics,
        session,
        debug_roots,
    };
    store.publish_generation(&generation)?;
    Ok(Some(generation))
}

fn pump_lines_and_capture<R: IoRead, W: Write>(reader: R, mut out: W) -> Vec<u8> {
    let mut br = BufReader::with_capacity(32 * 1024, reader);
    let mut line = Vec::with_capacity(4096);
    let mut captured = Vec::new();
    let mut broken = false;
    loop {
        line.clear();
        match br.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => {
                if !broken && (out.write_all(&line).is_err() || out.flush().is_err()) {
                    broken = true;
                }
                captured.extend_from_slice(&line);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    captured
}

fn pump_chunks_and_capture<R: IoRead, W: Write>(mut reader: R, mut out: W) -> Vec<u8> {
    let mut buf = [0u8; 32 * 1024];
    let mut captured = Vec::new();
    let mut broken = false;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if !broken && (out.write_all(&buf[..n]).is_err() || out.flush().is_err()) {
                    broken = true;
                }
                captured.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    captured
}

fn read_bounded_trace(path: &Path) -> io::Result<CompileTrace> {
    let file = fs::File::open(path)?;
    let meta = file.metadata()?;
    if meta.len() > MAX_TRACE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trace file exceeds size limit",
        ));
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    file.take(MAX_TRACE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_TRACE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trace file exceeds size limit",
        ));
    }
    decode_trace(&bytes)
}

fn spawn_driver_traced(
    args: &[String],
    sysroot: &Path,
    trace_file: &Path,
) -> io::Result<(ExitCode, Vec<u8>, Vec<u8>, u64)> {
    let driver = driver_executable()?;
    let mut cmd = driver_command(&driver, sysroot)?;
    let _args_file = attach_driver_args(&mut cmd, args)?;
    let mut child = cmd
        .env(INTERNAL_TRACE_ENV, trace_file)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        out_pipe
            .map(|p| pump_chunks_and_capture(p, io::stdout()))
            .unwrap_or_default()
    });
    let err_handle = std::thread::spawn(move || {
        err_pipe
            .map(|p| pump_lines_and_capture(p, io::stderr()))
            .unwrap_or_default()
    });

    let res = wait_with_maxrss(child)?;
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    let code = ExitCode::from(res.status.code().unwrap_or(1) as u8);
    Ok((code, stdout, stderr, res.max_rss_bytes))
}

fn build_script_exe_path(job: &ParsedJob) -> PathBuf {
    if let Some(explicit) = &job.explicit_output {
        return explicit.clone();
    }
    job.out_dir
        .join(format!("{}{}{EXE_SUFFIX}", job.crate_name, job.extra_filename))
}

fn choose_tail_threads(job: &ParsedJob, table: Option<&LeaseTable>) -> usize {
    if job.has_explicit_threads || !job.is_workspace_crate || job.is_build_script {
        return 1;
    }
    if let Ok(raw) = std::env::var("HSTN_TAIL_THREADS")
        && let Ok(parsed) = raw.trim().parse::<usize>()
    {
        return parsed.clamp(1, 16);
    }
    let Ok(budget) = live_host_budget() else {
        return 1;
    };
    let effective_slots = budget.admission_cpu_slots();
    if effective_slots < 4 || budget.is_squeezed() {
        return 1;
    }
    let active_threads = table.map(LeaseTable::active_thread_count).unwrap_or(0);
    let free = effective_slots.saturating_sub(active_threads);
    if active_threads == 0 {
        free.clamp(2, 8)
    } else if active_threads <= 2 {
        free.clamp(1, 4)
    } else {
        1
    }
}

fn rewrite_incremental_arg(args: &[String], isolated_dir: &Path) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-C"
            && args
                .get(i + 1)
                .is_some_and(|v| v.starts_with("incremental="))
        {
            out.push("-C".to_string());
            out.push(format!("incremental={}", isolated_dir.display()));
            i += 2;
            continue;
        }
        if a.starts_with("-Cincremental=") {
            out.push(format!("-Cincremental={}", isolated_dir.display()));
            i += 1;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

fn run_shareable(
    job: &ParsedJob,
    effective_args: &[String],
    sysroot: &Path,
    digest_cache: &DigestCache,
) -> ExitCode {
    let home = hstn_home();
    let Ok(store) = CasStore::open(home.clone()) else {
        log_event(&format!("private {} store-error", job.crate_name));
        return run_driver_passthrough(effective_args, sysroot);
    };
    let oracle = FsOracle::new(job.bindings.clone(), &store).with_digest_cache(digest_cache);
    let remote = RemoteCas::from_env(&home);

    match enter_singleflight_with_remote(&store, job.probe_id, &oracle, remote.as_ref()) {
        Ok(SingleflightOutcome::Replayed(valid)) => {
            if replay_generation(&store, digest_cache, job, &valid).is_ok() {
                if job.is_build_script {
                    let _ = buildscript::install_trampoline(&build_script_exe_path(job));
                }
                log_event(&format!("hit {}", job.crate_name));
                return ExitCode::SUCCESS;
            }
            log_event(&format!("private {} replay-error", job.crate_name));
            run_driver_passthrough(effective_args, sysroot)
        }
        Ok(SingleflightOutcome::Produce(producer_guard)) => {
            let isolated_inc: Option<PathBuf> = job.incremental_dir.as_deref().and_then(|inc| {
                if has_active_unit_lock(&store, inc, job.unit_id) {
                    let tag = job.extra_filename.trim_start_matches('-');
                    let dir = inc.join(format!(
                        ".hstn-iso-{}-{}",
                        std::process::id(),
                        if tag.is_empty() { "slot" } else { tag }
                    ));
                    fs::create_dir_all(&dir).ok()?;
                    Some(dir)
                } else {
                    None
                }
            });
            let before_stamps = if isolated_inc.is_none() {
                job.incremental_dir
                    .as_deref()
                    .map(|inc| snapshot_crate_dir_stamps(inc, &job.crate_name))
            } else {
                None
            };
            let forked_base = if isolated_inc.is_none() {
                job.incremental_dir.as_deref().and_then(|inc| {
                    hydrate_best_fork_session_cached(
                        &store,
                        inc,
                        job.unit_id,
                        &job.bindings,
                        Some(digest_cache),
                    )
                    .ok()
                    .flatten()
                })
            } else {
                None
            };
            let phase = if job.is_linked {
                Phase::Link
            } else {
                Phase::Front
            };
            let warmth = if forked_base.is_some() {
                Warmth::Warm {
                    dirty_cgu_bucket: 1,
                }
            } else {
                Warmth::Cold
            };
            let rss_store = RssStore::open(&home).ok();
            let rss_key = RssKey {
                unit: job.unit_id,
                phase,
                warmth,
            };
            let predicted = rss_store
                .as_ref()
                .map(|r| r.predict(rss_key, 128 << 20))
                .unwrap_or(128 << 20);
            let lease_table = LeaseTable::open(&home).ok();
            let requested_threads = choose_tail_threads(job, lease_table.as_ref());
            let (lease_guard, tail_threads) = match lease_table.as_ref().and_then(|table| {
                let req = AdmissionRequest {
                    unit: job.unit_id,
                    package_family: job.crate_name.clone(),
                    phase,
                    predicted_bytes: predicted,
                    threads: requested_threads,
                    priority: true,
                };
                table
                    .admit_adaptive(
                        &req,
                        live_host_budget,
                        Duration::from_millis(10),
                        Some(Duration::from_secs(3)),
                    )
                    .ok()
                    .map(|(g, _, admitted_threads, _)| (g, admitted_threads))
            }) {
                Some((g, t)) => (Some(g), t),
                None => (None, requested_threads),
            };

            let trace_file = unique_staging_path(&home.join("leases"));
            let ws_virt = std::env::var_os("HSTN_VIRTUAL_WS_ROOT")
                .and_then(|v| v.into_string().ok())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "/hstn-root-ws".to_string());
            let mut compile_args = prepare_compile_args(effective_args, job, &ws_virt, tail_threads);
            if let Some(ref iso) = isolated_inc {
                compile_args = rewrite_incremental_arg(&compile_args, iso);
            }
            let result = spawn_driver_traced(&compile_args, sysroot, &trace_file);
            drop(lease_guard);

            match result {
                Ok((code, stdout, stderr, max_rss)) => {
                    let mut published_gen: Option<Generation> = None;
                    if code == ExitCode::SUCCESS {
                        if let Some(rss) = &rss_store {
                            let _ = rss.record(rss_key, max_rss);
                        }
                        let cap = configured_cap_bytes();
                        let min_free_disk = configured_min_free_disk_bytes();
                        let auto_gc = std::env::var_os("HSTN_AUTO_GC").is_none_or(|v| v != "0");
                        let free_before = available_disk_bytes(&home).ok();
                        let over_cap = store
                            .estimated_blob_bytes()
                            .is_some_and(|est| est > cap.saturating_add(cap / 4));
                        let under_min_free = min_free_disk > 0
                            && free_before.is_some_and(|free| free < min_free_disk);
                        if auto_gc && (over_cap || under_min_free) {
                            let _ = store.try_gc_nonblocking(cap, &[]);
                        }
                        let low_disk = min_free_disk > 0
                            && available_disk_bytes(&home)
                                .ok()
                                .is_some_and(|free| free < min_free_disk);
                        if low_disk {
                            if let Some(ref iso) = isolated_inc {
                                let _ = fs::remove_dir_all(iso);
                            }
                            if forked_base.is_some() {
                                log_event(&format!("fork-hit {}", job.crate_name));
                            }
                            log_event(&format!("private {} low-disk", job.crate_name));
                        } else {
                            let parsed_trace: Option<CompileTrace> =
                                read_bounded_trace(&trace_file).ok();
                            let new_session = if isolated_inc.is_none() {
                                job.incremental_dir.as_deref().and_then(|inc| {
                                    let trace = parsed_trace.as_ref()?;
                                    let ws_files = extract_traced_ws_files(trace, job);
                                    let exact_dir = before_stamps.as_ref().and_then(|before| {
                                        find_updated_crate_dir(inc, &job.crate_name, before)
                                    });
                                    let sid = snapshot_incremental_session_for_dir(
                                        &store,
                                        inc,
                                        &job.crate_name,
                                        exact_dir.as_deref(),
                                        job.unit_id,
                                        ws_files,
                                    )
                                    .ok()
                                    .flatten();
                                    if let Some(dir_name) = exact_dir.as_deref() {
                                        let _ = prune_incremental_crate_dir(inc, dir_name, 1);
                                    }
                                    sid
                                })
                            } else {
                                None
                            };
                            if let Some(sid) = new_session
                                && let Ok(sess) = store.load_session(sid)
                            {
                                for blob in [sess.depgraph, sess.qcache]
                                    .into_iter()
                                    .chain(sess.products.iter().copied())
                                {
                                    digest_cache.seed(&store.blob_path(&blob), blob);
                                }
                            }
                            if let Some(ref iso) = isolated_inc {
                                let _ = fs::remove_dir_all(iso);
                            }
                            if forked_base.is_some() {
                                log_event(&format!("fork-hit {}", job.crate_name));
                            }
                            published_gen = parsed_trace.as_ref().and_then(|trace| {
                                ingest_traced_compile(
                                    &store,
                                    digest_cache,
                                    job,
                                    trace,
                                    &stdout,
                                    &stderr,
                                    new_session,
                                )
                                .ok()
                                .flatten()
                            });
                            if job.is_build_script {
                                let _ =
                                    buildscript::install_trampoline(&build_script_exe_path(job));
                            }
                            if published_gen.is_some() {
                                log_event(&format!("miss {}", job.crate_name));
                            } else {
                                log_event(&format!("private {} unshareable", job.crate_name));
                            }
                        }
                    } else {
                        if let Some(ref iso) = isolated_inc {
                            let _ = fs::remove_dir_all(iso);
                        }
                        log_event(&format!("private {} error", job.crate_name));
                    }
                    let _ = fs::remove_file(&trace_file);
                    drop(producer_guard);
                    if let (Some(remote_cas), Some(gen_to_push)) = (remote.as_ref(), published_gen.as_ref()) {
                        let _ = remote_cas.push_generation(&store, gen_to_push);
                    }
                    code
                }
                Err(err) => {
                    if let Some(ref iso) = isolated_inc {
                        let _ = fs::remove_dir_all(iso);
                    }
                    let _ = fs::remove_file(&trace_file);
                    eprintln!("hstn-rustc: driver compile spawn failed: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Err(_) => {
            log_event(&format!("private {} singleflight-error", job.crate_name));
            run_driver_passthrough(effective_args, sysroot)
        }
    }
}

fn main() -> ExitCode {
    let os_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if let Some(argv0) = os_args.first().map(PathBuf::from)
        && buildscript::is_trampoline_invocation(&argv0)
    {
        return buildscript::run_trampoline(
            &argv0,
            os_args.into_iter().skip(1).collect(),
            hstn_home(),
            bundle_digest(),
        );
    }

    let raw_args: Vec<String> = os_args
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    #[cfg(target_os = "macos")]
    let sysroot = match pinned_sysroot() {
        Ok(root) => root,
        Err(err) => {
            eprintln!("hstn-rustc: {err}");
            return ExitCode::FAILURE;
        }
    };
    #[cfg(not(target_os = "macos"))]
    let sysroot = pinned_sysroot();
    let effective_args = with_default_sysroot(&raw_args, &sysroot);
    let bundle = bundle_digest();
    let digest_cache = DigestCache::open(&hstn_home());

    match classify(&effective_args, bundle, &sysroot, &digest_cache) {
        CompilePlan::Probe => {
            log_event("probe");
            run_cached_probe(&effective_args, bundle, &sysroot)
        }
        CompilePlan::Private { crate_name, reason } => {
            log_event(&format!("private {crate_name} {reason}"));
            run_driver_passthrough(&effective_args, &sysroot)
        }
        CompilePlan::Shareable(job) => {
            run_shareable(&job, &effective_args, &sysroot, &digest_cache)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BrokenWriter;
    impl Write for BrokenWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        }
    }

    #[test]
    fn streaming_pumps_keep_draining_after_broken_pipe() {
        let data = b"{\"$message_type\":\"artifact\",\"artifact\":\"a.rmeta\"}\nline2\n";
        let captured = pump_lines_and_capture(&data[..], BrokenWriter);
        assert_eq!(captured, data);

        let chunk_captured = pump_chunks_and_capture(&data[..], BrokenWriter);
        assert_eq!(chunk_captured, data);
    }

    #[test]
    fn prepend_search_dirs_deduplicates_and_preserves_order() {
        let a = PathBuf::from("sysroot-bin");
        let b = PathBuf::from("sysroot-lib");
        let c = PathBuf::from("existing-dir");
        let existing = std::env::join_paths([b.clone(), c.clone()]).unwrap();
        let joined =
            hstn_sys::prepend_env_search_dirs(Some(existing.as_os_str()), &[a.clone(), b.clone()])
                .unwrap();
        let got: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert_eq!(got, vec![a, b, c]);
    }

    #[test]
    fn trace_binary_codec_round_trips_and_rejects_truncation() {
        let sample = CompileTrace {
            files: vec![(PathBuf::from("src/lib.rs"), Digest::hash_bytes(b"fn a() {}"))],
            absents: vec![PathBuf::from("src/missing.rs")],
            envs: vec![
                ("FOO".into(), Some(Digest::hash_bytes(b"bar"))),
                ("UNSET".into(), None),
            ],
            outputs: vec![PathBuf::from("target/debug/deps/libdemo.rmeta")],
        };
        let encoded = trace::encode_trace(&sample).unwrap();
        let decoded = trace::decode_trace(&encoded).unwrap();
        assert_eq!(decoded, sample);
        assert!(trace::decode_trace(&encoded[..encoded.len() - 1]).is_err());
        assert!(trace::decode_trace(b"BADMAGIC").is_err());
    }

    #[test]
    fn args_binary_codec_round_trips_and_rejects_truncation() {
        let sample = vec![
            "hstn-rustc-driver".to_string(),
            "--crate-name".to_string(),
            "demo".to_string(),
            "--cfg".to_string(),
            "feature=\"test-support\"".to_string(),
        ];
        let encoded = trace::encode_args(&sample).unwrap();
        let decoded = trace::decode_args(&encoded).unwrap();
        assert_eq!(decoded, sample);
        assert!(trace::decode_args(&encoded[..encoded.len() - 1]).is_err());
        assert!(trace::decode_args(b"BADMAGIC").is_err());
    }

    #[test]
    fn attach_driver_args_spills_large_command_lines_and_cleans_up_on_drop() {
        let dir = std::env::temp_dir().join(format!("hstn-args-spill-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut args = vec!["hstn-rustc-driver".to_string()];
        for i in 0..64 {
            args.push("--cfg".to_string());
            args.push(format!("hstn_pad_{i:04}"));
        }

        let mut cmd = Command::new("hstn-rustc-driver");
        let guard = attach_driver_args_with_limit(&mut cmd, &args, &dir, 128).unwrap();
        let staged_path = guard.0.clone().expect("expected staged args file");
        assert!(staged_path.is_file());
        let decoded = trace::decode_args(&fs::read(&staged_path).unwrap()).unwrap();
        assert_eq!(decoded, args);
        assert_eq!(cmd.get_args().count(), 0);

        drop(guard);
        assert!(!staged_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_manifest_rejects_non_target_root_undeclared_blob_and_unexpected_exec() {
        let dir = std::env::temp_dir().join(format!("hstn-replay-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ws = dir.join("ws");
        let tgt = dir.join("target");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&tgt).unwrap();

        let store = CasStore::open(dir.join("home")).unwrap();
        let digest_cache = DigestCache::open(&dir.join("home"));
        let blob = store.put_bytes(b"rmeta").unwrap();
        let undeclared = store.put_bytes(b"secret").unwrap();
        let spans = store.put_bytes(b"").unwrap();
        let bindings = hstn_runtime::RootBindings::new()
            .with_root(Root::Ws, &ws)
            .with_root(Root::Target, &tgt);
        let oracle = FsOracle::new(bindings.clone(), &store);

        let unit_id = hstn_core::UnitId(Digest::hash_bytes(b"u"));
        let probe_id = hstn_core::ProbeId(Digest::hash_bytes(b"p"));
        let job = ParsedJob {
            crate_name: "demo".into(),
            extra_filename: "".into(),
            out_dir: tgt.clone(),
            explicit_output: None,
            incremental_dir: None,
            unit_id,
            probe_id,
            bindings,
            emit_class: EmitClass::CheckMetadata,
            debug_sharing: DebugSharing::NotLinkedDebug,
            has_debuginfo: false,
            is_linked: false,
            is_build_script: false,
            is_proc_macro: false,
            is_workspace_crate: true,
            has_explicit_threads: false,
            use_fast_linker: false,
        };

        let cases = [
            json!({"stdout":"","stderr":"","outputs":[{"root":Root::Ws.as_u8(),"rel":"pwn.rs","blob":blob.to_hex(),"executable":false,"text":false}]}),
            json!({"stdout":"","stderr":"","outputs":[{"root":Root::Target.as_u8(),"rel":"libdemo.rmeta","blob":undeclared.to_hex(),"executable":false,"text":false}]}),
            json!({"stdout":"","stderr":"","outputs":[{"root":Root::Target.as_u8(),"rel":"libdemo.rmeta","blob":blob.to_hex(),"executable":true,"text":false}]}),
        ];
        for doc in cases {
            let diag = store.put_bytes(&serde_json::to_vec(&doc).unwrap()).unwrap();
            let generation = Generation {
                probe: probe_id,
                reads: vec![],
                interface: Interface { rmeta: blob },
                body: Body {
                    members: vec![ArchiveMember {
                        name: "libdemo.rmeta".into(),
                        digest: blob,
                    }],
                    spans,
                    debug: vec![],
                },
                diagnostics: diag,
                session: None,
                debug_roots: vec![],
            };
            let valid = hstn_core::validate(generation, &oracle).unwrap();
            assert!(replay_generation(&store, &digest_cache, &job, &valid).is_err());
        }
        assert!(!ws.join("pwn.rs").exists());
        assert!(!tgt.join("libdemo.rmeta").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}

mod buildscript;
mod plan;

use std::collections::BTreeMap;
use std::env::consts::EXE_SUFFIX;
use std::ffi::{OsStr, OsString};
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
    CasStore, DigestCache, FsOracle, LeaseTable, RssStore, SingleflightOutcome, enter_singleflight,
    hydrate_best_fork_session, live_host_budget, prune_incremental_sessions,
    snapshot_incremental_session,
};
use hstn_sys::{
    ObjectFormat, host_profile, install_new_inode_atomic, is_executable_file, os_bytes_to_path,
    unique_staging_path, wait_with_maxrss, write_atomic,
};
use serde_json::{Value, json};

use plan::{
    CompilePlan, ParsedJob, absolutize, classify, collect_root_byte_variants, path_to_rpath,
    prepare_compile_args, replace_roots_with_tokens, restore_root_tokens,
};

const INTERNAL_TRACE_ENV: &str = "HSTN_INTERNAL_TRACE";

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

fn pinned_sysroot() -> PathBuf {
    if let Some(v) = std::env::var_os("HSTN_SYSROOT")
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    PathBuf::from(env!("HSTN_PINNED_SYSROOT"))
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

fn prepend_search_dirs(current: Option<&OsStr>, dirs: &[PathBuf]) -> Option<OsString> {
    let mut entries: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if !dir.as_os_str().is_empty() && !entries.contains(dir) {
            entries.push(dir.clone());
        }
    }
    if let Some(raw) = current {
        for existing in std::env::split_paths(raw) {
            if !existing.as_os_str().is_empty() && !entries.contains(&existing) {
                entries.push(existing);
            }
        }
    }
    std::env::join_paths(entries).ok()
}

fn driver_command(driver: &Path, sysroot: &Path) -> Command {
    let mut cmd = Command::new(driver);
    if host_profile().object_format == ObjectFormat::Coff {
        let extra = [sysroot.join("bin"), sysroot.join("lib")];
        if let Some(joined) = prepend_search_dirs(std::env::var_os("PATH").as_deref(), &extra) {
            cmd.env("PATH", joined);
        }
    }
    cmd
}

fn run_driver_passthrough(effective_args: &[String], sysroot: &Path) -> ExitCode {
    let Ok(driver) = driver_executable() else {
        eprintln!("hstn-rustc: sibling hstn-rustc-driver binary not found");
        return ExitCode::FAILURE;
    };
    match driver_command(&driver, sysroot)
        .args(&effective_args[1..])
        .status()
    {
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
    let mut cmd = driver_command(&driver, sysroot);
    cmd.args(&effective_args[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
    let mut cmd = driver_command(&driver, sysroot);
    cmd.args(&effective_args[1..]);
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

fn replay_generation(
    store: &CasStore,
    digest_cache: &DigestCache,
    job: &ParsedJob,
    valid: &ValidatedGeneration,
) -> io::Result<()> {
    let diag_bytes = store.read_blob(&valid.generation().diagnostics)?;
    let doc: Value = serde_json::from_slice(&diag_bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let outputs = doc["outputs"]
        .as_array()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing outputs"))?;

    for item in outputs {
        let root_u8 = item["root"].as_u64().unwrap_or(1) as u8;
        let root = Root::from_u8(root_u8)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad root"))?;
        let raw_rel = item["rel"].as_str().unwrap_or_default();
        let rel_str = restore_root_tokens(raw_rel, &job.bindings, &job.extra_filename);
        let rpath = RPath::from_utf8(root, &rel_str)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let dest = job.bindings.resolve(&rpath)?;
        let blob_hex = item["blob"].as_str().unwrap_or_default();
        let blob = Digest::from_hex(blob_hex)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let executable = item["executable"].as_bool().unwrap_or(false);
        let is_text = item["text"].as_bool().unwrap_or(false);
        if is_text {
            let raw = store.read_blob(&blob)?;
            let restored = restore_root_tokens(
                &String::from_utf8_lossy(&raw),
                &job.bindings,
                &job.extra_filename,
            );
            write_atomic(&dest, restored.as_bytes())?;
        } else {
            let blob_path = store.blob_path(&blob);
            install_new_inode_atomic(&blob_path, &dest, executable)?;
            digest_cache.seed(&dest, blob);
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

fn extract_traced_ws_files(trace: &Value, job: &ParsedJob) -> BTreeMap<RPath, Digest> {
    let mut files = BTreeMap::new();
    if let Some(entries) = trace["files"].as_array() {
        for entry in entries {
            let (Some(path_str), Some(hex)) = (entry[0].as_str(), entry[1].as_str()) else {
                continue;
            };
            let Ok(digest) = Digest::from_hex(hex) else {
                continue;
            };
            if let Some(rpath) = path_to_rpath(Path::new(path_str), &job.bindings)
                && rpath.root() == Root::Ws
            {
                files.insert(rpath, digest);
            }
        }
    }
    files
}

fn ingest_traced_compile(
    store: &CasStore,
    digest_cache: &DigestCache,
    job: &ParsedJob,
    trace: &Value,
    stdout: &[u8],
    stderr: &[u8],
    session: Option<SessionId>,
) -> io::Result<bool> {
    let _gc_lease = store.shared_gc_lease()?;

    let mut reads: Vec<Read> = Vec::new();
    let mut root_tainted: Vec<Root> = Vec::new();

    if let Some(files) = trace["files"].as_array() {
        for entry in files {
            let Some(path_str) = entry[0].as_str() else {
                return Ok(false);
            };
            let Some(hex) = entry[1].as_str() else {
                return Ok(false);
            };
            let Ok(digest) = Digest::from_hex(hex) else {
                return Ok(false);
            };
            let Some(rpath) = path_to_rpath(Path::new(path_str), &job.bindings) else {
                return Ok(false);
            };
            reads.push(Read::File {
                path: rpath,
                digest,
            });
        }
    }

    if let Some(absents) = trace["absents"].as_array() {
        for entry in absents {
            let Some(path_str) = entry.as_str() else {
                continue;
            };
            if let Some(rpath) = path_to_rpath(Path::new(path_str), &job.bindings) {
                reads.push(Read::Absent { path: rpath });
            }
        }
    }

    if let Some(envs) = trace["envs"].as_array() {
        for entry in envs {
            let Some(name) = entry[0].as_str() else {
                continue;
            };
            let value = if name == "OUT_DIR"
                && job.bindings.has_virtual_ws_root()
                && entry[1].is_string()
                && let Some(raw_out) = std::env::var_os("OUT_DIR")
            {
                Some(job.bindings.normalize_env_digest("OUT_DIR", Path::new(&raw_out)))
            } else {
                match entry[1].as_str() {
                    Some(hex) => Some(
                        Digest::from_hex(hex)
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
                    ),
                    None => None,
                }
            };
            if matches!(
                name,
                "CARGO_MANIFEST_DIR" | "CARGO_MANIFEST_PATH" | "OUT_DIR"
            ) && !root_tainted.contains(&Root::Ws)
            {
                root_tainted.push(Root::Ws);
            }
            reads.push(Read::Env {
                name: name.to_string(),
                value,
            });
        }
    }

    let mut artifact_paths: Vec<PathBuf> = Vec::new();
    let Ok(stdout_str) = std::str::from_utf8(stdout) else {
        return Ok(false);
    };
    let Ok(stderr_str) = std::str::from_utf8(stderr) else {
        return Ok(false);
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
    if let Some(outputs) = trace["outputs"].as_array() {
        for entry in outputs {
            if let Some(p) = entry.as_str() {
                let abs = absolutize(&cwd, Path::new(p));
                if abs.is_file() && !artifact_paths.contains(&abs) {
                    artifact_paths.push(abs);
                }
            }
        }
    }
    if let Some(explicit) = &job.explicit_output
        && explicit.is_file()
        && !artifact_paths.contains(explicit)
    {
        artifact_paths.push(explicit.clone());
    }
    for obj in rcgu_objects_for(job) {
        if obj.is_file() && !artifact_paths.contains(&obj) {
            artifact_paths.push(obj);
        }
    }
    if artifact_paths.is_empty() {
        return Ok(false);
    }

    let root_bytes = collect_root_byte_variants(&job.bindings);
    let mut members: Vec<ArchiveMember> = Vec::new();
    let mut debug_roots: Vec<Digest> = Vec::new();
    let mut output_records: Vec<Value> = Vec::new();
    let mut primary_blob: Option<Digest> = None;

    for abs in &artifact_paths {
        let Some(rpath) = path_to_rpath(abs, &job.bindings) else {
            return Ok(false);
        };
        let is_dep_info = abs.extension().and_then(|e| e.to_str()) == Some("d");
        let executable = is_executable_file(abs);
        let blob = if is_dep_info {
            let text = fs::read_to_string(abs)?;
            let norm = replace_roots_with_tokens(&text, &job.bindings, &job.extra_filename);
            store.put_bytes(norm.as_bytes())?
        } else {
            let (digest, tainted) = store.put_file_and_scan(abs, &root_bytes)?;
            for root in tainted {
                if !root_tainted.contains(&root) {
                    root_tainted.push(root);
                }
            }
            digest_cache.seed(abs, digest);
            digest
        };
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

    if job.has_debuginfo && job.is_linked && !root_tainted.contains(&Root::Target) {
        root_tainted.push(Root::Target);
    }
    for root in root_tainted {
        if let Some(digest) = job.bindings.root_value_digest(root) {
            reads.push(Read::RootValue { root, digest });
        }
    }

    let rmeta = primary_blob.unwrap_or_else(|| members[0].digest);
    let spans = store.put_bytes(b"")?;
    let diag_doc = json!({
        "stdout": replace_roots_with_tokens(stdout_str, &job.bindings, &job.extra_filename),
        "stderr": replace_roots_with_tokens(stderr_str, &job.bindings, &job.extra_filename),
        "outputs": output_records,
    });
    let diag_bytes = serde_json::to_vec(&diag_doc)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let diagnostics = store.put_bytes(&diag_bytes)?;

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
    Ok(true)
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

fn spawn_driver_traced(
    args: &[String],
    sysroot: &Path,
    trace_file: &Path,
) -> io::Result<(ExitCode, Vec<u8>, Vec<u8>, u64)> {
    let driver = driver_executable()?;
    let mut child = driver_command(&driver, sysroot)
        .args(&args[1..])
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
        return parsed.clamp(1, 8);
    }
    let Ok(budget) = live_host_budget() else {
        return 1;
    };
    if budget.cpu_slots < 4 || budget.is_squeezed() {
        return 1;
    }
    let active_threads = table.map(LeaseTable::active_thread_count).unwrap_or(0);
    if active_threads > 2 {
        return 1;
    }
    budget.cpu_slots.saturating_sub(active_threads).clamp(2, 4)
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
    let oracle = FsOracle::new(job.bindings.clone(), &store);

    match enter_singleflight(&store, job.probe_id, &oracle) {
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
        Ok(SingleflightOutcome::Produce(_producer_guard)) => {
            let forked_base = job.incremental_dir.as_deref().and_then(|inc| {
                hydrate_best_fork_session(&store, inc, job.unit_id, &job.bindings)
                    .ok()
                    .flatten()
            });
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
                .map(|r| r.load().predict(rss_key, 128 << 20))
                .unwrap_or(128 << 20);
            let lease_table = LeaseTable::open(&home).ok();
            let tail_threads = choose_tail_threads(job, lease_table.as_ref());
            let lease_guard = lease_table.as_ref().and_then(|table| {
                let req = AdmissionRequest {
                    unit: job.unit_id,
                    package_family: job.crate_name.clone(),
                    phase,
                    predicted_bytes: predicted,
                    threads: tail_threads,
                    priority: true,
                };
                table
                    .admit_blocking_with_timeout(
                        &req,
                        live_host_budget,
                        Duration::from_millis(10),
                        Some(Duration::from_secs(15)),
                    )
                    .ok()
                    .map(|(g, _, _)| g)
            });

            let trace_file = unique_staging_path(&home.join("leases"));
            let ws_virt = std::env::var_os("HSTN_VIRTUAL_WS_ROOT")
                .and_then(|v| v.into_string().ok())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "/hstn-root-ws".to_string());
            let compile_args = prepare_compile_args(effective_args, job, &ws_virt, tail_threads);
            let result = spawn_driver_traced(&compile_args, sysroot, &trace_file);
            drop(lease_guard);

            match result {
                Ok((code, stdout, stderr, max_rss)) => {
                    if code == ExitCode::SUCCESS {
                        if let Some(rss) = &rss_store {
                            let _ = rss.record(rss_key, max_rss);
                        }
                        let parsed_trace: Option<Value> = fs::read(&trace_file)
                            .ok()
                            .and_then(|b| serde_json::from_slice(&b).ok());
                        let new_session = job.incremental_dir.as_deref().and_then(|inc| {
                            let trace = parsed_trace.as_ref()?;
                            let ws_files = extract_traced_ws_files(trace, job);
                            let sid = snapshot_incremental_session(
                                &store,
                                inc,
                                &job.crate_name,
                                job.unit_id,
                                ws_files,
                            )
                            .ok()
                            .flatten();
                            let _ = prune_incremental_sessions(inc, &job.crate_name, 1);
                            sid
                        });
                        if forked_base.is_some() {
                            log_event(&format!("fork-hit {}", job.crate_name));
                        }
                        let published = parsed_trace
                            .as_ref()
                            .and_then(|trace| {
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
                            })
                            .unwrap_or(false);
                        if job.is_build_script {
                            let _ = buildscript::install_trampoline(&build_script_exe_path(job));
                        }
                        if published {
                            log_event(&format!("miss {}", job.crate_name));
                        } else {
                            log_event(&format!("private {} unshareable", job.crate_name));
                        }
                    } else {
                        log_event(&format!("private {} error", job.crate_name));
                    }
                    let _ = fs::remove_file(&trace_file);
                    code
                }
                Err(err) => {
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
        let joined = prepend_search_dirs(Some(existing.as_os_str()), &[a.clone(), b.clone()])
            .unwrap();
        let got: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert_eq!(got, vec![a, b, c]);
    }
}

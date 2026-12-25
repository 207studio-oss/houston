mod buildscript;
mod freshness;
mod paths;
mod plan;
mod settings;
mod sysroot;
mod tools;
mod trace;

use std::collections::BTreeMap;
use std::env::consts::EXE_SUFFIX;
use std::fs;
use std::io::{self, BufRead, BufReader, Read as IoRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, SystemTime};

use hstn_core::{
    AdmissionRequest, ArchiveMember, Body, CanonicalHasher, Digest, Generation, MemberKind, Phase,
    RPath, Read, Root, RssKey, ValidatedGeneration, Warmth,
};
use hstn_runtime::{
    CasStore, DigestCache, FsOracle, LeaseTable, RemoteCas, RssStore, RunEvent,
    SingleflightOutcome, enter_singleflight_with_remote, find_updated_crate_dir,
    has_active_unit_lock, hstn_home, hydrate_best_fork_session_cached, live_host_budget,
    prune_incremental_crate_dir, resolve_compiler_driver, snapshot_crate_dir_stamps,
    snapshot_incremental_session_for_dir,
};
use hstn_sys::{
    ObjectFormat, available_disk_bytes, configure_driver_environment, file_stamp, host_profile,
    install_new_inode_atomic, is_executable_file, os_bytes_to_path, unique_staging_path,
    wait_with_maxrss, write_atomic,
};
use serde_json::{Value, json};

use freshness::{modified_since, start_marker};
use paths::absolutize;
use plan::{
    CompilePlan, DebugSharing, EmitClass, ParsedJob, classify, collect_root_byte_variants,
    find_native_lib_in_dirs, path_to_rpath, prepare_compile_args, replace_roots_with_tokens,
    restore_root_tokens,
};
use settings::Settings;
use sysroot::pinned_sysroot;
use tools::{CODEGEN_ENV, env_digest};
use trace::{CompileTrace, MAX_TRACE_BYTES, NativeLibKind, TracedOutput, decode_trace};

const INTERNAL_TRACE_ENV: &str = "HSTN_INTERNAL_TRACE";
const INTERNAL_ARGS_FILE_ENV: &str = "HSTN_INTERNAL_ARGS_FILE";
const INLINE_DRIVER_ARGS_LIMIT: usize = 8 * 1024;
const INLINE_RMETA_SCAN_CAP: u64 = 16 * 1024 * 1024;
const EXIT_SUCCESS: i32 = 0;
const EXIT_FAILURE: i32 = 1;

fn child_exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(EXIT_FAILURE)
}

fn bundle_digest() -> Digest {
    Digest::from_hex(env!("HSTN_BUNDLE_HEX")).unwrap_or_else(|_| Digest::hash_bytes(b"hstn-rustc"))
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

fn driver_invocation(
    full_args: &[String],
    home: &Path,
    sysroot: &Path,
) -> io::Result<(Command, DriverArgsFile)> {
    let driver = resolve_compiler_driver(&std::env::current_exe()?)?;
    let mut cmd = Command::new(driver);
    configure_driver_environment(&mut cmd, sysroot)?;
    let args_file = attach_driver_args_with_limit(
        &mut cmd,
        full_args,
        &home.join("leases"),
        INLINE_DRIVER_ARGS_LIMIT,
    )?;
    Ok((cmd, args_file))
}

fn run_driver_passthrough(effective_args: &[String], home: &Path, sysroot: &Path) -> i32 {
    let (mut cmd, _args_file) = match driver_invocation(effective_args, home, sysroot) {
        Ok(invocation) => invocation,
        Err(err) => {
            eprintln!("hstn-rustc: {err}");
            return EXIT_FAILURE;
        }
    };
    match cmd.status() {
        Ok(status) => child_exit_code(status),
        Err(err) => {
            eprintln!("hstn-rustc: failed to launch hstn-rustc-driver: {err}");
            EXIT_FAILURE
        }
    }
}

fn run_cached_probe(
    effective_args: &[String],
    bundle: Digest,
    home: &Path,
    sysroot: &Path,
    target_spec: Option<Digest>,
) -> i32 {
    let reads_stdin = effective_args[1..].iter().any(|a| a == "-");
    let stdin_bytes = if reads_stdin {
        let mut buf = Vec::new();
        if let Err(err) = io::stdin().read_to_end(&mut buf) {
            eprintln!("hstn-rustc: cannot read stdin: {err}");
            return EXIT_FAILURE;
        }
        Some(buf)
    } else {
        None
    };

    if stdin_bytes.as_ref().is_some_and(|b| b.len() > 64 * 1024) {
        return run_driver_with_stdin(effective_args, home, sysroot, stdin_bytes.as_deref());
    }

    let mut h = CanonicalHasher::new("hstn.probe_cache.v2");
    h.digest(&bundle);
    h.digest(&env_digest(CODEGEN_ENV));
    h.opt_digest(target_spec.as_ref());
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
    let cache_path = home
        .join("probes-cache")
        .join(&key[..2])
        .join(format!("{key}.json"));

    if let Ok(bytes) = fs::read(&cache_path)
        && let Ok(doc) = serde_json::from_slice::<Value>(&bytes)
        && let (Some(stdout), Some(stderr)) = (doc["stdout"].as_str(), doc["stderr"].as_str())
    {
        let _ = io::stdout().write_all(stdout.as_bytes());
        let _ = io::stderr().write_all(stderr.as_bytes());
        return EXIT_SUCCESS;
    }

    let (mut cmd, _args_file) = match driver_invocation(effective_args, home, sysroot) {
        Ok(invocation) => invocation,
        Err(err) => {
            eprintln!("hstn-rustc: {err}");
            return EXIT_FAILURE;
        }
    };
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let Ok(mut child) = cmd.spawn() else {
        return EXIT_FAILURE;
    };
    if let Some(ref data) = stdin_bytes
        && let Some(mut stdin_pipe) = child.stdin.take()
    {
        let _ = stdin_pipe.write_all(data);
    }
    let Ok(output) = child.wait_with_output() else {
        return EXIT_FAILURE;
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
    child_exit_code(output.status)
}

fn run_driver_with_stdin(
    effective_args: &[String],
    home: &Path,
    sysroot: &Path,
    stdin_bytes: Option<&[u8]>,
) -> i32 {
    let (mut cmd, _args_file) = match driver_invocation(effective_args, home, sysroot) {
        Ok(invocation) => invocation,
        Err(err) => {
            eprintln!("hstn-rustc: {err}");
            return EXIT_FAILURE;
        }
    };
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let Ok(mut child) = cmd.spawn() else {
        return EXIT_FAILURE;
    };
    if let Some(data) = stdin_bytes
        && let Some(mut pipe) = child.stdin.take()
    {
        let _ = pipe.write_all(data);
    }
    match child.wait() {
        Ok(status) => child_exit_code(status),
        Err(_) => EXIT_FAILURE,
    }
}

fn rcgu_objects_for(job: &ParsedJob) -> Vec<PathBuf> {
    if !job.has_debuginfo && !job.is_linked {
        return Vec::new();
    }
    let prefix = format!(
        "{}{}.{}.",
        job.crate_name, job.extra_filename, job.crate_name
    );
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
    kind: MemberKind,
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
    let stream = |name: &str| {
        doc[name]
            .as_str()
            .map(|text| restore_root_tokens(text, &job.bindings, &job.extra_filename))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, format!("missing replay {name}"))
            })
    };
    let (stdout, stderr) = (stream("stdout")?, stream("stderr")?);
    let target_root = job
        .bindings
        .get(Root::Target)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing target root binding"))?;
    let allow_executable = job.is_linked || job.is_build_script;

    let mut planned = Vec::with_capacity(generation.body.members.len());
    for member in &generation.body.members {
        if member.kind == MemberKind::Executable && !allow_executable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unexpected executable output in replay manifest",
            ));
        }
        let rel = restore_root_tokens(&member.name, &job.bindings, &job.extra_filename);
        let rpath = RPath::from_utf8(Root::Target, &rel)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let dest = job.bindings.resolve(&rpath)?;
        verify_destination_within_root(&dest, target_root)?;
        planned.push(PlannedOutput {
            dest,
            blob: member.digest,
            kind: member.kind,
        });
    }

    for out in planned {
        if out.kind == MemberKind::Text {
            let raw = store.read_blob(&out.blob)?;
            let restored = restore_root_tokens(
                &String::from_utf8_lossy(&raw),
                &job.bindings,
                &job.extra_filename,
            );
            write_atomic(&out.dest, restored.as_bytes())?;
        } else {
            let blob_path = store.blob_path(&out.blob);
            let executable = out.kind == MemberKind::Executable;
            install_new_inode_atomic(&blob_path, &out.dest, executable)?;
            digest_cache.seed(&out.dest, out.blob);
        }
    }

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

fn unshareable(why: &str, path: &Path) -> io::Error {
    io::Error::other(format!("{why}: {}", path.display()))
}

fn external_read(
    job: &ParsedJob,
    path: &Path,
    digest: Option<Digest>,
    started: SystemTime,
) -> io::Result<Read> {
    let digest = digest.ok_or_else(|| unshareable("unreadable input", path))?;
    if modified_since(&fs::metadata(path)?, started)? {
        return Err(unshareable("input modified during compile", path));
    }
    let path = path_to_rpath(path, &job.bindings)
        .ok_or_else(|| unshareable("input outside all roots", path))?;
    Ok(Read::File { path, digest })
}

fn native_archive_reads(
    digest_cache: &DigestCache,
    job: &ParsedJob,
    trace: &CompileTrace,
    cwd: &Path,
    started: SystemTime,
) -> io::Result<Vec<Read>> {
    let object_format: ObjectFormat = host_profile().object_format;
    let mut reads = Vec::new();
    for lib in &trace.native_libs {
        let enters_output = job.is_linked || (job.bundles_native_static && lib.bundle);
        if !enters_output || !matches!(lib.kind, NativeLibKind::Static | NativeLibKind::Default) {
            continue;
        }
        match find_native_lib_in_dirs(lib, &job.native_search_dirs, cwd, object_format) {
            Some(found) => {
                let is_archive = lib.kind == NativeLibKind::Static
                    || found.extension().is_some_and(|e| e == "a" || e == "lib");
                if is_archive && !job.keyed_libs.contains(&found) {
                    let digest = digest_cache.hash_file(&found).ok();
                    reads.push(external_read(job, &found, digest, started)?);
                }
            }
            None if lib.kind == NativeLibKind::Static => {
                return Err(io::Error::other(format!(
                    "unresolved native static library: {}",
                    lib.name
                )));
            }
            None => {}
        }
    }
    Ok(reads)
}

fn ingest_traced_compile(
    store: &CasStore,
    digest_cache: &DigestCache,
    job: &ParsedJob,
    trace: &CompileTrace,
    stdout: &[u8],
    stderr: &[u8],
    started: SystemTime,
) -> io::Result<Generation> {
    let _gc_lease = store.shared_gc_lease()?;
    let cwd = std::env::current_dir()?;

    let mut reads: Vec<Read> = Vec::with_capacity(
        trace.files.len() + trace.inputs.len() + trace.absents.len() + trace.envs.len(),
    );
    let mut root_tainted: Vec<Root> = Vec::new();

    for (path, digest) in &trace.files {
        let rpath = path_to_rpath(path, &job.bindings)
            .ok_or_else(|| unshareable("input outside all roots", path))?;
        reads.push(Read::File {
            path: rpath,
            digest: *digest,
        });
    }

    for (path, digest) in &trace.inputs {
        reads.push(external_read(job, path, *digest, started)?);
    }
    reads.extend(native_archive_reads(
        digest_cache,
        job,
        trace,
        &cwd,
        started,
    )?);

    for path in &trace.absents {
        let rpath = path_to_rpath(path, &job.bindings)
            .ok_or_else(|| unshareable("unmappable absent path", path))?;
        reads.push(Read::Absent { path: rpath });
    }

    for (name, val) in &trace.envs {
        let value = if name == "OUT_DIR"
            && job.bindings.has_virtual_ws_root()
            && val.is_some()
            && let Some(raw_out) = std::env::var_os("OUT_DIR")
        {
            Some(
                job.bindings
                    .normalize_env_digest("OUT_DIR", Path::new(&raw_out)),
            )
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

    let stream = |bytes| {
        std::str::from_utf8(bytes)
            .map(|text| replace_roots_with_tokens(text, &job.bindings, &job.extra_filename))
            .map_err(|_| io::Error::other("non-UTF-8 compiler output"))
    };
    let diag_doc = json!({ "stdout": stream(stdout)?, "stderr": stream(stderr)? });

    if trace.outputs.is_empty() {
        return Err(io::Error::other("driver reported no outputs"));
    }
    let mut artifacts: BTreeMap<PathBuf, bool> = BTreeMap::new();
    for output in &trace.outputs {
        let (path, is_dep_info) = match output {
            TracedOutput::Binary(path) => (path, false),
            TracedOutput::DepInfo(path) => (path, true),
            TracedOutput::Stdout => {
                return Err(io::Error::other("requested output written to stdout"));
            }
        };
        let abs = absolutize(&cwd, path);
        if !abs.is_file() {
            return Err(unshareable("requested output not captured", &abs));
        }
        artifacts.insert(abs, is_dep_info);
    }
    if job.emit_class != EmitClass::CheckMetadata {
        for obj in rcgu_objects_for(job) {
            if obj.is_file() {
                artifacts.entry(obj).or_insert(false);
            }
        }
    }

    let root_bytes = collect_root_byte_variants(&job.bindings);
    let mut members: Vec<ArchiveMember> = Vec::with_capacity(artifacts.len());

    for (abs, is_dep_info) in &artifacts {
        let rpath = path_to_rpath(abs, &job.bindings)
            .filter(|rpath| rpath.root() == Root::Target)
            .ok_or_else(|| unshareable("output outside the target directory", abs))?;
        let (blob, kind) = if *is_dep_info {
            let text = fs::read_to_string(abs)?;
            let norm = replace_roots_with_tokens(&text, &job.bindings, &job.extra_filename);
            (store.put_bytes(norm.as_bytes())?, MemberKind::Text)
        } else {
            let kind = if is_executable_file(abs) {
                MemberKind::Executable
            } else {
                MemberKind::Data
            };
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
            (digest, kind)
        };
        digest_cache.seed(&store.blob_path(&blob), blob);
        let name = os_bytes_to_path(rpath.rel_bytes())?
            .into_os_string()
            .into_string()
            .map_err(|_| unshareable("non-UTF-8 output name", abs))?;
        members.push(ArchiveMember {
            name: replace_roots_with_tokens(&name, &job.bindings, &job.extra_filename),
            digest: blob,
            kind,
        });
    }

    if job.debug_sharing == DebugSharing::PinTarget && !root_tainted.contains(&Root::Target) {
        root_tainted.push(Root::Target);
    }
    for root in root_tainted {
        if let Some(digest) = job.bindings.root_value_digest(root) {
            reads.push(Read::RootValue { root, digest });
        }
    }

    let diag_bytes =
        serde_json::to_vec(&diag_doc).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let diagnostics = store.put_bytes(&diag_bytes)?;
    digest_cache.seed(&store.blob_path(&diagnostics), diagnostics);

    let generation = Generation {
        probe: job.probe_id,
        reads,
        body: Body { members },
        diagnostics,
    };
    store.publish_generation(&generation)?;
    Ok(generation)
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
    home: &Path,
    sysroot: &Path,
    trace_file: &Path,
) -> io::Result<(i32, Vec<u8>, Vec<u8>, u64)> {
    let (mut cmd, _args_file) = driver_invocation(args, home, sysroot)?;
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
    Ok((
        child_exit_code(res.status),
        stdout,
        stderr,
        res.max_rss_bytes,
    ))
}

fn build_script_exe_path(job: &ParsedJob) -> PathBuf {
    if let Some(explicit) = &job.explicit_output {
        return explicit.clone();
    }
    job.out_dir.join(format!(
        "{}{}{EXE_SUFFIX}",
        job.crate_name, job.extra_filename
    ))
}

fn choose_tail_threads(job: &ParsedJob, table: Option<&LeaseTable>, settings: &Settings) -> usize {
    if job.has_explicit_threads || !job.is_workspace_crate || job.is_build_script {
        return 1;
    }
    if let Some(threads) = settings.tail_threads {
        return threads;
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
    home: &Path,
    sysroot: &Path,
    digest_cache: &DigestCache,
    settings: &Settings,
) -> i32 {
    let remote = match RemoteCas::from_env(home) {
        Ok(remote) => remote,
        Err(err) => {
            eprintln!("hstn-rustc: {err}");
            return EXIT_FAILURE;
        }
    };
    let store = match CasStore::open(home.to_path_buf()) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("hstn-rustc: cannot open store {}: {err}", home.display());
            return EXIT_FAILURE;
        }
    };
    let oracle = FsOracle::new(job.bindings.clone(), &store).with_digest_cache(digest_cache);

    match enter_singleflight_with_remote(&store, job.probe_id, &oracle, remote.as_ref()) {
        Ok(SingleflightOutcome::Replayed(valid)) => {
            if let Err(err) = replay_generation(&store, digest_cache, job, &valid) {
                eprintln!("hstn-rustc: cannot replay {}: {err}", job.crate_name);
                return EXIT_FAILURE;
            }
            if job.is_build_script {
                let _ = buildscript::install_trampoline(&build_script_exe_path(job));
            }
            settings.log(RunEvent::Hit(job.crate_name.clone()));
            EXIT_SUCCESS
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
                Warmth::Warm
            } else {
                Warmth::Cold
            };
            let rss_store = RssStore::open(home).ok();
            let rss_key = RssKey {
                unit: job.unit_id,
                phase,
                warmth,
            };
            let predicted = rss_store
                .as_ref()
                .map(|r| r.predict(rss_key, 128 << 20))
                .unwrap_or(128 << 20);
            let lease_table = LeaseTable::open(home);
            let requested_threads = choose_tail_threads(job, lease_table.as_ref().ok(), settings);
            let admission = lease_table.and_then(|table| {
                let req = AdmissionRequest {
                    unit: job.unit_id,
                    phase,
                    predicted_bytes: predicted,
                    threads: requested_threads,
                };
                table.admit_adaptive(
                    &req,
                    live_host_budget,
                    Duration::from_millis(10),
                    Some(Duration::from_secs(3)),
                )
            });
            let (lease_guard, tail_threads) = match admission {
                Ok((guard, _, threads, _)) => (Some(guard), threads),
                Err(err) => {
                    settings.log(RunEvent::Unleased {
                        crate_name: job.crate_name.clone(),
                        reason: err.to_string(),
                    });
                    (None, requested_threads)
                }
            };

            let trace_file = unique_staging_path(&home.join("leases"));
            let ws_virt = std::env::var_os("HSTN_VIRTUAL_WS_ROOT")
                .and_then(|v| v.into_string().ok())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "/hstn-root-ws".to_string());
            let mut compile_args =
                prepare_compile_args(effective_args, job, &ws_virt, tail_threads);
            if let Some(ref iso) = isolated_inc {
                compile_args = rewrite_incremental_arg(&compile_args, iso);
            }
            let started = start_marker(&home.join("leases"));
            let result = spawn_driver_traced(&compile_args, home, sysroot, &trace_file);
            drop(lease_guard);

            match result {
                Ok((code, stdout, stderr, max_rss)) => {
                    let mut exit = code;
                    let mut published_gen: Option<Generation> = None;
                    if code == EXIT_SUCCESS {
                        if let Some(rss) = &rss_store {
                            let _ = rss.record(rss_key, max_rss);
                        }
                        let min_free_disk = settings.min_free_disk_bytes;
                        if settings.auto_gc {
                            let under_min_free = min_free_disk > 0
                                && available_disk_bytes(home)
                                    .is_ok_and(|free| free < min_free_disk);
                            let _ = if under_min_free {
                                store.try_gc_nonblocking(settings.cap_bytes)
                            } else {
                                store.gc_if_over_cap(settings.cap_bytes)
                            };
                        }
                        let low_disk = min_free_disk > 0
                            && available_disk_bytes(home)
                                .ok()
                                .is_some_and(|free| free < min_free_disk);
                        if low_disk {
                            if let Some(ref iso) = isolated_inc {
                                let _ = fs::remove_dir_all(iso);
                            }
                            if forked_base.is_some() {
                                settings.log(RunEvent::ForkHit(job.crate_name.clone()));
                            }
                            settings.log(RunEvent::Private {
                                crate_name: job.crate_name.clone(),
                                reason: "low-disk".into(),
                            });
                        } else {
                            let parsed_trace = read_bounded_trace(&trace_file);
                            let snapshot = match (
                                isolated_inc.is_none(),
                                job.incremental_dir.as_deref(),
                                parsed_trace.as_ref().ok(),
                            ) {
                                (true, Some(inc), Some(trace)) => {
                                    let ws_files = extract_traced_ws_files(trace, job);
                                    let exact_dir = before_stamps.as_ref().and_then(|before| {
                                        find_updated_crate_dir(inc, &job.crate_name, before)
                                    });
                                    let snapshot = snapshot_incremental_session_for_dir(
                                        &store,
                                        inc,
                                        &job.crate_name,
                                        exact_dir.as_deref(),
                                        job.unit_id,
                                        ws_files,
                                    );
                                    if let Some(dir_name) = exact_dir.as_deref() {
                                        let _ = prune_incremental_crate_dir(inc, dir_name, 1);
                                    }
                                    snapshot
                                }
                                _ => Ok(None),
                            };
                            let new_session = match snapshot {
                                Ok(session) => session,
                                Err(err) => {
                                    if err.kind() == io::ErrorKind::InvalidInput {
                                        eprintln!("hstn-rustc: {err}");
                                        exit = EXIT_FAILURE;
                                    }
                                    None
                                }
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
                                settings.log(RunEvent::ForkHit(job.crate_name.clone()));
                            }
                            let ingested = if exit == EXIT_SUCCESS {
                                parsed_trace.and_then(|trace| {
                                    ingest_traced_compile(
                                        &store,
                                        digest_cache,
                                        job,
                                        &trace,
                                        &stdout,
                                        &stderr,
                                        started?,
                                    )
                                })
                            } else {
                                Err(io::Error::other("session snapshot rejected"))
                            };
                            if job.is_build_script {
                                let _ =
                                    buildscript::install_trampoline(&build_script_exe_path(job));
                            }
                            match ingested {
                                Ok(generation) => {
                                    settings.log(RunEvent::Miss(job.crate_name.clone()));
                                    published_gen = Some(generation);
                                }
                                Err(err) => settings.log(RunEvent::Private {
                                    crate_name: job.crate_name.clone(),
                                    reason: format!("unshareable: {err}"),
                                }),
                            }
                        }
                    } else {
                        if let Some(ref iso) = isolated_inc {
                            let _ = fs::remove_dir_all(iso);
                        }
                        settings.log(RunEvent::Private {
                            crate_name: job.crate_name.clone(),
                            reason: "error".into(),
                        });
                    }
                    let _ = fs::remove_file(&trace_file);
                    drop(producer_guard);
                    if let (Some(remote_cas), Some(gen_to_push)) =
                        (remote.as_ref(), published_gen.as_ref())
                    {
                        let _ = remote_cas.push_generation(&store, gen_to_push);
                    }
                    exit
                }
                Err(err) => {
                    if let Some(ref iso) = isolated_inc {
                        let _ = fs::remove_dir_all(iso);
                    }
                    let _ = fs::remove_file(&trace_file);
                    eprintln!("hstn-rustc: driver compile spawn failed: {err}");
                    EXIT_FAILURE
                }
            }
        }
        Err(err) => {
            eprintln!(
                "hstn-rustc: singleflight for {} failed: {err}",
                job.crate_name
            );
            EXIT_FAILURE
        }
    }
}

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let settings = match Settings::load() {
        Ok(settings) => settings,
        Err(err) => {
            eprintln!("hstn-rustc: {err}");
            return EXIT_FAILURE;
        }
    };
    let home = match hstn_home() {
        Ok(home) => home,
        Err(err) => {
            eprintln!("hstn-rustc: {err}");
            return EXIT_FAILURE;
        }
    };
    let os_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if let Some(argv0) = os_args.first().map(PathBuf::from)
        && buildscript::is_trampoline_invocation(&argv0)
    {
        return buildscript::run_trampoline(
            &argv0,
            os_args.into_iter().skip(1).collect(),
            home,
            bundle_digest(),
            &settings,
        );
    }

    let raw_args: Vec<String> = os_args
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let sysroot = match pinned_sysroot() {
        Ok(root) => root,
        Err(err) => {
            eprintln!("hstn-rustc: {err}");
            return EXIT_FAILURE;
        }
    };
    let effective_args = with_default_sysroot(&raw_args, &sysroot);
    let bundle = bundle_digest();
    let digest_cache = DigestCache::open(&home);

    match classify(&effective_args, bundle, &sysroot, &digest_cache, &settings) {
        CompilePlan::Probe { target_spec } => {
            settings.log(RunEvent::Probe);
            run_cached_probe(&effective_args, bundle, &home, &sysroot, target_spec)
        }
        CompilePlan::Private { crate_name, reason } => {
            settings.log(RunEvent::Private { crate_name, reason });
            run_driver_passthrough(&effective_args, &home, &sysroot)
        }
        CompilePlan::Shareable(job) => run_shareable(
            &job,
            &effective_args,
            &home,
            &sysroot,
            &digest_cache,
            &settings,
        ),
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
            files: vec![(
                PathBuf::from("src/lib.rs"),
                Digest::hash_bytes(b"fn a() {}"),
            )],
            inputs: vec![
                (PathBuf::from("data.txt"), Some(Digest::hash_bytes(b"data"))),
                (PathBuf::from("assets"), None),
            ],
            absents: vec![PathBuf::from("src/missing.rs")],
            envs: vec![
                ("FOO".into(), Some(Digest::hash_bytes(b"bar"))),
                ("UNSET".into(), None),
            ],
            native_libs: vec![trace::NativeLibSpec {
                name: "val".into(),
                kind: NativeLibKind::Static,
                verbatim: false,
                bundle: true,
            }],
            outputs: vec![
                TracedOutput::Binary(PathBuf::from("target/debug/deps/libdemo.rmeta")),
                TracedOutput::DepInfo(PathBuf::from("target/debug/deps/demo.d")),
                TracedOutput::Stdout,
            ],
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
            bundles_native_static: false,
            native_search_dirs: Vec::new(),
            keyed_libs: Default::default(),
        };

        let diagnostics = store
            .put_bytes(&serde_json::to_vec(&json!({"stdout":"","stderr":""})).unwrap())
            .unwrap();
        for (name, kind) in [
            ("../ws/pwn.rs", MemberKind::Data),
            ("libdemo.rmeta", MemberKind::Executable),
        ] {
            let generation = Generation {
                probe: probe_id,
                reads: vec![],
                body: Body {
                    members: vec![ArchiveMember {
                        name: name.into(),
                        digest: blob,
                        kind,
                    }],
                },
                diagnostics,
            };
            let valid = hstn_core::validate(generation, &oracle).unwrap();
            assert!(replay_generation(&store, &digest_cache, &job, &valid).is_err());
        }
        assert!(!ws.join("pwn.rs").exists());
        assert!(!tgt.join("libdemo.rmeta").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}

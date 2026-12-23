use std::ffi::OsString;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;

use hstn_runtime::{
    CasServerConfig, CasStore, RemoteCas, RemoteConfig, RemoteEndpoint, RssStore,
    configured_cap_bytes, configured_min_free_disk_bytes, live_host_budget, parse_byte_size,
    serve_cas_blocking,
};
use hstn_sys::{
    available_disk_bytes, host_profile, is_executable_file, memory_snapshot, unique_staging_path,
    wait_with_maxrss,
};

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

fn cargo_config_path() -> Option<PathBuf> {
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|h| PathBuf::from(h).join(".cargo"))
        })?;
    for name in ["config.toml", "config"] {
        let candidate = cargo_home.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: &[(&str, u64)] = &[
        ("GiB", 1 << 30),
        ("MiB", 1 << 20),
        ("KiB", 1 << 10),
    ];
    for &(unit, scale) in UNITS {
        if bytes >= scale {
            return format!("{:.1} {unit}", bytes as f64 / scale as f64);
        }
    }
    format!("{bytes} B")
}

fn cmd_status(home: &Path, args: &[OsString]) -> io::Result<()> {
    let exact = args.iter().any(|a| a == "--exact");
    let store = CasStore::open(home.to_path_buf())?;
    let usage = if exact {
        store.usage()?
    } else {
        store.usage_fast()?
    };
    let profile = host_profile();
    let snap = memory_snapshot()?;
    let rss = RssStore::open(home)?;

    println!("houston (hstn) {}", env!("CARGO_PKG_VERSION"));
    println!(
        "host: {}-{} · object={:?} · debug={:?} · linker={:?}",
        profile.os, profile.arch, profile.object_format, profile.debug_format, profile.linker
    );
    println!("home: {}", home.display());
    println!(
        "memory: {} available / {} total · swap {} · pressure {:?}",
        human_bytes(snap.available_bytes),
        human_bytes(snap.total_bytes),
        human_bytes(snap.swap_used_bytes),
        snap.pressure
    );
    println!(
        "store: {} in {} blobs, {} generations, {} sessions, {} views · cap {}",
        human_bytes(usage.blob_bytes),
        usage.blob_count,
        usage.generation_count,
        usage.session_count,
        usage.view_count,
        human_bytes(configured_cap_bytes())
    );
    if let Ok(free_disk) = available_disk_bytes(home) {
        println!(
            "disk: {} free · min_free {}",
            human_bytes(free_disk),
            human_bytes(configured_min_free_disk_bytes())
        );
    }
    println!("rss peaks tracked: {}", rss.entry_count());
    match RemoteConfig::from_env() {
        None => println!("remote: disabled"),
        Some(Err(err)) => println!("remote: invalid ({err})"),
        Some(Ok(cfg)) => {
            let mode = if cfg.writable { "read-write" } else { "read-only" };
            let remote = RemoteCas::new(cfg.clone()).with_local_home(home);
            println!(
                "remote: {} · mode={mode} · health={:?}",
                cfg.endpoint.display_sanitized(),
                remote.probe_health()
            );
        }
    }
    Ok(())
}

fn cmd_du(home: &Path, args: &[OsString]) -> io::Result<()> {
    let exact = args.iter().any(|a| a == "--exact");
    let store = CasStore::open(home.to_path_buf())?;
    let usage = if exact {
        store.usage()?
    } else {
        store.usage_fast()?
    };
    println!(
        "store: {} in {} blobs, {} generations, {} sessions, {} views · cap {}",
        human_bytes(usage.blob_bytes),
        usage.blob_count,
        usage.generation_count,
        usage.session_count,
        usage.view_count,
        human_bytes(configured_cap_bytes())
    );
    Ok(())
}

fn cmd_gc(home: &Path, args: &[OsString]) -> io::Result<()> {
    let mut cap = configured_cap_bytes();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--cap" {
            let Some(val) = args.get(i + 1).and_then(|v| v.to_str()) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--cap requires a byte size (e.g. 8G)",
                ));
            };
            cap = parse_byte_size(val).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("invalid --cap: {val}"))
            })?;
            i += 2;
            continue;
        }
        i += 1;
    }
    let store = CasStore::open(home.to_path_buf())?;
    let report = store.gc(cap, &[])?;
    println!(
        "hstn gc: {} -> {} · {} generations, {} sessions, {} buildscripts, {} blobs removed · cap {}",
        human_bytes(report.bytes_before),
        human_bytes(report.bytes_after),
        report.removed_generations,
        report.removed_sessions,
        report.removed_buildscripts,
        report.removed_blobs,
        human_bytes(cap)
    );
    Ok(())
}

fn cmd_verify(home: &Path) -> io::Result<ExitCode> {
    let store = CasStore::open(home.to_path_buf())?;
    let report = store.verify_integrity()?;
    println!(
        "hstn verify: {} blobs ({} corrupt), {} generations ({} corrupt)",
        report.checked_blobs,
        report.corrupt_blobs.len(),
        report.checked_generations,
        report.corrupt_generations.len()
    );
    for digest in &report.corrupt_blobs {
        eprintln!("hstn verify: corrupt blob {digest}");
    }
    for path in &report.corrupt_generations {
        eprintln!("hstn verify: corrupt generation {}", path.display());
    }
    if report.corrupt_blobs.is_empty() && report.corrupt_generations.is_empty() {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

fn cmd_doctor(home: &Path) -> io::Result<()> {
    let store = CasStore::open(home.to_path_buf())?;
    let profile = host_profile();
    let budget = live_host_budget()?;
    let usage = store.usage_fast()?;
    let rss = RssStore::open(home)?;

    println!("hstn doctor");
    println!(
        "  platform: {}-{} ({:?}, {:?}, {:?})",
        profile.os, profile.arch, profile.object_format, profile.debug_format, profile.linker
    );
    println!(
        "  budget: effective_limit={} available={} cpu_slots={} pressure={:?}",
        human_bytes(budget.effective_limit()),
        human_bytes(budget.available_bytes),
        budget.cpu_slots,
        budget.pressure
    );
    println!(
        "  store: {} ({} blobs, {} generations, {} tracked rss keys)",
        human_bytes(usage.blob_bytes),
        usage.blob_count,
        usage.generation_count,
        rss.entry_count()
    );
    let cap = configured_cap_bytes();
    if usage.blob_bytes > cap {
        println!(
            "  warning: store ({}) exceeds cap ({}); run `hstn gc` to reclaim space",
            human_bytes(usage.blob_bytes),
            human_bytes(cap)
        );
    }
    let min_free_disk = configured_min_free_disk_bytes();
    if let Ok(free_disk) = available_disk_bytes(home) {
        println!(
            "  disk: {} free (min_free={})",
            human_bytes(free_disk),
            human_bytes(min_free_disk)
        );
        if min_free_disk > 0 && free_disk < min_free_disk {
            println!(
                "  warning: free disk space ({}) is below HSTN_MIN_FREE_DISK ({}); CAS writes will be skipped until space is freed",
                human_bytes(free_disk),
                human_bytes(min_free_disk)
            );
        }
    }
    match RemoteConfig::from_env() {
        None => println!("  remote: disabled"),
        Some(Err(err)) => println!("  remote: invalid ({err})"),
        Some(Ok(cfg)) => {
            let mode = if cfg.writable { "read-write" } else { "read-only" };
            let remote = RemoteCas::new(cfg.clone()).with_local_home(home);
            println!(
                "  remote: {} · mode={mode} · auth={} · health={:?}",
                cfg.endpoint.display_sanitized(),
                if cfg.has_token() { "bearer" } else { "none" },
                remote.probe_health()
            );
            if matches!(cfg.endpoint, RemoteEndpoint::Http { .. }) && cfg.has_token() {
                println!(
                    "  warning: remote CAS sends bearer credentials over plaintext HTTP (use only on trusted networks or TLS tunnels)"
                );
            }
        }
    }

    if let Some(cfg) = cargo_config_path()
        && let Ok(text) = fs::read_to_string(&cfg)
    {
        let mut warned = false;
        if text.contains("line-tables-only") {
            warned = true;
            println!(
                "  warning: global cargo config ({}) sets debug=\"line-tables-only\", which can override workspace debug=0 profiles and enlarge objects/RSS",
                cfg.display()
            );
        }
        if text.contains("incremental = false") || text.contains("incremental=false") {
            warned = true;
            println!(
                "  warning: global cargo config ({}) sets incremental=false, which disables cross-worktree forked incremental sessions",
                cfg.display()
            );
        }
        if let Some(val) = cargo_config_key(&text, "rustc") {
            warned = true;
            println!(
                "  warning: global cargo config ({}) sets rustc = {} (hstn cargo overrides it via RUSTC/CARGO_BUILD_RUSTC)",
                cfg.display(),
                val
            );
        }
        if let Some(val) = cargo_config_key(&text, "target-dir") {
            warned = true;
            println!(
                "  warning: global cargo config ({}) sets shared target-dir = {} (isolate CARGO_TARGET_DIR per worktree for heavy parallel builds)",
                cfg.display(),
                val
            );
        }
        if !warned {
            println!("  cargo config: {} (ok)", cfg.display());
        }
    }

    if let Some(first_cargo) = first_cargo_in_path()
        && is_shell_script(&first_cargo)
    {
        println!(
            "  note: first cargo in PATH ({}) is a shell wrapper; hstn cargo bypasses it automatically",
            first_cargo.display()
        );
    }

    match resolve_hstn_rustc() {
        Ok(driver) => {
            let sysroot = resolve_driver_sysroot(&driver);
            let cargo_bin = resolve_cargo_bin(sysroot.as_deref(), false)?;
            let rustdoc_bin = resolve_rustdoc_bin(sysroot.as_deref());
            let rustc_ver = query_tool_version(&driver);
            let cargo_ver = query_tool_version(&cargo_bin);
            let rustdoc_ver = rustdoc_bin.as_deref().and_then(query_tool_version);
            println!(
                "  toolchain: rustc={} ({})",
                driver.display(),
                rustc_ver.as_deref().unwrap_or("unknown")
            );
            println!(
                "  cargo: {} ({})",
                cargo_bin.display(),
                cargo_ver.as_deref().unwrap_or("unknown")
            );
            match (&rustdoc_bin, &rustdoc_ver) {
                (Some(rd), Some(ver)) => println!("  rustdoc: {} ({ver})", rd.display()),
                (Some(rd), None) => println!("  rustdoc: {} (unknown)", rd.display()),
                (None, _) => println!("  warning: matching rustdoc not found in hstn-rustc sysroot"),
            }
            if let (Some(rv), Some(dv)) = (
                rustc_ver.as_deref().and_then(extract_version_token),
                rustdoc_ver.as_deref().and_then(extract_version_token),
            ) && rv != dv
            {
                println!(
                    "  warning: toolchain mismatch between hstn-rustc ({rv}) and rustdoc ({dv})"
                );
            }
            if let (Some(rv), Some(cv)) = (
                rustc_ver.as_deref().and_then(extract_version_token),
                cargo_ver.as_deref().and_then(extract_version_token),
            ) && rv.contains("nightly") != cv.contains("nightly")
            {
                println!(
                    "  warning: channel mismatch between hstn-rustc ({rv}) and cargo ({cv})"
                );
            }
        }
        Err(err) => {
            println!("  warning: hstn-rustc unresolved ({err})");
        }
    }
    Ok(())
}

fn cargo_config_key(text: &str, key: &str) -> Option<String> {
    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        if lhs.trim() == key {
            let val = rhs.trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn is_shell_script(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 2];
    f.read_exact(&mut magic).is_ok() && magic == *b"#!"
}

fn first_cargo_in_path() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let bin_name = format!("cargo{}", std::env::consts::EXE_SUFFIX);
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(&bin_name);
        if is_runnable_driver(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn find_real_cargo_in_path() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let bin_name = format!("cargo{}", std::env::consts::EXE_SUFFIX);
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(&bin_name);
        if is_runnable_driver(&candidate) && !is_shell_script(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn resolve_driver_sysroot(driver: &Path) -> Option<PathBuf> {
    if let Some(sr) = std::env::var_os("HSTN_SYSROOT").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(sr);
        if p.is_dir() {
            return Some(p);
        }
    }
    let out = Command::new(driver).args(["--print", "sysroot"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let p = PathBuf::from(trimmed);
    p.is_dir().then_some(p)
}

fn resolve_rustdoc_bin(sysroot: Option<&Path>) -> Option<PathBuf> {
    if let Some(rd) = std::env::var_os("HSTN_RUSTDOC").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(rd);
        if is_runnable_driver(&p) {
            return Some(p);
        }
    }
    let sr = sysroot?;
    let candidate = sr
        .join("bin")
        .join(format!("rustdoc{}", std::env::consts::EXE_SUFFIX));
    is_runnable_driver(&candidate).then_some(candidate)
}

fn resolve_cargo_bin(sysroot: Option<&Path>, explicit_toolchain_arg: bool) -> io::Result<PathBuf> {
    if let Some(explicit) = std::env::var_os("HSTN_CARGO").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(explicit);
        if path.components().count() > 1 && is_runnable_driver(&path) {
            return Ok(path);
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "HSTN_CARGO must point to an executable Cargo path",
        ));
    }
    if !explicit_toolchain_arg
        && let Some(sr) = sysroot
    {
        let candidate = sr.join("bin").join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
        if is_runnable_driver(&candidate) && !is_shell_script(&candidate) {
            return Ok(candidate);
        }
    }
    find_real_cargo_in_path().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "no Cargo binary found; set HSTN_CARGO")
    })
}

fn query_tool_version(bin: &Path) -> Option<String> {
    let out = Command::new(bin)
        .env("HSTN_CARGO_ACTIVE", "1")
        .arg("--version")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8(out.stdout)
        .ok()?
        .lines()
        .next()?
        .trim()
        .to_string();
    (!line.is_empty()).then_some(line)
}

fn extract_version_token(version_line: &str) -> Option<&str> {
    version_line.split_whitespace().nth(1)
}

#[derive(Default)]
struct RunEventCounts {
    hit: usize,
    fork: usize,
    miss: usize,
    private: usize,
}

fn parse_run_log_counts(path: &Path, start_offset: u64) -> RunEventCounts {
    let Ok(bytes) = fs::read(path) else {
        return RunEventCounts::default();
    };
    let slice = bytes.get(start_offset as usize..).unwrap_or(&[]);
    let text = String::from_utf8_lossy(slice);
    let mut counts = RunEventCounts::default();
    for line in text.lines() {
        if line.starts_with("hit ") {
            counts.hit += 1;
        } else if line.starts_with("fork-hit ") {
            counts.fork += 1;
        } else if line.starts_with("miss ") {
            counts.miss += 1;
        } else if line.starts_with("private ") {
            counts.private += 1;
        }
    }
    counts
}

fn is_runnable_driver(path: &Path) -> bool {
    path.is_file()
        && is_executable_file(path)
        && !path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
}

fn resolve_hstn_rustc() -> io::Result<PathBuf> {
    if let Some(driver) = std::env::var_os("HSTN_RUSTC").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(driver);
        if is_runnable_driver(&path) {
            return Ok(path);
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "HSTN_RUSTC does not point to an executable file: {} (refusing to fall back to stock rustc)",
                path.display()
            ),
        ));
    }
    let sibling = std::env::current_exe()?
        .parent()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "hstn executable has no parent directory",
            )
        })?
        .join(format!("hstn-rustc{}", std::env::consts::EXE_SUFFIX));
    if is_runnable_driver(&sibling) {
        return Ok(sibling);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "executable hstn-rustc not found at {} and HSTN_RUSTC is unset (refusing to fall back to stock rustc)",
            sibling.display()
        ),
    ))
}

fn first_cargo_subcommand(args: &[OsString]) -> Option<&str> {
    args.iter()
        .filter_map(|a| a.to_str())
        .find(|s| !s.starts_with('+') && !s.starts_with('-'))
}

fn ensure_rustc_named_driver(home: &Path, driver: &Path) -> io::Result<PathBuf> {
    if driver.file_stem() == Some(std::ffi::OsStr::new("rustc")) {
        return Ok(driver.to_path_buf());
    }
    let shims_dir = home.join("shims");
    fs::create_dir_all(&shims_dir)?;
    let shim = shims_dir.join(format!("rustc{}", std::env::consts::EXE_SUFFIX));
    let target = fs::canonicalize(driver).unwrap_or_else(|_| driver.to_path_buf());
    #[cfg(unix)]
    {
        if fs::read_link(&shim).ok().as_deref() != Some(target.as_path()) {
            let stage = unique_staging_path(&shims_dir);
            std::os::unix::fs::symlink(&target, &stage)?;
            if let Err(err) = fs::rename(&stage, &shim) {
                let _ = fs::remove_file(&stage);
                return Err(err);
            }
        }
    }
    #[cfg(windows)]
    {
        let needs_update = match (fs::metadata(&shim), fs::metadata(&target)) {
            (Ok(a), Ok(b)) => a.len() != b.len() || a.modified().ok() != b.modified().ok(),
            _ => true,
        };
        if needs_update {
            let stage = unique_staging_path(&shims_dir);
            if fs::hard_link(&target, &stage).is_err() {
                fs::copy(&target, &stage)?;
            }
            if fs::rename(&stage, &shim).is_err() {
                let _ = fs::remove_file(&shim);
                if let Err(err) = fs::rename(&stage, &shim) {
                    let _ = fs::remove_file(&stage);
                    return Err(err);
                }
            }
        }
    }
    Ok(shim)
}

fn sibling_driver_bin(driver: &Path) -> Option<PathBuf> {
    let sibling = driver
        .parent()?
        .join(format!("hstn-rustc-driver{}", std::env::consts::EXE_SUFFIX));
    is_runnable_driver(&sibling).then_some(sibling)
}

fn cmd_cargo(home: &Path, args: &[OsString]) -> io::Result<ExitCode> {
    if std::env::var_os("HSTN_CARGO_ACTIVE").is_some() {
        return Err(io::Error::other("recursive hstn cargo invocation"));
    }
    let mut no_reuse = false;
    let mut virtual_ws = false;
    let mut checksum_freshness = false;
    let mut fast_linker = false;
    let mut backend = "llvm".to_string();
    let mut cargo_args: Vec<OsString> = Vec::with_capacity(args.len() + 4);
    let mut parsing_hstn_flags = true;
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if parsing_hstn_flags {
            if arg == "--no-reuse" {
                no_reuse = true;
                i += 1;
                continue;
            }
            if arg == "--virtual-ws" {
                virtual_ws = true;
                i += 1;
                continue;
            }
            if arg == "--checksum-freshness" {
                checksum_freshness = true;
                i += 1;
                continue;
            }
            if arg == "--fast-linker" {
                fast_linker = true;
                i += 1;
                continue;
            }
            if let Some(s) = arg.to_str()
                && let Some(val) = s.strip_prefix("--backend=")
            {
                backend = val.to_string();
                i += 1;
                continue;
            }
            if arg == "--backend" {
                let Some(val) = args.get(i + 1).and_then(|v| v.to_str()) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--backend requires llvm or cranelift",
                    ));
                };
                backend = val.to_string();
                i += 2;
                continue;
            }
        }
        parsing_hstn_flags = false;
        cargo_args.push(arg.clone());
        i += 1;
    }
    if !matches!(backend.as_str(), "llvm" | "cranelift") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsupported --backend={backend} (expected llvm or cranelift)"),
        ));
    }
    if cargo_args.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: hstn cargo [--no-reuse] [--virtual-ws] [--checksum-freshness] [--fast-linker] [--backend=llvm|cranelift] <cargo-args...>",
        ));
    }

    let insert_at = cargo_args
        .first()
        .and_then(|a| a.to_str())
        .is_some_and(|s| s.starts_with('+')) as usize;
    let mut z_offset = insert_at;
    if checksum_freshness {
        cargo_args.insert(z_offset, OsString::from("-Z"));
        cargo_args.insert(z_offset + 1, OsString::from("checksum-freshness"));
        z_offset += 2;
    }
    if backend == "cranelift" {
        cargo_args.insert(z_offset, OsString::from("-Z"));
        cargo_args.insert(z_offset + 1, OsString::from("codegen-backend"));
    }

    let driver = resolve_hstn_rustc()?;
    let sysroot = resolve_driver_sysroot(&driver);
    let cargo_bin = resolve_cargo_bin(sysroot.as_deref(), insert_at > 0)?;
    let rustdoc_bin = resolve_rustdoc_bin(sysroot.as_deref());
    let rustc_env_path = if first_cargo_subcommand(&cargo_args) == Some("clippy") {
        ensure_rustc_named_driver(home, &driver)?
    } else {
        driver.clone()
    };

    let external_log = std::env::var_os("HSTN_RUN_LOG")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let (run_log_path, run_log_offset, owns_run_log) = match external_log {
        Some(path) => {
            let offset = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            (path, offset, false)
        }
        None => {
            let leases_dir = home.join("leases");
            let _ = fs::create_dir_all(&leases_dir);
            (unique_staging_path(&leases_dir), 0, true)
        }
    };

    let started = Instant::now();
    let mut cmd = Command::new(&cargo_bin);
    cmd.args(&cargo_args)
        .env("HSTN_CARGO_ACTIVE", "1")
        .env("HSTN_HOME", home)
        .env("HSTN_RUN_LOG", &run_log_path)
        .env("RUSTC", &rustc_env_path)
        .env("CARGO_BUILD_RUSTC", &rustc_env_path)
        .env("RUSTC_WRAPPER", "")
        .env("CARGO_BUILD_RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "")
        .env("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER", "");
    if rustc_env_path != driver
        && std::env::var_os("HSTN_RUSTC_DRIVER")
            .filter(|v| !v.is_empty())
            .is_none()
        && let Some(sibling) = sibling_driver_bin(&driver)
    {
        cmd.env("HSTN_RUSTC_DRIVER", sibling);
    }
    if insert_at == 0
        && let Some(ref sr) = sysroot
    {
        let sr_bin = sr.join("bin");
        if sr_bin.is_dir() {
            let mut paths = vec![sr_bin];
            if let Some(existing) = std::env::var_os("PATH") {
                paths.extend(std::env::split_paths(&existing));
            }
            if let Ok(joined) = std::env::join_paths(paths) {
                cmd.env("PATH", joined);
            }
        }
    }
    if let Some(ref rustdoc) = rustdoc_bin {
        cmd.env("RUSTDOC", rustdoc)
            .env("CARGO_BUILD_RUSTDOC", rustdoc);
    }
    if no_reuse {
        cmd.env("HSTN_NO_REUSE", "1");
    }
    if virtual_ws {
        cmd.env("HSTN_VIRTUAL_WS_ROOT", "/hstn-virtual-ws");
    }
    if checksum_freshness {
        cmd.env("CARGO_UNSTABLE_CHECKSUM_FRESHNESS", "true")
            .env("CARGO_BUILD_FINGERPRINT", "content");
    }
    if fast_linker {
        cmd.env("HSTN_FAST_LINKER", "1");
    }
    if backend == "cranelift" {
        cmd.env("CARGO_PROFILE_DEV_CODEGEN_BACKEND", "cranelift")
            .env("CARGO_PROFILE_DEV_BUILD_OVERRIDE_CODEGEN_BACKEND", "llvm");
    }
    let child = cmd.spawn()?;
    let res = wait_with_maxrss(child)?;
    let counts = parse_run_log_counts(&run_log_path, run_log_offset);
    if owns_run_log {
        let _ = fs::remove_file(&run_log_path);
    }
    let cache_summary = if counts.private > 0 {
        format!(
            "hit={} fork={} miss={} private={}",
            counts.hit, counts.fork, counts.miss, counts.private
        )
    } else {
        format!(
            "hit={} fork={} miss={}",
            counts.hit, counts.fork, counts.miss
        )
    };
    eprintln!(
        "hstn: {:.2} s · peak {} · {} · reuse={} · virtual_ws={} · checksum={} · backend={}",
        started.elapsed().as_secs_f64(),
        human_bytes(res.max_rss_bytes),
        cache_summary,
        if no_reuse { "off" } else { "on" },
        if virtual_ws { "on" } else { "off" },
        if checksum_freshness { "on" } else { "off" },
        backend
    );
    if std::env::var_os("HSTN_AUTO_GC").is_none_or(|v| v != "0")
        && let Ok(store) = CasStore::open(home.to_path_buf())
    {
        let cap = configured_cap_bytes();
        let threshold = cap.saturating_add(cap / 4);
        if store
            .estimated_blob_bytes()
            .is_some_and(|est| est > threshold)
            && let Ok(Some(rep)) = store.try_gc_nonblocking(cap, &[])
            && (rep.removed_blobs > 0 || rep.removed_generations > 0 || rep.removed_sessions > 0)
        {
            eprintln!(
                "hstn auto-gc: {} -> {} · {} blobs removed · cap {}",
                human_bytes(rep.bytes_before),
                human_bytes(rep.bytes_after),
                rep.removed_blobs,
                human_bytes(cap)
            );
        }
    }
    Ok(ExitCode::from(res.status.code().unwrap_or(1) as u8))
}

fn cmd_serve(home: &Path, args: &[OsString]) -> io::Result<()> {
    let mut bind = "127.0.0.1:7878".to_string();
    let mut dir = home.join("remote-server");
    let mut token = std::env::var("HSTN_SERVE_TOKEN")
        .ok()
        .filter(|t| !t.is_empty());
    let mut i = 0usize;
    while i < args.len() {
        match args[i].to_str() {
            Some("--bind") => {
                let Some(val) = args.get(i + 1).and_then(|v| v.to_str()) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--bind requires HOST:PORT (e.g. 127.0.0.1:7878)",
                    ));
                };
                bind = val.to_string();
                i += 2;
            }
            Some("--dir") => {
                let Some(val) = args.get(i + 1) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--dir requires a storage directory path",
                    ));
                };
                dir = PathBuf::from(val);
                i += 2;
            }
            Some("--token") => {
                let Some(val) = args.get(i + 1).and_then(|v| v.to_str()) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--token requires a bearer token string",
                    ));
                };
                token = Some(val.to_string());
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }
    serve_cas_blocking(CasServerConfig::new(bind, dir).with_token(token))
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: hstn <status | du | gc [--cap SIZE] | doctor | verify | serve [--bind HOST:PORT] [--dir DIR] [--token TOK] | cargo [--no-reuse] [--virtual-ws] [--checksum-freshness] [--fast-linker] [--backend=llvm|cranelift] ARGS...>"
    );
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let Some(sub) = args.first().and_then(|a| a.to_str()) else {
        return usage();
    };
    let home = hstn_home();
    let rest = &args[1..];
    let res: io::Result<ExitCode> = match sub {
        "status" => cmd_status(&home, rest).map(|()| ExitCode::SUCCESS),
        "du" => cmd_du(&home, rest).map(|()| ExitCode::SUCCESS),
        "gc" => cmd_gc(&home, rest).map(|()| ExitCode::SUCCESS),
        "doctor" => cmd_doctor(&home).map(|()| ExitCode::SUCCESS),
        "verify" => cmd_verify(&home),
        "serve" => cmd_serve(&home, rest).map(|()| ExitCode::SUCCESS),
        "cargo" => cmd_cargo(&home, rest),
        _ => return usage(),
    };
    match res {
        Ok(code) => code,
        Err(err) => {
            eprintln!("hstn: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_size_handles_common_suffixes() {
        assert_eq!(parse_byte_size("0"), Some(0));
        assert_eq!(parse_byte_size("512K"), Some(512 << 10));
        assert_eq!(
            parse_byte_size("2.5G"),
            Some(((2.5) * (1u64 << 30) as f64) as u64)
        );
        assert_eq!(parse_byte_size("10MiB"), Some(10 << 20));
        assert_eq!(parse_byte_size("bad"), None);
    }

    #[test]
    fn parse_run_log_counts_respects_offset_and_event_kinds() {
        let path = std::env::temp_dir().join(format!("hstn-runlog-{}.log", std::process::id()));
        let prefix = "hit stale\n";
        let body = "hit alpha\nhit beta\nfork-hit gamma\nmiss gamma\nprivate delta unshareable\n";
        fs::write(&path, format!("{prefix}{body}")).unwrap();
        let c = parse_run_log_counts(&path, prefix.len() as u64);
        assert_eq!(c.hit, 2);
        assert_eq!(c.fork, 1);
        assert_eq!(c.miss, 1);
        assert_eq!(c.private, 1);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn cargo_config_key_ignores_comments_and_extracts_values() {
        let cfg = "# rustc = \"ignored\"\n[build]\nrustc = \"gate-rustc\" # trailing\ntarget-dir = \"shared\"\n";
        assert_eq!(cargo_config_key(cfg, "rustc").as_deref(), Some("\"gate-rustc\""));
        assert_eq!(cargo_config_key(cfg, "target-dir").as_deref(), Some("\"shared\""));
        assert_eq!(cargo_config_key(cfg, "jobs"), None);
    }
}

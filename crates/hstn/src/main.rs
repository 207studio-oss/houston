use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;

use hstn_runtime::{
    CasServerConfig, CasStore, RemoteCas, RemoteConfig, RemoteEndpoint, RssStore,
    live_host_budget, serve_cas_blocking,
};
use hstn_sys::{host_profile, is_executable_file, memory_snapshot, wait_with_maxrss};

const DEFAULT_CAP_BYTES: u64 = 8 << 30;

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

fn parse_size(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let num: f64 = s[..split].parse().ok()?;
    if !num.is_finite() || num < 0.0 {
        return None;
    }
    let mult: u64 = match s[split..].trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        _ => return None,
    };
    Some((num * mult as f64) as u64)
}

fn configured_cap() -> u64 {
    std::env::var("HSTN_CAP")
        .ok()
        .and_then(|v| parse_size(&v))
        .unwrap_or(DEFAULT_CAP_BYTES)
}

fn cmd_status(home: &Path) -> io::Result<()> {
    let store = CasStore::open(home.to_path_buf())?;
    let usage = store.usage()?;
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
        human_bytes(configured_cap())
    );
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

fn cmd_du(home: &Path) -> io::Result<()> {
    let store = CasStore::open(home.to_path_buf())?;
    let usage = store.usage()?;
    println!(
        "store: {} in {} blobs, {} generations, {} sessions, {} views · cap {}",
        human_bytes(usage.blob_bytes),
        usage.blob_count,
        usage.generation_count,
        usage.session_count,
        usage.view_count,
        human_bytes(configured_cap())
    );
    Ok(())
}

fn cmd_gc(home: &Path, args: &[OsString]) -> io::Result<()> {
    let mut cap = configured_cap();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--cap" {
            let Some(val) = args.get(i + 1).and_then(|v| v.to_str()) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--cap requires a byte size (e.g. 8G)",
                ));
            };
            cap = parse_size(val).ok_or_else(|| {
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
    let usage = store.usage()?;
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
    let cap = configured_cap();
    if usage.blob_bytes > cap {
        println!(
            "  warning: store ({}) exceeds cap ({}); run `hstn gc` to reclaim space",
            human_bytes(usage.blob_bytes),
            human_bytes(cap)
        );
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
        if !warned {
            println!("  cargo config: {} (ok)", cfg.display());
        }
    }
    Ok(())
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

fn cmd_cargo(home: &Path, args: &[OsString]) -> io::Result<ExitCode> {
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
    let cargo_bin = std::env::var_os("HSTN_CARGO")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| OsString::from("cargo"));
    let started = Instant::now();
    let mut cmd = Command::new(&cargo_bin);
    cmd.args(&cargo_args)
        .env("HSTN_HOME", home)
        .env("RUSTC", &driver)
        .env("CARGO_BUILD_RUSTC", &driver)
        .env("RUSTC_WRAPPER", "")
        .env("CARGO_BUILD_RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "")
        .env("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER", "");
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
    eprintln!(
        "hstn: {:.2} s · peak {} · reuse={} · virtual_ws={} · checksum={} · backend={}",
        started.elapsed().as_secs_f64(),
        human_bytes(res.max_rss_bytes),
        if no_reuse { "off" } else { "on" },
        if virtual_ws { "on" } else { "off" },
        if checksum_freshness { "on" } else { "off" },
        backend
    );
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
        "status" => cmd_status(&home).map(|()| ExitCode::SUCCESS),
        "du" => cmd_du(&home).map(|()| ExitCode::SUCCESS),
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
        assert_eq!(parse_size("0"), Some(0));
        assert_eq!(parse_size("512K"), Some(512 << 10));
        assert_eq!(parse_size("2.5G"), Some(((2.5) * (1u64 << 30) as f64) as u64));
        assert_eq!(parse_size("10MiB"), Some(10 << 20));
        assert_eq!(parse_size("bad"), None);
    }
}

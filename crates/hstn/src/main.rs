use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use hstn_core::CanonicalHasher;
use hstn_runtime::{
    BearerToken, CasServerConfig, CasStore, RemoteCas, RemoteConfig, RemoteEndpoint, RssStore,
    RunEvent, StoreUsage, cargo_home, configured_auto_gc, configured_cap_bytes,
    configured_fast_linker, configured_min_free_disk_bytes, configured_no_reuse,
    hash_file_streaming, hstn_home, live_host_budget, parse_byte_size, resolve_compiler_driver,
    serve_cas_blocking,
};
use hstn_sys::{
    available_disk_bytes, host_profile, install_executable_alias, is_executable_file,
    memory_snapshot, path_to_os_bytes, unique_staging_path, wait_with_maxrss,
};

const USAGE: &str = "usage: hstn <status [--exact] | du [--exact] | gc [--cap SIZE] | doctor | verify | serve [--bind HOST:PORT] [--dir DIR] [--token TOK] | cargo [--no-reuse] [--virtual-ws] [--checksum-freshness] [--fast-linker] [--backend=llvm|cranelift] ARGS... | --version>";
const CARGO_USAGE: &str = "usage: hstn cargo [--no-reuse] [--virtual-ws] [--checksum-freshness] [--fast-linker] [--backend=llvm|cranelift] <cargo-args...>";
const DEFAULT_BIND: &str = "127.0.0.1:7878";
const VIRTUAL_WS_ROOT: &str = "/hstn-virtual-ws";
const CARGO_GLOBALS_WITH_VALUE: [&str; 5] = ["-Z", "--color", "--config", "-C", "--explain"];

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn unrecognised(command: &str, arg: &OsStr) -> io::Error {
    invalid_input(format!("hstn {command}: unrecognised argument {arg:?}"))
}

fn non_empty_env(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

fn env_path(name: &str) -> io::Result<Option<PathBuf>> {
    non_empty_env(name).map(std::path::absolute).transpose()
}

fn export<V: AsRef<OsStr>>(cmd: &mut Command, name: &str, value: Option<V>) {
    match value {
        Some(value) => cmd.env(name, value),
        None => cmd.env_remove(name),
    };
}

struct UsageArgs {
    exact: bool,
}

impl UsageArgs {
    fn parse(command: &str, args: &[OsString]) -> io::Result<Self> {
        let mut exact = false;
        for arg in args {
            if arg != "--exact" {
                return Err(unrecognised(command, arg));
            }
            exact = true;
        }
        Ok(Self { exact })
    }

    fn measure(&self, store: &CasStore) -> io::Result<StoreUsage> {
        if self.exact {
            store.usage()
        } else {
            store.usage_fast()
        }
    }
}

struct GcArgs {
    cap: Option<u64>,
}

impl GcArgs {
    fn parse(args: &[OsString]) -> io::Result<Self> {
        let mut cap = None;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if arg != "--cap" {
                return Err(unrecognised("gc", arg));
            }
            let raw = args
                .next()
                .and_then(|value| value.to_str())
                .ok_or_else(|| invalid_input("--cap requires a byte size (e.g. 8G)"))?;
            cap = Some(
                parse_byte_size(raw)
                    .ok_or_else(|| invalid_input(format!("invalid --cap: {raw}")))?,
            );
        }
        Ok(Self { cap })
    }
}

fn reject_arguments(command: &str, args: &[OsString]) -> io::Result<()> {
    args.first()
        .map_or(Ok(()), |arg| Err(unrecognised(command, arg)))
}

fn parse_token(source: &str, raw: Option<&str>) -> io::Result<BearerToken> {
    let raw = raw.ok_or_else(|| invalid_input(format!("{source} is not valid Unicode")))?;
    BearerToken::parse(raw).map_err(|err| invalid_input(format!("{source}: {err}")))
}

struct ServeArgs {
    bind: String,
    dir: Option<PathBuf>,
    token: Option<BearerToken>,
}

impl ServeArgs {
    fn parse(args: &[OsString], inherited_token: Option<&OsStr>) -> io::Result<Self> {
        let mut bind = DEFAULT_BIND.to_string();
        let mut dir = None;
        let mut token = inherited_token
            .map(|raw| parse_token("HSTN_SERVE_TOKEN", raw.to_str()))
            .transpose()?;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if arg == "--bind" {
                bind = args
                    .next()
                    .and_then(|value| value.to_str())
                    .ok_or_else(|| {
                        invalid_input("--bind requires HOST:PORT (e.g. 127.0.0.1:7878)")
                    })?
                    .to_string();
            } else if arg == "--dir" {
                dir = Some(PathBuf::from(args.next().ok_or_else(|| {
                    invalid_input("--dir requires a storage directory path")
                })?));
            } else if arg == "--token" {
                let value = args
                    .next()
                    .ok_or_else(|| invalid_input("--token requires a bearer token string"))?;
                token = Some(parse_token("--token", value.to_str())?);
            } else if let Some(value) = arg.as_encoded_bytes().strip_prefix(b"--token=") {
                token = Some(parse_token("--token", std::str::from_utf8(value).ok())?);
            } else {
                return Err(unrecognised("serve", arg));
            }
        }
        Ok(Self { bind, dir, token })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Llvm,
    Cranelift,
}

impl Backend {
    fn parse(raw: &[u8]) -> io::Result<Self> {
        match raw {
            b"llvm" => Ok(Self::Llvm),
            b"cranelift" => Ok(Self::Cranelift),
            _ => Err(invalid_input(format!(
                "unsupported --backend={} (expected llvm or cranelift)",
                String::from_utf8_lossy(raw)
            ))),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Llvm => "llvm",
            Self::Cranelift => "cranelift",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct HstnCargoFlags {
    no_reuse: bool,
    virtual_ws: bool,
    checksum_freshness: bool,
    fast_linker: bool,
    backend: Backend,
}

impl HstnCargoFlags {
    fn split(args: &[OsString]) -> io::Result<(Self, &[OsString])> {
        let mut flags = Self {
            no_reuse: false,
            virtual_ws: false,
            checksum_freshness: false,
            fast_linker: false,
            backend: Backend::Llvm,
        };
        let mut rest = args;
        while let Some((arg, tail)) = rest.split_first() {
            if arg == "--no-reuse" {
                flags.no_reuse = true;
            } else if arg == "--virtual-ws" {
                flags.virtual_ws = true;
            } else if arg == "--checksum-freshness" {
                flags.checksum_freshness = true;
            } else if arg == "--fast-linker" {
                flags.fast_linker = true;
            } else if let Some(value) = arg.as_encoded_bytes().strip_prefix(b"--backend=") {
                flags.backend = Backend::parse(value)?;
            } else if arg == "--backend" {
                let (value, after_value) = tail
                    .split_first()
                    .ok_or_else(|| invalid_input("--backend requires llvm or cranelift"))?;
                flags.backend = Backend::parse(value.as_encoded_bytes())?;
                rest = after_value;
                continue;
            } else {
                break;
            }
            rest = tail;
        }
        Ok((flags, rest))
    }
}

struct CargoRunConfig {
    no_reuse: bool,
    virtual_ws_root: Option<OsString>,
    checksum_freshness: bool,
    fast_linker: bool,
    backend: Backend,
    auto_gc_cap: Option<u64>,
}

impl CargoRunConfig {
    fn from_flags_and_env(flags: HstnCargoFlags) -> io::Result<Self> {
        Ok(Self {
            no_reuse: configured_no_reuse()? || flags.no_reuse,
            virtual_ws_root: if flags.virtual_ws {
                Some(OsString::from(VIRTUAL_WS_ROOT))
            } else {
                non_empty_env("HSTN_VIRTUAL_WS_ROOT")
            },
            checksum_freshness: flags.checksum_freshness,
            fast_linker: configured_fast_linker()? || flags.fast_linker,
            backend: flags.backend,
            auto_gc_cap: configured_auto_gc()?
                .then(configured_cap_bytes)
                .transpose()?,
        })
    }

    fn unstable_cargo_flags(&self) -> Vec<&'static str> {
        let mut flags = Vec::new();
        if self.checksum_freshness {
            flags.push("checksum-freshness");
        }
        if self.backend == Backend::Cranelift {
            flags.push("codegen-backend");
        }
        flags
    }

    fn apply(&self, cmd: &mut Command) {
        export(cmd, "HSTN_NO_REUSE", self.no_reuse.then_some("1"));
        export(cmd, "HSTN_VIRTUAL_WS_ROOT", self.virtual_ws_root.as_deref());
        export(cmd, "HSTN_FAST_LINKER", self.fast_linker.then_some("1"));
        if self.checksum_freshness {
            cmd.env("CARGO_UNSTABLE_CHECKSUM_FRESHNESS", "true")
                .env("CARGO_BUILD_FINGERPRINT", "content");
        }
        if self.backend == Backend::Cranelift {
            cmd.env("CARGO_PROFILE_DEV_CODEGEN_BACKEND", "cranelift")
                .env("CARGO_PROFILE_DEV_BUILD_OVERRIDE_CODEGEN_BACKEND", "llvm");
        }
    }

    fn summary(&self) -> String {
        let on_off = |on: bool| if on { "on" } else { "off" };
        format!(
            "reuse={} · virtual_ws={} · checksum={} · backend={}",
            on_off(!self.no_reuse),
            on_off(self.virtual_ws_root.is_some()),
            on_off(self.checksum_freshness),
            self.backend.name()
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
struct CargoInvocation {
    toolchain: Option<OsString>,
    globals: Vec<OsString>,
    subcommand: Option<OsString>,
    rest: Vec<OsString>,
}

impl CargoInvocation {
    fn parse(args: &[OsString]) -> Self {
        let mut args = args.iter().cloned().peekable();
        let toolchain = args.next_if(|arg| arg.as_encoded_bytes().starts_with(b"+"));
        let mut globals = Vec::new();
        let mut subcommand = None;
        while let Some(arg) = args.next() {
            if !arg.as_encoded_bytes().starts_with(b"-") {
                subcommand = Some(arg);
                break;
            }
            let takes_value = CARGO_GLOBALS_WITH_VALUE.iter().any(|flag| arg == *flag);
            globals.push(arg);
            if takes_value {
                globals.extend(args.next());
            }
        }
        Self {
            toolchain,
            globals,
            subcommand,
            rest: args.collect(),
        }
    }

    fn into_args(self, unstable_flags: &[&str]) -> Vec<OsString> {
        let unstable = unstable_flags
            .iter()
            .flat_map(|flag| [OsString::from("-Z"), OsString::from(*flag)]);
        self.toolchain
            .into_iter()
            .chain(unstable)
            .chain(self.globals)
            .chain(self.subcommand)
            .chain(self.rest)
            .collect()
    }
}

struct EnvPaths {
    run_log: Option<PathBuf>,
    hstn_rustc: Option<PathBuf>,
    cargo: Option<PathBuf>,
    rustdoc: Option<PathBuf>,
    sysroot: Option<PathBuf>,
}

struct Toolchain {
    hstn_rustc: PathBuf,
    sysroot: PathBuf,
    cargo: PathBuf,
    rustdoc: PathBuf,
}

impl EnvPaths {
    fn from_env() -> io::Result<Self> {
        Ok(Self {
            run_log: env_path("HSTN_RUN_LOG")?,
            hstn_rustc: env_path("HSTN_RUSTC")?,
            cargo: env_path("HSTN_CARGO")?,
            rustdoc: env_path("HSTN_RUSTDOC")?,
            sysroot: env_path("HSTN_SYSROOT")?,
        })
    }

    fn export(&self, cmd: &mut Command) {
        for (name, path) in [
            ("HSTN_RUSTC", &self.hstn_rustc),
            ("HSTN_CARGO", &self.cargo),
            ("HSTN_RUSTDOC", &self.rustdoc),
            ("HSTN_SYSROOT", &self.sysroot),
        ] {
            if let Some(path) = path {
                cmd.env(name, path);
            }
        }
    }

    fn resolve_hstn_rustc(&self) -> io::Result<PathBuf> {
        if let Some(path) = &self.hstn_rustc {
            if is_runnable(path) {
                return Ok(path.clone());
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
        if is_runnable(&sibling) {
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

    fn resolve_sysroot(&self, hstn_rustc: &Path) -> io::Result<PathBuf> {
        match &self.sysroot {
            Some(path) if path.is_dir() => Ok(path.clone()),
            Some(path) => Err(invalid_input(format!(
                "HSTN_SYSROOT is not a directory: {}",
                path.display()
            ))),
            None => printed_sysroot(hstn_rustc),
        }
    }

    fn resolve_rustdoc(&self, sysroot: &Path) -> io::Result<PathBuf> {
        match &self.rustdoc {
            Some(path) if is_runnable(path) => Ok(path.clone()),
            Some(path) => Err(invalid_input(format!(
                "HSTN_RUSTDOC does not point to an executable file: {}",
                path.display()
            ))),
            None => Ok(sysroot_tool(sysroot, "rustdoc")),
        }
    }

    fn resolve_cargo(&self, sysroot: &Path, explicit_toolchain: bool) -> io::Result<PathBuf> {
        match &self.cargo {
            Some(path) if is_runnable(path) => return Ok(path.clone()),
            Some(_) => {
                return Err(invalid_input(
                    "HSTN_CARGO must point to an executable Cargo path",
                ));
            }
            None => {}
        }
        if !explicit_toolchain {
            let candidate = sysroot_tool(sysroot, "cargo");
            if is_runnable(&candidate) && !is_shell_script(&candidate) {
                return Ok(candidate);
            }
        }
        cargo_in_path(false).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no Cargo binary found; set HSTN_CARGO",
            )
        })
    }

    fn resolve_toolchain(
        &self,
        hstn_rustc: PathBuf,
        explicit_toolchain: bool,
    ) -> io::Result<Toolchain> {
        let sysroot = self.resolve_sysroot(&hstn_rustc)?;
        let cargo = self.resolve_cargo(&sysroot, explicit_toolchain)?;
        let rustdoc = self.resolve_rustdoc(&sysroot)?;
        Ok(Toolchain {
            hstn_rustc,
            sysroot,
            cargo,
            rustdoc,
        })
    }
}

fn sysroot_tool(sysroot: &Path, tool: &str) -> PathBuf {
    sysroot
        .join("bin")
        .join(format!("{tool}{}", std::env::consts::EXE_SUFFIX))
}

fn printed_sysroot(hstn_rustc: &Path) -> io::Result<PathBuf> {
    let failed = |kind: io::ErrorKind, reason: String| {
        io::Error::new(
            kind,
            format!("{} --print sysroot {reason}", hstn_rustc.display()),
        )
    };
    let out = Command::new(hstn_rustc)
        .args(["--print", "sysroot"])
        .output()
        .map_err(|err| failed(err.kind(), format!("could not run: {err}")))?;
    if !out.status.success() {
        return Err(failed(
            io::ErrorKind::Other,
            format!(
                "failed with {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    let text = String::from_utf8(out.stdout).map_err(|_| {
        failed(
            io::ErrorKind::InvalidData,
            "printed a non-UTF-8 path".to_string(),
        )
    })?;
    let path = PathBuf::from(text.trim());
    if !path.is_dir() {
        return Err(failed(
            io::ErrorKind::NotFound,
            format!("printed {:?}, which is not a directory", path.display()),
        ));
    }
    Ok(path)
}

fn is_runnable(path: &Path) -> bool {
    path.is_file()
        && is_executable_file(path)
        && !path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
}

fn is_shell_script(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 2];
    f.read_exact(&mut magic).is_ok() && magic == *b"#!"
}

fn cargo_in_path(accept_shell_wrapper: bool) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let bin_name = format!("cargo{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(&bin_name))
        .find(|candidate| {
            is_runnable(candidate) && (accept_shell_wrapper || !is_shell_script(candidate))
        })
}

fn cargo_config_path(cargo_home: &Path) -> Option<PathBuf> {
    ["config", "config.toml"]
        .into_iter()
        .map(|name| cargo_home.join(name))
        .find(|candidate| candidate.is_file())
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

fn human_bytes(bytes: u64) -> String {
    const UNITS: &[(&str, u64)] = &[("GiB", 1 << 30), ("MiB", 1 << 20), ("KiB", 1 << 10)];
    for &(unit, scale) in UNITS {
        if bytes >= scale {
            return format!("{:.1} {unit}", bytes as f64 / scale as f64);
        }
    }
    format!("{bytes} B")
}

fn store_line(usage: &StoreUsage, cap: u64) -> String {
    format!(
        "store: {} in {} blobs, {} generations, {} sessions · cap {}",
        human_bytes(usage.blob_bytes),
        usage.blob_count,
        usage.generation_count,
        usage.session_count,
        human_bytes(cap)
    )
}

fn remote_mode(cfg: &RemoteConfig) -> &'static str {
    if cfg.writable {
        "read-write"
    } else {
        "read-only"
    }
}

fn cmd_status(home: &Path, args: &UsageArgs) -> io::Result<()> {
    let cap = configured_cap_bytes()?;
    let min_free_disk = configured_min_free_disk_bytes()?;
    let remote = RemoteConfig::from_env()?;
    let store = CasStore::open(home.to_path_buf())?;
    let usage = args.measure(&store)?;
    let profile = host_profile();
    let snap = memory_snapshot()?;
    let rss = RssStore::open(home)?;

    println!("houston (hstn) {}", env!("CARGO_PKG_VERSION"));
    println!(
        "host: {}-{} · object={:?}",
        profile.os, profile.arch, profile.object_format
    );
    println!("home: {}", home.display());
    println!(
        "memory: {} available / {} total · swap {} · pressure {:?}",
        human_bytes(snap.available_bytes),
        human_bytes(snap.total_bytes),
        human_bytes(snap.swap_used_bytes),
        snap.pressure
    );
    println!("{}", store_line(&usage, cap));
    if let Ok(free_disk) = available_disk_bytes(home) {
        println!(
            "disk: {} free · min_free {}",
            human_bytes(free_disk),
            human_bytes(min_free_disk)
        );
    }
    println!("rss peaks tracked: {}", rss.entry_count());
    match remote {
        None => println!("remote: disabled"),
        Some(cfg) => {
            let health = RemoteCas::new(cfg.clone())
                .with_local_home(home)
                .probe_health();
            println!(
                "remote: {} · mode={} · health={health:?}",
                cfg.endpoint.display_sanitized(),
                remote_mode(&cfg)
            );
        }
    }
    Ok(())
}

fn cmd_du(home: &Path, args: &UsageArgs) -> io::Result<()> {
    let cap = configured_cap_bytes()?;
    let store = CasStore::open(home.to_path_buf())?;
    println!("{}", store_line(&args.measure(&store)?, cap));
    Ok(())
}

fn cmd_gc(home: &Path, args: &GcArgs) -> io::Result<()> {
    let cap = args.cap.map_or_else(configured_cap_bytes, Ok)?;
    let store = CasStore::open(home.to_path_buf())?;
    let report = store.gc(cap)?;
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

fn cmd_verify(home: &Path) -> io::Result<i32> {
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
    Ok(i32::from(
        !(report.corrupt_blobs.is_empty() && report.corrupt_generations.is_empty()),
    ))
}

fn cmd_doctor(home: &Path) -> io::Result<()> {
    let cap = configured_cap_bytes()?;
    let min_free_disk = configured_min_free_disk_bytes()?;
    let remote = RemoteConfig::from_env()?;
    let paths = EnvPaths::from_env()?;
    let store = CasStore::open(home.to_path_buf())?;
    let profile = host_profile();
    let budget = live_host_budget()?;
    let usage = store.usage_fast()?;
    let rss = RssStore::open(home)?;

    println!("hstn doctor");
    println!(
        "  platform: {}-{} ({:?})",
        profile.os, profile.arch, profile.object_format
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
    let gc_threshold = cap.saturating_add(cap / 4);
    if usage.blob_bytes > gc_threshold {
        println!(
            "  warning: store ({}) exceeds cap ({}); run `hstn gc` to reclaim space",
            human_bytes(usage.blob_bytes),
            human_bytes(cap)
        );
    } else if usage.blob_bytes > cap {
        println!(
            "  note: store ({}) is above cap ({}); auto-gc triggers above {} (or run `hstn gc`)",
            human_bytes(usage.blob_bytes),
            human_bytes(cap),
            human_bytes(gc_threshold)
        );
    }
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
    match remote {
        None => println!("  remote: disabled"),
        Some(cfg) => {
            let health = RemoteCas::new(cfg.clone())
                .with_local_home(home)
                .probe_health();
            println!(
                "  remote: {} · mode={} · auth={} · health={health:?}",
                cfg.endpoint.display_sanitized(),
                remote_mode(&cfg),
                if cfg.has_token() { "bearer" } else { "none" }
            );
            if matches!(cfg.endpoint, RemoteEndpoint::Http { .. }) && cfg.has_token() {
                println!(
                    "  warning: remote CAS sends bearer credentials over plaintext HTTP (use only on trusted networks or TLS tunnels)"
                );
            }
        }
    }

    if let Some(cfg) = cargo_config_path(&cargo_home()?)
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

    if let Some(first_cargo) = cargo_in_path(true).filter(|cargo| is_shell_script(cargo)) {
        println!(
            "  note: first cargo in PATH ({}) is a shell wrapper; hstn cargo bypasses it automatically",
            first_cargo.display()
        );
    }

    match paths.resolve_hstn_rustc() {
        Ok(hstn_rustc) => {
            let tools = paths.resolve_toolchain(hstn_rustc, false)?;
            let rustc_ver = query_tool_version(&tools.hstn_rustc);
            let cargo_ver = query_tool_version(&tools.cargo);
            let rustdoc_ver = query_tool_version(&tools.rustdoc);
            println!(
                "  toolchain: rustc={} ({})",
                tools.hstn_rustc.display(),
                rustc_ver.as_deref().unwrap_or("unknown")
            );
            match resolve_compiler_driver(&tools.hstn_rustc) {
                Ok(driver) if is_runnable(&driver) => {
                    println!("  driver: {}", driver.display());
                }
                Ok(driver) => println!(
                    "  warning: hstn-rustc-driver is not executable: {}",
                    driver.display()
                ),
                Err(err) => println!("  warning: hstn-rustc-driver unresolved ({err})"),
            }
            println!(
                "  cargo: {} ({})",
                tools.cargo.display(),
                cargo_ver.as_deref().unwrap_or("unknown")
            );
            if is_runnable(&tools.rustdoc) {
                println!(
                    "  rustdoc: {} ({})",
                    tools.rustdoc.display(),
                    rustdoc_ver.as_deref().unwrap_or("unknown")
                );
            } else {
                println!(
                    "  warning: rustdoc is not an executable file: {}",
                    tools.rustdoc.display()
                );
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
                println!("  warning: channel mismatch between hstn-rustc ({rv}) and cargo ({cv})");
            }
        }
        Err(err) => {
            println!("  warning: hstn-rustc unresolved ({err})");
        }
    }
    Ok(())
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
    script_hit: usize,
    script_miss: usize,
    private: usize,
    unleased: usize,
}

impl RunEventCounts {
    fn read(log: &Path, start_offset: u64) -> Self {
        let Ok(bytes) = fs::read(log) else {
            return Self::default();
        };
        let slice = bytes.get(start_offset as usize..).unwrap_or(&[]);
        let mut counts = Self::default();
        for event in String::from_utf8_lossy(slice)
            .lines()
            .filter_map(RunEvent::parse)
        {
            match event {
                RunEvent::Probe => {}
                RunEvent::Hit(_) => counts.hit += 1,
                RunEvent::ForkHit(_) => counts.fork += 1,
                RunEvent::Miss(_) => counts.miss += 1,
                RunEvent::ScriptHit(_) => counts.script_hit += 1,
                RunEvent::ScriptMiss(_) => counts.script_miss += 1,
                RunEvent::Private { .. } => counts.private += 1,
                RunEvent::Unleased { .. } => counts.unleased += 1,
            }
        }
        counts
    }

    fn summary(&self) -> String {
        let mut summary = format!(
            "hit={} fork={} miss={} script-hit={} script-miss={}",
            self.hit, self.fork, self.miss, self.script_hit, self.script_miss
        );
        for (name, count) in [("private", self.private), ("unleased", self.unleased)] {
            if count > 0 {
                summary.push_str(&format!(" {name}={count}"));
            }
        }
        summary
    }
}

fn ensure_rustc_named_driver(home: &Path, hstn_rustc: &Path) -> io::Result<PathBuf> {
    if hstn_rustc.file_stem() == Some(OsStr::new("rustc")) {
        return Ok(hstn_rustc.to_path_buf());
    }
    let target = fs::canonicalize(hstn_rustc)?;
    let key = CanonicalHasher::new("hstn.rustc_shim.v1")
        .bytes(&path_to_os_bytes(&target))
        .digest(&hash_file_streaming(&target)?)
        .finalize();
    let shim = home
        .join("shims")
        .join(key.to_hex())
        .join(format!("rustc{}", std::env::consts::EXE_SUFFIX));
    match fs::symlink_metadata(&shim) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            install_executable_alias(&target, &shim)?;
        }
        Err(err) => return Err(err),
    }
    Ok(shim)
}

fn cmd_cargo(home: &Path, args: &[OsString]) -> io::Result<i32> {
    if std::env::var_os("HSTN_CARGO_ACTIVE").is_some() {
        return Err(io::Error::other("recursive hstn cargo invocation"));
    }
    let (flags, cargo_args) = HstnCargoFlags::split(args)?;
    if cargo_args.is_empty() {
        return Err(invalid_input(CARGO_USAGE));
    }
    let config = CargoRunConfig::from_flags_and_env(flags)?;
    let invocation = CargoInvocation::parse(cargo_args);
    let paths = EnvPaths::from_env()?;
    let tools =
        paths.resolve_toolchain(paths.resolve_hstn_rustc()?, invocation.toolchain.is_some())?;
    let compiler_driver = resolve_compiler_driver(&tools.hstn_rustc)?;
    let rustc_env_path = ensure_rustc_named_driver(home, &tools.hstn_rustc)?;

    let (run_log_path, run_log_offset) = match &paths.run_log {
        Some(path) => (
            path.clone(),
            fs::metadata(path).map(|m| m.len()).unwrap_or(0),
        ),
        None => {
            let leases_dir = home.join("leases");
            let _ = fs::create_dir_all(&leases_dir);
            (unique_staging_path(&leases_dir), 0)
        }
    };

    let started = Instant::now();
    let mut cmd = Command::new(&tools.cargo);
    paths.export(&mut cmd);
    config.apply(&mut cmd);
    cmd.env("HSTN_CARGO_ACTIVE", "1")
        .env("HSTN_HOME", home)
        .env("HSTN_RUN_LOG", &run_log_path)
        .env("HSTN_RUSTC_DRIVER", &compiler_driver)
        .env("RUSTC", &rustc_env_path)
        .env("CARGO_BUILD_RUSTC", &rustc_env_path)
        .env("RUSTC_WRAPPER", "")
        .env("CARGO_BUILD_RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "")
        .env("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER", "");
    cmd.env("RUSTDOC", &tools.rustdoc)
        .env("CARGO_BUILD_RUSTDOC", &tools.rustdoc);
    if invocation.toolchain.is_none() {
        let sysroot_bin = tools.sysroot.join("bin");
        if sysroot_bin.is_dir() {
            let mut search = vec![sysroot_bin];
            if let Some(existing) = std::env::var_os("PATH") {
                search.extend(std::env::split_paths(&existing));
            }
            if let Ok(joined) = std::env::join_paths(search) {
                cmd.env("PATH", joined);
            }
        }
    }
    cmd.args(invocation.into_args(&config.unstable_cargo_flags()));

    let waited = cmd.spawn().and_then(wait_with_maxrss);
    let counts = RunEventCounts::read(&run_log_path, run_log_offset);
    if paths.run_log.is_none() {
        let _ = fs::remove_file(&run_log_path);
    }
    let res = waited?;
    eprintln!(
        "hstn: {:.2} s · peak {} · {} · {}",
        started.elapsed().as_secs_f64(),
        human_bytes(res.max_rss_bytes),
        counts.summary(),
        config.summary()
    );
    if let Some(cap) = config.auto_gc_cap
        && let Ok(store) = CasStore::open(home.to_path_buf())
        && let Ok(Some(rep)) = store.gc_if_over_cap(cap)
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
    Ok(res.status.code().unwrap_or(1))
}

fn cmd_serve(home: &Path, args: ServeArgs) -> io::Result<()> {
    let dir = args.dir.unwrap_or_else(|| home.join("remote-server"));
    serve_cas_blocking(CasServerConfig::new(&args.bind, dir, args.token)?)
}

enum Invocation<'a> {
    Status(UsageArgs),
    Du(UsageArgs),
    Gc(GcArgs),
    Doctor,
    Verify,
    Serve(ServeArgs),
    Cargo(&'a [OsString]),
    Version,
}

impl<'a> Invocation<'a> {
    fn parse(args: &'a [OsString]) -> io::Result<Option<Self>> {
        let Some((command, rest)) = args.split_first() else {
            return Ok(None);
        };
        Ok(Some(match command.to_str() {
            Some("status") => Self::Status(UsageArgs::parse("status", rest)?),
            Some("du") => Self::Du(UsageArgs::parse("du", rest)?),
            Some("gc") => Self::Gc(GcArgs::parse(rest)?),
            Some("doctor") => {
                reject_arguments("doctor", rest)?;
                Self::Doctor
            }
            Some("verify") => {
                reject_arguments("verify", rest)?;
                Self::Verify
            }
            Some("serve") => Self::Serve(ServeArgs::parse(
                rest,
                std::env::var_os("HSTN_SERVE_TOKEN").as_deref(),
            )?),
            Some("cargo") => Self::Cargo(rest),
            Some("--version" | "-V" | "version") => {
                reject_arguments("--version", rest)?;
                Self::Version
            }
            _ => return Ok(None),
        }))
    }
}

fn run(args: &[OsString]) -> io::Result<i32> {
    let Some(invocation) = Invocation::parse(args)? else {
        eprintln!("{USAGE}");
        return Ok(2);
    };
    if matches!(invocation, Invocation::Version) {
        println!("houston (hstn) {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    let home = hstn_home()?;
    match invocation {
        Invocation::Status(args) => cmd_status(&home, &args).map(|()| 0),
        Invocation::Du(args) => cmd_du(&home, &args).map(|()| 0),
        Invocation::Gc(args) => cmd_gc(&home, &args).map(|()| 0),
        Invocation::Doctor => cmd_doctor(&home).map(|()| 0),
        Invocation::Verify => cmd_verify(&home),
        Invocation::Serve(args) => cmd_serve(&home, args).map(|()| 0),
        Invocation::Cargo(args) => cmd_cargo(&home, args),
        Invocation::Version => unreachable!(),
    }
}

fn main() {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let code = run(&args).unwrap_or_else(|err| {
        eprintln!("hstn: {err}");
        1
    });
    std::process::exit(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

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
    fn run_log_counts_respect_offset_and_event_kinds() {
        let path = std::env::temp_dir().join(format!("hstn-runlog-{}.log", std::process::id()));
        let prefix = "hit stale\n";
        let body = "probe\nhit alpha\nhit beta\nfork-hit gamma\nmiss gamma\nscript-hit delta\nscript-miss epsilon\nscript-miss zeta\nprivate eta unshareable\n";
        fs::write(&path, format!("{prefix}{body}")).unwrap();
        let counts = RunEventCounts::read(&path, prefix.len() as u64);
        assert_eq!(
            counts.summary(),
            "hit=2 fork=1 miss=1 script-hit=1 script-miss=2 private=1"
        );
        fs::write(&path, "unleased theta no admission\n").unwrap();
        assert!(
            RunEventCounts::read(&path, 0)
                .summary()
                .ends_with("script-miss=0 unleased=1")
        );
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn cargo_config_key_ignores_comments_and_extracts_values() {
        let cfg = "# rustc = \"ignored\"\n[build]\nrustc = \"gate-rustc\" # trailing\ntarget-dir = \"shared\"\n";
        assert_eq!(
            cargo_config_key(cfg, "rustc").as_deref(),
            Some("\"gate-rustc\"")
        );
        assert_eq!(
            cargo_config_key(cfg, "target-dir").as_deref(),
            Some("\"shared\"")
        );
        assert_eq!(cargo_config_key(cfg, "jobs"), None);
    }

    #[test]
    fn cargo_invocation_skips_global_option_values_and_keeps_argument_order() {
        let parsed = CargoInvocation::parse(&os(&[
            "+nightly",
            "-Z",
            "unstable-options",
            "--color",
            "always",
            "--config",
            "a=1",
            "-C",
            "dir",
            "-q",
            "clippy",
            "--",
            "-D",
            "warnings",
        ]));
        assert_eq!(parsed.toolchain.as_deref(), Some(OsStr::new("+nightly")));
        assert_eq!(parsed.subcommand.as_deref(), Some(OsStr::new("clippy")));
        assert_eq!(parsed.rest, os(&["--", "-D", "warnings"]));
        assert_eq!(
            parsed.into_args(&["checksum-freshness"]),
            os(&[
                "+nightly",
                "-Z",
                "checksum-freshness",
                "-Z",
                "unstable-options",
                "--color",
                "always",
                "--config",
                "a=1",
                "-C",
                "dir",
                "-q",
                "clippy",
                "--",
                "-D",
                "warnings",
            ])
        );

        let attached = CargoInvocation::parse(&os(&["--color=always", "-Zfoo", "check", "clippy"]));
        assert_eq!(attached.subcommand.as_deref(), Some(OsStr::new("check")));

        let explain = CargoInvocation::parse(&os(&["--explain", "clippy"]));
        assert_eq!(explain.subcommand, None);
    }

    #[test]
    fn hstn_cargo_flags_stop_at_the_first_cargo_argument() {
        let args = os(&[
            "--no-reuse",
            "--backend",
            "cranelift",
            "build",
            "--fast-linker",
        ]);
        let (flags, rest) = HstnCargoFlags::split(&args).unwrap();
        assert!(flags.no_reuse && !flags.fast_linker);
        assert_eq!(flags.backend, Backend::Cranelift);
        assert_eq!(rest, os(&["build", "--fast-linker"]));

        let bad = HstnCargoFlags::split(&os(&["--backend=gcc", "build"])).unwrap_err();
        assert_eq!(bad.kind(), io::ErrorKind::InvalidInput);
        let dangling = HstnCargoFlags::split(&os(&["--backend"])).unwrap_err();
        assert_eq!(dangling.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn serve_args_never_drop_or_blank_a_requested_token() {
        let token = |raw: &str| Some(BearerToken::parse(raw).unwrap());
        let inherited = Some(OsStr::new("from-env"));

        let attached = ServeArgs::parse(&os(&["--token=x"]), None).unwrap();
        assert_eq!(attached.token, token("x"));
        let separate =
            ServeArgs::parse(&os(&["--bind", "0.0.0.0:1", "--token", "y"]), inherited).unwrap();
        assert_eq!(separate.token, token("y"));
        assert_eq!(separate.bind, "0.0.0.0:1");
        let defaults = ServeArgs::parse(&[], inherited).unwrap();
        assert_eq!(defaults.token, token("from-env"));
        assert_eq!(defaults.bind, DEFAULT_BIND);
        assert!(ServeArgs::parse(&[], None).unwrap().token.is_none());

        for rejected in [
            os(&["--token", ""]),
            os(&["--token="]),
            os(&["--token"]),
            os(&["--tokens=x"]),
            os(&["--token=x", "extra"]),
        ] {
            let err = ServeArgs::parse(&rejected, inherited).err().unwrap();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{rejected:?}");
        }
        let empty_env = ServeArgs::parse(&[], Some(OsStr::new(""))).err().unwrap();
        assert!(
            empty_env.to_string().contains("HSTN_SERVE_TOKEN"),
            "{empty_env}"
        );
    }

    #[test]
    fn version_flag_parses_and_rejects_extra_args() {
        for flag in ["--version", "-V", "version"] {
            assert!(matches!(
                Invocation::parse(&os(&[flag])).unwrap(),
                Some(Invocation::Version)
            ));
        }
        let err = Invocation::parse(&os(&["--version", "extra"]))
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}

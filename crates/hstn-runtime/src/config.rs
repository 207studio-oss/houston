use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const DEFAULT_CAP_BYTES: u64 = 12 << 30;
const DEFAULT_MIN_FREE_DISK_BYTES: u64 = 1 << 30;
const DEFAULT_MAX_UNIT_SESSIONS: usize = 3;
const RUSTC_DRIVER_VAR: &str = "HSTN_RUSTC_DRIVER";

pub fn parse_byte_size(raw: &str) -> Option<u64> {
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

fn parse_count(raw: &str) -> Option<usize> {
    raw.trim().parse().ok()
}

fn parse_flag(raw: &str) -> Option<bool> {
    match raw {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

fn parse_text(raw: &str) -> Option<String> {
    Some(raw.to_string())
}

pub(crate) struct EnvSetting<T> {
    name: &'static str,
    parse: fn(&str) -> Option<T>,
}

impl<T> EnvSetting<T> {
    pub(crate) fn parse(&self, raw: Option<&OsStr>) -> io::Result<Option<T>> {
        let Some(raw) = raw.filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        raw.to_str().and_then(self.parse).map(Some).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid {} value {raw:?}", self.name),
            )
        })
    }

    pub(crate) fn read(&self) -> io::Result<Option<T>> {
        self.parse(std::env::var_os(self.name).as_deref())
    }
}

fn parse_tail_threads(raw: &str) -> Option<usize> {
    parse_count(raw).filter(|count| (1..=16).contains(count))
}

pub(crate) const NO_REUSE: EnvSetting<bool> = EnvSetting {
    name: "HSTN_NO_REUSE",
    parse: parse_flag,
};
pub(crate) const FAST_LINKER: EnvSetting<bool> = EnvSetting {
    name: "HSTN_FAST_LINKER",
    parse: parse_flag,
};
pub(crate) const AUTO_GC: EnvSetting<bool> = EnvSetting {
    name: "HSTN_AUTO_GC",
    parse: parse_flag,
};
pub(crate) const TAIL_THREADS: EnvSetting<usize> = EnvSetting {
    name: "HSTN_TAIL_THREADS",
    parse: parse_tail_threads,
};
pub(crate) const CAP: EnvSetting<u64> = EnvSetting {
    name: "HSTN_CAP",
    parse: parse_byte_size,
};
pub(crate) const MIN_FREE_DISK: EnvSetting<u64> = EnvSetting {
    name: "HSTN_MIN_FREE_DISK",
    parse: parse_byte_size,
};
pub(crate) const MAX_UNIT_SESSIONS: EnvSetting<usize> = EnvSetting {
    name: "HSTN_MAX_UNIT_SESSIONS",
    parse: parse_count,
};
pub(crate) const REMOTE_URL: EnvSetting<String> = EnvSetting {
    name: "HSTN_REMOTE_URL",
    parse: parse_text,
};
pub(crate) const REMOTE_TOKEN: EnvSetting<String> = EnvSetting {
    name: "HSTN_REMOTE_TOKEN",
    parse: parse_text,
};
pub(crate) const REMOTE_WRITE: EnvSetting<bool> = EnvSetting {
    name: "HSTN_REMOTE_WRITE",
    parse: parse_flag,
};
pub(crate) const REMOTE_ALLOW_INSECURE_TOKEN: EnvSetting<bool> = EnvSetting {
    name: "HSTN_REMOTE_ALLOW_INSECURE_TOKEN",
    parse: parse_flag,
};

pub fn configured_cap_bytes() -> io::Result<u64> {
    Ok(CAP.read()?.unwrap_or(DEFAULT_CAP_BYTES))
}

pub fn configured_min_free_disk_bytes() -> io::Result<u64> {
    Ok(MIN_FREE_DISK.read()?.unwrap_or(DEFAULT_MIN_FREE_DISK_BYTES))
}

pub(crate) fn configured_max_unit_sessions() -> io::Result<usize> {
    Ok(MAX_UNIT_SESSIONS
        .read()?
        .unwrap_or(DEFAULT_MAX_UNIT_SESSIONS))
}

pub fn configured_no_reuse() -> io::Result<bool> {
    Ok(NO_REUSE.read()?.unwrap_or(false))
}

pub fn configured_fast_linker() -> io::Result<bool> {
    Ok(FAST_LINKER.read()?.unwrap_or(false))
}

pub fn configured_auto_gc() -> io::Result<bool> {
    Ok(AUTO_GC.read()?.unwrap_or(true))
}

pub fn configured_tail_threads() -> io::Result<Option<usize>> {
    TAIL_THREADS.read()
}

pub fn hstn_home() -> io::Result<PathBuf> {
    resolve_home_dir(
        "HSTN_HOME",
        std::env::var_os("HSTN_HOME"),
        user_home(),
        &[".cache", "hstn"],
    )
}

pub fn cargo_home() -> io::Result<PathBuf> {
    resolve_home_dir(
        "CARGO_HOME",
        std::env::var_os("CARGO_HOME"),
        user_home(),
        &[".cargo"],
    )
}

fn user_home() -> Option<OsString> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
}

pub(crate) fn resolve_home_dir(
    name: &str,
    explicit: Option<OsString>,
    user_home: Option<OsString>,
    fallback: &[&str],
) -> io::Result<PathBuf> {
    if let Some(home) = explicit.filter(|value| !value.is_empty()) {
        return std::path::absolute(home);
    }
    let base = user_home.filter(|value| !value.is_empty()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("{name} is unset and no user home directory is available"),
        )
    })?;
    let mut dir = PathBuf::from(base);
    dir.extend(fallback);
    std::path::absolute(dir)
}

pub fn resolve_compiler_driver(shim_exe: &Path) -> io::Result<PathBuf> {
    select_compiler_driver(std::env::var_os(RUSTC_DRIVER_VAR), shim_exe)
}

pub(crate) fn select_compiler_driver(
    explicit: Option<OsString>,
    shim_exe: &Path,
) -> io::Result<PathBuf> {
    let (driver, origin) = match explicit.filter(|value| !value.is_empty()) {
        Some(path) => (std::path::absolute(path)?, RUSTC_DRIVER_VAR),
        None => {
            let shim = fs::canonicalize(shim_exe).map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("cannot canonicalize {}: {err}", shim_exe.display()),
                )
            })?;
            let dir = shim.parent().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("{} has no parent directory", shim.display()),
                )
            })?;
            (
                dir.join(format!("hstn-rustc-driver{}", std::env::consts::EXE_SUFFIX)),
                "sibling",
            )
        }
    };
    if driver.is_file() {
        return Ok(driver);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "{origin} hstn-rustc-driver not found at {}",
            driver.display()
        ),
    ))
}

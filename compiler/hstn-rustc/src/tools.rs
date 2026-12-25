use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use hstn_core::{CanonicalHasher, Digest};
use hstn_runtime::DigestCache;
use hstn_sys::{ObjectFormat, host_profile, is_executable_file, path_to_os_bytes};

use crate::paths::absolutize;

pub const CODEGEN_ENV: &[&str] = &[
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
    "TVOS_DEPLOYMENT_TARGET",
    "WATCHOS_DEPLOYMENT_TARGET",
    "XROS_DEPLOYMENT_TARGET",
    "RUST_TARGET_PATH",
];

pub const LINK_ENV: &[&str] = &[
    "SDKROOT",
    "DEVELOPER_DIR",
    "LIBRARY_PATH",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "VCToolsInstallDir",
    "VCINSTALLDIR",
    "WindowsSdkDir",
    "WindowsSDKVersion",
    "LIB",
];

pub fn env_digest(vars: &[&str]) -> Digest {
    let mut h = CanonicalHasher::new("hstn.env.v1");
    for var in vars {
        h.str(var);
        match std::env::var_os(var) {
            Some(v) => h.u8(1).bytes(&path_to_os_bytes(Path::new(&v))),
            None => h.u8(0),
        };
    }
    h.finalize()
}

pub fn resolve_executable(
    spec: &str,
    cwd: &Path,
    path_env: Option<&OsStr>,
    object_format: ObjectFormat,
) -> Option<PathBuf> {
    let has_sep = spec.contains('/') || spec.contains('\\');
    let try_candidates = |base: &Path| -> Option<PathBuf> {
        if base.is_file() && is_executable_file(base) {
            return Some(base.to_path_buf());
        }
        if object_format == ObjectFormat::Coff && base.extension().is_none() {
            for ext in ["exe", "cmd", "bat"] {
                let with_ext = base.with_extension(ext);
                if with_ext.is_file() {
                    return Some(with_ext);
                }
            }
        }
        if base.is_file() {
            return Some(base.to_path_buf());
        }
        None
    };

    if has_sep {
        let abs = absolutize(cwd, Path::new(spec));
        return try_candidates(&abs);
    }
    let raw_path = path_env?;
    for dir in std::env::split_paths(raw_path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let cand = dir.join(spec);
        if let Some(found) = try_candidates(&cand) {
            return Some(found);
        }
    }
    None
}

pub fn hash_resolved_tool(
    h: &mut CanonicalHasher,
    tag: &str,
    path: &Path,
    digest_cache: &DigestCache,
) -> Result<(), &'static str> {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let digest = digest_cache
        .hash_file(&canon)
        .map_err(|_| "unresolved-linker")?;
    h.str(tag)
        .bytes(&path_to_os_bytes(path))
        .bytes(&path_to_os_bytes(&canon))
        .digest(&digest);
    Ok(())
}

fn developer_clang() -> Option<PathBuf> {
    let dir = std::env::var_os("DEVELOPER_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| fs::read_link("/var/db/xcode_select_link").ok())
        .unwrap_or_else(|| PathBuf::from("/Library/Developer/CommandLineTools"));
    [
        "Toolchains/XcodeDefault.xctoolchain/usr/bin/clang",
        "usr/bin/clang",
        "Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang",
    ]
    .iter()
    .map(|rel| dir.join(rel))
    .find(|p| p.is_file())
}

fn hash_developer_clang(
    h: &mut CanonicalHasher,
    digest_cache: &DigestCache,
) -> Result<(), &'static str> {
    match developer_clang() {
        Some(clang) => hash_resolved_tool(h, "developer-clang", &clang, digest_cache),
        None => {
            h.str("developer-clang-absent");
            Ok(())
        }
    }
}

pub fn hash_xcrun_target(
    h: &mut CanonicalHasher,
    object_format: ObjectFormat,
    digest_cache: &DigestCache,
) -> Result<(), &'static str> {
    if object_format == ObjectFormat::MachO {
        hash_developer_clang(h, digest_cache)?;
    }
    Ok(())
}

pub fn hash_c_toolchain(
    h: &mut CanonicalHasher,
    cwd: &Path,
    digest_cache: &DigestCache,
) -> Result<(), &'static str> {
    let object_format = host_profile().object_format;
    let path_env = std::env::var_os("PATH");
    let resolve = |spec: &str| resolve_executable(spec, cwd, path_env.as_deref(), object_format);
    let triples: Vec<String> = ["TARGET", "HOST"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .collect();
    for (var, fallback) in [("CC", "cc"), ("CXX", "c++"), ("AR", "ar")] {
        let mut names = vec![format!("TARGET_{var}"), format!("HOST_{var}")];
        for triple in &triples {
            names.push(format!("{var}_{triple}"));
            names.push(format!("{var}_{}", triple.replace('-', "_")));
        }
        let mut specs: Vec<String> = names
            .iter()
            .filter_map(|name| std::env::var(name).ok())
            .collect();
        specs.push(std::env::var(var).unwrap_or_else(|_| fallback.to_string()));
        for spec in specs {
            h.str(var);
            let words: Vec<&str> = match resolve(&spec) {
                Some(_) => vec![spec.as_str()],
                None => spec
                    .split_whitespace()
                    .filter(|word| !word.starts_with('-'))
                    .collect(),
            };
            for word in words {
                match resolve(word) {
                    Some(tool) => hash_resolved_tool(h, "c-tool", &tool, digest_cache)?,
                    None => {
                        h.str("c-tool-absent").str(word);
                    }
                }
            }
        }
    }
    hash_xcrun_target(h, object_format, digest_cache)
}

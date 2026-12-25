use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

use hstn_core::{
    ArgToken, CanonicalHasher, CrateType, Digest, ExternMap, InterfaceId, ProbeId, ProbeSpec,
    RPath, Root, TargetKind, UnitId, UnitSpec,
};
use hstn_runtime::{DigestCache, RootBindings};
use hstn_sys::{ObjectFormat, host_profile, is_executable_file, path_to_os_bytes};

const VALUE_FLAGS: &[&str] = &[
    "--cfg",
    "--check-cfg",
    "--cap-lints",
    "--target",
    "--edition",
    "--error-format",
    "--json",
    "--sysroot",
    "--remap-path-prefix",
    "--remap-path-scope",
    "--env-set",
    "--color",
    "--explain",
    "--crate-name",
    "--crate-type",
    "--out-dir",
    "--emit",
    "--extern",
    "--jobs-frontend",
    "-A",
    "-W",
    "-D",
    "-F",
    "-Z",
    "-C",
    "-L",
    "-l",
    "-o",
    "--force-warn",
];

const ROOT_TOKENS: &[(Root, &str, &str)] = &[
    (Root::Target, "$HSTN_ROOT_TARGET", "$HSTN_ROOT_TARGET_ESC"),
    (Root::Ws, "$HSTN_ROOT_WS", "$HSTN_ROOT_WS_ESC"),
    (Root::CargoHome, "$HSTN_ROOT_CARGO", "$HSTN_ROOT_CARGO_ESC"),
    (
        Root::Sysroot,
        "$HSTN_ROOT_SYSROOT",
        "$HSTN_ROOT_SYSROOT_ESC",
    ),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmitClass {
    CheckMetadata,
    General,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugSharing {
    NotLinkedDebug,
    RemappedElf,
    PinTarget,
}

#[derive(Clone, Debug)]
pub struct ParsedJob {
    pub crate_name: String,
    pub extra_filename: String,
    pub out_dir: PathBuf,
    pub explicit_output: Option<PathBuf>,
    pub incremental_dir: Option<PathBuf>,
    pub unit_id: UnitId,
    pub probe_id: ProbeId,
    pub bindings: RootBindings,
    pub emit_class: EmitClass,
    pub debug_sharing: DebugSharing,
    pub has_debuginfo: bool,
    pub is_linked: bool,
    pub is_build_script: bool,
    pub is_proc_macro: bool,
    pub is_workspace_crate: bool,
    pub has_explicit_threads: bool,
    pub use_fast_linker: bool,
}

#[derive(Clone, Debug)]
pub enum CompilePlan {
    Probe,
    Private { crate_name: String, reason: String },
    Shareable(Box<ParsedJob>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeLibKind {
    Static = 0,
    Dylib = 1,
    Framework = 2,
    Default = 3,
}

#[derive(Clone, Debug)]
struct NativeLibSpec {
    kind: NativeLibKind,
    name: String,
    verbatim: bool,
    no_bundle: bool,
}

struct LinkInputContext<'a> {
    cwd: &'a Path,
    target_triple: &'a str,
    object_format: ObjectFormat,
    is_linked: bool,
    bundles_native_static: bool,
    explicit_linker: Option<&'a str>,
    linker_flavor: Option<&'a str>,
    link_args: &'a [String],
    native_search_dirs: &'a [PathBuf],
    native_libs: &'a [NativeLibSpec],
    path_env: Option<&'a OsStr>,
    fast_linker: bool,
    digest_cache: &'a DigestCache,
}

pub fn flag_value<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Option<&'a str> {
    let a = &args[*i];
    if a == flag {
        *i += 1;
        return args.get(*i).map(String::as_str);
    }
    a.strip_prefix(flag)
        .and_then(|rest| {
            rest.strip_prefix('=')
                .or(if flag.len() == 2 && flag.starts_with('-') {
                    Some(rest)
                } else {
                    None
                })
        })
        .filter(|v| !v.is_empty())
}

pub fn classify(
    args: &[String],
    bundle: Digest,
    sysroot: &Path,
    digest_cache: &DigestCache,
) -> CompilePlan {
    let compiler_args = if args.is_empty() { &[][..] } else { &args[1..] };

    let mut crate_name = String::new();
    let mut crate_types: Vec<String> = Vec::new();
    let mut emit_kinds: Vec<String> = Vec::new();
    let mut features: BTreeSet<String> = BTreeSet::new();
    let mut extra_filename = String::new();
    let mut out_dir: Option<PathBuf> = None;
    let mut explicit_output: Option<PathBuf> = None;
    let mut incremental_dir: Option<PathBuf> = None;
    let mut explicit_linker: Option<String> = None;
    let mut linker_flavor: Option<String> = None;
    let mut link_args: Vec<String> = Vec::new();
    let mut native_search_dirs: Vec<PathBuf> = Vec::new();
    let mut native_libs: Vec<NativeLibSpec> = Vec::new();
    let mut target_triple = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
    let mut profile_tag = "dev".to_string();
    let mut is_test = false;
    let mut response_file = false;
    let mut stdin_input = false;
    let mut has_debuginfo = false;
    let mut uses_split_debuginfo = false;
    let mut has_explicit_remap_scope = false;
    let mut has_explicit_threads = false;
    let mut has_explicit_linker_override = false;
    let mut has_explicit_target = false;
    let mut extern_pairs: Vec<(String, PathBuf)> = Vec::new();
    let mut input_paths: Vec<PathBuf> = Vec::new();

    let mut i = 0;
    while i < compiler_args.len() {
        let a = compiler_args[i].as_str();
        if a == "-vV"
            || a == "--version"
            || a == "-V"
            || a == "-h"
            || a == "--help"
            || a == "--print"
            || a.starts_with("--print=")
            || a == "--explain"
        {
            return CompilePlan::Probe;
        }
        if a.starts_with('@') {
            response_file = true;
            i += 1;
            continue;
        }
        if a == "-" {
            stdin_input = true;
            i += 1;
            continue;
        }
        if a == "--test" {
            is_test = true;
            i += 1;
            continue;
        }
        if a == "-g" {
            has_debuginfo = true;
            i += 1;
            continue;
        }
        if let Some(v) = flag_value(compiler_args, &mut i, "--crate-name") {
            crate_name = v.to_string();
        } else if let Some(v) = flag_value(compiler_args, &mut i, "--crate-type") {
            crate_types.extend(v.split(',').map(String::from));
        } else if let Some(v) = flag_value(compiler_args, &mut i, "--emit") {
            for item in v.split(',') {
                let kind = item.split_once('=').map_or(item, |(k, _)| k);
                if !kind.is_empty() {
                    emit_kinds.push(kind.to_string());
                }
            }
        } else if let Some(v) = flag_value(compiler_args, &mut i, "--out-dir") {
            out_dir = Some(PathBuf::from(v));
        } else if let Some(v) = flag_value(compiler_args, &mut i, "-o") {
            explicit_output = Some(PathBuf::from(v));
        } else if let Some(v) = flag_value(compiler_args, &mut i, "--target") {
            target_triple = v.to_string();
            has_explicit_target = true;
        } else if flag_value(compiler_args, &mut i, "--remap-path-scope").is_some() {
            has_explicit_remap_scope = true;
        } else if flag_value(compiler_args, &mut i, "--jobs-frontend").is_some() {
            has_explicit_threads = true;
        } else if let Some(v) = flag_value(compiler_args, &mut i, "--cfg") {
            if let Some(feat) = v
                .strip_prefix("feature=\"")
                .and_then(|s| s.strip_suffix('"'))
            {
                features.insert(feat.to_string());
            }
        } else if let Some(v) = flag_value(compiler_args, &mut i, "--extern") {
            if let Some((name, path)) = v.split_once('=') {
                let clean_name = name.rsplit_once(':').map_or(name, |(_, n)| n);
                extern_pairs.push((clean_name.to_string(), PathBuf::from(path)));
            }
        } else if let Some(v) = flag_value(compiler_args, &mut i, "-L") {
            if let Some(dir) = parse_native_search_dir(v) {
                native_search_dirs.push(dir);
            }
        } else if let Some(v) = flag_value(compiler_args, &mut i, "-l") {
            if let Some(spec) = parse_native_lib_spec(v) {
                native_libs.push(spec);
            }
        } else if let Some(v) = flag_value(compiler_args, &mut i, "-Z") {
            if v.starts_with("threads=") || v == "threads" {
                has_explicit_threads = true;
            }
            if v.starts_with("linker-features=") {
                has_explicit_linker_override = true;
            }
        } else if let Some(v) = flag_value(compiler_args, &mut i, "-C") {
            let (k, val) = v.split_once('=').unwrap_or((v, ""));
            match k {
                "extra-filename" => extra_filename = val.to_string(),
                "incremental" if !val.is_empty() => incremental_dir = Some(PathBuf::from(val)),
                "linker" if !val.is_empty() => {
                    explicit_linker = Some(val.to_string());
                    has_explicit_linker_override = true;
                }
                "linker-flavor" if !val.is_empty() => {
                    linker_flavor = Some(val.to_string());
                    has_explicit_linker_override = true;
                }
                "linker-features" => {
                    has_explicit_linker_override = true;
                }
                "link-arg" if !val.is_empty() => {
                    link_args.push(val.to_string());
                    has_explicit_linker_override = true;
                }
                "link-args" if !val.is_empty() => {
                    link_args.extend(val.split_whitespace().map(String::from));
                    has_explicit_linker_override = true;
                }
                "opt-level" => {
                    if !matches!(val, "" | "0") {
                        profile_tag = format!("opt-{val}");
                    }
                }
                "debuginfo" => {
                    has_debuginfo =
                        !matches!(val, "" | "0" | "none" | "false" | "n" | "no" | "off");
                }
                "split-debuginfo" => {
                    uses_split_debuginfo = !matches!(val, "" | "off");
                }
                _ => {}
            }
        } else if VALUE_FLAGS.contains(&a) {
            i += 1;
        } else if !a.starts_with('-') {
            input_paths.push(PathBuf::from(a));
        }
        i += 1;
    }

    if crate_name.is_empty() && input_paths.is_empty() && !stdin_input {
        return CompilePlan::Probe;
    }
    let label = if crate_name.is_empty() {
        "crate".to_string()
    } else {
        crate_name.clone()
    };

    if std::env::var_os("HSTN_NO_REUSE").is_some_and(|v| v == "1") {
        return CompilePlan::Private {
            crate_name: label,
            reason: "no-reuse".into(),
        };
    }
    if response_file {
        return CompilePlan::Private {
            crate_name: label,
            reason: "response-file".into(),
        };
    }
    if stdin_input {
        return CompilePlan::Private {
            crate_name: label,
            reason: "stdin".into(),
        };
    }
    if input_paths.len() != 1 {
        return CompilePlan::Private {
            crate_name: label,
            reason: "multi-input".into(),
        };
    }

    let cwd = match std::env::current_dir() {
        Ok(c) => c,
        Err(_) => {
            return CompilePlan::Private {
                crate_name: label,
                reason: "no-cwd".into(),
            };
        }
    };

    let resolved_out_dir = match (&out_dir, &explicit_output) {
        (Some(d), _) => absolutize(&cwd, d),
        (None, Some(o)) => absolutize(&cwd, o)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| cwd.clone()),
        (None, None) => cwd.clone(),
    };
    let resolved_explicit = explicit_output.as_ref().map(|o| absolutize(&cwd, o));
    let resolved_incremental = incremental_dir.as_ref().map(|d| absolutize(&cwd, d));

    let target_root =
        find_target_root(&resolved_out_dir).unwrap_or_else(|| resolved_out_dir.clone());
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|h| PathBuf::from(h).join(".cargo"))
        });

    let mut bindings = RootBindings::new()
        .with_root(Root::Ws, &cwd)
        .with_root(Root::Target, &target_root)
        .with_root(Root::Sysroot, sysroot);
    if let Some(ch) = cargo_home {
        bindings = bindings.with_root(Root::CargoHome, ch);
    }
    if let Some(virt) = std::env::var_os("HSTN_VIRTUAL_WS_ROOT").filter(|v| !v.is_empty()) {
        bindings = bindings.with_virtual_ws_root(path_to_os_bytes(Path::new(&virt)));
    }

    let primary_input = absolutize(&cwd, &input_paths[0]);
    let is_workspace_crate =
        path_to_rpath(&primary_input, &bindings).is_some_and(|rp| rp.root() == Root::Ws);

    let mut demanded: BTreeSet<CrateType> = BTreeSet::new();
    for ct in &crate_types {
        if let Some(mapped) = map_crate_type(ct) {
            demanded.insert(mapped);
        }
    }
    if demanded.is_empty() {
        demanded.insert(CrateType::Bin);
    }
    let emits_link = emit_kinds.is_empty() || emit_kinds.iter().any(|e| e == "link");
    let links_crate = is_test
        || demanded.iter().any(|ct| {
            matches!(
                ct,
                CrateType::Bin | CrateType::Dylib | CrateType::Cdylib | CrateType::ProcMacro
            )
        });
    let is_linked = emits_link && links_crate;
    let bundles_native_static = emits_link
        && !is_linked
        && demanded
            .iter()
            .any(|ct| matches!(ct, CrateType::Lib | CrateType::Rlib | CrateType::Staticlib));

    let mut extern_map = ExternMap::default();
    if is_linked {
        for (idx, (name, path)) in extern_pairs.iter().enumerate() {
            let abs = absolutize(&cwd, path);
            let Ok(digest) = digest_cache.hash_file(&abs) else {
                return CompilePlan::Private {
                    crate_name: label,
                    reason: format!("missing-extern:{name}"),
                };
            };
            let ext = abs.extension().and_then(|e| e.to_str()).unwrap_or("bin");
            let key = format!("{name}:{ext}:{idx}");
            extern_map.insert(key, InterfaceId(digest));
        }
    } else {
        let mut grouped: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for (name, path) in &extern_pairs {
            grouped
                .entry(name.clone())
                .or_default()
                .push(absolutize(&cwd, path));
        }
        for (name, paths) in grouped {
            let preferred = paths
                .iter()
                .find(|p| p.extension().and_then(|e| e.to_str()) == Some("rmeta"))
                .unwrap_or(&paths[0]);
            let Ok(digest) = digest_cache.hash_file(preferred) else {
                return CompilePlan::Private {
                    crate_name: label,
                    reason: format!("missing-extern:{name}"),
                };
            };
            extern_map.insert(name, InterfaceId(digest));
        }
    }
    let target_kind = if is_test {
        TargetKind::Test
    } else if label.starts_with("build_script_") {
        TargetKind::BuildScript
    } else if demanded.contains(&CrateType::Bin) {
        TargetKind::Bin
    } else {
        TargetKind::Lib
    };

    let is_build_script =
        target_kind == TargetKind::BuildScript && demanded.contains(&CrateType::Bin) && emits_link;
    let is_proc_macro = demanded.contains(&CrateType::ProcMacro);

    let emit_class = if !emit_kinds.is_empty()
        && emit_kinds.iter().any(|e| e == "metadata")
        && emit_kinds
            .iter()
            .all(|e| e == "metadata" || e == "dep-info")
        && !is_build_script
        && !is_proc_macro
        && resolved_explicit.is_none()
        && resolved_incremental.is_none()
    {
        EmitClass::CheckMetadata
    } else {
        EmitClass::General
    };

    let profile = host_profile();
    let uses_compressed_debug = link_args
        .iter()
        .any(|a| a.contains("compress-debug-sections"));
    let debug_sharing = if !has_debuginfo || !is_linked {
        DebugSharing::NotLinkedDebug
    } else if profile.object_format == ObjectFormat::Elf
        && target_triple.contains("linux")
        && resolved_incremental.is_none()
        && !uses_split_debuginfo
        && !uses_compressed_debug
        && !has_explicit_remap_scope
    {
        DebugSharing::RemappedElf
    } else {
        DebugSharing::PinTarget
    };

    let path_env = std::env::var_os("PATH");
    let want_fast_linker = std::env::var_os("HSTN_FAST_LINKER").is_some_and(|v| v == "1");
    let host_supports_lld = match (profile.object_format, profile.arch) {
        (ObjectFormat::Elf, "x86_64") => true,
        (ObjectFormat::Elf, _) => {
            resolve_executable("ld.lld", &cwd, path_env.as_deref(), profile.object_format).is_some()
        }
        (ObjectFormat::Coff, _) => true,
        _ => false,
    };
    let use_fast_linker = is_linked
        && want_fast_linker
        && !has_explicit_target
        && !has_explicit_linker_override
        && host_supports_lld;

    let link_ctx = LinkInputContext {
        cwd: &cwd,
        target_triple: &target_triple,
        object_format: profile.object_format,
        is_linked,
        bundles_native_static,
        explicit_linker: explicit_linker.as_deref(),
        linker_flavor: linker_flavor.as_deref(),
        link_args: &link_args,
        native_search_dirs: &native_search_dirs,
        native_libs: &native_libs,
        path_env: path_env.as_deref(),
        fast_linker: use_fast_linker,
        digest_cache,
    };
    let linker_id = match compute_linker_id(&link_ctx) {
        Ok(id) => id,
        Err(reason) => {
            return CompilePlan::Private {
                crate_name: label,
                reason: reason.into(),
            };
        }
    };

    let unit_spec = UnitSpec {
        pkg: label.clone(),
        target_kind,
        demanded_crate_types: demanded,
        profile: profile_tag,
        features,
        target_spec: target_triple,
    };
    let unit_id = unit_spec.unit_id();

    let mut norm_args = normalize_args(compiler_args, &cwd, &bindings);
    match debug_sharing {
        DebugSharing::PinTarget => {
            if let Some(target_digest) = bindings.root_value_digest(Root::Target) {
                norm_args.push(ArgToken::literal(&format!(
                    "hstn-linked-debug-target={}",
                    target_digest.to_hex()
                )));
            }
        }
        DebugSharing::RemappedElf => {
            norm_args.push(ArgToken::literal("hstn-debug-sharing=remapped-elf-v1"));
        }
        DebugSharing::NotLinkedDebug => {}
    }
    let probe_spec = ProbeSpec {
        bundle,
        host: format!("{}-{}", profile.os, profile.arch),
        linker_id,
        unit_id,
        args: norm_args,
        externs: extern_map,
    };
    let probe_id = probe_spec.probe_id();

    CompilePlan::Shareable(Box::new(ParsedJob {
        crate_name: label,
        extra_filename,
        out_dir: resolved_out_dir,
        explicit_output: resolved_explicit,
        incremental_dir: resolved_incremental,
        unit_id,
        probe_id,
        bindings,
        emit_class,
        debug_sharing,
        has_debuginfo,
        is_linked,
        is_build_script,
        is_proc_macro,
        is_workspace_crate,
        has_explicit_threads,
        use_fast_linker,
    }))
}

fn parse_native_search_dir(val: &str) -> Option<PathBuf> {
    let (prefix, path_str) = match val.split_once('=') {
        Some((k @ ("dependency" | "crate" | "native" | "framework" | "all"), d)) => (Some(k), d),
        _ => (None, val),
    };
    match prefix {
        Some("dependency" | "crate" | "framework") => None,
        _ if !path_str.is_empty() => Some(PathBuf::from(path_str)),
        _ => None,
    }
}

fn parse_native_lib_spec(val: &str) -> Option<NativeLibSpec> {
    let (kind_part, name_part) = match val.split_once('=') {
        Some((k, n)) => (Some(k), n),
        None => (None, val),
    };
    let clean_name = name_part.split_once(':').map_or(name_part, |(n, _)| n);
    if clean_name.is_empty() {
        return None;
    }
    let mut verbatim = false;
    let mut no_bundle = false;
    let kind = match kind_part {
        None => NativeLibKind::Default,
        Some(raw_kind) => {
            let mut parts = raw_kind.split(':');
            let base = parts.next().unwrap_or_default();
            if let Some(mods) = parts.next() {
                for m in mods.split(',') {
                    match m {
                        "+verbatim" => verbatim = true,
                        "-bundle" => no_bundle = true,
                        _ => {}
                    }
                }
            }
            match base {
                "static" => NativeLibKind::Static,
                "dylib" | "raw-dylib" => NativeLibKind::Dylib,
                "framework" => NativeLibKind::Framework,
                _ => NativeLibKind::Default,
            }
        }
    };
    Some(NativeLibSpec {
        kind,
        name: clean_name.to_string(),
        verbatim,
        no_bundle,
    })
}

fn resolve_executable(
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

fn hash_resolved_tool(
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

fn find_native_lib_in_dirs(
    lib: &NativeLibSpec,
    dirs: &[PathBuf],
    cwd: &Path,
    object_format: ObjectFormat,
) -> Option<PathBuf> {
    let mut candidates: Vec<String> = Vec::new();
    if lib.verbatim {
        candidates.push(lib.name.clone());
    } else {
        match (lib.kind, object_format) {
            (NativeLibKind::Static, ObjectFormat::Coff) => {
                candidates.push(format!("{}.lib", lib.name));
                candidates.push(format!("lib{}.a", lib.name));
            }
            (NativeLibKind::Static, _) => {
                candidates.push(format!("lib{}.a", lib.name));
            }
            (NativeLibKind::Dylib, ObjectFormat::Coff) => {
                candidates.push(format!("{}.dll.lib", lib.name));
                candidates.push(format!("{}.lib", lib.name));
                candidates.push(format!("{}.dll", lib.name));
            }
            (NativeLibKind::Dylib, ObjectFormat::MachO) => {
                candidates.push(format!("lib{}.dylib", lib.name));
            }
            (NativeLibKind::Dylib, ObjectFormat::Elf) => {
                candidates.push(format!("lib{}.so", lib.name));
            }
            (NativeLibKind::Default, ObjectFormat::Coff) => {
                candidates.push(format!("{}.lib", lib.name));
                candidates.push(format!("{}.dll.lib", lib.name));
                candidates.push(format!("lib{}.a", lib.name));
            }
            (NativeLibKind::Default, ObjectFormat::MachO) => {
                candidates.push(format!("lib{}.dylib", lib.name));
                candidates.push(format!("lib{}.a", lib.name));
            }
            (NativeLibKind::Default, ObjectFormat::Elf) => {
                candidates.push(format!("lib{}.so", lib.name));
                candidates.push(format!("lib{}.a", lib.name));
            }
            (NativeLibKind::Framework, _) => return None,
        }
    }
    for dir in dirs {
        let abs_dir = absolutize(cwd, dir);
        for name in &candidates {
            let p = abs_dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn compute_linker_id(ctx: &LinkInputContext<'_>) -> Result<Digest, &'static str> {
    if !ctx.is_linked && !ctx.bundles_native_static {
        return Ok(Digest::hash_bytes(b"hstn.no-link.v1"));
    }
    let has_static_bundle = ctx.bundles_native_static
        && ctx
            .native_libs
            .iter()
            .any(|l| l.kind == NativeLibKind::Static && !l.no_bundle);
    if !ctx.is_linked && !has_static_bundle {
        return Ok(Digest::hash_bytes(b"hstn.no-link.v1"));
    }

    let mut h = CanonicalHasher::new("hstn.linker.v2");
    h.u8(ctx.is_linked as u8)
        .u8(ctx.object_format as u8)
        .u8(ctx.fast_linker as u8)
        .str(ctx.target_triple)
        .str(ctx.linker_flavor.unwrap_or_default());

    if ctx.is_linked {
        if let Some(spec) = ctx.explicit_linker {
            let resolved = resolve_executable(spec, ctx.cwd, ctx.path_env, ctx.object_format)
                .ok_or("unresolved-linker")?;
            hash_resolved_tool(&mut h, "explicit-linker", &resolved, ctx.digest_cache)?;
        } else {
            match ctx.object_format {
                ObjectFormat::MachO | ObjectFormat::Elf => {
                    let default_name = match ctx.linker_flavor {
                        Some("ld" | "gnu") => "ld",
                        Some("ld.lld" | "gnu-lld" | "lld") => "ld.lld",
                        _ => "cc",
                    };
                    let resolved =
                        resolve_executable(default_name, ctx.cwd, ctx.path_env, ctx.object_format)
                            .ok_or("unresolved-linker")?;
                    hash_resolved_tool(&mut h, "default-linker", &resolved, ctx.digest_cache)?;
                    if default_name == "cc"
                        && let Some(ld) =
                            resolve_executable("ld", ctx.cwd, ctx.path_env, ctx.object_format)
                    {
                        hash_resolved_tool(&mut h, "path-ld", &ld, ctx.digest_cache)?;
                    }
                    for var in [
                        "DEVELOPER_DIR",
                        "SDKROOT",
                        "MACOSX_DEPLOYMENT_TARGET",
                        "LIBRARY_PATH",
                        "LD_LIBRARY_PATH",
                        "DYLD_LIBRARY_PATH",
                    ] {
                        h.str(var);
                        if let Some(v) = std::env::var_os(var) {
                            h.u8(1).bytes(&path_to_os_bytes(Path::new(&v)));
                        } else {
                            h.u8(0);
                        }
                    }
                }
                ObjectFormat::Coff => {
                    let tool = if ctx.target_triple.contains("gnu") {
                        "gcc.exe"
                    } else if ctx.linker_flavor.is_some_and(|f| f.contains("lld")) {
                        "lld-link.exe"
                    } else {
                        "link.exe"
                    };
                    if let Some(resolved) =
                        resolve_executable(tool, ctx.cwd, ctx.path_env, ctx.object_format)
                    {
                        hash_resolved_tool(&mut h, "coff-linker", &resolved, ctx.digest_cache)?;
                    } else if tool == "link.exe" {
                        h.str("coff-msvc-autodiscovery");
                        for var in [
                            "VCToolsInstallDir",
                            "VCINSTALLDIR",
                            "WindowsSdkDir",
                            "WindowsSDKVersion",
                            "LIB",
                        ] {
                            h.str(var);
                            if let Some(v) = std::env::var_os(var) {
                                h.u8(1).bytes(&path_to_os_bytes(Path::new(&v)));
                            } else {
                                h.u8(0);
                            }
                        }
                    } else {
                        return Err("unresolved-linker");
                    }
                }
            }
        }

        for arg in ctx.link_args {
            if let Some(ld_name) = arg
                .strip_prefix("-fuse-ld=")
                .or_else(|| arg.strip_prefix("-Wl,-fuse-ld="))
                && !ld_name.is_empty()
            {
                let found = if ld_name.contains('/') || ld_name.contains('\\') {
                    resolve_executable(ld_name, ctx.cwd, ctx.path_env, ctx.object_format)
                } else {
                    resolve_executable(
                        &format!("ld.{ld_name}"),
                        ctx.cwd,
                        ctx.path_env,
                        ctx.object_format,
                    )
                    .or_else(|| {
                        resolve_executable(ld_name, ctx.cwd, ctx.path_env, ctx.object_format)
                    })
                };
                let resolved = found.ok_or("unresolved-fuse-ld")?;
                hash_resolved_tool(&mut h, "fuse-ld", &resolved, ctx.digest_cache)?;
            } else if let Some(rsp) = arg.strip_prefix('@')
                && !rsp.is_empty()
            {
                let abs = absolutize(ctx.cwd, Path::new(rsp));
                let d = ctx
                    .digest_cache
                    .hash_file(&abs)
                    .map_err(|_| "unresolved-link-response-file")?;
                h.str("link-rsp").digest(&d);
            } else if let Some(script) = arg
                .strip_prefix("-T")
                .or_else(|| arg.strip_prefix("-Wl,-T,"))
                .or_else(|| arg.strip_prefix("--script="))
                .or_else(|| arg.strip_prefix("-Wl,--script="))
                && !script.is_empty()
            {
                let abs = absolutize(ctx.cwd, Path::new(script));
                let d = ctx
                    .digest_cache
                    .hash_file(&abs)
                    .map_err(|_| "unresolved-linker-script")?;
                h.str("linker-script").digest(&d);
            } else if !arg.starts_with('-') {
                let abs = absolutize(ctx.cwd, Path::new(arg));
                if abs.is_file()
                    && let Ok(d) = ctx.digest_cache.hash_file(&abs)
                {
                    h.str("link-arg-file").digest(&d);
                }
            }
        }
    }

    for lib in ctx.native_libs {
        let relevant = if ctx.is_linked {
            lib.kind != NativeLibKind::Framework
        } else {
            lib.kind == NativeLibKind::Static && !lib.no_bundle
        };
        if !relevant {
            continue;
        }
        if let Some(found) =
            find_native_lib_in_dirs(lib, ctx.native_search_dirs, ctx.cwd, ctx.object_format)
        {
            let d = ctx
                .digest_cache
                .hash_file(&found)
                .map_err(|_| "unreadable-native-lib")?;
            h.str("native-lib")
                .u8(lib.kind as u8)
                .str(&lib.name)
                .digest(&d);
        } else if lib.kind == NativeLibKind::Static && !lib.no_bundle {
            return Err("unresolved-native-static-lib");
        } else {
            h.str("system-lib").u8(lib.kind as u8).str(&lib.name);
        }
    }

    Ok(h.finalize())
}

pub fn path_to_rpath(abs: &Path, bindings: &RootBindings) -> Option<RPath> {
    let mut candidates: Vec<(usize, Root, &Path)> =
        [Root::Target, Root::Ws, Root::CargoHome, Root::Sysroot]
            .into_iter()
            .filter_map(|r| bindings.get(r).map(|p| (p.as_os_str().len(), r, p)))
            .collect();
    candidates.sort_by_key(|c| std::cmp::Reverse(c.0));

    let norm = clean_lexically(abs);
    let mut canon_abs: Option<PathBuf> = None;
    for (_, root, base) in &candidates {
        let base_clean = clean_lexically(base);
        if let Ok(rel) = norm.strip_prefix(&base_clean)
            && let Ok(rp) = RPath::new(*root, path_to_os_bytes(rel))
        {
            return Some(rp);
        }
    }
    for (_, root, base) in candidates {
        let c_abs =
            canon_abs.get_or_insert_with(|| fs::canonicalize(abs).unwrap_or_else(|_| norm.clone()));
        if let Ok(c_base) = fs::canonicalize(base)
            && let Ok(rel) = c_abs.strip_prefix(&c_base)
            && let Ok(rp) = RPath::new(root, path_to_os_bytes(rel))
        {
            return Some(rp);
        }
    }
    None
}

fn strip_verbatim(s: &str) -> Option<String> {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        Some(format!(r"\\{rest}"))
    } else {
        s.strip_prefix(r"\\?\").map(String::from)
    }
}

fn clean_root_for_restore(path: &Path) -> Option<String> {
    let raw = path.to_str()?;
    let stripped = strip_verbatim(raw).unwrap_or_else(|| raw.to_string());
    let trimmed = stripped.trim_end_matches(['/', '\\']);
    (trimmed.len() > 1).then(|| trimmed.to_string())
}

fn native_root_variants(path: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |s: String| {
        let trimmed = s.trim_end_matches(['/', '\\']);
        if trimmed.len() > 1 && !out.iter().any(|existing: &String| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    };
    if let Some(s) = path.to_str() {
        if let Some(stripped) = strip_verbatim(s) {
            push(stripped);
        }
        push(s.to_string());
    }
    if let Ok(canon) = fs::canonicalize(path)
        && let Some(cs) = canon.to_str()
    {
        if let Some(stripped) = strip_verbatim(cs) {
            push(stripped);
        }
        push(cs.to_string());
    }
    out
}

fn root_string_variants(path: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for v in native_root_variants(path) {
        if v.contains('\\') {
            let fwd = v.replace('\\', "/");
            if fwd.len() > 1 && !out.contains(&fwd) {
                out.push(fwd);
            }
        }
        if v.len() > 1 && !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

pub fn replace_roots_with_tokens(
    text: &str,
    bindings: &RootBindings,
    extra_filename: &str,
) -> String {
    let mut pairs: Vec<(String, &'static str)> = Vec::new();
    for &(r, tok, esc_tok) in ROOT_TOKENS {
        if let Some(p) = bindings.get(r) {
            for v in root_string_variants(p) {
                if v.contains('\\') {
                    let esc = v.replace('\\', r"\\");
                    if !pairs.iter().any(|(existing, _)| existing == &esc) {
                        pairs.push((esc, esc_tok));
                    }
                }
                if !pairs.iter().any(|(existing, _)| existing == &v) {
                    pairs.push((v, tok));
                }
            }
        }
    }
    pairs.sort_by_key(|(s, _)| std::cmp::Reverse(s.len()));
    let mut out = text.to_string();
    for (root, tok) in pairs {
        out = out.replace(&root, tok);
    }
    if !extra_filename.is_empty() {
        out = out.replace(extra_filename, "$HSTN_EXTRA");
    }
    out
}

pub fn restore_root_tokens(text: &str, bindings: &RootBindings, extra_filename: &str) -> String {
    let mut out = text.to_string();
    for &(r, tok, esc_tok) in ROOT_TOKENS {
        if let Some(clean) = bindings.get(r).and_then(clean_root_for_restore) {
            let escaped = clean.replace('\\', r"\\");
            out = out.replace(esc_tok, &escaped);
            out = out.replace(tok, &clean);
        }
    }
    out.replace("$HSTN_EXTRA", extra_filename)
}

pub fn prepare_compile_args(
    args: &[String],
    job: &ParsedJob,
    ws_virt: &str,
    tail_threads: usize,
) -> Vec<String> {
    let unit_meta = &job.unit_id.0.to_hex()[..16];
    let mut out = Vec::with_capacity(args.len() + 10);
    let mut replaced_meta = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if job.incremental_dir.is_some() {
            if a == "-C" && args.get(i + 1).is_some_and(|v| v.starts_with("metadata=")) {
                out.push("-C".to_string());
                out.push(format!("metadata={unit_meta}"));
                replaced_meta = true;
                i += 2;
                continue;
            }
            if a.starts_with("-Cmetadata=") {
                out.push(format!("-Cmetadata={unit_meta}"));
                replaced_meta = true;
                i += 1;
                continue;
            }
        }
        out.push(args[i].clone());
        i += 1;
    }
    if job.incremental_dir.is_some() && !replaced_meta {
        out.push("-C".to_string());
        out.push(format!("metadata={unit_meta}"));
    }
    out.push("-Z".to_string());
    out.push(format!("remap-cwd-prefix={ws_virt}"));
    if tail_threads > 1 && !job.has_explicit_threads {
        out.push("-Z".to_string());
        out.push(format!("threads={tail_threads}"));
    }
    if job.use_fast_linker {
        out.push("-Z".to_string());
        out.push("unstable-options".to_string());
        out.push("-C".to_string());
        out.push("linker-features=+lld".to_string());
    }
    if job.is_proc_macro && host_profile().object_format == ObjectFormat::MachO {
        out.push("-C".to_string());
        out.push(format!(
            "link-arg=-Wl,-install_name,@rpath/lib{}.dylib",
            job.crate_name
        ));
    }
    if job.incremental_dir.is_none() {
        if job.debug_sharing == DebugSharing::RemappedElf {
            out.push("--remap-path-scope=debuginfo,object".to_string());
        }
        if let Some(target) = job.bindings.get(Root::Target) {
            for prefix in native_root_variants(target) {
                out.push(format!("--remap-path-prefix={prefix}=/hstn-root-target"));
            }
        }
        if let Some(ch) = job.bindings.get(Root::CargoHome) {
            for prefix in native_root_variants(ch) {
                out.push(format!("--remap-path-prefix={prefix}=/hstn-root-cargo"));
            }
        }
    }
    out
}

pub fn absolutize(cwd: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        clean_lexically(p)
    } else {
        clean_lexically(&cwd.join(p))
    }
}

pub fn clean_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn find_target_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|a| a.join("CACHEDIR.TAG").is_file())
        .map(Path::to_path_buf)
}

fn map_crate_type(s: &str) -> Option<CrateType> {
    match s {
        "bin" => Some(CrateType::Bin),
        "lib" => Some(CrateType::Lib),
        "rlib" => Some(CrateType::Rlib),
        "dylib" => Some(CrateType::Dylib),
        "cdylib" => Some(CrateType::Cdylib),
        "staticlib" => Some(CrateType::Staticlib),
        "proc-macro" => Some(CrateType::ProcMacro),
        _ => None,
    }
}

fn normalize_args(args: &[String], cwd: &Path, bindings: &RootBindings) -> Vec<ArgToken> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a.starts_with("--diagnostic-width") {
            if a == "--diagnostic-width" {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if a == "-C"
            && let Some(val) = args.get(i + 1)
            && (val.starts_with("incremental=")
                || val.starts_with("metadata=")
                || val.starts_with("extra-filename="))
        {
            i += 2;
            continue;
        }
        if a.starts_with("-Cincremental=")
            || a.starts_with("-Cmetadata=")
            || a.starts_with("-Cextra-filename=")
        {
            i += 1;
            continue;
        }
        if a == "--extern"
            && let Some(val) = args.get(i + 1)
        {
            let name = val.split_once('=').map_or(val.as_str(), |(n, _)| n);
            out.push(ArgToken::literal("--extern"));
            out.push(ArgToken::literal(name));
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--extern=") {
            let name = val.split_once('=').map_or(val, |(n, _)| n);
            out.push(ArgToken::literal(&format!("--extern={name}")));
            i += 1;
            continue;
        }
        if a == "-L"
            && let Some(val) = args.get(i + 1)
        {
            out.push(ArgToken::literal("-L"));
            out.push(normalize_l_value(val, cwd, bindings));
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("-L")
            && !val.is_empty()
        {
            out.push(ArgToken::literal("-L"));
            out.push(normalize_l_value(val, cwd, bindings));
            i += 1;
            continue;
        }
        if (a == "--out-dir" || a == "-o" || a == "--sysroot")
            && let Some(val) = args.get(i + 1)
        {
            out.push(ArgToken::literal(a));
            let abs = absolutize(cwd, Path::new(val));
            if let Some(rp) = path_to_rpath(&abs, bindings) {
                out.push(ArgToken::Path(rp));
            } else {
                out.push(ArgToken::literal(val));
            }
            i += 2;
            continue;
        }
        if !a.starts_with('-') {
            let abs = absolutize(cwd, Path::new(a));
            if let Some(rp) = path_to_rpath(&abs, bindings) {
                out.push(ArgToken::Path(rp));
                i += 1;
                continue;
            }
        }
        out.push(ArgToken::literal(a));
        i += 1;
    }
    out
}

fn normalize_l_value(val: &str, cwd: &Path, bindings: &RootBindings) -> ArgToken {
    let (prefix, path_str) = match val.split_once('=') {
        Some((k @ ("dependency" | "crate" | "native" | "framework" | "all"), d)) => (Some(k), d),
        _ => (None, val),
    };
    let abs = absolutize(cwd, Path::new(path_str));
    if let Some(rp) = path_to_rpath(&abs, bindings) {
        if prefix == Some("dependency") {
            return ArgToken::literal("dependency:$target");
        }
        return ArgToken::Path(rp);
    }
    ArgToken::literal(val)
}

pub fn collect_root_byte_variants(bindings: &RootBindings) -> Vec<(Root, Vec<u8>)> {
    let mut out: Vec<(Root, Vec<u8>)> = Vec::new();
    let mut push = |root: Root, bytes: Vec<u8>| {
        if bytes.len() > 1 && !out.iter().any(|(r, b)| *r == root && *b == bytes) {
            out.push((root, bytes));
        }
    };
    for r in [Root::Ws, Root::Target, Root::CargoHome] {
        if let Some(p) = bindings.get(r) {
            push(r, path_to_os_bytes(p));
            for v in root_string_variants(p) {
                if v.contains('\\') {
                    push(r, v.replace('\\', r"\\").into_bytes());
                }
                push(r, v.into_bytes());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_root_tokens_and_json_restore_avoid_verbatim_mixed_slashes() {
        let bindings_a = RootBindings::new()
            .with_root(Root::Ws, Path::new(r"\\?\D:\work\WS~1\"))
            .with_root(Root::Target, Path::new(r"D:\work\WS~1\target-a\"));
        let bindings_b = RootBindings::new()
            .with_root(Root::Ws, Path::new(r"\\?\D:\work\WS~2\"))
            .with_root(Root::Target, Path::new(r"\\?\D:\work\WS~2\target-b\"));

        let dep_text =
            r"D:\work\WS~1\target-a\debug\demo.d: D:/work/WS~1/src/lib.rs D:\work\WS~1\src\a.rs";
        let dep_norm = replace_roots_with_tokens(dep_text, &bindings_a, "-abc");
        assert!(!dep_norm.contains("WS~1") && !dep_norm.contains("target-a"));
        let dep_restored = restore_root_tokens(&dep_norm, &bindings_b, "-def");
        assert_eq!(
            dep_restored,
            r"D:\work\WS~2\target-b\debug\demo.d: D:\work\WS~2/src/lib.rs D:\work\WS~2\src\a.rs"
        );
        assert!(!dep_restored.contains(r"\\?\"));

        let cargo_json = r#"{"$message_type":"artifact","artifact":"D:\\work\\WS~1\\target-a\\debug\\deps\\libdemo-abc.rlib","spans":[{"file_name":"D:\\work\\WS~1\\src\\lib.rs"}]}"#;
        let json_norm = replace_roots_with_tokens(cargo_json, &bindings_a, "-abc");
        assert!(!json_norm.contains("WS~1") && !json_norm.contains("target-a"));
        let json_restored = restore_root_tokens(&json_norm, &bindings_b, "-def");
        let parsed: serde_json::Value = serde_json::from_str(&json_restored).unwrap();
        assert_eq!(
            parsed["artifact"].as_str(),
            Some(r"D:\work\WS~2\target-b\debug\deps\libdemo-def.rlib")
        );
        assert_eq!(
            parsed["spans"][0]["file_name"].as_str(),
            Some(r"D:\work\WS~2\src\lib.rs")
        );
    }

    #[test]
    fn compute_linker_id_tracks_replacement_path_change_and_native_static_bundles() {
        let dir = std::env::temp_dir().join(format!("hstn-plan-linker-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let d1 = dir.join("d1");
        let d2 = dir.join("d2");
        let nat = dir.join("native");
        fs::create_dir_all(&d1).unwrap();
        fs::create_dir_all(&d2).unwrap();
        fs::create_dir_all(&nat).unwrap();

        let l1 = d1.join("my-ld");
        let l2 = d2.join("my-ld");
        fs::write(&l1, b"linker-v1").unwrap();
        fs::write(&l2, b"linker-v2").unwrap();
        let archive = nat.join("libfoo.a");
        fs::write(&archive, b"archive-v1").unwrap();

        let cache = DigestCache::open(&dir.join("store"));
        let p1 = std::env::join_paths([&d1]).unwrap();
        let p2 = std::env::join_paths([&d2]).unwrap();
        let libs = vec![NativeLibSpec {
            kind: NativeLibKind::Static,
            name: "foo".into(),
            verbatim: false,
            no_bundle: false,
        }];
        let dirs = vec![nat.clone()];

        let ctx1 = LinkInputContext {
            cwd: &dir,
            target_triple: "aarch64-apple-darwin",
            object_format: ObjectFormat::MachO,
            is_linked: true,
            bundles_native_static: false,
            explicit_linker: Some("my-ld"),
            linker_flavor: None,
            link_args: &[],
            native_search_dirs: &dirs,
            native_libs: &libs,
            path_env: Some(p1.as_os_str()),
            fast_linker: false,
            digest_cache: &cache,
        };
        let id1 = compute_linker_id(&ctx1).unwrap();

        let ctx2 = LinkInputContext {
            path_env: Some(p2.as_os_str()),
            ..ctx1
        };
        let id2 = compute_linker_id(&ctx2).unwrap();
        assert_ne!(id1, id2, "PATH linker switch must change linker_id");

        std::thread::sleep(std::time::Duration::from_millis(25));
        fs::write(&l1, b"linker-v1-modified").unwrap();
        let id1_mod = compute_linker_id(&ctx1).unwrap();
        assert_ne!(
            id1, id1_mod,
            "in-place linker replacement must change linker_id"
        );

        let bundle_ctx = LinkInputContext {
            is_linked: false,
            bundles_native_static: true,
            explicit_linker: None,
            ..ctx1
        };
        let b1 = compute_linker_id(&bundle_ctx).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(25));
        fs::write(&archive, b"archive-v2").unwrap();
        let b2 = compute_linker_id(&bundle_ctx).unwrap();
        assert_ne!(
            b1, b2,
            "mutated native static archive must change linker_id"
        );

        let unresolved_ctx = LinkInputContext {
            explicit_linker: Some("nonexistent-linker-xyz"),
            ..ctx1
        };
        assert_eq!(compute_linker_id(&unresolved_ctx), Err("unresolved-linker"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn emit_class_and_debug_sharing_classify_conservatively() {
        let dir = std::env::temp_dir().join(format!("hstn-plan-emit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cache = DigestCache::open(&dir.join("store"));
        let bundle = Digest::hash_bytes(b"bundle");

        let check_args: Vec<String> = [
            "hstn-rustc",
            "--crate-name",
            "demo",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata",
            "src/lib.rs",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        match classify(&check_args, bundle, &dir, &cache) {
            CompilePlan::Shareable(job) => {
                assert_eq!(job.emit_class, EmitClass::CheckMetadata);
                assert_eq!(job.debug_sharing, DebugSharing::NotLinkedDebug);
            }
            other => panic!("expected shareable check metadata job, got {other:?}"),
        }

        let link_args: Vec<String> = [
            "hstn-rustc",
            "--crate-name",
            "demo",
            "--crate-type",
            "bin",
            "--emit=dep-info,link",
            "-C",
            "debuginfo=2",
            "src/main.rs",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        if let CompilePlan::Shareable(job) = classify(&link_args, bundle, &dir, &cache) {
            assert_eq!(job.emit_class, EmitClass::General);
            if host_profile().object_format == ObjectFormat::Elf {
                assert_eq!(job.debug_sharing, DebugSharing::RemappedElf);
                let prepared = prepare_compile_args(&link_args, &job, "/hstn-root-ws", 1);
                assert!(
                    prepared
                        .iter()
                        .any(|a| a == "--remap-path-scope=debuginfo,object")
                );
            } else {
                assert_eq!(job.debug_sharing, DebugSharing::PinTarget);
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }
}

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use hstn_core::{
    ArgToken, CrateType, Digest, ExternMap, InterfaceId, ProbeId, ProbeSpec, RPath, Root,
    TargetKind, UnitId, UnitSpec,
};
use hstn_runtime::{RootBindings, hash_file_streaming};
use hstn_sys::{ObjectFormat, host_profile, path_to_os_bytes};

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
    "--env-set",
    "--color",
    "--explain",
    "--crate-name",
    "--crate-type",
    "--out-dir",
    "--emit",
    "--extern",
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
    pub has_debuginfo: bool,
    pub is_linked: bool,
    pub is_build_script: bool,
    pub is_proc_macro: bool,
}

#[derive(Clone, Debug)]
pub enum CompilePlan {
    Probe,
    Private {
        crate_name: String,
        reason: String,
    },
    Shareable(Box<ParsedJob>),
}

pub fn flag_value<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Option<&'a str> {
    let a = &args[*i];
    if a == flag {
        *i += 1;
        return args.get(*i).map(String::as_str);
    }
    a.strip_prefix(flag)
        .and_then(|rest| {
            rest.strip_prefix('=').or(if flag.len() == 2 && flag.starts_with('-') {
                Some(rest)
            } else {
                None
            })
        })
        .filter(|v| !v.is_empty())
}

pub fn classify(args: &[String], bundle: Digest, sysroot: &Path) -> CompilePlan {
    let compiler_args = if args.is_empty() { &[][..] } else { &args[1..] };

    let mut crate_name = String::new();
    let mut crate_types: Vec<String> = Vec::new();
    let mut features: BTreeSet<String> = BTreeSet::new();
    let mut extra_filename = String::new();
    let mut out_dir: Option<PathBuf> = None;
    let mut explicit_output: Option<PathBuf> = None;
    let mut incremental_dir: Option<PathBuf> = None;
    let mut target_triple = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
    let mut profile_tag = "dev".to_string();
    let mut is_test = false;
    let mut response_file = false;
    let mut stdin_input = false;
    let mut has_debuginfo = false;
    let mut extern_pairs: Vec<(String, PathBuf)> = Vec::new();
    let mut inputs = 0usize;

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
        if let Some(v) = flag_value(compiler_args, &mut i, "--crate-name") {
            crate_name = v.to_string();
        } else if let Some(v) = flag_value(compiler_args, &mut i, "--crate-type") {
            crate_types.extend(v.split(',').map(String::from));
        } else if let Some(v) = flag_value(compiler_args, &mut i, "--out-dir") {
            out_dir = Some(PathBuf::from(v));
        } else if let Some(v) = flag_value(compiler_args, &mut i, "-o") {
            explicit_output = Some(PathBuf::from(v));
        } else if let Some(v) = flag_value(compiler_args, &mut i, "--target") {
            target_triple = v.to_string();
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
        } else if let Some(v) = flag_value(compiler_args, &mut i, "-C") {
            let (k, val) = v.split_once('=').unwrap_or((v, ""));
            match k {
                "extra-filename" => extra_filename = val.to_string(),
                "incremental" if !val.is_empty() => incremental_dir = Some(PathBuf::from(val)),
                "opt-level" => {
                    if !matches!(val, "" | "0") {
                        profile_tag = format!("opt-{val}");
                    }
                }
                "debuginfo" => {
                    has_debuginfo = !matches!(val, "" | "0" | "none" | "false" | "n" | "no" | "off");
                }
                _ => {}
            }
        } else if VALUE_FLAGS.contains(&a) {
            i += 1;
        } else if !a.starts_with('-') {
            inputs += 1;
        }
        i += 1;
    }

    if crate_name.is_empty() && inputs == 0 && !stdin_input {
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
    if inputs != 1 {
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

    let target_root = find_target_root(&resolved_out_dir).unwrap_or_else(|| resolved_out_dir.clone());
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

    let mut demanded: BTreeSet<CrateType> = BTreeSet::new();
    for ct in &crate_types {
        if let Some(mapped) = map_crate_type(ct) {
            demanded.insert(mapped);
        }
    }
    if demanded.is_empty() {
        demanded.insert(CrateType::Bin);
    }
    let is_linked = demanded.iter().any(|ct| {
        matches!(
            ct,
            CrateType::Bin | CrateType::Dylib | CrateType::Cdylib | CrateType::ProcMacro
        )
    });

    let mut extern_map = ExternMap::default();
    if is_linked {
        for (idx, (name, path)) in extern_pairs.iter().enumerate() {
            let abs = absolutize(&cwd, path);
            let Ok(digest) = hash_file_streaming(&abs) else {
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
            let Ok(digest) = hash_file_streaming(preferred) else {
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
        target_kind == TargetKind::BuildScript && demanded.contains(&CrateType::Bin);
    let is_proc_macro = demanded.contains(&CrateType::ProcMacro);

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
    if has_debuginfo
        && is_linked
        && let Some(target_digest) = bindings.root_value_digest(Root::Target)
    {
        norm_args.push(ArgToken::literal(&format!(
            "hstn-linked-debug-target={}",
            target_digest.to_hex()
        )));
    }
    let profile = host_profile();
    let linker_id = Digest::hash_bytes(format!("{:?}", profile.linker).as_bytes());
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
        has_debuginfo,
        is_linked,
        is_build_script,
        is_proc_macro,
    }))
}

pub fn path_to_rpath(abs: &Path, bindings: &RootBindings) -> Option<RPath> {
    let mut candidates: Vec<(usize, Root, &Path)> = [
        Root::Target,
        Root::Ws,
        Root::CargoHome,
        Root::Sysroot,
        Root::Sdk,
        Root::Tmp,
    ]
    .into_iter()
    .filter_map(|r| bindings.get(r).map(|p| (p.as_os_str().len(), r, p)))
    .collect();
    candidates.sort_by_key(|c| std::cmp::Reverse(c.0));

    let norm = clean_lexically(abs);
    let canon = fs::canonicalize(abs).ok();
    for (_, root, base) in candidates {
        let base_clean = clean_lexically(base);
        if let Ok(rel) = norm.strip_prefix(&base_clean)
            && let Ok(rp) = RPath::new(root, path_to_os_bytes(rel))
        {
            return Some(rp);
        }
        if let (Some(c_abs), Ok(c_base)) = (&canon, fs::canonicalize(base))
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

fn root_string_variants(path: &Path) -> Vec<String> {
    let mut base = Vec::new();
    if let Some(s) = path.to_str().map(|s| s.trim_end_matches(['/', '\\']))
        && s.len() > 1
    {
        base.push(s.to_string());
        if let Some(stripped) = strip_verbatim(s) {
            base.push(stripped);
        }
    }
    if let Ok(canon) = fs::canonicalize(path)
        && let Some(cs) = canon.to_str().map(|s| s.trim_end_matches(['/', '\\']))
        && cs.len() > 1
    {
        base.push(cs.to_string());
        if let Some(stripped) = strip_verbatim(cs) {
            base.push(stripped);
        }
    }
    let mut out = Vec::new();
    for v in base {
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
    for (r, tok) in [
        (Root::Target, "$HSTN_ROOT_TARGET"),
        (Root::Ws, "$HSTN_ROOT_WS"),
        (Root::CargoHome, "$HSTN_ROOT_CARGO"),
        (Root::Sysroot, "$HSTN_ROOT_SYSROOT"),
    ] {
        if let Some(p) = bindings.get(r) {
            for v in root_string_variants(p) {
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

pub fn restore_root_tokens(
    text: &str,
    bindings: &RootBindings,
    extra_filename: &str,
) -> String {
    let mut out = text.to_string();
    for (r, tok) in [
        (Root::Target, "$HSTN_ROOT_TARGET"),
        (Root::Ws, "$HSTN_ROOT_WS"),
        (Root::CargoHome, "$HSTN_ROOT_CARGO"),
        (Root::Sysroot, "$HSTN_ROOT_SYSROOT"),
    ] {
        if let Some(s) = bindings.get(r).and_then(|p| p.to_str()) {
            out = out.replace(tok, s.trim_end_matches(['/', '\\']));
        }
    }
    out.replace("$HSTN_EXTRA", extra_filename)
}

pub fn prepare_compile_args(
    args: &[String],
    crate_name: &str,
    unit_id: UnitId,
    incremental_dir: Option<&Path>,
    is_proc_macro: bool,
    ws_virt: &str,
    bindings: &RootBindings,
) -> Vec<String> {
    let unit_meta = &unit_id.0.to_hex()[..16];
    let mut out = Vec::with_capacity(args.len() + 8);
    let mut replaced_meta = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if incremental_dir.is_some() {
            if a == "-C"
                && args
                    .get(i + 1)
                    .is_some_and(|v| v.starts_with("metadata="))
            {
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
    if incremental_dir.is_some() && !replaced_meta {
        out.push("-C".to_string());
        out.push(format!("metadata={unit_meta}"));
    }
    out.push("-Z".to_string());
    out.push(format!("remap-cwd-prefix={ws_virt}"));
    if is_proc_macro && host_profile().object_format == ObjectFormat::MachO {
        out.push("-C".to_string());
        out.push(format!("link-arg=-Wl,-install_name,@rpath/lib{crate_name}.dylib"));
    }
    if incremental_dir.is_none() {
        if let Some(target) = bindings.get(Root::Target).and_then(|p| p.to_str()) {
            out.push(format!("--remap-path-prefix={target}=/hstn-root-target"));
        }
        if let Some(ch) = bindings.get(Root::CargoHome).and_then(|p| p.to_str()) {
            out.push(format!("--remap-path-prefix={ch}=/hstn-root-cargo"));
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
    for r in [Root::Ws, Root::Target] {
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
    fn windows_root_tokens_and_byte_variants_handle_backslashes_verbatim_and_mixed_slashes() {
        let bindings = RootBindings::new()
            .with_root(Root::Ws, Path::new(r"\\?\D:\work\WS~1\"))
            .with_root(Root::Target, Path::new(r"D:\work\WS~1\target-a\"));

        let text = r"D:\work\WS~1\target-a\debug\demo.d: D:/work/WS~1/src/lib.rs D:\work\WS~1\src\a.rs";
        let norm = replace_roots_with_tokens(text, &bindings, "-abc");
        assert_eq!(
            norm,
            r"$HSTN_ROOT_TARGET\debug\demo.d: $HSTN_ROOT_WS/src/lib.rs $HSTN_ROOT_WS\src\a.rs"
        );

        let restored = restore_root_tokens(&norm, &bindings, "-abc");
        assert!(restored.starts_with(r"D:\work\WS~1\target-a\debug\demo.d:"));
        assert!(restored.contains(r"\\?\D:\work\WS~1/src/lib.rs"));

        let variants = collect_root_byte_variants(&bindings);
        let has = |root: Root, needle: &[u8]| {
            variants
                .iter()
                .any(|(r, b)| *r == root && b.as_slice() == needle)
        };
        assert!(has(Root::Ws, br"D:\work\WS~1"));
        assert!(has(Root::Ws, br"D:\\work\\WS~1"));
        assert!(has(Root::Ws, br"D:/work/WS~1"));
        assert!(has(Root::Target, br"D:\work\WS~1\target-a"));
        assert!(has(Root::Target, br"D:\\work\\WS~1\\target-a"));
        assert!(has(Root::Target, br"D:/work/WS~1/target-a"));
    }
}

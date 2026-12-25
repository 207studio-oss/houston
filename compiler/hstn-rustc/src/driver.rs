use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use hstn_core::Digest;
use hstn_runtime::hash_file_streaming;
use rustc_attr_parsing::eval_config_entry;
use rustc_driver::{Callbacks, Compilation};
use rustc_interface::interface::{Compiler, Config};
use rustc_middle::ty::TyCtxt;
use rustc_session::Session;
use rustc_session::config::OutFileName;
use rustc_session::output::{OutputType, out_filename};
use rustc_span::def_id::{CrateNum, LOCAL_CRATE};
use rustc_span::source_map::{FileLoader, RealFileLoader};
use rustc_structures::{CrateType, NativeLibKind as RustcNativeLibKind};

use crate::trace::{CompileTrace, NativeLibKind, NativeLibSpec, TracedOutput, encode_trace};

#[derive(Default)]
struct TraceState {
    files: BTreeMap<PathBuf, Digest>,
    absents: BTreeSet<PathBuf>,
    analysis: CompileTrace,
}

struct TracingLoader {
    inner: RealFileLoader,
    cwd: PathBuf,
    state: Arc<Mutex<TraceState>>,
}

impl TracingLoader {
    fn resolve(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.cwd.join(path)
        }
    }
}

impl FileLoader for TracingLoader {
    fn file_exists(&self, path: &Path) -> bool {
        let exists = self.inner.file_exists(path);
        if !exists {
            let abs = self.resolve(path);
            if let Ok(mut guard) = self.state.lock() {
                guard.absents.insert(abs);
            }
        }
        exists
    }

    fn read_file(&self, path: &Path) -> io::Result<String> {
        let content = self.inner.read_file(path)?;
        let abs = self.resolve(path);
        let digest = Digest::hash_bytes(content.as_bytes());
        if let Ok(mut guard) = self.state.lock() {
            guard.files.insert(abs, digest);
        }
        Ok(content)
    }

    fn read_binary_file(&self, path: &Path) -> io::Result<Arc<[u8]>> {
        let bytes = self.inner.read_binary_file(path)?;
        let abs = self.resolve(path);
        let digest = Digest::hash_bytes(&bytes);
        if let Ok(mut guard) = self.state.lock() {
            guard.files.insert(abs, digest);
        }
        Ok(bytes)
    }

    fn current_directory(&self) -> io::Result<PathBuf> {
        self.inner.current_directory()
    }
}

struct PlainCallbacks;
impl Callbacks for PlainCallbacks {}

struct TracingCallbacks {
    cwd: PathBuf,
    state: Arc<Mutex<TraceState>>,
}

impl Callbacks for TracingCallbacks {
    fn config(&mut self, config: &mut Config) {
        config.file_loader = Some(Box::new(TracingLoader {
            inner: RealFileLoader,
            cwd: self.cwd.clone(),
            state: Arc::clone(&self.state),
        }));
    }

    fn after_analysis(&mut self, compiler: &Compiler, tcx: TyCtxt<'_>) -> Compilation {
        if let Ok(mut guard) = self.state.lock() {
            guard.analysis = trace_analysis(&compiler.sess, tcx, &self.cwd);
        }
        Compilation::Continue
    }
}

fn trace_analysis(sess: &Session, tcx: TyCtxt<'_>, cwd: &Path) -> CompileTrace {
    let envs = sess
        .env_depinfo
        .borrow()
        .iter()
        .map(|(name, val)| {
            (
                name.as_str().to_string(),
                val.map(|s| Digest::hash_bytes(s.as_str().as_bytes())),
            )
        })
        .collect();

    let mut inputs: BTreeSet<PathBuf> = sess
        .file_depinfo
        .borrow()
        .iter()
        .map(|path| PathBuf::from(path.as_str()))
        .collect();
    inputs.extend(sess.opts.cg.profile_use.clone());
    inputs.extend(sess.opts.cg.profile_sample_use.clone());
    inputs.extend(
        tcx.debugger_visualizers(LOCAL_CRATE)
            .iter()
            .filter_map(|visualizer| visualizer.path.clone()),
    );

    let crate_types = tcx.crate_types();
    let should_link = sess.opts.output_types.should_link();
    let linking = should_link
        && crate_types
            .iter()
            .any(|ct| !matches!(ct, CrateType::Rlib | CrateType::StaticLib));
    let bundles_upstream = linking || (should_link && crate_types.contains(&CrateType::StaticLib));

    let mut native_libs = Vec::new();
    if should_link {
        collect_native_libs(sess, tcx, LOCAL_CRATE, &mut native_libs, |_| true);
    }
    if bundles_upstream {
        let sysroots: Vec<PathBuf> = sess
            .opts
            .sysroot
            .all_paths()
            .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
            .collect();
        let in_sysroot = |path: &PathBuf| {
            let canon = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            sysroots.iter().any(|root| canon.starts_with(root))
        };
        for &cnum in tcx.crates(()) {
            let source = tcx.used_crate_source(cnum);
            let files: Vec<&PathBuf> = source.rlib.iter().chain(source.dylib.iter()).collect();
            if files.iter().any(|path| in_sysroot(path)) {
                continue;
            }
            inputs.extend(files.into_iter().cloned());
            if linking {
                collect_native_libs(sess, tcx, cnum, &mut native_libs, |lib| {
                    matches!(lib.kind, NativeLibKind::Default)
                        || (lib.kind == NativeLibKind::Static && !lib.bundle)
                });
            }
        }
    }

    CompileTrace {
        envs,
        inputs: inputs
            .into_iter()
            .map(|path| {
                let abs = cwd.join(path);
                let digest = abs
                    .is_file()
                    .then(|| hash_file_streaming(&abs).ok())
                    .flatten();
                (abs, digest)
            })
            .collect(),
        native_libs,
        outputs: requested_outputs(sess, tcx, cwd),
        ..CompileTrace::default()
    }
}

fn collect_native_libs(
    sess: &Session,
    tcx: TyCtxt<'_>,
    cnum: CrateNum,
    out: &mut Vec<NativeLibSpec>,
    wanted: impl Fn(&NativeLibSpec) -> bool,
) {
    for lib in tcx.native_libraries(cnum) {
        if !lib
            .cfg
            .as_ref()
            .is_none_or(|cfg| eval_config_entry(sess, cfg).as_bool())
        {
            continue;
        }
        let (kind, bundle) = match lib.kind {
            RustcNativeLibKind::Static { bundle, .. } => {
                (NativeLibKind::Static, bundle.unwrap_or(true))
            }
            RustcNativeLibKind::Dylib { .. } => (NativeLibKind::Dylib, false),
            RustcNativeLibKind::Framework { .. } => (NativeLibKind::Framework, false),
            RustcNativeLibKind::Unspecified => (NativeLibKind::Default, false),
            RustcNativeLibKind::RawDylib { .. }
            | RustcNativeLibKind::LinkArg
            | RustcNativeLibKind::WasmImportModule => continue,
        };
        let spec = NativeLibSpec {
            name: lib.name.as_str().to_string(),
            kind,
            verbatim: lib.verbatim.unwrap_or(false),
            bundle,
        };
        if wanted(&spec) && !out.contains(&spec) {
            out.push(spec);
        }
    }
}

fn requested_outputs(sess: &Session, tcx: TyCtxt<'_>, cwd: &Path) -> Vec<TracedOutput> {
    let outputs = tcx.output_filenames(());
    let crate_name = tcx.crate_name(LOCAL_CRATE);
    let mut traced = Vec::new();
    for &kind in sess.opts.output_types.keys() {
        let names = match kind {
            OutputType::Exe => tcx
                .crate_types()
                .iter()
                .map(|&ct| out_filename(sess, ct, outputs, crate_name))
                .collect(),
            _ => vec![outputs.path(kind)],
        };
        for name in names {
            traced.push(match name {
                OutFileName::Real(path) if kind == OutputType::DepInfo => {
                    TracedOutput::DepInfo(cwd.join(path))
                }
                OutFileName::Real(path) => TracedOutput::Binary(cwd.join(path)),
                OutFileName::Stdout => TracedOutput::Stdout,
            });
        }
    }
    traced
}

pub fn run_plain_in_process(args: &[String]) -> ExitCode {
    let mut cb = PlainCallbacks;
    match rustc_driver::catch_fatal_errors(|| rustc_driver::compiler_entrypoint(args, &mut cb)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

pub fn run_traced_in_process(args: &[String], trace_file: &Path) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let state = Arc::new(Mutex::new(TraceState::default()));
    let mut cb = TracingCallbacks {
        cwd,
        state: Arc::clone(&state),
    };
    let ok = rustc_driver::catch_fatal_errors(|| rustc_driver::compiler_entrypoint(args, &mut cb))
        .is_ok();
    if ok && let Ok(guard) = state.lock() {
        let trace = CompileTrace {
            files: guard.files.iter().map(|(p, d)| (p.clone(), *d)).collect(),
            absents: guard.absents.iter().cloned().collect(),
            ..guard.analysis.clone()
        };
        if let Ok(encoded) = encode_trace(&trace) {
            let _ = fs::write(trace_file, encoded);
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use hstn_core::Digest;
use rustc_driver::{Callbacks, Compilation};
use rustc_interface::interface::{Compiler, Config};
use rustc_middle::ty::TyCtxt;
use rustc_span::source_map::{FileLoader, RealFileLoader};
use serde_json::{Value, json};

#[derive(Default)]
struct TraceState {
    files: BTreeMap<PathBuf, Digest>,
    absents: Vec<PathBuf>,
    envs: BTreeMap<String, Option<Digest>>,
    outputs: Vec<PathBuf>,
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
        if !exists && let Ok(mut guard) = self.state.lock() {
            let abs = self.resolve(path);
            if !guard.absents.contains(&abs) {
                guard.absents.push(abs);
            }
        }
        exists
    }

    fn read_file(&self, path: &Path) -> io::Result<String> {
        let content = self.inner.read_file(path)?;
        if let Ok(mut guard) = self.state.lock() {
            guard
                .files
                .insert(self.resolve(path), Digest::hash_bytes(content.as_bytes()));
        }
        Ok(content)
    }

    fn read_binary_file(&self, path: &Path) -> io::Result<Arc<[u8]>> {
        let bytes = self.inner.read_binary_file(path)?;
        if let Ok(mut guard) = self.state.lock() {
            guard
                .files
                .insert(self.resolve(path), Digest::hash_bytes(&bytes));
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
            for (name, val) in compiler.sess.env_depinfo.borrow().iter() {
                let value_digest = val.map(|s| Digest::hash_bytes(s.as_str().as_bytes()));
                guard.envs.insert(name.as_str().to_string(), value_digest);
            }
            let outputs = tcx.output_filenames(());
            for key in outputs.outputs.keys() {
                let p = outputs.path(*key).as_path().to_path_buf();
                let abs = if p.is_absolute() {
                    p
                } else {
                    self.cwd.join(p)
                };
                if !guard.outputs.contains(&abs) {
                    guard.outputs.push(abs);
                }
            }
        }
        Compilation::Continue
    }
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
        let files: Vec<Value> = guard
            .files
            .iter()
            .filter_map(|(p, d)| Some(json!([p.to_str()?, d.to_hex()])))
            .collect();
        let absents: Vec<Value> = guard
            .absents
            .iter()
            .filter_map(|p| Some(json!(p.to_str()?)))
            .collect();
        let envs: Vec<Value> = guard
            .envs
            .iter()
            .map(|(k, v)| json!([k, v.map(|d| d.to_hex())]))
            .collect();
        let outputs: Vec<Value> = guard
            .outputs
            .iter()
            .filter_map(|p| Some(json!(p.to_str()?)))
            .collect();
        let doc = json!({
            "files": files,
            "absents": absents,
            "envs": envs,
            "outputs": outputs,
        });
        if let Ok(bytes) = serde_json::to_vec(&doc) {
            let _ = fs::write(trace_file, bytes);
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

use std::env::consts::EXE_SUFFIX;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunEvent {
    Probe,
    Hit(String),
    Miss(String),
    ForkHit(String),
    ScriptHit(String),
    ScriptMiss(String),
    Private { crate_name: String, reason: String },
}

#[derive(Clone, Debug)]
pub struct OracleBinaries {
    pub hstn: PathBuf,
    pub hstn_rustc: PathBuf,
    pub stock_rustc: PathBuf,
    pub cargo: PathBuf,
}

impl OracleBinaries {
    pub fn from_env() -> Result<Self, String> {
        let hstn = require_env_bin("HSTN_BIN")?;
        let hstn_rustc = require_env_bin("HSTN_RUSTC_BIN")?;
        let stock_rustc = require_env_bin("STOCK_RUSTC_BIN")?;
        let cargo = std::env::var_os("CARGO_BIN")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                stock_rustc
                    .parent()
                    .map(|p| p.join(format!("cargo{EXE_SUFFIX}")))
                    .filter(|p| p.is_file())
            })
            .or_else(|| {
                std::env::var_os("CARGO")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| find_on_path(&std::env::var_os("PATH").unwrap_or_default(), "cargo"))
            .ok_or_else(|| "could not locate cargo binary".to_string())?;
        Ok(Self {
            hstn,
            hstn_rustc,
            stock_rustc,
            cargo,
        })
    }
}

fn require_env_bin(var: &str) -> Result<PathBuf, String> {
    let val = std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            format!("{var} must be set to an installed binary path to run live compat tests")
        })?;
    let path = PathBuf::from(val);
    if !path.is_file() {
        return Err(format!(
            "{var} does not point to a file: {}",
            path.display()
        ));
    }
    Ok(path)
}

pub fn find_on_path(path_env: &OsStr, tool: &str) -> Option<PathBuf> {
    let file_name = format!("{tool}{EXE_SUFFIX}");
    std::env::split_paths(path_env)
        .map(|dir| dir.join(&file_name))
        .find(|p| p.is_file())
}

pub fn strip_rustc_from_path(path_env: &OsStr) -> OsString {
    let rustc_name = format!("rustc{EXE_SUFFIX}");
    let kept: Vec<PathBuf> = std::env::split_paths(path_env)
        .filter(|dir| !dir.join(&rustc_name).is_file())
        .collect();
    std::env::join_paths(kept).unwrap_or_default()
}

pub fn parse_run_log(text: &str) -> Vec<RunEvent> {
    let mut events = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        match parts.next() {
            Some("probe") => events.push(RunEvent::Probe),
            Some("hit") => {
                if let Some(krate) = parts.next() {
                    events.push(RunEvent::Hit(krate.to_string()));
                }
            }
            Some("miss") => {
                if let Some(krate) = parts.next() {
                    events.push(RunEvent::Miss(krate.to_string()));
                }
            }
            Some("fork-hit") => {
                if let Some(krate) = parts.next() {
                    events.push(RunEvent::ForkHit(krate.to_string()));
                }
            }
            Some("script-hit") => {
                if let Some(pkg) = parts.next() {
                    events.push(RunEvent::ScriptHit(pkg.to_string()));
                }
            }
            Some("script-miss") => {
                if let Some(pkg) = parts.next() {
                    events.push(RunEvent::ScriptMiss(pkg.to_string()));
                }
            }
            Some("private") => {
                if let Some(krate) = parts.next() {
                    let reason = parts.collect::<Vec<_>>().join(" ");
                    events.push(RunEvent::Private {
                        crate_name: krate.to_string(),
                        reason,
                    });
                }
            }
            _ => {}
        }
    }
    events
}

pub fn count_events(events: &[RunEvent], krate: &str) -> (usize, usize, usize) {
    let mut hits = 0usize;
    let mut misses = 0usize;
    let mut privates = 0usize;
    for e in events {
        match e {
            RunEvent::Hit(c) if c == krate => hits += 1,
            RunEvent::Miss(c) if c == krate => misses += 1,
            RunEvent::Private { crate_name, .. } if crate_name == krate => privates += 1,
            _ => {}
        }
    }
    (hits, misses, privates)
}

#[derive(Clone, Debug)]
pub struct RunResult {
    pub status_code: Option<i32>,
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

impl RunResult {
    pub fn from_output(out: Output) -> Self {
        Self {
            status_code: out.status.code(),
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }
}

pub fn normalize_text(text: &str, replacements: &[(&Path, &str)]) -> String {
    let mut out = text.replace("\r\n", "\n");
    for (path, token) in replacements {
        let s = path.display().to_string();
        if !s.is_empty() {
            out = out.replace(&s, token);
        }
        if let Ok(canon) = path.canonicalize() {
            let cs = canon.display().to_string();
            if !cs.is_empty() {
                out = out.replace(&cs, token);
            }
        }
    }
    out
}

pub fn extract_error_codes(stderr: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = stderr.as_bytes();
    let mut i = 0;
    while i + 12 <= bytes.len() {
        if &bytes[i..i + 7] == b"error[E"
            && let Some(end) = stderr[i + 6..].find(']')
        {
            let code = &stderr[i + 6..i + 6 + end];
            out.push(code.to_string());
            i += 7 + end;
            continue;
        }
        i += 1;
    }
    out
}

pub fn assert_observational_equivalence(
    stock: &RunResult,
    hstn: &RunResult,
    replacements: &[(&Path, &str)],
) {
    assert_eq!(
        stock.status_code, hstn.status_code,
        "exit status diverged\nstock stderr:\n{}\nhstn stderr:\n{}",
        stock.stderr, hstn.stderr
    );
    assert_eq!(
        extract_error_codes(&stock.stderr),
        extract_error_codes(&hstn.stderr),
        "diagnostic error codes diverged\nstock stderr:\n{}\nhstn stderr:\n{}",
        stock.stderr,
        hstn.stderr
    );
    let norm_stock_out = normalize_text(&stock.stdout, replacements);
    let norm_hstn_out = normalize_text(&hstn.stdout, replacements);
    assert_eq!(
        norm_stock_out, norm_hstn_out,
        "stdout diverged\nstock:\n{norm_stock_out}\nhstn:\n{norm_hstn_out}"
    );
}

pub struct CompatHarness {
    pub root: PathBuf,
    pub hstn_home: PathBuf,
    pub cargo_home: PathBuf,
    pub run_log: PathBuf,
    pub stripped_path: OsString,
    pub bins: OracleBinaries,
}

impl CompatHarness {
    pub fn new(name: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let bins = OracleBinaries::from_env().expect("live compat binaries required");
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("hstn-compat-{}-{n}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let hstn_home = root.join("hstn-home");
        let cargo_home = root.join("cargo-home");
        let run_log = root.join("run.log");
        fs::create_dir_all(&hstn_home).unwrap();
        fs::create_dir_all(&cargo_home).unwrap();
        fs::write(cargo_home.join("config.toml"), "").unwrap();

        let host_path = std::env::var_os("PATH").unwrap_or_default();
        let stripped_path = strip_rustc_from_path(&host_path);
        assert!(
            find_on_path(&stripped_path, "rustc").is_none(),
            "stock rustc must not exist on stripped PATH"
        );

        Self {
            root,
            hstn_home,
            cargo_home,
            run_log,
            stripped_path,
            bins,
        }
    }

    pub fn write_project(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        for (rel, content) in files {
            let full = dir.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, content).unwrap();
        }
        dir
    }

    pub fn write_owned(&self, name: &str, files: &[(&str, String)]) -> PathBuf {
        let refs: Vec<(&str, &str)> = files.iter().map(|(k, v)| (*k, v.as_str())).collect();
        self.write_project(name, &refs)
    }

    pub fn build_native_archive(&self, dir: &Path, val: i32) {
        fs::create_dir_all(dir).unwrap();
        let source = self.root.join("native_fixture.rs");
        fs::write(
            &source,
            format!(
                "#[unsafe(no_mangle)] pub extern \"C\" fn hstn_native_val() -> i32 {{ {val} }}\n"
            ),
        )
        .unwrap();
        let out_name = if cfg!(windows) {
            "mybuf.lib"
        } else {
            "libmybuf.a"
        };
        let status = Command::new(&self.bins.stock_rustc)
            .args(["--edition=2024", "--crate-type=staticlib", "-o"])
            .arg(dir.join(out_name))
            .arg(&source)
            .status()
            .unwrap();
        assert!(status.success(), "failed to build native staticlib fixture");
    }

    pub fn clear_run_log(&self) {
        let _ = fs::remove_file(&self.run_log);
    }

    pub fn read_run_log(&self) -> Vec<RunEvent> {
        let text = fs::read_to_string(&self.run_log).unwrap_or_default();
        parse_run_log(&text)
    }

    pub fn run_rustc_stock(
        &self,
        cwd: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
        stdin_bytes: Option<&[u8]>,
    ) -> RunResult {
        self.exec_bin(&self.bins.stock_rustc, cwd, args, envs, false, stdin_bytes)
    }

    pub fn run_rustc_hstn(
        &self,
        cwd: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
        stdin_bytes: Option<&[u8]>,
    ) -> RunResult {
        self.exec_bin(&self.bins.hstn_rustc, cwd, args, envs, true, stdin_bytes)
    }

    pub fn run_cargo_stock(
        &self,
        project: &Path,
        target_dir: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> RunResult {
        let mut cmd = Command::new(&self.bins.cargo);
        self.apply_base_env(&mut cmd, false);
        cmd.current_dir(project)
            .args(args)
            .env("CARGO_HOME", &self.cargo_home)
            .env("CARGO_TARGET_DIR", target_dir)
            .env("RUSTC", &self.bins.stock_rustc);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        RunResult::from_output(cmd.output().unwrap())
    }

    pub fn run_cargo_hstn(
        &self,
        project: &Path,
        target_dir: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> RunResult {
        let mut cmd = Command::new(&self.bins.cargo);
        self.apply_base_env(&mut cmd, true);
        cmd.current_dir(project)
            .args(args)
            .env("CARGO_HOME", &self.cargo_home)
            .env("CARGO_TARGET_DIR", target_dir)
            .env("RUSTC", &self.bins.hstn_rustc);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        RunResult::from_output(cmd.output().unwrap())
    }

    pub fn run_hstn_cli(&self, cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> RunResult {
        let mut cmd = Command::new(&self.bins.hstn);
        self.apply_base_env(&mut cmd, true);
        cmd.current_dir(cwd)
            .args(args)
            .env("CARGO_HOME", &self.cargo_home)
            .env("HSTN_CARGO", &self.bins.cargo)
            .env("HSTN_RUSTC", &self.bins.hstn_rustc);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        RunResult::from_output(cmd.output().unwrap())
    }

    pub fn run_exe(&self, exe: &Path, args: &[&str]) -> RunResult {
        let out = Command::new(exe).args(args).output().unwrap();
        RunResult::from_output(out)
    }

    fn exec_bin(
        &self,
        bin: &Path,
        cwd: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
        strip_rustc: bool,
        stdin_bytes: Option<&[u8]>,
    ) -> RunResult {
        let mut cmd = Command::new(bin);
        self.apply_base_env(&mut cmd, strip_rustc);
        cmd.current_dir(cwd).args(args);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        if let Some(input) = stdin_bytes {
            use std::io::Write;
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = cmd.spawn().unwrap();
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(input).unwrap();
            }
            RunResult::from_output(child.wait_with_output().unwrap())
        } else {
            RunResult::from_output(cmd.output().unwrap())
        }
    }

    fn apply_base_env(&self, cmd: &mut Command, strip_rustc: bool) {
        if strip_rustc {
            cmd.env("PATH", &self.stripped_path);
        }
        cmd.env("HSTN_HOME", &self.hstn_home)
            .env("HSTN_RUN_LOG", &self.run_log)
            .env_remove("RUSTC_WRAPPER")
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_PROFILE_DEV_DEBUG")
            .env_remove("HSTN_NO_REUSE")
            .env_remove("HSTN_VIRTUAL_WS_ROOT")
            .env_remove("CARGO_PKG_NAME")
            .env_remove("CARGO_PKG_VERSION");
    }
}

impl Drop for CompatHarness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub fn count_fork_hits(events: &[RunEvent], krate: &str) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, RunEvent::ForkHit(c) if c == krate))
        .count()
}

pub fn count_script_events(events: &[RunEvent], pkg: &str) -> (usize, usize) {
    let mut hits = 0usize;
    let mut misses = 0usize;
    for e in events {
        match e {
            RunEvent::ScriptHit(p) if p == pkg => hits += 1,
            RunEvent::ScriptMiss(p) if p == pkg => misses += 1,
            _ => {}
        }
    }
    (hits, misses)
}

pub fn touch_mtime_forward(path: &Path, offset_secs: u64) {
    use std::fs::OpenOptions;
    use std::time::{Duration, SystemTime};

    let file = OpenOptions::new().write(true).open(path).unwrap();
    let target = SystemTime::now() + Duration::from_secs(offset_secs);
    file.set_modified(target).unwrap();
}

pub fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() {
            total = total.saturating_add(dir_size_bytes(&p));
        } else if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

pub fn count_committed_incremental_sessions(inc_dir: &Path, crate_name: &str) -> usize {
    let Ok(crates) = fs::read_dir(inc_dir) else {
        return 0;
    };
    let prefix = format!("{crate_name}-");
    let mut sessions = 0usize;
    for crate_entry in crates.flatten() {
        let name = crate_entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(&prefix) || !crate_entry.path().is_dir() {
            continue;
        }
        let Ok(items) = fs::read_dir(crate_entry.path()) else {
            continue;
        };
        for item in items.flatten() {
            let item_name = item.file_name().to_string_lossy().into_owned();
            if item.path().is_dir()
                && item_name.starts_with("s-")
                && !item_name.ends_with("-working")
            {
                sessions += 1;
            }
        }
    }
    sessions
}

pub fn exe_path(target_dir: &Path, profile: &str, name: &str) -> PathBuf {
    target_dir.join(profile).join(format!("{name}{EXE_SUFFIX}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_run_log_extracts_all_event_types() {
        let log = "probe\nmiss demo_lib\nhit demo_lib\nfork-hit demo_lib\nscript-miss demo_pkg\nscript-hit demo_pkg\nprivate demo_bin no-reuse\nprivate bad error\n";
        let events = parse_run_log(log);
        assert_eq!(
            events,
            vec![
                RunEvent::Probe,
                RunEvent::Miss("demo_lib".into()),
                RunEvent::Hit("demo_lib".into()),
                RunEvent::ForkHit("demo_lib".into()),
                RunEvent::ScriptMiss("demo_pkg".into()),
                RunEvent::ScriptHit("demo_pkg".into()),
                RunEvent::Private {
                    crate_name: "demo_bin".into(),
                    reason: "no-reuse".into(),
                },
                RunEvent::Private {
                    crate_name: "bad".into(),
                    reason: "error".into(),
                },
            ]
        );
        assert_eq!(count_events(&events, "demo_lib"), (1, 1, 0));
        assert_eq!(count_fork_hits(&events, "demo_lib"), 1);
        assert_eq!(count_script_events(&events, "demo_pkg"), (1, 1));
        assert_eq!(count_events(&events, "demo_bin"), (0, 0, 1));
    }

    #[test]
    fn strip_rustc_removes_directories_holding_rustc_binary() {
        let dir = std::env::temp_dir().join(format!("hstn-compat-strip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let with_rustc = dir.join("with_rustc");
        let clean = dir.join("clean");
        fs::create_dir_all(&with_rustc).unwrap();
        fs::create_dir_all(&clean).unwrap();
        fs::write(with_rustc.join(format!("rustc{EXE_SUFFIX}")), b"stub").unwrap();

        let joined = std::env::join_paths([&with_rustc, &clean]).unwrap();
        let stripped = strip_rustc_from_path(&joined);
        assert!(find_on_path(&stripped, "rustc").is_none());
        let dirs: Vec<PathBuf> = std::env::split_paths(&stripped).collect();
        assert_eq!(dirs, vec![clean]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_error_codes_parses_rustc_diagnostics() {
        let stderr =
            "error[E0308]: mismatched types\n  --> src/lib.rs:1:1\nerror[E0761]: file for module\n";
        assert_eq!(extract_error_codes(stderr), vec!["E0308", "E0761"]);
    }
}

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use hstn_runtime::CasStore;

const HSTN: &str = env!("CARGO_BIN_EXE_hstn");

fn absent_home(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hstn-cli-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}

fn temp_home(name: &str) -> PathBuf {
    let dir = absent_home(name);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn hstn_bin(bin: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(bin);
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"HSTN_") {
            cmd.env_remove(name);
        }
    }
    cmd.env("HSTN_HOME", home);
    cmd
}

fn hstn(home: &Path) -> Command {
    hstn_bin(Path::new(HSTN), home)
}

fn run_hstn(home: &Path, args: &[&str]) -> Output {
    hstn(home).args(args).output().unwrap()
}

fn toolchain_bin(tool: &str) -> PathBuf {
    let path =
        Path::new(env!("CARGO")).with_file_name(format!("{tool}{}", std::env::consts::EXE_SUFFIX));
    assert!(path.is_file(), "{} is missing", path.display());
    path
}

fn toolchain_sysroot() -> PathBuf {
    Path::new(env!("CARGO"))
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .to_path_buf()
}

fn fake_hstn_rustc(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let shim = dir.join(format!("hstn-rustc{}", std::env::consts::EXE_SUFFIX));
    fs::copy(HSTN, &shim).unwrap();
    fs::write(
        dir.join(format!("hstn-rustc-driver{}", std::env::consts::EXE_SUFFIX)),
        b"driver",
    )
    .unwrap();
    shim
}

#[cfg(unix)]
fn write_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn shim_keys(home: &Path) -> BTreeSet<OsString> {
    let Ok(entries) = fs::read_dir(home.join("shims")) else {
        return BTreeSet::new();
    };
    entries
        .map(|entry| entry.unwrap())
        .inspect(|entry| {
            let shim = entry
                .path()
                .join(format!("rustc{}", std::env::consts::EXE_SUFFIX));
            assert!(shim.is_file(), "{} is missing", shim.display());
        })
        .map(|entry| entry.file_name())
        .collect()
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn status_du_doctor_gc_and_verify_work_end_to_end() {
    let home = temp_home("e2e");

    let status = run_hstn(&home, &["status"]);
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(status_out.contains("houston (hstn)"));
    assert!(status_out.contains("store:"));
    assert!(status_out.contains("disk:"));

    let store = CasStore::open(home.clone()).unwrap();
    let blob = store.put_bytes(&vec![0x42; 4096]).unwrap();

    let du = run_hstn(&home, &["du"]);
    assert!(du.status.success());
    assert!(String::from_utf8_lossy(&du.stdout).contains("1 blobs"));

    let verify_ok = run_hstn(&home, &["verify"]);
    assert!(verify_ok.status.success());
    assert!(String::from_utf8_lossy(&verify_ok.stdout).contains("0 corrupt"));

    let doctor = run_hstn(&home, &["doctor"]);
    assert!(doctor.status.success());
    let doctor_out = String::from_utf8_lossy(&doctor.stdout);
    assert!(doctor_out.contains("hstn doctor"));
    assert!(doctor_out.contains("disk:"));

    let doctor_low_disk = hstn(&home)
        .args(["doctor"])
        .env("HSTN_MIN_FREE_DISK", "1000000G")
        .output()
        .unwrap();
    assert!(doctor_low_disk.status.success());
    assert!(String::from_utf8_lossy(&doctor_low_disk.stdout).contains("below HSTN_MIN_FREE_DISK"));

    let blob_path = store.blob_path(&blob);
    hstn_sys::set_owner_writable(&blob_path).unwrap();
    fs::write(&blob_path, b"corrupted").unwrap();

    let verify_bad = run_hstn(&home, &["verify"]);
    assert!(!verify_bad.status.success());
    assert!(String::from_utf8_lossy(&verify_bad.stderr).contains("corrupt blob"));

    let gc = run_hstn(&home, &["gc", "--cap", "0"]);
    assert!(gc.status.success());
    assert!(String::from_utf8_lossy(&gc.stdout).contains("1 blobs removed"));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn cargo_subcommand_passes_flags_without_fallback() {
    let home = temp_home("cargo");
    let fake_driver = fake_hstn_rustc(&home);
    let out = hstn(&home)
        .args([
            "cargo",
            "--no-reuse",
            "--virtual-ws",
            "--fast-linker",
            "--version",
        ])
        .env("HSTN_CARGO", env!("CARGO"))
        .env("HSTN_RUSTC", &fake_driver)
        .env("HSTN_SYSROOT", toolchain_sysroot())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("cargo "));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("reuse=off"), "{stderr}");
    assert!(stderr.contains("virtual_ws=on"), "{stderr}");
    assert!(stderr.contains("backend=llvm"), "{stderr}");
    let _ = fs::remove_dir_all(&home);
}

fn run_output_retry_busy(cmd: &mut Command) -> std::process::Output {
    for _ in 0..8 {
        match cmd.output() {
            Ok(out) => return out,
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            Err(e) => panic!("command failed: {e}"),
        }
    }
    cmd.output().unwrap()
}

#[test]
fn cargo_subcommand_refuses_fallback_when_hstn_rustc_is_missing_or_not_executable() {
    let home = temp_home("cargo-no-driver");
    let isolated_bin_dir = home.join("bin");
    fs::create_dir_all(&isolated_bin_dir).unwrap();
    let isolated_hstn = isolated_bin_dir.join(format!("hstn{}", std::env::consts::EXE_SUFFIX));
    fs::copy(HSTN, &isolated_hstn).unwrap();
    let nonexistent_cargo = home.join("must-never-spawn-cargo");

    let missing_sibling = run_output_retry_busy(
        hstn_bin(&isolated_hstn, &home)
            .args(["cargo", "--version"])
            .env("HSTN_CARGO", &nonexistent_cargo),
    );
    assert!(!missing_sibling.status.success());
    assert!(
        String::from_utf8_lossy(&missing_sibling.stderr)
            .contains("refusing to fall back to stock rustc")
    );

    let non_exec_driver = home.join("not-executable-driver");
    fs::write(&non_exec_driver, b"not executable").unwrap();
    let bad_mode = run_output_retry_busy(
        hstn_bin(&isolated_hstn, &home)
            .args(["cargo", "--version"])
            .env("HSTN_CARGO", &nonexistent_cargo)
            .env("HSTN_RUSTC", &non_exec_driver),
    );
    assert!(!bad_mode.status.success());
    assert!(
        String::from_utf8_lossy(&bad_mode.stderr).contains("refusing to fall back to stock rustc")
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn cargo_subcommand_propagates_driver_and_clears_inherited_wrappers() {
    let home = temp_home("cargo-propagate");
    let proj = home.join("proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::create_dir_all(proj.join(".cargo")).unwrap();
    fs::write(
        proj.join("Cargo.toml"),
        "[package]\nname = \"prop_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(proj.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    fs::write(
        proj.join(".cargo/config.toml"),
        "[build]\nrustc = \"nonexistent-cfg-rustc\"\nrustc-wrapper = \"nonexistent-cfg-wrapper\"\nrustc-workspace-wrapper = \"nonexistent-cfg-ws-wrapper\"\n",
    )
    .unwrap();

    let cargo_bin = Path::new(env!("CARGO"));
    let real_rustc = toolchain_bin("rustc");
    let target_dir = home.join("target");

    let out = hstn(&home)
        .args(["cargo", "check", "-v", "--target-dir"])
        .arg(&target_dir)
        .current_dir(&proj)
        .env("HSTN_CARGO", cargo_bin)
        .env("HSTN_RUSTC", &real_rustc)
        .env("HSTN_RUSTC_DRIVER", &real_rustc)
        .env("RUSTC", "nonexistent-env-rustc")
        .env("CARGO_BUILD_RUSTC", "nonexistent-env-build-rustc")
        .env("RUSTC_WRAPPER", "nonexistent-env-wrapper")
        .env("CARGO_BUILD_RUSTC_WRAPPER", "nonexistent-env-build-wrapper")
        .env("RUSTC_WORKSPACE_WRAPPER", "nonexistent-env-ws-wrapper")
        .env(
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
            "nonexistent-env-build-ws-wrapper",
        )
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains(&real_rustc.to_string_lossy().into_owned()),
        "{stderr}"
    );
    assert!(stderr.contains("hit=0 fork=0 miss=0"), "{stderr}");

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn cargo_test_injects_matching_rustdoc_and_skips_shell_wrapper_in_path() {
    let home = temp_home("doctest-wrapper");
    let proj = home.join("proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(
        proj.join("Cargo.toml"),
        "[package]\nname = \"doc_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        proj.join("src/lib.rs"),
        "/// ```\n/// assert_eq!(doc_demo::add(2, 3), 5);\n/// ```\npub fn add(a: u32, b: u32) -> u32 { a + b }\n",
    )
    .unwrap();

    let cargo_bin = Path::new(env!("CARGO"));
    let real_rustc = toolchain_bin("rustc");

    let wrapper_dir = home.join("wrapper-bin");
    fs::create_dir_all(&wrapper_dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let wrapper_cargo = wrapper_dir.join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
        fs::write(
            &wrapper_cargo,
            "#!/bin/sh\necho WRAPPER_CALLED >&2\nexit 99\n",
        )
        .unwrap();
        fs::set_permissions(&wrapper_cargo, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let orig_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path_entries = vec![wrapper_dir.clone()];
    if let Some(real_dir) = cargo_bin.parent() {
        path_entries.push(real_dir.to_path_buf());
    }
    path_entries.extend(std::env::split_paths(&orig_path));
    let combined_path = std::env::join_paths(path_entries).unwrap();

    let target_dir = home.join("target");
    let out = hstn(&home)
        .args(["cargo", "test", "--doc", "--target-dir"])
        .arg(&target_dir)
        .current_dir(&proj)
        .env("HSTN_RUSTC", &real_rustc)
        .env("HSTN_RUSTC_DRIVER", &real_rustc)
        .env("PATH", &combined_path)
        .env("RUSTDOC", "nonexistent-wrong-rustdoc")
        .env("CARGO_BUILD_RUSTDOC", "nonexistent-wrong-rustdoc")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!stderr.contains("WRAPPER_CALLED"), "{stderr}");
    assert!(!stderr.contains("E0514"), "{stderr}");
    assert!(stdout.contains("1 passed"), "{stdout}");
    assert!(stderr.contains("hit=0 fork=0 miss=0"), "{stderr}");

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn doctor_warns_on_cargo_config_overrides_and_wrapper_and_auto_gc_reclaims() {
    let home = temp_home("doctor-autogc");
    let fake_cargo_home = home.join("cargo-home");
    fs::create_dir_all(&fake_cargo_home).unwrap();
    fs::write(
        fake_cargo_home.join("config.toml"),
        "[build]\nrustc = \"custom-gate-rustc\"\ntarget-dir = \"shared-target\"\n",
    )
    .unwrap();

    let wrapper_dir = home.join("wrapper-bin");
    fs::create_dir_all(&wrapper_dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let wrapper_cargo = wrapper_dir.join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
        fs::write(&wrapper_cargo, "#!/bin/sh\nexit 99\n").unwrap();
        fs::set_permissions(&wrapper_cargo, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let cargo_bin = Path::new(env!("CARGO"));
    let real_rustc = toolchain_bin("rustc");
    let orig_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path_entries = vec![wrapper_dir];
    if let Some(real_dir) = cargo_bin.parent() {
        path_entries.push(real_dir.to_path_buf());
    }
    path_entries.extend(std::env::split_paths(&orig_path));
    let combined_path = std::env::join_paths(path_entries).unwrap();

    let doctor = hstn(&home)
        .args(["doctor"])
        .env("CARGO_HOME", &fake_cargo_home)
        .env("HSTN_RUSTC", &real_rustc)
        .env("PATH", &combined_path)
        .output()
        .unwrap();
    let doc_out = String::from_utf8_lossy(&doctor.stdout);
    assert!(
        doctor.status.success(),
        "{}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    assert!(doc_out.contains("sets rustc ="), "{doc_out}");
    assert!(doc_out.contains("sets shared target-dir ="), "{doc_out}");
    #[cfg(unix)]
    assert!(doc_out.contains("is a shell wrapper"), "{doc_out}");
    assert!(doc_out.contains("toolchain: rustc="), "{doc_out}");
    assert!(doc_out.contains("rustdoc:"), "{doc_out}");

    let store = CasStore::open(home.clone()).unwrap();
    let orphan = store.put_bytes(&vec![0x77; 16 * 1024]).unwrap();
    assert!(store.has_blob(&orphan));

    let run_log = home.join("ext.log");
    fs::write(&run_log, "hit old\n").unwrap();
    let out = hstn(&home)
        .args(["cargo", "--version"])
        .env("HSTN_RUSTC", &real_rustc)
        .env("HSTN_RUSTC_DRIVER", &real_rustc)
        .env("HSTN_CAP", "4096")
        .env("HSTN_RUN_LOG", &run_log)
        .env("PATH", &combined_path)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("hit=0 fork=0 miss=0"), "{stderr}");
    assert!(stderr.contains("hstn auto-gc:"), "{stderr}");
    assert!(!store.has_blob(&orphan));
    assert_eq!(fs::read_to_string(&run_log).unwrap(), "hit old\n");

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn cargo_auto_selects_sysroot_cargo_over_path() {
    let home = temp_home("cranelift-sysroot");
    let sysroot_dir = home.join("fake-sysroot");
    let sysroot_bin = sysroot_dir.join("bin");
    fs::create_dir_all(&sysroot_bin).unwrap();
    let cargo_bin = Path::new(env!("CARGO"));
    let real_rustc = toolchain_bin("rustc");
    fs::copy(
        cargo_bin,
        sysroot_bin.join(format!("cargo{}", std::env::consts::EXE_SUFFIX)),
    )
    .unwrap();

    let empty_path = home.join("empty-path");
    fs::create_dir_all(&empty_path).unwrap();

    let out = hstn(&home)
        .args(["cargo", "--version"])
        .env("HSTN_RUSTC", &real_rustc)
        .env("HSTN_RUSTC_DRIVER", &real_rustc)
        .env("HSTN_SYSROOT", &sysroot_dir)
        .env("PATH", &empty_path)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("cargo "), "{stdout}");

    let _ = fs::remove_dir_all(&home);
}

#[cfg(unix)]
#[test]
fn cargo_rejects_wrapper_only_path_and_explicit_wrapper_reentry() {
    use std::os::unix::fs::PermissionsExt;
    let home = temp_home("cargo-cycle");
    let wrapper = home.join("cargo");
    fs::write(&wrapper, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cmd = hstn(&home);
    cmd.args(["cargo", "--version"])
        .env("HSTN_SYSROOT", &home)
        .env("HSTN_RUSTC", HSTN)
        .env("HSTN_RUSTC_DRIVER", HSTN)
        .env("PATH", &home);
    let out = cmd.output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no Cargo binary"));

    fs::write(&wrapper, "#!/bin/sh\ntest -z \"$REENTERED\" || exit 88\nexport REENTERED=1\nexec \"$TEST_HSTN\" cargo \"$@\"\n").unwrap();
    let out = cmd
        .env("TEST_HSTN", HSTN)
        .env("HSTN_CARGO", &wrapper)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("recursive hstn cargo"));
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn cargo_alias_expanding_to_clippy_runs_through_the_rustc_named_shim() {
    let home = temp_home("clippy-shim");
    let proj = home.join("proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(
        proj.join("Cargo.toml"),
        "[package]\nname = \"clippy_shim_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(proj.join("src/lib.rs"), "pub fn ok() -> u32 { 1 }\n").unwrap();

    fs::create_dir_all(proj.join(".cargo")).unwrap();
    fs::write(
        proj.join(".cargo/config.toml"),
        "[alias]\nlint = \"clippy --all-targets\"\n",
    )
    .unwrap();

    toolchain_bin("clippy-driver");
    let real_rustc = toolchain_bin("rustc");
    let tools = home.join("tools");
    let renamed_driver = tools.join(format!("hstn-rustc{}", std::env::consts::EXE_SUFFIX));
    hstn_sys::install_executable_alias(&real_rustc, &renamed_driver).unwrap();

    let target_dir = home.join("target");
    let out = hstn(&home)
        .args(["cargo", "lint", "--target-dir"])
        .arg(&target_dir)
        .args(["--", "-D", "warnings"])
        .current_dir(&proj)
        .env("HSTN_CARGO", env!("CARGO"))
        .env("HSTN_RUSTC", &renamed_driver)
        .env("HSTN_RUSTC_DRIVER", &real_rustc)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_eq!(shim_keys(&home).len(), 1);

    let _ = fs::remove_dir_all(&home);
}

#[cfg(unix)]
#[test]
fn build_script_project_builds_through_the_rustc_named_shim() {
    let home = temp_home("build-script-shim");
    let proj = home.join("proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(
        proj.join("Cargo.toml"),
        "[package]\nname = \"script_shim_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        proj.join("build.rs"),
        "fn main() {\n    let rustc = std::env::var(\"RUSTC\").unwrap();\n    assert!(std::process::Command::new(&rustc).arg(\"--version\").status().unwrap().success());\n    println!(\"cargo:rustc-env=SEEN_RUSTC={rustc}\");\n}\n",
    )
    .unwrap();
    fs::write(
        proj.join("src/main.rs"),
        "fn main() {\n    println!(\"{}\", env!(\"SEEN_RUSTC\"));\n}\n",
    )
    .unwrap();

    let tools = home.join("tools");
    let shim = tools.join("hstn-rustc");
    write_script(
        &shim,
        &format!("exec '{}' \"$@\"", toolchain_bin("rustc").display()),
    );
    fs::write(tools.join("hstn-rustc-driver"), b"driver").unwrap();

    let out = hstn(&home)
        .args(["cargo", "run", "-q", "--target-dir"])
        .arg(home.join("target"))
        .current_dir(&proj)
        .env("HSTN_CARGO", env!("CARGO"))
        .env("HSTN_RUSTC", &shim)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr_of(&out));
    let seen = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    assert!(seen.starts_with(home.join("shims")), "{}", seen.display());
    assert!(seen.ends_with("rustc"), "{}", seen.display());

    let _ = fs::remove_dir_all(&home);
}

#[cfg(unix)]
#[test]
fn missing_sysroot_rustdoc_fails_by_path_without_reaching_path_rustdoc() {
    let home = temp_home("rustdoc-missing");
    let proj = home.join("proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(
        proj.join("Cargo.toml"),
        "[package]\nname = \"rustdoc_missing\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(proj.join("src/lib.rs"), "/// ```\n/// ```\npub fn f() {}\n").unwrap();

    let sysroot = home.join("sysroot");
    fs::create_dir_all(&sysroot).unwrap();
    let marker = home.join("path-rustdoc-ran");
    let path_dir = home.join("path-bin");
    write_script(
        &path_dir.join("rustdoc"),
        &format!(": > '{}'", marker.display()),
    );
    let mut search = vec![path_dir];
    search.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let real_rustc = toolchain_bin("rustc");
    let run = |args: &[&str]| {
        hstn(&home)
            .args(args)
            .current_dir(&proj)
            .env("HSTN_CARGO", env!("CARGO"))
            .env("HSTN_RUSTC", &real_rustc)
            .env("HSTN_RUSTC_DRIVER", &real_rustc)
            .env("HSTN_SYSROOT", &sysroot)
            .env("PATH", std::env::join_paths(&search).unwrap())
            .env("CARGO_TARGET_DIR", home.join("target"))
            .env_remove("RUSTDOC")
            .env_remove("CARGO_BUILD_RUSTDOC")
            .output()
            .unwrap()
    };
    let expected = sysroot.join("bin").join("rustdoc");

    let out = run(&["cargo", "test", "--doc"]);
    assert!(!out.status.success());
    assert!(
        stderr_of(&out).contains(&*expected.to_string_lossy()),
        "{}",
        stderr_of(&out)
    );
    assert!(!marker.exists(), "rustdoc on PATH ran");

    let doctor = run(&["doctor"]);
    assert!(doctor.status.success(), "{}", stderr_of(&doctor));
    let stdout = String::from_utf8_lossy(&doctor.stdout);
    assert!(
        stdout.contains(&format!(
            "warning: rustdoc is not an executable file: {}",
            expected.display()
        )),
        "{stdout}"
    );

    let _ = fs::remove_dir_all(&home);
}

#[cfg(unix)]
#[test]
fn script_and_unleased_events_reach_the_summary() {
    let home = temp_home("script-summary");
    let cargo = home.join("tools").join("cargo");
    write_script(
        &cargo,
        "printf 'script-hit a\\nscript-hit b\\nscript-miss c\\nunleased d no admission\\n' >> \"$HSTN_RUN_LOG\"",
    );
    let real_rustc = toolchain_bin("rustc");
    let out = hstn(&home)
        .args(["cargo", "build"])
        .env("HSTN_CARGO", &cargo)
        .env("HSTN_RUSTC", &real_rustc)
        .env("HSTN_RUSTC_DRIVER", &real_rustc)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(
        stderr_of(&out).contains("script-hit=2 script-miss=1 unleased=1"),
        "{}",
        stderr_of(&out)
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn a_failed_sysroot_lookup_is_an_error_before_cargo_runs() {
    let home = temp_home("sysroot-lookup");
    let out = hstn(&home)
        .args(["cargo", "--version"])
        .env("HSTN_CARGO", env!("CARGO"))
        .env("HSTN_RUSTC", fake_hstn_rustc(&home.join("tools")))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(
        stderr_of(&out).contains("--print sysroot failed"),
        "{}",
        stderr_of(&out)
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn cargo_config_lookup_matches_cargo() {
    let home = temp_home("cargo-config");
    let user_home = home.join("user");
    fs::create_dir_all(user_home.join(".cargo")).unwrap();
    for (name, rustc) in [
        (".cargo/config", "extensionless-rustc"),
        (".cargo/config.toml", "toml-rustc"),
    ] {
        fs::write(
            user_home.join(name),
            format!("[build]\nrustc = \"{rustc}\"\n"),
        )
        .unwrap();
    }
    fs::write(home.join("config.toml"), "[build]\nrustc = \"cwd-rustc\"\n").unwrap();

    let out = hstn(&home)
        .args(["doctor"])
        .current_dir(&home)
        .env("CARGO_HOME", "")
        .env("HOME", &user_home)
        .env("USERPROFILE", &user_home)
        .env("HSTN_RUSTC", toolchain_bin("rustc"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr_of(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("extensionless-rustc"), "{stdout}");
    assert!(!stdout.contains("toml-rustc"), "{stdout}");
    assert!(!stdout.contains("cwd-rustc"), "{stdout}");

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn each_driver_identity_gets_its_own_immutable_shim() {
    let home = temp_home("shim-identity");
    let first = fake_hstn_rustc(&home.join("first"));
    let second = fake_hstn_rustc(&home.join("second"));
    let shims_after = |driver: &Path| {
        let out = hstn(&home)
            .args(["cargo", "--version"])
            .env("HSTN_CARGO", env!("CARGO"))
            .env("HSTN_SYSROOT", toolchain_sysroot())
            .env("HSTN_RUSTC", driver)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr_of(&out));
        shim_keys(&home)
    };

    let after_first = shims_after(&first);
    assert_eq!(after_first.len(), 1);
    assert_eq!(shims_after(&first), after_first);

    let after_second = shims_after(&second);
    assert_eq!(after_second.len(), 2);
    assert!(after_second.is_superset(&after_first));

    fs::OpenOptions::new()
        .append(true)
        .open(&first)
        .unwrap()
        .write_all(b"rebuilt")
        .unwrap();
    let after_rebuild = shims_after(&first);
    assert_eq!(after_rebuild.len(), 3);
    assert!(after_rebuild.is_superset(&after_second));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn cargo_fails_closed_when_the_shim_has_no_driver() {
    let home = temp_home("shim-no-driver");
    let shim = fake_hstn_rustc(&home.join("tools"));
    fs::remove_file(
        shim.with_file_name(format!("hstn-rustc-driver{}", std::env::consts::EXE_SUFFIX)),
    )
    .unwrap();
    let out = hstn(&home)
        .args(["cargo", "--version"])
        .env("HSTN_CARGO", env!("CARGO"))
        .env("HSTN_SYSROOT", toolchain_sysroot())
        .env("HSTN_RUSTC", &shim)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        stderr_of(&out).contains("hstn-rustc-driver not found"),
        "{}",
        stderr_of(&out)
    );
    assert!(out.stdout.is_empty());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn strict_parsers_reject_unknown_arguments_before_opening_the_store() {
    let home = absent_home("strict-args");
    for args in [
        &["status", "--bogus"][..],
        &["du", "--exact", "extra"],
        &["gc", "--dry-run"],
        &["gc", "--cap=20G"],
        &["gc", "--cap"],
        &["doctor", "--fix"],
        &["verify", "--repair"],
        &["serve", "--token=x", "--bogus"],
        &["serve", "--token", ""],
        &["serve", "--token="],
    ] {
        let out = run_hstn(&home, args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(!home.exists(), "{args:?} touched the store");
    }
    let unrecognised = run_hstn(&home, &["gc", "--dry-run"]);
    assert!(stderr_of(&unrecognised).contains("unrecognised argument"));

    let empty_env_token = hstn(&home)
        .args(["serve"])
        .env("HSTN_SERVE_TOKEN", "")
        .output()
        .unwrap();
    assert_eq!(empty_env_token.status.code(), Some(1));
    assert!(stderr_of(&empty_env_token).contains("HSTN_SERVE_TOKEN"));
    assert!(!home.exists());

    let invalid_cap = hstn(&home)
        .args(["gc"])
        .env("HSTN_CAP", "1T")
        .output()
        .unwrap();
    assert_eq!(invalid_cap.status.code(), Some(1));
    assert!(stderr_of(&invalid_cap).contains("HSTN_CAP"));
    assert!(!home.exists());
}

#[test]
fn gc_with_an_unknown_flag_removes_nothing() {
    let home = temp_home("gc-dry-run");
    let store = CasStore::open(home.clone()).unwrap();
    let blob = store.put_bytes(&vec![0x21; 4096]).unwrap();
    for args in [&["gc", "--cap", "0", "--dry-run"][..], &["gc", "--cap=0"]] {
        let out = run_hstn(&home, args);
        assert!(!out.status.success(), "{args:?}");
        assert!(store.has_blob(&blob), "{args:?}");
    }
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn serve_on_a_wildcard_address_without_a_token_exits_before_listening() {
    let home = temp_home("serve-open-bind");
    let mut server = hstn(&home)
        .args(["serve", "--bind", "0.0.0.0:0"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first_line = String::new();
    BufReader::new(server.stderr.take().unwrap())
        .read_line(&mut first_line)
        .unwrap();
    if first_line.contains("listening") {
        server.kill().unwrap();
    }
    let status = server.wait().unwrap();
    assert_eq!(status.code(), Some(1), "{first_line}");
    assert!(first_line.contains("without a token"), "{first_line}");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn serve_with_an_attached_token_requires_authentication() {
    let home = temp_home("serve-token");
    let mut server = hstn(&home)
        .args(["serve", "--bind", "127.0.0.1:0", "--token=x"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut banner = String::new();
    BufReader::new(server.stderr.take().unwrap())
        .read_line(&mut banner)
        .unwrap();
    let response = banner
        .split_once("http://")
        .and_then(|(_, tail)| tail.split_whitespace().next())
        .map(|addr| {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream
                .write_all(
                    format!(
                        "GET /v1/blobs/{} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n",
                        "0".repeat(64)
                    )
                    .as_bytes(),
                )
                .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            response
        });
    server.kill().unwrap();
    server.wait().unwrap();
    assert!(banner.contains("auth=bearer"), "{banner}");
    assert!(response.unwrap().starts_with("HTTP/1.1 401"), "{banner}");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn inherited_switches_reach_the_summary_and_the_exit_code_is_the_childs() {
    let home = temp_home("inherited-switches");
    let fake_driver = fake_hstn_rustc(&home.join("tools"));
    let cargo = |args: &[&str], no_reuse: &str| {
        hstn(&home)
            .arg("cargo")
            .args(args)
            .env("HSTN_CARGO", env!("CARGO"))
            .env("HSTN_RUSTC", &fake_driver)
            .env("HSTN_SYSROOT", toolchain_sysroot())
            .env("HSTN_NO_REUSE", no_reuse)
            .env("HSTN_VIRTUAL_WS_ROOT", "/inherited-ws")
            .output()
            .unwrap()
    };

    let inherited = stderr_of(&cargo(&["--version"], "1"));
    assert!(inherited.contains("reuse=off"), "{inherited}");
    assert!(inherited.contains("virtual_ws=on"), "{inherited}");

    let explicit_off = stderr_of(&cargo(&["--version"], "0"));
    assert!(explicit_off.contains("reuse=on"), "{explicit_off}");

    let spelled = stderr_of(&cargo(&["--version"], "true"));
    assert!(spelled.contains("reuse=off"), "{spelled}");

    let invalid = cargo(&["--version"], "yes");
    assert_eq!(invalid.status.code(), Some(1));
    assert!(invalid.stdout.is_empty());
    assert!(
        stderr_of(&invalid).contains("HSTN_NO_REUSE"),
        "{}",
        stderr_of(&invalid)
    );

    let failed = cargo(&["hstn-no-such-subcommand"], "0");
    assert_eq!(failed.status.code(), Some(101), "{}", stderr_of(&failed));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn relative_environment_paths_are_exported_absolute_and_stale_rustdoc_is_replaced() {
    let home = temp_home("absolute-exports");
    let proj = home.join("proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::create_dir_all(proj.join("rel-sysroot")).unwrap();
    fs::write(
        proj.join("Cargo.toml"),
        "[package]\nname = \"env_probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        proj.join("src/main.rs"),
        "fn main() {\n    for name in [\"HSTN_HOME\", \"HSTN_RUN_LOG\", \"HSTN_SYSROOT\", \"RUSTDOC\", \"CARGO_BUILD_RUSTDOC\"] {\n        println!(\"{name}={}\", std::env::var(name).unwrap_or_default());\n    }\n}\n",
    )
    .unwrap();

    let out = hstn(Path::new("rel-home"))
        .args(["cargo", "run", "-q", "--target-dir"])
        .arg(home.join("target"))
        .current_dir(&proj)
        .env("HSTN_CARGO", env!("CARGO"))
        .env("HSTN_RUSTC", toolchain_bin("rustc"))
        .env("HSTN_RUSTC_DRIVER", toolchain_bin("rustc"))
        .env("HSTN_RUN_LOG", "rel-run.log")
        .env("HSTN_SYSROOT", "rel-sysroot")
        .env("RUSTDOC", "nonexistent-stale-rustdoc")
        .env("CARGO_BUILD_RUSTDOC", "nonexistent-stale-rustdoc")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr_of(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let exported = |name: &str| {
        let prefix = format!("{name}=");
        stdout
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("{name} missing from:\n{stdout}"))
            .to_string()
    };
    for (name, relative) in [
        ("HSTN_HOME", "rel-home"),
        ("HSTN_RUN_LOG", "rel-run.log"),
        ("HSTN_SYSROOT", "rel-sysroot"),
    ] {
        let value = PathBuf::from(exported(name));
        assert!(value.is_absolute(), "{name}={}", value.display());
        assert!(value.ends_with(relative), "{name}={}", value.display());
    }
    let rustdoc = PathBuf::from(exported("HSTN_SYSROOT"))
        .join("bin")
        .join(format!("rustdoc{}", std::env::consts::EXE_SUFFIX));
    for name in ["RUSTDOC", "CARGO_BUILD_RUSTDOC"] {
        assert_eq!(PathBuf::from(exported(name)), rustdoc, "{name}");
    }
    assert!(proj.join("rel-home").join("leases").is_dir());

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn explicit_overrides_that_fail_validation_are_errors() {
    let home = temp_home("invalid-overrides");
    let fake_driver = fake_hstn_rustc(&home.join("tools"));
    for name in ["HSTN_RUSTDOC", "HSTN_SYSROOT"] {
        let out = hstn(&home)
            .args(["cargo", "--version"])
            .env("HSTN_CARGO", env!("CARGO"))
            .env("HSTN_RUSTC", &fake_driver)
            .env("HSTN_SYSROOT", toolchain_sysroot())
            .env(name, home.join("missing"))
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{name}");
        assert!(out.stdout.is_empty(), "{name} still spawned cargo");
        assert!(stderr_of(&out).contains(name), "{}", stderr_of(&out));
    }
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn doctor_reports_the_resolved_driver_and_warns_when_it_is_missing() {
    let home = temp_home("doctor-driver");
    let real_rustc = toolchain_bin("rustc");
    let doctor = |driver: Option<&Path>| {
        let mut cmd = hstn(&home);
        cmd.args(["doctor"]).env("HSTN_RUSTC", &real_rustc);
        if let Some(driver) = driver {
            cmd.env("HSTN_RUSTC_DRIVER", driver);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", stderr_of(&out));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let missing = doctor(None);
    assert!(
        missing.contains("warning: hstn-rustc-driver unresolved"),
        "{missing}"
    );

    let present = doctor(Some(&real_rustc));
    assert!(
        present.contains(&format!("driver: {}", real_rustc.display())),
        "{present}"
    );
    assert!(
        !present.contains("hstn-rustc-driver unresolved"),
        "{present}"
    );

    let _ = fs::remove_dir_all(&home);
}

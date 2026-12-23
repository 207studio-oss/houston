use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hstn_runtime::CasStore;

const HSTN: &str = env!("CARGO_BIN_EXE_hstn");

fn temp_home(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hstn-cli-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_hstn(home: &PathBuf, args: &[&str]) -> Output {
    Command::new(HSTN)
        .args(args)
        .env("HSTN_HOME", home)
        .output()
        .unwrap()
}

#[test]
fn status_du_doctor_gc_and_verify_work_end_to_end() {
    let home = temp_home("e2e");

    let status = run_hstn(&home, &["status"]);
    assert!(status.status.success(), "{}", String::from_utf8_lossy(&status.stderr));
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

    let doctor_low_disk = Command::new(HSTN)
        .args(["doctor"])
        .env("HSTN_HOME", &home)
        .env("HSTN_MIN_FREE_DISK", "1000000G")
        .output()
        .unwrap();
    assert!(doctor_low_disk.status.success());
    assert!(
        String::from_utf8_lossy(&doctor_low_disk.stdout).contains("below HSTN_MIN_FREE_DISK")
    );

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
    let fake_driver = home.join(format!("hstn-rustc{}", std::env::consts::EXE_SUFFIX));
    fs::copy(HSTN, &fake_driver).unwrap();
    let out = Command::new(HSTN)
        .args(["cargo", "--no-reuse", "--virtual-ws", "--fast-linker", "--version"])
        .env("HSTN_HOME", &home)
        .env("HSTN_CARGO", env!("CARGO"))
        .env("HSTN_RUSTC", &fake_driver)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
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
        Command::new(&isolated_hstn)
            .args(["cargo", "--version"])
            .env("HSTN_HOME", &home)
            .env("HSTN_CARGO", &nonexistent_cargo)
            .env_remove("HSTN_RUSTC"),
    );
    assert!(!missing_sibling.status.success());
    assert!(
        String::from_utf8_lossy(&missing_sibling.stderr)
            .contains("refusing to fall back to stock rustc")
    );

    let non_exec_driver = home.join("not-executable-driver");
    fs::write(&non_exec_driver, b"not executable").unwrap();
    let bad_mode = run_output_retry_busy(
        Command::new(&isolated_hstn)
            .args(["cargo", "--version"])
            .env("HSTN_HOME", &home)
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
    let real_rustc = cargo_bin.with_file_name(format!("rustc{}", std::env::consts::EXE_SUFFIX));
    assert!(real_rustc.is_file());
    let target_dir = home.join("target");

    let out = Command::new(HSTN)
        .args(["cargo", "check", "-v", "--target-dir"])
        .arg(&target_dir)
        .current_dir(&proj)
        .env("HSTN_HOME", &home)
        .env("HSTN_CARGO", cargo_bin)
        .env("HSTN_RUSTC", &real_rustc)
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
    let real_rustc = cargo_bin.with_file_name(format!("rustc{}", std::env::consts::EXE_SUFFIX));
    assert!(real_rustc.is_file());

    let wrapper_dir = home.join("wrapper-bin");
    fs::create_dir_all(&wrapper_dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let wrapper_cargo = wrapper_dir.join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
        fs::write(&wrapper_cargo, "#!/bin/sh\necho WRAPPER_CALLED >&2\nexit 99\n").unwrap();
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
    let out = Command::new(HSTN)
        .args(["cargo", "test", "--doc", "--target-dir"])
        .arg(&target_dir)
        .current_dir(&proj)
        .env("HSTN_HOME", &home)
        .env("HSTN_RUSTC", &real_rustc)
        .env("PATH", &combined_path)
        .env("RUSTDOC", "nonexistent-wrong-rustdoc")
        .env("CARGO_BUILD_RUSTDOC", "nonexistent-wrong-rustdoc")
        .env_remove("HSTN_CARGO")
        .env_remove("HSTN_SYSROOT")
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
    let real_rustc = cargo_bin.with_file_name(format!("rustc{}", std::env::consts::EXE_SUFFIX));
    let orig_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path_entries = vec![wrapper_dir];
    if let Some(real_dir) = cargo_bin.parent() {
        path_entries.push(real_dir.to_path_buf());
    }
    path_entries.extend(std::env::split_paths(&orig_path));
    let combined_path = std::env::join_paths(path_entries).unwrap();

    let doctor = Command::new(HSTN)
        .args(["doctor"])
        .env("HSTN_HOME", &home)
        .env("CARGO_HOME", &fake_cargo_home)
        .env("HSTN_RUSTC", &real_rustc)
        .env("PATH", &combined_path)
        .env_remove("HSTN_CARGO")
        .output()
        .unwrap();
    let doc_out = String::from_utf8_lossy(&doctor.stdout);
    assert!(doctor.status.success(), "{}", String::from_utf8_lossy(&doctor.stderr));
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
    let out = Command::new(HSTN)
        .args(["cargo", "--version"])
        .env("HSTN_HOME", &home)
        .env("HSTN_RUSTC", &real_rustc)
        .env("HSTN_CAP", "4096")
        .env("HSTN_RUN_LOG", &run_log)
        .env("PATH", &combined_path)
        .env_remove("HSTN_CARGO")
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
fn cargo_auto_selects_sysroot_cargo_over_path_and_reports_run_log_counts() {
    let home = temp_home("cranelift-sysroot");
    let sysroot_dir = home.join("fake-sysroot");
    let sysroot_bin = sysroot_dir.join("bin");
    fs::create_dir_all(&sysroot_bin).unwrap();
    let cargo_bin = Path::new(env!("CARGO"));
    let real_rustc = cargo_bin.with_file_name(format!("rustc{}", std::env::consts::EXE_SUFFIX));
    fs::copy(cargo_bin, sysroot_bin.join(format!("cargo{}", std::env::consts::EXE_SUFFIX))).unwrap();

    let empty_path = home.join("empty-path");
    fs::create_dir_all(&empty_path).unwrap();

    let out = Command::new(HSTN)
        .args(["cargo", "--version"])
        .env("HSTN_HOME", &home)
        .env("HSTN_RUSTC", &real_rustc)
        .env("HSTN_SYSROOT", &sysroot_dir)
        .env("PATH", &empty_path)
        .env_remove("HSTN_CARGO")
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
    let mut cmd = Command::new(HSTN);
    cmd.args(["cargo", "--version"])
        .env("HSTN_HOME", &home)
        .env("HSTN_SYSROOT", &home)
        .env("HSTN_RUSTC", HSTN)
        .env("PATH", &home)
        .env_remove("HSTN_CARGO");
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
fn cargo_clippy_exposes_rustc_named_driver_shim() {
    let home = temp_home("clippy-shim");
    let proj = home.join("proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(
        proj.join("Cargo.toml"),
        "[package]\nname = \"clippy_shim_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(proj.join("src/lib.rs"), "pub fn ok() -> u32 { 1 }\n").unwrap();

    let cargo_bin = Path::new(env!("CARGO"));
    let clippy_driver =
        cargo_bin.with_file_name(format!("clippy-driver{}", std::env::consts::EXE_SUFFIX));
    if !clippy_driver.is_file() {
        let _ = fs::remove_dir_all(&home);
        return;
    }
    let real_rustc = cargo_bin.with_file_name(format!("rustc{}", std::env::consts::EXE_SUFFIX));
    let renamed_driver = home.join(format!("hstn-rustc{}", std::env::consts::EXE_SUFFIX));
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_rustc, &renamed_driver).unwrap();
    #[cfg(windows)]
    fs::copy(&real_rustc, &renamed_driver).unwrap();

    let target_dir = home.join("target");
    let out = Command::new(HSTN)
        .args(["cargo", "clippy", "--all-targets", "--target-dir"])
        .arg(&target_dir)
        .args(["--", "-D", "warnings"])
        .current_dir(&proj)
        .env("HSTN_HOME", &home)
        .env("HSTN_CARGO", cargo_bin)
        .env("HSTN_RUSTC", &renamed_driver)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        home.join("shims")
            .join(format!("rustc{}", std::env::consts::EXE_SUFFIX))
            .exists()
    );

    let _ = fs::remove_dir_all(&home);
}

use std::fs;
use std::path::PathBuf;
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
    assert!(String::from_utf8_lossy(&doctor.stdout).contains("hstn doctor"));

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
fn cargo_subcommand_passes_p2_flags_without_fallback() {
    let home = temp_home("cargo");
    let fake_driver = home.join(format!("hstn-rustc{}", std::env::consts::EXE_SUFFIX));
    fs::write(&fake_driver, b"").unwrap();
    let out = Command::new(HSTN)
        .args(["cargo", "--no-reuse", "--virtual-ws", "--version"])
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
    assert!(stderr.contains("checksum=off"), "{stderr}");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn cargo_subcommand_refuses_fallback_when_hstn_rustc_is_missing() {
    let home = temp_home("cargo-no-driver");
    let isolated_bin_dir = home.join("bin");
    fs::create_dir_all(&isolated_bin_dir).unwrap();
    let isolated_hstn = isolated_bin_dir.join(format!("hstn{}", std::env::consts::EXE_SUFFIX));
    fs::copy(HSTN, &isolated_hstn).unwrap();
    let nonexistent_cargo = home.join("must-never-spawn-cargo");

    let missing_sibling = Command::new(&isolated_hstn)
        .args(["cargo", "--version"])
        .env("HSTN_HOME", &home)
        .env("HSTN_CARGO", &nonexistent_cargo)
        .env_remove("HSTN_RUSTC")
        .output()
        .unwrap();
    assert!(
        !missing_sibling.status.success(),
        "hstn cargo must fail when sibling hstn-rustc is missing"
    );
    let err1 = String::from_utf8_lossy(&missing_sibling.stderr);
    assert!(
        err1.contains("refusing to fall back to stock rustc"),
        "expected explicit zero-fallback error, got: {err1}"
    );

    let missing_env_driver = home.join("missing-hstn-rustc");
    let bad_env = Command::new(&isolated_hstn)
        .args(["cargo", "--version"])
        .env("HSTN_HOME", &home)
        .env("HSTN_CARGO", &nonexistent_cargo)
        .env("HSTN_RUSTC", &missing_env_driver)
        .output()
        .unwrap();
    assert!(
        !bad_env.status.success(),
        "hstn cargo must fail when HSTN_RUSTC points to a missing file"
    );
    let err2 = String::from_utf8_lossy(&bad_env.stderr);
    assert!(
        err2.contains("refusing to fall back to stock rustc"),
        "expected explicit zero-fallback error for bad HSTN_RUSTC, got: {err2}"
    );

    let _ = fs::remove_dir_all(&home);
}

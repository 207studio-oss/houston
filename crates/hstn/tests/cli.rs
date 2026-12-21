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
    let out = Command::new(HSTN)
        .args(["cargo", "--no-reuse", "--virtual-ws", "--version"])
        .env("HSTN_HOME", &home)
        .env("HSTN_CARGO", env!("CARGO"))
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

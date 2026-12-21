use std::fs;

use hstn_compat::{CompatHarness, count_events, exe_path, touch_mtime_forward};

#[test]
fn checksum_freshness_skips_compile_on_mtime_touch_and_rebuilds_on_content_change() {
    let h = CompatHarness::new("checksum-freshness");
    let proj = h.write_project(
        "cf",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"cf_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/main.rs", "fn main() { println!(\"fresh-v1\"); }\n"),
        ],
    );
    let target = h.root.join("target");
    let target_str = target.to_str().unwrap();

    let r1 = h.run_hstn_cli(
        &proj,
        &["cargo", "--checksum-freshness", "build"],
        &[("CARGO_TARGET_DIR", target_str)],
    );
    assert!(r1.success, "initial build failed: {}", r1.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "cf_app"), &[]).stdout,
        "fresh-v1\n"
    );

    touch_mtime_forward(&proj.join("src/main.rs"), 5);
    h.clear_run_log();

    let r2 = h.run_hstn_cli(
        &proj,
        &["cargo", "--checksum-freshness", "build"],
        &[("CARGO_TARGET_DIR", target_str)],
    );
    assert!(r2.success, "mtime-touch build failed: {}", r2.stderr);
    let e2 = h.read_run_log();
    let (hits, misses, privates) = count_events(&e2, "cf_app");
    assert_eq!(
        (hits, misses, privates),
        (0, 0, 0),
        "mtime-only touch with identical bytes must not re-invoke rustc under --checksum-freshness: {e2:?}"
    );

    fs::write(
        proj.join("src/main.rs"),
        "fn main() { println!(\"fresh-v2\"); }\n",
    )
    .unwrap();
    h.clear_run_log();

    let r3 = h.run_hstn_cli(
        &proj,
        &["cargo", "--checksum-freshness", "build"],
        &[("CARGO_TARGET_DIR", target_str)],
    );
    assert!(r3.success, "content-edit build failed: {}", r3.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "cf_app"), &[]).stdout,
        "fresh-v2\n"
    );
    let e3 = h.read_run_log();
    let (h3, m3, p3) = count_events(&e3, "cf_app");
    assert!(
        m3 + p3 >= 1 && h3 == 0,
        "content edit must compile fresh binary: {e3:?}"
    );
}

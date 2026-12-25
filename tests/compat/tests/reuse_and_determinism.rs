use std::fs;

use hstn_compat::{CompatHarness, count_events, exe_path};

fn pure_workspace_files() -> &'static [(&'static str, &'static str)] {
    &[
        (
            "Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = [\"pure_lib\", \"pure_app\"]\n",
        ),
        (
            "pure_lib/Cargo.toml",
            "[package]\nname = \"pure_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("pure_lib/src/lib.rs", "pub fn answer() -> u64 { 6 * 7 }\n"),
        (
            "pure_app/Cargo.toml",
            "[package]\nname = \"pure_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\npure_lib = { path = \"../pure_lib\" }\n",
        ),
        (
            "pure_app/src/main.rs",
            "fn main() { println!(\"answer={}\", pure_lib::answer()); }\n",
        ),
    ]
}

#[test]
fn same_checkout_clean_rebuild_hits_cas_and_matches_behavior() {
    let h = CompatHarness::new("same-checkout-hit");
    let proj = h.write_project("a", pure_workspace_files());
    let target = h.root.join("target-a");

    let r1 = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(r1.success, "{}", r1.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "pure_app"), &[])
            .stdout,
        "answer=42\n"
    );
    let e1 = h.read_run_log();
    assert_eq!(
        count_events(&e1, "pure_lib").1,
        1,
        "first build must miss: {e1:?}"
    );

    fs::remove_dir_all(&target).unwrap();
    h.clear_run_log();

    let r2 = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(r2.success, "{}", r2.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "pure_app"), &[])
            .stdout,
        "answer=42\n"
    );
    let e2 = h.read_run_log();
    let (hits, misses, _) = count_events(&e2, "pure_lib");
    assert_eq!((hits, misses), (1, 0), "rebuild must hit CAS: {e2:?}");
}

#[test]
fn cross_checkout_reuses_pure_crate_without_root_value() {
    let h = CompatHarness::new("cross-checkout-pure");
    let a = h.write_project("checkout_a", pure_workspace_files());
    let b = h.write_project("checkout_b_longer", pure_workspace_files());
    let target_a = h.root.join("target-a");
    let target_b = h.root.join("target-b");

    let ra = h.run_cargo_hstn(&a, &target_a, &["build"], &[]);
    assert!(ra.success, "{}", ra.stderr);
    h.clear_run_log();

    let rb = h.run_cargo_hstn(&b, &target_b, &["build"], &[]);
    assert!(rb.success, "{}", rb.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target_b, "debug", "pure_app"), &[])
            .stdout,
        "answer=42\n"
    );
    let eb = h.read_run_log();
    let (hits, misses, _) = count_events(&eb, "pure_lib");
    assert_eq!(
        (hits, misses),
        (1, 0),
        "pure lib without RootValue(Ws) must share across checkouts: {eb:?}"
    );
}

#[test]
fn cargo_manifest_dir_len_is_never_poisoned_across_checkouts() {
    let h = CompatHarness::new("manifest-dir-soundness");
    let files = &[
        (
            "Cargo.toml",
            "[package]\nname = \"path_len\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/main.rs",
            "const DIR: &str = env!(\"CARGO_MANIFEST_DIR\");\n\
             const LEN: usize = DIR.len();\n\
             fn main() { println!(\"{LEN}:{DIR}\"); }\n",
        ),
    ];
    let short_dir = h.write_project("a", files);
    let long_dir = h.write_project("much_longer_checkout_dir", files);
    let target_short = h.root.join("target-short");
    let target_long = h.root.join("target-long");

    let r1 = h.run_cargo_hstn(&short_dir, &target_short, &["build"], &[]);
    assert!(r1.success, "{}", r1.stderr);
    let out1 = h
        .run_exe(&exe_path(&target_short, "debug", "path_len"), &[])
        .stdout;

    h.clear_run_log();
    let r2 = h.run_cargo_hstn(&long_dir, &target_long, &["build"], &[]);
    assert!(r2.success, "{}", r2.stderr);
    let out2 = h
        .run_exe(&exe_path(&target_long, "debug", "path_len"), &[])
        .stdout;

    assert_ne!(
        out1, out2,
        "checkout B must never replay checkout A's manifest path"
    );
    assert!(
        out2.starts_with(&format!("{}:", long_dir.display().to_string().len()))
            || out2.contains("much_longer_checkout_dir"),
        "unexpected checkout B output: {out2}"
    );
    let e2 = h.read_run_log();
    assert_eq!(
        count_events(&e2, "path_len").0,
        0,
        "manifest-dir dependent crate must not hit across distinct roots: {e2:?}"
    );
}

#[test]
fn virtual_ws_root_enables_explicit_cross_checkout_sharing() {
    let h = CompatHarness::new("virtual-ws-root");
    let a = h.write_project("ws_one", pure_workspace_files());
    let b = h.write_project("ws_two_different", pure_workspace_files());
    let target_a = h.root.join("target-a");
    let target_b = h.root.join("target-b");
    let vws = [("HSTN_VIRTUAL_WS_ROOT", "/hstn-virtual-ws")];

    let ra = h.run_cargo_hstn(&a, &target_a, &["build"], &vws);
    assert!(ra.success, "{}", ra.stderr);
    h.clear_run_log();

    let rb = h.run_cargo_hstn(&b, &target_b, &["build"], &vws);
    assert!(rb.success, "{}", rb.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target_b, "debug", "pure_app"), &[])
            .stdout,
        "answer=42\n"
    );
    let eb = h.read_run_log();
    let (hits, misses, _) = count_events(&eb, "pure_lib");
    assert_eq!((hits, misses), (1, 0), "virtual ws root must hit: {eb:?}");
}

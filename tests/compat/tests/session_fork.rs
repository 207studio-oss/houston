use std::fs;

use hstn_compat::{CompatHarness, count_committed_incremental_sessions, count_fork_hits, exe_path};

fn multi_mod_files(m4_value: u64) -> Vec<(&'static str, String)> {
    vec![
        (
            "Cargo.toml",
            "[package]\nname = \"fork_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".into(),
        ),
        (
            "src/lib.rs",
            "pub mod m1;\npub mod m2;\npub mod m3;\npub mod m4;\n\
             pub fn total() -> u64 { m1::v() + m2::v() + m3::v() + m4::v() }\n"
                .into(),
        ),
        ("src/m1.rs", "pub fn v() -> u64 { 100 }\n".into()),
        ("src/m2.rs", "pub fn v() -> u64 { 200 }\n".into()),
        ("src/m3.rs", "pub fn v() -> u64 { 300 }\n".into()),
        ("src/m4.rs", format!("pub fn v() -> u64 {{ {m4_value} }}\n")),
        (
            "src/main.rs",
            "fn main() { println!(\"total={}\", fork_demo::total()); }\n".into(),
        ),
    ]
}

fn write_owned(h: &CompatHarness, name: &str, files: &[(&str, String)]) -> std::path::PathBuf {
    let refs: Vec<(&str, &str)> = files.iter().map(|(k, v)| (*k, v.as_str())).collect();
    h.write_project(name, &refs)
}

#[test]
fn cross_worktree_edit_hydrates_forked_session_matches_stock_and_prunes_old_sessions() {
    let h = CompatHarness::new("session-fork");
    let a = write_owned(&h, "wt_a", &multi_mod_files(40));
    let b = write_owned(&h, "wt_b_different_len", &multi_mod_files(42));
    let target_a = h.root.join("target-a");
    let target_b = h.root.join("target-b");
    let target_stock = h.root.join("target-stock-b");
    let envs = [
        ("CARGO_INCREMENTAL", "1"),
        ("HSTN_VIRTUAL_WS_ROOT", "/hstn-root-ws"),
    ];

    let ra = h.run_cargo_hstn(&a, &target_a, &["build"], &envs);
    assert!(ra.success, "checkout A failed: {}", ra.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target_a, "debug", "fork_demo"), &[])
            .stdout,
        "total=640\n"
    );

    h.clear_run_log();
    let rb = h.run_cargo_hstn(&b, &target_b, &["build"], &envs);
    assert!(rb.success, "checkout B failed: {}", rb.stderr);
    let rstock = h.run_cargo_stock(&b, &target_stock, &["build"], &[("CARGO_INCREMENTAL", "1")]);
    assert!(rstock.success, "stock B failed: {}", rstock.stderr);

    assert_eq!(
        h.run_exe(&exe_path(&target_b, "debug", "fork_demo"), &[])
            .stdout,
        h.run_exe(&exe_path(&target_stock, "debug", "fork_demo"), &[])
            .stdout
    );
    assert_eq!(
        h.run_exe(&exe_path(&target_b, "debug", "fork_demo"), &[])
            .stdout,
        "total=642\n"
    );

    let events = h.read_run_log();
    assert!(
        count_fork_hits(&events, "fork_demo") >= 1,
        "expected fork-hit for fork_demo in checkout B, got: {events:?}"
    );

    let inc_dir = target_b.join("debug").join("incremental");
    let sessions = count_committed_incremental_sessions(&inc_dir, "fork_demo");
    assert!(
        sessions <= 2,
        "expected pruned incremental sessions per unit (<=1 per crate target), got {sessions}"
    );
}

#[test]
fn repeated_incremental_edits_keep_at_most_one_committed_session_per_crate_dir() {
    let h = CompatHarness::new("session-prune");
    let proj = write_owned(&h, "wt_edit", &multi_mod_files(1));
    let target = h.root.join("target");
    let envs = [
        ("CARGO_INCREMENTAL", "1"),
        ("HSTN_VIRTUAL_WS_ROOT", "/hstn-root-ws"),
    ];

    for val in [1u64, 2, 3, 4] {
        fs::write(
            proj.join("src/m4.rs"),
            format!("pub fn v() -> u64 {{ {val} }}\n"),
        )
        .unwrap();
        let res = h.run_cargo_hstn(&proj, &target, &["build", "--lib"], &envs);
        assert!(res.success, "edit {val} failed: {}", res.stderr);
    }

    let inc_dir = target.join("debug").join("incremental");
    let sessions = count_committed_incremental_sessions(&inc_dir, "fork_demo");
    assert!(
        sessions <= 1,
        "expected at most 1 committed incremental session after 4 edits, got {sessions}"
    );
}

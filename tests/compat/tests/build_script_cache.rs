use std::fs;
use std::sync::{Arc, Barrier};
use std::thread;

use hstn_compat::{CompatHarness, count_script_events, exe_path};

fn shareable_bs_files(data: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "Cargo.toml",
            "[package]\nname = \"bs_share\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".into(),
        ),
        (
            "build.rs",
            "use std::fs;\nuse std::path::PathBuf;\n\
             fn main() {\n\
                 println!(\"cargo:rerun-if-changed=data.txt\");\n\
                 println!(\"cargo:rerun-if-env-changed=HSTN_BS_ENV\");\n\
                 let data = fs::read_to_string(\"data.txt\").unwrap();\n\
                 let env_tag = match std::env::var(\"HSTN_BS_ENV\") {\n\
                     Err(_) => \"unset\".to_string(),\n\
                     Ok(v) if v.is_empty() => \"empty\".to_string(),\n\
                     Ok(v) => v,\n\
                 };\n\
                 let out = PathBuf::from(std::env::var(\"OUT_DIR\").unwrap()).join(\"gen.rs\");\n\
                 fs::write(out, format!(\"pub const MSG: &str = {:?};\\n\", format!(\"{}:{env_tag}\", data.trim()))).unwrap();\n\
             }\n"
                .into(),
        ),
        ("data.txt", format!("{data}\n")),
        (
            "src/main.rs",
            "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n\
             fn main() { println!(\"{MSG}\"); }\n"
                .into(),
        ),
    ]
}

fn write_owned(h: &CompatHarness, name: &str, files: &[(&str, String)]) -> std::path::PathBuf {
    let refs: Vec<(&str, &str)> = files.iter().map(|(k, v)| (*k, v.as_str())).collect();
    h.write_project(name, &refs)
}

#[test]
fn cross_checkout_build_script_hits_cache_and_matches_stock() {
    let h = CompatHarness::new("bs-cross");
    let files = shareable_bs_files("alpha");
    let a = write_owned(&h, "wt_a", &files);
    let b = write_owned(&h, "wt_b_longer_path", &files);
    let ta = h.root.join("target-a");
    let tb = h.root.join("target-b");
    let ts = h.root.join("target-stock");

    let rs = h.run_cargo_stock(&b, &ts, &["build"], &[]);
    assert!(rs.success, "stock build failed: {}", rs.stderr);
    let stock_out = h.run_exe(&exe_path(&ts, "debug", "bs_share"), &[]).stdout;
    assert_eq!(stock_out, "alpha:unset\n");

    let ra = h.run_cargo_hstn(&a, &ta, &["build"], &[]);
    assert!(ra.success, "checkout A failed: {}", ra.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&ta, "debug", "bs_share"), &[]).stdout,
        stock_out
    );
    let ea = h.read_run_log();
    assert_eq!(
        count_script_events(&ea, "bs_share"),
        (0, 1),
        "first checkout must script-miss: {ea:?}"
    );

    h.clear_run_log();
    let rb = h.run_cargo_hstn(&b, &tb, &["build"], &[]);
    assert!(rb.success, "checkout B failed: {}", rb.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&tb, "debug", "bs_share"), &[]).stdout,
        stock_out
    );
    let eb = h.read_run_log();
    assert_eq!(
        count_script_events(&eb, "bs_share"),
        (1, 0),
        "second checkout must script-hit: {eb:?}"
    );
}

#[test]
fn build_script_rerun_if_changed_and_env_mutations_invalidate_replay() {
    let h = CompatHarness::new("bs-mut");
    let proj = write_owned(&h, "mut", &shareable_bs_files("v1"));
    let target = h.root.join("target");

    let r1 = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(r1.success, "{}", r1.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "bs_share"), &[])
            .stdout,
        "v1:unset\n"
    );

    fs::remove_dir_all(&target).unwrap();
    h.clear_run_log();
    let r2 = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(r2.success, "{}", r2.stderr);
    assert_eq!(count_script_events(&h.read_run_log(), "bs_share"), (1, 0));

    fs::write(proj.join("data.txt"), "v2\n").unwrap();
    fs::remove_dir_all(&target).unwrap();
    h.clear_run_log();
    let r3 = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(r3.success, "{}", r3.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "bs_share"), &[])
            .stdout,
        "v2:unset\n"
    );
    assert_eq!(
        count_script_events(&h.read_run_log(), "bs_share"),
        (0, 1),
        "changed data.txt must invalidate script cache"
    );

    fs::remove_dir_all(&target).unwrap();
    h.clear_run_log();
    let r4 = h.run_cargo_hstn(&proj, &target, &["build"], &[("HSTN_BS_ENV", "env-a")]);
    assert!(r4.success, "{}", r4.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "bs_share"), &[])
            .stdout,
        "v2:env-a\n"
    );
    assert_eq!(
        count_script_events(&h.read_run_log(), "bs_share"),
        (0, 1),
        "changed rerun-if-env-changed var must invalidate script cache"
    );

    fs::remove_dir_all(&target).unwrap();
    h.clear_run_log();
    let r5 = h.run_cargo_hstn(&proj, &target, &["build"], &[("HSTN_BS_ENV", "")]);
    assert!(r5.success, "{}", r5.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "bs_share"), &[])
            .stdout,
        "v2:empty\n"
    );
    assert_eq!(
        count_script_events(&h.read_run_log(), "bs_share"),
        (0, 1),
        "empty env must not hit valued or unset script cache entry"
    );
}

#[test]
fn build_script_baking_target_path_is_never_poisoned_across_checkouts() {
    let h = CompatHarness::new("bs-taint");
    let files = &[
        (
            "Cargo.toml",
            "[package]\nname = \"bs_taint\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "build.rs",
            "use std::fs;\nuse std::path::PathBuf;\n\
             fn main() {\n\
                 let out_dir = std::env::var(\"OUT_DIR\").unwrap();\n\
                 let out = PathBuf::from(&out_dir).join(\"gen.rs\");\n\
                 fs::write(out, format!(\"pub const BAKED: &str = {:?};\\n\", out_dir)).unwrap();\n\
             }\n",
        ),
        (
            "src/main.rs",
            "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n\
             fn main() { println!(\"{BAKED}\"); }\n",
        ),
    ];

    let a = h.write_project("a", files);
    let b = h.write_project("b_other", files);
    let ta = h.root.join("target-a");
    let tb = h.root.join("target-b");

    let ra = h.run_cargo_hstn(&a, &ta, &["build"], &[]);
    assert!(ra.success, "{}", ra.stderr);
    let out_a = h.run_exe(&exe_path(&ta, "debug", "bs_taint"), &[]).stdout;
    assert!(out_a.contains("target-a"), "unexpected A output: {out_a}");

    let rb = h.run_cargo_hstn(&b, &tb, &["build"], &[]);
    assert!(rb.success, "{}", rb.stderr);
    let out_b = h.run_exe(&exe_path(&tb, "debug", "bs_taint"), &[]).stdout;
    assert!(
        out_b.contains("target-b") && !out_b.contains("target-a"),
        "target-tainted build script output leaked across checkouts: {out_b}"
    );
}

#[test]
fn five_concurrent_worktrees_singleflight_build_script_once() {
    let h = Arc::new(CompatHarness::new("bs-singleflight-5"));
    let files = shareable_bs_files("sf");

    let mut checkouts = Vec::new();
    for i in 0..5 {
        let dir = write_owned(&h, &format!("wt-{i}"), &files);
        let target = h.root.join(format!("target-{i}"));
        checkouts.push((dir, target));
    }

    let barrier = Arc::new(Barrier::new(5));
    let mut handles = Vec::new();
    for (dir, target) in checkouts.clone() {
        let h = Arc::clone(&h);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            let res = h.run_cargo_hstn(&dir, &target, &["build"], &[]);
            assert!(res.success, "concurrent build failed: {}", res.stderr);
            h.run_exe(&exe_path(&target, "debug", "bs_share"), &[])
                .stdout
        }));
    }

    let outputs: Vec<String> = handles.into_iter().map(|t| t.join().unwrap()).collect();
    for out in &outputs {
        assert_eq!(out, "sf:unset\n");
    }

    let events = h.read_run_log();
    assert_eq!(
        count_script_events(&events, "bs_share"),
        (4, 1),
        "expected exact singleflight (4 script-hits, 1 script-miss) across 5 worktrees, got: {events:?}"
    );
}

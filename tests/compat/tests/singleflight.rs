use std::sync::{Arc, Barrier};
use std::thread;

use hstn_compat::{CompatHarness, count_events, exe_path};

#[test]
fn five_concurrent_identical_misses_compile_once_and_replay_four() {
    let h = Arc::new(CompatHarness::new("singleflight-5"));
    let files = &[
        (
            "Cargo.toml",
            "[package]\nname = \"sf_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/lib.rs",
            "pub fn compute(n: u64) -> u64 { (0..n).fold(1u64, |a, b| a.wrapping_mul(b.wrapping_add(3))) }\n",
        ),
        (
            "src/main.rs",
            "fn main() { println!(\"sf={}\", sf_demo::compute(10)); }\n",
        ),
    ];

    let mut checkouts = Vec::new();
    for i in 0..5 {
        let dir = h.write_project(&format!("wt-{i}"), files);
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
            let res = h.run_cargo_hstn(&dir, &target, &["build", "--lib"], &[]);
            assert!(res.success, "concurrent lib build failed: {}", res.stderr);
        }));
    }
    for t in handles {
        t.join().unwrap();
    }

    let events = h.read_run_log();
    let (hits, misses, _) = count_events(&events, "sf_demo");
    assert_eq!(
        (hits, misses),
        (4, 1),
        "expected exact singleflight (4 hits, 1 miss) across 5 concurrent lib builds, got: {events:?}"
    );

    let mut outputs = Vec::new();
    for (dir, target) in &checkouts {
        let bin_res = h.run_cargo_hstn(dir, target, &["build"], &[]);
        assert!(bin_res.success, "bin build failed: {}", bin_res.stderr);
        outputs.push(h.run_exe(&exe_path(target, "debug", "sf_demo"), &[]).stdout);
    }
    for out in &outputs {
        assert_eq!(out, &outputs[0]);
        assert!(out.starts_with("sf="), "unexpected output: {out}");
    }
}

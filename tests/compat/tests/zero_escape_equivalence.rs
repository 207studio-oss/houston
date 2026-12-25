use std::fs;

use hstn_compat::{
    CompatHarness, RunEvent, assert_observational_equivalence, count_events, exe_path,
    extract_error_codes,
};

#[test]
fn direct_driver_probes_stdin_and_response_files_match_stock_without_rustc_on_path() {
    let h = CompatHarness::new("probes-stdin");
    let work = h.write_project("work", &[]);

    for probe_args in [
        vec!["-vV"],
        vec!["--version"],
        vec!["--print", "cfg"],
        vec!["--print", "target-libdir"],
        vec![
            "--print",
            "file-names",
            "--crate-name",
            "probe",
            "--crate-type",
            "lib",
            "-",
        ],
    ] {
        let stock = h.run_rustc_stock(&work, &probe_args, &[], None);
        let hstn = h.run_rustc_hstn(&work, &probe_args, &[], None);
        assert!(stock.success, "stock probe failed: {}", stock.stderr);
        assert_observational_equivalence(&stock, &hstn, &[]);
    }

    let events = h.read_run_log();
    assert!(
        events.iter().any(|e| matches!(e, RunEvent::Probe)),
        "expected probe events in run log, got: {events:?}"
    );

    let stock_out = work.join("stdin_stock");
    let hstn_out = work.join("stdin_hstn");
    let src = b"fn main() { println!(\"from-stdin=42\"); }\n";
    let stock_compile = h.run_rustc_stock(
        &work,
        &[
            "--crate-name",
            "stdin_demo",
            "-o",
            stock_out.to_str().unwrap(),
            "-",
        ],
        &[],
        Some(src),
    );
    let hstn_compile = h.run_rustc_hstn(
        &work,
        &[
            "--crate-name",
            "stdin_demo",
            "-o",
            hstn_out.to_str().unwrap(),
            "-",
        ],
        &[],
        Some(src),
    );
    assert!(stock_compile.success, "{}", stock_compile.stderr);
    assert!(hstn_compile.success, "{}", hstn_compile.stderr);
    assert_eq!(
        h.run_exe(&stock_out, &[]).stdout,
        h.run_exe(&hstn_out, &[]).stdout
    );

    let rsp_src = work.join("rsp_main.rs");
    fs::write(&rsp_src, "fn main() { println!(\"from-rsp=99\"); }\n").unwrap();
    let rsp_bin = work.join("rsp_hstn");
    let rsp_file = work.join("args.rsp");
    fs::write(
        &rsp_file,
        format!(
            "--crate-name\nrsp_demo\n-o\n{}\n{}\n",
            rsp_bin.display(),
            rsp_src.display()
        ),
    )
    .unwrap();
    let rsp_arg = format!("@{}", rsp_file.display());
    let rsp_res = h.run_rustc_hstn(&work, &[&rsp_arg], &[], None);
    assert!(
        rsp_res.success,
        "response file compile failed: {}",
        rsp_res.stderr
    );
    assert_eq!(h.run_exe(&rsp_bin, &[]).stdout, "from-rsp=99\n");
}

#[test]
fn workspace_lib_bin_and_tests_match_stock_with_zero_escape() {
    let h = CompatHarness::new("ws-equiv");
    let proj = h.write_project(
        "ws",
        &[
            (
                "Cargo.toml",
                "[workspace]\nresolver = \"2\"\nmembers = [\"calc\", \"app\"]\n",
            ),
            (
                "calc/Cargo.toml",
                "[package]\nname = \"calc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "calc/src/lib.rs",
                "pub fn add(a: i32, b: i32) -> i32 { a + b }\n\
                 pub fn must_positive(x: i32) -> i32 { assert!(x > 0, \"non-positive\"); x }\n\
                 #[cfg(test)]\n\
                 mod tests {\n\
                     use super::*;\n\
                     #[test]\n\
                     fn adds() { assert_eq!(add(20, 22), 42); }\n\
                     #[test]\n\
                     #[should_panic(expected = \"non-positive\")]\n\
                     fn panics_on_zero() { must_positive(0); }\n\
                 }\n",
            ),
            (
                "app/Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                 [dependencies]\ncalc = { path = \"../calc\" }\n",
            ),
            (
                "app/src/main.rs",
                "fn main() { println!(\"sum={}\", calc::add(19, 23)); }\n",
            ),
        ],
    );

    let stock_target = h.root.join("target-stock");
    let hstn_target = h.root.join("target-hstn");

    let stock_build = h.run_cargo_stock(&proj, &stock_target, &["build"], &[]);
    let hstn_build = h.run_cargo_hstn(&proj, &hstn_target, &["build"], &[]);
    assert!(stock_build.success, "{}", stock_build.stderr);
    assert!(hstn_build.success, "{}", hstn_build.stderr);

    let stock_run = h.run_exe(&exe_path(&stock_target, "debug", "app"), &[]);
    let hstn_run = h.run_exe(&exe_path(&hstn_target, "debug", "app"), &[]);
    assert_eq!(stock_run.stdout, "sum=42\n");
    assert_eq!(stock_run.stdout, hstn_run.stdout);
    assert_eq!(stock_run.status_code, hstn_run.status_code);

    let stock_test = h.run_cargo_stock(
        &proj,
        &stock_target,
        &["test", "--lib", "--bins", "--tests", "--", "--nocapture"],
        &[],
    );
    let hstn_test = h.run_cargo_hstn(
        &proj,
        &hstn_target,
        &["test", "--lib", "--bins", "--tests", "--", "--nocapture"],
        &[],
    );
    assert!(stock_test.success, "{}", stock_test.stderr);
    assert!(hstn_test.success, "{}", hstn_test.stderr);
    assert!(hstn_test.stdout.contains("2 passed; 0 failed"));
}

#[test]
fn build_script_out_dir_project_matches_stock_and_rebuilds_on_input_change() {
    let h = CompatHarness::new("build-script");
    let proj = h.write_project(
        "bs",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"bs_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "build.rs",
                "use std::fs;\nuse std::path::PathBuf;\n\
                 fn main() {\n\
                     println!(\"cargo:rerun-if-changed=data.txt\");\n\
                     let data = fs::read_to_string(\"data.txt\").unwrap();\n\
                     let out = PathBuf::from(std::env::var(\"OUT_DIR\").unwrap()).join(\"gen.rs\");\n\
                     fs::write(out, format!(\"pub const MSG: &str = {:?};\\n\", data.trim())).unwrap();\n\
                 }\n",
            ),
            ("data.txt", "alpha-1\n"),
            (
                "src/main.rs",
                "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n\
                 fn main() { println!(\"msg={MSG}\"); }\n",
            ),
        ],
    );

    let stock_target = h.root.join("target-stock");
    let hstn_target = h.root.join("target-hstn");

    let stock = h.run_cargo_stock(&proj, &stock_target, &["build"], &[]);
    let hstn = h.run_cargo_hstn(&proj, &hstn_target, &["build"], &[]);
    assert!(stock.success, "{}", stock.stderr);
    assert!(hstn.success, "{}", hstn.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&stock_target, "debug", "bs_app"), &[])
            .stdout,
        h.run_exe(&exe_path(&hstn_target, "debug", "bs_app"), &[])
            .stdout
    );

    fs::write(proj.join("data.txt"), "beta-2\n").unwrap();
    let hstn2 = h.run_cargo_hstn(&proj, &hstn_target, &["build"], &[]);
    assert!(hstn2.success, "{}", hstn2.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&hstn_target, "debug", "bs_app"), &[])
            .stdout,
        "msg=beta-2\n"
    );
}

#[test]
fn no_reuse_mode_runs_in_process_driver_with_zero_hits_and_zero_fallback() {
    let h = CompatHarness::new("no-reuse");
    let proj = h.write_project(
        "nr",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"nr_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/main.rs", "fn main() { println!(\"no-reuse-ok\"); }\n"),
        ],
    );
    let target = h.root.join("target");

    let r1 = h.run_cargo_hstn(&proj, &target, &["build"], &[("HSTN_NO_REUSE", "1")]);
    assert!(r1.success, "{}", r1.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "nr_app"), &[]).stdout,
        "no-reuse-ok\n"
    );
    let events = h.read_run_log();
    let (hits, misses, privates) = count_events(&events, "nr_app");
    assert_eq!((hits, misses), (0, 0), "events: {events:?}");
    assert!(privates >= 1, "expected private event, got: {events:?}");
}

#[test]
fn zero_retry_compile_error_matches_stock_and_is_never_published() {
    let h = CompatHarness::new("zero-retry-err");
    let proj = h.write_project(
        "bad",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"bad_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/lib.rs", "pub fn broken() -> u32 { \"not-a-u32\" }\n"),
        ],
    );
    let stock_target = h.root.join("target-stock");
    let hstn_target = h.root.join("target-hstn");

    let stock = h.run_cargo_stock(&proj, &stock_target, &["check"], &[]);
    let hstn1 = h.run_cargo_hstn(&proj, &hstn_target, &["check"], &[]);
    assert!(!stock.success);
    assert!(!hstn1.success);
    assert_eq!(stock.status_code, hstn1.status_code);
    assert_eq!(extract_error_codes(&stock.stderr), vec!["E0308"]);
    assert_eq!(extract_error_codes(&hstn1.stderr), vec!["E0308"]);

    h.clear_run_log();
    let hstn2 = h.run_cargo_hstn(&proj, &hstn_target, &["check"], &[]);
    assert!(!hstn2.success);
    assert_eq!(extract_error_codes(&hstn2.stderr), vec!["E0308"]);
    let events = h.read_run_log();
    let (hits, misses, _) = count_events(&events, "bad_lib");
    assert_eq!(
        (hits, misses),
        (0, 0),
        "errors must never be cached or replayed: {events:?}"
    );
}

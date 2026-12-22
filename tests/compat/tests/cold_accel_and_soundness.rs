use std::fs;
use std::process::Command;

use hstn_compat::{CompatHarness, count_events, count_script_events, exe_path};

#[test]
fn build_script_num_jobs_change_invalidates_replay() {
    let h = CompatHarness::new("cold-num-jobs");
    let files = &[
        (
            "Cargo.toml",
            "[package]\nname = \"nj_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "build.rs",
            "use std::fs;\nuse std::path::PathBuf;\n\
             fn main() {\n\
                 let nj = std::env::var(\"NUM_JOBS\").unwrap_or_default();\n\
                 let out = PathBuf::from(std::env::var(\"OUT_DIR\").unwrap()).join(\"gen.rs\");\n\
                 fs::write(out, format!(\"pub const NJ: &str = {:?};\\n\", nj)).unwrap();\n\
             }\n",
        ),
        (
            "src/main.rs",
            "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n\
             fn main() { println!(\"jobs={NJ}\"); }\n",
        ),
    ];

    let proj = h.write_project("p", files);
    let t1 = h.root.join("t1");
    let t2 = h.root.join("t2");

    let r1 = h.run_cargo_hstn(&proj, &t1, &["build", "-j", "2"], &[]);
    assert!(r1.success, "{}", r1.stderr);
    assert_eq!(h.run_exe(&exe_path(&t1, "debug", "nj_demo"), &[]).stdout, "jobs=2\n");

    h.clear_run_log();
    let r2 = h.run_cargo_hstn(&proj, &t2, &["build", "-j", "4"], &[]);
    assert!(r2.success, "{}", r2.stderr);
    assert_eq!(h.run_exe(&exe_path(&t2, "debug", "nj_demo"), &[]).stdout, "jobs=4\n");
    assert_eq!(
        count_script_events(&h.read_run_log(), "nj_demo"),
        (0, 1),
        "changing NUM_JOBS must invalidate build script cache"
    );
}

#[test]
fn native_static_bundle_mutation_invalidates_rlib_and_bin_replay() {
    let h = CompatHarness::new("cold-native-static");
    let native_dir = h.root.join("native");
    fs::create_dir_all(&native_dir).unwrap();
    let lib_src = native_dir.join("clib.rs");

    let build_static = |val: i32| {
        fs::write(
            &lib_src,
            format!("#[unsafe(no_mangle)] pub extern \"C\" fn hstn_native_val() -> i32 {{ {val} }}\n"),
        )
        .unwrap();
        let out_name = if cfg!(windows) {
            "mybuf.lib"
        } else {
            "libmybuf.a"
        };
        let status = Command::new(&h.bins.stock_rustc)
            .args(["--edition=2024", "--crate-type=staticlib", "-o"])
            .arg(native_dir.join(out_name))
            .arg(&lib_src)
            .status()
            .unwrap();
        assert!(status.success(), "failed to build native staticlib fixture");
    };

    build_static(11);
    let native_str = native_dir.to_str().unwrap().replace('\\', "\\\\");
    let files = [
        (
            "Cargo.toml",
            "[package]\nname = \"nat_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".to_string(),
        ),
        (
            "build.rs",
            format!(
                "fn main() {{\n\
                     println!(\"cargo:rustc-link-search=native={native_str}\");\n\
                     println!(\"cargo:rustc-link-lib=static=mybuf\");\n\
                 }}\n"
            ),
        ),
        (
            "src/lib.rs",
            "extern \"C\" { fn hstn_native_val() -> i32; }\n\
             pub fn get_val() -> i32 { unsafe { hstn_native_val() } }\n"
                .to_string(),
        ),
        (
            "src/main.rs",
            "fn main() { println!(\"val={}\", nat_app::get_val()); }\n".to_string(),
        ),
    ];
    let refs: Vec<(&str, &str)> = files.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let a = h.write_project("a", &refs);
    let b = h.write_project("b_other", &refs);
    let ta = h.root.join("ta");
    let tb = h.root.join("tb");

    let ra = h.run_cargo_hstn(&a, &ta, &["build"], &[]);
    assert!(ra.success, "{}", ra.stderr);
    assert_eq!(h.run_exe(&exe_path(&ta, "debug", "nat_app"), &[]).stdout, "val=11\n");

    std::thread::sleep(std::time::Duration::from_millis(5));
    build_static(22);

    let rb = h.run_cargo_hstn(&b, &tb, &["build"], &[]);
    assert!(rb.success, "{}", rb.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&tb, "debug", "nat_app"), &[]).stdout,
        "val=22\n",
        "mutated native static archive must invalidate CAS replay"
    );
}

#[test]
fn tail_threads_boost_matches_stock_and_reuses_across_checkouts() {
    let h = CompatHarness::new("cold-tail-threads");
    let files = &[
        (
            "Cargo.toml",
            "[package]\nname = \"tail_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[profile.dev]\ndebug = 0\n",
        ),
        ("src/a.rs", "pub fn f(x: u64) -> u64 { x.wrapping_mul(3).wrapping_add(7) }\n"),
        ("src/b.rs", "pub fn g(x: u64) -> u64 { crate::a::f(x) ^ 0x55 }\n"),
        (
            "src/main.rs",
            "mod a;\nmod b;\nfn main() { println!(\"{}\", b::g(19)); }\n",
        ),
    ];

    let a = h.write_project("wt_a", files);
    let b = h.write_project("wt_b_longer", files);
    let ta = h.root.join("ta");
    let tb = h.root.join("tb");
    let ts = h.root.join("ts");

    let rs = h.run_cargo_stock(&a, &ts, &["build"], &[]);
    assert!(rs.success, "{}", rs.stderr);
    let want = h.run_exe(&exe_path(&ts, "debug", "tail_demo"), &[]).stdout;

    let ra = h.run_cargo_hstn(&a, &ta, &["build"], &[("HSTN_TAIL_THREADS", "4")]);
    assert!(ra.success, "{}", ra.stderr);
    assert_eq!(h.run_exe(&exe_path(&ta, "debug", "tail_demo"), &[]).stdout, want);

    h.clear_run_log();
    let rb = h.run_cargo_hstn(&b, &tb, &["build"], &[("HSTN_TAIL_THREADS", "1")]);
    assert!(rb.success, "{}", rb.stderr);
    assert_eq!(h.run_exe(&exe_path(&tb, "debug", "tail_demo"), &[]).stdout, want);
    assert_eq!(count_events(&h.read_run_log(), "tail_demo"), (1, 0, 0));

    let verify = h.run_hstn_cli(&a, &["verify"], &[]);
    assert!(verify.success, "{}", verify.stderr);
}

#[cfg(unix)]
#[test]
fn linker_replacement_and_path_selection_change_invalidate_replay() {
    use std::os::unix::fs::PermissionsExt;

    let h = CompatHarness::new("cold-linker-inv");
    let files = &[
        (
            "Cargo.toml",
            "[package]\nname = \"ld_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[profile.dev]\ndebug = 0\n",
        ),
        ("src/main.rs", "fn main() { println!(\"linked-ok\"); }\n"),
    ];
    let proj = h.write_project("p", files);
    let ld_dir = h.root.join("ld-bin");
    fs::create_dir_all(&ld_dir).unwrap();
    let my_ld = ld_dir.join("my-cc");
    fs::write(&my_ld, "#!/bin/sh\nexec /usr/bin/cc \"$@\"\n").unwrap();
    fs::set_permissions(&my_ld, fs::Permissions::from_mode(0o755)).unwrap();

    let rustflags = format!("-C linker={}", my_ld.display());
    let t1 = h.root.join("t1");
    let r1 = h.run_cargo_hstn(&proj, &t1, &["build"], &[("RUSTFLAGS", &rustflags)]);
    assert!(r1.success, "{}", r1.stderr);
    assert_eq!(h.run_exe(&exe_path(&t1, "debug", "ld_demo"), &[]).stdout, "linked-ok\n");

    std::thread::sleep(std::time::Duration::from_millis(5));
    fs::write(&my_ld, "#!/bin/sh\necho 'replaced-linker-v2' >&2\nexit 42\n").unwrap();
    fs::set_permissions(&my_ld, fs::Permissions::from_mode(0o755)).unwrap();

    let t2 = h.root.join("t2");
    let r2 = h.run_cargo_hstn(&proj, &t2, &["build"], &[("RUSTFLAGS", &rustflags)]);
    assert!(!r2.success, "replaced linker at same path must not stale-replay");
    assert!(
        r2.stderr.contains("replaced-linker-v2"),
        "expected replaced linker stderr, got: {}",
        r2.stderr
    );

    let d1 = h.root.join("path-d1");
    let d2 = h.root.join("path-d2");
    let marker = h.root.join("cc-marker.log");
    fs::create_dir_all(&d1).unwrap();
    fs::create_dir_all(&d2).unwrap();
    fs::write(
        d1.join("cc"),
        format!("#!/bin/sh\necho d1 >> \"{}\"\nexec /usr/bin/cc \"$@\"\n", marker.display()),
    )
    .unwrap();
    fs::set_permissions(d1.join("cc"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        d2.join("cc"),
        format!("#!/bin/sh\necho d2 >> \"{}\"\nexec /usr/bin/cc \"$@\"\n", marker.display()),
    )
    .unwrap();
    fs::set_permissions(d2.join("cc"), fs::Permissions::from_mode(0o755)).unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let path1 = format!("{}:{orig_path}", d1.display());
    let path2 = format!("{}:{orig_path}", d2.display());

    let tp1 = h.root.join("tp1");
    let rp1 = h.run_cargo_hstn(&proj, &tp1, &["build"], &[("PATH", &path1)]);
    assert!(rp1.success, "{}", rp1.stderr);
    assert!(fs::read_to_string(&marker).unwrap().contains("d1"));

    let tp2 = h.root.join("tp2");
    let rp2 = h.run_cargo_hstn(&proj, &tp2, &["build"], &[("PATH", &path2)]);
    assert!(rp2.success, "{}", rp2.stderr);
    let m2 = fs::read_to_string(&marker).unwrap();
    assert!(m2.contains("d2"), "PATH linker switch must run d2/cc: {m2}");

    let tp3 = h.root.join("tp3");
    let rp3 = h.run_cargo_hstn(&proj, &tp3, &["build"], &[("PATH", &path2)]);
    assert!(rp3.success, "{}", rp3.stderr);
    assert_eq!(
        fs::read_to_string(&marker).unwrap().matches("d2").count(),
        1,
        "unchanged d2 PATH must hit CAS without re-running linker"
    );
}

#[test]
fn opt_in_cranelift_backend_isolates_cache_from_llvm() {
    let h = CompatHarness::new("cold-cranelift");
    let probe = Command::new(&h.bins.stock_rustc)
        .args(["-Z", "codegen-backend=cranelift", "--print", "cfg"])
        .output()
        .unwrap();
    if !probe.status.success() {
        return;
    }

    let files = &[
        (
            "Cargo.toml",
            "[package]\nname = \"clif_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("src/main.rs", "fn main() { println!(\"clif-demo-ok\"); }\n"),
    ];
    let proj = h.write_project("p", files);
    let t_clif = h.root.join("t-clif");
    let t_llvm = h.root.join("t-llvm");

    let cargo_bin = h
        .bins
        .stock_rustc
        .with_file_name(format!("cargo{}", std::env::consts::EXE_SUFFIX));

    let run_clif = Command::new(&h.bins.hstn)
        .args(["cargo", "--backend=cranelift", "build", "--target-dir"])
        .arg(&t_clif)
        .current_dir(&proj)
        .env("HSTN_HOME", &h.hstn_home)
        .env("HSTN_CARGO", &cargo_bin)
        .env("HSTN_RUSTC", &h.bins.hstn_rustc)
        .env("HSTN_RUN_LOG", &h.run_log)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        run_clif.status.success(),
        "cranelift build failed: {}",
        String::from_utf8_lossy(&run_clif.stderr)
    );
    assert_eq!(
        h.run_exe(&exe_path(&t_clif, "debug", "clif_demo"), &[]).stdout,
        "clif-demo-ok\n"
    );

    h.clear_run_log();
    let run_llvm = Command::new(&h.bins.hstn)
        .args(["cargo", "--backend=llvm", "build", "--target-dir"])
        .arg(&t_llvm)
        .current_dir(&proj)
        .env("HSTN_HOME", &h.hstn_home)
        .env("HSTN_CARGO", &cargo_bin)
        .env("HSTN_RUSTC", &h.bins.hstn_rustc)
        .env("HSTN_RUN_LOG", &h.run_log)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        run_llvm.status.success(),
        "llvm build failed: {}",
        String::from_utf8_lossy(&run_llvm.stderr)
    );
    assert_eq!(
        count_events(&h.read_run_log(), "clif_demo"),
        (0, 1, 0),
        "llvm build must not replay cranelift cache entry"
    );

    let verify = h.run_hstn_cli(&proj, &["verify"], &[]);
    assert!(verify.success, "{}", verify.stderr);
}

#[test]
fn fast_linker_links_and_reuses_cleanly() {
    let h = CompatHarness::new("cold-fast-linker");
    let files = &[
        (
            "Cargo.toml",
            "[package]\nname = \"fl_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[profile.dev]\ndebug = 0\n",
        ),
        ("src/main.rs", "fn main() { println!(\"fast-linker-ok\"); }\n"),
    ];
    let a = h.write_project("a", files);
    let b = h.write_project("b", files);
    let ta = h.root.join("ta");
    let tb = h.root.join("tb");

    let ra = h.run_cargo_hstn(&a, &ta, &["build"], &[("HSTN_FAST_LINKER", "1")]);
    assert!(ra.success, "fast-linker cold build failed: {}", ra.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&ta, "debug", "fl_demo"), &[]).stdout,
        "fast-linker-ok\n"
    );

    h.clear_run_log();
    let rb = h.run_cargo_hstn(&b, &tb, &["build"], &[("HSTN_FAST_LINKER", "1")]);
    assert!(rb.success, "fast-linker warm build failed: {}", rb.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&tb, "debug", "fl_demo"), &[]).stdout,
        "fast-linker-ok\n"
    );
    assert_eq!(count_events(&h.read_run_log(), "fl_demo"), (1, 0, 0));
}

#[test]
fn long_command_line_spills_via_args_file_cleanly() {
    let h = CompatHarness::new("cold-long-cmdline");
    let files = &[
        (
            "Cargo.toml",
            "[package]\nname = \"long_cli_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[profile.dev]\ndebug = 0\n",
        ),
        (
            "src/main.rs",
            "#[cfg(hstn_long_tail)]\nfn main() { println!(\"long-cli-ok\"); }\n",
        ),
    ];
    let a = h.write_project("a", files);
    let b = h.write_project("b", files);
    let ta = h.root.join("ta");
    let tb = h.root.join("tb");

    let mut rustflags = String::new();
    for i in 0..350 {
        rustflags.push_str(&format!("--cfg hstn_padding_flag_long_identifier_{i:04} "));
    }
    rustflags.push_str("--cfg hstn_long_tail");
    assert!(rustflags.len() > 12 * 1024);

    let ra = h.run_cargo_hstn(&a, &ta, &["build"], &[("RUSTFLAGS", &rustflags)]);
    assert!(ra.success, "long-cmdline cold build failed: {}", ra.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&ta, "debug", "long_cli_demo"), &[]).stdout,
        "long-cli-ok\n"
    );

    h.clear_run_log();
    let rb = h.run_cargo_hstn(&b, &tb, &["build"], &[("RUSTFLAGS", &rustflags)]);
    assert!(rb.success, "long-cmdline warm build failed: {}", rb.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&tb, "debug", "long_cli_demo"), &[]).stdout,
        "long-cli-ok\n"
    );
    assert_eq!(count_events(&h.read_run_log(), "long_cli_demo"), (1, 0, 0));
}

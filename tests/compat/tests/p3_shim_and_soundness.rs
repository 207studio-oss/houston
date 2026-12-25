use std::env::consts::EXE_SUFFIX;
use std::fs;
use std::path::Path;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::Command;

use hstn_compat::{CompatHarness, assert_observational_equivalence, count_events, exe_path};

fn linked_libraries_text(bin: &Path) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("otool").args(["-L"]).arg(bin).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }
    #[cfg(target_os = "linux")]
    {
        let out = Command::new("ldd").arg(bin).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = bin;
        None
    }
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn hstn_rustc_shim_has_no_librustc_driver_linkage_and_locates_sibling_driver() {
    let h = CompatHarness::new("p3-shim-linkage");
    let shim = &h.bins.hstn_rustc;

    let sibling = shim
        .parent()
        .expect("hstn-rustc must have parent dir")
        .join(format!("hstn-rustc-driver{EXE_SUFFIX}"));
    assert!(
        sibling.is_file(),
        "expected sibling driver next to shim at {}",
        sibling.display()
    );

    let linked = linked_libraries_text(shim);
    #[cfg(target_os = "macos")]
    assert!(linked.is_some(), "otool -L failed");
    if let Some(libs) = linked {
        assert!(
            !libs.contains("rustc_driver"),
            "pure-Rust hstn-rustc shim must not link librustc_driver:\n{libs}"
        );
    }
    let raw = fs::read(shim).unwrap();
    let import: &[u8] = if cfg!(target_os = "macos") {
        b"@rpath/librustc_driver"
    } else {
        b"rustc_driver"
    };
    assert!(
        !contains_subslice(&raw, import),
        "pure-Rust hstn-rustc shim binary must not import rustc_driver"
    );

    let proj = h.write_project(
        "shim_ok",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"shim_ok\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/main.rs", "fn main() { println!(\"shim-ok\"); }\n"),
        ],
    );
    let target = h.root.join("target");
    let res = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(
        res.success,
        "shim build failed without stock rustc on PATH: {}",
        res.stderr
    );
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "shim_ok"), &[])
            .stdout,
        "shim-ok\n"
    );
}

#[test]
fn probe_cache_matches_stock_byte_for_byte_across_repeated_calls() {
    let h = CompatHarness::new("p3-probe-cache");
    let work = h.write_project("work", &[]);

    let probes: &[&[&str]] = &[
        &["-vV"],
        &["--version"],
        &["--print", "cfg"],
        &["--print", "target-libdir"],
        &[
            "--print",
            "file-names",
            "--crate-name",
            "probe",
            "--crate-type",
            "lib",
            "-",
        ],
    ];

    for probe_args in probes {
        let stock = h.run_rustc_stock(&work, probe_args, &[], None);
        assert!(stock.success, "stock probe failed: {}", stock.stderr);

        let first = h.run_rustc_hstn(&work, probe_args, &[], None);
        assert_observational_equivalence(&stock, &first, &[]);
        assert_eq!(
            stock.stdout, first.stdout,
            "1st probe stdout mismatch for {probe_args:?}"
        );
        assert_eq!(
            stock.stderr, first.stderr,
            "1st probe stderr mismatch for {probe_args:?}"
        );

        let second = h.run_rustc_hstn(&work, probe_args, &[], None);
        assert_observational_equivalence(&stock, &second, &[]);
        assert_eq!(
            stock.stdout, second.stdout,
            "cached 2nd probe stdout mismatch for {probe_args:?}"
        );
        assert_eq!(
            stock.stderr, second.stderr,
            "cached 2nd probe stderr mismatch for {probe_args:?}"
        );
    }
}

fn transitive_workspace(leaf_val: u64) -> Vec<(&'static str, String)> {
    vec![
        (
            "Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = [\"leaf\", \"mid\", \"app\"]\n".into(),
        ),
        (
            "leaf/Cargo.toml",
            "[package]\nname = \"leaf\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".into(),
        ),
        (
            "leaf/src/lib.rs",
            format!("#[inline(never)]\npub fn value() -> u64 {{ {leaf_val} }}\n"),
        ),
        (
            "mid/Cargo.toml",
            "[package]\nname = \"mid\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\nleaf = { path = \"../leaf\" }\n"
                .into(),
        ),
        (
            "mid/src/lib.rs",
            "#[inline(never)]\npub fn compute() -> u64 { leaf::value() + 1 }\n".into(),
        ),
        (
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\nmid = { path = \"../mid\" }\n"
                .into(),
        ),
        (
            "app/src/main.rs",
            "fn main() { println!(\"val={}\", mid::compute()); }\n".into(),
        ),
    ]
}

fn write_owned(h: &CompatHarness, name: &str, files: &[(&str, String)]) -> std::path::PathBuf {
    let refs: Vec<(&str, &str)> = files.iter().map(|(k, v)| (*k, v.as_str())).collect();
    h.write_project(name, &refs)
}

#[test]
fn transitive_dependency_body_mutation_never_replays_stale_app() {
    let h = CompatHarness::new("p3-transitive");
    let proj = write_owned(&h, "ws", &transitive_workspace(101));
    let target = h.root.join("target");

    let r1 = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(r1.success, "initial build failed: {}", r1.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "app"), &[]).stdout,
        "val=102\n"
    );

    fs::write(
        proj.join("leaf/src/lib.rs"),
        "#[inline(never)]\npub fn value() -> u64 { 202 }\n",
    )
    .unwrap();
    fs::remove_dir_all(&target).unwrap();
    h.clear_run_log();

    let r2 = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(r2.success, "rebuild after leaf edit failed: {}", r2.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "app"), &[]).stdout,
        "val=203\n",
        "app must reflect transitive leaf body change and never replay stale binary"
    );
}

#[test]
fn cross_checkout_transitive_reuse_and_invalidation_stay_sound() {
    let h = CompatHarness::new("p3-transitive-cross");
    let a = write_owned(&h, "ws_a", &transitive_workspace(10));
    let b = write_owned(&h, "ws_b_longer", &transitive_workspace(10));
    let ta = h.root.join("target-a");
    let tb = h.root.join("target-b");

    let ra = h.run_cargo_hstn(&a, &ta, &["build"], &[]);
    assert!(ra.success, "checkout A failed: {}", ra.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&ta, "debug", "app"), &[]).stdout,
        "val=11\n"
    );

    h.clear_run_log();
    let rb1 = h.run_cargo_hstn(&b, &tb, &["build"], &[]);
    assert!(rb1.success, "checkout B clean failed: {}", rb1.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&tb, "debug", "app"), &[]).stdout,
        "val=11\n"
    );
    let eb1 = h.read_run_log();
    assert_eq!(
        count_events(&eb1, "leaf").0,
        1,
        "pure leaf must hit CAS across checkouts: {eb1:?}"
    );
    assert_eq!(
        count_events(&eb1, "mid").0,
        1,
        "pure mid must hit CAS across checkouts: {eb1:?}"
    );

    fs::write(
        b.join("leaf/src/lib.rs"),
        "#[inline(never)]\npub fn value() -> u64 { 303 }\n",
    )
    .unwrap();
    fs::remove_dir_all(&tb).unwrap();
    h.clear_run_log();

    let rb2 = h.run_cargo_hstn(&b, &tb, &["build"], &[]);
    assert!(
        rb2.success,
        "checkout B mutated leaf failed: {}",
        rb2.stderr
    );
    assert_eq!(
        h.run_exe(&exe_path(&tb, "debug", "app"), &[]).stdout,
        "val=304\n"
    );
}

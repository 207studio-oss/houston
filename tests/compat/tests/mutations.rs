use std::fs;
use std::path::Path;

use hstn_compat::{CompatHarness, RunEvent, count_events, exe_path, extract_error_codes};

#[test]
fn source_file_mutation_invalidates_replay() {
    let h = CompatHarness::new("mut-file");
    let proj = h.write_project(
        "f",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"mut_file\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/main.rs", "fn main() { println!(\"v1\"); }\n"),
        ],
    );
    let target = h.root.join("target");

    assert!(h.run_cargo_hstn(&proj, &target, &["build"], &[]).success);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "mut_file"), &[])
            .stdout,
        "v1\n"
    );

    fs::write(
        proj.join("src/main.rs"),
        "fn main() { println!(\"v2\"); }\n",
    )
    .unwrap();
    fs::remove_dir_all(&target).unwrap();
    h.clear_run_log();

    assert!(h.run_cargo_hstn(&proj, &target, &["build"], &[]).success);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "mut_file"), &[])
            .stdout,
        "v2\n"
    );
    let e = h.read_run_log();
    let (hits, misses, _) = count_events(&e, "mut_file");
    assert_eq!((hits, misses), (0, 1), "edited file must miss: {e:?}");
}

#[test]
fn absent_module_file_appearing_invalidates_replay() {
    let h = CompatHarness::new("mut-absent");
    let proj = h.write_project(
        "m",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"mut_absent\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                "pub mod foo;\npub fn v() -> u32 { foo::VAL }\n",
            ),
            ("src/foo/mod.rs", "pub const VAL: u32 = 7;\n"),
        ],
    );
    let target = h.root.join("target");

    let r1 = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(r1.success, "{}", r1.stderr);

    fs::write(proj.join("src/foo.rs"), "pub const VAL: u32 = 99;\n").unwrap();
    fs::remove_dir_all(&target).unwrap();
    h.clear_run_log();

    let r2 = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(
        !r2.success,
        "creating src/foo.rs alongside src/foo/mod.rs must trigger E0761, not replay cached success"
    );
    assert_eq!(extract_error_codes(&r2.stderr), vec!["E0761"]);
    let e = h.read_run_log();
    assert_eq!(
        count_events(&e, "mut_absent").0,
        0,
        "must not hit CAS: {e:?}"
    );
}

#[test]
fn env_unset_vs_empty_vs_value_mutations_invalidate_replay() {
    let h = CompatHarness::new("mut-env");
    let proj = h.write_project(
        "e",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"mut_env\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/main.rs",
                "fn main() {\n\
                     match option_env!(\"HSTN_COMPAT_FLAG\") {\n\
                         None => println!(\"UNSET\"),\n\
                         Some(\"\") => println!(\"EMPTY\"),\n\
                         Some(v) => println!(\"VAL:{v}\"),\n\
                     }\n\
                 }\n",
            ),
        ],
    );
    let target = h.root.join("target");

    let r1 = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(r1.success, "{}", r1.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "mut_env"), &[])
            .stdout,
        "UNSET\n"
    );

    fs::remove_dir_all(&target).unwrap();
    h.clear_run_log();
    let r2 = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(r2.success, "{}", r2.stderr);
    assert_eq!(count_events(&h.read_run_log(), "mut_env").0, 1);

    fs::remove_dir_all(&target).unwrap();
    h.clear_run_log();
    let r3 = h.run_cargo_hstn(&proj, &target, &["build"], &[("HSTN_COMPAT_FLAG", "")]);
    assert!(r3.success, "{}", r3.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "mut_env"), &[])
            .stdout,
        "EMPTY\n"
    );
    assert_eq!(
        count_events(&h.read_run_log(), "mut_env").0,
        0,
        "empty env must not hit unset cache entry"
    );

    fs::remove_dir_all(&target).unwrap();
    h.clear_run_log();
    let r4 = h.run_cargo_hstn(&proj, &target, &["build"], &[("HSTN_COMPAT_FLAG", "v1")]);
    assert!(r4.success, "{}", r4.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "mut_env"), &[])
            .stdout,
        "VAL:v1\n"
    );
    assert_eq!(
        count_events(&h.read_run_log(), "mut_env").0,
        0,
        "valued env must not hit empty cache entry"
    );
}

fn find_first_blob(dir: &Path) -> Option<std::path::PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(found) = find_first_blob(&p) {
                return Some(found);
            }
        } else if p.is_file() {
            return Some(p);
        }
    }
    None
}

#[test]
fn corrupt_cas_blob_is_detected_by_verify_and_never_replayed() {
    let h = CompatHarness::new("mut-corrupt");
    let proj = h.write_project(
        "c",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"mut_corrupt\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/main.rs", "fn main() { println!(\"intact\"); }\n"),
        ],
    );
    let target = h.root.join("target");

    let r1 = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(r1.success, "{}", r1.stderr);

    let ok_verify = h.run_hstn_cli(&proj, &["verify"], &[]);
    assert!(
        ok_verify.success,
        "clean store must verify: {}",
        ok_verify.stderr
    );

    let blobs_dir = h.hstn_home.join("blobs");
    let blob = find_first_blob(&blobs_dir).expect("expected at least one CAS blob");
    let mut perms = fs::metadata(&blob).unwrap().permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o644);
    }
    #[cfg(not(unix))]
    {
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
    }
    fs::set_permissions(&blob, perms).unwrap();
    fs::write(&blob, b"corrupted-bytes").unwrap();

    let bad_verify = h.run_hstn_cli(&proj, &["verify"], &[]);
    assert!(
        !bad_verify.success,
        "hstn verify must fail on corrupt CAS blob"
    );

    fs::remove_dir_all(&target).unwrap();
    h.clear_run_log();
    let r2 = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(
        r2.success,
        "corrupt blob must be safely recompiled: {}",
        r2.stderr
    );
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "mut_corrupt"), &[])
            .stdout,
        "intact\n"
    );
}

#[test]
fn low_disk_guard_skips_cas_ingest_without_failing_build() {
    let h = CompatHarness::new("low-disk-guard");
    let proj = h.write_project(
        "d",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"low_disk_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/main.rs", "fn main() { println!(\"disk-safe\"); }\n"),
        ],
    );
    let target = h.root.join("target");

    let r1 = h.run_cargo_hstn(
        &proj,
        &target,
        &["build"],
        &[("HSTN_MIN_FREE_DISK", "1000000G")],
    );
    assert!(r1.success, "{}", r1.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "low_disk_demo"), &[])
            .stdout,
        "disk-safe\n"
    );
    let events = h.read_run_log();
    assert!(
        events.iter().any(|e| matches!(
            e,
            RunEvent::Private { crate_name, reason }
                if crate_name == "low_disk_demo" && reason == "low-disk"
        )),
        "expected private low-disk event: {events:?}"
    );
    let du1 = h.run_hstn_cli(&proj, &["du"], &[]);
    assert!(du1.success, "{}", du1.stderr);
    assert!(du1.stdout.contains("0 blobs"), "{}", du1.stdout);

    fs::remove_dir_all(&target).unwrap();
    h.clear_run_log();
    let r2 = h.run_cargo_hstn(&proj, &target, &["build"], &[("HSTN_MIN_FREE_DISK", "0")]);
    assert!(r2.success, "{}", r2.stderr);
    assert_eq!(count_events(&h.read_run_log(), "low_disk_demo"), (0, 1, 0));

    fs::remove_dir_all(&target).unwrap();
    h.clear_run_log();
    let r3 = h.run_cargo_hstn(&proj, &target, &["build"], &[("HSTN_MIN_FREE_DISK", "0")]);
    assert!(r3.success, "{}", r3.stderr);
    assert_eq!(count_events(&h.read_run_log(), "low_disk_demo"), (1, 0, 0));
}

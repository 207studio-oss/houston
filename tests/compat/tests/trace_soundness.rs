use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use hstn_compat::{CompatHarness, RunResult, count_events, count_script_events, exe_path};

const JSON: [&str; 2] = ["--error-format=json", "--json=artifacts"];

fn assert_ok(result: &RunResult) {
    assert!(result.success, "{}", result.stderr);
}

fn build(h: &CompatHarness, project: &Path, target: &Path, envs: &[(&str, &str)]) {
    let _ = fs::remove_dir_all(target);
    h.clear_run_log();
    assert_ok(&h.run_cargo_hstn(project, target, &["build"], envs));
}

fn rustc(h: &CompatHarness, project: &Path, args: &[&str], envs: &[(&str, &str)]) -> RunResult {
    h.clear_run_log();
    let result = h.run_rustc_hstn(project, args, envs, None);
    assert_ok(&result);
    result
}

fn output_of(h: &CompatHarness, exe: &Path) -> String {
    h.run_exe(exe, &[]).stdout
}

fn output(h: &CompatHarness, target: &Path, name: &str) -> String {
    output_of(h, &exe_path(target, "debug", name))
}

fn stock_query(h: &CompatHarness, cwd: &Path, args: &[&str]) -> String {
    let result = h.run_rustc_stock(cwd, args, &[], None);
    assert_ok(&result);
    result.stdout
}

fn host_triple(h: &CompatHarness, cwd: &Path) -> String {
    stock_query(h, cwd, &["-vV"])
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .expect("host triple")
        .to_string()
}

fn contains(path: &Path, needle: &str) -> bool {
    fs::read(path)
        .unwrap()
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

#[test]
fn staticlib_with_native_static_libs_print_recompiles_after_source_edit() {
    let h = CompatHarness::new("trace-staticlib-print");
    let source = |version: u8| {
        format!(
            "#[unsafe(no_mangle)]\npub static HSTN_MARK: [u8; 14] = *b\"hstn-marker-v{version}\";\n"
        )
    };
    let proj = h.write_owned("p", &[("src/lib.rs", source(1))]);
    let args = [
        "--edition=2024",
        "--crate-type=staticlib",
        "--crate-name=marked",
        "--print=native-static-libs",
        "--emit=link",
        "--out-dir=out",
        "src/lib.rs",
    ];
    let archive = proj.join("out").join(if cfg!(windows) {
        "marked.lib"
    } else {
        "libmarked.a"
    });

    rustc(&h, &proj, &args, &[]);
    assert!(contains(&archive, "hstn-marker-v1"));

    fs::write(proj.join("src/lib.rs"), source(2)).unwrap();
    rustc(&h, &proj, &args, &[]);
    assert!(
        contains(&archive, "hstn-marker-v2"),
        "edited staticlib must be recompiled"
    );
}

fn link_search_script(dir: &str) -> String {
    format!(
        "fn main() {{\n\
             let manifest = std::env::var(\"CARGO_MANIFEST_DIR\").unwrap();\n\
             println!(\"cargo:rustc-link-search=native={{manifest}}/{dir}\");\n\
         }}\n"
    )
}

#[test]
fn changed_archive_reaches_app_through_wrapper_and_sys_crates() {
    let h = CompatHarness::new("trace-archive-chain");
    let manifest = |name: &str, deps: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{deps}")
    };
    let proj = h.write_owned(
        "p",
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"app\", \"wrapper\", \"chain_sys\"]\nresolver = \"2\"\n"
                    .into(),
            ),
            (
                "app/Cargo.toml",
                manifest(
                    "chain_app",
                    "[dependencies]\nwrapper = { path = \"../wrapper\" }\n",
                ),
            ),
            (
                "app/src/main.rs",
                "fn main() { println!(\"val={}\", wrapper::val()); }\n".into(),
            ),
            (
                "wrapper/Cargo.toml",
                manifest(
                    "wrapper",
                    "[dependencies]\nchain_sys = { path = \"../chain_sys\" }\n",
                ),
            ),
            (
                "wrapper/src/lib.rs",
                "pub fn val() -> i32 { chain_sys::val() }\n".into(),
            ),
            ("chain_sys/Cargo.toml", manifest("chain_sys", "")),
            (
                "chain_sys/build.rs",
                "fn main() {\n\
                     let manifest = std::env::var(\"CARGO_MANIFEST_DIR\").unwrap();\n\
                     println!(\"cargo:rustc-link-search=native={manifest}/../native\");\n\
                     println!(\"cargo:rustc-link-lib=static=mybuf\");\n\
                 }\n"
                .into(),
            ),
            (
                "chain_sys/src/lib.rs",
                "unsafe extern \"C\" { fn hstn_native_val() -> i32; }\n\
                 pub fn val() -> i32 { unsafe { hstn_native_val() } }\n"
                    .into(),
            ),
        ],
    );
    let target = h.root.join("target");

    h.build_native_archive(&proj.join("native"), 11);
    build(&h, &proj, &target, &[]);
    assert_eq!(output(&h, &target, "chain_app"), "val=11\n");
    build(&h, &proj, &target, &[]);
    assert_eq!(count_events(&h.read_run_log(), "chain_app"), (1, 0, 0));

    h.build_native_archive(&proj.join("native"), 22);
    build(&h, &proj, &target, &[]);
    assert_eq!(output(&h, &target, "chain_app"), "val=22\n");
}

#[test]
fn changed_archive_declared_only_by_link_attribute_invalidates_replay() {
    let h = CompatHarness::new("trace-link-attr");
    let proj = h.write_owned(
        "p",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"attr_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".into(),
            ),
            ("build.rs", link_search_script("native")),
            (
                "src/lib.rs",
                "#[link(name = \"mybuf\", kind = \"static\")]\n\
                 unsafe extern \"C\" { fn hstn_native_val() -> i32; }\n\
                 pub fn val() -> i32 { unsafe { hstn_native_val() } }\n"
                    .into(),
            ),
            (
                "src/main.rs",
                "fn main() { println!(\"val={}\", attr_app::val()); }\n".into(),
            ),
        ],
    );
    let target = h.root.join("target");

    h.build_native_archive(&proj.join("native"), 11);
    build(&h, &proj, &target, &[]);
    assert_eq!(output(&h, &target, "attr_app"), "val=11\n");
    build(&h, &proj, &target, &[]);
    assert_eq!(count_events(&h.read_run_log(), "attr_app"), (2, 0, 0));

    h.build_native_archive(&proj.join("native"), 22);
    build(&h, &proj, &target, &[]);
    assert_eq!(output(&h, &target, "attr_app"), "val=22\n");
}

#[test]
fn proc_macro_tracked_path_edit_invalidates_replay() {
    let h = CompatHarness::new("trace-tracked-path");
    let manifest = |name: &str, rest: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}")
    };
    let proj = h.write_owned(
        "p",
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"app\", \"embed\"]\nresolver = \"2\"\n".into(),
            ),
            (
                "embed/Cargo.toml",
                manifest("embed", "[lib]\nproc-macro = true\n"),
            ),
            (
                "embed/src/lib.rs",
                "#![feature(proc_macro_tracked_path)]\n\
                 extern crate proc_macro;\n\
                 use proc_macro::{Literal, TokenStream, TokenTree};\n\
                 #[proc_macro]\n\
                 pub fn data(_: TokenStream) -> TokenStream {\n\
                     let dir = std::env::var(\"CARGO_MANIFEST_DIR\").unwrap();\n\
                     let path = std::path::Path::new(&dir).join(\"data.txt\");\n\
                     proc_macro::tracked::path(&path);\n\
                     let text = std::fs::read_to_string(&path).unwrap();\n\
                     TokenTree::Literal(Literal::string(&text)).into()\n\
                 }\n"
                .into(),
            ),
            (
                "app/Cargo.toml",
                manifest(
                    "tracked_app",
                    "[dependencies]\nembed = { path = \"../embed\" }\n",
                ),
            ),
            ("app/data.txt", "first".into()),
            (
                "app/src/main.rs",
                "fn main() { println!(\"{}\", embed::data!()); }\n".into(),
            ),
        ],
    );
    let target = h.root.join("target");

    build(&h, &proj, &target, &[]);
    assert_eq!(output(&h, &target, "tracked_app"), "first\n");
    build(&h, &proj, &target, &[]);
    assert_eq!(count_events(&h.read_run_log(), "tracked_app"), (1, 0, 0));

    fs::write(proj.join("app/data.txt"), "second").unwrap();
    build(&h, &proj, &target, &[]);
    assert_eq!(output(&h, &target, "tracked_app"), "second\n");
}

#[test]
fn profile_data_change_at_the_same_path_misses() {
    let h = CompatHarness::new("trace-profdata");
    let proj = h.write_project(
        "p",
        &[("src/lib.rs", "pub fn f(x: u32) -> u32 { x + 1 }\n")],
    );
    let sysroot = stock_query(&h, &proj, &["--print", "sysroot"]);
    let profdata = PathBuf::from(sysroot.trim())
        .join("lib/rustlib")
        .join(host_triple(&h, &proj))
        .join("bin")
        .join(format!("llvm-profdata{}", std::env::consts::EXE_SUFFIX));
    let write_profile = |count: u32| {
        let text = proj.join("p.proftext");
        fs::write(&text, format!(":ir\nabsent_fn\n0\n1\n{count}\n")).unwrap();
        let status = Command::new(&profdata)
            .arg("merge")
            .arg("-o")
            .arg(proj.join("p.profdata"))
            .arg(&text)
            .status()
            .expect("llvm-tools component is required");
        assert!(status.success());
    };
    let args = [
        "--edition=2024",
        "--crate-type=rlib",
        "--crate-name=pgo",
        "-Copt-level=3",
        "-Cprofile-use=p.profdata",
        "--emit=link",
        JSON[0],
        JSON[1],
        "--out-dir=out",
        "src/lib.rs",
    ];

    write_profile(1);
    rustc(&h, &proj, &args, &[]);
    rustc(&h, &proj, &args, &[]);
    assert_eq!(count_events(&h.read_run_log(), "pgo"), (1, 0, 0));

    write_profile(1000);
    rustc(&h, &proj, &args, &[]);
    assert_eq!(count_events(&h.read_run_log(), "pgo"), (0, 1, 0));
}

#[test]
fn edited_target_spec_changes_print_cfg() {
    let h = CompatHarness::new("trace-target-json");
    let proj = h.write_project("p", &[("src/lib.rs", "")]);
    let host = host_triple(&h, &proj);
    let base = stock_query(
        &h,
        &proj,
        &[
            "-Zunstable-options",
            "--print=target-spec-json",
            "--target",
            &host,
        ],
    );
    let write_spec = |strategy: &str| {
        let kept: Vec<&str> = base
            .lines()
            .filter(|l| !l.contains("\"panic-strategy\"") && !l.contains("\"is-builtin\""))
            .collect();
        let spec = kept.join("\n").replace(",\n}", "\n}").replacen(
            '{',
            &format!("{{\n  \"panic-strategy\": \"{strategy}\","),
            1,
        );
        fs::write(proj.join("custom.json"), spec).unwrap();
    };
    let args = [
        "-Zunstable-options",
        "--target",
        "custom.json",
        "--print=cfg",
    ];

    for strategy in ["unwind", "abort"] {
        write_spec(strategy);
        let got = rustc(&h, &proj, &args, &[]).stdout;
        assert!(got.contains(&format!("panic=\"{strategy}\"")), "{got}");
    }
}

#[test]
fn rlib_link_output_without_json_messages_is_restored_on_hit() {
    let h = CompatHarness::new("trace-emit-link");
    let proj = h.write_project("p", &[("src/lib.rs", "pub fn f() -> u32 { 7 }\n")]);
    let args = [
        "--edition=2024",
        "--crate-type=rlib",
        "--crate-name=plain",
        "--emit=dep-info,link",
        "--out-dir=out",
        "src/lib.rs",
    ];

    fs::create_dir_all(proj.join("out")).unwrap();
    rustc(&h, &proj, &args, &[]);
    fs::remove_file(proj.join("out/libplain.rlib")).unwrap();
    fs::remove_file(proj.join("out/plain.d")).unwrap();
    rustc(&h, &proj, &args, &[]);

    assert_eq!(count_events(&h.read_run_log(), "plain"), (1, 0, 0));
    assert!(proj.join("out/libplain.rlib").is_file());
    assert!(proj.join("out/plain.d").is_file());
}

#[cfg(target_os = "macos")]
#[test]
fn rlib_minimum_os_follows_deployment_target() {
    let h = CompatHarness::new("trace-minos");
    let proj = h.write_project("p", &[("src/lib.rs", "pub fn f() -> u32 { 7 }\n")]);
    let args = [
        "--edition=2024",
        "--crate-type=rlib",
        "--crate-name=floor",
        "--emit=link",
        JSON[0],
        JSON[1],
        "--out-dir=out",
        "src/lib.rs",
    ];

    for target in ["14.0", "11.0"] {
        let _ = fs::remove_dir_all(proj.join("out"));
        fs::create_dir_all(proj.join("out")).unwrap();
        rustc(&h, &proj, &args, &[("MACOSX_DEPLOYMENT_TARGET", target)]);
        let dump = Command::new("otool")
            .arg("-l")
            .arg(proj.join("out/libfloor.rlib"))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&dump.stdout);
        let floors: Vec<&str> = text
            .lines()
            .filter_map(|l| l.trim().strip_prefix("minos "))
            .collect();
        assert!(!floors.is_empty(), "{text}");
        assert!(floors.iter().all(|f| *f == target), "{target}: {floors:?}");
    }
}

#[test]
fn watched_file_edited_during_build_script_is_never_cached() {
    let h = CompatHarness::new("trace-script-race");
    let proj = h.write_owned(
        "p",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"race_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".into(),
            ),
            (
                "build.rs",
                "fn main() {\n\
                     println!(\"cargo:rerun-if-changed=watched\");\n\
                     let text = std::fs::read_to_string(\"watched/input.txt\").unwrap();\n\
                     let out = std::env::var(\"OUT_DIR\").unwrap();\n\
                     std::fs::write(format!(\"{out}/value.txt\"), text).unwrap();\n\
                     std::fs::write(\"watched/input.txt\", \"second\").unwrap();\n\
                 }\n"
                    .into(),
            ),
            ("watched/input.txt", "first".into()),
            (
                "src/main.rs",
                "fn main() { println!(\"{}\", include_str!(concat!(env!(\"OUT_DIR\"), \"/value.txt\"))); }\n"
                    .into(),
            ),
        ],
    );
    let target = h.root.join("target");

    build(&h, &proj, &target, &[]);
    assert_eq!(output(&h, &target, "race_app"), "first\n");

    build(&h, &proj, &target, &[]);
    assert_eq!(output(&h, &target, "race_app"), "second\n");
    assert_eq!(count_script_events(&h.read_run_log(), "race_app").0, 0);
}

#[test]
fn incremental_crates_sharing_a_name_link_together() {
    let h = CompatHarness::new("trace-same-name");
    let proj = h.write_project(
        "p",
        &[
            ("a.rs", "pub fn value() -> u8 { 1 }\n"),
            ("b.rs", "pub fn value() -> u8 { 2 }\n"),
            (
                "main.rs",
                "fn main() { println!(\"{}{}\", one::value(), two::value()); }\n",
            ),
        ],
    );
    fs::create_dir_all(proj.join("out")).unwrap();
    for (source, metadata) in [("a.rs", "aaaa"), ("b.rs", "bbbb")] {
        rustc(
            &h,
            &proj,
            &[
                "--edition=2024",
                "--crate-type=rlib",
                "--crate-name=foo",
                "--emit=link",
                JSON[0],
                JSON[1],
                &format!("-Cmetadata={metadata}"),
                &format!("-Cextra-filename=-{metadata}"),
                "-Cincremental=inc",
                "--out-dir=out",
                source,
            ],
            &[],
        );
    }

    rustc(
        &h,
        &proj,
        &[
            "--edition=2024",
            "--crate-name=twin",
            "--extern=one=out/libfoo-aaaa.rlib",
            "--extern=two=out/libfoo-bbbb.rlib",
            "--out-dir=out",
            "main.rs",
        ],
        &[],
    );
    assert_eq!(output_of(&h, &proj.join("out/twin")), "12\n");
}

#[test]
fn invalid_reuse_switch_exits_non_zero() {
    let h = CompatHarness::new("trace-bad-switch");
    let proj = h.write_project("p", &[("src/lib.rs", "")]);
    let result = h.run_rustc_hstn(&proj, &["-vV"], &[("HSTN_NO_REUSE", "yes")], None);
    assert!(!result.success, "{}", result.stdout);
    assert!(result.stderr.contains("HSTN_NO_REUSE"), "{}", result.stderr);
}

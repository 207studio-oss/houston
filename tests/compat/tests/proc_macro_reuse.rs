use std::fs;

use hstn_compat::{CompatHarness, count_events, exe_path};

fn proc_macro_workspace(answer: u64) -> Vec<(&'static str, String)> {
    vec![
        (
            "Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = [\"pm_macro\", \"pm_lib\", \"pm_app\"]\n\
             [profile.dev]\ndebug = 0\n"
                .into(),
        ),
        (
            "pm_macro/Cargo.toml",
            "[package]\nname = \"pm_macro\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [lib]\nproc-macro = true\n"
                .into(),
        ),
        (
            "pm_macro/src/lib.rs",
            format!(
                "extern crate proc_macro;\n\
                 use proc_macro::TokenStream;\n\
                 #[proc_macro]\n\
                 pub fn answer_fn(_input: TokenStream) -> TokenStream {{\n\
                     \"pub fn macro_answer() -> u64 {{ {answer} }}\".parse().unwrap()\n\
                 }}\n\
                 #[proc_macro_derive(Tag)]\n\
                 pub fn derive_tag(input: TokenStream) -> TokenStream {{\n\
                     let s = input.to_string();\n\
                     let name = s.split_whitespace().skip_while(|w| *w != \"struct\").nth(1).unwrap().trim_end_matches(';');\n\
                     format!(\"impl {{name}} {{{{ pub fn tag() -> &'static str {{{{ {{:?}} }}}} }}}}\", name).parse().unwrap()\n\
                 }}\n"
            ),
        ),
        (
            "pm_lib/Cargo.toml",
            "[package]\nname = \"pm_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\npm_macro = { path = \"../pm_macro\" }\n"
                .into(),
        ),
        (
            "pm_lib/src/lib.rs",
            "pm_macro::answer_fn!();\n\
             #[derive(pm_macro::Tag)]\n\
             pub struct Item;\n"
                .into(),
        ),
        (
            "pm_app/Cargo.toml",
            "[package]\nname = \"pm_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\npm_lib = { path = \"../pm_lib\" }\n"
                .into(),
        ),
        (
            "pm_app/src/main.rs",
            "fn main() { println!(\"{}:{}\", pm_lib::macro_answer(), pm_lib::Item::tag()); }\n"
                .into(),
        ),
    ]
}

fn write_owned(h: &CompatHarness, name: &str, files: &[(&str, String)]) -> std::path::PathBuf {
    let refs: Vec<(&str, &str)> = files.iter().map(|(k, v)| (*k, v.as_str())).collect();
    h.write_project(name, &refs)
}

#[test]
fn cross_checkout_proc_macro_and_downstream_lib_both_hit_cas() {
    let h = CompatHarness::new("pm-cross");
    let files = proc_macro_workspace(42);
    let a = write_owned(&h, "wt_a", &files);
    let b = write_owned(&h, "wt_b_much_longer_path", &files);
    let ta = h.root.join("target-a");
    let tb = h.root.join("target-b");
    let ts = h.root.join("target-stock");

    let rs = h.run_cargo_stock(&b, &ts, &["build"], &[]);
    assert!(rs.success, "stock build failed: {}", rs.stderr);
    let stock_out = h.run_exe(&exe_path(&ts, "debug", "pm_app"), &[]).stdout;
    assert_eq!(stock_out, "42:Item\n");

    let ra = h.run_cargo_hstn(&a, &ta, &["build"], &[]);
    assert!(ra.success, "checkout A failed: {}", ra.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&ta, "debug", "pm_app"), &[]).stdout,
        stock_out
    );

    h.clear_run_log();
    let rb = h.run_cargo_hstn(&b, &tb, &["build"], &[]);
    assert!(rb.success, "checkout B failed: {}", rb.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&tb, "debug", "pm_app"), &[]).stdout,
        stock_out
    );

    let eb = h.read_run_log();
    assert_eq!(
        count_events(&eb, "pm_macro"),
        (1, 0, 0),
        "proc-macro dylib must share cleanly across checkouts without LC_ID_DYLIB taint: {eb:?}"
    );
    assert_eq!(
        count_events(&eb, "pm_lib"),
        (1, 0, 0),
        "downstream crate depending on proc-macro must hit CAS across checkouts: {eb:?}"
    );
}

#[test]
fn proc_macro_mutation_invalidates_downstream_lib_and_app() {
    let h = CompatHarness::new("pm-mut");
    let proj = write_owned(&h, "wt", &proc_macro_workspace(42));
    let target = h.root.join("target");

    let r1 = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(r1.success, "{}", r1.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "pm_app"), &[]).stdout,
        "42:Item\n"
    );

    let updated = proc_macro_workspace(99);
    let (_, new_pm_src) = updated
        .iter()
        .find(|(k, _)| *k == "pm_macro/src/lib.rs")
        .unwrap();
    fs::write(proj.join("pm_macro/src/lib.rs"), new_pm_src).unwrap();
    fs::remove_dir_all(&target).unwrap();
    h.clear_run_log();

    let r2 = h.run_cargo_hstn(&proj, &target, &["build"], &[]);
    assert!(r2.success, "{}", r2.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&target, "debug", "pm_app"), &[]).stdout,
        "99:Item\n"
    );

    let e2 = h.read_run_log();
    assert_eq!(
        count_events(&e2, "pm_macro").0,
        0,
        "edited proc-macro must miss: {e2:?}"
    );
    assert_eq!(
        count_events(&e2, "pm_lib").0,
        0,
        "downstream crate must miss after proc-macro edit: {e2:?}"
    );
}

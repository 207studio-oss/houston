use std::path::{Path, PathBuf};
use std::process::Command;

fn repo() -> PathBuf {
    Path::new(&std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .ancestors()
        .nth(2)
        .unwrap()
        .to_path_buf()
}

fn tracked(root: &Path) -> Vec<PathBuf> {
    let out = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "git ls-files failed");
    out.stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| root.join(String::from_utf8_lossy(p).as_ref()))
        .collect()
}

const GENERIC_ACCOUNTS: &[&str] = &[
    "runner",
    "runneradmin",
    "root",
    "admin",
    "administrator",
    "user",
    "ubuntu",
    "vscode",
    "codespace",
];

fn private_words(root: &Path) -> Vec<String> {
    let mut words: Vec<String> = ["Users", "home"].iter().map(|d| format!("/{d}/")).collect();
    words.push(["C:", "Users", ""].join("\\"));
    for var in ["HOME", "USERPROFILE"] {
        if let Ok(home) = std::env::var(var)
            && !home.is_empty()
        {
            if !words.iter().any(|w| w == &home) {
                words.push(home.clone());
            }
            if let Some(name) = Path::new(&home).file_name().and_then(|n| n.to_str())
                && !GENERIC_ACCOUNTS
                    .iter()
                    .any(|g| g.eq_ignore_ascii_case(name))
                && !words.iter().any(|w| w == name)
            {
                words.push(name.to_string());
            }
        }
    }
    if let Ok(text) = std::fs::read_to_string(root.join(".leak-words")) {
        words.extend(
            text.lines()
                .map(str::trim)
                .filter(|w| !w.is_empty())
                .map(String::from),
        );
    }
    words
}

#[test]
fn no_tracked_file_holds_a_local_path_or_a_private_word() {
    let root = repo();
    let words = private_words(&root);
    let mut found = Vec::new();
    for file in tracked(&root) {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for word in &words {
            if text.contains(word.as_str()) {
                found.push(format!(
                    "{}: {word}",
                    file.strip_prefix(&root).unwrap().display()
                ));
            }
        }
    }
    assert!(
        found.is_empty(),
        "private text in tracked files:\n{}",
        found.join("\n")
    );
}

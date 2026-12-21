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

fn public_origin_owner(root: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let tail = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("git@github.com:"))?;
    let owner = tail.split('/').next()?.trim();
    if owner.is_empty() {
        None
    } else {
        Some(owner.to_string())
    }
}

fn private_words(root: &Path) -> (Vec<String>, Vec<String>) {
    let mut strict: Vec<String> = ["Users", "home"].iter().map(|d| format!("/{d}/")).collect();
    strict.push(["C:", "Users", ""].join("\\"));
    let mut usernames = Vec::new();
    for var in ["HOME", "USERPROFILE"] {
        if let Ok(home) = std::env::var(var)
            && !home.is_empty()
        {
            if !strict.iter().any(|w| w == &home) {
                strict.push(home.clone());
            }
            if let Some(name) = Path::new(&home).file_name().and_then(|n| n.to_str())
                && !GENERIC_ACCOUNTS
                    .iter()
                    .any(|g| g.eq_ignore_ascii_case(name))
                && !usernames.iter().any(|w| w == name)
            {
                usernames.push(name.to_string());
            }
        }
    }
    if let Ok(text) = std::fs::read_to_string(root.join(".leak-words")) {
        strict.extend(
            text.lines()
                .map(str::trim)
                .filter(|w| !w.is_empty())
                .map(String::from),
        );
    }
    (strict, usernames)
}

#[test]
fn no_tracked_file_holds_a_local_path_or_a_private_word() {
    let root = repo();
    let (strict_words, usernames) = private_words(&root);
    let public_owner = public_origin_owner(&root);
    let mut found = Vec::new();
    for file in tracked(&root) {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for word in &strict_words {
            if text.contains(word.as_str()) {
                found.push(format!(
                    "{}: {word}",
                    file.strip_prefix(&root).unwrap().display()
                ));
            }
        }
        let scrubbed = match public_owner.as_deref() {
            Some(owner) => text.replace(owner, ""),
            None => text,
        };
        for word in &usernames {
            if scrubbed.contains(word.as_str()) {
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

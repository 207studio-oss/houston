use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use hstn_compat::{CompatHarness, RunEvent, count_events, exe_path};

fn spawn_local_http_cas() -> (String, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let db: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        while !stop_srv.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let end = loop {
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(p);
                        }
                        match stream.read(&mut tmp) {
                            Ok(0) | Err(_) => break None,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    };
                    let Some(end) = end else { continue };
                    let head = String::from_utf8_lossy(&buf[..end]).to_string();
                    let mut lines = head.split("\r\n");
                    let first = lines.next().unwrap_or_default();
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let path = parts.next().unwrap_or_default().to_string();
                    let mut cl = 0usize;
                    for l in lines {
                        if let Some((k, v)) = l.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            cl = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = buf[end + 4..].to_vec();
                    while body.len() < cl {
                        match stream.read(&mut tmp) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => body.extend_from_slice(&tmp[..n]),
                        }
                    }
                    body.truncate(cl);
                    if method == "HEAD" {
                        if let Some(bytes) = db.lock().unwrap().get(&path) {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                bytes.len()
                            );
                            let _ = stream.write_all(hdr.as_bytes());
                        } else {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        }
                    } else if method == "PUT" {
                        db.lock().unwrap().insert(path, body);
                        let _ = stream.write_all(
                            b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    } else if method == "GET" {
                        match db.lock().unwrap().get(&path).cloned() {
                            Some(bytes) => {
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    bytes.len()
                                );
                                let _ = stream.write_all(hdr.as_bytes());
                                let _ = stream.write_all(&bytes);
                            }
                            None => {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    (format!("http://{addr}/cache"), stop, handle)
}

#[test]
fn remote_http_cas_shares_across_isolated_local_homes_and_verifies_offline() {
    let (url, stop, srv) = spawn_local_http_cas();
    let files = &[
        (
            "Cargo.toml",
            "[package]\nname = \"rem_live\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[profile.dev]\ndebug = 0\n",
        ),
        (
            "src/main.rs",
            "fn main() { println!(\"remote-live-ok\"); }\n",
        ),
    ];

    let h_a = CompatHarness::new("rem-live-a");
    let proj_a = h_a.write_project("wt_a", files);
    let ta = h_a.root.join("target-a");
    let ra = h_a.run_cargo_hstn(
        &proj_a,
        &ta,
        &["build"],
        &[("HSTN_REMOTE_URL", &url), ("HSTN_REMOTE_WRITE", "1")],
    );
    assert!(ra.success, "producer build failed: {}", ra.stderr);
    assert_eq!(
        h_a.run_exe(&exe_path(&ta, "debug", "rem_live"), &[]).stdout,
        "remote-live-ok\n"
    );
    assert_eq!(count_events(&h_a.read_run_log(), "rem_live"), (0, 1, 0));

    let h_b = CompatHarness::new("rem-live-b");
    let proj_b = h_b.write_project("wt_b_longer", files);
    let tb = h_b.root.join("target-b");
    let rb = h_b.run_cargo_hstn(&proj_b, &tb, &["build"], &[("HSTN_REMOTE_URL", &url)]);
    assert!(rb.success, "consumer build failed: {}", rb.stderr);
    assert_eq!(
        h_b.run_exe(&exe_path(&tb, "debug", "rem_live"), &[]).stdout,
        "remote-live-ok\n"
    );
    assert_eq!(
        count_events(&h_b.read_run_log(), "rem_live"),
        (1, 0, 0),
        "fresh local HSTN_HOME must hit remote HTTP CAS"
    );

    stop.store(true, Ordering::SeqCst);
    let _ = srv.join();

    let verify = h_b.run_hstn_cli(&proj_b, &["verify"], &[]);
    assert!(
        verify.success,
        "hstn verify must pass offline after remote stops: {}",
        verify.stderr
    );
}

#[test]
fn remote_build_script_and_crate_share_across_isolated_homes() {
    let (url, stop, srv) = spawn_local_http_cas();
    let files = &[
        (
            "Cargo.toml",
            "[package]\nname = \"rem_bs\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[profile.dev]\ndebug = 0\n",
        ),
        (
            "build.rs",
            "use std::{env, fs, path::Path};\nfn main() {\n    println!(\"cargo:rerun-if-changed=build.rs\");\n    let out = env::var(\"OUT_DIR\").unwrap();\n    fs::write(Path::new(&out).join(\"gen.rs\"), \"pub const MSG: &str = \\\"remote-bs-ok\\\";\\n\").unwrap();\n}\n",
        ),
        (
            "src/main.rs",
            "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\nfn main() { println!(\"{MSG}\"); }\n",
        ),
    ];

    let h_a = CompatHarness::new("rem-bs-a");
    let proj_a = h_a.write_project("wt_a", files);
    let ta = h_a.root.join("target-a");
    let ra = h_a.run_cargo_hstn(
        &proj_a,
        &ta,
        &["build"],
        &[
            ("HSTN_REMOTE_URL", &url),
            ("HSTN_REMOTE_WRITE", "1"),
            ("HSTN_VIRTUAL_WS_ROOT", "/hstn-virtual-ws"),
        ],
    );
    assert!(ra.success, "producer build failed: {}", ra.stderr);
    assert_eq!(
        h_a.run_exe(&exe_path(&ta, "debug", "rem_bs"), &[]).stdout,
        "remote-bs-ok\n"
    );
    let log_a = h_a.read_run_log();
    assert!(
        log_a.contains(&RunEvent::ScriptMiss("rem_bs".into())),
        "expected script-miss in A: {log_a:?}"
    );

    let h_b = CompatHarness::new("rem-bs-b");
    let proj_b = h_b.write_project("wt_b_longer", files);
    let tb = h_b.root.join("target-b");
    let rb = h_b.run_cargo_hstn(
        &proj_b,
        &tb,
        &["build"],
        &[
            ("HSTN_REMOTE_URL", &url),
            ("HSTN_VIRTUAL_WS_ROOT", "/hstn-virtual-ws"),
        ],
    );
    assert!(rb.success, "consumer build failed: {}", rb.stderr);
    assert_eq!(
        h_b.run_exe(&exe_path(&tb, "debug", "rem_bs"), &[]).stdout,
        "remote-bs-ok\n"
    );
    let log_b = h_b.read_run_log();
    assert!(
        log_b.contains(&RunEvent::ScriptHit("rem_bs".into())),
        "fresh local HSTN_HOME must hit remote build.rs cache: {log_b:?}"
    );
    assert_eq!(
        count_events(&log_b, "rem_bs"),
        (1, 0, 0),
        "fresh local HSTN_HOME must hit remote crate cache: {log_b:?}"
    );

    stop.store(true, Ordering::SeqCst);
    let _ = srv.join();
}

#[test]
fn debug_line_tables_matches_stock_and_shares_on_linux_elf() {
    let h = CompatHarness::new("debug-share");
    let files = &[
        (
            "Cargo.toml",
            "[package]\nname = \"dbg_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[profile.dev]\ndebug = \"line-tables-only\"\n",
        ),
        ("src/main.rs", "fn main() { println!(\"dbg-ok\"); }\n"),
    ];
    let a = h.write_project("wt_a", files);
    let b = h.write_project("wt_b_longer_dir", files);
    let ts = h.root.join("target-stock");
    let ta = h.root.join("target-a");
    let tb = h.root.join("target-b");
    let no_inc = &[("CARGO_INCREMENTAL", "0")];

    let rs = h.run_cargo_stock(&a, &ts, &["build"], no_inc);
    assert!(rs.success, "stock build failed: {}", rs.stderr);
    let stock_out = h.run_exe(&exe_path(&ts, "debug", "dbg_demo"), &[]).stdout;
    assert_eq!(stock_out, "dbg-ok\n");

    let ra = h.run_cargo_hstn(&a, &ta, &["build"], no_inc);
    assert!(ra.success, "{}", ra.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&ta, "debug", "dbg_demo"), &[]).stdout,
        stock_out
    );

    h.clear_run_log();
    let rb = h.run_cargo_hstn(&b, &tb, &["build"], no_inc);
    assert!(rb.success, "{}", rb.stderr);
    assert_eq!(
        h.run_exe(&exe_path(&tb, "debug", "dbg_demo"), &[]).stdout,
        stock_out
    );

    #[cfg(target_os = "linux")]
    {
        let (hits, misses, _) = count_events(&h.read_run_log(), "dbg_demo");
        assert_eq!(
            (hits, misses),
            (1, 0),
            "Linux ELF debug=line-tables-only linked target must share across worktrees"
        );
        let bin_bytes = fs::read(exe_path(&tb, "debug", "dbg_demo")).unwrap();
        let ta_bytes = ta.to_string_lossy().as_bytes().to_vec();
        assert!(
            !bin_bytes
                .windows(ta_bytes.len())
                .any(|w| w == ta_bytes.as_slice()),
            "replayed Linux ELF binary must not leak checkout A target path"
        );
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = fs::metadata(exe_path(&tb, "debug", "dbg_demo")).unwrap();
    }
}

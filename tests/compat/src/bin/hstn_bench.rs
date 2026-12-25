use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use hstn_compat::{CompatHarness, RunEvent, dir_size_bytes};

struct BenchStats {
    median_ms: f64,
    min_ms: f64,
    max_ms: f64,
    disk_bytes: u64,
    hits: usize,
    misses: usize,
    fork_hits: usize,
    privates: usize,
}

fn summarize_events(events: &[RunEvent]) -> (usize, usize, usize, usize) {
    let mut hits = 0;
    let mut misses = 0;
    let mut fork_hits = 0;
    let mut privates = 0;
    for e in events {
        match e {
            RunEvent::Hit(_) | RunEvent::ScriptHit(_) => hits += 1,
            RunEvent::Miss(_) | RunEvent::ScriptMiss(_) => misses += 1,
            RunEvent::ForkHit(_) => fork_hits += 1,
            RunEvent::Private { .. } => privates += 1,
            RunEvent::Probe => {}
        }
    }
    (hits, misses, fork_hits, privates)
}

fn median_range_ms(mut samples: Vec<Duration>) -> (f64, f64, f64) {
    samples.sort();
    let to_ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let min_ms = samples.first().copied().map(to_ms).unwrap_or(0.0);
    let max_ms = samples.last().copied().map(to_ms).unwrap_or(0.0);
    let mid = samples.len() / 2;
    let median_ms = if samples.len().is_multiple_of(2) && !samples.is_empty() {
        (to_ms(samples[mid - 1]) + to_ms(samples[mid])) / 2.0
    } else {
        samples.get(mid).copied().map(to_ms).unwrap_or(0.0)
    };
    (median_ms, min_ms, max_ms)
}

fn synthetic_workspace(mod_count: usize, edited_val: u64) -> Vec<(String, String)> {
    let mut files = vec![
        (
            "Cargo.toml".into(),
            "[workspace]\nresolver = \"2\"\nmembers = [\"core_a\", \"core_b\", \"app\"]\n".into(),
        ),
        (
            "core_a/Cargo.toml".into(),
            "[package]\nname = \"core_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".into(),
        ),
        (
            "core_b/Cargo.toml".into(),
            "[package]\nname = \"core_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\ncore_a = { path = \"../core_a\" }\n"
                .into(),
        ),
        (
            "app/Cargo.toml".into(),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\ncore_a = { path = \"../core_a\" }\ncore_b = { path = \"../core_b\" }\n"
                .into(),
        ),
    ];

    let mut lib_a = String::new();
    let mut sum_a = String::from("pub fn total_a(x: u64) -> u64 { ");
    for i in 0..mod_count {
        lib_a.push_str(&format!("pub mod m{i};\n"));
        if i > 0 {
            sum_a.push_str(" .wrapping_add(");
        }
        sum_a.push_str(&format!("m{i}::eval(x)"));
        if i > 0 {
            sum_a.push(')');
        }
        let mut body = String::new();
        for f in 0..16 {
            let salt = if i == mod_count - 1 && f == 0 {
                edited_val
            } else {
                (i as u64 + 1) * 31 + f as u64
            };
            body.push_str(&format!(
                "#[inline(never)]\npub fn f{f}(x: u64) -> u64 {{ x.wrapping_mul({salt}).rotate_left(({f} % 17) as u32) ^ {salt} }}\n"
            ));
        }
        body.push_str("pub fn eval(x: u64) -> u64 { let mut s = x;");
        for f in 0..16 {
            body.push_str(&format!(" s = s.wrapping_add(f{f}(s));"));
        }
        body.push_str(" s }\n");
        files.push((format!("core_a/src/m{i}.rs"), body));
    }
    sum_a.push_str(" }\n");
    lib_a.push_str(&sum_a);
    files.push(("core_a/src/lib.rs".into(), lib_a));

    let mut lib_b =
        String::from("pub fn total_b(x: u64) -> u64 { let mut acc = core_a::total_a(x);");
    for i in 0..mod_count {
        lib_b.push_str(&format!(
            " acc = acc.wrapping_add(core_a::m{i}::eval(acc ^ {}));",
            i + 7
        ));
    }
    lib_b.push_str(" acc }\n");
    files.push(("core_b/src/lib.rs".into(), lib_b));
    files.push((
        "app/src/main.rs".into(),
        "fn main() { println!(\"{}\", core_b::total_b(42)); }\n".into(),
    ));
    files
}

fn write_workspace(h: &CompatHarness, name: &str, files: &[(String, String)]) -> PathBuf {
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    h.write_project(name, &refs)
}

fn bench_simultaneous_cold(
    worktrees: usize,
    trials: usize,
    mods: usize,
    extra_envs: &[(&str, &str)],
    use_hstn: bool,
) -> BenchStats {
    let files = synthetic_workspace(mods, 1);
    let mut samples = Vec::with_capacity(trials);
    let mut last_disk = 0u64;
    let mut last_events = (0, 0, 0, 0);

    for t in 0..trials {
        let label = if use_hstn {
            format!("sim-hstn-{t}")
        } else {
            format!("sim-stock-{t}")
        };
        let h = Arc::new(CompatHarness::new(&label));
        let mut dirs = Vec::with_capacity(worktrees);
        for w in 0..worktrees {
            let proj = write_workspace(&h, &format!("wt-{w}"), &files);
            let target = h.root.join(format!("target-{w}"));
            dirs.push((proj, target));
        }

        let barrier = Arc::new(Barrier::new(worktrees));
        let envs_owned: Vec<(String, String)> = extra_envs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        let started = Instant::now();
        let mut handles = Vec::with_capacity(worktrees);
        for (proj, target) in dirs.clone() {
            let h = Arc::clone(&h);
            let barrier = Arc::clone(&barrier);
            let envs_clone = envs_owned.clone();
            handles.push(thread::spawn(move || {
                let env_refs: Vec<(&str, &str)> = envs_clone
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                barrier.wait();
                let res = if use_hstn {
                    h.run_cargo_hstn(&proj, &target, &["build"], &env_refs)
                } else {
                    h.run_cargo_stock(&proj, &target, &["build"], &env_refs)
                };
                assert!(res.success, "bench build failed: {}", res.stderr);
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        samples.push(started.elapsed());

        let mut disk = dir_size_bytes(&h.hstn_home);
        for (_, target) in &dirs {
            disk = disk.saturating_add(dir_size_bytes(target));
        }
        last_disk = disk;
        last_events = summarize_events(&h.read_run_log());
    }

    let (median_ms, min_ms, max_ms) = median_range_ms(samples);
    BenchStats {
        median_ms,
        min_ms,
        max_ms,
        disk_bytes: last_disk,
        hits: last_events.0,
        misses: last_events.1,
        fork_hits: last_events.2,
        privates: last_events.3,
    }
}

fn bench_second_checkout_reuse(
    trials: usize,
    mods: usize,
    extra_envs: &[(&str, &str)],
    use_hstn: bool,
) -> BenchStats {
    let files = synthetic_workspace(mods, 1);
    let mut samples = Vec::with_capacity(trials);
    let mut last_disk = 0u64;
    let mut last_events = (0, 0, 0, 0);

    for t in 0..trials {
        let label = if use_hstn {
            format!("reuse-hstn-{t}")
        } else {
            format!("reuse-stock-{t}")
        };
        let h = CompatHarness::new(&label);
        let a = write_workspace(&h, "wt-a", &files);
        let b = write_workspace(&h, "wt-b-second", &files);
        let ta = h.root.join("target-a");
        let tb = h.root.join("target-b");

        let fill = if use_hstn {
            h.run_cargo_hstn(&a, &ta, &["build"], extra_envs)
        } else {
            h.run_cargo_stock(&a, &ta, &["build"], extra_envs)
        };
        assert!(fill.success, "fill build failed: {}", fill.stderr);
        h.clear_run_log();

        let started = Instant::now();
        let second = if use_hstn {
            h.run_cargo_hstn(&b, &tb, &["build"], extra_envs)
        } else {
            h.run_cargo_stock(&b, &tb, &["build"], extra_envs)
        };
        assert!(second.success, "second build failed: {}", second.stderr);
        samples.push(started.elapsed());

        last_disk = dir_size_bytes(&h.hstn_home) + dir_size_bytes(&tb);
        last_events = summarize_events(&h.read_run_log());
    }

    let (median_ms, min_ms, max_ms) = median_range_ms(samples);
    BenchStats {
        median_ms,
        min_ms,
        max_ms,
        disk_bytes: last_disk,
        hits: last_events.0,
        misses: last_events.1,
        fork_hits: last_events.2,
        privates: last_events.3,
    }
}

fn bench_forked_worktree_edit(
    trials: usize,
    mods: usize,
    extra_envs: &[(&str, &str)],
    use_hstn: bool,
) -> BenchStats {
    let base_files = synthetic_workspace(mods, 1);
    let edit_files = synthetic_workspace(mods, 999);
    let mut samples = Vec::with_capacity(trials);
    let mut last_disk = 0u64;
    let mut last_events = (0, 0, 0, 0);

    for t in 0..trials {
        let label = if use_hstn {
            format!("fork-hstn-{t}")
        } else {
            format!("fork-stock-{t}")
        };
        let h = CompatHarness::new(&label);
        let a = write_workspace(&h, "wt-a", &base_files);
        let b = write_workspace(&h, "wt-b-edited", &edit_files);
        let ta = h.root.join("target-a");
        let tb = h.root.join("target-b");
        let mut hstn_envs = vec![
            ("CARGO_INCREMENTAL", "1"),
            ("HSTN_VIRTUAL_WS_ROOT", "/hstn-root-ws"),
        ];
        hstn_envs.extend_from_slice(extra_envs);
        let mut stock_envs = vec![("CARGO_INCREMENTAL", "1")];
        stock_envs.extend_from_slice(extra_envs);

        let fill = if use_hstn {
            h.run_cargo_hstn(&a, &ta, &["build"], &hstn_envs)
        } else {
            h.run_cargo_stock(&a, &ta, &["build"], &stock_envs)
        };
        assert!(fill.success, "base build failed: {}", fill.stderr);
        h.clear_run_log();

        let started = Instant::now();
        let edited = if use_hstn {
            h.run_cargo_hstn(&b, &tb, &["build"], &hstn_envs)
        } else {
            h.run_cargo_stock(&b, &tb, &["build"], &stock_envs)
        };
        assert!(edited.success, "edited build failed: {}", edited.stderr);
        samples.push(started.elapsed());

        last_disk = dir_size_bytes(&h.hstn_home) + dir_size_bytes(&tb);
        last_events = summarize_events(&h.read_run_log());
    }

    let (median_ms, min_ms, max_ms) = median_range_ms(samples);
    BenchStats {
        median_ms,
        min_ms,
        max_ms,
        disk_bytes: last_disk,
        hits: last_events.0,
        misses: last_events.1,
        fork_hits: last_events.2,
        privates: last_events.3,
    }
}

fn human_mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

fn print_row(name: &str, stock: &BenchStats, hstn: &BenchStats) {
    let speedup = if hstn.median_ms > 0.0 {
        stock.median_ms / hstn.median_ms
    } else {
        0.0
    };
    println!(
        "| {name} | {:.0} ms ({:.0}..{:.0}) | {:.0} ms ({:.0}..{:.0}) | **{:.2}x** | {} -> {} | hit={} miss={} fork={} priv={} |",
        stock.median_ms,
        stock.min_ms,
        stock.max_ms,
        hstn.median_ms,
        hstn.min_ms,
        hstn.max_ms,
        speedup,
        human_mib(stock.disk_bytes),
        human_mib(hstn.disk_bytes),
        hstn.hits,
        hstn.misses,
        hstn.fork_hits,
        hstn.privates,
    );
}

fn parse_usize_flag(args: &[String], flag: &str, default: usize) -> usize {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let trials = parse_usize_flag(&args, "--trials", 3);
    let worktrees = parse_usize_flag(&args, "--worktrees", 5);
    let mods = parse_usize_flag(&args, "--mods", 16);
    let debug0 = args.iter().any(|a| a == "--debug0");
    let extra_envs: Vec<(&str, &str)> = if debug0 {
        vec![("CARGO_PROFILE_DEV_DEBUG", "0")]
    } else {
        Vec::new()
    };

    if let Err(err) = hstn_compat::OracleBinaries::from_env() {
        eprintln!("hstn_bench: {err}");
        return ExitCode::from(2);
    }

    println!(
        "# Houston (`hstn`) Cross-Platform Benchmark (os={}, arch={}, trials={trials}, worktrees={worktrees}, mods={mods}, debug0={debug0})",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!();
    println!(
        "| Scenario | Stock Cargo (median, range) | Houston `hstn` (median, range) | Speedup | Disk (Stock -> Houston) | Houston Events |"
    );
    println!("| :--- | ---: | ---: | ---: | ---: | :--- |");

    let s1_stock = bench_simultaneous_cold(worktrees, trials, mods, &extra_envs, false);
    let s1_hstn = bench_simultaneous_cold(worktrees, trials, mods, &extra_envs, true);
    print_row(
        &format!("{worktrees}x simultaneous cold worktrees"),
        &s1_stock,
        &s1_hstn,
    );

    let s2_stock = bench_second_checkout_reuse(trials, mods, &extra_envs, false);
    let s2_hstn = bench_second_checkout_reuse(trials, mods, &extra_envs, true);
    print_row("2nd checkout clean reuse", &s2_stock, &s2_hstn);

    let s3_stock = bench_forked_worktree_edit(trials, mods, &extra_envs, false);
    let s3_hstn = bench_forked_worktree_edit(trials, mods, &extra_envs, true);
    print_row("Forked worktree 1-module edit", &s3_stock, &s3_hstn);

    ExitCode::SUCCESS
}

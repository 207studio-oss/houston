# Houston (`hstn`) Benchmarks

All numbers below are direct wall-clock and disk measurements comparing stock `cargo` + `rustc` against Houston (`hstn` + `hstn-rustc` + `hstn-rustc-driver`) on isolated checkouts with identical toolchains and flags.

## Test Environment

- **Host**: Apple Silicon (`macos-aarch64`), 10 CPU cores, 16 GiB unified memory, APFS (`clonefile` CoW supported)
- **Toolchain**: `rustc 1.102.0-nightly`, `cargo 1.102.0-nightly`
- **Build profile**: `dev` with `debug = 0` (`CARGO_PROFILE_DEV_DEBUG=0`) and `--offline`
- **Isolation**: every checkout is a fresh `git archive HEAD` extract with a distinct directory path length and its own empty `CARGO_TARGET_DIR`

---

## 1. Large Production Monolith (218,635 LOC · 552 Crates · 42 Build Scripts)

A real-world 36-member Rust workspace containing a 218k-LOC monolith crate, heavy proc-macros (`serde_derive`, `tokio_macros`, `thiserror_impl`, `tracing_attributes`, `futures_macro`, `rustversion`, `zerocopy_derive`), and C/system build scripts (`libsqlite3-sys`, `zstd-sys`, `blake3`, etc.).

| Scenario | Stock Cargo | Houston (`hstn`) | Speedup | Cache Telemetry |
| :--- | ---: | ---: | ---: | :--- |
| `cargo check` — 2nd worktree (clean target) | 64.32 s | **4.76 s** | **13.5×** | 547/548 crates hit (99.8%), 42/42 `build.rs` hit (100%) |
| `cargo build --lib` — 2nd worktree (full LLVM) | 143.79 s | **4.83 s** | **29.8×** | 544/546 crates hit (99.6%), 42/42 `build.rs` hit (100%) |
| `cargo build --lib` — 3rd worktree, 1-file edit | 143.79 s | **60.18 s** | **2.4×** | 543/546 crates hit, 42/42 `build.rs` hit (`incremental=false` host config) |

### v0.4.0 Warp Remote CAS & Pressure-Aware Cold Build (`-j 10`, `CARGO_INCREMENTAL=0`, `--offline --locked`)

| Workload (590 units, 42 `build.rs`) | Stock LLVM (cold) | Houston v0.4.0 Pure Local Cold (Cranelift + upload) | Houston v0.4.0 Cold Machine via `hstn serve` (empty local `HSTN_HOME` + empty `target`) | Speedup (Cold Machine) |
| :--- | ---: | ---: | ---: | ---: |
| `cargo build --lib` | 106.20 s | 99.28 s (`1.07×`) | **8.93 s** (`542 hit`, `41/42 script-hit`, `0 corrupt` offline) | **11.9×** |

### v0.3.0 Cold `cargo check` Acceleration (`-j 10`, `CARGO_INCREMENTAL=0`, `--offline --locked`)

| Workload | Stock Cargo (cold) | Houston v0.2.0 (cold) | Houston v0.3.0 (100% cold) | Houston v0.3.0 (2nd target warm) |
| :--- | ---: | ---: | ---: | ---: |
| `cargo check` (552 crates, 42 `build.rs`) | 64.10 s | 86.04 s | **63.07 s (1.02× vs Stock cold)** | **2.82 s (22.7×)** |

### v0.2.0 Cold-Build & Streaming Pipelining Re-Measurement (`-j 10`, `CARGO_INCREMENTAL=0`, `--offline --locked`)

| Workload | Stock Cargo (cold) | Houston LLVM (100% cold) | Houston Cranelift (100% cold) | Houston LLVM (2nd worktree warm) |
| :--- | ---: | ---: | ---: | ---: |
| `cargo check` (552 crates, 42 `build.rs`) | 59.09 s | 86.04 s | — | **2.34 s (25.3×)** |
| `cargo build --lib` (552 crates, 42 `build.rs`) | 98.29 s | 105.17 s | **87.37 s (1.13× faster than Stock cold)** | **3.89 s (25.3×)** |

### Key Dogfooding Findings That Unlocked These Numbers

1. **macOS `proc-macro` `LC_ID_DYLIB` cascade**: Apple `ld` embeds the absolute output path into every `proc-macro` `.dylib` by default, causing a 60-crate domino miss (`48.13 s`) across worktrees. Passing `-Wl,-install_name,@rpath/lib<crate>.dylib` for `ObjectFormat::MachO` proc-macros eliminated the cascade and dropped `cargo check` from `48.13 s` to `4.76 s`.
2. **Idle macOS swap serialization**: A fixed 4 GiB swap ceiling falsely triggered memory squeeze on macOS hosts carrying ~6 GiB of inactive background swap while 5+ GiB RAM remained free under `MemoryPressure::Normal`, cutting cold fill time from `194.21 s` to `102.79 s` (`1.89×`) once scaled to `(total_ram / 2).max(4 GiB)` with headroom gating.

---

## 2. Medium Rust+C Workspace (42 Crates · 13 Build Scripts incl. `zstd-sys` & `blake3`)

| Scenario | Stock Cargo | Houston (`hstn`) | Speedup | Cache Telemetry |
| :--- | ---: | ---: | ---: | :--- |
| 2nd worktree clean build | 5.68 s | **0.96 s** | **5.9×** | 40/42 crates hit, 13/13 `build.rs` hit |
| 3rd worktree 1-file edit (`fork-hit`) | 5.68 s | **1.63 s** | **3.5×** | 38 hits, 2 `fork-hit`, 13/13 `build.rs` hit |
| 5× simultaneous cold worktrees (empty cache) | 16.50 s | **15.64 s** | **1.05×** | 159 crate hits, 52/65 exact singleflight `build.rs` hits |

---

## 3. Reproducible Synthetic Swarm Benchmark (`hstn_bench`)

Included in `tests/compat/src/bin/hstn_bench.rs` (3-crate workspace with 64 modules / 1,024 non-inlined functions, 3 trials, 5 parallel worktrees):

```sh
STOCK_RUSTC_BIN="$(rustc +nightly --print sysroot)/bin/rustc" \
HSTN_BIN="$HOME/.local/bin/hstn" \
HSTN_RUSTC_BIN="$HOME/.local/bin/hstn-rustc" \
cargo run --manifest-path tests/compat/Cargo.toml --release --bin hstn_bench -- \
  --mods 64 --debug0 --trials 3 --worktrees 5
```

| Scenario (`--mods 64 --debug0`) | Stock Cargo (median, range) | Houston `hstn` (median, range) | Speedup | Disk (Stock -> Houston) |
| :--- | ---: | ---: | ---: | ---: |
| 5× simultaneous cold worktrees | 714 ms (677..719) | **522 ms** (503..549) | **1.37×** | 42.4 MiB -> **23.5 MiB (-45%)** |
| 2nd checkout clean reuse | 433 ms (385..441) | **44 ms** (43..50) | **9.78×** | 8.5 MiB -> 9.5 MiB |

---

## Honest Limits & Caveats

- **Cold cache fill overhead**: When the CAS store is completely empty and only 1 worktree builds, Houston adds tracing + hashing + artifact ingest overhead compared to a single uncached stock build. Houston pays back immediately on the 2nd worktree, any parallel swarm run, or any clean rebuild.
- **Unpacked Mach-O debuginfo (`debug = 2` / `line-tables-only`)**: On macOS with `split-debuginfo=unpacked`, Apple `ld` records absolute `N_OSO` paths to `.rcgu.o` files inside linked binaries and proc-macros. Houston intentionally pins `Root::Target` for linked targets with debuginfo so debugger paths are never poisoned across checkouts; set `debug = 0` in `[profile.dev]` for maximum cross-worktree sharing of linked targets and proc-macros.
- **In-place single-crate warm edits**: When editing a single 218k-LOC monolith crate repeatedly inside the same checkout, `rustc`'s frontend + incremental load + link phases bound the speedup (~64% of warm time sits outside backend codegen). Houston's largest speedups (10×–30×) target multi-worktree swarms, clean checkouts, C/`build.rs` reuse, and forked warm worktrees.

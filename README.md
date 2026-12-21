<div align="center">

# Houston (`hstn`)

**The Rust compiler driver built for agent swarms and parallel worktrees.**

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-informational.svg)](.github/workflows/ci.yml)
[![Architectures](https://img.shields.io/badge/arch-x86__64%20%7C%20aarch64-informational.svg)](.github/workflows/ci.yml)
[![Zero Fallback](https://img.shields.io/badge/fallback-zero-brightgreen.svg)](#core-design)

*One compile per machine. Instant reuse across every worktree. Zero fallback.*

</div>

---

Traditional `cargo` / `rustc` assumes **1 developer working in 1 checkout**.
Modern engineering runs **N parallel agents (a swarm) across N git worktrees** on the same repository at the same time.

Without Houston, spinning up 5 worktrees compiles the same 500 crates 5 times, re-runs C/C++ `build.rs` scripts 5 times, burns 5× disk space, and triggers swap storms when heavy crates overlap in RAM.

**Houston (`hstn`)** acts as mission control for your Rust builds across **Linux, macOS, and Windows** (stable workspace verified in CI on `linux-x86_64`, `linux-aarch64`, `macos-aarch64`, `windows-x86_64`, and `windows-aarch64`; live compiler driver verified on `linux-x86_64`, `macos-aarch64`, and `windows-x86_64`):
- A **1.2 MB pure-Rust front-end shim** (`hstn-rustc`) answers probes and CAS hits in milliseconds without loading `librustc_driver` (~150 MB).
- **Singleflight coalescing** ensures N concurrent worktrees compile each crate and `build.rs` **once**, while followers wait outside memory leases and replay via atomic new-inode installs (`clonefile` on macOS APFS, `FICLONE` on Linux CoW filesystems, copy + atomic replace on non-CoW filesystems and Windows).
- **Cross-worktree incremental session forking** hydrates the closest trunk incremental session into brand-new worktrees so small diffs skip cold rebuilds.
- **Zero fallback**: every compile ends in a verified CAS replay or one execution of the pinned `hstn-rustc-driver` — never silently retrying or escaping to stock `rustc`. If `hstn-rustc` cannot be found, `hstn cargo` fails explicitly instead of falling back to stock `rustc`.

## Measured Benchmarks

Measured on Apple Silicon (`macos-aarch64`, 16 GiB RAM, APFS, `dev` profile with `debug = 0`). Full methodology and reproduction commands in [docs/BENCHMARKS.md](docs/BENCHMARKS.md).

| Workload | Stock Cargo | Houston (`hstn`) | Speedup | Hit Rate |
| :--- | ---: | ---: | ---: | :--- |
| **218k-LOC monolith `cargo build --lib`** (546 crates, 42 `build.rs`, 2nd worktree) | 143.79 s | **4.83 s** | **29.8×** | 544/546 crates, 42/42 `build.rs` |
| **218k-LOC monolith `cargo check`** (548 crates, 42 `build.rs`, 2nd worktree) | 64.32 s | **4.76 s** | **13.5×** | 547/548 crates, 42/42 `build.rs` |
| **64-module Rust workspace** (`hstn_bench --mods 64 --debug0`, 2nd worktree) | 433 ms | **44 ms** | **9.8×** | 3/3 crates |
| **42-crate Rust+C workspace** (`zstd-sys` + `blake3`, 2nd worktree) | 5.68 s | **0.96 s** | **5.9×** | 40/42 crates, 13/13 `build.rs` |
| **5× simultaneous cold worktrees** (`hstn_bench --mods 64 --debug0`, empty cache) | 714 ms · 42.4 MiB | **522 ms · 23.5 MiB** | **1.37× · -45% disk** | 12/15 singleflight hits |

## Launch Reveal Film

[![Houston v0.1.0 Reveal Film](docs/media/houston-hero.jpg)](docs/media/houston-reveal-v0.1.0.mp4)

> Watch [`docs/media/houston-reveal-v0.1.0.mp4`](docs/media/houston-reveal-v0.1.0.mp4) (1080p60 · 52 s · English narrated).

## How It Works

```mermaid
flowchart LR
    W1["Worktree / Agent 1"] --> S["hstn-rustc (1.2 MB pure-Rust shim)"]
    W2["Worktree / Agent 2"] --> S
    WN["Worktree / Agent N"] --> S
    S -->|"Probe / CAS Hit (1-2 ms, zero dyld)"| CAS["Shared CAS Vault (~/.cache/hstn)"]
    S -->|"Singleflight Miss (1 producer, N-1 replay)"| L["Memory & CPU Lease Gate"]
    L -->|"Fork closest trunk session"| D["hstn-rustc-driver (pinned rustc_private)"]
    D -->|"Verified trace + artifacts + session"| CAS
    CAS -->|"Atomic new-inode clonefile / FICLONE"| W1
    CAS -->|"Atomic new-inode clonefile / FICLONE"| W2
    CAS -->|"Atomic new-inode clonefile / FICLONE"| WN
```

## Why Houston?

| Capability | Stock `cargo` / `rustc` | `sccache` | Houston (`hstn`) |
| :--- | :---: | :---: | :---: |
| Cross-worktree crate reuse | No | Partial | **Yes** (symbolic roots + exact `Read` trace) |
| Zero `librustc_driver` load on hit | N/A | External daemon | **Yes** (1.2 MB pure-Rust shim, zero daemon) |
| Singleflight across N parallel worktrees | No | No | **Yes** (crates + `build.rs`) |
| Cross-worktree `build.rs` / C compile cache | No | Partial (`CC` only) | **Yes** (universal trampoline + `OUT_DIR` replay) |
| macOS `proc-macro` cross-worktree sharing | No (`LC_ID_DYLIB`) | No | **Yes** (`@rpath` install name, zero domino misses) |
| Cross-worktree incremental session forking | No | No | **Yes** (`select_fork_base` + 1-session pruning) |
| Cross-process RAM & pressure admission gate | No | No | **Yes** (Mach VM / Linux PSI+cgroup / Win32) |
| Zero-fallback strict observational parity | Baseline | Fallback wrapper | **Yes** (pinned driver, 30 live oracle tests) |

## Quickstart

Requires a Rust nightly toolchain with `rustc-dev` and `llvm-tools-preview` to build the pinned compiler driver:

```sh
rustup toolchain install nightly --component rustc-dev llvm-tools-preview
```

### macOS & Linux

```sh
./scripts/install.sh
```

`./scripts/install.sh` is a POSIX shell script that builds and installs `hstn`, `hstn-rustc`, and `hstn-rustc-driver` side-by-side into `~/.local/bin` (override with `HSTN_INSTALL_DIR=/path/to/bin`).

### Windows

`scripts/install.sh` is POSIX-only. On native Windows (PowerShell/cmd), build the binaries with `cargo` and place `hstn.exe`, `hstn-rustc.exe`, and `hstn-rustc-driver.exe` in the same directory on your `PATH`:

```powershell
cargo build --release --locked -p hstn
cargo +nightly build --release --locked --manifest-path compiler/hstn-rustc/Cargo.toml --bins
```

### Daily Commands

```sh
hstn doctor                                        # inspect host RAM/pressure, cargo config warnings
hstn status                                        # show live store size, blobs, sessions, RSS peaks
hstn cargo build                                   # drop-in Cargo run via Houston
hstn cargo --virtual-ws --checksum-freshness test  # cross-worktree virtual root + content freshness
hstn cargo --no-reuse check                        # uncached debug run on the exact same driver
hstn du                                            # disk usage breakdown
hstn verify                                        # verify BLAKE3 integrity of every cached blob
hstn gc --cap 8G                                   # enforce hard disk budget
```

## Core Design

- **Zero-fallback single compiler**: Every compilation request ends in either a validated CAS replay or one execution of the pinned `hstn-rustc-driver`. No silent retries with altered flags, no escaping to stock `rustc` on `PATH` (`hstn cargo` errors out if `hstn-rustc` is missing).
- **Evidence-based reuse (`hstn-core`)**: Symbolic roots (`RPath`), explicit `ExternMap` (keeping both `.rlib` and `.rmeta` digests for linked targets), and in-driver `Read` tracing (`File`, `Absent`, `Env`, `RootValue`, plus build-script package-tree and `rerun-if-changed` hashing; `Tree` and `Spans` are also represented in the `hstn-core` domain model for future driver extensions). Only `validate()` can construct a `ValidatedGeneration`.
- **Singleflight crate & `build.rs` coalescing**: Concurrent worktrees hitting the same cold crate or `build.rs` run the producer once while followers wait outside memory leases and replay atomically.
- **Cross-worktree incremental session forking**: Committed `rustc` incremental sessions are snapshotted into immutable CAS blobs, hydrated into new worktrees by maximum file-digest overlap (`select_fork_base`), and pruned to at most one committed session per crate directory.
- **Universal OS PAL (`hstn-sys`)**: All platform-specific code is strictly isolated in `crates/hstn-sys` — new-inode atomic installs (`clonefile` on macOS APFS, `FICLONE` on Linux Btrfs/XFS/bcachefs, copy fallback everywhere), non-inherited file locks (`flock` / `LockFileEx`), memory signals (Mach VM, Linux `/proc/meminfo` + PSI + cgroup v2, Windows `GlobalMemoryStatusEx`), and child `maxrss` tracking (`wait4` / `GetProcessMemoryInfo`).

## Workspace Layout

| Path | Responsibility | Toolchain |
| :--- | :--- | :--- |
| `crates/hstn-core` | Pure domain model (`RPath`, `ProbeId`, `Read`, `Generation`, `Session`, `View`, `Phase`, `validate()`, binary codec) — zero OS/IO | Stable Rust |
| `crates/hstn-sys` | Sole `#[cfg(target_os)]` PAL: new-inode atomic install, locks, memory pressure, child `maxrss`, host profile | Stable Rust |
| `crates/hstn-runtime` | Immutable `CasStore`, `FsOracle`, singleflight coalescing, cross-process `LeaseTable`/`RssStore`, forkable sessions, GC | Stable Rust |
| `crates/hstn` | Universal `hstn` CLI (`status`, `du`, `gc`, `doctor`, `verify`, `cargo`) | Stable Rust |
| `compiler/hstn-rustc` | 1.2 MB pure-Rust `hstn-rustc` shim + build-script trampoline + pinned `hstn-rustc-driver` (`rustc_private`) | Nightly (`rustc-dev`) |
| `tests/compat` | Standalone 30-test observational-equivalence oracle vs stock `rustc`, mutation regressions, singleflight, proc-macro reuse, and `hstn_bench` | Stable Rust |

## Verification & Reproducing Benchmarks

### Stable Workspace & Leak Check

```sh
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

### Live Observational Equivalence Suite (`tests/compat`)

Runs 30 live tests against installed binaries with stock `rustc` stripped from `PATH`:

```sh
STOCK_RUSTC_BIN="$(rustc +nightly --print sysroot)/bin/rustc" \
HSTN_BIN="$HOME/.local/bin/hstn" \
HSTN_RUSTC_BIN="$HOME/.local/bin/hstn-rustc" \
cargo test --manifest-path tests/compat/Cargo.toml --locked
```

### Cross-Platform Native Benchmark (`hstn_bench`)

```sh
STOCK_RUSTC_BIN="$(rustc +nightly --print sysroot)/bin/rustc" \
HSTN_BIN="$HOME/.local/bin/hstn" \
HSTN_RUSTC_BIN="$HOME/.local/bin/hstn-rustc" \
cargo run --manifest-path tests/compat/Cargo.toml --release --bin hstn_bench -- --mods 64 --debug0 --trials 3 --worktrees 5
```

### Release Build & Binary Leak Check (POSIX)

`sh release/build.sh` is a POSIX helper (currently run on macOS CI; requires `sh`, `strings`, and `shasum`) that builds `hstn` with `--remap-path-prefix` for local home, cargo, rustup, and checkout paths, then runs `release/leak-check.sh` to verify zero private strings appear in shipped binaries.

## Documentation & Community

- [docs/BENCHMARKS.md](docs/BENCHMARKS.md) — full benchmark methodology, hardware specs, and caveats
- [CHANGELOG.md](CHANGELOG.md) — release history (`v0.1.0`)
- [CONTRIBUTING.md](CONTRIBUTING.md) — architecture boundaries, mutation-test rule, and PR checklist
- [SECURITY.md](SECURITY.md) — private vulnerability reporting

## License

MIT. See [LICENSE](LICENSE).

<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/houston-banner-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/media/houston-banner-light.svg">
  <img alt="Houston (hstn) — The zero-fallback Rust compiler driver & Warp Remote CAS built for agent swarms" src="docs/media/houston-banner-light.svg" width="100%">
</picture>

<br/>

[![CI](https://github.com/207studio-oss/houston/actions/workflows/ci.yml/badge.svg)](https://github.com/207studio-oss/houston/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/207studio-oss/houston?color=cc5a3c&label=release)](https://github.com/207studio-oss/houston/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-informational.svg)](.github/workflows/ci.yml)
[![Architectures](https://img.shields.io/badge/arch-x86__64%20%7C%20aarch64-informational.svg)](.github/workflows/ci.yml)
[![Zero Fallback](https://img.shields.io/badge/fallback-zero-brightgreen.svg)](docs/ARCHITECTURE.md#zero-fallback-single-driver-guarantee)

<p>
  <a href="#quickstart">Quickstart</a> &nbsp;·&nbsp;
  <a href="#measured-benchmarks">Benchmarks</a> &nbsp;·&nbsp;
  <a href="#warp-remote-cas-hstn-serve">Warp Remote CAS</a> &nbsp;·&nbsp;
  <a href="#architecture">Architecture</a> &nbsp;·&nbsp;
  <a href="docs/CLI.md">CLI Reference</a> &nbsp;·&nbsp;
  <a href="#launch-reveal-film">Reveal Film</a>
</p>

*One compile per machine — or per team. Instant reuse across every worktree and cold runner. Zero fallback.*

</div>

---

## Why Houston?

Traditional `cargo` / `rustc` assumes **1 developer working in 1 checkout**.
Modern engineering runs **N parallel AI agents (a swarm) across N git worktrees** — plus ephemeral cold CI runners — on the same repository at the same time.

Without Houston, spinning up 5 worktrees compiles the same 550 crates 5 times, re-runs C/C++ `build.rs` scripts (`libsqlite3-sys`, `aws-lc-sys`, `zstd-sys`) 5 times, burns 5× disk space, and triggers swap storms when heavy crates overlap in RAM.

**Houston (`hstn`)** is mission control for Rust builds across **macOS, Linux, and Windows (`x86_64` and `aarch64`)**:

- **1.2 MB Pure-Rust Front-End Shim (`hstn-rustc`)** — answers Cargo probes and CAS hits in 1–2 ms with zero `librustc_driver` (~150 MB) load and zero background daemon required.
- **Singleflight Coalescing + CoW Replay** — N concurrent worktrees compile each crate and `build.rs` **once**; followers wait outside memory leases and materialize outputs via atomic copy-on-write clones (`clonefile` / `FICLONE`).
- **Built-in Warp Remote CAS (`hstn serve`)** — zero-dependency HTTP/1.1 Keep-Alive CAS server sharing both compiled crates and portable `build.rs` `OUT_DIR` artifacts with 4-worker parallel BLAKE3 verification, cutting **100% cold machines** by **11.9×**.
- **Pressure-Aware Admission & Session Forking** — cross-process RAM/pressure scheduler (Mach VM, Linux PSI/cgroup v2, Win32) with adaptive `-Z threads` tail boosting and cross-worktree incremental session forking.
- **Zero Fallback** — every invocation ends in a validated CAS replay or one execution of the pinned `hstn-rustc-driver`. Never silently retries with altered flags or escapes to stock `rustc`.

---

## Measured Benchmarks

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/benchmarks-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/media/benchmarks-light.svg">
  <img alt="Houston v0.4.0 measured benchmark speedups vs Stock Cargo" src="docs/media/benchmarks-light.svg" width="100%">
</picture>

Measured on Apple Silicon (`macos-aarch64`, 10 cores, 16 GiB RAM, APFS, `dev` profile with `debug = 0`). Full methodology, hardware details, and honest limits in **[docs/BENCHMARKS.md](docs/BENCHMARKS.md)**.

| Workload | Stock Cargo | Houston (`hstn`) | Speedup | Verified Telemetry |
| :--- | ---: | ---: | ---: | :--- |
| **218k-LOC monolith `cargo build --lib`** (546 crates, 42 `build.rs`, 2nd worktree) | 143.79 s | **4.83 s** | **29.8×** | 544/546 crates, 42/42 `build.rs` |
| **218k-LOC monolith `cargo check`** (552 crates, 42 `build.rs`, 2nd clean target / 100% cold) | 64.10 s | **2.82 s** warm / **63.07 s** cold | **22.7×** / **1.02×** | 551/552 crates, 42/42 `build.rs` |
| **218k-LOC monolith cold machine via `hstn serve`** (590 units, empty local cache + `target`) | 106.20 s | **8.93 s** | **11.9×** | 542 crates, 41/42 `build.rs` · `0 corrupt` offline |
| **64-module Rust workspace** (`hstn_bench --mods 64 --debug0`, 2nd worktree) | 433 ms | **44 ms** | **9.8×** | 3/3 crates |
| **42-crate Rust+C workspace** (`zstd-sys` + `blake3`, 2nd worktree) | 5.68 s | **0.96 s** | **5.9×** | 40/42 crates, 13/13 `build.rs` |
| **5× simultaneous cold worktrees** (`hstn_bench --mods 64 --debug0`, empty cache) | 714 ms · 42.4 MiB | **522 ms · 23.5 MiB** | **1.37× · −45% disk** | 12/15 singleflight hits |

<details>
<summary><strong>Reproduce locally with the built-in cross-platform benchmark (<code>hstn_bench</code>)</strong></summary>

```sh
STOCK_RUSTC_BIN="$(rustc +nightly --print sysroot)/bin/rustc" \
HSTN_BIN="$HOME/.local/bin/hstn" \
HSTN_RUSTC_BIN="$HOME/.local/bin/hstn-rustc" \
cargo run --manifest-path tests/compat/Cargo.toml --release --bin hstn_bench -- \
  --mods 64 --debug0 --trials 3 --worktrees 5
```

</details>

---

## Launch Reveal Film

<div align="center">

[![Houston v0.4.0 Reveal Film](docs/media/houston-hero.jpg)](docs/media/houston-reveal-v0.4.0.mp4)

> Watch **[`docs/media/houston-reveal-v0.4.0.mp4`](docs/media/houston-reveal-v0.4.0.mp4)** · 1080p60 · 52 s · English narrated.

</div>

---

## Quickstart

### Option 1: GitHub Actions (Recommended for CI)

```yaml
- uses: 207studio-oss/houston@v1
  with:
    cache-key: ci
    cap: 10G
- run: hstn cargo test --workspace --locked
```

Installs SHA256-verified prebuilt binaries for all 6 GitHub-hosted runner platforms (`linux-x86_64`, `linux-aarch64`, `macos-aarch64`, `macos-x86_64`, `windows-x86_64`, `windows-aarch64`), aligns the exact pinned nightly sysroot side-by-side without replacing `stable` (`clippy`/`fmt`), and caches `HSTN_HOME` via `actions/cache@v6`.

### Option 2: Prebuilt 6-Host Releases

Download prebuilt archives with `SHA256SUMS.txt` from **[GitHub Releases](https://github.com/207studio-oss/houston/releases/latest)** for:
`macos-aarch64` · `macos-x86_64` · `linux-x86_64` · `linux-aarch64` · `windows-x86_64` · `windows-aarch64`.

Extract `hstn`, `hstn-rustc`, and `hstn-rustc-driver` side-by-side into `~/.local/bin` (or `%USERPROFILE%\.local\bin` on Windows) and verify with `hstn doctor`.

### Option 3: Build & Install from Source

Requires a Rust nightly toolchain with `rustc-dev` and `llvm-tools-preview` to compile the pinned driver:

<table>
<tr>
<th>macOS / Linux</th>
<th>Windows (PowerShell)</th>
</tr>
<tr>
<td>

```sh
rustup toolchain install nightly \
  --component rustc-dev llvm-tools-preview
./scripts/install.sh
```

</td>
<td>

```powershell
rustup toolchain install nightly `
  --component rustc-dev llvm-tools-preview
.\scripts\install.ps1
```

</td>
</tr>
</table>

Both installers build and install `hstn`, `hstn-rustc`, and `hstn-rustc-driver` side-by-side into `~/.local/bin` (`%USERPROFILE%\.local\bin` on Windows; override with `HSTN_INSTALL_DIR`).

### Run Any Cargo Command Through Houston

```sh
hstn doctor                                 # verify host profile, RAM/pressure, and remote health
hstn cargo build                            # drop-in Cargo build with local CAS + singleflight
hstn cargo check                            # 1.02× cold, 22.7× across clean targets/worktrees
hstn cargo --backend=cranelift build        # opt-in Cranelift dev backend (proc-macros stay LLVM)
hstn status                                 # inspect live store size, blobs, sessions, RSS peaks
hstn gc --cap 8G                            # evict least-recently-hit entries down to a disk budget
```

Full flags and `HSTN_*` environment variables are documented in **[docs/CLI.md](docs/CLI.md)**. Unknown arguments and invalid `HSTN_*` values are errors, never ignored.

---

## Warp Remote CAS (`hstn serve`)

Share verified Rust crates **and** portable `build.rs` C/C++ builds across CI runners, dev containers, and brand-new laptops with zero external dependencies:

```sh
# 1. Start the built-in HTTP/1.1 Keep-Alive CAS server on any team host or CI box
hstn serve --bind 127.0.0.1:7878 --dir /srv/hstn-cas --token "$TOKEN"

# 2. Seed from CI or a warm workstation (read-write)
HSTN_REMOTE_URL=http://127.0.0.1:7878 HSTN_REMOTE_WRITE=1 HSTN_REMOTE_TOKEN="$TOKEN" \
  hstn cargo build

# 3. Any cold machine or new worktree replays in seconds (read-only by default)
HSTN_REMOTE_URL=http://127.0.0.1:7878 HSTN_REMOTE_TOKEN="$TOKEN" \
  hstn cargo build
```

See **[docs/REMOTE_CAS.md](docs/REMOTE_CAS.md)** for the HTTP wire protocol, GitHub Actions setup, authentication & transport security policy, and `file://` shared-volume mode.

---

## Architecture

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/architecture-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/media/architecture-light.svg">
  <img alt="Houston v0.4.0 architecture schematic" src="docs/media/architecture-light.svg" width="100%">
</picture>

Deep technical walkthrough in **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)**.

### Capability Comparison

| Capability | Stock `cargo` / `rustc` | `sccache` | Houston (`hstn` v0.4) |
| :--- | :---: | :---: | :---: |
| Cross-worktree crate reuse | No | Partial | **Yes** (symbolic roots + exact `Read` trace) |
| Zero `librustc_driver` load on hit | N/A | External daemon | **Yes** (1.2 MB pure-Rust shim, zero daemon) |
| Singleflight across N parallel worktrees | No | No | **Yes** (crates + `build.rs` deduplicated) |
| Cross-worktree & remote `build.rs` / C cache | No | Partial (`CC` only) | **Yes** (universal trampoline + `OUT_DIR` replay) |
| Built-in zero-dependency Remote CAS server | No | External S3/Redis | **Yes** (`hstn serve` HTTP/1.1 Keep-Alive) |
| macOS `proc-macro` cross-worktree sharing | No (`LC_ID_DYLIB`) | No | **Yes** (`@rpath` install name, zero domino misses) |
| Cross-worktree incremental session forking | No | No | **Yes** (`select_fork_base` + LRU session GC) |
| Cross-process RAM & pressure admission gate | No | No | **Yes** (Mach VM / Linux PSI+cgroup / Win32) |
| Zero-fallback strict observational parity | Baseline | Fallback wrapper | **Yes** (pinned driver, 78 live/unit tests) |

### Workspace Layout

| Crate / Path | Responsibility | Toolchain |
| :--- | :--- | :--- |
| [`crates/hstn-core`](crates/hstn-core) | Pure domain model (`RPath`, `ProbeId`, `Read`, `Generation`, `Session`, `View`, `validate()`, codec) — zero OS/IO | Stable Rust |
| [`crates/hstn-sys`](crates/hstn-sys) | Sole `#[cfg(target_os)]` OS PAL: CoW atomic install, locks, memory pressure, child `maxrss`, Win32 `FileStamp` | Stable Rust |
| [`crates/hstn-runtime`](crates/hstn-runtime) | `CasStore`, `DigestCache`, singleflight, `LeaseTable`/`RssStore`, `RemoteCas`, `hstn serve`, forkable sessions, LRU GC | Stable Rust |
| [`crates/hstn`](crates/hstn) | Universal CLI (`status`, `du`, `gc`, `doctor`, `verify`, `serve`, `cargo`) | Stable Rust |
| [`compiler/hstn-rustc`](compiler/hstn-rustc) | 1.2 MB pure-Rust `hstn-rustc` shim + `build.rs` trampoline + pinned `hstn-rustc-driver` (`rustc_private`) | Nightly (`rustc-dev`) |
| [`tests/compat`](tests/compat) | Live observational-equivalence oracle vs stock `rustc` (stock stripped from `PATH`), mutation regressions, `hstn_bench` | Stable Rust |

---

## Verification

```sh
# Stable workspace unit tests + strict Clippy
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings

# Live observational equivalence suite (runs with stock rustc stripped from PATH)
STOCK_RUSTC_BIN="$(rustc +nightly --print sysroot)/bin/rustc" \
HSTN_BIN="$HOME/.local/bin/hstn" \
HSTN_RUSTC_BIN="$HOME/.local/bin/hstn-rustc" \
cargo test --manifest-path tests/compat/Cargo.toml --locked
```

`sh release/build.sh` builds `hstn` with `--remap-path-prefix` for local home, cargo, rustup, and checkout paths, then runs `release/leak-check.sh` to verify zero private strings appear in shipped binaries.

---

## Documentation & Community

| Document | Description |
| :--- | :--- |
| **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)** | Domain model, `Read` evidence tracing, OS PAL isolation, scheduler, and session forking |
| **[docs/REMOTE_CAS.md](docs/REMOTE_CAS.md)** | Operating `hstn serve`, CI caching pipelines, HTTP/1.1 protocol, and security policy |
| **[docs/CLI.md](docs/CLI.md)** | Complete command reference, flags, and `HSTN_*` environment variables |
| **[docs/BENCHMARKS.md](docs/BENCHMARKS.md)** | Full benchmark suite, methodology, hardware specs, and honest limits |
| **[CHANGELOG.md](CHANGELOG.md)** | Release history (`v0.1.0` → `v0.4.0`) |
| **[CONTRIBUTING.md](CONTRIBUTING.md)** | Architecture boundaries, mutation-test rule, and PR checklist |
| **[SECURITY.md](SECURITY.md)** | Threat model and private vulnerability reporting |
| **[CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)** | Community standards (Contributor Covenant 2.1) |

## License

MIT. See [LICENSE](LICENSE).

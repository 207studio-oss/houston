# Changelog

All notable changes to Houston (`hstn`) are documented in this file.

## [0.1.0] - 2026-12-21

### Added
- **Pure-Rust domain model (`hstn-core`)**: Symbolic roots (`RPath`), `UnitSpec`/`UnitId`, `ProbeSpec`/`ProbeId`, `ExternMap`, `Read` evidence tracing (`File`, `Absent`, `Env`, `Tree`, `RootValue`, `Spans`), `Generation`/`ValidatedGeneration`, `Session` fork selection (`select_fork_base`), `View`, memory admission model (`evaluate_admission`, `RssPredictor`), and binary codec.
- **Universal OS PAL (`hstn-sys`)**: Isolated platform abstraction layer for Linux, macOS, and Windows (`x86_64` and `aarch64`) providing new-inode atomic installs (`clonefile` / `FICLONE` / copy), non-inherited file locks (`flock` / `LockFileEx`), memory pressure & budget snapshots (Mach VM, Linux `/proc/meminfo` + PSI + cgroup v2, Windows `GlobalMemoryStatusEx`), child `maxrss`, and host profile detection.
- **Runtime & CLI (`hstn-runtime`, `hstn`)**: Content-addressed immutable `CasStore` with BLAKE3 verification and auto-heal, `FsOracle`, cross-process singleflight coalescing, cross-process `LeaseTable` and `RssStore`, forkable incremental session snapshots & lock-safe pruning, garbage collection (`hstn gc`), integrity verification (`hstn verify`), diagnostics (`hstn doctor`), and `hstn cargo [--no-reuse] [--virtual-ws] [--checksum-freshness]`.
- **Zero-fallback compiler driver (`compiler/hstn-rustc`)**:
  - 1.2 MB pure-Rust front-end shim (`hstn-rustc`) with zero `librustc_driver` dynamic linkage, probe cache, and atomic event logging.
  - Pinned `hstn-rustc-driver` (`rustc_private`) with `FileLoader` read/absent tracing and `env_depinfo` / output capture.
  - Universal cross-OS singleflight build-script trampoline & CAS cache (`buildscript.rs`) covering `OUT_DIR` artifacts, `cargo:rerun-if-changed`, `cargo:rerun-if-env-changed`, and baked-path pinning.
  - Mach-O `proc-macro` `@rpath` install-name normalization eliminating cross-worktree `LC_ID_DYLIB` domino misses.
- **Verification & OSS tooling**:
  - 30 live observational-equivalence, mutation, singleflight, session-fork, checksum-freshness, proc-macro, and build-script cache tests (`tests/compat`) run with stock `rustc` stripped from `PATH`.
  - Native cross-platform benchmark runner (`hstn_bench`), 1-line installer (`scripts/install.sh`), release binary leak-check (`release/build.sh`), and 5-host + 3-OS driver CI (`.github/workflows/ci.yml`).

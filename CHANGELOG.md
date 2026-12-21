# Changelog

All notable changes to Houston (`hstn`) are documented in this file.

## [0.2.0] - 2026-12-21

### Added
- **Real-time streaming driver transport**: Line-atomic `stderr` pumping and 32 KiB `stdout` streaming in `hstn-rustc` restore Cargo `.rmeta` pipelining while draining pipes safely past `BrokenPipe`.
- **Single-pass CoW CAS ingest & `DigestCache`**: `CasStore::put_file_and_scan` combines CoW staging (`clonefile`/`FICLONE`/copy), 64 KiB streaming BLAKE3 hashing, and overlapping `memchr::memmem` chunk-boundary taint scanning; sharded 88-byte `DigestCache` accelerates repeated `--extern` and linker/native-lib hashing with `dev`/`ino`/`size`/`mtime_ns`/`ctime_ns` validation.
- **Thread-aware scheduling & dynamic tail `-Z threads` boosting**: `LeaseTable` accounts for active thread budgets (`Σ threads ≤ cpu_slots`) with a 15 s starvation guard and 10% `RssStore` write throttling; low-concurrency tail workspace crates automatically boost `-Z threads` (overridable via `HSTN_TAIL_THREADS`).
- **Opt-in fast cold-build CLI flags**: `hstn cargo --backend=cranelift` (keeping proc-macros/build scripts on LLVM for consistency) and `--fast-linker` (explicit opt-in, zero silent fallback).
- **Real linker & native static-bundle keying**: `ProbeSpec` hashes resolved explicit/`PATH` linkers, linker environment signals, and `-l static=` native archives while fixing `--test`/`--emit` `is_linked` classification.
- **Expanded live verification**: 35 live `tests/compat` tests (5 new regressions covering `NUM_JOBS`, native static archive mutation, tail-thread boost reuse, linker replacement/`PATH` switches, and Cranelift/LLVM cache isolation) plus 28 workspace tests and 5 driver unit tests.

### Fixed
- **Zero-fallback CLI enforcement**: `hstn cargo` validates that `hstn-rustc` is executable and neutralizes inherited/configured `RUSTC_WRAPPER`, `CARGO_BUILD_RUSTC*`, and `RUSTC_WORKSPACE_WRAPPER` overrides.
- **GC blob pinning**: `CasStore::gc()` now pins incremental session blobs and build-script result/output blobs, and `ingest_traced_compile` holds a shared GC lease during publication.
- **Windows & CI portability**: Windows `LockFileEx` byte offset (`0x4000_0000`) + lock-before-remove `LeaseGuard::drop`, Windows verbatim/JSON-escaped (`_ESC`) path tokenization & restoration, Windows COFF driver `PATH` propagation, Windows Clippy compliance, and `macos-15` CI matrix.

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

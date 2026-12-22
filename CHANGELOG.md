# Changelog

All notable changes to Houston (`hstn`) are documented in this file.

## [0.4.1] - 2026-12-22

### Added
- **Composite GitHub Action (`207studio-oss/houston@v0.4.1`)**: Downloads SHA256-verified prebuilt 6-host binaries (including `x86_64-apple-darwin`), installs the exact pinned nightly sysroot (`nightly-2026-12-22`) side-by-side without clobbering `stable` (`clippy`/`fmt`), caches `HSTN_HOME` + Cargo registry via `actions/cache@v4`, and supports optional extra targets, Cranelift, and Warp Remote CAS.
- **Rolling incremental session cap & O(1) usage hint**: Caps per-unit fork records via `HSTN_MAX_UNIT_SESSIONS`, maintains atomic store-size hints for sub-second `hstn status` / `hstn doctor`, and runs non-blocking auto-GC after `hstn cargo` when usage exceeds `1.25 * HSTN_CAP`.
- **Default hit/fork/miss telemetry**: `hstn cargo` prints `hit=N fork=N miss=N` in its single-line summary without needing a manual `HSTN_RUN_LOG`.

### Fixed
- **Toolchain alignment (`RUSTDOC` + sysroot `cargo`)**: Automatically resolves `cargo` and `rustdoc` from `hstn-rustc`'s pinned sysroot (eliminating `E0514` doc-test mismatches and `-Z` channel errors) and bypasses `#!` shell-script wrappers in `PATH`.
- **Incremental session lock isolation**: Scopes session snapshot, fork hydration, and pruning strictly to the unit's `crate_dir` and skips directories holding active `.lock` files.
- **Windows Clippy cleanliness**: Scoped Unix-only wrapper-script test variable inside `#[cfg(unix)]`.

## [0.4.0] - 2026-12-22

### Added
- **Built-in `hstn serve` CAS Server**: Zero-dependency multi-threaded HTTP/1.1 Keep-Alive CAS daemon (`hstn serve [--bind HOST:PORT] [--dir DIR] [--token TOK]`) serving `/v1/blobs/`, `/v1/probes/`, `/v1/scripts/`, and `/v1/health` with BLAKE3 upload verification, atomic server-side index merging, `HEAD` deduplication, and optional constant-time Bearer token authentication.
- **Remote `build.rs` Execution Cache**: `buildscript.rs` now pulls and pushes portable `build.rs` execution entries and `OUT_DIR` blobs via Remote CAS (`/v1/scripts/<key>/...`) with local input validation (`rerun-if-changed`, `rerun-if-env-changed`, package scan) and strict `OUT_DIR` path-traversal rejection.
- **Warp Remote CAS Transport**: `RemoteCas` upgraded to persistent HTTP/1.1 Keep-Alive (`TCP_NODELAY`), `HEAD`-before-`PUT` blob deduplication, and 4-worker parallel BLAKE3-verified blob prefetching — cutting a 100% cold machine (`EMPTY` local `HSTN_HOME` + `EMPTY` `CARGO_TARGET_DIR`) build of the 590-unit (218k-LOC) monolith from `106.20 s` (Stock) to **`8.93 s` (11.9×)** with `542` crate hits and `41/42` remote `build.rs` hits (`0 corrupt` on offline `hstn verify`).

### Fixed & Performance
- **Pressure-aware admission scheduler**: Replaced binary `Warn` serialization in `sched.rs` with graduated `admission_cpu_slots()` (`Critical` -> 1, `Warn` -> 50%–75% of slots, `Normal` -> 100%) and added `LeaseTable::admit_adaptive()` to step down requested frontend threads immediately on `CpuSlotsFull` instead of stalling 15 s — eliminating a `240.21 s` macOS `Warn`-pressure regression (`240.21 s -> 99.28 s` pure cold build).
- **Dynamic tail frontend threading**: Enabled adaptive `-Z threads` scaling for both `build` and `check` (up to 8 threads for solo workspace tail crates, capped automatically under memory pressure, overridable up to 16 via `HSTN_TAIL_THREADS`).

## [0.3.1] - 2026-12-22

### Fixed
- **LRU cap enforcement in `CasStore::gc()`**: Previously `gc()` placed all `sessions` and `buildscripts` blobs into the permanent `pinned` set and pinned any generation sharing a single blob (including the empty 0-byte `spans` blob), causing `hstn gc --cap <SIZE>` to evict 0 entries on active stores. `gc()` now reserves permanent pinning strictly for explicit `active_roots` and saved `views` (matching `rmeta`/`members`/`debug`/`debug_roots`, never empty `spans`), while reference-counting and LRU-evicting `sessions` (with dead fork-index cleanup), `buildscripts`, and `generations` down to 80% of cap whenever store usage exceeds cap.
- **Session snapshot & hydration GC lease safety**: `snapshot_incremental_session` and `hydrate_best_fork_session` now acquire `shared_gc_lease()` so concurrent `hstn gc` cannot race with in-flight incremental session operations.
- **CLI diagnostics**: `hstn gc` reports removed `sessions` and `buildscripts` counts alongside `generations` and `blobs`, and `hstn doctor` warns when store size exceeds `HSTN_CAP`.

## [0.3.0] - 2026-12-21

### Added
- **Optional Remote CAS (`HSTN_REMOTE_URL`)**: Zero-dependency `file://` and `http://` (over `std::net::TcpStream`) shared cache backend with `HSTN_REMOTE_WRITE=1`, `HSTN_REMOTE_TOKEN`, strict BLAKE3 verification, bounded response/generation budgets, 15 s negative-health cooldown, manifest validation on replay, and live remote health reporting in `hstn status` / `hstn doctor`.
- **Conservative Linux ELF `debug != 0` cross-worktree sharing**: Linked non-incremental Linux ELF targets emit `--remap-path-scope=debuginfo,object` (`DebugSharing::RemappedElf`) with byte-level taint verification as the final gate, while Mach-O (`N_OSO`) and Windows PDB remain safely pinned to `Root::Target`.
- **Native Windows Win32 `FileStamp` & driver PAL**: `crates/hstn-sys` now computes real NTFS `FileStamp` via `CreateFileW`, `GetFileInformationByHandle`, `GetFileInformationByHandleEx(FileBasicInfo)` (`ChangeTime`), `GetVolumeInformationByHandleW`, and `GetDriveTypeW` (`DRIVE_FIXED`), unlocking `DigestCache` on Windows, alongside PAL `configure_driver_environment` for cross-OS driver library resolution.
- **Native Windows installer & 5-host prebuilt release pipeline**: Added `scripts/install.ps1`, hardened `scripts/install.sh` with `--locked`, upgraded CI actions to Node 24 (`actions/checkout@v7`), expanded the live `compiler-driver` CI matrix to all 5 hosts (`linux-x86_64`, `linux-aarch64`, `macos-aarch64`, `windows-x86_64`, `windows-aarch64`), and added `.github/workflows/release.yml` with relocated sysroot smoke tests and `SHA256SUMS.txt`.

### Performance
- **Cold `cargo check` acceleration**: Eliminated O(N²) `RssStore` JSON lock contention via O(1) sharded 51-byte binary records, switched active leases and `CompileTrace` to compact binary formats (`HLSE` / `HSTNTR01`), added `EmitClass::CheckMetadata` with single-read inline `.rmeta` hash+scan (up to 16 MiB) and fast-path empty-probe / store open checks, and scaled macOS idle-swap headroom cleanly — cutting 552-crate monolith 100% cold `cargo check` from `86.04 s` (`v0.2.0`) to `63.07 s` (matching/beating Stock `64.10 s`, while warm clean-target check hits `2.82 s` / 22.7×).

### Security & Hardening
- **Replay manifest validation**: `replay_generation` validates all output roots (`Root::Target` only), member declarations, executable flags, and symlink-safe destinations before writing any output.
- **Lease & Remote CAS hardening**: Serialized lease creation/cleanup under `coord.lock`, enforced HTTP host/prefix/token validation and loopback-default plaintext-token policy, acquired GC leases prior to remote blob checks, and enforced bounded trace/file reads.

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

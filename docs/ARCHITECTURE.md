# Houston (`hstn`) Architecture

Houston is a zero-fallback Rust compiler driver, singleflight build runtime, and content-addressed storage (CAS) engine built for parallel git worktrees, AI agent swarms, and cold CI runners across macOS, Linux, and Windows (`x86_64` and `aarch64`).

---

## Design Invariants

1. **Zero-Fallback Single Driver**: Every invocation terminates in either a cryptographically validated CAS replay or one execution of the pinned `hstn-rustc-driver`. Houston never silently retries with altered flags and never escapes to stock `rustc` on `PATH`.
2. **Evidence-Based Reuse**: Reuse is never guessed from timestamps or path heuristics alone. Every cached compilation carries an explicit `Read` trace (`File`, `Absent`, `Env`, `RootValue`) recorded inside the compiler's `FileLoader` and environment hooks. Only `hstn_core::validate()` can construct a `ValidatedGeneration`.
3. **Strict Crate & OS PAL Separation**:
   - `crates/hstn-core`: pure domain types, keying, admission math, validation, and binary codec — zero filesystem or OS imports.
   - `crates/hstn-sys`: the sole crate allowed to contain `#[cfg(target_os)]`, `#[cfg(unix)]`, or `#[cfg(windows)]` code.
   - `crates/hstn-runtime`: store, leases, singleflight, `RemoteCas`, `hstn serve`, sessions, and GC — strictly OS-agnostic on top of `hstn-sys`.
   - `compiler/hstn-rustc`: `hstn-rustc` (1.2 MB pure-Rust shim, zero `librustc_driver` linkage) + `hstn-rustc-driver` (pinned `rustc_private` binary).

---

## Execution Lifecycle

### 1. Fast-Path 1.2 MB Front-End Shim (`hstn-rustc`)

Cargo invokes `RUSTC` hundreds of times per build — for version/target probes (`-vV`, `--print cfg`, `--print target-libdir`) and for every crate unit. Loading `librustc_driver` (~150 MB) on every probe or cache hit wastes tens of milliseconds of dynamic linker overhead per call.

`hstn-rustc` is a pure-Rust static front-end (~1.2 MB):
- **Probe cache**: Recognizes read-only Cargo probe queries and answers them in ~1 ms from local CAS without spawning the driver.
- **Plan & symbolic root mapping (`plan.rs`)**: Normalizes paths into symbolic roots (`Root::Ws`, `Root::Target`, `Root::CargoHome`, `Root::Sysroot`), classifies the unit (`EmitClass::CheckMetadata`, linked vs unlinked, `DebugSharing`), hashes resolved linkers and `-l static=` native bundles, and checks `DigestCache` (88-byte sharded records validated by OS `FileStamp`).
- **CAS hit replay**: If local CAS (or `RemoteCas` via `hstn serve`) holds a `Generation` whose `Read` trace validates against the live filesystem via `FsOracle`, `hstn-rustc` materializes outputs using atomic new-inode CoW clones (`clonefile` on macOS APFS, `FICLONE` on Linux Btrfs/XFS/bcachefs, copy fallback everywhere), replays exact stdout/stderr, and exits in milliseconds.

### 2. Singleflight Coalescing & Pressure-Aware Admission

When multiple worktrees request the same uncached `ProbeId` simultaneously:
1. One process acquires the singleflight lock for that `ProbeId` (for both Rust crates and `build.rs` scripts).
2. Followers release any held memory lease and wait on the singleflight lock. When the producer commits the `Generation`, followers immediately validate and replay via CoW instead of compiling the crate N times.
3. Producers pass through the cross-process **Pressure-Aware Admission Gate** (`crates/hstn-runtime/src/sched.rs` & `leases.rs`):
   - Reads live host memory & pressure via `hstn-sys` (Mach VM on macOS, `/proc/meminfo` + PSI + cgroup v2 on Linux, `GlobalMemoryStatusEx` on Windows).
   - Computes graduated `admission_cpu_slots()` (`Normal` → 100%, `Warn` → 50%–75%, `Critical` → 1 slot) and calls `LeaseTable::admit_adaptive()` so solo tail crates can scale up `-Z threads` (up to 8 by default) while stepping down gracefully under contention without stalling.
   - Tracks per-crate peak RSS in O(1) sharded 51-byte binary `RssStore` files to prevent overlapping giant crates from triggering swap storms.

### 3. Pinned Driver Execution & Exact Tracing (`hstn-rustc-driver`)

On a true cache miss, `hstn-rustc` spawns the sibling `hstn-rustc-driver` binary:
- **Streaming `.rmeta` pipelining**: `hstn-rustc` pumps line-atomic `stderr` (Cargo JSON artifact notifications) and 32 KiB `stdout` chunks in real time so downstream crates start immediately as soon as `.rmeta` is ready.
- **`FileLoader` tracing**: Wraps `rustc_span::source_map::FileLoader` to record every existing file read (`Read::File`) and negative lookup (`Read::Absent`), plus `env!`/`option_env!` reads (`Read::Env`).
- **Single-pass CoW ingest & taint scan**: `CasStore::put_file_and_scan` combines CoW staging, streaming BLAKE3 hashing, and overlapping `memchr::memmem` scanning to detect whether absolute checkout/target paths were baked into binary artifacts (e.g., macOS `N_OSO` debug paths or Windows PDB paths). Tainted artifacts are cleanly pinned to their specific root instead of poisoning cross-worktree reuse.
- **macOS `proc-macro` normalization**: Injects `-Wl,-install_name,@rpath/lib<crate>.dylib` on `ObjectFormat::MachO` proc-macro dylibs so downstream crates do not suffer `LC_ID_DYLIB` domino misses across worktrees.

### 4. Cross-Worktree Incremental Session Forking

When incremental compilation is enabled, committed `rustc` incremental session directories are snapshotted into immutable CAS blobs (under a shared GC lease). When a brand-new worktree compiles a crate with a small local edit, `select_fork_base()` hydrates the committed session with the highest source-file digest overlap into the new worktree's `target/debug/incremental/` directory.

### 5. Universal `build.rs` Trampoline & Remote Script Caching

For custom build scripts (`build-script-build`), `hstn-rustc` wraps the compiled script with a transparent trampoline (`compiler/hstn-rustc/src/buildscript.rs`):
- Captures stdout directives (`cargo:rerun-if-changed`, `cargo:rerun-if-env-changed`, `cargo:rustc-link-search`, etc.), stderr, and the generated `OUT_DIR` tree.
- Tokenizes `OUT_DIR`, `CARGO_MANIFEST_DIR`, and `TARGET` paths; if baked paths remain inside generated artifacts that cannot be safely rewritten, the entry is conservatively scoped or bypassed.
- Stores verified portable script outputs in both local CAS and Warp Remote CAS (`/v1/scripts/<key>/...`) with strict path-traversal rejection on replay.

### 6. Storage Layout & Least-Recently-Used Garbage Collection (`CasStore`)

Local CAS defaults to `~/.cache/hstn` (override with `HSTN_HOME`):

```text
~/.cache/hstn/
├── blobs/          # Content-addressed immutable BLAKE3 blobs (sharded by prefix)
├── generations/    # Encoded Generation manifests (ProbeId -> Read trace + outputs)
├── probes/         # ProbeId -> recent generation digest index
├── buildscripts/   # Portable build.rs execution manifests
├── sessions/       # Forkable incremental session snapshots + fork index
├── stamps/         # Sharded 88-byte FileStamp -> BLAKE3 digest cache
├── shims/          # Immutable rustc-named aliases keyed by hstn-rustc path + content (cargo clippy)
├── rss/            # Sharded 51-byte per-crate maxrss telemetry
└── leases/         # Cross-process CPU/RAM leases & singleflight coordination locks
```

`hstn gc --cap <SIZE>` acquires an exclusive GC lease, removes unreferenced `blobs`, then reference-counts and evicts `sessions`, `buildscripts`, and `generations` least-recently-used first down to 80% of cap. Recency is the time of the last validated hit (every validated replay marks its entry used), not the publish time, and nothing is pinned.

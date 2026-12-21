# Contributing to Houston (`hstn`)

Thank you for helping. A few strict rules keep Houston sound, universal, and clean.

## Agree on the change first

Open an issue using the Design / Feature RFC template that describes the problem, data shape, and verification plan before opening a pull request. Pull requests without an agreed issue may be closed.

## Correctness against stock `rustc` (Zero-Fallback)

Houston must never change observable compiler behavior and must never silently fall back to an alternate compiler or retry with altered flags.

- Every change that touches caching, keying, materialization, session forking, build-script caching, or driver execution must include an observational-equivalence test in `tests/compat` comparing stock `rustc` against `hstn-rustc` with stock `rustc` stripped from `PATH`.
- Every new reuse rule must include a **mutation regression test** proving that mutating the underlying input invalidates reuse (or marks the run private) instead of replaying stale output.
- Any change that makes Houston diverge from stock `rustc` is a bug, regardless of speedup.

## Universal OS & Crate Boundaries

- All platform-specific code (`#[cfg(target_os = ...)]`, `#[cfg(unix)]`, `#[cfg(windows)]`) in workspace runtime crates belongs exclusively inside `crates/hstn-sys` (the only narrow exceptions are Unix rpath linker emission in `compiler/hstn-rustc/build.rs` and black-box OS test helpers in the standalone `tests/compat` harness).
- Stable crates (`crates/hstn-core`, `crates/hstn-sys`, `crates/hstn-runtime`, `crates/hstn`) and `tests/compat` must compile and pass on stable Rust without `rustc_private`.
- `rustc_private` usage is isolated strictly inside `compiler/hstn-rustc`'s driver binary (`hstn-rustc-driver`). The `hstn-rustc` shim must remain pure Rust with zero `librustc_driver` linkage.

## No code comments

Code carries its meaning in names, types, and tests. Pull requests that add code comments will be asked to move the meaning into one of those.

## No local paths or private data

Source, tests, fixtures, CI configs, and build outputs must not contain absolute home paths, usernames, hostnames, tokens, or other private data. `cargo test -p hstn --test no_local_path_leak --locked` fails on absolute home paths or words listed in a git-ignored `.leak-words` file.

## Local Verification Before Opening a PR

```sh
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --manifest-path tests/compat/Cargo.toml --lib --locked
cargo clippy --manifest-path tests/compat/Cargo.toml --all-targets --locked -- -D warnings
```

If you changed `compiler/hstn-rustc`, also run the full live `tests/compat` oracle suite against release builds of `hstn` and `hstn-rustc`.

## AI-assisted code

If a pull request contains code written with an AI assistant, disclose it in the PR description. You remain responsible for every line: read it, test it, and be ready to explain it.

## Benchmarks

Claims about speed, memory, or disk footprint must include the exact benchmark command (e.g., `hstn_bench`), toolchain version, OS/filesystem, and hardware it ran on. Numbers without a reproducible command are not accepted.

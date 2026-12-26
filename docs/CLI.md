# Houston (`hstn`) CLI & Environment Reference

Every subcommand, flag, and environment variable supported by `hstn`, `hstn-rustc`, and `hstn-rustc-driver`.

---

## Commands

### `hstn cargo [OPTIONS] <CARGO_ARGS...>`

Drop-in wrapper that runs Cargo strictly through `hstn-rustc` while neutralizing inherited `RUSTC_WRAPPER`, `CARGO_BUILD_RUSTC*`, and `RUSTC_WORKSPACE_WRAPPER` overrides to preserve the zero-fallback guarantee.

| Flag | Description |
| :--- | :--- |
| `--no-reuse` | Bypass cache hits while still running on the exact same pinned `hstn-rustc-driver` (useful for debugging/baselines). |
| `--virtual-ws` | Set `HSTN_VIRTUAL_WS_ROOT=/hstn-virtual-ws` to normalize workspace paths across checkouts. |
| `--checksum-freshness` | Enable nightly Cargo `-Z checksum-freshness` (`CARGO_BUILD_FINGERPRINT=content`) for content-based freshness across worktrees. |
| `--fast-linker` | Explicit opt-in to host fast linker selection (sets `HSTN_FAST_LINKER=1`; never silently falls back). |
| `--backend=llvm\|cranelift` | Select codegen backend (`llvm` default; `cranelift` passes `-Z codegen-backend` for dev crates while keeping build scripts/proc-macros on `llvm`). |

Examples:

```sh
hstn cargo build
hstn cargo check --all-targets
hstn cargo --backend=cranelift build
hstn cargo --virtual-ws --checksum-freshness +nightly test
hstn cargo --no-reuse check
```

---

### `hstn serve [OPTIONS]`

Run the built-in zero-dependency HTTP/1.1 Keep-Alive Warp Remote CAS server.

| Flag | Default | Description |
| :--- | :--- | :--- |
| `--bind <HOST:PORT>` | `127.0.0.1:7878` | TCP address and port to bind. |
| `--dir <DIR>` | `$HSTN_HOME/remote-server` | Directory for storing remote CAS blobs, probe indices, and script entries. |
| `--token <TOKEN>`, `--token=<TOKEN>` | `$HSTN_SERVE_TOKEN` (none) | Bearer authentication token required on all `/v1/*` requests. An empty or non-Unicode token, from the flag or from `HSTN_SERVE_TOKEN`, is an error. |

A token is mandatory unless every address `--bind` resolves to is loopback. A wildcard such as `0.0.0.0` or `[::]` is not loopback: without a token `hstn serve` exits with an error before listening.

---

### `hstn status [--exact]`

Prints Houston version, detected OS/architecture/object format, `HSTN_HOME`, live RAM/swap/memory-pressure snapshot, local CAS usage (blobs, generations, sessions, configured cap), tracked RSS peaks, and Remote CAS health. `--exact` rescans the store instead of using the usage hint.

---

### `hstn du [--exact]`

Prints compact disk usage for the local CAS store (`bytes`, `blobs`, `generations`, `sessions`, and configured cap).

---

### `hstn gc [--cap <SIZE>]`

Enforces a hard disk budget on the local CAS store by reference-counted eviction of `sessions`, `buildscripts`, and `generations`, least-recently-used first, where recency is the last validated hit (shrinking to 80% of cap when exceeded; nothing is pinned).

- Size suffixes: `B`, `K`/`KB`/`KiB`, `M`/`MB`/`MiB`, `G`/`GB`/`GiB` (e.g., `--cap 8G`, `--cap 512M`).
- Default cap: `HSTN_CAP` or `8 GiB`.

---

### `hstn verify`

Streams and re-hashes every blob in `$HSTN_HOME/blobs` with BLAKE3 and reports total blobs, generations, and corrupt count. Exits non-zero if any corruption is detected.

---

### `hstn doctor`

Inspects host memory/pressure signals, checks whether local CAS exceeds `HSTN_CAP`, warns on conflicting `~/.cargo/config.toml` wrappers or settings, resolves `hstn-rustc` and the `hstn-rustc-driver` it would run (`HSTN_RUSTC_DRIVER`, then the sibling of `hstn-rustc`) and warns when either is missing or not executable, warns when the selected `rustdoc` is not executable, and probes Remote CAS connectivity if configured.

---

## Argument & Environment Validation

- Every subcommand except `cargo` rejects any argument it does not recognise before the store is opened; nothing is created or removed on a rejected command line.
- An unset or empty `HSTN_*` variable means the default. Any other value that fails to parse or validate (for example `HSTN_CAP=1T`, `HSTN_NO_REUSE=yes`, `HSTN_TAIL_THREADS=17`, or an `HSTN_RUSTDOC` / `HSTN_SYSROOT` / `HSTN_RUSTC` / `HSTN_CARGO` that does not exist) is an error; it is never ignored. `HSTN_SERVE_TOKEN` is stricter: set but empty is an error.
- Path variables (`HSTN_HOME`, `HSTN_RUN_LOG`, `HSTN_RUSTC`, `HSTN_RUSTC_DRIVER`, `HSTN_CARGO`, `HSTN_RUSTDOC`, `HSTN_SYSROOT`) are resolved against the directory `hstn` was started in and exported to Cargo as absolute paths.
- On/off switches (`HSTN_NO_REUSE`, `HSTN_FAST_LINKER`, `HSTN_AUTO_GC`, `HSTN_REMOTE_WRITE`, `HSTN_REMOTE_ALLOW_INSECURE_TOKEN`) accept exactly `0`, `1`, `true` or `false`.
- On every OS the sysroot lookup fails closed: if `HSTN_SYSROOT` is not a directory, or `hstn-rustc --print sysroot` cannot run, exits non-zero or does not print a directory, `hstn cargo` fails before starting Cargo.
- `hstn cargo` always runs `hstn-rustc` through a `rustc`-named alias under `$HSTN_HOME/shims` and exports `HSTN_RUSTC_DRIVER`; a missing driver is an error.
- Compiles with `-C target-cpu=native` or `-Z tune-cpu=native` bypass the cache.
- The `hstn cargo` summary line counts `hit`, `fork`, `miss`, `script-hit` and `script-miss`, and adds `private` and `unleased` when non-zero.
- `hstn cargo` exits with the exact exit code of the Cargo process it ran.

## Environment Variables

| Variable | Default | Purpose |
| :--- | :--- | :--- |
| `HSTN_HOME` | `~/.cache/hstn` | Root directory for local CAS, leases, digest cache (`stamps/`), and RSS telemetry. |
| `HSTN_CAP` | `12G` | Default disk budget used by `hstn gc`, `hstn status`, and `hstn doctor`. |
| `HSTN_REMOTE_URL` | *(unset)* | Remote CAS endpoint (`http://host:port[/prefix]` or `file:///abs/path`). |
| `HSTN_REMOTE_WRITE` | `0` | Set to `1` to upload newly compiled crates and portable `build.rs` outputs to Remote CAS. |
| `HSTN_REMOTE_TOKEN` | *(unset)* | Bearer token sent to `hstn serve` or compatible HTTP Remote CAS servers. |
| `HSTN_REMOTE_ALLOW_INSECURE_TOKEN` | `0` | Set to `1` to explicitly allow sending `HSTN_REMOTE_TOKEN` over plaintext `http://` to non-loopback hosts. |
| `HSTN_SERVE_TOKEN` | *(unset)* | Default Bearer token used by `hstn serve` when `--token` is not passed. |
| `HSTN_TAIL_THREADS` | auto (up to `8`) | Override adaptive `-Z threads` boost for solo workspace tail crates. A value from `1` to `16`; anything else is an error. |
| `HSTN_NO_REUSE` | `0` | Set to `1` to bypass cache replay while staying on the pinned driver (same as `hstn cargo --no-reuse`; reported as `reuse=off`). |
| `HSTN_FAST_LINKER` | `0` | Set to `1` to opt into fast linker selection. |
| `HSTN_VIRTUAL_WS_ROOT` | *(unset)* | Virtual workspace path prefix for cross-worktree normalization. |
| `HSTN_RUSTC` | sibling `hstn-rustc` | Explicit executable path to `hstn-rustc` shim. |
| `HSTN_RUSTC_DRIVER` | sibling `hstn-rustc-driver` | Explicit executable path to `hstn-rustc-driver`. |
| `HSTN_CARGO` | sysroot, then PATH | Set an explicit executable path such as `/opt/homebrew/opt/rustup/bin/cargo`. Automatic discovery skips shell wrappers. Recursive calls to `hstn cargo` fail immediately. |
| `HSTN_SYSROOT` | pinned toolchain | Override the nightly sysroot. On every OS the shim uses `HSTN_SYSROOT`, else the build toolchain name under `$RUSTUP_HOME/toolchains` (default `~/.rustup/toolchains`), else the compiled path. It fails if the driver library is missing there and never takes the sysroot of a `rustc` on `PATH`. Install the nightly listed in `TOOLCHAIN.txt` for a release bundle. |
| `HSTN_RUSTDOC` | sysroot `bin/rustdoc` | Explicit executable path to the matching `rustdoc`. `hstn cargo` always sets `RUSTDOC` / `CARGO_BUILD_RUSTDOC`, replacing inherited values, even when `<sysroot>/bin/rustdoc` does not exist: Cargo then fails naming that path rather than using a `rustdoc` from `PATH`. |
| `HSTN_AUTO_GC` | `1` | Set to `0` to skip the opportunistic GC after `hstn cargo`. |
| `HSTN_RUN_LOG` | *(unset)* | Optional path for structured per-invocation hit/miss/replay event logs. |

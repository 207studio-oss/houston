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
| `--token <TOKEN>` | `$HSTN_SERVE_TOKEN` (none) | Optional Bearer authentication token required on all `/v1/*` requests. |

---

### `hstn status`

Prints Houston version, detected OS/architecture/object/debug/linker profile, `HSTN_HOME`, live RAM/swap/memory-pressure snapshot, local CAS usage (blobs, generations, sessions, views, configured cap), tracked RSS peaks, and Remote CAS health.

---

### `hstn du`

Prints compact disk usage for the local CAS store (`bytes`, `blobs`, `generations`, `sessions`, `views`, and configured cap).

---

### `hstn gc [--cap <SIZE>]`

Enforces a hard disk budget on the local CAS store using reference-counted LRU eviction across `sessions`, `buildscripts`, and `generations` (shrinking to 80% of cap when exceeded while keeping active roots and saved views pinned).

- Size suffixes: `B`, `K`/`KB`/`KiB`, `M`/`MB`/`MiB`, `G`/`GB`/`GiB` (e.g., `--cap 8G`, `--cap 512M`).
- Default cap: `HSTN_CAP` or `8 GiB`.

---

### `hstn verify`

Streams and re-hashes every blob in `$HSTN_HOME/blobs` with BLAKE3 and reports total blobs, generations, and corrupt count. Exits non-zero if any corruption is detected.

---

### `hstn doctor`

Inspects host memory/pressure signals, checks whether local CAS exceeds `HSTN_CAP`, warns on conflicting `~/.cargo/config.toml` wrappers or settings, verifies `hstn-rustc` / `hstn-rustc-driver` availability, and probes Remote CAS connectivity if configured.

---

## Environment Variables

| Variable | Default | Purpose |
| :--- | :--- | :--- |
| `HSTN_HOME` | `~/.cache/hstn` | Root directory for local CAS, leases, digest cache, and RSS telemetry. |
| `HSTN_CAP` | `8G` | Default disk budget used by `hstn gc`, `hstn status`, and `hstn doctor`. |
| `HSTN_REMOTE_URL` | *(unset)* | Remote CAS endpoint (`http://host:port[/prefix]` or `file:///abs/path`). |
| `HSTN_REMOTE_WRITE` | `0` | Set to `1` to upload newly compiled crates and portable `build.rs` outputs to Remote CAS. |
| `HSTN_REMOTE_TOKEN` | *(unset)* | Bearer token sent to `hstn serve` or compatible HTTP Remote CAS servers. |
| `HSTN_REMOTE_ALLOW_INSECURE_TOKEN` | `0` | Set to `1` to explicitly allow sending `HSTN_REMOTE_TOKEN` over plaintext `http://` to non-loopback hosts. |
| `HSTN_SERVE_TOKEN` | *(unset)* | Default Bearer token used by `hstn serve` when `--token` is not passed. |
| `HSTN_TAIL_THREADS` | auto (up to `8`) | Override adaptive `-Z threads` boost for solo workspace tail crates (capped at `16`). |
| `HSTN_NO_REUSE` | `0` | Set to `1` to bypass cache replay while staying on the pinned driver. |
| `HSTN_FAST_LINKER` | `0` | Set to `1` to opt into fast linker selection. |
| `HSTN_VIRTUAL_WS_ROOT` | *(unset)* | Virtual workspace path prefix for cross-worktree normalization. |
| `HSTN_RUSTC` | sibling `hstn-rustc` | Explicit executable path to `hstn-rustc` shim. |
| `HSTN_RUSTC_DRIVER` | sibling `hstn-rustc-driver` | Explicit executable path to `hstn-rustc-driver`. |
| `HSTN_CARGO` | sysroot, then PATH | Set an explicit executable path such as `/opt/homebrew/opt/rustup/bin/cargo`. Automatic discovery skips shell wrappers. Recursive calls to `hstn cargo` fail immediately. |
| `HSTN_SYSROOT` | pinned toolchain | Override the nightly sysroot. On macOS the shim looks under `$RUSTUP_HOME/toolchains` (default `~/.rustup/toolchains`) for the build toolchain name and checks its driver and LLVM libraries. Install the nightly listed in `TOOLCHAIN.txt` for a release bundle. |
| `HSTN_RUN_LOG` | *(unset)* | Optional path for structured per-invocation hit/miss/replay event logs. |

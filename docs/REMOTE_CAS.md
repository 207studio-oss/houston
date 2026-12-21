# Warp Remote CAS & `hstn serve`

Houston includes a zero-dependency, multi-threaded HTTP/1.1 Keep-Alive CAS server (`hstn serve`) and matching client transport (`RemoteCas`) so CI runners, dev containers, and brand-new machines share both compiled Rust crates and portable C/C++ `build.rs` executions.

On a 218k-LOC monolith (552 crates, 42 `build.rs` scripts), a **100% cold machine** (empty local `HSTN_HOME` and empty `CARGO_TARGET_DIR`) drops from **106.20 s** (Stock LLVM) to **8.93 s (11.9×)** via `hstn serve` with `0 corrupt` blobs on offline `hstn verify`.

---

## Quickstart

### 1. Start the Server

```sh
hstn serve --bind 127.0.0.1:7878 --dir /srv/hstn-cas --token "replace-with-strong-secret"
```

Defaults when omitted:
- `--bind`: `127.0.0.1:7878`
- `--dir`: `$HSTN_HOME/remote-server`
- `--token`: `HSTN_SERVE_TOKEN` environment variable (or unauthenticated if unset)

### 2. Connect Writers (CI / Warm Workstations)

```sh
export HSTN_REMOTE_URL="http://127.0.0.1:7878"
export HSTN_REMOTE_WRITE=1
export HSTN_REMOTE_TOKEN="replace-with-strong-secret"

hstn doctor            # verifies remote health & auth
hstn cargo build       # uploads verified crates & portable build.rs outputs
```

### 3. Connect Readers (Developer Laptops / PR CI / Agent Swarms)

```sh
export HSTN_REMOTE_URL="http://127.0.0.1:7878"
export HSTN_REMOTE_TOKEN="replace-with-strong-secret"

hstn cargo build       # read-only by default; pulls & verifies via BLAKE3
```

### Alternative: Shared Filesystem Backend (`file://`)

For single-host containers, NFS, or mounted CI cache volumes, point `HSTN_REMOTE_URL` at an absolute directory without running a daemon:

```sh
export HSTN_REMOTE_URL="file:///var/cache/hstn-shared"
export HSTN_REMOTE_WRITE=1
hstn cargo build
```

---

## Transport & Performance Architecture

- **Persistent HTTP/1.1 Keep-Alive (`TCP_NODELAY`)**: Reuses pooled connections across hundreds of crate and blob fetches (up to 1,024 requests per connection, 64 concurrent connections server-side).
- **`HEAD`-before-`PUT` deduplication**: Writers skip re-uploading blobs already present on the server.
- **4-worker parallel BLAKE3 prefetch**: Pulls multi-blob generations (`rlib`, `rmeta`, `OUT_DIR` trees) in parallel, hashing every byte against its content-addressed BLAKE3 digest before writing to local CAS.
- **Local input validation**: Remote generations and `build.rs` entries are **never blindly trusted** — the client validates every recorded `Read` trace and `rerun-if-changed` / `rerun-if-env-changed` input against the local checkout before replaying.
- **15 s negative-health cooldown**: If the remote server is unreachable, Houston caches the negative health probe for 15 seconds and continues compiling locally on the pinned driver without hanging every crate on connection timeouts.

---

## HTTP Wire Protocol (`/v1`)

All endpoints accept an optional `Authorization: Bearer <token>` header (verified with constant-time comparison when `--token` is configured):

| Method | Path | Purpose |
| :--- | :--- | :--- |
| `GET` | `/v1/health` | Health probe (`200 OK`) |
| `HEAD` / `GET` / `PUT` | `/v1/blobs/<blake3-hex>` | Check, fetch, or upload an immutable BLAKE3 blob (server verifies hash on `PUT`) |
| `GET` / `PUT` | `/v1/probes/<probe-hex>` | Read or atomically merge generation digests in a probe index (`HSTN-INDEX-1`) |
| `GET` / `PUT` | `/v1/scripts/<script-key-hex>/<entry-hex>` | Fetch or publish a portable `build.rs` manifest |
| `GET` / `PUT` | `/v1/scripts/<script-key-hex>/index` | Read or atomically merge portable `build.rs` entry indices |

Server guardrails:
- Maximum HTTP header size: `16 KiB`
- Maximum single blob body size: `512 MiB`
- Atomic write-and-rename commits for every blob and merged index.

---

## Security Policy for Remote Auth

- **Plaintext bearer token guardrail**: `RemoteConfig` refuses to send `HSTN_REMOTE_TOKEN` over plaintext `http://` to non-loopback hosts by default.
  - Recommended production setup: terminate TLS in front of `hstn serve` (e.g., Caddy, Nginx, Tailscale, WireGuard, or SSH port-forwarding to `127.0.0.1:7878`).
  - For trusted private VPCs or LAN benchmarks without TLS, explicitly opt in with `HSTN_REMOTE_ALLOW_INSECURE_TOKEN=1`.
- **Path-traversal & symlink safety**: Replay validates that all materialized outputs stay strictly inside `Root::Target` or `OUT_DIR` with zero `..` escapes or symlink traversal.
- **Integrity verification**: Run `hstn verify` offline at any time to re-hash every cached blob in local CAS against its filename BLAKE3 digest.

---

## Example: GitHub Actions Job Cache Pattern

```yaml
- name: Build with Houston Remote CAS
  env:
    HSTN_REMOTE_URL: ${{ vars.HSTN_REMOTE_URL }}
    HSTN_REMOTE_TOKEN: ${{ secrets.HSTN_REMOTE_TOKEN }}
    HSTN_REMOTE_WRITE: ${{ github.ref == 'refs/heads/main' && '1' || '0' }}
  run: |
    hstn doctor
    hstn cargo build --locked
    hstn status
```

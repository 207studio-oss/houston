# Security Policy

## Scope

Security-sensitive areas in this compiler and build runtime include:

- **Cache poisoning & artifact integrity**: mismatches between declared inputs and replayed outputs, digest verification failures, or writable aliases to immutable store blobs.
- **Path traversal & symlink handling**: archive/materialization paths escaping the intended target directory or following untrusted symlinks.
- **Build isolation**: unintended environment leakage into proc-macro servers or cross-worktree cache contamination.
- **Information leaks**: local paths, hostnames, or private environment variables baked into shipped binaries or shared manifests.

## Reporting a Vulnerability

Do not open a public GitHub issue for security vulnerabilities.

Use GitHub's private Security Advisory reporting flow on this repository and include:

1. Affected component (`hstn-core`, `hstn-sys`, `hstn-runtime`, `hstn`, or `compiler/hstn-rustc`).
2. Host OS, architecture, filesystem, and toolchain version.
3. Minimal reproduction steps demonstrating the integrity, traversal, or isolation bypass.

We will acknowledge reports within 72 hours and coordinate a fix before public disclosure.

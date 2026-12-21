## Linked Issue

Closes #

## Summary

- What changed and why:

## Verification Checklist

- [ ] Agreed on the change in an issue first (see `CONTRIBUTING.md`)
- [ ] Includes an observational-equivalence test comparing against stock `rustc` (required for any caching, keying, materialization, or compilation change)
- [ ] Includes a mutation regression test for every new reuse rule (mutating an input changes the key or prevents invalid reuse)
- [ ] Zero code comments added (meaning lives in names, types, and tests)
- [ ] No absolute local paths, usernames, hostnames, or private words (`cargo test --test no_local_path_leak` passes)
- [ ] All checks pass locally (`cargo test --workspace --locked` and `cargo clippy --workspace --all-targets --locked -- -D warnings`)

## AI-Assisted Code Disclosure

- [ ] No AI assistant was used
- [ ] AI assistant was used (describe which parts and confirm you read, tested, and can explain every line):

## Benchmarks (if claiming speed, memory, or storage gains)

- Command:
- Machine (CPU, cores, RAM, OS, filesystem):
- Results (median and range):

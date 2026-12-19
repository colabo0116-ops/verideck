## Summary
What changed and why?

## Related Issue
Fixes #

## Verification
- [ ] `cargo fmt -- --check`
- [ ] `cargo clippy --all-targets -- -D warnings`
- [ ] `cargo clippy --all-targets --features tui -- -D warnings`
- [ ] `cargo test`
- [ ] `cargo test --bins --features tui`
- [ ] New or updated tests cover the change without requiring live agent credentials

## Security Checklist
- [ ] No secrets or untrusted repo hooks/configs bypass `src/secrets.rs` or `src/guard/`
- [ ] No new default permission expansions
- [ ] Errors and logs do not leak unredacted keys

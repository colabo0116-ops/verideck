## Summary
What changed and why?

## Related Issue
Fixes #

## Verification
- [ ] `cargo fmt -- --check`
- [ ] `cargo clippy --all-targets -- -D warnings`
- [ ] `cargo test`
- [ ] New or updated tests cover the change without requiring live Claude credentials

## Security Checklist
- [ ] No secrets or untrusted repo hooks/configs bypass `secrets.rs` or `guard.rs`
- [ ] No new default permission expansions
- [ ] Errors and logs do not leak unredacted keys

## Summary

<!-- Describe what this PR changes and why. Link any related issues (e.g., Closes #16). -->

## Verification

- [ ] `cargo clippy --workspace --all-targets -- -D warnings` passes cleanly
- [ ] `cargo test --workspace` passes (or `-- --skip windows_native_tests` in headless Windows CI)
- [ ] `python3 integrations/kvmem/test_codesign.py` passes
- [ ] No hardcoded app/website names in runtime planners, and no personal paths, API keys, or disallowed media/log artifacts
- [ ] Updated docs (`README.md`, `README.zh-CN.md`, `docs/`, or `CHANGELOG.md`) if user-facing behavior or env vars changed

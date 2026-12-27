# Contributing to KV-Dive

Thank you for your interest in contributing to KV-Dive!

## Development Setup

### Prerequisites

- **Rust**: 1.85+ (`rustup`, `cargo`, `clippy`).
- **Python 3.10+**: Used for KVMem co-design unit tests (`integrations/kvmem/test_codesign.py`) and benchmark suites.
- **Linux (X11)**: No C `-dev` headers are required to compile the Rust workspace. For full desktop E2E testing, ensure an X11 display (or `Xephyr`) and optional `python3-gi` + AT-SPI2 / `gir1.2-webkit2-4.1` are available.
- **Windows 10/11 (x64)**: Standard MSVC Rust toolchain (`x86_64-pc-windows-msvc`).

### Build & Verification Commands

For a repository-local Rust setup, run `./scripts/setup-local-rust.sh` once and then use `./scripts/cargo-local.sh` in place of `cargo`. The scripts read the toolchain from `.rustup` and the registry cache from `.cargo`, both of which are ignored by Git.

Before opening a pull request, run the full static and test checks on your platform:

```bash
# 1. Lint with warnings denied
cargo clippy --workspace --all-targets -- -D warnings

# 2. Run unit & integration tests
cargo test --workspace

# 3. Run KVMem co-design protocol unit tests
python3 integrations/kvmem/test_codesign.py
```

On Windows CI / headless sessions (where interactive Session 1 Win32 windows are unavailable), run:

```powershell
cargo test --workspace -- --skip windows_native_tests
```

## Architecture & Coding Guidelines

1. **Respect crate boundaries**: Keep `crates/kv-core` and `crates/kv-client` strictly OS-agnostic. Put Win32/COM/UIA logic in `crates/kv-win` and X11/AT-SPI2/Linux logic in `crates/kv-linux`.
2. **Zero hardcoded apps or websites**: Do not hardcode product names, domains, or app-specific hacks in runtime planners. Automated hygiene tests in `crates/kv-core` enforce this invariant.
3. **Privacy & repository hygiene**: Never commit personal usernames, local machine paths, private IP addresses, API keys, real desktop screenshots, audio recordings, or runtime logs. Keep all benchmark results in gitignored `benchmarks/results/`.
4. **Safety first**: Changes affecting input injection, shell execution, confirmation gates, or HUD authentication must preserve self-window exclusion, manual takeover, `Alt+Shift+S` emergency stop, and stdin-pipe token isolation on Linux.
5. **Commit messages**: Prefer concise Conventional Commits (`feat(hud): ...`, `fix(linux): ...`, `perf(capture): ...`, `docs: ...`).

## Pull Request Checklist

- [ ] `cargo clippy --workspace --all-targets -- -D warnings` passes cleanly.
- [ ] `cargo test --workspace` and `python3 integrations/kvmem/test_codesign.py` pass.
- [ ] Documentation (`README.md`, `SECURITY.md`, `docs/architecture.md`, or `CHANGELOG.md`) updated if behavior, CLI flags, or environment variables changed.
- [ ] Diff reviewed for zero PII, personal paths, secrets, or stray binary artifacts.

## License

By contributing to KV-Dive, you agree that your contributions will be licensed under the [MIT License](LICENSE).

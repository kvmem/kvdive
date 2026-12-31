# KV-Dive Documentation

[简体中文](README.zh-CN.md) | English | [Interactive Showcase](https://kvmem.github.io/kvdive/) | [Back to the project README](../README.md)

KV-Dive is a native Rust desktop agent for Windows and Linux X11. This documentation is organized as a small, versioned reference set alongside the live showcase at [kvmem.github.io/kvdive](https://kvmem.github.io/kvdive/).

## Start here

| Goal | English | 简体中文 |
| --- | --- | --- |
| Build and run KV-Dive for the first time | [Getting started](en/getting-started.md) | [快速开始](zh-CN/getting-started.md) |
| Configure model, voice, safety, and tracing | [Configuration](en/configuration.md) | [配置参考](zh-CN/configuration.md) |
| Understand crate boundaries and the execution pipeline | [Architecture](architecture.md) | [架构说明](architecture.zh-CN.md) |
| Deploy on a fresh Windows or Linux machine | [Deployment guide](deployment.md) | [部署手册](deployment.zh-CN.md) |
| Tune hardware tiers, tiered routing & KVMem flags | [Performance tuning](performance-tuning.md) | [Performance tuning (EN)](performance-tuning.md) |
| Integrate with KVMem full-duplex co-design | [Protocol specification](protocol/kvmem-duplex.md) | [协议中文摘要](protocol/kvmem-duplex.zh-CN.md) |

## Reference

- [Benchmarks](../benchmarks/README.md) — reproducible suites, scorecard commands, and verifier coverage.
- [Contributing](../CONTRIBUTING.md) — development setup, test gates, and pull request hygiene.
- [Code of Conduct](../CODE_OF_CONDUCT.md) — community participation standards.
- [Releasing](releasing.md) — cross-platform packaging, checksums, and release verification.
- [Security](../SECURITY.md) — consent gates, emergency stop, and prompt-injection boundaries.
- [Third-party notices](../THIRD_PARTY_NOTICES.md) — dependency and runtime asset licenses.
- [Changelog](../CHANGELOG.md) — release history.

## Documentation conventions

- User-facing guides live under a language directory such as `docs/en/` or `docs/zh-CN/`.
- Cross-cutting reference pages stay at a stable path so existing links remain valid.
- Every translated page links to its counterpart and to this index.
- Commands are written for copy and paste. Replace values in angle brackets before running them.

The layout follows a lightweight project-documentation pattern used by projects such as Xmake and CUTLASS: a concise landing page, task-oriented guides, and deeper reference pages. It does not require a documentation build tool for contributors to review changes.

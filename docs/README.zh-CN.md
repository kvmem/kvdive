# KV-Dive 文档

[English](README.md) | 简体中文 | [交互式展示页](https://kvmem.github.io/kvdive/) | [返回项目 README](../README.zh-CN.md)

KV-Dive 是面向 Windows 与 Linux X11 的原生 Rust 桌面智能体。本目录采用小而稳定的版本化文档结构，与在线交互展示站 [kvmem.github.io/kvdive](https://kvmem.github.io/kvdive/) 同步维护。

## 从这里开始

| 目标 | English | 简体中文 |
| --- | --- | --- |
| 第一次构建并运行 KV-Dive | [Getting started](en/getting-started.md) | [快速开始](zh-CN/getting-started.md) |
| 配置模型、语音、安全与追踪 | [Configuration](en/configuration.md) | [配置参考](zh-CN/configuration.md) |
| 了解 crate 边界与执行流水线 | [Architecture](architecture.md) | [架构说明](architecture.zh-CN.md) |
| 在全新 Windows 或 Linux 机器上部署 | [Deployment guide](deployment.md) | [部署手册](deployment.zh-CN.md) |
| 按硬件档位调优、分层路由与 KVMem 协同参数 | [Performance tuning](performance-tuning.md) | [性能调优矩阵（EN）](performance-tuning.md) |
| 接入 KVMem 全双工协同 | [Protocol specification](protocol/kvmem-duplex.md) | [协议中文摘要](protocol/kvmem-duplex.zh-CN.md) |

## 参考资料

- [基准测试](../benchmarks/README.md) — 可复现测试套件、统一评分命令与验证器覆盖范围。
- [贡献指南](../CONTRIBUTING.md) — 开发环境、测试门禁与 PR 规范。
- [行为准则](../CODE_OF_CONDUCT.md) — 开源社区参与规范。
- [发布流程](releasing.md) — 跨平台打包、校验和与发布验收。
- [安全模型](../SECURITY.md) — 用户确认门禁、急停和提示注入边界。
- [第三方声明](../THIRD_PARTY_NOTICES.md) — 依赖与运行时资产许可。
- [变更记录](../CHANGELOG.md) — 版本历史。

## 文档约定

- 面向用户的指南按语言放在 `docs/en/` 或 `docs/zh-CN/` 下。
- 跨模块参考页保留稳定路径，避免破坏已有链接。
- 每个翻译页面都链接对应语言页面和本索引。
- 命令可以直接复制执行。尖括号中的值需要先替换成实际值。

目录布局参考了 Xmake 和 CUTLASS 等项目的轻量文档方式，由简洁入口页、任务导向指南和深入参考页组成。贡献者无需安装额外文档构建工具即可审阅 Markdown 改动。

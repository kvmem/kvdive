# KV-Dive × KVMem 全双工协同协议（v2）

[English specification](kvmem-duplex.md) | 简体中文 | [文档首页](../README.zh-CN.md)

本页是英文协议规范的中文摘要，帮助使用者快速判断端点是否支持 KV-Dive 的 KVMem 协同能力。字段和路径以英文规范为准。

## 能力发现

KV-Dive 每个会话最多一次请求 `GET /v1/kv/capabilities`。服务端可以返回以下能力：

- `codesign_version`：协同协议版本。
- `prefill_only`：只做前缀预填充，不生成 token。
- `server_interrupt`：服务端取消正在进行的请求。
- `priority_preempt`：交互请求可以抢占后台请求。
- `vision_preencode`：提前编码屏幕截图。
- `sparse_context_paging`：在逻辑上下文大于 GPU KV 预算时使用稀疏分页。

普通 OpenAI 兼容服务可以返回 HTTP 404。客户端会把这种情况视为不支持协同，并继续使用标准请求路径。

## 聊天请求扩展

`POST /v1/chat/completions` 可以附带以下字段：

| 字段 | 作用 |
| --- | --- |
| `kv_priority` | `interrupt`、`interactive` 或 `background`。后台请求在繁忙时可以立即跳过。 |
| `prefill_only` | 只填充 KV 缓存，不解码输出 token。 |
| `kv_pin` | 把 `prompt_cache_key` 登记为需要保持的缓存槽。 |
| `kv_reason` | 供遥测使用的短诊断标签。 |

投机预填充与后续交互请求必须保持相同的 `prompt_cache_key`、`response_format` 和前缀消息顺序，否则服务端无法复用同一缓存锚点。

## 服务端急停

`POST /v1/kv/interrupt` 可以在不等待 TCP 断开或下一个 token 的情况下取消请求：

```json
{"scope":"all","reason":"barge_in"}
```

`scope` 可以是 `all` 或 `background`。语音打断、`Alt+Shift+S`、人工鼠标接管、中途改口和投机预填超时都会触发相应的中断路径。

## 视觉预编码

声明 `vision_preencode` 后，客户端可以向 `POST /v1/vision/preencode` 发送截图的 data URL。服务端会在转录完成前尝试编码截图。GPU 正在处理交互请求时，服务端可以立即返回 `preempted: true`，让前台任务优先。

## 兼容性与降级

- 所有扩展都是可选的，标准 OpenAI 兼容服务可以忽略未知字段。
- KVMem 能力不可用时，KV-Dive 仍然可以使用普通聊天完成、视觉工具调用和本地桌面安全边界。
- 端点是否真正提供视觉能力由 `doctor --json` 的 `llm_endpoint` 检查确认，编译成功本身不代表视觉或协同协议已启用。

完整 JSON 示例、前缀对齐要求、长上下文分页细节和测量结果请阅读英文[协议规范](kvmem-duplex.md)。

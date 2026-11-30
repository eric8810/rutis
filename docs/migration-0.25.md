# 迁移到 0.25

[English](migration-0.25.en.md)

0.25 发布于 2026-11-30；本指南只写与 0.23 的差异。0.25 不删除、不改名任何插件看得到的 API；会话协议仍是 5，`rutis.json` 的 `format` 仍是 1；不需要迁移。

## 新增：移动 SDK 的 custom link（#1414–#1418）

设计：[移动 SDK 的自定义通道](design-mobile-custom-channel-2026-11-29.md)；指南：[自定义通道](guide/custom-link.md)。

### 改了什么

- Swift 和 Kotlin 的 `RutisApp` 多一个可选构造器：`RutisApp(plugins:configs:link:id:peer:maxTransfer:shutdownTimeout:log:)`（Swift 的构造器 `throws`）。
- 公开 `RutisChannel`（`maxMessage`、`send`、`receive`、`close`）和 `RutisLink`（`description`、`connect`），以及 `RutisLinkError` / `RutisLinkException`、`RutisChannelError` / `RutisChannelException`。
- custom-link 构造器没有 `token`、`trust`、`certificate` 参数；准入、凭据、证书、身份和 E2E 由 `RutisLink` 的实现负责。
- `maxMessage` 是通道的单帧上限；`maxTransfer` 是会话的重组/传输预算，nil 时读 `RUTIS_MAX_TRANSFER`，否则 256 MiB。

### 要改什么

不需要改现有应用：

- 继续用 `connect:` / `listen:` 的内置 WebSocket：代码、配置、行为都不变。
- 想用自己的连接层（RCP、私有传输、自有中继）：实现 `RutisLink`/`RutisChannel`，把 `link:` 传给 `RutisApp`；见[自定义通道](guide/custom-link.md)。
- 插件作者：没有改动；服务名、事件、`peer-gone`、重连语义都不变。
- 宿主持有者：没有新配置；宿主仍不接收应用的 token 或证书。

### 开发者看到什么

**成功时：**

```text
rutis: connected to my-link
```

（Swift `state == .connected`；Kotlin `state.value == RutisState.Connected("my-link")`。）

**出错时（逐字）：**

| 情形 | 输出 |
| --- | --- |
| `maxTransfer` 不是正整数 | Swift：`RutisError(name: "Error", message: "maxTransfer must be positive", code: "bad-argument")`；Kotlin：`IllegalArgumentException("rutis: maxTransfer must be positive")` |
| `maxMessage` 不够 | `rutis: channel maxMessage 100 is too small: at least <min> bytes, the session's greeting and one chunk frame` |
| link 拒绝 | `rutis: refused: credentials revoked; stopping` |
| link 可重试失败 | `rutis: cannot connect (relay unavailable); retrying in 0.5s` |
| 通道断开 | `rutis: connection lost (the host disconnected); retrying in 0.5s` |
| 会话协议不匹配 | `rutis: refused: incompatible (the far end speaks protocol 4, this side 5); stopping` |
| 调用超过 `maxTransfer` | `svc.take: argument 1 cannot be sent: the message would be 300000000 bytes, over the limit of 268435456 bytes (256 MiB)` |

### 兼容

- 新增 API 是 additive；旧的 `RutisApp(connect:)` / `listen:`、插件 API、会话协议和 `rutis.json` 都不变。
- 0.25 不公开 `Peer`/`PeerOptions`；custom link 只通过 `RutisApp` 使用 session。
- 16 MiB 单帧、17 MiB `chunked` 在移动 custom link 上验收；`maxTransfer` 超限只失败那次调用。
- 不需要迁移；发布前以 0.25.0 的完整发布说明为准。

## 其他新增与可选项（#1411、#1323–#1326）

这些都不要求迁移；不写配置、不设环境变量、不用新 API 时按 0.23 的行为运行。

### `sessions.open` 的 `maxMessage`

连接插件可传第二个可选参数 `{ maxMessage }`，声明通道的单帧上限。两端都声明 `chunked` 时，超过 16 MiB 的值自动切成 `chunk` 帧并在对面重组；旧宿主忽略这个参数，超限帧仍按旧行为断链。连接插件和宿主一起升级才能用透明分块。超过 `maxTransfer` 只失败那次调用（`bad-value`）。

### 单行卸载预算

设置 `RUTIS_ROW_UNLOAD_TIMEOUT`（秒，默认不设限）或运行时选项后，Node/Bun/Python 的单行卸载只对用户清理计时。超时后停止等待卡住的清理、跳过余下用户清理、跑完服务/监听器/导出器撤回，并写一行诊断；卡住的旧代码可能仍在后台，之后允许重载。需要硬隔离时把该行放进独立运行时实例。

### 事件 mode 目录

`rutis.json` 可选 `events`：

```json
{
  "format": 1,
  "events": {
    "message": { "mode": "bail" },
    "http/request": { "mode": "waterfall", "on_mismatch": "error" }
  }
}
```

`warn`（默认）保留原分发并去重报告；`error` 在调用任何监听器之前拒绝。`rutis-host check` 会把插件自愿声明的事件方式与目录比对；目录写错（未知 mode/policy、空名、`rutis/*`、`internal/*`）会让 `check`/`run`/`dev` 启动前失败。不写 `events` 完全不变。

### 托管 timer

Node 叶子、Bun、Python 和 Rust 提供 `ctx.timeout(delay, callback)` / `ctx.interval(period, callback)`；单位分别是毫秒、毫秒、秒和 `Duration`。`interval` 是 fixed-delay：上一次回调（含异步）完成后才计下一拍，不重叠；卸载时自动取消，返回的取消句柄幂等。原生 Cordis 插件拿不到这两个方法，裸 timer/socket/pool 仍是作者责任。

### 动态等待诊断

两行环的旧措辞不变；三行以上会给出 `CycleChain` 的完整路径，等待链落到无人声明的服务且存在未启动候选行时给 `UnknownProvider` 线索（明确不称其为环）。这是诊断输出和 `WaitReason` 新增变体，不改变等待行为。

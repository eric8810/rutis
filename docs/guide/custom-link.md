# 自定义通道（custom link）

[English](custom-link.en.md)

状态：0.25 起可用；Swift 与 Kotlin 的公共 API 见 [设计稿](../design-mobile-custom-channel-2026-11-29.md)。
适用：应用已经有一条自己的连接层（RCP、私有传输、自有中继），想在这条通道上接入 rutis 的 session、服务和事件。

## 1. 它解决什么

`RutisApp` 默认拨出或监听内置 WebSocket，token、证书和身份都是 `RutisApp` 的参数。custom link 把连接层换出来：

```text
应用业务
  └─ RutisApp(plugins, link)          ← 插件、服务、事件仍由 SDK 管
       └─ RutisLink.connect()         ← 应用的准入、凭据、证书、身份、E2E
            └─ RutisChannel           ← 一条已准入的 duplex 消息通道
```

- **link** 负责准入、token、证书、身份、端到端加密、自己的重连/刷新。
- **channel** 是一条已准入的有序、可靠、保留消息边界的 duplex 通道。
- **`RutisApp`** 仍然负责插件装载、卸载、服务公告和事件；它不接收 token、证书或身份。
- **session** 是 SDK 在通道上建的会话；每次连接都是新 session，不沿用上一条的插件实例或引用。

## 2. 最小示例

### Swift

```swift
import Rutis

/// 应用自己的连接层：准入在这里完成。
final class MyLink: RutisLink {
    let description = "my-link"

    func connect() async throws -> any RutisChannel {
        // 自己的拨号、准入、E2E；失败抛 .refused 或 .retry。
        let socket = try await MyTransport.connect()
        return MyChannel(socket, maxMessage: 16 << 20)
    }
}

let rutis = try RutisApp(
    plugins: [health, notify],
    link: MyLink(),
    id: "kim-iphone",
    maxTransfer: 256 << 20)
try await rutis.start()
// state: .connected；日志：rutis: connected to my-link

await rutis.stop()
// 日志：rutis: stopped
```

`MyChannel` 实现 `RutisChannel`：`maxMessage`、`send`、`receive`、`close`。消息是 session 帧，原样转发，不解析、不修改。

### Kotlin

```kotlin
import arcships.rutis.*

class MyLink : RutisLink {
    override val description = "my-link"

    override suspend fun connect(): RutisChannel {
        val socket = MyTransport.connect() // 自己的拨号、准入、E2E
        return MyChannel(socket, maxMessage = 16 shl 20)
    }
}

val rutis = RutisApp(
    plugins = listOf(health, notify),
    link = MyLink(),
    id = "kim-pixel",
    maxTransfer = 256L shl 20,
)
rutis.start()
// state: Connected("my-link")；日志：rutis: connected to my-link

rutis.stop()
// 日志：rutis: stopped
```

## 3. 通道的规则

| 事项 | 规则 |
| --- | --- |
| `maxMessage` | 这条通道一条消息最多多少字节；必须为正，并至少装得下本端 hello 和一个 `chunk` 帧。SDK 在建 session、装插件之前检查 |
| `send` | 同一时刻只有一个发送者；背压时挂起；保持顺序；关闭后报错 |
| `receive` | 同一时刻只有一个接收者；下一条消息，正常结束返回 `nil` / `null`，错误抛出；SDK 在自己的接收队列满时不再调用 |
| `close` | 幂等，可从任意任务/线程调用；必须唤醒挂起的 `receive` |
| 取消 | `stop()` 会取消正在进行的 `connect()`；迟到的通道由 SDK 关闭；`CancellationError` / `CancellationException` 是正常停止，不重试 |
| 线程 | Swift 的 `RutisChannel` 是 `Sendable`，不能要求主线程；Kotlin 的 `suspend` 方法可切换调度器，`close` 可从任意线程调用 |
| 生命周期 | 一条通道只属于一个 session；session 结束后不得复用，下一次 `connect()` 返回新通道 |

SDK 内部的接收队列有界（64 条）；`send` 的适配器同一时刻只有一条在途消息。应用不需要另建无界缓冲。

## 4. 限制与错误

| 情形 | 结果 | 逐字输出 / 错误 |
| --- | --- | --- |
| `maxTransfer` 不是正整数 | 构造失败，不连接 | Swift：`RutisError(name: "Error", message: "maxTransfer must be positive", code: "bad-argument")`；Kotlin：`IllegalArgumentException("rutis: maxTransfer must be positive")` |
| `maxMessage` 不是正数 | 关闭通道，停止，不重连 | `rutis: channel maxMessage must be positive` |
| `maxMessage` 装不下 greeting 或一个 chunk 帧 | 关闭通道，停止，不重连 | `rutis: channel maxMessage 100 is too small: at least <min> bytes, the session's greeting and one chunk frame` |
| link 拒绝 | 停止，不重连 | `rutis: refused: <reason>; stopping`；state `stopped(reason)` |
| link 可重试失败 | 退避重连 | `rutis: cannot connect (<reason>); retrying in 0.5s` |
| 通道正常结束 | 卸载后按退避重连 | `rutis: connection lost (the host disconnected); retrying in 0.5s` |
| 通道 `receive` / `send` 抛错 | 卸载后按退避重连 | `rutis: connection lost (<reason>); retrying in 0.5s`；在途调用 `peer-gone` |
| session 握手不兼容 | 停止，不重连 | `rutis: refused: incompatible (<reason>); stopping` |
| 单次调用/返回值超过 `maxTransfer` | 只失败这次调用，会话继续 | 既有 `bad-value`：`svc.take: argument 1 cannot be sent: the message would be 300000000 bytes, over the limit of 268435456 bytes (256 MiB)` |
| `stop()` | 停止，不重连 | `rutis: stopped` |

`<min>` 是本端实际下限，随 endpoint id、能力和实现版本变化；默认能力、单字符 id 时约为 303，移动端按自己的 greeting 计算。

## 5. 16 / 17 MiB

默认 `maxMessage` 是 16 MiB，`maxTransfer` 是 256 MiB：

- 编码后的完整帧小于或等于 `maxMessage` 时直接发送，恰好等于上限也可以。
- 16 MiB 字符串加上协议封装后已经超过 16 MiB 的帧上限。双方都声明 `chunked` 时，会对超过上限的帧分片，接收方重组后再处理。
- 只执行一次；同一连接上的下一次调用继续可用。
- 超过 `maxTransfer` 的调用只失败这一次，错误码 `bad-value`，会话继续。

仓库的互操作测试（`CustomLinkInteropTest`、`CustomLinkInteropTests`）使用真实 Node 对端。Swift 在同一连接上往返 17 MiB 非均匀数据后再校验一条小消息，Kotlin 校验 16 MiB 和 17 MiB 两轮往返。两者都要求 `count` 等于 2。

## 6. 安全边界

- 准入、token、证书、身份、E2E 全在 `RutisLink`；`RutisApp` 的 custom-link 构造器没有这些参数。
- `id` / `peer` 是 session 握手的 endpoint id，不是身份凭据；link 必须确保它准入的连接可以声明这个 id。
- `RutisChannel` 上是 session 帧明文；E2E 是 link 的事。
- `description`、link/通道错误的 `reason` 不得包含 token、证书、密钥、敏感地址或 plaintext；SDK 原样打印这些字符串。
- SDK 不把通道、link 或凭据交给插件。

## 7. 与内置连接的关系

- 内置 `connect:` / `listen:` 构造器不变；custom link 是可选的第三条入口。
- 插件作者不感知：服务仍按 `<id>:<插件>` 挂载，断线仍以 `peer-gone` 失败，重连仍是新 session。
- 宿主持有者没有新配置：它看到的是普通的一条 session、一个自报 id。

## 8. 参考

- 设计：[移动 SDK 的自定义通道](../design-mobile-custom-channel-2026-11-29.md)
- Swift 应用指南：[swift-app.md](swift-app.md)
- Kotlin 应用指南：[kotlin-app.md](kotlin-app.md)
- 会话协议：[protocol-session.md](../protocol-session.md)
- 0.25 发布说明：[0.25.0](../releases/0.25.0.md)

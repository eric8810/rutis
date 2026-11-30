# 移动 SDK 的自定义通道

[English](design-mobile-custom-channel-2026-11-29.en.md)

状态：定稿，已实现（0.25；Swift、Kotlin 在 #1415、#1416）。日期：2026-11-29。
Issue：[#1414](https://github.com/arcships/rutis/issues/1414)，父项 [#1412](https://github.com/arcships/rutis/issues/1412)。

## 1. 现在怎样

移动应用通过 `RutisApp` 接入 rutis：它拨出或监听内置的 WebSocket，连上后安装应用带的插件、报出服务。应用如果想用自己的连接层（RCP、直连 TCP、私有的中继或传输）和它自己的凭据，没有入口：`RutisApp` 只接受 `connect:` / `listen:` 地址，把 token、证书和身份都当作 `RutisApp` 的参数；会话层的 `Channel` 是 `package`（Swift）或 `internal`（Kotlin），`Peer` 和 `PeerOptions` 也不对外。

rutis-network 的 RCP 移动连接层（#46）已经能建立一条准入、端到端加密、按消息边界收发的 duplex 连接；但把这条连接挂到移动宿主、调用对端服务，仍卡在公开入口（rutis-network #42、#43）。同时，Swift、Kotlin 的会话把通道单帧上限写死成 16 MiB，`max_transfer` 只从环境变量或内部默认值来；应用无法按自己的传输声明上限。

要求：应用交出一条已经准入的 duplex 通道，SDK 在它上面建会话、装插件、收发服务与事件；准入、token、证书、身份和端到端加密仍归应用的 link 层，会话 API 不接触凭据。

## 2. 决策

| # | 决策 | 理由 |
| --- | --- | --- |
| D1 | 公开 `RutisChannel`（duplex 消息通道）与 `RutisLink`（连接器），不公开 `Peer` / `PeerOptions` / 内部 `Channel` | `Peer` 把 `Value`、引用、等待图、`Runtime` 都暴露在外，冻结的是整个会话内部；应用真正需要的是"一条准入通道 + 一个宿主入口"。`RutisApp` 已经是应用装载插件的入口，custom link 只是它的另一种连接方式；以后确有非应用宿主的需求，再单独设计 `Peer` 的公共形态 |
| D2 | 在 `RutisApp` 上增加 custom-link 构造器；它没有 `token`、`trust`、`certificate` 参数 | 准入、凭据、证书、身份和 E2E 都在 `RutisLink` 的实现里。SDK 只拿到已经准入的通道，不保存、不传递、不记录任何凭据 |
| D3 | `maxMessage` 属于 `RutisChannel`；`maxTransfer` 属于 `RutisApp` 的 custom-link 配置 | 单帧上限是传输自己的规则，只有 link 知道；一次会话的总传输预算是应用给会话的，默认 256 MiB，可显式覆盖 `RUTIS_MAX_TRANSFER` |
| D4 | 公开通道用 `async` / `suspend` 方法；SDK 内部把它适配到会话的阻塞读写线程 | RCP 和现代移动连接层本来就是异步的；会话仍只要求"一个发送者、一个接收者、关闭可从任意处调用"，适配器在 SDK 内完成，不要求应用使用 SDK 的线程模型 |
| D5 | link 的失败分 `refused`（停止）与可重试（按既有退避重连）；通道建立之后的协议错误由会话自己分类 | 准入失败只有 link 知道；协议版本、id、能力不兼容仍由会话的握手决定，保持与内置连接、其他运行时一致 |
| D6 | 只增加公开 API，不改内置 `connect:` / `listen:` 的行为；0.25 的 minor 版本，写进公共 API 快照、R8 与 reproducibility 检查 | custom link 是可选扩展点；旧应用、插件 API、会话协议 5 都不变 |

**不采用**：直接把 `Peer` 公开。那会把 `Endpoint`、`PeerOptions`、`Value` 和 `Runtime` 的内部形状冻结成公共契约，并让应用绕过 `RutisApp` 的插件安装与服务报出；这不是 #1412 需要的入口。

**不采用**：把 token/证书也放进 `RutisApp` 的 custom-link 构造器。它们属于 link；放进来会让 SDK 再次成为凭据的持有者，也无法支持 link 自己的凭据刷新。

**不采用**：公开一个内置的 `Channel` 实现让应用继承。应用可能用 actor、协程或自己的线程；只公开协议/接口，实现自由。

## 3. 公共 API

本节的名字、参数顺序、默认值和错误类型是 #1415、#1416 的冻结形状；实现只能补文档、测试和内部适配，不改这个形状。

### 3.1 Swift

```swift
/// 一条已准入的有序、可靠、保留消息边界的 duplex 通道。
/// 消息是路由的会话帧，应用不得修改或重排。
public protocol RutisChannel: AnyObject, Sendable {
    /// 这条通道一条消息最多多少字节。会话的 hello 和每个 chunk 帧都要装得下。
    var maxMessage: Int { get }

    /// 发送一条消息；背压时挂起。同一时刻 SDK 只调用一个 send。
    func send(_ message: [UInt8]) async throws

    /// 下一条消息；对面正常结束时为 nil。同一时刻 SDK 只调用一个 receive。
    func receive() async throws -> [UInt8]?

    /// 结束通道；幂等，可从任意任务调用，唤醒挂起的 receive。
    func close()
}

/// 应用自己的连接层：准入、凭据、证书、身份、E2E 都在这里。
public protocol RutisLink: Sendable {
    /// 状态行和 state 里的短名字；不得包含凭据、密钥或 plaintext。
    /// 默认 "custom"。
    var description: String { get }

    /// 建立并交出一条已准入的通道；一次连接尝试调用一次。
    /// 抛 RutisLinkError.refused 表示停止；其他错误按可重试处理。
    func connect() async throws -> any RutisChannel
}

public extension RutisLink {
    var description: String { "custom" }
}

public enum RutisLinkError: Error, Sendable {
    /// 重试修不好：RutisApp 停止，state 为 stopped(reason:)。
    case refused(reason: String)
    /// 可重试：SDK 按既有退避再次调用 connect()。
    case retry(reason: String)
}

/// 通道 read 抛出的关闭原因，供 link 给出稳定的、无凭据的 reason。
public struct RutisChannelError: Error, Sendable {
    public let reason: String
    public init(_ reason: String) { self.reason = reason }
}

public extension RutisApp {
    /// 用应用自己的 link 连接 rutis。
    /// - Parameters:
    ///   - maxTransfer: 一次会话的重组/传输上限；nil 时读 RUTIS_MAX_TRANSFER，否则 256 MiB。
    ///   - 其余参数与内置构造器相同。
    convenience init(
        plugins: [Rutis.Definition],
        configs: [String: any Encodable] = [:],
        link: any RutisLink,
        id: String,
        peer: String? = nil,
        maxTransfer: Int? = nil,
        shutdownTimeout: Double = 10,
        log: @escaping @Sendable (String) -> Void = RutisApp.standardError
    ) throws
}
```

`maxTransfer` 在构造时校验：不是正整数时抛 `RutisError(name: "Error", message: "maxTransfer must be positive", code: "bad-argument")`，不建立连接。`id`、`peer` 的校验与内置构造器相同（`start()` 时给出既有错误）。

### 3.2 Kotlin

```kotlin
/** 一条已准入的有序、可靠、保留消息边界的 duplex 通道。 */
interface RutisChannel {
    /** 这条通道一条消息最多多少字节。 */
    val maxMessage: Int

    /** 发送一条消息；背压时挂起。同一时刻 SDK 只调用一个 send。 */
    suspend fun send(message: ByteArray)

    /** 下一条消息；对面正常结束时为 null。同一时刻 SDK 只调用一个 receive。 */
    suspend fun receive(): ByteArray?

    /** 结束通道；幂等，可从任意线程调用，唤醒挂起的 receive。 */
    fun close()
}

/** 应用自己的连接层：准入、凭据、证书、身份、E2E 都在这里。 */
interface RutisLink {
    /** 状态行和 state 里的短名字；不得包含凭据、密钥或 plaintext。默认 "custom"。 */
    val description: String get() = "custom"

    /** 建立并交出一条已准入的通道；一次连接尝试调用一次。 */
    suspend fun connect(): RutisChannel
}

sealed class RutisLinkException(message: String) : Exception(message) {
    /** 重试修不好：RutisApp 停止，state 为 Stopped(reason)。 */
    class Refused(val reason: String) : RutisLinkException(reason)
    /** 可重试：SDK 按既有退避再次调用 connect()。 */
    class Retry(val reason: String) : RutisLinkException(reason)
}

/** 通道 receive 抛出的关闭原因，供 link 给出稳定的、无凭据的 reason。 */
class RutisChannelException(val reason: String) : Exception(reason)

class RutisApp {
    /** 用应用自己的 link 连接 rutis。maxTransfer 为 null 时读 RUTIS_MAX_TRANSFER，否则 256 MiB。 */
    constructor(
        plugins: List<Plugin>,
        configs: Map<String, Any?> = emptyMap(),
        link: RutisLink,
        id: String,
        peer: String? = null,
        maxTransfer: Long? = null,
        shutdownTimeout: Duration = 10.seconds,
        log: (String) -> Unit = { System.err.println("rutis: $it") },
    )
}
```

Kotlin 的构造器在 `maxTransfer` 不是正整数时抛 `IllegalArgumentException("rutis: maxTransfer must be positive")`，不建立连接。`id`、`peer` 的校验与现有构造器相同。

### 3.3 公开什么、不公开什么

| 名字 | Swift | Kotlin | 说明 |
| --- | --- | --- | --- |
| `RutisChannel` | 公开协议 | 公开接口 | duplex 消息；应用实现 |
| `RutisLink` | 公开协议 | 公开接口 | 准入与连接；应用实现 |
| `RutisLinkError` / `RutisLinkException` | 公开 enum | 公开 sealed class | 只用于 `connect()` 的分类 |
| `RutisChannelError` / `RutisChannelException` | 公开 struct | 公开 class | `receive()` 的稳定原因 |
| `RutisApp` custom init | 公开 | 公开 | 只加不删 |
| `Peer`、`PeerOptions`、内部 `Channel` | 不公开 | 不公开 | 0.25 不承诺 |

## 4. 规则

### 4.1 通道

- 消息是 opaque 字节：会话的 UTF-8 JSON 帧，应用只转发，不解析、不修改、不重排。空消息也可以出现（会话帧不会为空，但实现不要拒绝空字节数组）。
- `maxMessage` 在读到时固定，会话期间不变。它必须为正，并且至少能装下：
  - 本端会话的 hello 帧；以及
  - 一个 `chunk` 帧按真实 `transfer`、`seq`、`last` 序列化后的元数据加一个 base64 四元组（与 #1411 的 `sessions.open` 同一个下限）。
- SDK 在安装任何插件之前校验 `maxMessage`。不满足时关闭通道，不重连，state 变成 `stopped`，日志逐字为：
  - `rutis: channel maxMessage must be positive`
  - `rutis: channel maxMessage 100 is too small: at least <min> bytes, the session's greeting and one chunk frame`
  `<min>` 是本端实际下限，随 endpoint id、能力和实现版本变化；默认能力、单字符 id 时约为 303，移动端按自己的 greeting 计算。
- `send` 只在 SDK 的写线程/写任务上调用，同一时刻一个；它挂起直到通道收下这条消息，从而把背压传回会话。实现必须保持顺序，不能静默丢弃或合并消息。
- `receive` 只在 SDK 的读线程/读任务上调用，同一时刻一个；它挂起直到下一条消息、正常结束（`nil`）或错误。SDK 内部的接收队列与 `sessions.open` 一样有界（64 条），满了就不再调用 `receive`，因此应用不需要另建无界缓冲。`send` 的适配器同一时刻只有一条在途消息。
- `close` 幂等，可从任意线程/任务调用；它必须唤醒挂起的 `receive`。`close` 之后 `send` / `receive` 以错误结束，不再交付消息。
- 取消：Swift 的 `CancellationError`、Kotlin 的 `CancellationException` 在 `stop()` 或会话结束时表示正常停止，不当作可重试的链路错误；其他错误按 4.4 处理。`RutisLink.connect()` 必须响应调用方的任务/协程取消：`stop()` 会取消正在进行的连接，迟到的通道由 SDK 关闭。
- 线程/actor：Swift 的 `RutisChannel` 是 `Sendable`，不能要求主线程；Kotlin 的实现必须能被 SDK 的线程安全调用，`suspend` 方法可切换调度器。SDK 不要求实现是 actor 或单线程。
- 一个通道只属于一个会话。会话结束（正常或错误）后不得复用；下一次连接由 `RutisLink.connect()` 返回新通道。

### 4.2 连接器

- `connect()` 每次连接尝试调用一次。它必须等到准入完成才返回；返回前不得让业务调用穿过会话。一次 `connect()` 内部的传输重试由 link 自己决定：它要么在准入后返回通道，要么抛 `Retry` 让 `RutisApp` 退避；SDK 不在 `connect()` 内部再叠一层重试。通道结束后 SDK 再调用下一次 `connect()`。
- `RutisLink` 拥有准入、token、证书、身份、E2E 和它自己的重连/刷新逻辑；SDK 不读取、不保存这些。`connect()` 返回后，通道上的字节已经是会话帧的明文。
- `RutisLinkError.refused` / `RutisLinkException.Refused` 表示重试修不好（凭据被吊销、身份不允许、配置错误）：`RutisApp` 停止，不重连，state 为 `stopped(reason)`。
- `RutisLinkError.retry` / `RutisLinkException.Retry`，以及实现抛出的其他错误，按可重试处理：`RutisApp` 按内置连接的退避（0.5 秒起翻倍到 30 秒；连接稳定 60 秒后重置）再次调用 `connect()`。
- `description` 只用于状态行和 `RutisState.Connected`，必须无凭据、无地址中的敏感部分；默认 `"custom"`。SDK 不解析它。
- 一次 `connect()` 返回后、`stop()` 已经完成时，SDK 关闭这条迟到的通道，不建会话。

### 4.3 `RutisApp` 生命周期

与内置连接同一套 `start` / `stop` 顺序：

1. `start()` 校验插件、`id`、`maxTransfer`，state 进入 `connecting`，调用 `link.connect()`。
2. `connect()` 抛 `Refused`：state `stopped(reason)`，日志 `rutis: refused: <reason>; stopping`，不再重连。
3. `connect()` 抛其他错误：state `connecting(retrying: <reason>)`，日志 `rutis: cannot connect (<reason>); retrying in 0.5s`，按退避重试。
4. 拿到通道：校验 `maxMessage`；不合法时关闭通道，state `stopped(reason)`，不重连。
5. 建会话，握手，安装应用插件（按 `plugins` 顺序），报出服务；state `connected`，日志 `rutis: connected to <description>`。
6. 通道结束（`receive` 返回 `nil` 或抛错）、会话被对面顶替或断开：先按逆序卸载插件、撤回服务，再关闭通道；state `connecting(retrying: <reason>)`，按退避重连。每次重连是**新会话**，不沿用上一条通道的插件实例、引用或状态。
7. 会话握手拒绝（协议版本、id、能力不兼容）：state `stopped(reason)`，日志 `rutis: refused: incompatible (<reason>); stopping`，不重连，与内置连接一致。
8. `stop()`：取消正在进行的 `connect()`；如果已连接，先在会话仍开着时逆序卸载插件、撤回服务，再关闭通道；state `stopped`，日志 `rutis: stopped`，不重连。`stop()` 完成后可以再次 `start()`。

`start()` / `stop()` 的先后与内置连接相同：停止中调用的 `start()` 等停止完成；开始中调用的 `stop()` 撤销这次开始，不会在后台继续连接。

### 4.4 限制与错误矩阵

| 情形 | 结果 | 逐字输出 / 错误 |
| --- | --- | --- |
| `maxTransfer` 不是正整数 | 构造失败，不连接 | Swift：`RutisError(name: "Error", message: "maxTransfer must be positive", code: "bad-argument")`；Kotlin：`IllegalArgumentException("rutis: maxTransfer must be positive")` |
| `maxTransfer` 为 nil、`RUTIS_MAX_TRANSFER` 非法 | 沿用现有启动错误 | `RUTIS_MAX_TRANSFER "abc": expected a positive number of bytes` |
| `maxMessage` 不是正数 | 关闭通道，停止，不重连 | `rutis: channel maxMessage must be positive`；state `stopped(reason: "channel maxMessage must be positive")` |
| `maxMessage` 装不下 greeting 或一个 chunk 帧 | 关闭通道，停止，不重连 | `rutis: channel maxMessage 100 is too small: at least <min> bytes, the session's greeting and one chunk frame`（`<min>` 为本端实际下限） |
| link 拒绝 | 停止，不重连 | `rutis: refused: <reason>; stopping`；state `stopped(reason)` |
| link 可重试失败 | 退避重连 | `rutis: cannot connect (<reason>); retrying in 0.5s`；state `connecting(retrying: <reason>)` |
| 通道正常结束 | 卸载后按退避重连 | `rutis: connection lost (the host disconnected); retrying in 0.5s` |
| 通道 `receive` / `send` 抛错 | 卸载后按退避重连 | `rutis: connection lost (<reason>); retrying in 0.5s`；在途调用以 `peer-gone` 失败 |
| 会话握手不兼容 | 停止，不重连 | `rutis: refused: incompatible (<reason>); stopping` |
| 单次调用/返回值超过 `maxTransfer` | 只失败这次调用，会话继续 | 既有 `bad-value`：`svc.take: argument 1 cannot be sent: the message would be 300000000 bytes, over the limit of 268435456 bytes (256 MiB)` |
| 连接结束后再调用服务 | 调用失败 | `the host disconnected`，错误码 `peer-gone` |
| `stop()` | 停止，不重连 | `rutis: stopped` |

`maxMessage` 的检查在插件安装之前；`maxTransfer` 的检查在构造/启动之前。二者都不把凭据写进错误。

## 5. 安全边界

- 准入与身份在 `RutisLink`：token、证书、密钥、E2E 会话、对端身份核对、凭据刷新与吊销都由 link 完成。`RutisApp` 的 custom-link 构造器没有这些参数；会话层和 `RutisChannel` 也不接收它们。
- `id` / `peer` 是会话握手用的 endpoint id，不是身份凭据。SDK 只校验格式；link 必须确保它准入的那条连接确实可以声明这个 id（或在 link 内完成 id 与身份的绑定）。这与内置连接、节点连接一致：session 不核实 id。
- `RutisChannel` 上是会话帧明文；E2E 加密是 link 的事。应用如果记录/转发通道字节，必须自己遵守会话数据的保密要求；SDK 不记录消息内容。
- 日志只出现 `description`、link/通道给出的 `reason` 和既有状态行。`RutisLink` / `RutisChannelError` 的实现不得把 token、证书、密钥、完整地址中的敏感部分或 plaintext 放进 `description` / `reason`；SDK 原样打印这些字符串。
- `RutisApp` 不把通道、link 或凭据交给插件；插件仍只看到会话、服务与事件。

## 6. 开发者看到什么

### 6.1 应用开发者（Swift）

```swift
final class RCPLink: RutisLink {
    let description = "rcp"
    private let endpoint: URL
    private let credentials: Credentials

    func connect() async throws -> any RutisChannel {
        // 自己的准入、relay、E2E、刷新；失败抛 .refused 或 .retry。
        let socket = try await RCP.connect(endpoint, credentials)
        return RCPChannel(socket, maxMessage: 16 << 20)
    }
}

let rutis = try RutisApp(
    plugins: [health, notify],
    link: RCPLink(endpoint: url, credentials: credentials),
    id: "kim-iphone")
try await rutis.start()
// state: .connected；日志：rutis: connected to rcp
await rutis.stop()
// 日志：rutis: stopped
```

成功时应用只看到 `connected` / `stopped` 和既有的插件状态；业务代码不需要拿到 `Peer`、`Channel` 或 token。

失败时：

| 触发 | 输出 |
| --- | --- |
| 凭据被 link 拒绝 | `rutis: refused: credentials revoked; stopping`；`state == .stopped(reason: "credentials revoked")` |
| relay 暂时不可用 | `rutis: cannot connect (relay unavailable); retrying in 0.5s`；`state == .connecting(retrying: "relay unavailable")` |
| 通道被对端关闭 | `rutis: connection lost (the host disconnected); retrying in 0.5s` |
| 通道声明的上限太小 | `rutis: channel maxMessage 100 is too small: at least <min> bytes, the session's greeting and one chunk frame`；`state == .stopped(reason: ...)` |
| 一次调用超过 `maxTransfer` | `svc.take: argument 1 cannot be sent: the message would be 300000000 bytes, over the limit of 268435456 bytes (256 MiB)`，`code == "bad-value"`；会话继续 |

### 6.2 应用开发者（Kotlin / Android）

```kotlin
class RcpLink(
    private val endpoint: Url,
    private val credentials: Credentials,
) : RutisLink {
    override val description = "rcp"

    override suspend fun connect(): RutisChannel {
        val socket = Rcp.connect(endpoint, credentials) // 自己的准入、relay、E2E
        return RcpChannel(socket, maxMessage = 16 shl 20)
    }
}

val rutis = RutisApp(
    plugins = listOf(health, notify),
    link = RcpLink(url, credentials),
    id = "kim-pixel",
)
rutis.start()
// state: Connected("rcp")；日志：rutis: connected to rcp
rutis.stop()
// 日志：rutis: stopped
```

失败行与 Swift 相同；Kotlin 的 `maxTransfer` 非法在构造时抛 `IllegalArgumentException("rutis: maxTransfer must be positive")`，`maxMessage` 非法时 `state` 为 `Stopped(...)` 并打印同一行。

### 6.3 Link 实现者

- 实现 `RutisLink.connect()`：做准入、凭据、证书、身份、E2E，成功才返回 `RutisChannel`；失败按 `Refused` / 其他错误分类。
- 实现 `RutisChannel`：`maxMessage` 是真实单帧上限；`send` / `receive` 各一个调用者，按序、有背压；`close` 幂等并唤醒 `receive`。不要在主线程阻塞，不要吞掉错误，不要把凭据放进 `reason`。
- 通道关闭原因：`receive` 抛 `RutisChannelError` / `RutisChannelException`，SDK 用它的 `reason`；抛其他错误时用错误的 `description`。正常结束返回 `nil`。
- RCP 的 Swift/Kotlin 适配器分别实现这两个协议/接口；RCP 自己的重连、加密和消息边界不进入 SDK。

### 6.4 插件作者与宿主

- 插件作者看不到新 API：服务和事件仍按 `<对面 id>:<插件>` 挂载，断线仍以 `peer-gone` 失败，重连仍是新会话。
- 宿主没有新配置：它看到的是普通的一条会话、一个自报 id；应用是否用 RCP/自定义 link 与宿主无关。宿主仍不接收应用的 token 或证书。

**要懂的概念**：应用开发者多懂 `RutisChannel`、`RutisLink`、`maxMessage`、`maxTransfer`；插件作者没有新增概念。

## 7. 兼容、semver 与检查

- 只增加：`RutisChannel`、`RutisLink`、`RutisLinkError` / `RutisLinkException`、`RutisChannelError` / `RutisChannelException`、`RutisApp` custom-link 构造器。内置 `connect:` / `listen:` 构造器和 `RutisApp` 的现有行为不变；插件 API、会话协议 5、`rutis.json` 不变。
- 0.25 是 minor：新名字是 additive；不删除、不改名、不改变现有公开方法的语义。需要写进 0.25 的发布说明（additive，不需要迁移）。
- 公共 API 快照：
  - Swift `swift/rutis/public-api.txt` 在 #1415 增加上述协议/枚举/构造器；
  - Kotlin `kotlin/rutis/rutis/api/jvm/rutis.api` 与 `api/android/rutis.api` 在 #1416 增加接口/类/构造器描述符；
  - CI 的 `public-api`、Kotlin `apiDump`/`apiCheck` 在改动前先写快照，评审逐行看新增。
- R8/minify：新类型不使用反射，没有序列化名称依赖；Kotlin 的 `suspend` 方法会生成 `Continuation` 参数，R8 保留公开方法；Swift 的协议/枚举在客户端默认可见。若 consumer rules 需要，只添加 public API 保留规则，不扩大到实现。`#1415/#1416` 各加一个 minified release 构建/运行检查。
- SDK reproducibility：没有新增 native/FFI 依赖，也没有新的外部包；Swift Package 与 Gradle 的输入不变，沿用现有 reproducibility 脚本。
- 不提升 `PLUGIN_API`，不引入协议 6，不改变 `Endpoint`/`Peer` 的内部形状。

## 8. 实施

| Issue | 内容 | 完成条件 |
| --- | --- | --- |
| #1415 Swift | `RutisChannel`、`RutisLink`、错误类型、`RutisApp` custom init、内部 async→阻塞适配、`maxMessage`/`maxTransfer` 接入 `Peer`、真实 `chunk` 元数据切片 | 公共 API 快照更新；R8/minify；假 link 的单测；RCP 真实链路一个服务调用 |
| #1416 Kotlin | 同上，Kotlin/Android API 快照与 R8 | 同上 |
| #1417 互操作 | Swift/Kotlin custom link ↔ TS/Go 服务；Swift 双向 17 MiB 后续发小消息，Kotlin 双向 16/17 MiB；慢消费者、取消、断链、版本不匹配、远端错误；同一连接下一次调用 | 互操作矩阵与错误分类全绿 |
| #1418 文档 | 应用指南、RCP 示例、迁移边界、发布检查 | 中英文文档与示例可运行 |

本 Issue（#1414）只冻结 API 与生命周期；Swift/Kotlin 实现从 #1415、#1416 开始。

## 9. 明确不做

- 不公开 `Peer` / `PeerOptions` / 内部 `Channel`；不在 0.25 承诺 session 级公共 API。
- 不增加内置 transport；RCP、TCP、蓝牙等都是应用自己的 link。
- 不在 session 层接收 token、证书、身份或 E2E 密钥。
- 不改变内置 `connect:` / `listen:` 的行为、默认值或错误分类。
- 不定义应用的身份协议、凭据存储、配对或吊销；这些是 link / 管理服务的事。
- 不把前后台、保活、推送唤醒放进 `RutisApp`。

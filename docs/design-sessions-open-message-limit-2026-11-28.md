# `sessions.open` 的通道单帧上限

[English](design-sessions-open-message-limit-2026-11-28.en.md)

状态：定稿，已实现（0.25 待发布）；日期：2026-11-28。
议题：[#1411](https://github.com/arcships/rutis/issues/1411)。

## 1. 现在怎样

0.23 的会话协议 5 能让一次调用透明地超过承载的单条消息上限（`SESS-84`–`SESS-88`）：整帧编码后超过通道上限时，发送方把它切成 `chunk` 帧，接收方重组后当作一条普通消息。但由连接插件交给宿主的通道没有声明上限的地方：`rutis/sessions.open(far)` 生成的 `FarSender` 没有实现 `Sender::max_message()`，返回 `None`。

于是协议 5 在 Rust 宿主与语言运行时之间已经可用，经过连接插件的传输却用不上。rutis-network 的 Go TCP bridge 是最具体的一例：它的 `far.send` 用四字节长度前缀分帧，单帧最多 16 MiB；一个 17 MiB 的编码帧被整条交给它，bridge 以 `frame-too-large` 结束连接，调用方看到 `peer-gone`。插件知道自己的上限是 16 MiB，却没有参数能告诉 `sessions.open`；临时把 bridge 的上限放宽到 32 MiB 后，同一次往返成功。这证明缺的是声明，不是分块本身（rutis-network PR #16 的验收记录）。

## 2. 决策

**D1 `sessions.open` 增加可选的第二个参数 `options = { maxMessage? }`。** `maxMessage` 是这条通道单条消息的上限，单位字节，也就是 `far.send` 能收下的最大长度。调用形状：

```ts
interface Options { maxMessage?: number }
open(far: Far, options?: Options): Near
```

**不采用**：把 `maxMessage` 放进 `far` 记录。Node 传的 `far` 是带方法的对象，按对象引用过线；`open` 是同步方法，读不到引用上的数据字段。第二个参数对记录式（Python、Go）和对象式（Node）调用都能同步解析，旧调用也不受影响。

**不采用**：让插件自己把大值切片。那会把分块、重试和重组推给每个连接插件与业务代码，而协议 5 已经实现了这些。

**D2 只把声明接到现有的 `Sender::max_message()`。** `open` 把 `maxMessage` 记在 `FarSender` 上；`Session` 开场时照旧调用 `Sender::max_message()`，后续分片、重组、能力协商全部沿用协议 5，不改线格式、不加能力、不改 `chunk` 帧。

**D3 非法声明快速失败，不静默截断。** `maxMessage` 必须能装下会话自己的握手帧，也要能装下至少一个 `chunk` 帧（后者按 `transfer` 的实际序列化元数据计算，不是固定余量）。两者取较大值；默认能力列表、单字符 endpoint 下这个下限是 303 字节。零、负数、小数、非数字、超出宿主 `usize` 的值都让这次 `open` 以 `bad-argument` 失败，文字说明是哪个值、允许的范围。`{}`、`null` 与不写相同。

**D4 `maxMessage` 只是通道的单帧上限，`max_transfer` 仍是一次会话的总预算。** 前者由连接插件声明，后者由宿主用 `SessionOptions::max_transfer` 或 `RUTIS_MAX_TRANSFER` 设置（默认 256 MiB）。声明 `maxMessage` 不会提高、也不会降低 `max_transfer`。

**D5 不协商 `chunked` 时保持原行为。** 只声明 `maxMessage` 不会让超限帧绕过分片能力协商：两端没有都声明 `chunked` 时，超过 `maxMessage` 的调用照旧以 `bad-value` 失败，帧不写出；不会发出超过声明上限的消息。

**D6 旧调用完全不变。** `open(far)` 仍生成 `max_message() == None` 的通道，内存通道等本来没有上限的传输行为不变。

## 3. 规则

- 参数只接受 `Value::Data` 或 `Value::Record` 形式的记录；第二个参数不是记录、或者带 `maxMessage` 以外的字段，`open` 失败。`null` 或不传表示不声明。
- 记录式的 `far`（Python、Go 等）如果自己带了 `maxMessage` 字段，`open` 明确报错并指向第二个参数，避免“写了但没生效”。
- 多余的第三个参数让 `open` 失败。
- 合法声明被记为 `Some(bytes)`；`FarSender::max_message()` 返回它。会话开场后该值不再改变。
- 双方声明 `chunked` 时，超过 `maxMessage` 的整帧由 `Chunk::frames` 切片，每片至多 `min(8 MiB, (maxMessage - room) / 4 * 3)` 字节；`room` 是该 `chunk` 帧按实际 `transfer`、`seq`、`last` 序列化后的元数据长度（不是固定 256），所以端点 id 很长时片长会跟着缩小，每个 `chunk` 帧仍不超过 `maxMessage`。编码后的 `chunk` 若仍超过上限（防护，正常不会发生），发送线程不把它交给 `far.send`，会话以传输错误结束并说出该帧大小和上限。
- 整帧超过会话 `max_transfer` 时，发送方在切片前按 `SESS-71` 只让这次调用失败，`limit` 是 `max_transfer`；这优先于 `maxMessage`。
- 接收方重组超过自己的 `max_transfer` 时按 `SESS-87` 结束会话；`maxMessage` 只是发送方对本端通道的声明，不影响重组上限。
- 协议版本、能力字符串、`chunk` 帧格式都不变；本次改动只在 Rust 宿主的 `rutis/sessions` 服务里。

### 3.1 错误

| 情形 | 错误码 | 文字（逐字） |
| --- | --- | --- |
| `maxMessage` 不是数字 | `bad-argument` | `rutis/sessions.open maxMessage must be a number of bytes` |
| 负整数 | `bad-argument` | `rutis/sessions.open maxMessage -1 must be a positive number of bytes` |
| 小数 | `bad-argument` | `rutis/sessions.open maxMessage must be a whole number of bytes` |
| 低于下限（默认能力、单字符 id 时 0–302） | `bad-argument` | `rutis/sessions.open maxMessage 0 is too small: at least 303 bytes, the session's greeting and one chunk frame` |
| 超出宿主 `usize`（64 位示例） | `bad-argument` | `rutis/sessions.open maxMessage is too large for this host: at most 18446744073709551615 bytes` |
| 选项里有别的字段 | `bad-argument` | `rutis/sessions.open options have no field "max_transfer": only maxMessage` |
| 第二个参数不是记录 | `bad-argument` | `rutis/sessions.open options are a record: { maxMessage }` |
| 记录式 `far` 里带了 `maxMessage` | `bad-argument` | `rutis/sessions.open: maxMessage goes in the second argument, { maxMessage }` |
| 第三个参数 | `bad-argument` | `rutis/sessions.open takes far = { send, close } and, optionally, { maxMessage }` |

未协商 `chunked`、整帧超过声明上限时，调用本身失败，会话继续，文字与 `SESS-71` 相同，例如：

```text
svc.take: argument 2 cannot be sent: the message would be 17825803 bytes, over the limit of 16777216 bytes (16 MiB)
```

`data` 是 `{"argument":2,"limit":16777216,"part":"argument"}`，错误码 `bad-value`。这个帧不会被交给 `far.send`。

分片时按实际元数据切分后仍超过声明上限的 `chunk`（防护，正常不会发生）不会交给 `far.send`：会话以传输错误结束，原因是 `a chunk frame would be <n> bytes, over the channel's limit of <limit> bytes`。

## 4. 开发者看到什么

### 连接插件作者

**成功。** 在 `open` 的第二个参数里声明 `send` 的上限，其余代码不变：

```ts
const near = ctx.use('rutis/sessions').open({
  send: m => socket.send(m),
  close: why => socket.close(),
}, { maxMessage: 16 * 1024 * 1024 })
```

两端都是 0.25 时，一个 17 MiB 的值会被会话切成三个 `chunk` 帧（8 MiB、8 MiB、1 MiB），base64 后每帧约 10.67 MiB，`send` 每次只看到不超过 16 MiB 的消息；对面的业务代码仍只写一次调用。把 17 MiB 返回值原样送回时，同一路径反向工作，`send` 同样每次不超过 16 MiB。Python 把选项作为第二个字典：`sessions.open({"send": send, "close": close}, {"maxMessage": 16 << 20})`。Go 的服务接口带第二个参数：

```go
type Options struct {
    MaxMessage int `json:"maxMessage,omitempty"`
}

type Sessions struct {
    Open func(context.Context, Far, Options) (Near, error)
}
```

**失败。** `open` 在插件加载时失败，错误码 `bad-argument`；如果插件不处理，它所在的行失败，宿主打印该行的状态。开发者按表格里的范围改 `maxMessage`，或去掉第二个参数。

**需要学习的概念：** 多一个 `maxMessage`，即“这条通道一条消息最多多少字节”。分块和重组仍是运行时之间的事。

### 宿主作者与部署者

- 不新增必填配置，也不新增环境变量。`maxMessage` 由连接插件写在代码里；会话总预算仍是 `max_transfer` / `RUTIS_MAX_TRANSFER`。
- 插件声明 16 MiB、对面运行时也声明 `chunked` 时，17 MiB 的调用成功，除正常业务输出外没有新行。
- 对面是不声明 `chunked` 的更早构建时，17 MiB 调用以 `bad-value` 失败，会话和其他调用继续；不会因为声明了上限就发出 `chunk` 帧。
- 插件声明的上限比实际 `send` 能收的更大、或对面不按协议处理时，超限消息会让通道结束，会话以 `peer-gone` 失败；这是插件声明错误，宿主无法替它纠正。
- 接收方自己的 `max_transfer` 更小时，重组超过它以 `chunked transfer <id>: over the limit of <n> bytes` 结束会话。

**需要学习的概念：** 无新增；知道连接插件的 `maxMessage` 是通道的单帧上限、`RUTIS_MAX_TRANSFER` 是会话总预算即可。

### 运行时作者

线格式与 `chunked` 能力不变。运行时侧没有新字段、新帧或新规则；它继续在问候里声明 `chunked`，按协议 5 收 `chunk` 帧。

## 5. 兼容与迁移

- `open(far)` 的调用方式、返回值、错误行为都不变；0.25 的宿主仍接受只带一个参数的调用。
- 0.25 的连接插件在 0.23 及更早的宿主上运行时，旧 `sessions.open` 会忽略第二个参数，声明不生效；超过通道上限的整帧仍按旧行为断链。连接插件与其宿主一起升级到 0.25 才能使用透明分块。这一点写在发布说明的“已知不保证”里。
- 协议 5 未变，不需要迁移指南；0.25 的发布说明列出一条新增的可选参数。

## 6. 实施

- Rust：`crates/rutis-bridge/src/session/plugin/open.rs` 解析第二个参数，用实际本地握手帧的大小（`greeting_min`，复用 `Greet` 的 endpoint 编码）与 `chunks::MIN_MESSAGE_LIMIT`（260）的较大值校验，再传给 `FarSender`；`Connection::open_with` 在发送前再核对握手帧，`write_bytes_locked` 不把超过声明上限且无法分块的协议帧交给插件。
- 文档：`docs/guide/plugin-api.md`/`.en.md` 的 `sessions.open` 一节；`docs/protocol-session.md`/`.en.md` 的 `SESS-70`。
- 测试：`open.rs` 的单测覆盖合法与非法值、握手帧下限、`FarSender::max_message`、17 MiB 分块与下一次调用、未协商 `chunked`、`max_transfer` 超限；`crates/rutis-loader/tests/rows/sessions_open.rs` 用真实 Node、Python 连接插件，以及真实 TCP + Go 连接插件（四字节长度前缀、16 MiB 单帧）各走一遍 17 MiB 参数、17 MiB 返回值原样回传和逐帧上限。
- 后续（rutis-network，不在本仓库）：TCP bridge 在 `sessions.open` 声明 `maxMessage: 16 << 20`，并加一条真实 TCP 的 17 MiB 调用验收。本仓库的 Go TCP 夹具已经走通同一条路径。

# 默认零介入的内部观测

[English](design-zero-intrusion-observability-2026-11-30.en.md)

状态：第一版已实现（2026-12-01，进程内、host-only），未发布。日期：2026-11-30。
Issue：[#1479](https://github.com/arcships/rutis/issues/1479)。

## 一、现在怎样与要解决什么

rutis 已经有按需读取的 `Ctx::diagnostics()`、事件积压快照、运行时状态和 `rutis-host status`。这些数据能说明“现在有什么在等”，但不能稳定回答“哪个 Rutis 操作边界、哪一个已登记的代码位置消耗了时间”。直接在事件、服务和 fiber 热路径加入 tracing 或 backtrace 又会带来三个问题：

1. 默认部署为没有开启观测的产品支付额外分支、原子操作、分配或后台任务；
2. 插件作者必须修改所有监听器和服务方法，观测才能覆盖；
3. payload、参数、返回值、用户标识、动态事件名和原始错误可能被错误地放进标签或日志。

本稿只设计**进程内、宿主可读、默认关闭、聚合且不含业务数据**的观测机制。它不设计网络 exporter、OpenTelemetry、全量 tracing、payload 录制或跨进程 correlation ID。

## 二、决策

### D1：观测是 `rutis` 的可选 feature，不是默认功能

`crates/rutis` 增加不带默认值的 `observability` feature。

- 未启用 feature 的构建：不含观测字段、registry、histogram、ring buffer、后台 task 或观测依赖；热路径不调用观测代码。
- 启用 feature 但 root 的 mode 为 `off`：只保留一次可预测的 mode 判断；不分配、不加观测锁、不更新观测原子量、不读取时钟、不构造字符串。
- `metrics`：记录固定计数器、活动 listener gauge，以及固定桶时延 histogram；不记录逐调用业务数据。
- `sampled`：在 `metrics` 基础上按固定上限保留内部时延样本，仅用于受控排障；不记录业务数据。

mode 只由宿主设置，普通插件没有设置、读取或导出观测的 API。第一版不让 mode 通过网络协议传播；跨进程插件各自只在本进程内观测。

**放弃**：默认启用 tracing 或自动安装 subscriber，因为这会让所有产品承担开销，并引入日志/网络配置边界；放弃在核心库内启动 exporter，因为核心库不应隐式联网或写用户目录。

### D2：`OperationId` 和 `Phase` 是固定枚举

`OperationId` 描述 Rutis 正在做什么，`Phase` 描述操作的阶段。它们由 Rutis 维护，不能由事件名、服务名、用户输入或插件运行时字符串生成。

第一版固定以下操作和阶段：

| operation | phase | 代码边界 |
| --- | --- | --- |
| `EventDispatch` | `Admission` | `EventBus::emit_erased` 接纳 dispatch |
| `EventDispatch` | `Selection` | `EventBus::snapshot_with` 选择监听器 |
| `EventDispatch` | `QueueWait` | 同名 emit 或 dispatch 链等待 |
| `EventDispatch` | `Listener` | listener chain 执行 |
| `ServiceCall` | `Lookup` | `Ctx::require_inner` 服务查找 |
| `ServiceCall` | `Invoke` | 服务方法调用边界 |
| `FiberLifecycle` | `Apply` | fiber 的 plugin apply |
| `FiberLifecycle` | `Cleanup` | fiber cleanup |
| `BridgeRoundtrip` | `Encode` / `Decode` / `Roundtrip` | bridge 编解码和往返（后续步骤） |

语义改变时新增枚举值，不能复用旧值。指标消费者可以依靠这些值跨版本识别操作；源码函数名不是协议。

### D3：`CodeSiteId` 是内部、不透明、有上限的代码位置

`CodeSiteId` 是固定宽度整数；`0` 表示 `unknown`。指标只保存 ID，不保存文件路径、符号、行号或源代码。

- Rutis 核心边界使用维护者登记的常量，例如 `rutis.event_bus.emit`、`rutis.event_bus.run_listener`、`rutis.ctx.require`。核心 ID 一经发布不复用。
- 插件 listener 在注册时记录注册位置；记录发生在冷路径，不在异步 listener 执行时扫描 backtrace。没有可用位置时使用 `unknown`。
- Rust 的注册位置可以由 `#[track_caller]` 捕获，并在启用 feature 时映射为本次构建的 `CodeSiteId`。它是**构建内稳定**的，不承诺文件移动后仍相同；需要跨版本比较时必须使用 `build_id + CodeSiteId`。
- 业务代码若需要跨重构保持逻辑身份，可以显式使用 SDK 提供的稳定 site 名称；该名称经过构建期映射，不进入运行时指标。没有显式名称不影响现有插件工作。
- site registry 有固定上限。达到上限后统一使用 `unknown`，不得按请求无限增长。

source map 只在受控构建/运维环境保存：

```text
build_id + CodeSiteId -> package / symbol / file / line
```

宿主快照最多得到不透明 ID；产品用户接口、普通插件 API 和跨进程消息都不能得到 source map。

### D4：观测 key 只能使用固定字段

内部聚合 key 为：

```text
(operation_id, phase, code_site_id, outcome_code)
```

必要时增加宿主分配的有限 `component_id`。允许的 outcome 只有固定枚举：`ok`、`error`、`cancelled`、`timeout`、`unknown`。

禁止作为 key、label、source site 或错误字段的内容：

- 事件 payload、服务参数、返回值；
- user ID、session ID、token、cookie、IP、URL；
- 动态事件名、动态服务名、文件路径、原始错误文本；
- 任意 backtrace 或默认 correlation ID。

观测快照是 best-effort、非原子快照；它不能改变运行时状态，也不能调用用户代码。所有容器有固定容量。

### D5：两层关闭保证

关闭必须在两个层次都成立：

1. **编译期关闭**：`#[cfg(feature = "observability")]` 同时包住字段、增量和读取 API；不能用 `cfg!`、空函数桩或始终存在的观测字段伪装成零成本。
2. **运行时关闭**：feature 开启后，在 `EventBus::snapshot_with`、dispatch 公共入口和服务 lookup 等边界读取一次 mode；把结果传入 `Inv`/`OwnedInv`，不能在每个 listener 再读一次。`off` 路径不读 `Instant`，不分配，不进入 histogram。

观测状态放在每个 root 的 shared state 中，不使用进程全局可变开关，以免一个进程的多个 root 互相影响。mode 的修改在 root 创建前完成；第一版不支持运行中的 mode 热切换。

### D6：只给宿主内部读取

启用 feature 后，`CtxHost` 提供宿主内部的 mode 设置和快照读取；这些 API 只在 `observability` feature 下编译。快照返回聚合数值和不透明 ID，不返回 payload、参数、返回值、源码路径或原始错误。

`rutis-host` 的文本输出、普通插件 API、语言 SDK 和用户侧产品接口在本稿中不增加观测字段。Prometheus、JSON exporter、告警和持久化另写设计稿。

## 三、规则

### 3.1 记录边界

- `EventDispatch/Admission` 在 `emit` 被接纳后记录一次；拒绝的 `emit` 记录固定 `error`，不记录事件内容。`parallel`、`serial`、`waterfall` 的 admission 尚未接入。
- `EventDispatch/Selection` 只记录选择操作的聚合时延和结果。
- `EventDispatch/Listener` 在 listener 开始和结束边界记录；panic、错误、取消统一映射为固定 outcome。
- `ServiceCall/Lookup` 只记录 lookup 结果类别；服务类型的内部 `TypeKey` 不向快照输出。
- `FiberLifecycle/Apply` 与 `Cleanup` 记录生命周期阶段和固定 outcome；cleanup 名称不作为动态 label。

`QueueWait`、`ServiceCall/Invoke` 和 `BridgeRoundtrip` 已在枚举中保留，但第一版尚未接入；接入时沿用同一组固定 key 和隐私规则。

每个边界使用固定容量 counter/gauge/histogram。不会为每一次调用创建 span、字符串或 ring-buffer 项。

### 3.2 mode 行为

| mode | 计数 | gauge | histogram | 有界内部样本 | 后台任务 |
| --- | --- | --- | --- | --- | --- |
| `off` | 否 | 否 | 否 | 否 | 否 |
| `metrics` | 是 | 是 | 是，固定桶 | 否 | 否 |
| `sampled` | 是 | 是 | 是，固定桶 | 是，固定上限 | 否 |

`metrics` 和 `sampled` 的桶边界及样本上限在 API 中固定，不能由用户输入动态创建。mode 无效值不能通过 Rust enum 构造；配置适配层遇到未知值时拒绝启动，不静默降级。

### 3.3 代码位置的生命周期

listener 注册时取得 `CodeSiteId` 并存进内部 entry；dispatch 只复制不透明 ID。entry 撤销时其计数归入同一 site 的历史聚合或 `unknown`，不保留每个已撤销实例的无限记录。

同一个注册位置反复创建 listener 时不生成无限新 site。source map 的 `build_id` 区分不同构建；source map 缺失只影响解释 ID，不影响运行时执行。

### 3.4 隐私和访问边界

- 默认不上传、不写盘、不开放 TCP/Unix 观测端口。
- 宿主显式读取后自行决定是否处理；Rutis 不知道产品用户是谁，也不接收用户身份作为观测字段。
- 错误只使用固定 `OutcomeCode`；原始错误继续走现有错误 sink，不复制进 metrics。
- 诊断/快照读取不取得用户锁以外的新业务锁，不调用 listener、service 或 formatter。

### 3.5 性能验收

性能数字按质量规范标明“承诺”或“参考值”：

- **承诺**：未启用 `observability` 的构建不含观测字段和调用点。用 feature-off 编译、符号/反汇编检查和现有事件/运行时基准验证。
- **承诺**：feature 开启但 mode=`off` 不创建观测分配、task、锁竞争或持久化文件；`close_memory` 与 `close_cpu` 必须通过。
- **参考值（2026-12-01，基线 a311eeac，Linux，`taskset -c 2`，同进程 7 轮交替，20 万次 `serial`）**：feature-off 相对基线为 -1.5% 到 -0.2%，在噪声内；feature 开启但 mode=`off` 为 +1.7% 到 +2.4%，**未达到 1% 的验收目标**。因此第一版不把“mode=off 不超过 1%”写作承诺；后续按本稿原计划编译 off/metrics 双入口。
- **参考值**：`metrics` 和 `sampled` 的额外 ns/op、分配和内存成本尚未测量，必须单独报告，不伪装成零成本；跨进程延迟只作参考。

测试不得用跨机器的绝对 ns 数值作门槛。性能测试和 allocator 测试按现有独占进程规则运行。

## 四、开发者看到什么

### 4.1 插件作者

**正常时：**现有插件代码不改，不新增 import、site 调用或配置。不开启 feature 时没有新输出；宿主启用 `metrics` 或 `sampled` 时，插件运行行为和错误文字不变，也没有 payload 日志。

**出错时：**插件代码本身不会因为观测失败而改变业务行为。mode 配置由宿主提供，插件作者不会收到观测错误。观测 registry 达到上限时只内部归入 `unknown`，不向插件打印警告。

**要懂的概念：**+0。插件作者不需要学习 operation、phase、CodeSiteId 或 source map。

### 4.2 宿主持有者

启用 `observability` feature 后，宿主用 `Ctx::root_with_instrument_mode` 或 `Ctx::root_with_sink_and_instrument_mode` 在创建 root 时设置 mode，并用 `CtxHost::observability_snapshot()` 读取快照；`CtxHost::instrument_mode()` 返回该 root 的固定 mode。类型在 `rutis::host::observability` 下。快照包含固定枚举、计数、活跃 listener 数、固定桶、`sampled` 下的有界内部样本和不透明 site ID；不包含事件内容、调用参数、返回值、用户标识、文件路径或原始错误。

第一版的固定上限：每个 root 512 个 `(operation, phase, site)` 聚合 key，256 个动态 listener 注册 site，`sampled` 64 条内部样本。超过上限的记录丢弃或归入 `unknown`，不会增长。

不开启 feature 时，相关 API 不存在，宿主代码不能误以为已收集指标。启用 feature 但 mode=`off` 时，快照为空，且没有观测 task 或文件。`metrics` 只给出聚合值；`sampled` 的样本有固定上限且只用于受控排障。

**出错时：**未知配置值在宿主配置层被拒绝，错误只说明配置字段和值的固定类别，不执行降级；运行中的观测更新失败不得传播到用户调用，固定容量容器直接丢弃或归入 `unknown`。

**要懂的概念：**+2：`mode` 和“source map 只在受控环境解释”的边界。宿主仍不能读取 payload 或通过观测 API调用插件代码。

### 4.3 部署者和产品用户

部署者不开启任何功能时看不到变化。Rutis 不启动 exporter、不监听新端口、不写观测文件、不自动联网。

产品用户没有观测 API，也看不到 operation、phase、CodeSiteId、source map、payload、参数、返回值、用户标识或原始错误。若产品宿主自行把聚合指标转换成健康告警，那是产品自己的脱敏接口，不属于 Rutis 输出契约。

## 五、兼容与迁移

- `observability` 是新增、无默认值的 Cargo feature；默认构建、既有插件代码、既有协议和 `PLUGIN_API` 不变。
- 未启用 feature 的宿主不能调用观测 API；需要观测的宿主必须显式启用 feature 并重新构建。
- Rust SDK、dylib bundle 和六种语言 SDK 第一版不因该 feature 改变协议或闭包 ABI；跨进程观测不属于本稿。
- `OperationId` 的旧值不复用；`CodeSiteId` 只在 `build_id` 范围内解释。删除 source map 不影响运行，只失去代码位置解释。
- `rutis-host status`、插件输出和已有诊断文字不变。后续若增加 JSON/Prometheus 输出，另写兼容设计，不把内部快照直接变成用户接口。

## 六、实施拆分

1. **类型与 feature**：已完成。`observability` feature、`OperationId`、`Phase`、`CodeSiteId`、`OutcomeCode`、`InstrumentMode`；feature-off 不增加公开 API 和内部字段。
2. **聚合后端**：已完成。固定容量 counter/active gauge/fixed-bucket histogram、root shared state 和 host-only snapshot；`off`/`metrics`/`sampled` 语义测试已覆盖。
3. **事件边界**：第一版完成 `emit` admission、selection 和 listener；listener 注册时保存 site。`QueueWait` 和 `parallel`/`serial`/`waterfall` 的 admission 尚未接入。
4. **服务和生命周期边界**：第一版完成 lookup、apply、cleanup；`Invoke` 尚未接入。错误、panic、取消映射为固定 outcome。
5. **site/source map**：第一版完成核心 site 和 Rust listener 注册位置映射，动态 site 上限 256。source map 工具和稳定业务 site 尚未实现。
6. **性能和隐私验收**：已补 feature-off 编译检查、snapshot 禁词测试、CI 中的 feature-on 测试，以及一次同进程 A/B 参考测量；mode=off 实测 +2.4%，超过 1% 目标，双入口优化、分配/CPU、无网络/无文件和 `metrics` 基准仍需补齐。
7. **文档和后续导出**：中英文设计稿已补；Prometheus/JSON、跨进程 trace、稳定业务 site 和产品告警另开设计。

## 七、不在本稿

- OpenTelemetry、tracing subscriber、tokio-console；
- Prometheus/JSON exporter、HTTP 或 socket metrics 端点；
- payload、参数、返回值、用户级标签和默认 correlation ID；
- 全量 span、动态 ring buffer、默认持久化和自动上报；
- 要求插件作者逐个手写埋点；
- 通过 backtrace 猜测已经结束的异步业务调用；
- 修改 session 协议、`PLUGIN_API`、dylib ABI 或各语言错误类型。

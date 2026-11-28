# 应用接入

[English](design-app-integration-2026-10-14.en.md)

状态：定稿；Swift 与 Kotlin 的 `RutisApp` 已实现，`start` / `stop` 的顺序与新一轮行为有端到端测试。日期：2026-10-14；状态更新：2026-11-15。基准：`main` `a763cdc`（0.10.0）。
0.19 起 D2、D5、D6、D8 与 §五按 [远程连接：只留一个会话插件](design-remote-session-2026-10-28.md) §2.6 决定 2、决定 3 改写：设备上的插件由应用自己装、自己配置，rutis 不为每条连接建实例。
依据：[远程运行时：拨出与动态接入](design-remote-runtime-dial-2026-10-14.md)（连接方式）、[多语言总体稿](design-multilang-runtimes-2026-10-03.md)、[远程插件](design-remote-plugins-2026-10-03.md)、[插件 API](guide/plugin-api.md)。
各平台：[Swift SDK](design-swift-sdk-2026-10-12.md) §七（iOS / iPadOS / macOS 应用）、[Android 应用托管](design-android-runtime-2026-10-12.md)（Kotlin）。

本文定义"应用托管 rutis 插件"的通用模型，与语言无关。Mac 上的 Swift 多进程插件不属于本文，见 Swift SDK §三。

范围外：在设备上装载新代码（下载、上传、热替换）；SDK 管理平台前后台生命周期；身份与配对体系（需要一个管理服务，不在本项目实现）；应用生态反向调用 rutis（App Intents、Android Intent）；Kotlin 桌面 JVM 运行时；在设备上运行 rutis 本体。

## 一、决策

| # | 决策 | 章节 |
| --- | --- | --- |
| D1 | 应用里的能力按 rutis 插件范式编写（`inject` / `provides` / `apply(ctx, config)` / `effect`），与其他语言的插件是同一个概念 | 三 |
| D2 | 应用连上 rutis 后自己按顺序装上它带的插件，断开或 `stop()` 时逆序卸载；rutis 不驱动它们 | 三 |
| D3 | 插件编译进应用，随应用发布；设备上不装载新代码 | 三 |
| D4 | SDK 对应用只提供 `start` / `stop`；前后台、保活、唤醒属于业务层 | 四 |
| D5 | 应用经 `services.announce` 报出它的插件提供的服务，带插件名；rutis 把它们注册为 `<id>:<插件>` | 五 |
| D6 | 插件的配置写在应用里（`RutisApp` 里每个插件可带配置，不带时用配置 Schema 的默认值）；rutis 配置里不写应用的插件 | 五 |
| D7 | rutis 不建模设备：设备号、设备信息等是普通插件提供的服务；rutis 只做插件发现与连接 | 三 |
| D8 | 不设别名，也不为每条连接建实例：多个应用提供同名服务时按内核规则，后来的被拒绝并说明原因；按设备区分是设备上插件自己的事 | 五 |
| D9 | 应用推荐按 IP / 服务器名拨出到 rutis 的接入点（各 SDK 也支持监听，见拨出稿 R1）；连接、身份、重连全部按拨出稿 | 六 |
| D10 | SDK 原生实现（Swift / Kotlin），不内嵌 Rust | 八 |

## 二、需求

核心需求：让 rutis 能使用 Apple 与 Android 设备上的能力（通讯录、通知、定位、健康数据、应用自身功能等）。

| 现实约束 | 对设计的影响 |
| --- | --- |
| 移动平台上开发者交付的是**一个应用**（签名、商店或侧载分发） | 集成单位是应用，插件随应用发布（D3） |
| 同一应用跑在不同设备、不同系统版本上，系统给的后台权限不同 | rutis 不对是否在线做假设，只看服务"在"或"不在"（D4）；设备差异由插件自己处理与提供（D7） |
| 设备在 NAT 后、地址会变、会休眠 | 应用拨出（D9） |
| 系统权限由用户授予在应用上 | 权限被拒 = `apply` 或方法调用失败，是范式内的普通错误 |

## 三、模型

```text
rutis（桌面 / 服务器）                          设备上的应用
 ├─ rutis-host/listen（wss）  ◀──拨出─────────  ├─ 业务代码：决定何时 start / stop
 ├─ 每条连接一个 session                         ├─ rutis SDK：连上后装上插件，带各自的配置
 │    └─ <id>:<插件>：应用装着的插件            │    └─ 编进应用的插件定义（范式）
 └─ 别的行按名字 inject 应用提供的服务          │         如 health、contacts、device
                                                 └─ 系统 API（授权归属应用）
```

- 范式与 [插件 API](guide/plugin-api.md) 一致：插件声明依赖与提供的服务，`apply` 里用服务、提供服务、登记清理；配置来自应用（D6）。
- 同一个插件定义既可以在 Mac 上 `serve` 成二进制，也可以交给应用托管（Swift SDK §二）。
- 插件之间：同一应用内互调拿对象本身；跨连接、跨语言按名字经 rutis。
- rutis 的职责只有两件：插件发现与连接。设备号、型号、系统版本等由插件提供（例如一个 `device` 插件），需要的行 `inject` 它即可。

## 四、SDK 对应用的面

| 原语 | 语义 |
| --- | --- |
| `start()` | 连上 rutis，按顺序装上插件（各带配置），报出它们提供的服务；断线自动重连，直到 `stop()` |
| `stop()` | 全部插件逆序清理，然后断开；可再次 `start()` |

`start()` 与 `stop()` 的先后（Swift 与 Kotlin 的 `RutisApp` 都这样实现）：

- 两次调用按调用顺序生效，各在自己的线程或 `Task` 里调用也一样：停止进行中调用的 `start()` 等这次停止完成后再开始；开始进行中调用的 `stop()` 撤销这次开始，不会在后台继续拨出；已经开始时再调用 `start()` 什么也不做。
- `stop()` 撤回服务、按逆序清理全部插件（此时 rutis 仍连着，能收到这些卸载），然后关闭连接；完成后可以再 `start()`。
- 再 `start()` 是新一轮：新 session，应用重新按 `plugins` 的顺序装上插件、重新报出服务，不沿用上一次连接的插件实例、引用或状态。每次断线重连同样如此。
- 监听模式下地址写端口 `0` 时，Swift `RutisApp` 记下第一次绑定到的端口，停止后再开始仍绑同一个端口；Kotlin 是否保留该端口：未确认。

证据：`crates/rutis-host/tests/swift_app.rs::an_apps_start_and_stop_take_effect_in_call_order`、`::an_app_that_listens_is_dialed_and_comes_back_after_stop_and_start`、`rutis-host/tests/kotlin.rs::an_application_stops_and_starts_again`；[Swift 应用](guide/swift-app.md) §3、[Kotlin 应用](guide/kotlin-app.md) §3；`docs/guarantees.md` 的 `swift/app-start-stop`。

SDK 保证：

- 无论 `stop`、网络中断还是进程被系统终止，rutis 侧看到的都是同一件事：session 卸载、`<id>:<插件>` 卸载、服务撤销、使用者停下。
- 重新连上是新的 session：应用重新装上插件，不依赖上一次连接的状态。
- 插件要持久化的数据由插件自己用平台存储 API 处理，SDK 不提供存储契约。
- 连接状态可观察，供业务层显示；SDK 不据此做任何生命周期决定。

SDK 不做：前后台切换处理、后台保活、推送唤醒、电池优化引导、权限对账。

## 五、装载与命名

- 应用自己装插件：连上（rutis 问候）之后，按 `RutisApp` 里的顺序装，配置是应用给的（`RutisApp` 的 `configs`，按插件名），不给时用配置 Schema 的默认值。规则与内核相同：插件 `inject` 的服务（应用里别的插件的，或 rutis 的）都在时才 `apply`，有一个撤走就卸载，回来再装。一个插件装载失败只在设备上报这一个（`rutis: plugin <名>: <错误>`），后面的照装；会话协议没有报给宿主的帧，宿主看到的是这个插件没有出现。断开或 `stop()` 时先撤回服务，再逆序清理。
- 报服务：两边都在握手后 offer `services` family（`link.offers`），对面 offer 了才发、对每个新的 offer 再发一遍。插件每提供一个服务，应用发一帧 `services.announce { name, service, shape, version, plugin }`（节点之间已经用的帧，加上提供它的插件名）；撤回时发 `services.withdraw { name, version }`。`version` 取自每个 session 一条递增的序列。rutis 也用同样的帧把它可共享的服务发给应用（经这个 session 来的不发回），应用里按版本取最新的、撤回即撤下；应用不把 rutis 给的服务报回去。rutis 把每个插件注册为远程插件 `<id>:<插件>`（`kim-iphone:health`），它提供的服务全局可见。
- rutis 的行不再装应用的插件：`mount` 回复的 `plugins` 为空，`rows.load` 找不到应用的插件。rutis 配置里只写一行连接插件（`rutis-host/listen` 或 `rutis-host/dial`），不列设备。
- 同名服务按内核规则：后注册的被拒绝，那个远程插件失败并说明原因。要每台设备各算一份的逻辑放在设备上；宿主上的插件要处理多台，由它自己按设备区分，或由设备上的插件各用不同的服务名（`health-<设备>`）。

## 六、连接

全部按 [远程运行时：拨出与动态接入](design-remote-runtime-dial-2026-10-14.md)：

- 应用也可以交出自己的 link（RCP、私有传输），不经过内置 WebSocket；见[移动 SDK 的自定义通道](design-mobile-custom-channel-2026-11-29.md)。

- 应用按 IP 或服务器名拨出到 rutis 的接入点；非回环必须 `wss://`（拨出稿 §三）。
- 连接以应用自报的 id 区分，过渡期用共享 token；身份、配对、吊销由将来的管理服务负责（拨出稿 §五）。
- 重连、同 id 接管按拨出稿 §六；断开即卸载这条连接的 session 与其下的 `<id>:<插件>`。Swift / Kotlin 过同一套一致性测试。

## 七、平台参考（业务层，非 SDK 义务）

| 平台 | 后台能力 | 业务层常见做法 |
| --- | --- | --- |
| macOS 应用 | 可常驻 | 登录项、菜单栏应用，常开 |
| iOS / iPadOS | 切后台后很快挂起；仅少数类别可在后台运行 | 前台 `start`、后台 `stop`；需要时用推送唤醒后短暂 `start` |
| Android | 前台服务可常驻（带常驻通知，Android 14 起须声明类型）；厂商系统可能杀进程 | 需要常驻时开前台服务并引导电池优化白名单；否则跟随界面 |
| watchOS / visionOS | 更受限 / 同 iOS | 暂不覆盖 |

接入注意事项（iOS 本地网络权限、各能力的 usage description、Android 前台服务类型等）写进各平台 SDK 指南。

## 八、实现：原生

Swift 与 Kotlin SDK 各自用原生代码实现会话协议、运行时契约与两个方向的连接，与 Python、Node、Bun、Go 一致；不内嵌 Rust（拨出稿 R8）。

| 考量 | 结论 |
| --- | --- |
| 判据 | 内嵌 Rust 连接模块只有在所有远程插件语言都能接受时才划算 |
| 各语言 | Swift、Kotlin 能接受；Python、Node / Bun 要维护按平台的预编译包矩阵；Go 只能走 cgo，破坏纯静态交叉编译，与 Go 运行时"只依赖标准库"冲突 |
| 本地多进程 | 本来就需要各语言原生的会话实现；Rust 模块只接管远程连接时收益很小，接管会话则要重写现有运行时 |
| 先例 | 现有各语言的远程运行时都是原生实现 |

- 两份实现的一致性由现有的会话与运行时一致性测试（`runtime_conformance`、`multilang`）加拨出稿的 `dial_conformance` 保证。
- 内嵌 Rust 只在"设备上运行 rutis 本体"的需求出现时再评估，另立设计。

## 九、阶段

| 阶段 | 内容 | 验收 |
| --- | --- | --- |
| 前置 | 拨出稿 R-P0、R-P1 | 见拨出稿 |
| P1 | iOS 与 Android 同步：Swift SDK 阶段 A1、Android 稿阶段 K-P1、K-P2 | 两个平台的示例应用各自拨出接入，按 rutis 配置装载插件，rutis 侧行能使用其服务；`stop` 后使用者停下，`start` 后恢复；两台设备同名插件各在自己的实例 |
| P2 | 示例能力插件与 SDK 指南（Android 稿 K-P3、Swift 形态② 授权验收） | 真机：授权提示指向应用，拒绝后错误传回 |

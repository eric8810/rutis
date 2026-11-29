# 测试覆盖审计与 0.25 减负收口

[English](testing-coverage-audit-2026-11-29.en.md)

日期：2026-11-29。范围：#1373、#1419–#1423、父项 #1374/#1376。结论：按 #1374 的「不为数字删除唯一覆盖」收口，不再追 ≥500 测试 / ≥25,000 LOC 的总数字；删除的只有同一断言的重复包装，所有被删项都有保留事实源。

## 一、单一归属

| 层 | 事实源 | 负责什么 | 不负责什么 |
| --- | --- | --- | --- |
| Rust 内核契约 | `crates/rutis/tests/core/contract.rs`、`load_window.rs`、`evicted_apply.rs`、`terminal_cleanup.rs` 等 | 生命周期、取消、卸载顺序、依赖门控、清理错误的语义 | 各语言 SDK 的语法/类型映射 |
| Cordis 对拍 | `crates/rutis/tests/core/parity.rs` | 原 Cordis spec 的对拍；每条保留原 spec 行号 | 重复的通用生命周期（由契约套件负责） |
| 形式化模型 | `crates/rutis/src/fiber/shuttle_tests.rs`、`specs/**`、`tests/faults.json` | 调度交错、TLA+/属性测试的模型证据 | 端到端进程/SDK 行为 |
| 值与协议 | `crates/rutis-bridge/tests/lang/value_roundtrip.rs`、`crates/rutis-bridge/tests/session/sdk_protocol.rs` | 七种语言的值编码、未知字段、错误码、协议边界 | 语言特有类型（BigInt/Date、Decimal/dataclass、Codable、Go struct） |
| 运行时一致性 | `crates/rutis-bridge/tests/platform/session_matrix.rs`、`crates/rutis-loader/tests/runtimes/**` | 跨语言会话、调用、取消、租约、对象引用 | 单一语言的启动细节 |
| loader 行 | `crates/rutis-loader/tests/rows/**`、`tests/go/runtime_rows.rs`、`tests/bun/bun_rows.rs`、`tests/lang/multilang_*` | 行的解析、门控、重载、运行时特有启动 | 语言 SDK 自测 |
| 事件 | `crates/rutis-loader/tests/events_conformance.rs` + `rutis-bridge/src/runtime/testing/events.expected.json` | 全部 92 个事件用例；`sampled` 放置常驻 nightly，`all` 仅手动深度检查 | 单一语言的事件 API 语法 |
| SDK 公共面 | 各语言 `public-api.*` 与 `public-api` 测试；Node/Bun/Python 的包内测试 | 导出、类型声明、语言特有行为、测试工具 | 跨语言协议（由 value/protocol 事实源负责） |
| 宿主 CLI | `crates/rutis-host/tests/config/**`、`process/**`、`dial/**` | 快速 CLI、配置、错误快照、信号、本地平台 | 真实生态项目与跨机流程 |
| E2E | `tests/e2e/tests/**` | 真实进程、崩溃恢复、节点互联、开发循环、安装/打包 | 可在宿主内快速复现的配置/单元行为 |

## 二、已删除（2026-11-29）

| 删除项 | 数量 | 保留事实源 | 原因 |
| --- | --- | --- | --- |
| `load_window.rs` 的 6 组 current/multi 手写对 | 6 测试 / 36 行 | 保留 multi-thread 版本 | 同一函数体、同一断言，只换运行时包装 |
| `contract.rs::apply_panics_complete_and_roll_back_current_thread` | 1 测试 / 5 行 | `::apply_panics_complete_and_roll_back_multi_thread` | 同上 |
| `generation_registration.rs::rejects_late_registration_current_thread` | 1 测试 / 9 行 | multi-thread runtime 版本 | 同上 |
| `parity.rs::inertia_lock_1/2/3` | 3 测试 / 约 180 行 | `contract.rs::eviction_order`、`load_window.rs` 门控用例 | 通用装载惯性/驱逐不是 Cordis 特有语义 |
| `parity.rs::plugin_error` | 1 测试 / 约 40 行 | `contract.rs::apply_failure_rolls_back`、`::emit_error_sink` | apply 失败回滚与 StartFailed sink 已由契约套件覆盖 |
| 删除后留下的 `TransitionLog`/`StatusLog` 等 helper | 38 行 | 无（不再被引用） | 只服务被删用例 |

事件侧没有删除用例：`events-all` 从周一 `all` 改为常驻 `sampled`，仍逐条跑全部 92 个用例，只降低放置组合深度（#1421）。

## 三、保留与偏离

- 保留 `parity.rs` 其余 Cordis 对拍：每条有原 spec 行号，是 Cordis 兼容性的事实源。
- 保留 `load_window.rs` 中只存在 current-thread 的 restart/update 用例：没有 multi-thread 对应；确定性调度是它们要钉的语义。
- 保留 `fiber/shuttle_tests.rs`：它是 TLA+/shuttle 模型证据，不是重复测试。
- 保留 Node/Bun/Python/Go/Swift/Kotlin 的语言特有类型与 SDK 公共面测试；它们不是 Rust 契约的重复。
- 保留 `rutis-host/tests` 与 `tests/e2e` 的分层：前者快速、可在 PR 上跑；后者真实进程、安装/打包/网络，是发布门证据。
- 数字偏离：本审计没有达到 #1374 的 ≥500 测试 / ≥25,000 LOC 目标；按 #1374 的明文允许，选择记录原因而不是删除唯一覆盖。实际减少约 12 个测试、约 300 行（含 `parity` helper），另有 #1386/#1393 已记录的大批套件退役。

## 四、验证

- `cargo test -p rutis --test core`：354 tests，0 failed。
- `cargo clippy -p rutis --all-targets --all-features -- -D warnings`：通过。
- `node tools/check-guarantees.mjs`：0 problems。
- `node tools/check-md-links.mjs`：无新增坏链。
- `events_conformance`：`sampled` 仍覆盖全部 92 个用例；`cargo test -p rutis-loader --all-features --test events_conformance --no-run` 通过。

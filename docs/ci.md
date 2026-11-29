# 持续集成（CI）

[English](ci.en.md)

本文说明 CI 现在怎么运行，以及修改 CI 时要做什么。规则依据是[质量标准](quality-standard.md) §12，耗时数据在[质量现状](quality-status.md) §8。

## 1. 规则

1. PR 只运行和这次改动有关的任务；发布前运行全部任务；每晚运行全部 `ci.yml` 与降载 `stress.yml`，打包安装、Windows dylib、`specs`、`sdk-repro`、Fuzz、三平台宿主浸泡、`cordis-latest` 和全量 events 只按改动或每周一跑（§2）；跨版本相遇固定在发布门。合并到 main 不运行检查。
2. PR 推了新提交，旧的那次运行自动取消；每晚的运行和手动运行不取消。
3. 合并只看一个检查：`ci-ok`。
4. macOS 机器少，一次运行尽量只占一个 macOS 任务。
5. 同一项检查只在一个任务里跑。
6. 改 `ci.yml` 的 PR 运行全部任务（改 `nightly.yml`、`stress.yml` 不强制触发全部发布门任务）。
7. Rust 编译缓存只在 main 上的运行（每晚的运行）里保存；PR 读取 main 的缓存，不保存自己的。
8. 时间目标：普通代码 PR 从推送到出结果 **≤ 10 分钟**（#1375：Linux 拆分 `rust` + `rust-runtimes` 并行，macOS 与 Windows 在 PR 上只跑 OS 敏感子集，不再无条件打 Kotlin fatJar 或重复跑全量 `rutis-host` / `rutis-e2e`）。用 `ci-stats` 按实测跟踪（#577）。

## 2. 有哪些 workflow

| workflow | 什么时候运行 | 做什么 |
| --- | --- | --- |
| `ci.yml` | 每个 PR；每晚由 `nightly.yml` 调用（`all=true`）；发布门里由 `release.yml` 调用（`all=true`）；手动（任何分支，`all` 默认打开） | 测试和检查（下文） |
| `nightly.yml` | 每天 UTC 19:00，main 有新提交时；手动（`force`：没有新提交也跑） | 调用 `ci.yml`（`all=true`）和 `stress.yml`（普通晚传 `weekly=false`，周一传 `weekly=true`）；每周一（`weekly`）额外跑最新已发布 Cordis 插件检查（`cordis-latest`，只报告）、`fuzz`、三平台 `soak-host`；按改动或周一调用五平台 `install.yml`、`dylib-windows.yml`、`sdk-repro`；`specs` 仅在改了 `specs/**` 时跑；`netem.yml` 暂停；失败时开问题单（下文、§7） |
| `dylib-windows.yml` | 每晚由 `nightly.yml` 按 dylib 路径或周一调用；发布门里由 `release.yml` 调用（打 `v*` tag 不再单独触发）；手动 | Windows 上的 dylib 测试 |
| `stress.yml` | 每晚由 `nightly.yml` 调用；手动 | 重复运行内核测试和多进程测试（默认 5 轮）；网络短浸泡（默认 300s）；实例的资源基线（#979）与 CPU 基线（#980）；四个 crate 的 68 个 shuttle 模型（默认 100,000 次迭代）；Linux 宿主浸泡 S8（普通晚 20 分钟；周一与手动扩展到三平台 30 分钟并运行 9 个模糊测试目标各 600s）（下文） |
| `netem.yml` | 暂停：每晚不再调用；手动 | S5 的容器版（风险 E12，#341）：两个 Docker 容器，非 loopback 地址 + TLS，netem 延迟、丢包、断网（下文） |
| `ci-stats.yml` | 每周；手动 | 统计 CI 的耗时和失败 |
| `deps.yml` | 每周；手动 | 依赖漏洞检查：`cargo deny check advisories`（不含示例项目）、`@arcships/rutis-runtime` 的 `npm audit`、Python 包的 `pip-audit`。不在 PR 上跑，不阻止合并；失败时 GitHub 通知维护者 |
| `install.yml` | 每晚由 `nightly.yml` 按打包路径或周一调用（五个平台）；发布时由 `release.yml` 调用（五个平台）；手动 | 用 `package.yml` 构建这次提交的包并安装运行：npm、PyPI、release 二进制。发布前与周一五个平台（linux-x64、linux-arm64、darwin-x64、darwin-arm64、win32-x64），手动运行默认三个平台（linux-x64、darwin-arm64、win32-x64）。linux-x64 上接着跑开发者体验场景（`tests/e2e/tests/develop/devx.rs`，#690）：每种语言从模板写一个插件、测试、`dev` 下重载、打包，两种语言的插件组装、运行、改配置、停止；一个小的 Rust 宿主开放扩展点、装进用模板写的插件、插件出错时拿到带错误码的结构化错误；触发时与发布门都跑，不通过不发版，几分钟；同一格还用这次构建的包跑只装 npm、PyPI 包的指南示例（`doc_examples.rs` 在设了 `RUTIS_E2E_ARTIFACTS` 时只跑这几份，含 open-host 第 5 节，见[函数引用](design-function-refs-2026-11-03.md) §六） |
| `release.yml` | 打 `v*` tag；手动（`dry-run` 默认打开：只跑发布门，不发布） | 发布门（调用 `ci.yml`（`all=true`）、`package.yml`、`install.yml`（五个平台）、`dylib-windows.yml`）、发布、发布后验证（[发布](release.md)） |
| `release-cli.yml` | 打 `cli-v*` tag | 发布 rutis-cli |

### 每晚的 `nightly.yml`

合并到 main 不运行任何检查：PR 已经按改动跑过相关的任务。PR 上没测到的两类问题由每晚的运行补上：路径表漏了某个依赖，PR 上该跑的任务没跑（Q12.3.3）；两个 PR 各自通过，合在一起才出问题。

- 时间：每天 UTC 19:00（北京时间凌晨 3 点）。第一个任务 `plan` 比较 main 当前的提交和上一次成功的每晚运行的提交，相同就跳过，后面的任务都不跑。
- 内容：调用 `ci.yml`（`all=true`，全部任务）与 `stress.yml`（普通晚传 `weekly=false`、`host_soak_secs=1200`；周一传 `weekly=true`、`host_soak_secs=1800`）。`plan` 用 `git diff` 看上一次成功的每晚运行到这次改了哪些文件，决定另外几项（`plan` 和 `report` 只用 `curl`、`jq`、`git`，不用 `gh`：带 `ubuntu-24.04` 标签的自托管 Linux runner 也会接这两个任务，上面没有 `gh`）：
  - `install.yml`（构建这次提交的包，五个平台安装运行；`darwin-arm64` 在自托管 macOS 上，其他格子用 GitHub 的干净机器）：在改了打包相关路径（`scripts/train.mjs`、`**/pyproject.toml`、`**/package.json`、`crates/*/Cargo.toml`、`node/rutis-host/scripts/**`）或周一时跑五平台，发布门 `release.yml` 始终跑全量五平台安装（#1375）；
  - `dylib-windows.yml`：改了 dylib 相关路径或周一时跑；
  - `ci.yml` 的 `specs`：只在改了 `specs/**` 时跑（周一也不例外，#1372）；`sdk-repro`：只有改了 SDK 可复现相关路径或周一才跑；
  - `cordis-latest`、`stress.yml` 的 `fuzz` 与 macOS/Windows `soak-host`：移至周一分支（`weekly=true`）与手动触发（#1375）；
  - `stress.yml` 的 `events-all`：每晚抽样（`RUTIS_EVENTS_PLACEMENTS=sampled`）；`all` 只作为手动发布/深度检查，不再进入常驻 nightly（#1421）。它的 `X`（发事件的插件语言）只有 `node`、`node-leaf`、`bun`、`python`、`go`：Swift 的插件只在 macOS 上构建，进不了这个 `ubuntu-24.04` 矩阵；Kotlin 要在每个分片装 JDK 17 并先构建 `:rutis-conformance:fatJar`。两者的 `X` 放置由 `ci.yml` 的 `runtimes-swift`、`runtimes-kotlin` 任务跑（写定的放置，完整运行时抽样），`events-all` 不加这两列（#624）。

  `sampled` 仍逐条跑 `events.expected.json` 的全部 92 个用例，只抽样语言/路径的放置组合；`all` 才枚举约 22,000 种放置。因此常驻 nightly 仍覆盖事件核心语义、顺序、过滤、卸载与错误场景，丢掉的只是组合深度。

  `Cargo.toml`、`Cargo.lock`、`rust-toolchain.toml`、workflow 文件有改动，或者上一次成功运行的提交不在 main 的历史里（main 被改写）时，除 `specs` 外的其余几项全部跑。每周一（UTC 19:00，北京周二 03:00）也同样运行（#576）；`specs` 只在改动触及 `specs/**` 时触发。
- 失败时 `report` 任务开问题单（§7）。
- `cordis-latest`（风险 F4，规范 Q6.14.4）：把 `node/baseline` 的 Cordis 和 dsh 插件换成最新已发布的版本（每个包取 `latest` 与 `next` 两个 dist-tag 中较新的一个，`node/baseline/latest.mjs`；锁文件不改、不提交），再跑用到它们的检查：库级挂载与原生 Cordis 对照（`rutis-bridge` 的 `dsh_baseline`）、生成的绑定（`examples/dsh-baseline`，去掉挂载的版本固定）、S6（`tests/e2e/tests/install/cordis.rs`）。最新版本之间 peer 依赖冲突、装不到一起时，先报告，再用 `--legacy-peer-deps` 安装，检查照常跑。**只报告**：上游发新版不应让 main 的每晚运行失败，所以这个任务不会失败（`continue-on-error`），`report` 不等它，也不开问题单；作业摘要列出每个包锁定的和最新的版本、每项检查的结果，失败的检查在运行页面上显示为警告。维护者看到警告后判断：是 rutis 的问题就登记 issue 修复，是上游的不兼容就在升级锁文件时处理。
- `netem`（风险 E12，#341，**暂停**：每晚不再调用，自托管 Linux 可能没有 Docker；要跑时手动运行）：调用 `netem.yml`，跑 `tests/e2e/tests/soak/netem.rs`：两个 Docker 容器在自己的 bridge 网络上，B 是监听 `wss://0.0.0.0:7443` 的 Python 运行时（证书由测试时生成的 CA 签发），A 是 `rutis-host run`，拨号 B 并在 B 上运行一行；`tc qdisc … netem` 依次加上 200 ms 延迟 + 5% 丢包、双向断网，再恢复，最后 B 换 token 重启。断言与 S5 相同：进行中的调用显式失败且只执行一次、退避上限内重连、拒绝类别可读、两个容器内无残留。用 GitHub 的 `ubuntu-24.04`（要 Docker 和 `NET_ADMIN`；自托管 Linux 是没有 Docker 的容器，§11），release 构建 `rutis-host`，约 2 分钟。**只报告**，做法同 `cordis-latest`：`netem.yml` 的 `report-only` 输入让任务 `continue-on-error`，`report` 不等它、不开问题单；失败时运行页面显示警告，失败场景的目录（每个程序的输出）上传为 artifact `e2e-netem`。手动运行：`gh workflow run netem.yml --ref <分支>`（这时失败就是失败）；本机 Linux 有 Docker 时的命令写在 `netem.rs` 开头。
- 手动运行：Actions 页面选 `nightly`，点 “Run workflow”；没有新提交也要跑时勾选 `force`，或者 `gh workflow run nightly.yml -f force=true`。在别的分支上手动运行时，比较的是那个分支上一次成功的每晚运行。
- 只想跑一次全部 CI 任务（不要安装、dylib-windows、stress）：`gh workflow run ci.yml --ref <分支>`（`all` 默认打开）。

### 每晚的 `stress.yml`

只偶尔失败的测试，在 PR 上碰巧撞到时会挡住和它无关的人。`stress.yml` 每晚把这类测试重复跑很多轮，让偶发失败先在夜里出现。它不在 PR 上跑，不影响 PR 的时间。需要大量迭代或固定时长的检查也放在这里：四个 crate 的 shuttle 模型和模糊测试（#179、#1372），宿主长时间运行的场景 S8（#192），实例的资源基线（#979）与 CPU 基线（#980）。八个任务同时运行：

| 任务 | 做什么 |
| --- | --- |
| `rutis` | 内核测试重复 `rounds` 轮（默认 5）。每轮换测试线程数（1、2、全部核数）、打乱顺序、换种子，每五轮用一次 release 构建。第一次失败就停 |
| `multiprocess` | bridge、loader 中会启动进程、打开本地通道、启动运行时进程的测试：两个 crate 的全部测试套件，除 `events_conformance`（它太长，改在 `events-all` 里跑；§4；新套件这里自动跟着跑）。`MACOS_SKIP_TESTS_*`、`WINDOWS_SKIP_TESTS_*` 不影响这里：那些测试仍启动进程，只是 PR 上不在 macOS、Windows 跑。运行时和 `rust-runtimes` 任务相同（§9）。测试只构建一次，然后重复 `rounds` 轮（默认 5），每轮换测试线程数、打乱顺序、换种子。某一轮失败也跑完所有轮，最后才让任务失败 |
| `memory` | 实例的资源基线（#979，`crates/rutis-loader/tests/close_memory.rs`）：一个 8 行的实例活着时占多少、N 个一起关闭的峰值（#977）、关完之后剩下什么（活跃字节、fiber、服务登记、事件监听者、任务）。release 构建，1000 个实例约一分钟；阈值和测得的分布写在测试里，各项数字总在作业摘要里。PR 上同一个测试在 `ci.yml` 的 `rust-runtimes` 任务里以 debug 构建跑（它在 macOS、Windows 的 skip 列表里），每晚这里以 release 构建跑 |
| `soak` | bridge 的 WebSocket 和本地通道长时间测试，各 `soak_secs` 秒（默认 300） |
| `cpu` | 实例的 CPU 基线（#980，`crates/rutis-loader/tests/close_cpu.rs`）：创建 N 个 8 行的实例（每行挂一个 `FiberStatusChanged` 监听者，共 8N 个监听者，与 Dim 在 rutis 0.17.1 上的会话一样）用多少 CPU 时间、一起关闭它们用多少，两个阶段都算到这一次排队的**状态变化全部送达**为止，以及宿主在没有调用、没有排队事件时空转多少（进程 CPU 时间，不是墙上时间）。release 构建，1000 个实例创建约 24 秒、关闭约 11 秒，数字总在作业摘要里（#1125 之后本机 release：约 5.4 秒与 1.5 秒，runner 的数字以作业摘要为准）。阈值：十倍的实例创建不超过 300 倍 CPU（实测 release 142 倍、debug 92 倍；#980 之前 150 与 124）、关闭不超过 200 倍（实测 104 与 81；之前 100 与 84）——十倍的实例本来就要约一百倍的监听者调用（每次状态变化送到 8N 个监听者），所以这两条守的是「随 N 的增长不比送达量本身更快」；空的宿主在 1 秒窗口里不超过 5% CPU（实测 0.01%）。同一个任务里还跑 `queued_emits_memory`：一个 emit 的监听者被扣住时循环「登记 + emit」，排队的 N 个 emit 共用的监听者快照要随 N 线性（实测每个约 1.9 KB；每次 emit 各存一份列表时 1024 个要 6.2 MB，平方增长）。PR 上同一个测试在 `ci.yml` 的 `rust-runtimes` 任务里以 debug 构建跑；量的是进程 CPU 时间（`clock_gettime`），所以只在 unix 上跑，Windows 的 PR 运行按 `WINDOWS_SKIP_TESTS_LOADER` 跳过它。每晚这里以 release 构建跑 |
| `shuttle` | 四个 crate 的全部 68 个 shuttle 模型：内核 28 个（`crates/rutis/src/fiber/shuttle_tests.rs`）、`rutis-bridge` 34 个（九个 `shuttle_tests.rs`）、`rutis-loader` 3 个（`src/runtime/binary/shuttle_tests.rs`）、`rutis-host` 3 个（`src/restart/shuttle_tests.rs`、`src/host_shuttle_tests.rs`），每个模型每种调度器 `shuttle_iterations` 次迭代（默认 100,000；PR 上在 `rust` 里跑 1000 次）。`rutis` 和 `rutis-bridge` 各按模型名的校验和分 4 片，`rutis-loader` 与 `rutis-host` 各占 1 片，共 10 个任务并行跑，一个模型只进一片，上限 150 分钟。失败时打印失败的调度和种子，日志作为 artifact `shuttle-log-<crate>-<分片>` 上传，作业摘要里写明怎样重放（`RUTIS_SHUTTLE_REPLAY`） |
| `fuzz` | 仅在周一（`weekly=true`）与手动触发时运行（#1375）。`fuzz/` 下的九个模糊测试目标（cargo-fuzz，nightly Rust），矩阵里每个目标一项，各 `fuzz_secs` 秒（默认 600）：`session_frame`、`session_frames`、`local_lines`、`websocket_upgrade`、`error_graph`、`dylib_meta`、`binary_manifest`、`dsh_profile_yaml`、`dsh_profile_expr`。都从仓库里的语料（`fuzz/corpus/<目标>`）开始，运行中新增的语料不保留。崩溃、卡住（单个输入超过 10 秒）或性质检查失败，该项失败：输入和日志作为 artifact `fuzz-<目标>` 上传，作业摘要里有复现命令。跑在 GitHub 的 Linux runner 上（`LINUX_RUNNER`，§11）。Go 手写的 RFC 6455 帧解析用 Go 原生 fuzz（`go/rutis/internal/runtime` 的 `FuzzFrameParsing`）：`runtimes-go` 的 `go test` 跑种子，长跑用 `go test ./internal/runtime -run '^$' -fuzz '^FuzzFrameParsing$' -fuzztime 60s` |
| `soak-host` | 端到端场景 S8（`tests/e2e/tests/soak/soak.rs`）：普通晚仅跑 Linux（`host_soak_secs=1200`，20 分钟）；周一（`weekly=true`）与手动触发跑 Linux、macOS、Windows 三平台（默认 1800 秒，#1375）。一个 `rutis-host run`（S3 的多语言配置，加一个经 TCP 代理连接的远程 Python 节点）按种子随机增删改行、重载、`kill -9` Node/Python 运行时并断链恢复，采样进程数、fd/句柄、线程与内存；随后验证 Ctrl-C / SIGTERM / `kill -9` 退出与残余检查。失败时作业摘要给出 `RUTIS_S8_SEED`、`RUTIS_S8_OPS` 重放命令并上传 `soak-s8-<平台>`。本地短跑：`cargo test -p rutis-e2e --test soak -- --ignored --nocapture`（默认 150 秒，`RUTIS_S8_SECS` 改时长）。不在 PR 上跑 |

整个 workflow 的时间由最慢的任务决定：`soak` 约 11 分钟；`multiprocess` 估计 15–20 分钟（构建约 10 分钟，5 轮每轮约 1–1.5 分钟）；`memory` 约 2–3 分钟（构建加约一分钟）；`cpu` 约 3 分钟（构建加约一分钟的测量）；`fuzz` 仅周一跑，每项约 12–15 分钟（安装 cargo-fuzz、构建，再跑 10 分钟）；`shuttle` 每片约 5–20 分钟（10 片并行，100,000 次迭代；上限 150 分钟）；`soak-host` 普通晚仅 Linux 约 25–30 分钟（构建加 20 分钟运行与退出验证），周一三平台约 35–45 分钟（30 分钟运行），上限 90 分钟。

- 失败不重试（规范 Q7.3）。
- 每轮在日志里打印线程数和种子。作业摘要里有每一轮的结果表、失败的测试名和它失败的轮次，以及重放命令：用同样的种子、线程数和顺序重跑那个测试文件。
- `multiprocess` 有失败时，每一轮每个测试文件的输出都作为 artifact `multiprocess-logs` 上传，保留 14 天。
- 手动运行：Actions 页面选 `stress`，点 “Run workflow”，可以改 `rounds`、`soak_secs`、`shuttle_iterations`、`fuzz_secs`、`host_soak_secs` 和 `weekly`；或者 `gh workflow run stress.yml -f rounds=20 -f fuzz_secs=120 -f host_soak_secs=300`。默认 `weekly=true`，全部九个任务都会运行。在本机运行 shuttle 模型和模糊测试目标的方法见 [CONTRIBUTING](../CONTRIBUTING.zh-CN.md)。
- 夜里出现的失败按 §7 处理：登记 issue，再想办法稳定复现。

## 3. PR 上怎么决定跑哪些任务

`ci.yml` 的第一个任务 `changes` 看这个 PR 改了哪些文件，输出下面几个开关。后面的任务根据开关决定跑不跑。完整运行（输入 `all` 为 true：每晚、手动运行）时所有开关都打开；不是 PR、`all` 又为 false 时所有开关都关闭，只跑 `changes` 和 `ci-ok`。

| 开关 | 改了这些文件时打开 |
| --- | --- |
| `all` | `Cargo.lock`、根目录的 `Cargo.toml`、`rust-toolchain.toml`、`.github/workflows/ci.yml`。打开时其他开关也全部打开（改 `nightly.yml`、`stress.yml` 不触发 `all`，#1375） |
| `code` | 除 `docs/**` 和 `*.md` 以外的任何文件 |
| `dylib` | dylib 相关的 crate：`rutis-dylib*`、`rutis-sdk`、`rutis-xtask`，以及链接 SDK、放着 dylib 宿主测试的 `rutis-cli` 的 `build.rs`、`src/**`、`Cargo.toml`（它的文档和许可证不影响 SDK）；`tools/*dylib*`、`tools/build-dylib-bundle.sh`、`tools/test-sdk-bundle.sh`、`tools/lib/**`、`tests/dylib-fixtures/**`。**内核 `crates/rutis` 不在内**：内核改动也会影响 SDK，但 dylib 任务在过去 88 次运行里没有失败过，内核 PR 不再为它等 20 分钟，由每晚的运行检查 |
| `packaging` | `scripts/train.mjs`、各个 `pyproject.toml` 和 `package.json`、`crates/*/Cargo.toml`、`node/rutis-host/scripts/**` |
| `docs` | 任何 `.md` 文件 |
| `bun` | `bun/**`、`node/rutis/**`、`crates/rutis-bridge`、`crates/rutis-loader`、`crates/rutis-host` |
| `go` | `go/**`、`crates/rutis-bridge`、`crates/rutis-loader`、`crates/rutis-host` |
| `kotlin` | `kotlin/**`、`crates/rutis-bridge`、`crates/rutis-loader`、`crates/rutis-host` |
| `repro` | `crates/rutis-sdk`、`crates/rutis-cli/build.rs`、`tools/test-dylib-repro.sh`、`tools/build-dylib-bundle.sh`、`tools/lib/**`。内核改动也会影响 SDK，但它的可复现检查放在完整运行里 |
| `specs` | `specs/**`（TLA+ 模型、配置、预期结果，以及记录结果的 README） |
| `swift` | `Package.swift`、`swift/**`，Swift 运行时自己的源码（loader 的 `src/runtime/swift.rs`、rutis-host 的 `src/languages/swift.rs`），以及跑 Swift 的测试文件（bridge 的 `swift_remote.rs`、`swift_runtime.rs`，loader 的 `swift_rows.rs`、`multilang_swift.rs`、`objects_cross.rs`，rutis-host 的 `swift.rs`、`swift_app.rs`，`tests/e2e/tests/develop/dev_loop.rs`）。bridge、loader、host 其他源码的改动也会影响 Swift，但只在完整运行里查（`rust` 与 `rust-runtimes` 在 Linux 上已经跑过同样的套件） |

## 4. 每个任务

“PR 上”一列是这个任务在 PR 上什么时候运行、运行哪些内容；完整运行中（手动运行、发布门，以及打开 `all` 的 PR）每个任务都运行，内容是全量的。每晚的运行按 §2 跳过少数重检查（`install`、`dylib-windows`、`specs`、`sdk-repro`）或缩小 events 的放置。

| 任务 | 机器 | PR 上 | 完整运行多做的 | 内容 |
| --- | --- | --- | --- | --- |
| `links` | Linux | `code` 或 `docs`（每个 PR 都跑） | — | 检查 Markdown 里的相对链接；改文件名、删文件也要发现。另外核对核心承诺清单 [guarantees](guarantees.md) 只含核心承诺、列出的测试存在且中英一致（`tools/check-guarantees.mjs`），核对[故障验收汇总](faults.md)：表里列的测试都还在，页面与 `tests/faults.json` 一致（`tools/check-faults.mjs`，#690） |
| `rust` | Linux | `code` | — | 工作区（除 bridge、loader、`rutis-e2e`）的全部测试；`rutis-host dev --debug` 在 Delve 下运行 Go 项目的测试（`RUTIS_TEST_DELVE=required`）；四个 crate（`rutis`、`rutis-bridge`、`rutis-loader`、`rutis-host`）的全部 68 个 shuttle 模型（1000 次迭代，用 `--cfg rutis_shuttle` 构建在 `target/shuttle`）；模糊测试入口（`crates/rutis-bridge/src/fuzzing.rs`）和 `fuzz/` 九个目标的 `--cfg fuzzing` 编译检查。与 `rust-runtimes` 并行，无需构建 Kotlin jar（#1375）。用最低支持版本（§9） |
| `rust-runtimes` | Linux | `code` | Kotlin conformance jar 与 bridge 的 Kotlin 列；Linux 上 loopback 方式启动运行时的重跑；事件一致性矩阵（`events_conformance`）的抽样放置（`RUTIS_EVENTS_PLACEMENTS=sampled`） | 与 `rust` 并行跑 `rutis-loader --all-features`（全部行类型与 `events_conformance` 写定放置，`RUTIS_TEST_RUNTIMES=bun,go,node,python`）和 `rutis-bridge --all-features`（PR 上 `RUTIS_TEST_RUNTIMES=bun,go,node,python`，改 Kotlin/bridge/loader/host 时由专门的 `runtimes-kotlin` 覆盖 Kotlin；完整运行包含 Kotlin）。用最低支持版本（§9，#1375） |
| `e2e` | Linux | `code` | 发布门（`release=true`）与手动触发时追加跨版本相遇：`cargo test -p rutis-e2e --test cross_version -- --ignored`（#209、#1375） | 端到端场景 `cargo test -p rutis-e2e`（`tests/e2e`：真实的 rutis-host 进程、项目目录、各语言的探针插件），与 `rust`、`rust-runtimes` 并行，用最低支持版本（§9）。失败时上传 artifact `e2e-linux`。安装场景由 `install.yml` 跑。S7（`embedding.rs`）`RUTIS_E2E_TENANT_CYCLES`：PR 上 20 次，完整运行 3000 次 |
| `js-py` | Linux | `code` | — | `scripts/train.mjs`；Node 包（`node/rutis`、`rutis-runtime`、`rutis-host`）和 rutis-dsh 的 dsh 测试，SDK 的测试工具在这里构建的 `rutis-host`（`RUTIS_HOST`）上运行插件；Python 单元测试（复用同一个 `rutis-host`：`rutis.testing` 在它上面跑插件）。两种 SDK 的公开面（#692）：`node/rutis/test/public-api.test.mjs` 核对 `exports` 只有 `.`、`./advanced`、`./testing`，各入口运行时的导出与手写的 `.d.ts` 一致（改 `.d.ts`）；`python/rutis/tests/test_public_api.py` 与 `python/rutis/public-api.txt` 比对 `rutis`、`rutis.advanced`、`rutis.testing`（有意的改动用 `RUTIS_PUBLIC_API_WRITE=1` 跑这个测试更新） |
| `lint` | Linux | `code` | — | `cargo fmt --check`；指南、README 和示例里没有 `rutis::internal`（它只给 rutis 自己的 crate 用，#617）；顶部测试列表里的每个名字都有对应的测试文件（§4）；`cargo clippy --workspace --all-targets --all-features -- -D warnings`。与测试并行。没有基线：警告在引入它的 PR 里改掉，升级工具链带来的新 lint 在升级的 PR 里改掉 |
| `public-api` | Linux | `code` | — | 内核的公开面（根、`rutis::events`、`rutis::host`；隐藏的 `rutis::internal` 不算）和 `crates/rutis/public-api.txt` 里的快照比对（`tools/public-api.sh`，用 `cargo-public-api` 的库（`tools/public-api`，不用要 OpenSSL 才编得出来的命令行工具）和固定日期的 nightly 读 rustdoc JSON，约 1 分钟）。加一个名字就要改快照，评审时看得见；有意的改动用 `tools/public-api.sh --write` 更新快照（#617） |
| `msrv` | Linux | 只在 `all` 时（改了 `Cargo.lock`、`Cargo.toml` 等） | 整个任务 | 用声明的 MSRV（`Cargo.toml` 的 `rust-version`）和仓库的 `Cargo.lock` 编译库和二进制（`cargo +<版本> check --workspace`，不含示例项目 `rutis-agent`、`rutis-cli`） |
| `checks` | Linux | 只在 `all` 时 | 整个任务 | bridge 各个 feature（不开、`websocket`、`cordis`、`testing`）和 loader 各个 feature（`runtimes`、`node`、`go`、`swift`）的编译检查，以及两个 crate 的测试能编译（`--no-run`；bridge 没有语言 feature，测试用哪些运行时由 `RUTIS_TEST_RUNTIMES` 决定，§4）。整个工作区的编译由 `lint` 的 clippy 覆盖。这些检查发现的是少见的 feature 组合编译错误，不跑测试 |
| `network-macos` | macOS | `code`：只跑 macOS OS 敏感子集（不打 Kotlin fatJar、不编译 Swift、不重复跑 `js-py` 已跑过的 Node/Python 包单测与 `cargo check --workspace`，#1375） | Node/Python 包在最新版上的复测、bridge（6 语言全开，含 Kotlin/Swift）、loader、`rutis-host`、`rutis-e2e` 全量、`events_conformance` 抽样放置、工作区静态编译检查 | PR 上跑最新版本 Node/Python/Bun/Go 下的进程启动、继承 fd、Unix socket、WebSocket、macOS 信号/FSEvents 重载子集及两个核心 OS 端到端场景（`stray_runtime`、`runtime_crash`，失败上传 `e2e-macos`）；完整运行覆盖最新版 6 语言全矩阵 |
| `runtimes-windows` | Windows | `code`：只跑 Windows OS 敏感子集（不打 Kotlin fatJar、不重复跑 `cargo check --workspace`，仅改 Go 时跑 Go SDK，#1375） | Kotlin fatJar + bridge（含 Kotlin）、loader、`rutis-host`、`rutis-e2e` 全量、Go SDK 测试、工作区静态编译检查 | PR 上跑 Windows loopback 交接、WebSocket、进程退出、Ctrl-Break/Job Object 与两个核心 OS 端到端场景（`stray_runtime`、`runtime_crash`）；完整运行覆盖全量 Windows 套件 |
| `runtimes-bun` | Linux | `bun`：Bun 1.4.0 | Linux 最新版；macOS 1.4.0 | Bun 运行时的全部测试，包括 loopback 方式启动的重跑 |
| `runtimes-go` | Linux | `go`：Go oldstable；`gofmt`、`go vet`、`go test -race`、Go SDK 和 rutis-host 的 Go 测试 | Linux stable；macOS oldstable；Linux 上 loopback 方式启动的重跑；`rust-runtimes` 已经跑过的那几套 cargo 测试（Go 运行时、契约套件、Go 行） | Go SDK 与 Go 运行时的全部测试，其中 `go/rutis/public_api_test.go` 把 `rutis`、`rutis/advanced`、`rutis/rutistest` 的导出声明和 `go/rutis/public-api.txt` 比对（#692；有意的改动用 `go test -run TestPublicAPI -update` 更新） |
| `runtimes-kotlin` | Linux | `kotlin`：JDK 17 | — | Kotlin SDK（`kotlin/rutis`）的 Gradle 构建与测试（先 `cargo build -p rutis-host`，测试工具跑在 `rutis-host test` 上，`RUTIS_HOST`）：jvm target 的单元测试、测试工具对两份期望文件，以及 `check` 带的 `apiCheck`（Binary Compatibility Validator，公开面在 `kotlin/rutis/rutis/api/`：jvm 的在 `api/jvm/`，有 Android SDK 时 android 的在 `api/android/`；有意的改动用 `./gradlew apiDump` 更新，#692）；runner 有 Android SDK 时还编译 android target、出 AAR。然后跑带 Kotlin 的 Rust 套件（`RUTIS_TEST_RUNTIMES` 里有 `kotlin`：会话与值、运行时契约、事件一致性中 Kotlin 作 X 与 Y、`kotlin_runtime`、多语言 `multilang_kotlin`、对象跨进程 `objects_cross` 的 Kotlin 用例；远程：拨出契约的 Kotlin 列、`kotlin_remote`、rutis-host 的 `--features kotlin --test kotlin`；租约套件 `lease_e2e` 与「宿主离开」套件 `host_gone` 的 Kotlin 列），Gradle 在 cargo 之前。`rust-runtimes` 以及完整运行中的 `network-macos`、`runtimes-windows` 的 bridge 全部 feature 也包含 `kotlin`：它们装 JDK 17，先用 Gradle 构建一致性 jar（`RUTIS_KOTLIN_JAR`） |
| `runtimes-swift` | macOS（自托管，§10） | `swift`：runner 上 Xcode 的工具链 | — | Swift SDK 自己的测试（`swift run RutisSelfTest`，`RutisTest` 用本仓库构建的 `rutis-host test`）、会话的并发部分在 ThreadSanitizer 下（`swift run --sanitize=thread --build-path .build/tsan RutisSelfTest <套件>`，只跑 `PeerTests`、`WriterTests`、`EventsConformanceTests`、`AppTests` 四个前缀：读写线程、调用与取消、事件宿主的并发发射、应用的开始与停止；竞态连同两边的栈写进日志，#630）、`Rutis` 与 `RutisTest` 的公开面和 `swift/rutis/public-api.txt` 比对（`tools/public-api-swift.sh`，读 `swift package dump-symbol-graph`；有意的改动用 `--write` 更新，#692）、runner 有 iOS SDK 时为 iOS 构建库、带 Swift 会话与运行时的 Rust 契约套件、Swift 行与 Node / Python 行一起（`swift_rows`、`multilang_swift`、调用方的行、等待环、对象跨进程 `objects_cross` 的 Swift 用例（这条命令开着 `RUTIS_TRACE`：运行时通道上的每帧和它怎样结束都进日志，中途退出的运行时能看出是哪一边先走，#1094）、远程的 Swift 运行时（`dial_conformance`、`swift_remote`）、租约套件 `lease_e2e` 与「宿主离开」套件 `host_gone` 的 Swift 列、rutis-host 的 `runtimes.swift` 与 Swift 插件开发循环（`rutis-host --test swift`、`rutis-e2e --test dev_loop`）、应用用 `RutisApp` 托管插件（`rutis-host --test swift_app`，以一个可执行程序代替应用），以及 X 为 Swift 插件的 `events_conformance`（PR 跑写定的组合，完整运行抽样） |
| `semver-rutis` | Linux | `packaging` | 整个任务 | 公开 API 和上次发布相比有没有不兼容的改动（只提示） |
| `dylib-linux-launcher`、`dylib-linux-sdk-bundle` | Linux | `dylib` | — | dylib 测试，分两个任务同时跑 |
| `dylib-linux-repro` | Linux | `repro` | 整个任务 | SDK 可复现构建（在一台机器上用两个目录各构建一次） |
| `dylib-macos` | macOS（自托管，§10） | `dylib` | 可复现构建一步 | 同样的 dylib 测试，在一个任务里依次跑，共用一次构建的 bundle；可复现构建这一步只在 `repro` 打开时跑 |
| `release-dry-run` | Linux | `packaging` | 整个任务 | 发布要用的包能构建（crate、npm 包、Python 包）。各平台的二进制和 wheel 由 `install.yml` 在每晚和发布前构建并安装（§2），PR 上不跑 |
| `sdk-repro`、`sdk-repro-macos` 及比对 | Linux、macOS（自托管，§10） | 完整运行里由 `sdk-repro` 开关决定（nightly 只在 SDK 可复现相关路径改动或每周一跑） | 整个任务 | 在两台机器上分别构建 SDK，比较结果是否相同（两个比对任务在 Linux 上跑，不占 macOS 槽位） |
| `specs` | Linux | `specs` | — | TLA+ 设计模型（`specs/`，质量标准 §11.2）：每个模型一项（矩阵），装 Java 21 和固定版本、校验过 sha256 的 `tla2tools.jar`（v1.7.4），运行模型目录下的 `run.sh`，每个配置的结果（通过、死锁、某个不变式或活性被违反）与 `expected.txt` 比较。失败时上传 TLC 日志（含反例）为 artifact `tlc-<模型>`。`cross-runtime-sync` 约 1 分钟，`remote-lease` 约 2–3 分钟，`event-close` 约 30 秒，`row-lifecycle` 约 10 秒，`call-lifecycle` 约 5 秒（16 核；GitHub 的 4 核机器上估计 5–8 分钟） |
| `ci-ok` | Linux | 总是 | — | 汇总（§5） |

### 和平台有关的测试

PR 上 macOS、Windows 跑两个 crate 的单元测试（`--lib`）和平台专项的测试套件，跳过 `ci.yml` 顶部三组列表里的名字：

- `PURE_TESTS_*`：只依赖 Rust 代码本身，不启动进程、不开 socket、除了读 fixture 不碰文件、不依赖操作系统的行为。现在这两个列表是空的：原来的纯测试并入了会启动进程的套件，按整组跳过；
- `MACOS_SKIP_TESTS_*`、`WINDOWS_SKIP_TESTS_*`：运行时和事件行为，和平台无关，Linux 的 `rust-runtimes` 任务已经用全部运行时跑过。平台专项的部分保留：进程启动、继承的 socket 与 loopback 交接、signal、网络栈，以及 Swift、Kotlin 自己的行。两个平台不完全相同：Windows 保留经 loopback 启动的运行时行，跳过它不运行的运行时的行。

`rutis-host` 与 `rutis-e2e` 在 PR 上于 macOS、Windows 也只跑 OS 敏感子集（`process`、`dial` 套件与 `crashes` 套件的 `stray_runtime`、`runtime_crash`），完整运行三个平台都跑全部套件（#1375）。新加的套件默认在三个平台上都跑，不需要记得登记；只有确认 Linux 已覆盖与操作系统无关的部分，才把它加进 skip 列表。列表里的名字找不到对应套件时，脚本报错，`lint` 任务失败，重命名或删除测试套件不会让列表悄悄失效。

传给 `cargo test` 的 `--lib --test <套件> ...` 由 `tools/platform-tests.sh` 在任务运行时生成：`crates/<crate>/tests/` 下的每个 `tests/<套件>/main.rs`（以及仍单独成二进制的 `tests/<名字>.rs`），去掉传入的列表里的名字。每晚 `stress.yml` 的 `multiprocess` 任务也用它，并把 `events_conformance` 单独剔除（它太长，改在 `events-all` 里跑）；`PURE_TESTS_*` 为空，所以 skip 列表里会启动进程的套件仍会在夜里重复（§2）。

### 测试用哪些运行时

bridge、loader 和示例里要启动语言运行时的测试，按环境变量 `RUTIS_TEST_RUNTIMES`（逗号分隔，`node`、`python`、`bun`、`go`、`swift`、`kotlin`）决定跑不跑，由 `rutis-test-support` 的 `runtimes` 判断：列出的语言找不到工具链时测试失败，写明缺什么；没列出的语言的测试打印一行 `skipped: <语言> not in RUTIS_TEST_RUNTIMES` 后返回。CI 的每个步骤按它装了的运行时设置这个变量，cargo 用 `--all-features`，不再用语言 feature 挑测试。这是测试约定，不是产品开关。本地跑时也要设，例如 `RUTIS_TEST_RUNTIMES=node,python cargo test -p rutis-loader --all-features`。

### 等待与 `clock:` 标记

测试里等一件事，就等到它发生为止：`rutis_test_support` 的 `within` / `until` / `eventually` / `Guard`（各语言 SDK 有等价实现），上限只防挂死，并随 `RUTIS_TEST_TIME_SCALE` 缩放。规则与三种合法写法见[测试时钟设计](design-test-clocks-2026-10-11.md) §3。

固定等待只在两种情况下留，并且就地标出来（`// clock: …`，任何语言都一样）：

- `// clock: weak-negative — <原因>`：确认一件事在给定时间内**没有**发生。它只可能漏报（机器慢时什么都没测到），不可能误报，同一行为在别处有确定性测试；
- `// clock: widen — <原因>`：人为撑开一个竞态窗口，断言无论命中与否都成立。

`grep -rn "clock: " crates tests node python kotlin swift go` 能把它们全列出来；没标的固定等待要么是夹具自己在模拟慢操作，要么是漏标（#1399）。

### 测试挂住时怎么办

跑整套套件的 `cargo test` 步骤都经 `tools/test-watchdog.sh`：它把命令的输出照常打到任务的日志里，同时在 `RUTIS_TEST_STALL` 秒（默认 300）没有新输出时判定为挂住，先打印最后 40 行（libtest 为还在跑的测试打的那行 `test <名字> has been running for over 60 seconds` 就在里面），再结束整个进程组，以 124 退出。没有这道闸，一次挂住要等任务的 `timeout-minutes`（45 分钟），而且失败的原因不会打出来（#1402；#1386 的 `listener_scale` 就这样挂过一次）。

按 `--test <套件> <名字过滤>` 过滤的单点步骤不包：它们跑多久由测试自己的 `within`/`Guard` 封顶，而 watchdog 分不清「一个测试慢慢跑」和「挂住」；安装类测试（跨版本相遇）更是几分钟不输出。新加跑整套的步骤时写 `bash tools/test-watchdog.sh cargo test ...`。进程级观测的测试（`go_stop`、`local_soak`、`websocket_soak`）单独跑，原因写在它们的文件头。

### 一致性矩阵

bridge 的一致性套件在哪些实现、哪些通道、哪些平台上运行（风险 C10，#176）。手写维护：增删格子、改跳过原因时同步改这张表。“跳过”的格子在测试里用 `ignore = "原因"` 标注，`cargo test` 的输出里能看到；整平台不编译的，原因写在 `cfg` 旁的注释里。

会话契约（`session::testing::session` 与畸形帧检查 `malformed`，`tests/runtime_conformance.rs`）：

| 实现 | 通道 | Linux | macOS | Windows |
| --- | --- | --- | --- | --- |
| Rust | memory | 运行 | 运行 | 运行 |
| Node、Python | Unix socket | 运行 | 运行 | 跳过：Windows 没有 Unix socket，运行时用 loopback 连接 |
| Node、Python | loopback TCP（带一次性令牌） | 运行 | 运行 | 运行 |
| Go | Unix socket | 运行 | 运行 | 跳过：同上 |
| Go | loopback TCP | 运行 | 运行 | 运行 |
| Kotlin（jvm target） | Unix socket | 运行 | 运行 | 跳过：同上 |
| Kotlin（jvm target） | loopback TCP | 运行 | 运行 | 运行 |
| Node、Python | WebSocket（夹具监听，Rust 拨入） | 运行 | 运行 | 运行 |
| Go | WebSocket | 不跑：Go SDK 的 WebSocket 监听在运行时内部（`package rutis`），会话夹具是单独的程序用不到；Go 运行时的 WebSocket 列在运行时契约里 | 同 Linux | 同 Linux |
| Kotlin | WebSocket | 不跑：同 Go，Kotlin SDK 的 WebSocket 监听在运行时里（`Rutis.serve`），会话夹具是单独的程序用不到；Kotlin 的 WebSocket 列在运行时契约里 | 同 Linux | 同 Linux |
| Bun | Unix socket、loopback TCP | 运行（畸形帧检查只在 Unix socket 上） | 运行 | 不编译：Bun 在 Windows 上不是声明支持的平台 |
| Bun | WebSocket | 不跑：Bun 运行时的 WebSocket 监听在它的监督进程里（`src/remote.ts`），会话夹具是单独的程序用不到；Bun 运行时的 WebSocket 列在运行时契约里 | 同 Linux | 同 Linux |

运行时契约（`runtime::testing::runtime`，`tests/session_matrix.rs`）：

| 实现 | 通道 | Linux | macOS | Windows |
| --- | --- | --- | --- | --- |
| Node、Python、Go | 继承的 socket（`fd:3`） | 运行 | 运行 | 跳过：Windows 不交接描述符，只有 loopback |
| Node、Python、Go | 回拨 socket 路径 | 运行 | 运行 | 跳过：同上 |
| Node、Python、Go | loopback TCP（本地传输的 `Handover::Loopback`，与 `Launcher::start` 启动运行时的方式相同，再在通道上开一个会话） | 运行 | 运行 | 运行 |
| Node、Python、Go | WebSocket（运行时监听，Rust 拨入） | 运行 | 运行 | 运行 |
| Bun | `fd:3`、回拨 socket 路径 | 运行；`runtimes-bun` 用 `RUTIS_LOCAL_HANDOVER=loopback` 重跑 | 运行 | 不编译：同上 |
| Bun | loopback TCP | 不跑单独的列：由上一行的重跑覆盖 | 同 Linux | 不编译：同上 |
| Bun | WebSocket（运行时监听，Rust 拨入） | 运行 | 运行 | 不编译：同上 |
| Swift | `fd:3`、回拨 socket 路径、loopback TCP、WebSocket（运行时监听，Rust 拨入） | 不编译：Swift 插件二进制只在 macOS | 运行（`runtimes-swift`；监听与拨出自己的规则，含 TLS，在 `tests/swift_remote.rs`） | 不编译：同 Linux |
| Kotlin（jvm target 的 `Rutis.serve`，经通用 `Launcher` 以 `java -jar` 启动） | 回拨 socket 路径 | 运行 | 运行 | 跳过：Windows 只有 loopback |
| Kotlin | loopback TCP | 运行 | 运行 | 运行 |
| Kotlin | `fd:3` | 不跑：JDK 没有包装继承描述符的公开 API（设计 §4.3） | 同 Linux | 同 Linux |
| Kotlin | WebSocket（运行时监听，Rust 拨入） | 运行 | 运行 | 运行（`rust-runtimes` 以及完整运行中 `runtimes-windows` 的 bridge 全部 feature）；监听与拨出自己的规则（状态码、坏帧、心跳、接管、两个方向的 TLS）在 `tests/kotlin_remote.rs` |
| 不声明 `fd` 的 Node 包回退到回拨 | — | 运行 | 运行 | 跳过：Windows 只有 loopback |

前两列和最后一行经 `Process` 门面启动进程，契约还检查崩溃后的退出状态；loopback、WebSocket 两列接到通道上，只检查崩溃结束会话。Windows 上 `Process` 门面的 loopback 启动由 `python_runtime.rs`、`go_runtime.rs` 等覆盖。

两个 rutis 内核之间（节点）：`rutis-bridge/tests/session/session_plugin.rs`（内存通道上的会话）与 `rutis-host/tests/process/nodes.rs`（两个宿主经 loopback WebSocket，`rutis-host/dial` 与 `rutis-host/listen`）在三个平台运行。

拨出契约（`tests/dial_conformance.rs`，rutis 起接入点，运行时以 `dial:ws://…` 连进来）：

| 实现 | Linux | macOS | Windows |
| --- | --- | --- | --- |
| Python | 运行 | 运行 | 运行；主动停止一项跳过：它发 SIGTERM，Windows 没有 |
| Go | 运行 | 运行 | 运行；主动停止一项跳过：它发 SIGTERM，Windows 没有 |
| Node | 运行 | 运行 | 运行；主动停止一项跳过：同上 |
| Bun | 运行 | 运行 | 不编译：Bun 在 Windows 上不是声明支持的平台 |
| Swift | 不编译：Swift 插件二进制只在 macOS | 运行（`runtimes-swift`） | 不编译：同 Linux |
| Kotlin（jvm target，与 Android 应用同一份代码） | 运行（`runtimes-kotlin`） | 运行（`network-macos` 完整运行） | 运行（完整运行）；主动停止一项跳过：它发 SIGTERM，Windows 没有 |

只在 Unix 上编译的其他 bridge 测试文件（原因写在各文件的 `cfg` 旁）：`bun_runtime.rs`、`bun_channel.rs`（Bun）；`local_spawn.rs`（`fd:3`、回拨两种交接，Windows 的 loopback 交接由 `local_loopback.rs` 覆盖）；`local_plugin.rs`、`value_roundtrip.rs`（Unix socket）；`local_stdio.rs`（`dup2`）；`concurrent_launch.rs`（跨 fork/exec 继承的描述符）；两个浸泡测试只在 Linux（读 `/proc`）。

### 每种改动在 PR 上跑什么

| 改动 | 运行的任务 | 预计时间（推送到结果） |
| --- | --- | --- |
| 只有文档 | `changes`、`links` | 约 1 分钟 |
| 内核 `crates/rutis` | `rust`、`rust-runtimes`、`e2e`、`js-py`、`lint`、`network-macos`、`runtimes-windows` | 约 6–10 分钟 |
| bridge、loader、host | 再加 `runtimes-bun`、`runtimes-go`（Linux 各一个版本）和 `runtimes-kotlin` | 约 7–10 分钟 |
| 只有 Kotlin SDK（`kotlin/**`） | `rust`、`rust-runtimes`、`e2e`、`js-py`、`lint`、`network-macos`、`runtimes-windows`、`runtimes-kotlin` | 约 6–10 分钟 |
| 只有 Python 包 | `rust`、`rust-runtimes`、`e2e`、`js-py`、`lint`、`network-macos`、`runtimes-windows` | 约 6–10 分钟 |
| 改了 `package.json`、`pyproject.toml`、`crates/*/Cargo.toml` | 再加 `release-dry-run` 和 `semver-rutis` | 不变，打包任务与测试并行 |
| dylib | 再加 dylib 任务；`dylib-windows.yml` | 约 20–25 分钟（dylib 的预算） |
| `ci.yml`、`Cargo.lock`、根 `Cargo.toml` | 全部，同完整运行 | 约 25–35 分钟 |

## 5. 合并条件

- `ci-ok` 是 main 分支唯一要求通过的检查。
- `ci-ok` 只看列在它 `needs` 里的任务：这些任务成功或被跳过，它就通过；有任务失败或被取消，它就失败。
- 没有列进 `ci-ok` 的任务，失败了也不会阻止合并。

## 6. 修改 CI 时要做的事

### 新增 CI 检查的流程

CI 慢下来，通常是一项一项加检查加出来的。新增检查（新任务、已有任务里的新步骤、新的版本或平台）前按下面的顺序回答：

1. **它防的是哪类问题，放在哪一级。** 级别是 PR、每晚（`nightly.yml`：`ci.yml` 的完整运行、`install.yml`、`dylib-windows.yml`、`stress.yml`）、每周。默认放每晚；只有必须在合并前拦住的问题才放 PR。放每晚的检查失败了，按 §7 优先处理，同样会被发现，只是晚一点。
2. **放 PR 的，写明它占多少时间。** 它不能让关键路径（最慢的那个任务）变长：放进一个并行的 Linux 任务，或者在已有任务里替换掉别的内容。不新增 macOS、Windows 任务；macOS、Windows 上只跑和平台有关的测试（§4）。
3. **能替换就不新增。** 例如支持矩阵的最低版本：把 Linux 任务里的版本换成最低版本，macOS 保持最新版，而不是再加一个任务跑最低版本。
4. **目标：普通代码 PR 从推送到出结果 ≤ 10 分钟（一进一出硬预算，Q12.2 / #1375）。** 用 `node tools/ci-stats.mjs [次数] [workflow] [--since 日期]` 跟踪"ordinary code"一行。超预算时必须同步拆并行或将低收益检查降级到第 2 类（周一/按需/发布门），同时定期按 ROI 淘汰长期零检出或误报高于收益的检查。
5. **结果会因外部数据变化的检查不放 PR。** 漏洞库、新版本发布会让代码没变的 PR 失败；这类检查放每周（`deps.yml`）。超出时，从关键路径上的任务开始调整：拆成并行任务，或者把成本高、很少失败的部分移到每晚。

把这几条的答案写进 PR 描述。

### 加一个任务

1. 先按上面的流程决定它放在哪一级。
2. 给它加 `needs: changes` 和 `if: needs.changes.outputs.<开关> == 'true'`（只在完整运行中跑的用 `all`）。没有合适的开关就在 `changes` 里加一个，并写进 §3。
3. 把它加进 `ci-ok` 的 `needs`。
4. 看已有任务里是不是已经在做同样的检查；能放进已有任务的，不新开任务。
5. 要用 macOS 时，先看能不能放进 `network-macos`。普通改动最多占 1 个 macOS 任务，改 dylib 时最多 2 个。
6. 写进 §4。

### 加一种语言运行时

1. `changes` 加一个这种语言的开关，包括它的运行时目录，以及 `crates/rutis-bridge`、`crates/rutis-loader`、`crates/rutis-host`。
2. 在 `rust`、`rust-runtimes`、`e2e`（最低支持版本）和 `network-macos`（最新版本）里安装这种语言（§9），在已有的 bridge、loader、host 测试步骤的 `RUTIS_TEST_RUNTIMES` 里加上它（`rutis-test-support` 的 `runtimes` 也加上这种语言和它的起进程命令）；它的测试文件默认在 macOS、Windows 上跑（§4），不需要登记。
3. 如果要测多个版本，加一个 `runtimes-<语言>` 任务：按第 1 步的开关运行，加进 `ci-ok`，PR 上只在 Linux 跑最低支持版本；其他版本和 macOS 只在完整运行中跑（做法见 `runtimes-bun` 和 `changes` 的 `bun-matrix`）。
4. 发布相关：`release-dry-run`、`scripts/train.mjs`、`release.yml` 都加上它的包。
5. 更新 §3、§4。

### 改开关对应的文件

- 改 `changes` 等于改了 `.github/workflows/ci.yml`，这个 PR 会运行全部任务。
- 如果某个任务在 PR 上被跳过，之后在每晚的运行中失败了，说明开关漏了某些文件：修好失败后，把漏掉的文件加进开关。

### 改 CI 配置

- 单独开 PR，提交类型用 `ci:`。
- 改 CI 配置的 PR 运行全部任务，所以只在 PR 上跑的那部分（例如 macOS、Windows 上的测试子集）在这个 PR 里不会跑到；合并后看之后第一个普通 PR 的运行。
- 合并后手动运行一次 `nightly.yml`（`gh workflow run nightly.yml -f force=true`），或者看第二天每晚运行的结果。

## 7. 失败怎么处理

- 每晚的运行失败时，`nightly.yml` 的 `report` 任务开一个问题单：标签 `ci`，指派给维护者，标题 `nightly: <日期> 失败`，写明失败的任务和提交范围（上一次成功的每晚运行的提交到这次的提交，附比较链接）。已经有未关闭的 `nightly:` 问题单时，在它下面追加评论，不另开。
- 每晚失败优先处理：在提交范围里找出是哪次合并引起的，修好之前不再合并可能受影响的改动。修好后关闭问题单。
- 每晚的运行比较的是上一次**成功**的运行：失败之后即使没有新提交，下一晚也会再跑一次同一段提交。想早点确认修复，手动运行 `nightly.yml`（`force`）。被手动取消的每晚运行也不算成功。
- 合并到 main 不运行检查。PR 上新的推送取消正在跑的运行。每晚的运行同一时间只有一个，不取消；手动运行和 `nightly.yml`、`release.yml` 调用的运行各自是独立的并发组，不会互相取消或替换。
- 偶尔失败的测试：先想办法稳定复现，再修。不用自动重试来掩盖。

## 8. 编译缓存

- 所有任务用 `Swatinem/rust-cache`，设置 `save-if: github.ref == 'refs/heads/main'`：只有 main 上的运行（每晚的运行，或在 main 上手动运行）保存缓存。
- PR 只能读取 main 和它自己的缓存。PR 不保存，是为了不占用仓库 10 GB 的缓存空间，把 main 的缓存挤掉。
- 自托管的 macOS runner 不用 `rust-cache`，保留自己的 target 目录（§10）。
- 加任务时照此设置（`ci.yml` 里 `rust` 任务的 `rust-cache` 处有说明）。
- 不能用缓存的检查（SDK 可复现构建）放在完整运行里，PR 只在 `repro` 打开时运行。

## 9. 版本

规则：每种语言，Linux 任务用最低支持版本，macOS 和 Windows 任务用最新版本。最低版本在每个 PR 上都验证，最新版本在 macOS、Windows 上验证，不为版本单独加任务。

| | 声明在哪 | Linux（`rust`、`rust-runtimes`、`e2e`、`js-py`、`checks`、`lint`、`runtimes-go`、`runtimes-bun`、`stress.yml` 的 `multiprocess` 和 `soak-host`） | `network-macos`、`runtimes-windows`、`stress.yml` 的 `soak-host` |
| --- | --- | --- | --- |
| Node | 各 npm 包 `package.json` 的 `engines.node` | 声明的最低主版本 | 最新的偶数主版本，手动升级 |
| Python | `python/rutis/pyproject.toml` 的 `requires-python` | 声明的最低版本 | `3.x`，自动跟随；新版本让 PR 失败时，临时写死上一版并另开 PR 修 |
| websockets | `python/rutis/pyproject.toml` 的 `network` extra | `==<下限>.*` | `>=<下限>` |
| Bun | `bun/rutis-bun/package.json` 的 `engines.bun` | 声明的最低版本 | `latest` |
| Go | `go/rutis/go.mod` | `oldstable` | `stable` |
| JDK | `kotlin/rutis` 各模块的 `jvmToolchain(17)` | 17（`runtimes-kotlin`，以及完整运行中的 `rust-runtimes`） | 17（完整运行） |
| Rust 工具链 | `rust-toolchain.toml` | 所有 workflow 的 `dtolnay/rust-toolchain@<版本>` 与它相同 | 同左 |
| MSRV | 根 `Cargo.toml` 的 `rust-version` | `msrv` 任务（完整运行） | — |

端到端场景（`rutis-e2e`）三个平台都跑：Linux 在 `e2e`（最低版本），macOS 在 `network-macos`、Windows 在 `runtimes-windows`（最新版本；Windows 上只跑不限于 Unix 的场景）。

`runtimes-go`、`runtimes-bun` 在完整运行中的 macOS 矩阵项里，Node、Python 只是跨语言行的对端，和 Linux 一样用最低版本。发布用的 Node（`release.yml`、`package.yml` 和 `ci.yml` 的 `release-dry-run`）是发布工具的版本，不属于支持矩阵。

**改了声明，要在同一个 PR 里改 CI 的版本**：改 `engines`、`requires-python`、websockets 下限或 `rust-version` 的 PR，同时改上表里对应任务的版本；否则声明的最低版本没有经过验证（Q10.3）。

**包的依赖**：两个 npm 包各有自己的 lockfile，任务在用到它之前安装：启动 Node 运行时的任务先 `npm --prefix node/rutis-runtime ci`；SDK（`node/rutis`）没有依赖，加载它或它的测试工具的任务不必为它安装什么（SDK 自己的测试仍先 `npm --prefix node/rutis ci`，顺带检查 lockfile）；Bun 运行时（`bun/rutis-bun`）同样没有依赖，启动它的任务不必安装什么。本地同样（[CONTRIBUTING](../CONTRIBUTING.zh-CN.md)）。

## 10. 自托管的 macOS runner

`ci.yml` 的 `dylib-macos`、`sdk-repro-macos`、`runtimes-swift`、`runtimes-go`/`runtimes-bun` 在完整运行时的 macOS 矩阵项，以及 `install.yml` 在每晚运行中的 `darwin-arm64`，按仓库变量 `MACOS_RUNNER` 决定跑在自托管 macOS runner 还是 GitHub 的 `macos-15` 上；`network-macos` 按 `NETWORK_MACOS_RUNNER` 决定。**所有与操作系统无关的任务**（`js-py`、`msrv`、`checks`、`release-dry-run`、`semver-rutis` 与两个 SDK 比对任务）统一留在 Linux（`LINUX_RUNNER`，§11），避免占满稀缺的 macOS 并发槽位造成排队（#1375）。其余任务仍用 GitHub 的 runner：`darwin-x64`（要 Intel 的 `macos-15-intel`）、`package.yml` 的 macOS 构建（发布用的文件）、`release.yml` 调用 `install.yml` 时和手动运行 `install.yml` 时的 `darwin-arm64`（发布前的检查用 `macos-15`）；Linux 和 Windows 的任务见 §11。

**切回 GitHub 的 runner，不用改代码**：仓库变量 `MACOS_RUNNER`（Settings → Secrets and variables → Actions → Variables）是 `runs-on` 的 JSON 值，没设置时为 `["self-hosted","macOS","ARM64"]`。设成 `"macos-15"`（带引号）就全部回到 GitHub 的 macOS；删掉变量就回到自托管。`gh variable set MACOS_RUNNER --body '"macos-15"'`。调度任务用另一个变量 `GATE_RUNNER`：没设置时是 GitHub 的 `ubuntu-24.04`，要让它们回到自托管的 Mac 就设成 `'["self-hosted","macOS","ARM64"]'`。

自托管的机器在任务之间保留状态，几个实例同时跑。这些任务开头和结尾（`if: always()`）运行 `tools/ci-self-hosted.sh`：

- 结束这个实例之前的任务留下的进程：命令行或工作目录在这个实例的工作区、target 目录或场景目录下的进程，不碰 runner 本身和别的实例的任务；
- 场景目录 `RUTIS_E2E_DIR` 是每个实例自己的 `/tmp/rutis-e2e-<runner 名>`（不用 `runner.temp`：Unix socket 路径在 macOS 上最长 104 字节，见 `tests/e2e/src/lib.rs`），开头和结尾清空；
- 编译不用 `rust-cache`（它会把缓存再上传到 GitHub），`CARGO_TARGET_DIR` 是每个实例保留的 `~/.cache/rutis-ci/<runner 名>/target`，超过 30 GB（`RUTIS_CI_TARGET_MAX_GB`）时清空；编译 dylib SDK 的任务（`dylib-macos`、`dylib-linux-*`、`dylib-windows`）例外，每次用任务自己的临时编译目录（`RUTIS_CI_FRESH_TARGET=1`）：dylib 的文件名不带哈希，不同特性、不同参数编出的 `rutis-sdk` 写同一个文件，保留的目录里出现过 cargo 认为不用重编、实际链接了另一个 `serde_json` 的 SDK（E0308，#376）；`release-dry-run` 打包前先 `cargo clean -p` 列车里的 crate（cargo 只按版本号判断 registry 来源的包要不要重编，保留的编译目录会把同版本的旧构建当成新的，见该步骤的注释）；机器上的 `cargo` 是 mbx（构建缓存）的 shim 时，不设 `CARGO_TARGET_DIR`，由 mbx 管理编译目录，并删掉这个目录（两者混用时，同一个编译目录里出现过依赖两个不同 `serde_json` 的 `rutis-sdk` 和 `rutis-cli`）；`setup-node`、`setup-go` 的缓存也只在 GitHub 的 runner 上用；
- Python 不用 `setup-python`（它的 macOS 版本只能装在 `/Users/runner` 下），用 uv 装任务要的版本，每个任务在 `runner.temp` 里建一个带 pip 的虚拟环境放进 `PATH`；
- `setup-bun` 把 Bun 装进 `~/.bun/bin`，同一台机器上的实例共用这个目录，而 `network-macos`、`install` 与完整运行里的 `runtimes-bun` 会同时往里装（版本还不一样）：**每个在自托管上装 Bun 的任务都给它一个 `runner.temp` 下的 `HOME`，不用缓存**。不隔离时，一个任务会在另一个任务替换到一半的 `bun` 上执行，报 `the Bun runtime needs Bun: bun does not run`（2026-11-06 挡了 0.21 的发布门）；
- `tools/*.sh` 留在 `/tmp/rutis-*` 的目录超过 12 小时后删除；
- 几个实例同时编译会把机器压满（10 核上 4 个实例各开 10 个 rustc，负载到过 79）：每个任务的 `CARGO_BUILD_JOBS` 和 `RUST_TEST_THREADS` 设成 CPU 数除以机器上的实例数（`~/actions-runner*/` 里有 `.runner` 的目录数），至少 2，开头会打印选的值和当时的负载。实例不装在 `~/actions-runner*` 下，或要别的值时，设仓库变量 `RUTIS_CI_JOBS`。`sdk-repro-macos` 也照此限制，不影响构建结果。
- 同样的负载也让测试的防挂死上限放长：每个 "self-hosted runner, start" 步骤按 runner 的操作系统传入仓库变量 `MACOS_TEST_TIME_SCALE`（macOS）或 `LINUX_TEST_TIME_SCALE`（Linux，§11），都没设置时是 `3`，`tools/ci-self-hosted.sh` 把它写进任务的环境 `RUTIS_TEST_TIME_SCALE`。`rutis-test-support` 的所有上限（`HANG_GUARD`、`Guard`、`within`、`eventually` 等，以及测试自己用 `scaled(...)` 的等待）都乘以它；它只放长上限，不改测试等的事件，真挂死仍在有限时间内失败（10 s 的上限变成 30 s）。本地不设就是 1；机器慢时本地也可以设，如 `RUTIS_TEST_TIME_SCALE=2 cargo test`。产品的时限不受它影响。发布门里 macOS 的任务同时排满时，这些上限没有放长，事件一致性用例有过 20 秒内等不到行启动的失败（#1003）。
- 事件一致性用例（`events_conformance`）自己的等待是另一套：`RUTIS_EVENTS_SETTLE_SCALE` 乘它的 settle 窗口（一条日志期望或 `settles` 的步骤 5 秒，`logLacks` 之后再等 300 ms，见 `crates/rutis-bridge/src/runtime/testing/events.rs`），它不跟 `RUTIS_TEST_TIME_SCALE`，两个上限要一起放。跑这个套件的任务都传入 `2`：Linux 的 `rust-runtimes`、`runtimes-kotlin`，macOS 的 `runtimes-swift`、`network-macos`，Windows 的 `runtimes-windows`。自托管的机器上这套用例本身也慢（#1003 那次就是 macOS 上等不到行启动），macOS 的步骤从 1 改成和 Linux 一样。
- Go 的编译缓存 `GOCACHE` 是每个实例自己的（`~/.cache/rutis-ci/<runner 名>/go-build`，Windows 上在 `_work/_rutis-ci/go-build`）；任务失败后，结尾一步删掉这个实例的 Go 缓存：被中途取消的任务可能留下写了一半的缓存文件，之后读到它的构建都会失败（"malformed elf file"，#374）。下一次任务重新编译 Go 的标准库，大约多一分钟。

**加一个实例前，机器上要有**：

1. runner 用 `./config.sh --labels self-hosted,macOS,ARM64 --name macos-<n>` 注册（名字在机器上唯一，目录和缓存按名字分开），`./svc.sh install && ./svc.sh start` 作为服务运行。
2. 文件描述符上限 10240：在 `~/Library/LaunchAgents/actions.runner.*.plist` 里加 `SoftResourceLimits` 和 `HardResourceLimits`，各含 `NumberOfFiles` = `10240`，然后 `./svc.sh stop && ./svc.sh start`。
3. rustup（`dtolnay/rust-toolchain` 用它装 `rust-toolchain.toml` 的版本）：`curl https://sh.rustup.rs -sSf | sh -s -- -y --default-toolchain none`。
4. Xcode 命令行工具（`xcode-select --install`）：`cc`、`codesign`、`otool`、`lipo`。`sdk-repro-macos` 打印 Xcode 版本，只有命令行工具时打印它们的版本。
5. 磁盘至少 100 GB 空闲（每个实例的 target 目录最多 30 GB，加上 `_work/_tool` 里的 Node、Python、Go、Bun）。
6. 不睡眠：`sudo pmset -a sleep 0 disksleep 0`（或在系统设置里关掉）。
7. 不需要 Homebrew：这些任务只用系统自带的 `bash`（3.2）、`perl`、`tar`、`shasum`、`lsof`、`jq`（macOS 15 起系统自带 `/usr/bin/jq`，`ci-ok` 要用），Node、Go、Bun、uv 由各自的 setup action 装进 `_work/_tool`，Python 由 uv 装进 `~/.local/share/uv`。

## 11. 自托管的 Linux runner

`ci.yml` 的 Linux 任务（`rust`、`rust-runtimes`、`e2e`、`js-py`、`links`、`lint`、`public-api`、`msrv`、`checks`、`release-dry-run`、`semver-rutis`、`runtimes-kotlin`、`runtimes-go`/`runtimes-bun` 的 Linux 矩阵项、`dylib-linux-*`、`sdk-repro` 与两个比对任务、`specs`）由仓库变量 `LINUX_RUNNER`（`runs-on` 的 JSON 值）决定跑在哪里：没设置时是 GitHub 的 `"ubuntu-24.04"`，设成 `["self-hosted","Linux"]` 就跑在组织的自托管 Linux runner 上；删掉变量就回到 GitHub。`package.yml`（要 Docker 容器）、`install.yml`、`stress.yml` 等其他工作流不受影响，只有 `stress.yml` 的 `shuttle`、`fuzz` 和 `soak-host` 的 Linux 项、`nightly.yml` 的 `cordis-latest` 也按这个变量（`soak-host` 的 macOS 项按 `MACOS_RUNNER`，Windows 项按 `WINDOWS_RUNNER`）。

这些 runner 是同一台机器（32 核、60 GB 内存）上的 4 个 Docker 容器，每个容器一个 runner，用户 `runner`，有免密 sudo，自带 Rust、Node、Go、Python，没有 `lsof`、Docker 和 Bun（Bun 由 `setup-bun` 装）。任务开头和结尾同样运行 `tools/ci-self-hosted.sh`（见上一节），区别是：

打包（`package.yml`、`release-cli.yml`）的 Linux 二进制和 wheel 在 runner 本机用 zig 链接（cargo-zigbuild、`maturin --zig`），不用容器，所以落到任何 Linux runner 上都能构建，有没有 Docker 都行。`netem.yml` 要 Docker，暂停。

- 容器里只有一个 runner，`/tmp` 是容器自己的，场景目录用最短的 `/tmp/rutis-e2e`；
- 进程的工作目录从 `/proc` 读（没有 `lsof`）；
- 容器看得到整台机器的 CPU，看不到别的容器：每个任务的并行数取仓库变量 `LINUX_CI_JOBS`（4 个容器时设 `8`），没设置时是全部 CPU 数；
- `setup-python` 在自托管的 Linux 上可以用，Python 照旧由它装。
- 机器负载高（4 个容器同时编译、同时起多个运行时），测试的防挂死上限同样按 `RUTIS_TEST_TIME_SCALE` 放长：各个 "self-hosted runner, start" 步骤传入仓库变量 `LINUX_TEST_TIME_SCALE`，没设置时是 `3`。这和上面的自托管 macOS 是同一套（见 §10）：只放长上限，不改测试等的事件。

`runtimes-windows` 和 `dylib-windows.yml` 同样由仓库变量 `WINDOWS_RUNNER` 决定：没设置时是 `"windows-2025"`，设成 `["self-hosted","Windows"]` 就跑在组织的自托管 Windows runner 上（一台 16 核的机器上 4 个实例，以 `NETWORK SERVICE` 运行；Rust 在 `C:\Rust`，有 VS Build Tools、Git、Node、Go、Python）。步骤用 Git 的 bash：机器的系统 `PATH` 里要有 `C:\Program Files\Git\bin`（改了以后重启 runner 服务）。自托管时，每个实例的编译目录和场景目录在 `_work/_rutis-ci/` 下（`checkout` 会清掉检出目录里的 `target`）；保留的编译目录超过 `RUTIS_CI_TARGET_MAX_GB`（Windows 默认 60 GB）时整个删掉，不删目录里的单个文件：cargo 仍然信任输入没变的构建脚本的产物，删掉这些文件会让之后的构建报 `couldn't read …/out/stdlib-symbols.txt`（#1029）。保留的目录里有一个 `.generation` 标记：一次改动让保留的构建不能用时把它加一，旧一代的目录在下一次任务开头清空一次，之后照旧保留。Python 不用 `setup-python`（它的 Windows 安装程序要管理员权限），用机器上的 Python，在 `runner.temp` 里建虚拟环境；并行数是 CPU 数除以 4，仓库变量 `WINDOWS_CI_JOBS` 可以改。`dylib-windows` 不用保留的那个目录，用自己任务里 `runner.temp` 下的 `target`（`_work/_temp/target`，在自托管 runner 上同样保留），它同样按 `RUTIS_CI_TARGET_MAX_GB` 清空；它的脚本把临时文件放在 `mktemp -d /tmp/rutis-*` 里，用完不删（可复现检查在里面放两份源码和两份 release 构建）；Git 的 bash 把 `/tmp` 映射到服务账户的临时目录，所有实例共用，设 `TMP`、`TEMP` 也不会改变它。所以和自托管的 Mac 一样，任务开头删掉其中超过 12 小时的 `rutis-*` 目录。`tools/test-dylib-launcher.sh` 的 Job Object 检查按进程名在整台机器上找宿主进程，所以宿主副本每次用不同的名字，别的实例同时跑这个检查不会互相干扰。机器要开长路径：注册表 `LongPathsEnabled` = 1，`git config --system core.longpaths true`。

## 12. 本地测试

要系统授权弹窗或真机、模拟器的测试不在 CI 里跑：CI 机器上授权弹窗没人点，权限状态也会在任务之间残留。改动这些部分时在本地跑一遍，PR 里写明跑过：

| 测试 | 命令 | 要什么 |
| --- | --- | --- |
| Swift 插件的系统授权（EventKit，授权归属二进制） | `cargo test -p rutis-e2e --test tcc` | macOS、Xcode；第一次运行时在弹窗里选择 |
| Android 应用托管（SDK 设备测试、示例应用拨出、两条连接、授权流程） | `tools/android-emulator.sh start`，再 `./gradlew :rutis:connectedDebugAndroidTest`（`kotlin/rutis`）与 `cargo test -p rutis-host --features android --test android -- --test-threads 1` | Android SDK、JDK 17、Python 3.12+；见 [Kotlin README](../kotlin/README.zh-CN.md) |
| macOS 上在 Delve 下调试 Go 项目（`dev --debug`；CI 只在 Linux 上装 `dlv`，macOS 上第一次调试要允许开发者工具） | 装好 `dlv` 后 `RUTIS_TEST_DELVE=required cargo test -p rutis-host --test debug` | macOS、Xcode 命令行工具、`go install github.com/go-delve/delve/cmd/dlv@latest`；弹窗里允许 |
| iOS 应用托管（SDK 自己的测试在模拟器里运行；示例应用在两台模拟器上连 `rutis-host`：实例、后台与前台、HealthKit 授权） | `bash tools/ios-selftest.sh` 与 `cargo test -p rutis-e2e --test ios_app -- --ignored` | macOS、带 iOS 模拟器运行时的 Xcode（`xcodebuild -downloadPlatform iOS`）、Python 3.12+ |

真机上的检查清单在各自的指南里（Android：[Kotlin 应用](guide/kotlin-app.md) §8；iOS：[Swift 应用](guide/swift-app.md#8-示例应用) §8）。

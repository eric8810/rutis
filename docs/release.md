# 发布

## 发布列车

除 `rutis-cli`（`cli-v*`，release-cli.yml）之外，这些包同一个版本、一起发布（0.8.0 起包括内核和 dylib 工具链）：

| 注册表 | 包 |
| --- | --- |
| crates.io | `rutis`（内核）及其宏 `rutis-macros`、`rutis-bridge`、`rutis-loader`、`rutis-host`，生成类型的 `rutis-types`；dylib 工具链 `rutis-sdk`、`rutis-abi`、`rutis-dylib`、`rutis-dylib-meta`、`rutis-dylib-launcher` |
| npm | `@arcships/rutis`、`@arcships/rutis-runtime`、`@arcships/rutis-bun`、`@arcships/rutis-host`（及 `@arcships/rutis-host-{linux,darwin}-{x64,arm64}`、`@arcships/rutis-host-win32-x64`） |
| PyPI | `rutis`、`rutis-host`（各平台的 wheel） |
| Go | `github.com/arcships/rutis/go/rutis`（tag `go/rutis/vX.Y.Z`，由 release.yml 打） |
| Maven Central | `io.github.arcships:rutis`（Kotlin Multiplatform：jvm、android）、`io.github.arcships:rutis-ksp`、`io.github.arcships:rutis-testing`（没有凭据时跳过，见下文） |
| GitHub Release | `rutis-host` 二进制 |

## 步骤

1. 改版本号：`scripts/train.mjs` 里 `crates` 列出的每个 crate 的 Cargo.toml（以及它们之间、和工作区其他 crate 对它们的依赖版本），`node/rutis`、`node/rutis-runtime`、`bun/rutis-bun`、`node/rutis-host` 的 package.json（`@arcships/rutis-host` 依赖的运行时和平台包版本），`python/rutis/pyproject.toml` 和 `python/rutis/rutis/peer.py` 的 `IMPLEMENTATION`，`go/rutis/internal/runtime/version.go` 的 `Version`，`kotlin/rutis/gradle.properties` 的 `version` 和 `kotlin/rutis/rutis/src/shared/kotlin/arcships/rutis/advanced/Versions.kt` 的 `VERSION`（Kotlin SDK，发布到 Maven Central），`swift/rutis/Sources/Rutis/Version.swift` 的 `sdkVersion`（Swift SDK，随根仓库的 `vX.Y.Z` tag 发布），`crates/rutis-host/pyproject.toml` 里 `rutis` 的范围。`node scripts/train.mjs` 检查它们一致，CI 也会跑。指南里写出的版本号（`README.md`、`README.zh-CN.md`、`docs/guide/` 的 `rust-host`、`cordis`、`typescript-plugin`、`python-plugin`、`README` 等，搜上一个版本号）也在这个 PR 里改，两种语言都改。Python 插件对 `rutis` 的下限（`python-plugin`、`plugin-api` 里的 `rutis>=0.17`，#672）不改，只在插件 API 变化时提高；`rutis-host new` 的模板写的是生成它的 rutis-host 自己的版本，不用手改。同一个 PR 里保存本版本的持久化样本（`tests/fixtures/persisted/`，见下文[持久化样本](#持久化样本)），写好发布说明 `docs/releases/X.Y.Z.md` 与 `.en.md`，并在 [CHANGELOG.md](../CHANGELOG.md) 与 [CHANGELOG.zh-CN.md](../CHANGELOG.zh-CN.md) 的表头下加这个版本的一行（版本、日期、一句话的变化、两份说明的链接）。
2. 合并 release PR（PR 上 CI 的 `release-dry-run` 通过，各包都能打包）。不用再等 main 上或每晚的运行：打 tag 后 release.yml 自己跑全部 CI 任务（第 5 步）。想在打 tag 前把整个发布门先走一遍，在分支上运行 `gh workflow run release.yml --ref <分支> -f dry-run=true`（可加 `-f tag=vX.Y.Z` 核对版本号）：发布门的任务都跑，发布、GitHub Release 和发布后验证都跳过，不用到任何 secret 和 environment。
3. 发布前在两台机器上跑一次网络冒烟（下文）。
4. **发布前 agent 试用**（每个次版本 X.Y.0 一次，不挡发版）：让 agent 按 [#663](https://github.com/arcships/rutis/issues/663)「评估方法」从零走一遍：写插件（每种语言）、用 `rutis-host` 组装插件、Rust 嵌入、14 种故障逐种打分、宿主持有者端到端。用这次的包：第 2 步发布门演练构建的包（运行的 artifact `packages`、`binary-*`、`wheels-*`），或本地 `tools/install/local-artifacts.sh`；Go SDK 与 Rust crate 还不在代理和 registry 上，用这次的源码。记下各角色要懂的概念、命令数、用时、卡住和文档不符的地方，对照 #663 的概念预算；结果写进 #663 的评估记录，新问题补进已有的 issue（没有对应的才新开）。写插件、组装插件、宿主持有者的检查已在发布门里（`tests/e2e/tests/develop/devx.rs`，第 5 步）；这一步看的是"好不好用"。
5. 打 tag `vX.Y.Z` 并推送。release.yml：核对版本 → **发布门**，以下同时开始，全部通过才发布：全部 CI 任务（调用 `ci.yml`，`all=true`、`release=true`；各任务跑在 `ci.yml` 给它的 runner 上：Linux 任务按仓库变量 `LINUX_RUNNER`，没设置时是 GitHub 的 runner，macOS、Windows 任务见 [CI](ci.md) §10、§11；跨版本测试只和比这个版本旧的发布版本对接，见下文），其中有 14 种故障各种语言的验收测试（[故障验收汇总](faults.md)）；构建五个平台的二进制、wheel 和 npm 包（package.yml，与每晚的运行同一份构建步骤），再在五个平台上从这些文件安装并运行（install.yml；linux-x64 上接着跑开发者体验场景：每种语言写插件、组装插件、宿主持有者，`tests/e2e/tests/develop/devx.rs`，#690）；Windows 上的 dylib 测试（dylib-windows.yml，含 SDK 可复现检查）。有一项不通过就什么都不发布 → 对已发布过的 crate 做 semver 检查，按依赖顺序（`node scripts/train.mjs --crates`）发布 crate，再发布 npm 包、PyPI 包（发布的就是发布门装过的文件；发布和发布后的验证都明确使用官方的 crates.io、npm、PyPI 和 Go 模块代理，不受 runner 上镜像配置的影响），Go 模块的 tag `go/rutis/vX.Y.Z` 也等发布门通过才打 → 创建 GitHub Release（说明取自 `docs/releases/X.Y.Z.en.md`，打 tag 前要写好；其中的相对链接由 `tools/release-notes.mjs` 改成指向这个 tag 的完整地址）→ **发布后验证**：等注册表能取到这个版本（`node scripts/train.mjs --npm` 列出的每个 npm 包都要能取到：`@arcships/rutis`、`@arcships/rutis-runtime`、`@arcships/rutis-bun`、`@arcships/rutis-host` 和 `@arcships/rutis-host` 的 optionalDependencies 列出的五个平台包；最多等 15 分钟，超时时列出还取不到的包），在 Linux 上从注册表安装 npm、PyPI、二进制三种渠道并运行，`cargo install` 和 Go 模块，再照着指南里标记过的示例走一遍。各步只发布注册表里还没有的版本，中途失败时修好后重新运行即可（重新运行失败的任务，或 `gh workflow run release.yml --ref vX.Y.Z -f dry-run=false`：`dry-run=false` 只能在 tag 上运行）。重新运行时这个版本可能已经发布了一部分：发布门里的跨版本测试（`tests/e2e/tests/install/cross_version.rs`）因此设了 `RUTIS_E2E_ONLY_OLDER=1`，不和这个版本本身对接，只和更早的发布版本对接。
6. 发布开始后任何一步失败时（包括 `go` 或 `github` 失败让发布后验证被跳过、只发布了一部分），release.yml 自动开一个 issue（指派给维护者；发布门失败时什么都没发布，不开 issue，失败的运行本身写明原因），正文列出每个任务的结果。看运行的日志，判断是包本身坏了还是验证或注册表的问题：包坏了时，npm 上 `npm deprecate @arcships/<包>@X.Y.Z "<原因>"`，PyPI 上在项目页面 yank 这个版本，crates.io 上 `cargo yank --version X.Y.Z <crate>`，然后发布修正版本 X.Y.(Z+1)；不撤回已经发布的文件。

需要的配置：GitHub environment `release`（`CARGO_TOKEN`、`NPM_TOKEN`）、`pypi` 和 `pypi-host`。PyPI 上 `rutis` 的 trusted publisher 指向 release.yml 与 environment `pypi`，`rutis-host` 的指向 environment `pypi-host`：两个项目的 publisher 不能完全相同，否则一次发布拿到的令牌只对其中一个有效。

发布任务可能落在自托管的 Linux runner 上（它们的镜像也带 `ubuntu-24.04` 标签，见 [CI](ci.md) §11）。那里没有 `gh`，所以 GitHub Release 与失败时开的 issue 用 `github.token` 直接调 REST API；npm 的 provenance 只认 GitHub 的 runner，自托管上不带它发布，任务摘要里给一条警告；`cargo package` 用任务自己的 `CARGO_TARGET_DIR`（自托管上 cargo 是 mbx 的 shim，保留的编译目录里建不出它的临时注册表）。

Maven Central（release.yml 的 `maven` 任务，vanniktech maven-publish 插件）用 GitHub environment `maven` 的四个 secret；缺任何一个，这一步在运行摘要里写明缺哪些并跳过，其余照常发布。维护者一次性配置：

1. 用 GitHub 账号登录 [Central Portal](https://central.sonatype.com)，在 Namespaces 里添加 `io.github.arcships`，按页面给的验证码在 arcships 组织下建一个同名的公开空仓库完成验证（验证后可删）。
2. 在 Account → Generate User Token 生成用户令牌：其 username、password 分别是 `MAVEN_CENTRAL_USERNAME`、`MAVEN_CENTRAL_PASSWORD`。
3. 生成签名用的 PGP 密钥并公开公钥：`gpg --quick-gen-key "arcships rutis" rsa4096 sign 0`，`gpg --keyserver keyserver.ubuntu.com --send-keys <密钥 id>`。`gpg --armor --export-secret-keys <密钥 id>` 的全部输出是 `MAVEN_SIGNING_KEY`，口令是 `MAVEN_SIGNING_KEY_PASSWORD`。
4. 写入 environment：`gh secret set MAVEN_CENTRAL_USERNAME --env maven`，其余三个同样（`gh secret set MAVEN_SIGNING_KEY --env maven < key.asc`）。

发布的是 `io.github.arcships:rutis`（含 `rutis-jvm`、`rutis-android`）、`io.github.arcships:rutis-ksp` 与 `io.github.arcships:rutis-testing`，自动 release；任务等部署发布完成才结束（最多一小时）；Central Portal 已发布这个版本的模块跳过（经 Portal 的 publisher API 查询，不看会滞后的 repo1.maven.org）。Portal 要发布完成（上传后 10～30 分钟）才说已发布，所以上传前先在缓存里记下这个版本上传过：重跑时若之前上传过、模块还没发布，先等它发布（最多 45 分钟），不重复上传；到时仍未发布（部署失败，或上次没真正上传）才重新上传。所以重跑安全。Maven Central 同步到搜索页可能要几十分钟，发布后验证不等它。

插件 API（`PLUGIN_API`，SDK 与运行时各有一份）只在插件看到的接口不兼容时增加。Python 插件对 `rutis` 只写下限，和运行时共用宿主环境里的同一个 `rutis`：一个版本删掉或移动了插件导入的名字时，在那一版的迁移指南里写明，插件随宿主一起升级。`PLUGIN_API` 增加时，运行时要继续加载旧的插件 API（像 0.13 继续加载 API 2 那样）；做不到时，拒绝的报错要写明插件用哪个版本的 SDK 重新构建。会话协议版本（`rutisProtocol` 与 `rutis_bridge::session::PROTOCOL`）在线格式不兼容时增加。

## 持久化样本

`tests/fixtures/persisted/<版本>/` 存每个发布版本写下的持久化数据，测试用当前代码读每一份，结果必须与当时读出的一样（风险 J3）：

| 文件 | 内容 | 测试 |
| --- | --- | --- |
| `rutis.json` | 一份尽量用到该版本所有字段的配置 | `cargo test -p rutis-host --test persisted` |
| `rutis.expected.json` | 该版本读出的结果（规范化，路径相对样本目录写成 `<dir>`） | 同上 |
| `cordis.patch.yml` | dsh 的用户层，尽量用到该版本支持的写法 | `cargo test -p rutis-dsh --test persisted` |
| `cordis.patch.expected.json` | 该版本读出的 patch 列表 | 同上 |

发布时：

1. 把上一个版本的目录复制成 `tests/fixtures/persisted/X.Y.Z/`；这一版给 `rutis.json` 或用户层加了字段、写法的，在样本里用上。
2. 用本版本的代码重新生成本版本的期望：`RUTIS_PERSISTED_WRITE=X.Y.Z cargo test -p rutis-host --test persisted` 和 `RUTIS_PERSISTED_WRITE=X.Y.Z cargo test -p rutis-dsh --test persisted`（只写 `X.Y.Z/` 下的期望文件）；检查差异，再不带变量跑一遍。
3. 旧版本的样本和期望不改。旧样本读不出原来的结果，就是不兼容变化（[质量规范](quality-standard.md) §9.3）；决定不再支持某个格式时，把样本移到 `rejected/<名字>/`，旁边的 `rutis.error` 写明错误信息，信息里要说明怎么迁移。

`rutis.json` 有格式版本（顶层 `format`，当前是 1）：改了它的含义就把 `FORMAT`（`crates/rutis-host/src/config.rs`）加一，写进发布说明。dsh 的 `cordis.patch.yml` 是 Cordis 的配置格式，没有版本，兼容只靠这些样本。

## 冒烟

```text
# 监听方（证书对应它的主机名）
cargo run -p rutis-bridge --features websocket --example smoke -- \
    listen 0.0.0.0:7443 --cert server.pem --key server.key --token secret

# 拨号方
cargo run -p rutis-bridge --features websocket --example smoke -- \
    dial wss://<监听方主机名>:7443/rutis --ca ca.pem --token secret
```

在一台机器上只走回环时不用证书：`listen 127.0.0.1:7443 --token secret` 配 `dial ws://127.0.0.1:7443/rutis --token secret`。

要看到：拨号方每秒打印 `clock: <n> in <用时>`（会话建好之前是 `clock: not here`），两边各打印一次 `session: started`，链接断了打印 `session: ended (<原因>)`。错误的 token 是 `dial: <主机>: upgrade refused with 403 Forbidden: <监听方给的原因>`（例子给的是 `not accepted here`）；不信任的 CA 是 `dial: <主机>: TLS: invalid peer certificate: UnknownIssuer`。杀掉监听方后，拨号方每秒重试一次（`dial: <主机>: Connection refused (os error 111)`），监听方起来后 1 秒内重新 `session: started`，`clock` 从 0 重新数（例子固定隔 1 秒重拨、每个会话一个新时钟；退避重连的是运行时自己的行，见下）。

断网后的心跳超时与恢复这条命令看不到：回环上断不开网，这两段由 `netem.yml` 的两个容器跑（200 ms 延迟、5% 丢包、整段断网再恢复，`tests/e2e/tests/soak/netem.rs`），要看的文字在那里。

[写一个 TypeScript 插件](guide/typescript-plugin.md) 和 [写一个 Python 插件](guide/python-plugin.md) 都由发布后验证照着走（标记过的示例，`tools/doc-examples.mjs`）。

每晚的 stress 工作流还跑两个浸泡测试（link 反复断开重连、进程反复拉起结束），检查文件描述符、线程数不增长、进程都被回收。

## 0.25.0

0.25 保持 0.23 的会话协议 5、插件 API 3 和 `rutis.json` 的 `format` 1。新增移动 SDK 的 custom-link 公开入口、`sessions.open` 的 `maxMessage`，以及可选的单行卸载预算、事件 mode 目录、托管 timer 和更完整的动态等待诊断；默认行为不变。所有包均为 0.25.0；见[发布说明](releases/0.25.0.md)与[迁移到 0.25](migration-0.25.md)。

持久化样本从 0.23.0 复制到 `tests/fixtures/persisted/0.25.0/`，`rutis.json` 用上了 `events`；`rutis.expected.json` 由当前代码重新生成，dsh 的用户层没有变化。0.23.0 及更早的样本与期望不改；`rutis.json` 的 `format` 仍是 1。

发布门与发布（2026-11-30，tag `v0.25.0` 指向 `be6dc10f`，运行 [46334355148](https://github.com/arcships/rutis/actions/runs/46334355148)）：

- 发布门 72 个任务成功，3 个正常跳过（`install / package`、`installed / package`、`report`）。
- `crates`（11 个）、`npm`（4 个）、PyPI 的 `rutis` 与 `rutis-host`、Go `go/rutis/v0.25.0`、GitHub Release 都成功；`maven` 任务成功但 Central 上传跳过：environment `maven` 的四个 secret 都没有，运行摘要里写明缺哪几个。
- 发布后验证通过：注册表取包、Linux 安装矩阵、`cargo install`、Go 模块和指南示例。

没跑：两台机器的网络冒烟、发布前的 agent 试用（[#663](https://github.com/arcships/rutis/issues/663)）。

## 0.23.0

0.23 是 1.0 前的 beta：会话协议从 4 升到 5（`ack` 帧，取消由被调方恰好结算一次；异步调用用 `awaited` 说明结果会不会被等待；七种实现之间超过 16 MiB 的参数/返回值用 `chunk` 帧分片传输），0.22 及更早的端在握手时被拒，同一部署一起升级；插件 API 仍是 3、`rutis.json` 的 `format` 仍是 1，Rust 公开 API 不删除、不改名。事件与 loader 修了行结束、卸载期间的撤表与投递顺序，事件热路径与 `instance_rows` 做了性能改造，宿主可以用 `UndeclaredPolicy` 拒绝或限定运行时未声明的服务名。所有包均为 0.23.0；见[发布说明](releases/0.23.0.md)与[迁移到 0.23](migration-0.23.md)。

0.x 的次版本号变化允许不兼容的改动：`cargo semver-checks` 与 0.22.0 的比较留给 PR 的 `release-dry-run`（本地不跑会改公开 API 快照的命令）；Rust 公开 API 没有删除或改名，内核的 `crates/rutis/public-api.txt` 快照不变；`rutis-bridge` 新增 `UndeclaredPolicy`、`rutis-loader` 的 `Instance` 新增 `rows` 字段。`rutis.json` 的 `format` 仍是 1，配置没有变化：持久化样本从 0.22.0 复制，两份期望不变；dsh 的用户层没变，`cordis.patch.yml` 原样复制。会话协议从 4 升到 5：发布门的跨版本测试（`RUTIS_E2E_ONLY_OLDER=1`）与 0.19–0.22 的发布版本相遇，只验证握手时拒绝并写明升级哪一端。`rutis-abi` 第一次进列车，crates.io 上还没有这个名字：`CARGO_TOKEN` 要能发布新的 crate。Kotlin SDK 随列车一起打版本；Maven Central 按 `release.yml` 的规则发（environment `maven` 的四个 secret，缺一个时 `maven` 任务跳过）。

发布门能在本机跑的部分跑过（2026-11-19，Linux x86-64）：

- `node scripts/train.mjs` 输出 0.23.0；列车的 11 个 crate `cargo package --locked --registry crates-io` 打包并各自验证通过（工作树有未提交改动时加 `--allow-dirty`）；四个 npm 包（`node/rutis`、`node/rutis-runtime`、`bun/rutis-bun`、`node/rutis-host`）的 `npm pack --dry-run` 都是 0.23.0。前两步就是 CI 的 `release-dry-run` 任务的一部分。
- `cargo test -p rutis-host --test persisted` 与 `cargo test -p rutis-dsh --test persisted` 通过：0.23.0 的样本与 0.22.0 逐字节相同（这一版没有给 `rutis.json` 或用户层加字段、写法）。
- `tools/check-guarantees.mjs`（219 行、1287 个标记）、`tools/formal-trace.mjs --check`、`tools/check-faults.mjs`、`tools/check-model-pr.mjs --self-test`、`tools/doc-examples.mjs --check`、`tools/check-md-links.mjs --base origin/main` 都是 0 problem。

本机没跑：`cargo semver-checks` 与 0.22.0 的比较、`tools/install/local-artifacts.sh` 与安装场景（这两项在 tag 上的 `release.yml` 里跑了）、两台机器的网络冒烟。

发布门与发布（2026-11-20，tag `v0.23.0` 指向 `18a912a8`，运行 [44674248010](https://github.com/arcships/rutis/actions/runs/44674248010)）：

- 发布门的 58 个任务全部通过：CI 的全部任务（含跨版本测试与 14 种故障的各种语言验收）、五平台的二进制与 wheel、四个 npm 包、五平台的安装场景、Windows 的 dylib 测试。
- `crates`（11 个，`rutis-abi` 首次发布）、`npm`、`pypi`、`pypi-host`、`go`（`go/rutis/v0.23.0`）、`github` 都成功；`maven` 跳过：environment `maven` 的四个 secret 都没有，运行摘要里写明缺哪几个。
- 发布后验证第一次失败在 `installed / install (linux-x64…)` 的「download the released binary」：`github` 任务只传上了 `aarch64-apple-darwin` 一个资产——它用 `assets?name=<name>` 判断已上传，而接口忽略参数、返回全部资产，第一个传上后其余全被跳过。从这次运行的 `binary-*` artifact 补传缺的 9 个资产（校验和核对过），重跑该任务 attempt 2 通过，运行整体 success；检查已改成读一次资产列表按名字过滤（[#1371](https://github.com/arcships/rutis/issues/1371)）。

没跑：两台机器的网络冒烟与断网恢复、发布前的 agent 试用（[#663](https://github.com/arcships/rutis/issues/663)）。

## 0.22.0

0.22 把形式化覆盖并进本版：会话协议有了现行规格（`docs/protocol-session.md`，82 条 `SESS-*`），1368 条现行协议规则按 0.22 来源重抽进追踪表，TLA+ 模型与内核 shuttle 模型按 0.22 对账，事件监听者的关闭接纳改成子树关闭时发布永久 marker、`Entry::live` 不再每次遍历祖先链；另外修了关闭、撤下、心跳与未知字段的边界。所有包均为 0.22.0；见[发布说明](releases/0.22.0.md)与[迁移到 0.22](migration-0.22.md)。

0.x 的次版本号变化允许不兼容的改动：`cargo semver-checks` 与 0.21.0 比较时，0.21.0 → 0.22.0 是次版本变化，工具按 major 处理，`rutis`、`rutis-bridge`、`rutis-loader` 都报 `0 checks: 0 pass, 260 skip`；加 `--release-type minor` 强制按次版本比较时，三个 crate 各跑 202 条 lint、全部通过，即 Rust 公开 API 没有不兼容改动。`crates/rutis/public-api.txt` 的快照不变，但要按 CI 固定的 `nightly-2026-10-16` 跑（`RUTIS_PUBLIC_API_TOOLCHAIN=nightly-2026-10-16 tools/public-api.sh`）：默认的 `nightly` 会多出 nightly 新加的 `impl core::marker::Forget` 行，那是 rustdoc 的变化，不是 API 变化。`rutis.json` 的 `format` 仍是 1，配置没有变化：持久化样本从 0.21.0 复制，两份期望不变；dsh 的用户层没变，`cordis.patch.yml` 原样复制。会话协议仍是 4，没有新的能力，插件 API 仍是 3：发布门的跨版本测试（`RUTIS_E2E_ONLY_OLDER=1`）与 0.21.0 相遇，两边都说协议 4，相遇正常工作。Kotlin SDK 随列车一起打版本；Maven Central 按 `release.yml` 的规则发（environment `maven` 的四个 secret，缺一个时 `maven` 任务跳过）。

发布门能在本机跑的部分跑过（2026-11-17，Linux x86-64）：

- `cargo package --locked --registry crates-io` 为列车的 10 个 crate 打包并各自验证通过；四个 npm 包（`node/rutis`、`node/rutis-runtime`、`bun/rutis-bun`、`node/rutis-host`）的 `npm pack --dry-run` 都是 0.22.0。这两步就是 CI 的 `release-dry-run` 任务。
- `tools/install/local-artifacts.sh` 建出这一平台的 5 个 npm 包、`rutis` 与 `rutis-host` 两个 wheel、`rutis-host-0.22.0-x86_64-unknown-linux-gnu.tar.gz`；sha256 对得上，解出的二进制 `--version` 是 `rutis-host 0.22.0`。
- 用这些文件跑 `RUTIS_E2E_ARTIFACTS=<目录> cargo test -p rutis-e2e --test install -- --ignored --test-threads=1`：npm、PyPI（含 `rutis[network]` 起一个远程运行时）、发布二进制（带 Go 行）三个场景都通过。本机 `/usr/bin/python3` 没有 `python3-venv`，要让 `PATH` 前面的 `python3` 能建带 pip 的 venv（`uv python install 3.12` 装的那个可以）。
- `cargo test -p rutis-host --test persisted` 与 `cargo test -p rutis-dsh --test persisted` 通过（0.22.0 的样本读出的就是期望）。
- `tools/check-guarantees.mjs`（219 行、1232 个标记）、`tools/formal-trace.mjs --check`、`tools/check-faults.mjs`、`tools/check-model-pr.mjs --self-test`、`tools/doc-examples.mjs --check` 都是 0 problem。

整套发布门已在 CI 上演练通过（2026-11-17，`gh workflow run release.yml --ref main -f dry-run=true`，run [44086850364](https://github.com/arcships/rutis/actions/runs/44086850364)）：70 个任务里 59 个成功、11 个只在发布时跑的任务跳过（crates、npm、PyPI、`rutis-host` 的 PyPI、Maven、Go、GitHub Release、发布后验证与汇总）；五个平台（linux-x64、linux-arm64、darwin-x64、darwin-arm64、win32-x64）的打包与安装都通过，Windows 的 dylib 测试跑在 GitHub 托管的 `windows-2025` 上，macOS 的 Swift 用例与其余 macOS 任务跑在自托管 macOS runner 上（`macos-1`，标签 `rutis-release`；`install / plan` 落在 `macos-2`）。第一次尝试时只有 `network-macos` 的 `dev_follows_a_python_project`（`crates/rutis-host/tests/config/dev.rs:467`）失败（汇总任务 `ci-ok` 跟着报失败），同一提交重跑通过，原因未查明。

这一版的网络冒烟只在本机回环跑过（见[冒烟](#冒烟)）：clock、证书与 CA、错误 token 的 403、不信任 CA 的 `UnknownIssuer`、杀掉监听方后重拨都看到了；两台机器和断网那一半没跑，心跳超时与恢复由 `netem.yml` 的两个容器跑。发布前的 agent 试用（#663）也还没做。

## 0.21.0

0.21 让出错时说清楚：值传不过去时带原因（`non-finite`、`cycle`、`too-deep`、`type`、`tag`、`limit`），返回值解不开是新的码 `bad-result`，参数不对时照收底层解码器的原文，同名服务、等待的原因、同步等待成环都说开发者写的那次调用（#932、#933、#936、#937）。所有包均为 0.21.0；见[发布说明](releases/0.21.0.md)与[迁移到 0.21](migration-0.21.md)。

0.x 的次版本号变化允许不兼容的改动，所以 `cargo-semver-checks` 与 0.20.1 比较时接受 Rust API 的改动（`FiberView::running` 是新增，`rutis::Error::Value` 的变体形状变了，其余不兼容处是六种语言的运行时行为，见迁移指南）。`rutis.json` 的 `format` 仍是 1，配置没有变化：持久化样本从 0.20.1 复制，期望不变；dsh 的用户层没变，`cordis.patch.yml` 原样复制。会话协议仍是 4，没有新的能力，插件 API 仍是 3：发布门的跨版本测试（`RUTIS_E2E_ONLY_OLDER=1`）与 0.20.1 相遇，相遇正常工作。Kotlin SDK 随列车一起打版本；Maven Central 按 `release.yml` 的规则发（environment `maven` 的四个 secret，缺一个时 `maven` 任务跳过）。

这一版不做网络冒烟（维护者的决定）。

## 0.20.1

0.20.1 是补丁版本：`rutis-host dev` 只对插件会加载的文件重新加载，测试文件、文档、图片、锁文件不再重启行（#1046、#1047），Node 检查器的地址可以用 `RUTIS_NODE_INSPECT` 换（#1048），`dev` 也不再打印 `services: none`（#1049）；一行的清理仍能发出事件，别的行听得到（#1041、#1050）；发布门里与装载有关的两处偶发失败修好（`dev` 不再把还在回来的路上的行说成 `stopped`，远程运行时的测试等 hello 帧；#1044、#1051）。所有包均为 0.20.1；见[发布说明](releases/0.20.1.md)。没有要迁移的：没有 API 删除或改名，插件、`rutis.json` 与 `rutis.dev.json` 都不用改。

补丁版本要和 0.20.0 兼容：`cargo-semver-checks` 与 0.20.0 比较，不接受不兼容的 Rust API 改动（这一版没有新增或删除公开 API）。`rutis.json` 的 `format` 仍是 1，配置没有变化：持久化样本从 0.20.0 复制，期望不变；dsh 的用户层没变，`cordis.patch.yml` 原样复制。会话协议仍是 4，没有新的能力，插件 API 仍是 3：发布门的跨版本测试（`RUTIS_E2E_ONLY_OLDER=1`）与 0.20.0 相遇，相遇正常工作。Kotlin SDK 随列车一起打版本；Maven Central 按 `release.yml` 的规则发（environment `maven` 的四个 secret，缺一个时 `maven` 任务跳过）。

这一版不做网络冒烟（维护者的决定）。

## 0.20.0

0.20 让插件可以写可选依赖（`optional` 与 `ctx.get`，#999），行的 `inject` 在六种语言里都算这一行的声明、运行时的行由 rutis 门控并租借（#1000、#1001），同一进程里的服务在 Go、Kotlin 也拿到对象本身（#1006、#1015），测试工具收下插件交出的定义（#1004）；卸载顺序改成清理与服务撤回在同一个逆序栈里（#1010），每个实例的常驻占用更小（#979）。所有包均为 0.20.0；见[发布说明](releases/0.20.0.md)与[迁移到 0.20](migration-0.20.md)。

0.x 的次版本号变化允许不兼容的改动，所以 `cargo-semver-checks` 与 0.19.3 比较时接受 Rust API 的改动（`Mount` 多一个公有字段 `greeting`，`rutis_bridge::runtime::GREETING` 是它的默认；其余不兼容处是六种语言的运行时行为，见迁移指南）。`rutis.json` 的 `format` 仍是 1，配置没有变化：持久化样本从 0.19.3 复制，期望不变；dsh 的用户层没变，`cordis.patch.yml` 原样复制。会话协议仍是 4，没有新的能力，插件 API 仍是 3：发布门的跨版本测试（`RUTIS_E2E_ONLY_OLDER=1`）与 0.19.3 相遇，两边都说协议 4，相遇正常工作。Kotlin SDK 随列车一起打版本；Maven Central 按 `release.yml` 的规则发：environment `maven` 缺四个 secret 里任何一个时，`maven` 任务在运行摘要里写明缺哪些并跳过，其余照常发布（仓库里看不出这个环境有没有凭据）。

这一版不做网络冒烟（维护者的决定）。

## 0.19.3

0.19.3 是补丁版本：修复 0.19.2 之后的几个 bug（#983 的清理错误、#987 与 #988 的 TypeScript 测试工具、#984 的指南例子），并按维护者的决定把 rutis 自己的两个服务改名（#986：`loader` → `rutis/loader`、`sessions` → `rutis/sessions`）。所有包均为 0.19.3；见[发布说明](releases/0.19.3.md)。**不兼容**的只有这两个服务名，改法见[迁移到 0.19](migration-0.19.md) 的「0.19.3」一节；其余与 0.19.2 兼容：`cargo-semver-checks` 与 0.19.2 比较，不接受不兼容的 Rust API 改动（这一版没有改动签名）。`rutis.json` 的 `format` 仍是 1，配置没有变化：持久化样本从 0.19.2 复制，期望不变；dsh 的用户层没变，`cordis.patch.yml` 原样复制。协议不变，没有新的能力；发布门的跨版本测试（`RUTIS_E2E_ONLY_OLDER=1`）与 0.19.2 相遇。Kotlin SDK 同 0.19.0，不发布到 Maven Central（`maven` 任务照常跳过）。

## 0.19.2

0.19.2 是补丁版本：修复会让结果出错、卡住或内存暴涨的 bug（#977 的内存峰值、#968 提前取消的装载、#934 的第 3 条、#935 的第 3、4 条、#938、#933、#932、#965、#922），并补上 0.19.0 评估里文档要猜的地方（#939）。所有包均为 0.19.2；见[发布说明](releases/0.19.2.md)。没有迁移指南：没有 API 删除或改名。

补丁版本要和 0.19.1 兼容：`cargo-semver-checks` 与 0.19.1 比较，不接受不兼容的 Rust API 改动（这一版没有新增或删除公开 API）。`rutis.json` 的 `format` 仍是 1，配置没有变化：持久化样本从 0.19.1 复制，期望不变；dsh 的用户层没变，`cordis.patch.yml` 原样复制。协议不变，没有新的能力；发布门的跨版本测试（`RUTIS_E2E_ONLY_OLDER=1`）与 0.19.1 相遇。Kotlin SDK 同 0.19.0，不发布到 Maven Central（`maven` 任务照常跳过）。

## 0.19.1

0.19.1 是补丁版本：修复 0.19.0 开发者体验评估（#663）里文档写明却做不到的几处（#934 的前两条、#935 的前两条、#933 的一条、#932 的文档例子、Swift 指南），补上 Dim 升级要用的 Rust API（#946、#941、#948）。所有包均为 0.19.1；见[发布说明](releases/0.19.1.md)。没有迁移指南：没有 API 删除或改名。

补丁版本要和 0.19.0 兼容：`cargo-semver-checks` 与 0.19.0 比较，不接受不兼容的 Rust API 改动（这一版只新增 API：`Waterfall::sync`、`Ctx::mark_scope`、`Loader::instance_rows`；`mark_scope` 离开的 `rutis::internal` 是 `doc(hidden)`、不作稳定承诺）。`rutis.json` 的 `format` 仍是 1，配置没有变化：持久化样本从 0.19.0 复制，期望不变；dsh 的用户层没变，`cordis.patch.yml` 原样复制。协议不变，没有新的能力；发布门的跨版本测试（`RUTIS_E2E_ONLY_OLDER=1`）第一次与说协议 4 的 0.19.0 相遇。Kotlin SDK 同 0.19.0，不发布到 Maven Central（`maven` 任务照常跳过）。

## 0.19.0

0.19.0 面向宿主持有者（#694）：远程连接重做（#695，S1–S5），平台清理（#694、#813），宿主自己写插件（#185），插件安装（#691），SDK 的默认入口（#692），指南按层重写（#671）。所有包均为 0.19.0；见[发布说明](releases/0.19.0.md)与[迁移到 0.19](migration-0.19.md)。

`rutis-types`（#844）首次发布到 crates.io，排在 `rutis-host` 之前（`rutis-host` 依赖它）：`CARGO_TOKEN` 要能发布新的 crate。`rutis-migrate` 退出列车，crates.io 上停在 0.18.0，不 yank（迁移指南仍写着 `cargo install rutis-migrate --version 0.18.0`）。Kotlin SDK 这一版不发布到 Maven Central（environment `maven` 没有凭据，`maven` 任务照常跳过）。

0.x 的次版本号变化允许不兼容的改动，所以 `cargo-semver-checks` 与 0.18.0 比较时接受 Rust API 的改动（连接、会话与本机运行时的 API，平台清理删掉的名字，见迁移指南）。会话协议从 3 升到 4：发布门的跨版本测试（`RUTIS_E2E_ONLY_OLDER=1`）与 0.18.0 相遇，只验证握手时拒绝并写明升级哪一端。`rutis.json` 的 `format` 仍是 1，但这是持久化样本第一次有例外：0.8–0.18 的样本删掉了 `runtimes.remote`、`rutis-bridge/peer` 行与 `peer:` 行（S4、S5），写了它们的文件在 `rejected/` 下检查被拒的文字；0.19.0 的样本从 0.18.0 复制，加上 `installed` 字段（#805）与 `rutis-host/dial`、`rutis-host/listen` 行；dsh 的用户层没有变化，`cordis.patch.yml` 原样复制。

这一版不做网络冒烟（维护者的决定）。

## 0.18.0

0.18.0 的主题是「出错时看得懂」（#694）：#677、#678、#679、#669、#676 的后半、#687、#688、#690、#702、#726，以及依赖的安全更新 #755。所有包均为 0.18.0；见[发布说明](releases/0.18.0.md)与[迁移到 0.18](migration-0.18.md)。

0.x 的次版本号变化允许不兼容的改动，所以 `cargo-semver-checks` 与 0.17.2 比较时接受 Rust API 的改动（`session::Error::Binding`、`DisposeWaitError::TimedOut` 的 `stuck` 等，见迁移指南）。`rutis.json` 的 `format` 仍是 1，格式没有变化：持久化样本从 0.17.2 复制，期望不变；dsh 的用户层没有变化，`cordis.patch.yml` 原样复制。配置按 Schema 校验（#669）只改变不合格的配置能不能运行，样本的配置照常通过。协议版本不变，只新增能力 `objects`（带方法的对象，两端都声明才用），错误节点多两个可选字段 `site`、`rethrown`；发布门（`RUTIS_E2E_ONLY_OLDER=1`）的跨版本测试与 0.17.2 相遇：0.17.2 的运行时收不到对象，这次调用以 `bad-value` 失败；0.17.2 的宿主下 0.18 运行时之间传对象以 0.17.2 的文字失败，都只影响这一次调用。

[配置 Schema 设计](design-config-schema-2026-10-27.md) §10 写的发布前在 Dim 上跑一遍，这一版按维护者的决定不做。

## 0.17.2

0.17.2 是补丁版本：修复开发者体验评估（#663）里发现的、在用的人会碰到的问题：#665、#666、#667、#668、#672、#675、#676 的前半、#682（第 4 条挪到 0.18）、#701（#703–#707 及验收后的修复）。所有包均为 0.17.2；见[发布说明](releases/0.17.2.md)。没有迁移指南：没有 API 删除或改名。

补丁版本要和 0.17.1 兼容：`cargo-semver-checks` 与 0.17.1 比较，不接受不兼容的 Rust API 改动（这一版只新增 API）。`rutis.json` 的 `format` 仍是 1，配置没有变化：持久化样本从 0.17.1 复制，期望不变；dsh 的用户层没变，`cordis.patch.yml` 原样复制。协议不变，没有新的能力；发布门的跨版本测试与 0.17.1 相遇，新增的一格 `plugins_of_a_previous_sdk_under_the_current_runtimes` 检查上一版 SDK 构建的插件在当前运行时下运行。Python 插件从这一版起只写 `rutis` 的下限（#672）：插件 API 版本不变时，Python 的 `rutis` 不删、不改插件导入的名字；指南里安装 Python 运行时的 `rutis==<版本>` 每次发布照常改。

## 0.17.1

0.17.1 是补丁版本：插件定义补上 Python、Go、Swift、Kotlin（#642 的 P2、P3：#654、#653），并修复 #619、#620（#652）与 #621（#651）；事件符合性用例 `rutis/row` 的偶发失败（#659，发布门里出现过）是测试的等待不够，由 #661 修正测试执行器。所有包均为 0.17.1；见[发布说明](releases/0.17.1.md)。没有迁移指南：没有 API 删除或改名。

补丁版本要和 0.17.0 兼容：`cargo-semver-checks` 与 0.17.0 比较，不接受不兼容的 Rust API 改动（这一版的 Rust 改动都在内部）。`rutis.json` 的 `format` 仍是 1，配置没有变化：持久化样本从 0.17.0 复制，期望不变；dsh 的用户层没有变化，`cordis.patch.yml` 原样复制。协议不变；发布门（`RUTIS_E2E_ONLY_OLDER=1`）的跨版本测试与 0.17.0 相遇。0.17.0 的宿主已经声明 `plugins`，所以 0.17.1 的 Python、Go、Swift、Kotlin 运行时接在 0.17.0 宿主下也能交出插件定义；跨版本测试没有插件定义的场景，只按 `events-v2` 判断，不用改。`persisted` 测试要求存在的样本列表补上 0.16.0、0.17.0、0.17.1（之前两个版本漏了）。

## 0.17.0

0.17.0 收敛 Rust 的公开 API（#617、#643），删除 `build.rs` 的服务清单（#647），并新增插件定义（#642 的 P1：Rust、Node、Bun）。所有包均为 0.17.0；见[发布说明](releases/0.17.0.md)与[迁移到 0.17](migration-0.17.md)。

迁移工具 `rutis-migrate` 首次发布到 crates.io，排在列车最后（它不依赖其他 rutis crate）：`CARGO_TOKEN` 要能发布新的 crate。0.x 的次版本号变化允许不兼容的改动，所以 `cargo-semver-checks` 与 0.16.0 比较时接受 Rust API 的改动。

`rutis.json` 的 `format` 仍是 1，配置没有变化：持久化样本从 0.16.0 复制，期望不变；dsh 的用户层没有变化，`cordis.patch.yml` 原样复制。协议只新增能力 `plugins`，两端都声明才用；发布门（`RUTIS_E2E_ONLY_OLDER=1`）的跨版本测试与 0.16.0 相遇，0.16.0 一端不声明 `plugins`，会话照常工作，只是不传插件定义。

## 0.16.0

0.16.0 保留 0.15.1 的平总线，删掉那个版本为了保持源码兼容留下的转接层（`Dispatch::scope`、各 SDK 的作用域辅助函数与测试工具的发出方作用域）。同时带上 0.15.1 之后就绪的修复：带 cfg 的服务方法、导出中的泛型别名实参、dev 时混合语言行的重载，以及 `Ctx::is_shutting_down()`。所有包均为 0.16.0；见[发布说明](releases/0.16.0.md)与[迁移到 0.16](migration-0.16.md)。

`rutis.json` 的 `format` 仍是 1，配置没有变化：持久化样本从 0.15.1 复制，期望不变。事件线上格式不变；发布门（`RUTIS_E2E_ONLY_OLDER=1`）的跨版本测试与 0.15.1 相遇。仍在 0.15.1 的一端会继续按自己的作用域过滤，所以要让各处都按平总线送达，所有端都要升级。

## 0.15.1

事件恢复成一条平总线（#604、#605）：送达只按名字选监听器，作用域只是过滤用的描述。这是相对 0.13–0.15.0 的行为变化。`Dispatch::scope`、各 SDK 的作用域辅助函数与测试工具的发出方作用域保留源码兼容，但被忽略。所有包均为 0.15.1；见[发布说明](releases/0.15.1.md)与[迁移到 0.15.1](migration-0.15.1.md)。

`rutis.json` 的 `format` 仍是 1，配置没有变化：持久化样本从 0.15.0 复制，期望不变。dsh 的用户层没有变化，`cordis.patch.yml` 原样复制。事件线上格式不变；发布门（`RUTIS_E2E_ONLY_OLDER=1`）的跨版本测试与 0.15.0 相遇，会话正常工作，但仍在 0.15.0 的一端会继续按自己的作用域过滤，所以要让各处都按平总线送达，所有端都要升级。

## 0.15.0

`rutis-macros`（`#[rutis::service]`，#510）首次发布到 crates.io，在列车里排在 `rutis` 之前（`rutis` 依赖它）：`CARGO_TOKEN` 要能发布新的 crate。Kotlin SDK（`io.github.arcships:rutis`、`io.github.arcships:rutis-ksp`）首次发布到 Maven Central；environment `maven` 缺 secret 时这一步跳过并在运行摘要里写明，其余照常发布。Swift 包没有注册表，SwiftPM 直接取 `v0.15.0` tag（第一个带根 `Package.swift` 的版本）。0.14 没有单独发布，它的内容在这一版里。

`rutis.json` 的 `format` 仍是 1，持久化样本从 0.13.0 复制，加上 0.13 之后新增的写法：`runtimes.go` 的 `restart`（`"on-failure"`），`runtimes.swift`（`binaries`、`idle`、`restart: "exit"`，行 `swift-MacKit:clipboard`），远程运行时的 `language` 用 `"swift"`、`"kotlin"`（连进来的 iPhone、Android 应用，各配一个 instanced 分组）和 `"kt"`（宿主拨号的应用，配一个节点行）。persisted 测试的期望照旧只记不是默认值的 `restart`，`swift` 与 `go` 记同样的字段，旧样本的期望不变。dsh 的用户层自 0.13.0 以来没有变化，`cordis.patch.yml` 原样复制。发布门（`RUTIS_E2E_ONLY_OLDER=1`）的跨版本测试与 0.13.0 相遇，两边都声明 `events-v2`，相遇正常工作（`bridge/cross-version-meetings`），早于 0.13 的版本仍被拒绝（`events/old-peer-refused`）。

## 0.13.0

第一个带统一事件（events-v2）的版本。`rutis.json` 的 `format` 仍是 1，持久化样本从 0.12.1 复制，节点行 `office` 改用 0.13 的写法：`export` 加上事件前缀 `order/*`，新增 `import: ["stock/changed"]`（事件与服务共用 `export` / `import`，一项可以是以 `*` 结尾的前缀）；节点行的配置原样交给加载器，期望里就是这两处。dsh 的用户层自 0.12.1 以来没有变化，`cordis.patch.yml` 原样复制。统一事件（#464）删除了节点行（`rutis-bridge/peer`）配置里的 `events: { out, in }`：0.12.1 及更早的样本都没有写它，期望不变；写了它的旧文件，`rutis-host check` 与启动都拒绝，信息给出改写（`the peer config field events was removed in rutis 0.13: …`，见[迁移到 0.13](migration-0.13.md#节点连接)）。这是第一次因为删除一种写法往 `rejected/` 放样本：`rejected/peer-events/` 的 `rutis.json` 有一个写着 `events` 的节点行，旁边的 `rutis.error` 是这条信息。这也是第一次跨版本相遇只验证拒绝：0.13 与每个更早的发布版本在握手时互相拒绝（`events/old-peer-refused`）；发布门（`RUTIS_E2E_ONLY_OLDER=1`）与 0.12.1 相遇，全部是拒绝。从 0.13.1 起上一版本也声明 `events-v2`，相遇恢复为正常工作（`bridge/cross-version-meetings`）。

## 0.12.0

持久化样本的 `rutis.json` 加上 0.11 之后新增的 `restart`：`runtimes.node` 为 `"on-failure"`，`runtimes.py` 为 `"exit"`，`runtimes.bun` 为 `"no"`（默认值）；`format` 仍是 1。persisted 测试的期望记下不是默认值的 `restart`，所以 `"no"` 不出现在期望里，旧样本的期望不变。dsh 的用户层自 0.11.0 以来没有变化，`cordis.patch.yml` 原样复制。这也是第一次在发布门里跑跨版本相遇（#426，CI 的 `e2e` 任务）：发布门设了 `RUTIS_E2E_ONLY_OLDER=1`，只和更早的发布版本对接，这一版是 0.11.0。

## 0.11.0

为了让 leaf 插件事件（#343）早点可用而提前发布的一版。持久化样本的 `rutis.json` 加上 0.10 之后新增的远程运行时字段：`runtimes.remote[]` 的 `listen` 与 `instances`（连进来的运行时，配一个顶层 `instanced` 分组）和 `"language": "bun"`；`format` 仍是 1。persisted 测试的期望从这一版起也记下远程运行时的 `listen` 与 `instances`（写了才有），并检查运行时名字和连进来的运行时的配置，旧样本的期望不变。

## 0.10.0

第一次在发布 PR 里保存持久化样本（0.8.0–0.9.1 的样本是 #284 事后补的），也是 `rutis.json` 第一次有顶层 `format`：没写 `format` 的旧文件按 1 读，所以 0.10.0 的期望与 0.9.1 相同，只是样本多了 `"format": 1`。[写一个 Python 插件](guide/python-plugin.md) 的示例从这一版起由发布后验证照着走（#259），不再人工走。

## 0.9.0

Bun 运行时 `@arcships/rutis-bun` 和 Go 模块 `go/rutis` 首次发布。npm 上 `@arcships/rutis-bun` 是新包名，`NPM_TOKEN` 要能在 `@arcships` 下发布新包；Go 模块由 release.yml 打 `go/rutis/v0.9.0` tag 发布，Go module proxy 从这个 tag 取。发布前 `rutis-host new --lang bun|go` 生成的项目装不上依赖。这也是第一次走发布门和发布后验证（#254）：linux-arm64、darwin-x64 两个安装格子在打 tag 前还没在 CI 上跑过。

## 0.8.0

内核和 dylib 工具链从这一版起并入列车，只推 `v0.8.0`；`rutis-v*` tag 和 publish-rutis.yml 停用。`rutis-sdk`、`rutis-dylib`、`rutis-dylib-meta`、`rutis-dylib-launcher` 是首次发布到 crates.io。

## 0.7.0

0.7.0 是列车的首次发布，基于内核 0.6.1，只推 `v0.7.0`，不打 `rutis-v*`。除 `rutis-loader`（此前有 0.1.0）外各包在注册表上都是新名字：PyPI 需先为 `rutis`、`rutis-host` 配置 pending publisher。发布成功后撤下 crates.io 和 npm 上的旧 `rutis-interop`。

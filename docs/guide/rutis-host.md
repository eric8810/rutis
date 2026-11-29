# rutis-host 与 rutis.json

`rutis-host` 是不需要写 Rust 的宿主：它把内核、插件加载、本机的 Node / Python / Go / Swift 运行时和网络连接组装好，由一份 `rutis.json` 驱动。这一页写给组装插件的人：装别人写的插件、写 `rutis.json`、运行并试一下；插件作者也用它在本地开发。需要自定义 Rust 服务的应用见 [在 Rust 应用里嵌入](rust-host.md)；在自己的 Rust 产品里开放插件，见 [做一个开放插件的宿主](open-host.md)。

## 快速上手

用两个插件组装一个宿主：TypeScript 写的 `greeter` 提供 `greeter` 服务（`hello(name)`）；Python 写的 `welcome` 用这个服务，提供 `welcome` 服务（`everyone(names)`）。插件平常从 npm、PyPI 装（`npm:@your-name/greeter`、`pypi:your-name-welcome`）；这里两个插件项目由 `rutis-host new` 在本地生成、从文件装，所以每一步都能照原样运行。需要 Node 22 或更高，以及 [uv](https://docs.astral.sh/uv/) 和 Python 3.12 或更高。

1. 生成两个插件项目。`greeter` 用模板原样，打成 npm 包（`npm pack` 先运行 `prepack`，用 `tsc` 构建）：

<!-- example: rutis-host run -->
```bash
npx @arcships/rutis-host new greeter --lang node
cd greeter
npm install
npm pack                                              # 打出 greeter-0.1.0.tgz
cd ..
npx @arcships/rutis-host new welcome --lang python
```

`welcome/src/welcome/__init__.py` 换成用 `greeter` 的插件（模板自带的测试测的是原来的代码，这里不跑它；怎样写插件见 [Python 插件](python-plugin.md)）：

<!-- example: rutis-host file=welcome/src/welcome/__init__.py -->
```python
from rutis import define_plugin


class Welcome:
    def __init__(self, greeter):
        self.greeter = greeter

    async def everyone(self, names: list[str]) -> list[str]:
        return [await self.greeter.hello(name) for name in names]


def apply(ctx, config):
    ctx.provide("welcome", Welcome(ctx.use("greeter")))


plugin = define_plugin(apply, inject=["greeter"], provides={"welcome": Welcome})
```

2. 建宿主自己的目录，装 `rutis-host`，再用它装两个插件：

<!-- example: rutis-host run -->
```bash
mkdir app
cd app
npm init -y
npm install -D @arcships/rutis-host                   # rutis-host 带着 Node 运行时
npx rutis-host add ../greeter/greeter-0.1.0.tgz       # npm 包：装进这里的 Node 项目
npx rutis-host add ../welcome                         # Python 项目：没有 .venv 时先建好，装上同版本的 rutis
```

`add` 只要知道插件从哪里来（`npm:`、`pypi:`、Go 模块路径、本地路径），语言、包管理器、环境和行名都由它决定。包管理器的输出之后，每装一个，它打印插件的介绍（版本、`inject`、`provides`、配置 Schema）和 `check` 对这一行的结论：

```text
installed ../greeter/greeter-0.1.0.tgz 0.1.0 (node) into /home/me/app: plugin greeter
greeter (greeter): ok
  version: "0.1.0"
  inject: []
  provides: {"greeter":{"hello":"async"}}
  config: {"type":"object","properties":{"greeting":{"type":"string","default":"Hello"}}}
rutis.json: added row greeter, runtimes.node
installed ../welcome 0.1.0 (py) into /home/me/app/.venv: plugin welcome
welcome (py:welcome): ok
  version: "0.1.0"
  inject: ["greeter"]
  provides: {"welcome":{"everyone":"async"}}
rutis.json: added row welcome, runtimes.py
```

先装 `welcome` 时，它这一行的结论是 `cannot run: nothing provides greeter`；`add` 仍以 0 退出，装上 `greeter` 后就好了。

`add` 写好的 `rutis.json`：要启动的运行时（`runtimes`）、装了什么（`installed`）、每个插件一行（`rows`；行名 `name` 由 `add` 写好：Node 是包名，Python 是 `py:<入口点>`）：

```json
{
  "format": 1,
  "runtimes": {
    "node": {},
    "py": {}
  },
  "installed": {
    "greeter": {
      "from": "../greeter/greeter-0.1.0.tgz"
    },
    "py:welcome": {
      "from": "../welcome"
    }
  },
  "rows": [
    {
      "id": "greeter",
      "name": "greeter"
    },
    {
      "id": "welcome",
      "name": "py:welcome"
    }
  ]
}
```

3. 先检查，再运行：

<!-- example: rutis-host run -->
```bash
npx rutis-host check --strict                         # 每一行 ok，每一行用到的服务都有别的行声明；以 0 退出
```

<!-- example: rutis-host run until="welcome: running" -->
```bash
npx rutis-host run --watch-config
```

```text
greeter: running
welcome: running
```

每一行的状态变化时打印一行（还有 `starting`、`waiting for its services` 等，见 [run 打印什么](#run-打印什么)）。

4. 另开一个终端，在 `app` 里看现在有哪些服务、由哪一行提供，再调一次（Windows 上不提供 `status` 与 `call`）：

```console
$ npx rutis-host status
rows:
  greeter: running
  welcome: running
services:
  greeter: greeter
  rutis/loader: host
  rutis/sessions: host
  welcome: welcome
runtimes:
  node: running (pid 12416)
  py: running (pid 12415)
calls:
  none
$ npx rutis-host call welcome.everyone '["Ana", "Bo"]'
[
  "Hello, Ana!",
  "Hello, Bo!"
]
```

`call` 的每个参数是一个 JSON 值，字符串带引号（`'"Ana"'`）；结果打印成 JSON。见 [查看当前状态](#查看当前状态)、[调用一个服务](#调用一个服务)。

`services` 里的 `rutis/loader`、`rutis/sessions` 不来自哪一行，是 `rutis-host` 自己提供的服务（写作 `host`）：插件用 `rutis/loader` 在宿主运行中加、删行（[用 rutis/loader 管理插件](#用-rutisloader-管理插件)），用 `rutis/sessions` 把自己建的连接交给宿主（[远程运行时与设备](#远程运行时与设备)末尾）。组装宿主时用不到它们，也不用在 `rutis.json` 里写。

5. 运行中改配置：在 `rutis.json` 的 `greeter` 那一行加上 `"config": { "greeting": "Hej" }` 并保存。有 `--watch-config` 时宿主重新读这个文件，只重启变了的那一行：

```text
rutis-host: reloaded rutis.json (1 row changed)
```

再调一次，`welcome.everyone` 返回 `"Hej, Ana!"`、`"Hej, Bo!"`。Unix 上不加 `--watch-config`，发 SIGUSR1 也一样，见 [运行中改配置](#运行中改配置)。

6. Ctrl-C 停止：每个插件的清理都运行，运行时退出，`rutis-host` 以 0 退出。

接下来：

- 装发布的插件：`npx rutis-host add npm:@your-name/greeter`、`npx rutis-host add pypi:your-name-welcome`；Bun、Go、Swift 插件和手动安装见 [宿主怎样装插件](#宿主怎样装插件)。
- 插件作者在自己的插件项目里用 `rutis-host dev` 运行插件，改了文件就重新加载，启动后打印现在的服务（`rutis-host dev: services: …`），见 [用 dev 开发插件](#用-dev-开发插件)。
- 插件在另一台机器上运行，或设备上的应用连进来，见 [远程运行时与设备](#远程运行时与设备)。

## 最小的 rutis.json

手写时，一份能运行的 `rutis.json` 只要写出运行时和行：

```json
{
  "runtimes": { "node": {} },
  "rows": [{ "id": "greeter", "name": "greeter" }]
}
```

- `rows`：每个要运行的插件一行；`id` 是行的名字，`name` 是插件（npm 包名、`py:<入口点>` 等，见 [rows](#rows)），按需加上 `config`。
- `runtimes`：行用到的每个运行时写一个，空对象就是默认设置。npm 包名不会让宿主推断出 Node，不写 `runtimes.node` 时这一行报 `greeter: unresolved: no plugin named "greeter"`（`check` 接着提示 `install it where its runtime finds it (a runtime under runtimes), or correct the row's name`），不说缺的是 `runtimes.node`：npm 包的行这样失败时，先看 `runtimes` 里有没有 `node`；`py:` 行没写 `runtimes.py` 时按默认设置启用并告警（见 [runtimes](#runtimes)）。
- `format`（默认 `1`）和 `installed`（`add` 的记录）可以不写；其余字段见 [rutis.json](#rutisjson)。

## 安装

| 方式 | 命令 |
| --- | --- |
| npm | `npx @arcships/rutis-host …`，或在项目里 `npm install -D @arcships/rutis-host` 后 `npx rutis-host …` |
| PyPI | `uvx rutis-host …`，或 `uv add --dev rutis-host` 后 `uv run rutis-host …` |
| 二进制 | GitHub Release 的 `rutis-host-<版本>-<平台>.tar.gz`（Linux、macOS 的 x64 / arm64），Windows x64 为 `.zip` |
| crates.io | `cargo install rutis-host` |

npm 分发自带 Node 运行时（`@arcships/rutis-runtime`），PyPI 分发自带 Python 运行时（`rutis`）：项目里没有自己的运行时时用它们。Go 与 Swift 插件是编译好的二进制，运行它们不需要别的包，也不需要 Go 或 Swift 工具链（Swift 插件在 macOS 上运行）。

## 宿主怎样装插件

用 `rutis-host add <插件> [rutis.json]`：写插件从哪里来，不写语言。

| 写法 | 来源 | 语言 |
| --- | --- | --- |
| `npm:@ana/wordcount`、`npm:@ana/wordcount@1.2.0` | npm | 包依赖 `@arcships/rutis-bun`（`dependencies` 或 `devDependencies`）时是 Bun，否则 Node |
| `pypi:bo-llm`、`pypi:bo-llm@0.3.0` | PyPI | Python |
| `github.com/bo/netkit/cmd/netkit`、`…@v0.4.1` | Go 模块 | Go |
| `./plugins/notes` | 本地目录 | 按项目文件：`package.json`（同上分 Bun / Node）、`pyproject.toml`、`go.mod` |
| `./wordcount-1.2.0.tgz`、`./bo_llm-0.3.0-py3-none-any.whl` | 本地包 | `.tgz` 按包里的 `package.json`；`.whl` 是 Python |
| `./netkit` | 本地二进制 | 用 Go SDK 构建的是 Go，用 Swift SDK 构建的是 Swift |

- 版本写在最后一个 `@` 之后（不在开头的那个），是一个确切的版本或标签；不写是最新版。本地路径以 `./`、`../`、`/` 开头，相对 `rutis.json` 所在目录。
- 不带来源的名字报错：同一个名字在 npm 和 PyPI 上可能都有，猜错就会装上别人的包。

  ```text
  rutis-host: wordcount: say where it comes from: npm:wordcount, pypi:wordcount, a Go module path or a local path
  ```

`add` 做的事：

1. 装到这门语言的运行时现在就用的位置：Node、Bun 装进 `runtimes.node.project`、`runtimes.bun.project`（默认 `rutis.json` 所在目录）；Python 装进宿主会用的解释器（`runtimes.py.python`，否则 `$VIRTUAL_ENV`，否则 `<runtimes.py.project>/.venv`）；Go、Swift 装进 `runtimes.go.dir`、`runtimes.swift.dir`（没写 `runtimes.go` 时 `plugins/go`）。
2. 运行时缺了就准备好：没有 `package.json` 时 `npm init -y`；缺 `@arcships/rutis-runtime` 时与插件一起装（版本同 `rutis-host`）；Bun 缺 `@arcships/rutis-bun` 时 `bun add -d`；Python 没有环境时 `uv venv`（没有 uv 时 `python3 -m venv`），缺 `rutis` 时装上同版本的；Go、Swift 建目录。Node、Bun、Python、Go 本身不装。
3. 运行包管理器：`npm install`、`bun add`、`uv pip install --python <解释器>`（没有 uv 时 `<解释器> -m pip install`；uv 项目里是 `uv add`，见下面）、`GOBIN=<目录> go install <模块>@<版本>`（本地 Go 项目在它里面 `go install ./...`；本地二进制复制进目录）。它的输出原样显示。
4. 找出包里的插件并描述它们：Node、Bun 的插件是包本身；Python 是这个发行包在 `rutis.plugins` 组里的入口点（一个包可以有几个）；Go、Swift 是二进制清单里的插件。
5. 写 `rutis.json`：`installed` 里每个插件一条记录（键是它的行名），`rows` 末尾每个插件一行 `{ "id": …, "name": <行名> }`，行名用已有写法：Node 是包名，Bun 是 `bun:<包>`，Python 是 `py:<入口点>`，Go 是 `go:<插件>`，Swift 是 `swift:<插件>`（id 是插件名，已被占用时加 `-2`、`-3`；同名的行已经有了时不再加），`runtimes` 没写这门语言时写上（`"node": {}`、`"py": {}`、`"go": { "dir": "plugins/go" }`）。按文件原有键的顺序写回，先写临时文件再改名。
6. 用 `check` 的同一段检查看新加的行，打印结论：缺它要用的服务、配置缺必填项时这里就看得到。`add` 仍以 0 退出：行已经写好，接下来补上依赖或配置就行。

Python 环境是一个 uv 项目的 `.venv` 时（`runtimes.py.project`，默认 `rutis.json` 所在目录，里面有 `pyproject.toml` 和 `uv.lock`，宿主用的环境就是那里的 `.venv`，比如 `uv add --dev rutis-host` 后 `uv run rutis-host add …`；并且有 uv），`add` 用 `uv add --dev --project <项目> <包>` 把插件记进 `pyproject.toml` 的 dev 依赖组（本地路径记在 `[tool.uv.sources]`），之后的 `uv sync` 不会删掉它；缺 `rutis` 时也这样装。`upgrade` 用 `uv add --dev --project <项目> --upgrade-package <包> <包>>=<现在的版本>`（给了版本时 `<包>==<版本>`；本地路径用 `--reinstall-package`），`remove` 用 `uv remove --dev --project <项目> <包>`，不是插件时出错文字里卸掉它的命令也是这一条。其他情况照旧用 `uv pip install`，不改 `pyproject.toml`。

写哪个文件：第二个参数；没有时当前目录的 `rutis.json`；没有 `rutis.json`、有 `rutis.dev.json`（插件项目）时写它；都没有时新建 `rutis.json`。

`remove` 与 `upgrade`：

```text
$ rutis-host remove llm
uninstalled bo-llm from /app/.venv
rutis.json: removed row llm

$ rutis-host upgrade
@ana/wordcount: 1.2.0 → 1.3.0
bo-llm: 0.3.0 is the latest
a running host keeps the old versions until it restarts
```

- `remove <行名、插件名或引用>` 卸掉插件所在的包（`npm uninstall`、`bun remove`、`uv pip uninstall`（uv 项目里 `uv remove`）、删掉清单里有它的二进制），删掉这个包的全部记录和用这些行名的行（包括分组里的），逐个打印删掉的行；一个包有几个插件时删整个包，并说明。`runtimes` 不动。
- `upgrade [<行名、插件名或引用>[@版本]]` 不写名字时升级全部记录，按记录的来源装最新版（或给出的版本），行不改。新版本多出的插件写进记录，并打印怎样加它的行；少了的插件删掉记录，用它的行打印 `<行 id>: the new version has no plugin <插件>`。
- 正在运行的宿主继续运行旧代码，重启后才用新版本（重新加载一行只重新导入它自己的入口模块，升级换掉的是整个包）。`add` 新加的行，`run --watch-config` 和 `dev` 照 [运行中改配置](#运行中改配置) 的规则接上；新行要的运行时还没在运行时，写进的 `runtimes.<语言>` 被拒绝并提示重启。

出错时（标准错误，以 1 退出，`rutis.json` 不变）：

| 情况 | 输出 |
| --- | --- |
| 包管理器不在 | `rutis-host: cannot run npm (No such file or directory): install Node.js 22 or later`；Python 没有 uv 也没有 `python3`：`rutis-host: cannot create the Python environment /app/.venv: install uv, or Python 3.12 or later` |
| 包管理器失败 | 它自己的输出，然后 `rutis-host: npm install @ana/wordcount failed (exit status 1); rutis.json is unchanged` |
| 不是插件 | `rutis-host: bo-utils has no rutis.plugins entry point: it is not a plugin; it stays installed: uv pip uninstall --python /app/.venv/bin/python bo-utils` |
| 本地目录认不出 | `rutis-host: ./plugins/notes has no package.json, pyproject.toml or go.mod` |
| 行名已被别的包占用 | `rutis-host: py:llm is already installed from pypi:other-llm: remove it first`（装后才知道时，后面加卸掉的命令） |
| Go 目录不明 | `rutis-host: runtimes.go has no dir to install into: add one, or remove runtimes.go to use plugins/go` |
| `remove` 的名字不在记录里 | `rutis-host: llm was not installed by add: uninstall it with the package manager that installed it, and remove its row` |

失败时包管理器已经装上的包留在原处，和直接运行 npm、uv 一样；出错文字写明卸掉它的命令。

**只装信任的插件。** `add`、`upgrade` 运行包管理器，可能执行包里的安装脚本；`add` 还导入插件代码来检查它；这与直接运行 `npm install`、`uv pip install`、`go install` 相同，rutis 不另做沙箱或审核。

### 不用 add 时

手动安装照常可用，行名写法不变：每种语言的插件装到它的运行时找得到的地方，再由一行写出插件名：

| 插件 | 用什么装 | 装到哪里 | 行的 `name` |
| --- | --- | --- | --- |
| TypeScript、JavaScript（npm） | `npm install <包名>` | Node 项目（`runtimes.node.project`，默认是 `rutis.json` 所在目录），和 `@arcships/rutis-runtime` 在一处（或用 npm 版 `rutis-host` 自带的那份） | 包名（`@your-name/weather`）或它的子路径；单个文件写 `./plugins/tool.ts` |
| Bun | `bun add @arcships/rutis-bun <包名>` | Bun 项目（`runtimes.bun.project`） | `bun:<包名>`（见下面的 [各语言](#各语言)） |
| Python | 先 `uv venv` 一次，再 `uv pip install --python .venv/bin/python "rutis==<rutis-host 的版本>" <分发包名>`（用 pip：`.venv/bin/python -m pip install …`） | `runtimes.py.python` 的环境（默认先 `$VIRTUAL_ENV`，再 `<runtimes.py.project>/.venv`）；那里的 `rutis` 就是 Python 运行时，和 rutis-host 同版本 | `py:<入口点名>`（`py:llm`），`runtimes.py.project` 里的模块文件写 `py:<模块名>` |
| Go | `GOBIN=<runtimes.go.dir> go install <模块>/cmd/<二进制>@<版本>`（用本机的 Go 工具链），或从插件的 release 下载本平台的二进制 | `runtimes.go.dir` | `go:<插件名>`（见 [各语言](#各语言)） |
| Swift（macOS） | 从插件的 release 下载二进制 | `runtimes.swift.dir` | `swift:<插件名>`（见 [各语言](#各语言)） |
| Rust | 不用 `rutis-host`：Rust 应用自己挂它的 Rust 插件 | | [在 Rust 应用里嵌入](rust-host.md) |

- 同一种语言的插件共用它的运行时：一个 Node 项目，一个 Python 环境。Python 插件对 `rutis` 只写下限，所以装插件不会把运行时降级；TypeScript 插件各自带着它写时那个版本的 SDK，几份可以并存（[插件 API：版本](plugin-api.md#版本)）。
- 行用到的每个运行时都写进 `runtimes`（`"node": {}`、`"py": {}` 等：空对象就是默认设置）；没写的按默认设置启用，并给出告警（见 [runtimes](#runtimes)）。
- 装好后，`rutis-host check --strict` 告诉你每一行能不能运行、每一行用到的服务是否都有别的行声明；放进 CI，不满足时失败。

### 各语言

- **TypeScript、JavaScript**：行名是包名（`@your-name/greeter`）或它的子路径。插件包带着它写时那个版本的 `@arcships/rutis`，宿主里几个版本可以并存；插件上标着它所用的插件 API 版本，宿主的运行时比它旧时明确报错。
- **Bun**：包依赖 `@arcships/rutis-bun` 时 `add` 用 `bun add` 装进 `runtimes.bun.project`。行名 `bun:<npm 名或子路径>` 从这个项目的 `node_modules` 解析，`bun:./路径` 相对于这个项目；`bun:sqlite` 指项目里的模块 `sqlite`，不是 Bun 的内置模块。`runtimes.bun` 可以和 `runtimes.node`、`runtimes.py` 同时配置，服务按名字跨运行时共享。
- **Python**：行名是插件包在 `rutis.plugins` 组里的入口点名（`py:welcome`），不是发行包名。Python 运行时就是这个环境里的 `rutis`，装成和 `rutis-host` 相同的版本（`rutis-host --version`）。
- **Go**：二进制放进 `runtimes.go.dir`（`add` 用 `go install`，也可以下载插件发布里本平台的二进制；macOS 上下载的二进制带隔离属性，`rutis-host check` 会提示）。行名 `go:<插件名>` 在所有二进制里查找；两个二进制里有同名插件时这一行失败，写出两个文件名，由插件作者改名。二进制在第一次有行用到时启动，空闲 60 秒后停下（`"start": "eager"` 全部启动并一直运行）；换了二进制要重启宿主才生效。
- **Swift**（macOS）：从插件的 Release 下载二进制放进 `runtimes.swift.dir`；下载的二进制带隔离属性，`rutis-host check` 会提示，信任它之后用 `xattr -d com.apple.quarantine <文件>` 清除。行名 `swift:<插件>`（一个插件名只能在一个二进制里），其余设置与 `runtimes.go` 相同。运行它不需要 Swift 工具链。
- **Rust**：Rust 插件编进 Rust 宿主，见 [在 Rust 应用里嵌入](rust-host.md)；Rust 宿主也能运行上面这些语言的插件（例如 Go 的 `BinaryResolver<Go>`、`BinaryRuntimes<Go>`），见 [运行时与加载器](rust-host.md#运行时与加载器)。

## 命令

| 命令 | 作用 |
| --- | --- |
| `rutis-host run [rutis.json]` | 按配置运行（Unix 上 SIGUSR1 或加 `--watch-config` 时运行中重新读配置，见 [运行中改配置](#运行中改配置)），打印每一行状态的变化、连接行的连接变化和本机运行时的结束（见 [run 打印什么](#run-打印什么)）；Ctrl-C 结束（见 [停止与退出码](#停止与退出码)） |
| `rutis-host dev [目录]` | 在插件项目里运行这个插件（加上 `rutis.dev.json`），并跟着项目的变化：哪个文件变了，就重新加载以它为模块的行；`rutis.dev.json` 变了就重新读。Go、Swift 项目的源码变了时重新构建（`go build`、`swift build`），只重启它的运行时（见 [用 dev 开发插件](#用-dev-开发插件)） |
| `rutis-host check [rutis.json] [--strict]` | 不运行任何插件，检查每一行能不能运行（见 [检查配置](#检查配置)），打印版本、依赖、提供的服务、配置 Schema，并列出每个 Go 与 Swift 二进制（运行时名、平台、SDK、插件 API、插件；rutis 0.13 以前的 SDK 构建的二进制不能运行）；有不能运行的行或二进制时以非零状态退出。没有行声明、只可能在运行时由别的行提供的依赖，拼错的行字段，重复的行 id，都是告警，加 `--strict` 时算错误。在没有 rutis.json 的插件项目里检查这个项目 |
| `rutis-host status [rutis.json \| 目录]` | 问正在运行这份配置（或这个 `dev` 项目）的 `rutis-host` 现在在做什么：每一行的状态与原因、每个服务由谁提供、各运行时、还没返回的调用（见 [查看当前状态](#查看当前状态)）；Windows 上不提供 |
| `rutis-host call [--config <rutis.json \| 目录>] <服务>.<方法> [参数…]` | 以宿主的身份调用正在运行这份配置（或这个 `dev` 项目）的 `rutis-host` 里的一个服务，结果打印成 JSON；`run` 和 `dev` 都接受（见 [调用一个服务](#调用一个服务)）；Windows 上不提供 |
| `rutis-host new <名字> --lang node\|bun\|python\|go\|swift` | 创建插件项目 |
| `rutis-host add <插件> [rutis.json]` | 按插件的来源（`npm:`、`pypi:`、Go 模块路径、本地路径）装好它和它的运行时缺的东西，记进 `installed`，加上它的行，打印它的介绍（见 [宿主怎样装插件](#宿主怎样装插件)） |
| `rutis-host remove <插件> [rutis.json]` | 卸掉 `add` 装的插件所在的包，删掉它的记录和行 |
| `rutis-host upgrade [<插件>[@<版本>]] [rutis.json]` | 把 `add` 装的插件升到最新版（或给出的版本）；运行中的宿主重启后生效 |
| `rutis-host test <插件> -- <运行时命令…> <项目>` | 给各 SDK 的测试工具用：起一个自己没有行的宿主，像本机运行时那样启动运行时，在那里加载 `<插件>` 驱动测试，服务 `rutis-host/test` 让插件在这个运行时里运行；运行时结束时退出（见 [在测试里运行插件](#在测试里运行插件rutis-host-test)） |
| `rutis-host types [目录] [-o 文件] [--python 文件]` | 写出 `目录`（默认当前目录）里的 crate 及它用到的 crate 中标了 `#[rutis::service]` 的 Rust 服务的 TypeScript 声明，写到标准输出或 `文件`；`--python` 同时写出 Python 类型；见 [在 Rust 应用里嵌入：声明](rust-host.md#声明) |

每个命令后加 `--help` 或 `-h` 打印它的用法（只有这个命令的那几行），以 0 退出，不做别的事；`rutis-host --help` 打印全部。

## run 打印什么

`run` 和 `dev` 的输出是给人看、也给脚本和测试读的，格式如下，改动按不兼容的变化处理。

这些状态行都写到标准错误（0.18 起；以前写到标准输出），插件自己的输出按它写的流（见[输出](#输出)）：`rutis-host run > plugins.log` 只留下插件写到标准输出的内容。

启动时，每个 [`listen`](#listen) 监听器打印一次它实际绑定的地址（端口写 0 时是系统挑的端口）：

```
rutis-host: listening on <监听器名> <地址:端口>
```

之后每一行状态变化时打印一行 `<行 id>: <状态>`（`running`、`waiting for …`、`starting`、`failed: …`（说得出失败在哪一步时写成 `failed in apply: …`、`call to <服务>.<方法> failed: …` 等，下面缩进写出错的行和插件语言给出的位置）、`disabled`、`removed` 等；实例里的副本写成 `<行 id> in PluginId(n)`）。

等待的行写明在等什么、为什么（0.17.2 起，#676）。在等自己的运行时时只写运行时；否则每个缺的服务写成 `<服务> (<原因>)`，多个用 `; ` 隔开：

| 输出 | 含义 |
| --- | --- |
| `waiting for runtime <名字> (starting)` | 这一行的运行时还在启动（重启中也是） |
| `waiting for runtime <名字> (down: <原因>)` | 这一行的运行时结束了，原因同 `runtime <名字>: down` |
| `waiting for runtime <名字> (stopped)` / `waiting for runtime <名字>` | 运行时被宿主停下；或运行时已运行、正在重新解析它的行 |
| `waiting for <连接行>` | 行 `<连接行>:<插件>` 在等它的连接：连接行还没连上，或正在重新解析（宿主不知道远程运行时的状态，只写连接行的名字，例如 `translate: waiting for fakes`） |
| `waiting for lmm (nothing provides it yet; did you mean llm?)` | 没有行声明提供它；有名字相近的服务时给出（多半是写错了名字） |
| `waiting for llm (no enabled row provides it; rutis-host check says whether a disabled row does)` | 没有启用的行提供它，但有被禁用的行（自己或所在的组被禁用）在运行时没有解析过，不知道它们提供什么；`rutis-host check` 会解析它们，写明是不是被禁用的行提供。有相近的名字时同样在 `it` 后面加 `, did you mean llm?` |
| `waiting for llm (row model failed: <错误第一行>)` | 提供它的行失败了 |
| `waiting for llm (row model, which provides it, is disabled)` | 提供它的行被禁用；只在这一行的插件已经解析过时这样写（例如另一行启用了同一个插件），否则是上面 `no enabled row provides it` 那种写法 |
| `waiting for llm (row model's runtime py is down)` / `… is not running yet` / `(row model waits for its runtime gpu)` | 提供它的行在等自己的运行时（宿主不知道远程运行时的状态，只写在等它） |
| `waiting for bsvc (row b waits for asvc too: they inject each other)` | 两行互相 `inject` 对方的服务，谁也起不来 |
| `waiting for asvc (rows a, b, c wait for each other: a waits for bsvc from b, b waits for csvc from c, c waits for asvc from a; break the cycle in their inject)` | 三行及以上的已确认环，列出完整路径；超过 8 跳写 `and N more` |
| `waiting for asvc (a waits for bsvc from b; nothing declares asvc yet; unstarted row b may provide services once it runs; declare provides or check why b has not started)` | 等待链落到无人声明的服务，且有未启动的行可能提供它；这是排障线索，不是已确认环 |
| `waiting for llm (row model waits too, for x)` | 提供它的行自己也在等 |
| `waiting for llm (row model is starting)` / `(row model has not provided it)` | 提供它的行正在启动；或在运行但还没有提供（例如它在连接的对面运行，连接断了） |
| `waiting for its services` | rutis 说不出在等什么时 |

原因变化时（例如提供者从 `starting` 变成失败）再打印一行。

本机的运行时（`node`、`py`、`bun`、Go 的 `go-<二进制>`、Swift 的 `swift-<二进制>`）进程自己结束或起不来时打印一行，恢复运行时再打印一行；`rutis-host` 停止它们（停止宿主、Go 或 Swift 运行时空闲停下）时不打印：

| 输出 | 含义 |
| --- | --- |
| `runtime <名字>: down (<原因>)` | 运行时进程结束了，原因写它怎样结束，例如 `exited with signal: 9 (SIGKILL)`、`exited with exit status: 1`；或者它没能启动、原因是启动失败的错误。它的行回到 `waiting for runtime <名字> (down: …)`，其他运行时和它们的行不受影响 |
| `runtime <名字>: running` | 打印过 `down` 的运行时重新运行了（`dev` 里重新构建的 Go 或 Swift 运行时） |

一个运行时停在 `down` 时只打印一次；重新启动后又结束的，再打印一次，不论它运行了多久。括号里的原因是给人看的，不保证措辞。

运行时结束后，它的各行只是在等它，不管是哪个插件让进程退出的；运行时结束时还在启动的行不会报成 `failed`。正在进行的、对这些行的调用失败时写明进程怎样结束。运行时自己写出的内容（例如错误和调用栈）和以前一样在输出里。

连接行（`rutis-host/dial`、`rutis-host/listen`，见 [远程运行时与设备](#远程运行时与设备)）的连接变化以行 id 开头打印，只用 `connected`、`disconnected` 两个词，原因写在括号里：

```text
gpu: connected
gpu: disconnected (gpu.example.com:7443: Connection refused); retrying in 2.1s
gpu: disconnected (auth-rejected: gpu.example.com:7443: upgrade refused with 403 Forbidden); retrying in 30s
gpu: disconnected (incompatible: this endpoint speaks rutis.3, the dialer offered rutis.5: upgrade this endpoint (PyPI rutis)); stopped
phone: connected phone-1
phone: disconnected phone-1 (connection lost)
phone: disconnected phone-1 (replaced by a new connection)
```

| 输出 | 含义 |
| --- | --- |
| `<行 id>: connected` | dial：握手完成，对面的插件开始注册为 `<行 id>:<插件>` |
| `<行 id>: disconnected (<原因>); retrying in 2.1s` | dial：连不上，或连上后断开；按退避重试：从 0.5 秒起翻倍，最长 30 秒，连接持续 60 秒后重新从 0.5 秒算 |
| `<行 id>: disconnected (auth-rejected: <原因>); retrying in 30s` | dial：被拒绝：token 不对（升级时 401 / 403）、证书不受信任（名字不符、过期、CA 不认）、对面以关闭码 4003 拒绝；原因里写着对面的地址；每 30 秒再试 |
| `<行 id>: disconnected (incompatible: <原因>); stopped` | dial：协议不兼容，原因写明升级哪一端；不再重试，改配置后重新加载 |
| `<行 id>: connected <id>` | listen：一条连接握手完成，`<id>` 是对面在握手里报的 id，它的插件注册为 `<id>:<插件>` |
| `<行 id>: disconnected <id> (<原因>)` | listen：这条连接断开，它的远程插件全部卸载 |
| `<行 id>: disconnected <id> (replaced by a new connection)` | listen：同一 id 的新连接握手完成；旧连接的远程插件先全部卸载 |

- 输出里不会出现 token 或其他凭据；等待时间整秒写成 `30s`，否则保留一位小数。
- listen 上握手失败的连接（token 不对，升级时以 401 / 403 拒绝；协议不兼容）什么都不打印：它没有碰到已有的连接，原因由拨号方那一端写出。
- 宿主停止、这一行被删或停下时，它的连接随之关闭，不打印 `disconnected`。

在 `emit` 里失败的监听器（发出方不等待，所以没有别人知道）往 stderr 打一行，以监听它的那一行开头，不论插件是哪种语言；下面缩进写出错的位置（插件语言给出的堆栈）：

```text
boom: listener of demo/ping failed: TypeError: ts boom
    at file:///home/me/app/boom.mjs:6:13
pyboom: listener of demo/ping failed: ValueError: py boom
    File "/home/me/app/pyboom.py", line 15, in fail
    raise ValueError("py boom")
```

不属于任何行的监听器写成 `listener of <name> in plugin <插件> failed: …`。宿主没能送达的调用写明去了哪里（`in runtime <name>`、`in node <peer>`）。`emit` 的过滤函数失败打 `filter of <name> from row <row> failed: <ErrorName>: <message>`（不属于任何行的发出方写作 `from plugin <插件>`）。

### 事件

所有行的监听器，不论什么语言、是否在相连的节点上，都在一个事件总线上，规则只有一套（[统一事件](../design-events-2026-10-18.md)）：`rutis.json` 里什么都不用声明。`instanced` 组的实例只影响描述里的作用域链；事件按名字送达这条总线上的所有监听器，要按实例筛选就用过滤。`rutis-host` 还会发出下面这些事件，各语言的插件都可以监听：

| 事件 | 何时 |
| --- | --- |
| `rutis/row` | 行的每次状态变化：`{ row, plugin, scope, state: "pending" \| "running" \| "failed" \| "stopped", error }` |
| `rutis/runtime` | 运行时运行起来（`running`）或结束（`down`，带 `reason`） |
| `rutis/service` | 运行时的行提供的服务出现、被替换或撤走（`available`） |

rutis 0.12 及更早的运行时（或节点）连进来时按协议版本被拒绝：`incompatible session: the far end speaks protocol 2, this side 4: upgrade the far end`。

### 事件方式目录

`rutis.json` 可以可选地声明每个事件期望的派发方式；不声明的事件不检查，默认行为不变：

```json
{
  "format": 1,
  "events": {
    "message": { "mode": "bail" },
    "http/request": { "mode": "waterfall", "on_mismatch": "error" }
  }
}
```

`mode` 是 `emit | parallel | serial | waterfall | bail`，`on_mismatch` 是 `warn`（默认，原分发照常，宿主标准错误去重报告一次）或 `error`（在调用任何监听器之前拒绝）。`rutis-host check` 校验目录本身，并把插件自愿声明的事件方式与目录比对：

- `error` 目录冲突：`chat (chat-plugin): cannot run: event message declares emit, catalog expects bail`，退出码 1。
- `warn` 目录冲突：`rutis-host: warning: chat (chat-plugin): event message declares emit, catalog expects bail`，退出码 0；`--strict` 下是 `error`，退出码 1。

未声明事件方式的插件（含既有插件和 Cordis 插件）与动态事件名静默跳过。目录解析错误（拼错的 mode/policy、空名、`rutis/*`、`internal/*`）在 `check`/`run`/`dev` 启动时以 1 退出，并写 `rutis.json: events.<name>...`。

## 检查配置

`check` 对每一行（被禁用的行除外）检查：

- 插件能找到并解析；
- 行的设置能通过加载前的检查（作用域、内置插件如连接行的配置）；
- 它等待的每个服务（插件的 `inject`，加上行自己的 `inject`）有别的行提供：按插件声明的 `provides`。运行时的行（Node、Bun、Python、Go、Swift、Kotlin 的行）只看行 `inject` 里服务目录共享的名字——别的名字不是 `dyn HostDispatch`，跨不了语言，`check` 不管它们，交给运行时自己解析（[运行时行的行 `inject`](../design-row-inject-gate-2026-10-31.md)）。

一个服务没有任何行提供、也没有行可能在运行时提供时，这一行永远停在等待依赖：`check` 写明缺哪个服务、怎么处理，并以 1 退出；只有被禁用的行提供它时会指出是哪些行。有的行提供什么在检查时还不知道——在连接对面运行的行（检查时不连接）——这时缺的服务只提示可能来自它们，不算失败。

插件 `ctx.provide` 的服务不用声明就投到 rutis（0.12 起四种 SDK 写的插件都是，声明了 `provides` 的也可以多提供；没有声明 `rutis.provides` 的 Cordis 行也是），这些服务运行时才知道。一个服务没有行声明、但有这样的行时，`check` 在 stderr 写一条告警，仍以 0 退出：

```
rutis-host: warning: <行>: nothing declares <服务>; a row that does not declare its services may provide it once it runs
```

最多列三行，多的写成 `and N more`；这一行和可能提供它的行里有 Cordis 行时，后面再加 `; between Cordis rows of one runtime it resolves in Cordis`——同一个 Node 运行时里的 Cordis 行之间的依赖在 Cordis 里解析。声明了的名字照常算作提供者。

唯一声明某个服务的行被禁用时，告警指出这一行，而不是那些可能在运行时提供它的行：

```
rutis-host: warning: <行>: <服务> is declared only by row <被禁用的行>, which is disabled: enable it, or add a row that provides <服务>
```

缺的服务名和某个已声明的名字只差一两个字符时，上面的告警和缺服务的说明后面加 `; did you mean <名字>?`。

`check --strict` 把这些告警当作错误：stderr 写 `rutis-host: error: …`，这一行写 `cannot run with --strict: nothing declares <服务>`（只有被禁用的行声明的写 `only disabled rows declare <服务>`），以 1 退出。想在部署前确认每个依赖都有声明的提供者时用它（CI 里，比如）。

文件本身的两种写错也是告警，`--strict` 下是错误（0.19.1 照样以 0 退出）：加载器不认识的行字段（拼错的字段，和某个已知字段接近时给出它），和重复的行 id（后一行被跳过）。每一处算一行不能运行：

```console
$ rutis-host check --strict
rutis-host: error: rutis.json: rows[0] (id "greeter"): unknown field `confg` is ignored (did you mean `config`?); a row has `id`, `name`, `config`, `inject`, `isolate`, `disabled`, `group`, `instanced`
rutis-host: error: duplicate id "greeter": the later row is skipped
greeter (file:///srv/app/greeter.mjs): ok
  inject: []
  provides: {}
rutis-host: 2 row(s) or binaries cannot run
```

不加 `--strict` 时同样两行写 `rutis-host: warning:`，没有别的问题时 `check` 以 0 退出。

下面两种情况每个行都说 `ok`，但运行起来有行起不来，`check` 在 stderr 报错，以 1 退出（0.17.2 里只是告警）：

```
rutis-host: error: rows a, b wait for each other (a waits for bsvc from b, b waits for asvc from a): none of them starts; break the cycle in their inject
rutis-host: error: rows one, two all provide llm: only the first to start provides it, the others fail; keep one, or isolate the name in each row
```

- 几行的 `inject` 互相等对方提供的服务（一个环）：谁也起不来。只看只有一行提供的服务：还有别的行提供时，可以先从那一行起来，不算环。
- 几行在同一个作用域里声明提供同一个服务：只有先起来的那行提供，其余的失败。用 `isolate` 把名字隔离到各自作用域的行不算；永远起不来的行（等着没有任何行提供的服务）不算。

行用到的语言在 `runtimes` 里没有声明时，按默认设置启用它的运行时，并写一条告警（见 [runtimes](#runtimes)）。

### 每一行的配置

0.18 起 `check` 给每一行的配置补上插件 Schema 里的默认值，再按插件的 JSON Schema 校验，规则和各语言 SDK 加载这一行时用的一样（检查哪些关键字见[插件 API](plugin-api.md#配置)）。不合格的配置不能运行：每个问题一行，按路径排序，退出码 1：

```
weather (weather): cannot run: config: units should be "metric" or "imperial", got "kelvin"
weather (weather): cannot run: config: home.lat should be a number, got "north"
```

Schema 没写的键，在 Schema 允许多余的键时（有 `properties`、没写 `additionalProperties` 的对象），是标准错误上的警告，拼写接近已知的键时给出提示；这一行照常运行，插件原样拿到这个键的值。加 `--strict` 时是错误，这一行 `cannot run with --strict`：

```
rutis-host: warning: weather: config: cty is not a config key (did you mean city?)
```

- Cordis 行（导出 `Config` 的 Cordis 插件）加载时由 Cordis 用它自己的 `Config` 校验；`check` 打印它的 Schema，不检查它的配置。
- Schema 要运行时才知道的行（在没连上的连接对面运行的行）写 `config not checked: its schema is known only when it runs`，这不是警告。

`run`、`dev` 用同样的规则：配置不合格的行失败（`weather: config: …`，每个问题一行），等它的行写明原因（`chat: waiting for weather (row weather failed: config: …)`）；多余的键每行每个配置值警告一次。在运行时里运行的行（Node、Python 等本机运行时的行，连接对面的行）的 Schema 要等运行时起来（连接连上）后才知道，也在这一行启动之前检查：不合格的行不启动，不会带着这份配置运行（0.19.0 里它照样启动）。

## 停止与退出码

`run` 和 `dev` 收到终止信号时——Unix 上的 SIGINT（Ctrl-C）、SIGTERM、SIGHUP，Windows 上的 Ctrl-C、Ctrl-Break、关闭控制台——卸载所有行和运行时：每个插件的清理执行一次，运行时进程随后退出，`rutis-host` 再退出。

清理的总时长有截止时间，默认 10 秒，用 `--shutdown-timeout <秒>` 或环境变量 `RUTIS_SHUTDOWN_TIMEOUT` 修改（命令行优先，可以是小数，必须大于 0）。超过截止时间，或在停止过程中再收到一次信号（再按一次 Ctrl-C），`rutis-host` 打印还在停止的插件，结束运行时进程和它们启动的进程（不再等它们的清理），立即退出。启动失败时，已经起来的部分也按同样的规则关闭。

`rutis-host` 把截止时间传给它启动的运行时进程（环境变量 `RUTIS_SHUTDOWN_TIMEOUT`）。单行 `rows.unload` 另有可选预算：`RUTIS_ROW_UNLOAD_TIMEOUT`（秒，默认不设限）只约束这一行的用户清理（`ctx.effect` 与 `apply` 返回的清理）；到点后运行时停止等待卡住的清理、跳过余下用户清理、跑完服务/监听器/导出器撤回，并写一行 `runtime <node|bun|py>: cleanup of row <row> did not finish within <n> s; ...`。卡住的旧代码可能仍在后台，需要硬隔离就把它放进独立运行时实例；默认不设限时行为不变。详见[单行卸载预算](../design-row-unload-budget-2026-11-20.md)。
`rutis-host` 自己没来得及停止它们就结束了（`kill -9`、崩溃）时，每个运行时发现连接断开，在这个截止时间内自己卸载各行，然后退出，不管插件留下了什么；Windows 上它们随 `rutis-host` 一起结束（Job Object），清理不执行。插件让运行时一直在忙（处理函数不返回，运行时别的什么都做不了）时也一样：截止时间过后再过一秒，运行时自己结束，跑不了的清理不再执行。截止时间从运行时发现连接断开时算起，它在一个单独的线程上发现这件事（Node 和 Bun 运行时是负责读写的线程，再告诉一个看门狗线程；Python 运行时是读连接的线程）。

| 退出码 | 含义 |
| --- | --- |
| 0 | 正常结束，包括收到信号后所有清理都完成 |
| 1 | 不能启动或运行：参数或配置错误、运行时启动失败、行加载失败；`check` 有不能运行的行 |
| 2 | 停止没有完成：超过截止时间，或停止时再次收到信号；或者清理都完成了，但运行时进程没有按时退出（截止时间剩余的时间，至少 3 秒）。这些情况下 `rutis-host` 会结束运行时进程及它们启动的进程 |
| 3 | `restart` 为 `"exit"` 的本机运行时自己结束了，宿主已经停止（清理都完成）；见 [运行时结束时](#运行时结束时)。停止没有完成时是 2 |

2 和 1 分开，是为了让进程管理器和脚本区分“配置有问题”和“停止时有插件的清理没完成”；3 让它们知道是一个运行时崩溃了、应当重启宿主；它也不在 126 以上，那一段是 shell 用来表示“程序不能执行”和“被信号 n 结束”（128 + n）的。

Unix 上，`rutis-host` 启动时就被忽略的信号（比如用 `nohup` 启动时的 SIGHUP）继续被忽略。运行时进程各在自己的进程组里，终端的 Ctrl-C 只发给 `rutis-host`，由它卸载各行。Windows 上运行时进程各在自己的控制台进程组里，不响应 Ctrl-C；但 Ctrl-Break 和关闭控制台仍会发给它们，这时它们的清理可能来不及执行，所以停止时用 Ctrl-C。关闭控制台时，Windows 还会在几秒后结束 `rutis-host`，不管截止时间多长。

## 运行中改配置

`run` 运行时可以改 `rutis.json`，不用重启宿主（`dev` 用同样的方式重新读 `rutis.dev.json`，见 [用 dev 开发插件](#用-dev-开发插件)）：

- Unix 上给 `rutis-host` 发 SIGUSR1，它重新读一次文件。systemd 里写 `ExecReload=/bin/kill -USR1 $MAINPID`，`systemctl reload` 就会触发。SIGHUP 仍是终止信号（终端关闭时宿主随之停止），不用来重新读配置。
- 用 npm 安装时，启动的进程（`npx rutis-host run`，也就是 systemd 的 `MAINPID`）是启动器 `bin/rutis-host.mjs`，由它运行 `rutis-host` 二进制。Unix 上它把 SIGUSR1 和 SIGTERM 转发给二进制，所以上面的重新读取和停止都和直接运行二进制一样（SIGUSR1 也不会让 Node 打开调试端口）。SIGINT 和 SIGHUP 它不转发：终端把这两个信号发给整个进程组，二进制自己也会收到，转发会让它收到两次。所以单独发给启动器的 SIGINT（`kill -INT <启动器的 pid>`）不起作用；脚本要停止它时发 SIGTERM，或者把 SIGINT 发给整个进程组。
- 加上 `--watch-config`（默认关闭），文件内容变了就重新读：在内容变化后、连续 500 毫秒不再变化时读一次，内容和上次读到的相同时不读，文件暂时不存在（编辑器先删后建）不算变化。Windows 上没有 SIGUSR1，这是唯一的方式；Kubernetes 更新 ConfigMap 时改的是挂载的文件，也用它。

两种方式走同一个重新读取，全有或全无：

1. 文件读不出来、不是有效的配置：拒绝。
2. 运行中改不了的部分有变化：拒绝，提示重启宿主。它们是顶层的 `format`、`id`、`listen`、`runtimes.go` 与 `runtimes.swift`（任何变化），以及新增的或改了设置的本地运行时（`node`、`py`、`bun`）。
3. 先检查新的行（同 `check`）：有行起不来（插件找不到、行的设置通不过加载前的检查），而它现在并没有在失败，就拒绝。等待服务的行不算起不来，和启动时一样。
4. 再用新的行替换旧的：新增的行启动，删掉的行卸载，改了的行重启；没改的行不动（用到被重启的行所提供服务的行随它等待、恢复，和平时一样）。替换后有行失败（例如插件的 `apply` 抛错），而它之前没有失败，就换回旧的行（这时被换掉的行会重启一次），然后拒绝。
5. 删掉的本地运行时：它的行先卸载，再停止运行时，它的进程退出后才算完成。

`instanced` 分组里的行变化时，对已经存在的每个实例同样生效：新增的行在每个实例里启动，删掉的在每个实例里卸载，改了的在每个实例里重启；实例本身保留，实例里没改的行不动。之后新建的实例按新的行运行。

结果打印一行：

```
rutis-host: reloaded <文件> (<n> rows changed)
rutis-host: reloaded <文件> (1 row changed, runtime py stopped)
rutis-host: reload rejected: <原因>; nothing changed
```

被拒绝时旧的配置继续运行，原因写明是哪一行、什么问题，或者哪一项要重启宿主。因为某一行的配置不符合 Schema 而被拒绝时，先每个问题一行，再是拒绝的那一行：

```
weather: config: units should be "metric" or "imperial", got "kelvin"
rutis-host: reload rejected: row weather's config does not match its plugin's schema; nothing changed
```

行的状态变化照常由状态行打印。重新读取进行中又收到 SIGUSR1、文件又变了，等这一次结束后再读一次；进行中收到终止信号，宿主照常停止。

凭据在拨号和对面连进来时才从环境变量读（见 [凭据](#凭据)），所以重新读取新增的连接行也能连上。环境变量在进程运行期间不变，换 token 仍要重启宿主。

插件也能经服务 `rutis/loader` 加、删行（`create`、`remove`，见 [宿主自己写插件](../design-host-writes-plugins-2026-10-27.md)）。`run` 把这些改动写回 `rutis.json`：只改 `rows`（加的行写在末尾，只写插件给出的字段，`id` 总是写上；删的行去掉），其他字段与键的顺序不变，写法与 `rutis-host add` 写的一样（两格缩进）。写回的内容不算文件变化，`--watch-config` 不因它重新读。宿主读过文件之后文件又被改过（手改、`rutis-host add`）而还没有重新读时，插件的下一次改动先读回文件里的 `rows` 并照它运行，再在它上面改，然后写回；`rows` 以外的改动照旧要 SIGUSR1 或 `--watch-config` 才生效。写不了文件时行照样加上或删掉，插件收到的错误写明 `<行>: added, but rutis.json could not be written: <原因>`（删时是 `removed`），宿主重启后就没有这一改动。`dev` 不写 `rutis.dev.json`：在 `dev` 下 `create`、`remove` 得到 `this host keeps no editable configuration, so rows cannot be added or removed`。

## 用 `rutis/loader` 管理插件

`rutis-host` 提供一个服务 `rutis/loader`，插件用它在宿主运行中加、删行和重新加载行的代码，例如一个 agent 写出新插件、装上、改坏了知道错在哪、修好后换上、不要了删掉。任何插件写 `inject: ["rutis/loader"]` 就能用；不想让某个插件管理插件，就不放它。各语言的写法、返回值和完整的错误表见 [插件 API](plugin-api.md#用-rutisloader-管理插件)。

| 方法 | 做什么 | 返回 |
| --- | --- | --- |
| `create(options, parent?, position?)` | 加一行并启动它；`options` 是 `{id?, name, config?, disabled?, inject?}`，与 `rutis.json` 一行的写法相同。起不来时不留下这一行 | 行 id（没给 `id` 时生成 8 位十六进制） |
| `reload(id)` | 重新加载这一行的代码：加载不了时旧版本继续运行；新代码在 `apply` 里失败时这一行跑新代码并失败，与 [`dev`](#用-dev-开发插件) 相同 | 无 |
| `remove(id)` | 卸载并删掉这一行 | 无 |
| `status()` | 读当前状态，与 [`rutis-host status`](#查看当前状态) 同一份快照 | 行、服务、进行中的调用 |

方法在 `apply` 返回后调用（服务方法、事件里）。一行在自己的 `apply` 里调用 `create`、`reload`、`remove` 会等到这个 `apply` 结束，所以会卡住；在 `apply` 里挂子插件用 `ctx.plugin`。

失败时插件收到一个错误，`message` 与终端打印的文字相同，例如：

| 怎样触发 | `message` |
| --- | --- |
| `create`，`apply` 抛错 | `weather: KeyError: 'units'` |
| `create`，`id` 已存在 | `a row weather already exists` |
| `reload`，语法错误 | `weather: cannot reload: cannot load weather.py: SyntaxError: expected ':' (weather.py:3); the previous version keeps running` |
| `reload` / `remove` 一个没有的行 | `no row wether` |
| `dev` 下 `create` / `remove` | `this host keeps no editable configuration, so rows cannot be added or removed` |
| 行已加上，但 `rutis.json` 写不了 | `weather: added, but rutis.json could not be written: <操作系统的原因>` |

**`run` 写回 `rutis.json`。** 经 `rutis/loader` 加的行写在 `rows` 末尾（`id` 总是写上，其余只写插件给出的字段），删的行去掉；其他字段与键的顺序不变，`rutis-host check rutis.json` 对写回的文件与手写的一样，宿主重启后写回的行照常运行。写回的细节（`--watch-config`、文件在宿主读过之后被改过）见 [运行中改配置](#运行中改配置)。**`dev` 没有可编辑的配置**：`dev` 是开发一个插件项目，加、删行改 `rutis.dev.json`，`create`、`remove` 得到上表的错误；`reload`、`status` 照常。

终端里看到的（[run 打印什么](#run-打印什么)的格式）：

| 插件做的 | 终端 |
| --- | --- |
| `create` 成功 | `weather: running`（或 `weather: waiting for …`，与手写的行相同） |
| `create` 失败 | 两行：`fails: failed: KeyError: 'units'`，再 `fails: removed`（被退回） |
| `reload` 成功，或语法错误（旧版本继续运行） | 不打印：这一行一直是 `running` |
| `reload`，新代码的 `apply` 失败 | `weather: failed: KeyError: 'units'`；改好再 `reload` 后 `weather: running` |
| `remove` | `weather: removed` |

名字 `rutis/loader` 被 rutis-host 占用：`rutis.json` 里另有一行提供名叫 `rutis/loader` 的服务时，那一行以同名错误失败（`service rutis/loader is already provided by …: row <行> cannot provide it too`），终端照旧打印 `<行>: failed …`。给那一行的服务换名。

## 用 dev 开发插件

`rutis-host dev [目录]` 把目录（默认当前目录）里的插件项目作为几行运行：项目自己的插件（由 `rutis.dev.json` 里同 id 的那一行配置；那一行写的 `name` 不用，`dev` 告警 `rutis-host: warning: <目录>/rutis.dev.json: row <id>: its name <名字> is ignored: <id> is the project's own plugin (<它的名字>)`），加上这个文件里的其他行（插件用到的服务的假实现、其他插件）。它每 0.4 秒看一次项目里的文件（不看 `node_modules`、`.venv`、`venv`、`target`、`dist`、`build`、`__pycache__` 和除 `.env` 以外的隐藏文件、目录），跟着变化：

- 变了的文件是某一行的模块时（`./dev/fake-llm.ts`；Python 的行 `py:fake_llm` 的模块文件，即 Python 运行时项目里的 `fake_llm.py` 或 `fake_llm/__init__.py`），重新加载这一行。项目里其他文件变了，只有插件会加载的那些重新加载项目自己的那一行：`.ts`、`.tsx`、`.mts`、`.cts`、`.js`、`.jsx`、`.mjs`、`.cjs`、`.py`、`.pyi`、`.json`、`.yaml`、`.yml`、`.toml` 这些扩展名的文件，加上 `package.json`、`pyproject.toml` 这类清单和 `.env`。测试文件（`*.test.*`、`*.spec.*`、`*.bench.*`、`test_*.py`、`*_test.py`、`*_test.go`，以及项目里 `test`、`tests`、`__tests__`、`__mocks__`、`coverage`、`htmlcov` 目录下的）、文档、图片、锁文件（`package-lock.json`、`pnpm-lock.yaml`、`uv.lock`、`Cargo.lock` 等）变了什么都不做：跑一遍测试或新加一个 `README` 不会再重启这一行和用到它的行。别的扩展名（例如插件读的模板）也不重新加载；要让它重新加载，改一下它的一个模块。文件没变的行不动。
- Go、Swift 项目的源码（`.go`、`go.mod`、`go.sum`；Swift 源码、`Package.swift`、`Package.resolved`）变了，重新构建，并让它的运行时换上新的构建重启；构建失败时上一次的构建继续运行。其他行（`rutis.dev.json` 里的 Python、TypeScript 行）的模块变了，只重新加载那一行，不重新构建；其他文件变了，什么都不做。
- `rutis.dev.json` 的内容变了就重新读，规则同 `run --watch-config`（全有或全无；运行中改不了的部分被拒绝，提示重启；见 [运行中改配置](#运行中改配置)）；Unix 上 SIGUSR1 也会触发。条目改了的行带着新的内容重启，新增的行启动，删掉的行卸载。
- 用到某一行所提供服务的行，在这一行重新加载时随它重启，和平时服务消失又回来时一样。
- 本机运行时（`node`、`py`、`bun`）的进程结束、又没有谁重启它时（`restart` 是默认的 `"no"`，或者 `"on-failure"` 已经放弃），它的某一行下一次变化（文件，或它在 `rutis.dev.json` 里的条目）会重新启动这个运行时，用那时的代码；它的行随之回来。别的行变化不会启动它。`restart` 会重启它（`"on-failure"`，还没放弃）、或者它正在启动时，交给它自己：它的行用那时的代码启动。
- 重新加载重新导入这一行自己的模块；Python 插件是一个包时，连同包里的其他模块（`from .helpers import X` 的 `helpers.py` 改了，也打印 `<行 id>: reloaded (src/<包>/helpers.py changed)`，运行新的代码）。它导入的包以外的模块（另一个顶层模块、环境里装的包）不重新导入；改了那些模块，要重启 `dev`。
- 新代码导入不了（语法错误、导入时出错）的重新加载不改变任何东西：这一行继续运行原来的版本，之后因为别的原因重启（它用到的服务重新加载）时也是原来的版本，直到改成能导入的代码。新代码能导入、但 `apply` 失败时，这一行从此运行的就是新代码：它以那个错误失败，改好之前不运行。

`dev --debug` 让项目的语言运行时在调试器下运行，并打印怎样连上（`rutis-host dev: debugging: …`）：Python 运行时读这个终端，`breakpoint()` 停在 pdb；Node 运行时的检查器在 `127.0.0.1:9229`（被占时用 `RUTIS_NODE_INSPECT=host:port` 换一个），Bun 的在 `ws://127.0.0.1:6499/rutis`；Go 项目不优化地构建，运行时在 Delve 下运行，监听 `127.0.0.1:2345`（要先装 `dlv`）。`rutis.dev.json` 加的 Node、Bun、Python、Go 运行时也一样（加进来的 Go 二进制按它原来的构建运行；Delve 的地址固定，只能有一个 Go 运行时）；要用的调试器没装时 `dev` 不启动。Swift 项目不支持 `--debug`。各语言的用法见 [TypeScript](typescript-plugin.md#调试)、[Bun](bun-plugin.md#调试)、[Python](python-plugin.md#调试)、[Go](go-plugin.md#调试) 指南。

除了 [`run`](#run-打印什么) 的那些行，`dev` 还打印：

| 输出 | 含义 |
| --- | --- |
| `<行 id>: reloaded (<文件> changed)` | 这一行运行新的代码；文件是相对项目的路径 |
| `<行 id>: cannot reload: <原因>; the previous version keeps running` | 新代码导入不了，这一行继续运行原来的版本。新代码让另一行失败时，原因先写那一行：`<另一行> failed with it: …`。没有 `; the previous version keeps running` 时（例如新代码的 `apply` 失败），这一行现在没有运行。运行原来的版本时，`rutis-host status` 写这一行 `<行 id>: running (the previous version: its last reload failed)`，直到下一次重新加载成功 |
| `<行 id>: restarted (<另一行> reloaded)` | 这一行用到另一行提供的服务，随它重启了。原因也可能是 `<行> updated`、`added`、`removed`（`rutis.dev.json` 改的）、`<Go 或 Swift 运行时> restarted`，或者 `<行> restarted`：它用到的、随这次变化重启的行（`llm` 重新加载、`greeter` 用到 `llm` 时，打印 `caller: restarted (greeter restarted)`）。写出的原因一定是这一行用到的行，每一行只写一次，它自己有变化时写它的变化（`weather` 和 `llm` 一起改了时写 `caller: restarted (weather reloaded)`，不写 `weather reloaded, weather restarted`）；不知道它用到哪些行时（依赖在运行时内部，Cordis 行之间），不写原因：`<行 id>: restarted`。这一行之前没在运行时写 `started`，不写 `restarted`。重启了、还在回来的路上不算停：正在加载新版本、或者还在等一个同样在回来的行提供的服务时，写 `restarted`，这段时间它的状态行写 `waiting for …`（如 `caller: waiting for weather (row weather has not provided it)`），运行起来后照旧写 `running`；`stopped` 只写不会回来的行（`failed`、已经没了，或者在等没人再提供的服务） |
| `rutis-host: reloaded rutis.dev.json (<n> rows changed)` | 重新读了 `rutis.dev.json`；后面每个变了的行一行：`<行 id>: updated (its row in rutis.dev.json changed)`、`<行 id>: added`、`<行 id>: removed`。被拒绝时：`rutis-host: reload rejected: <原因>; nothing changed` |
| `runtime <名字>: starting again (<文件> changed)` | 停着的运行时因为这次变化重新启动；起来后打印 `runtime <名字>: running`，没起来就再打印 `runtime <名字>: down (<原因>)`。由 `restart` 重启它时打印 `runtime <名字>: down; its restart starts it again, its rows with the code as it is then (…)`；它正在启动时打印 `runtime <名字>: starting; its rows start with the code as it is then (…)` |
| `rutis-host dev: services: forecast (weather), llm (llm), rutis/loader (host), rutis/sessions (host)` | 所有行都已运行、等待或失败后打印一次现在的服务和提供它的行（与 `rutis-host status` 的 `services` 相同），按服务名排序；宿主提供的写 `host`（例如 rutis 自己提供的 `rutis/loader`）；没有行提供服务时什么也不打印（`rutis-host status` 里看得到），重新加载期间服务短暂消失也不打印。之后服务变化时再打印（例如运行时在行启动之后才提供服务），每次重新加载、重新构建、重读 `rutis.dev.json` 结束后也打印，不和上次比较。它和各行状态行的先后不固定。它以 `rutis-host dev: ` 开头，不是 `<行>: <状态>` 的形式，读状态行的脚本不受影响；`run` 不打印，用 `rutis-host status` |
| `<项目>: building`、`<项目>: built in 1.2s`、`<运行时>: rebuilt and restarted` | Go 或 Swift 项目重新构建了，运行时换上新的构建重启。构建失败时打印 `<项目>: the build failed; the last build keeps running`，后面是编译器的错误；新的构建运行不起来时打印 `<运行时>: cannot restart: <原因>; the previous build is kept` |

## 运行时结束时

本机运行时（`node`、`py`、`bun`、每个 Go 或 Swift 运行时）的进程自己结束（崩溃、被 `kill -9`、插件让进程退出）时，`rutis-host` 按这个运行时的 `restart` 处理：

| `restart` | 做法 |
| --- | --- |
| `"no"`（默认） | 不处理：它的行回到 `waiting for runtime <名字> (down: …)`，其他运行时和它们的行照常运行；要让它回来，重启宿主 |
| `"on-failure"` | 等一会儿后重新启动它，它的行随之恢复运行（重新加载，插件的 `apply` 再执行一次）；打印 `runtime <名字>: restarting`，起来后打印 `runtime <名字>: running` |
| `"exit"` | 卸载其他所有行（每个清理执行一次）后以 3 退出，由 systemd、Kubernetes 等重启整个宿主；stderr 打印 `rutis-host: runtime <名字> ended (<原因>), and its restart is "exit": stopping; …` |

`on-failure` 的等待和上限是固定的，不能配置：

- 第一次重启前等 1 秒，之后每次翻倍，最多 30 秒；
- 运行满 60 秒后才结束的，下一次重新从 1 秒开始；
- 5 分钟内已经重启过 5 次又结束时不再重启，打印 `runtime <名字>: gave up after 5 restarts within 5 minutes`，它留在 `down`，和 `"no"` 一样（启动即崩溃的插件因此最多重启 5 次）。

其他说明：

- 进程内存里的状态随崩溃丢失，重启不会多丢；正在进行的调用已经显式失败，不会自动重试。会再执行一次的是插件启动时做的事（`apply`），和手动重启宿主一样。
- 运行时结束不算到别的行头上：结束时还在启动的行和其他行一样等它，和它们一起再运行。
- 宿主停止时（收到终止信号、`exit` 策略）不再重启任何运行时；[运行中改配置](#运行中改配置)删掉的运行时也不会重启。
- `restart` 是运行时的设置，运行中改它要重启宿主。
- `dev` 用同样的规则和默认值；在 `rutis.dev.json` 里写 `"runtimes": { "py": { "restart": "on-failure" } }`（或 `"go"`、`"swift"` 等）（项目自己的那个运行时只取 `restart`）。在 `dev` 里停着的运行时，它的某一行下一次变化时也会重新启动（见 [用 dev 开发插件](#用-dev-开发插件)）。

- Go：`runtimes.go.restart` 对每个 Go 运行时生效，各算各的（各自的等待和上限；打印 `runtime go-<名字>: restarting`）。空闲停下的运行时不算自己结束；握手被拒（旧 SDK）的二进制也不算，文件改变前不再启动。不论 `restart` 怎么写，崩溃的 Go 运行时换了二进制后有行用到时也会再启动。运行中改 `runtimes.go` 仍要重启宿主。`runtimes.swift.restart` 对 Swift 运行时相同（打印 `runtime swift-<名字>: restarting`）。
- `rutis-host/dial` 的行自己重连，不受它影响。

### 宿主启动期间

`run` 和 `dev` 启动时依次等 Node、Bun、Python 这三个本机运行时就绪：轮到某个运行时，它的启动才算有了结果。其他运行时不等着它：自己的行在它一就绪后就可以运行。Go 和 Swift 的运行时不在这个顺序里：按 `runtimes.go.start` / `runtimes.swift.start` 启动（`eager` 全部启动并保持运行，`on-demand` 在第一次有行用到时起），宿主的启动不等它们，行自己等它们；它们结束按上面的 `restart` 处理，宿主开始监督前（其他运行时还在启动时）就结束的，监督开始时照样按 `restart` 处理。

轮到某个运行时、而它已经不在运行时，宿主以 1 退出（见[停止与退出码](#停止与退出码)），并像收到终止信号那样卸载已经启动的行和运行时。这时说哪种错，看它**跑过没有**：

- 跑过（曾经就绪）之后才结束的，说它结束了，并写出进程怎样结束：`rutis-host: the bun runtime ended: exited with exit status: 7`（被信号结束的写 `exited with signal: 9 (SIGKILL)`）。插件让进程退出、进程崩溃都算这种，不算「没启动」。
- 从没有就绪过的（进程在打招呼之前就结束），说它没启动：`rutis-host: the py runtime did not start: the runtime ended before it greeted: the process exited with exit status: 1`。

运行时的 stderr 逐行透传：`run` 下不加前缀，`dev` 下每行加上写它的行（不知道行时加运行时的名字）。这些行和这条错误行在 stderr 上的先后不保证；错误行本身只写退出码或信号，不带运行时的 stderr。启动全部完成后才结束的运行时不算启动失败，按上面的 `restart` 处理，宿主继续运行。

## 查看当前状态

`run` 和 `dev` 运行时，另开一个终端，在同一个目录里运行 `rutis-host status`（或 `rutis-host status path/to/rutis.json`、`rutis-host status <dev 的项目目录>`），打印一次宿主现在的状态。启动卡住时（一行的 `apply` 在等一个不返回的调用，`run` 还没开始打印状态行）也能问：

```
rows:
  slow: running
  caller: starting
services:
  rutis/loader: host
  rutis/sessions: host
  slow: slow
runtimes:
  node: running (pid 4242)
  py: running (pid 4243)
calls:
  caller → slow.wait  42s
connections:
  gpu: connected
  phone: kim, lee
```

- `rows`：每一行（实例里的行每个实例一份，写 `<行> in <分组> #<编号>`）的状态：`running`、`starting`、`stopped`、`disabled`，说不出在等什么的等待行写 `waiting`；等待的行写在等什么（和 `run` 的等待行同样的话）；失败的行写失败的第一行。运行时退出时，它的行马上显示为在等这个运行时。
- `services`：每个服务的名字和提供它的行；宿主（Rust）提供的写 `host`。
- `runtimes`：每个运行时的状态（`running`、`starting`、`down`、`stopped`），退出的写怎样退出，本机运行时写进程号。
- `calls`：调用了一个行的服务、还没返回的调用：谁调用（不在行里发起的写 `host`）、哪个服务的哪个方法、已经多久；被调用的行名和服务名不同时写 `(row <行>)`。看不到的：同一个运行时里的调用、按引用传过来的函数的调用（只看得到「宿主 → 行」，没有方法名）；进程内的 Rust 插件发起的调用记为 `host`。
- `connections`：每个连接行（`rutis-host/dial`、`rutis-host/listen`）一行，没有连接行时不出现这一节。dial 行写 `connected` 或 `disconnected`；listen 行写现在连着的 id（`phone: kim, lee`），没有连着的时写 `none connected`。0.19 不列出每条连接注册的远程插件。
- rutis 不给调用设时限：等多久由调用方决定（各语言怎样限时见 [插件 API](plugin-api.md)）。这里只让人看到哪个调用等了多久。

`run` 和 `dev` 启动时打开一个只有本用户能用的本地 socket（权限 0600，放在本用户自己的 0700 目录里），回答 `status`（什么都不改）和 `rutis-host call`（见 [调用一个服务](#调用一个服务)）。它放在系统的运行时目录（`$XDG_RUNTIME_DIR`，没有时用临时目录；路径太长时用 `/tmp`）的 `rutis-host-<uid>/` 下，文件名是配置路径的散列，不往项目里写文件；宿主结束时删掉（目录里没有别的宿主的 socket 时，目录也删掉）；被强行结束（`kill -9`）的宿主删不了，同一份配置的下一个宿主启动时替换它。`status` 按自己的环境变量找这个目录：换了用户、用 `sudo` 或环境变量不同的终端运行时（作为服务运行的宿主有它自己的 `XDG_RUNTIME_DIR`，或者没有），找的是别处。这时它说在哪里找过，以 1 退出：

```
rutis-host: no rutis-host answers for /srv/app/rutis.json at /run/user/1000/rutis-host-1000/5d1c0f3a9e2b7c44.sock (XDG_RUNTIME_DIR=/run/user/1000): a host started in another environment (a service, another user) has its socket where that environment says, so run `rutis-host status` as its user with its XDG_RUNTIME_DIR; if none runs, start it with `rutis-host run` or `rutis-host dev`, or name the configuration it runs (rutis-host status path/to/rutis.json)
```

没有这个变量时括号里写 `XDG_RUNTIME_DIR is not set`（不是绝对路径时写 `XDG_RUNTIME_DIR=<值> is not absolute, so not used`）。作为服务运行的宿主见 [部署](#部署)。同一份配置已经有宿主在回答时，后起的宿主照常运行，只写一条告警。Windows 上 0.18 不提供。

停止没有在截止时间内完成时（见 [停止与退出码](#停止与退出码)），除了还在停止的插件，还列出还没返回的调用：`call not returned: caller → slow.wait  12s`。

## 调用一个服务

`run` 或 `dev` 运行时，另开一个终端，用 `rutis-host call` 调一个服务的方法，看它返回什么、出错时报什么，不用另写一个调用它的插件：

```console
$ rutis-host call forecast.today '"Oslo"'
"sunny in Oslo"
$ rutis-host call forecast.week '{"days": 3}'
{
  "days": 3,
  ...
}
```

- `<服务>.<方法>` 在最后一个 `.` 处拆开（服务名可以带点）。每个参数是一个 JSON 值：`3`、`true`、`null`、`'"Oslo"'`、`'{"days": 3}'`、`'[1, 2]'`；字符串要带引号，不是 JSON 的参数报错，不猜成字符串。日期、二进制、Map 这类 JSON 写不出的值不能从命令行传：要试这样的方法，在测试里调用。
- 找宿主与 `rutis-host status` 相同：当前目录的 `rutis.json`（插件项目里是 `dev` 运行的那个项目），或者 `--config <rutis.json | 目录>` 指定的。它只连正在运行的宿主，不启动新的。
- 调用的是根作用域按名字看到的那个服务，哪种语言、哪个运行时或节点提供的都可以，与 [在 Rust 里按名字调用服务](rust-host.md#在-rust-里按名字调用服务) 相同。调用不来自任何行：`rutis-host status` 里记为 `host → forecast.today (row weather)  3s`。
- 结果打印成两格缩进的 JSON，没有结果是 `null`。JSON 没有的值用它的文字：时间点、日期、大整数、Decimal、UUID 写成字符串（如 `"2026-10-27"`），二进制、Map、Set、引用写它是什么（如 `"<a map>"`）；只给人看，不保证能原样再传回去。
- 不设时限，一直等到结果；Ctrl-C 结束 `call`（退出码 130），宿主丢弃这次调用。
- 出错时把错误写到标准错误并以 1 退出：

| 情况 | 输出 |
| --- | --- |
| 参数不是 JSON | `rutis-host: argument 1 is not JSON: write a string in quotes, as '"Oslo"'` |
| 没写方法 | `rutis-host: name a method, as forecast.<method>` |
| 没有这个服务 | `rutis-host: no row provides forcast; did you mean forecast? (services: forecast, llm, rutis/loader, rutis/sessions)` |
| 提供它的行没在运行 | `rutis-host: forecast is not available (row weather waits for its runtime go-weather)` |
| 没有这个方法 | `rutis-host: forecast has no method tomorow (methods: today, week)` |
| 参数类型不对（提供方是 Rust 的 `#[rutis::service]`、Go、Swift、Kotlin；TypeScript、JavaScript、Bun、Python 写的方法不检查参数类型，收到的就是传来的值，类型注解只给编辑器看） | `rutis-host: forecast.today: argument 1: invalid type: integer `3`, expected a string`（Rust 的服务照搬 serde 那句；Go 的是 `json: cannot unmarshal number into Go value of type string`；Swift、Kotlin 仍是 `argument 1 should be a string, got 3`。前缀只说位置，原文不改，见[值怎样传递](plugin-api.md#值怎样传递)） |
| 方法抛错 | `rutis-host: call to forecast.today failed: KeyError: 'region'`，下面是出错的行（`in weather:`）与它的堆栈 |
| 方法要调用方那一行的 `&Ctx` | `rutis-host: tools.register needs a calling row; call it from a plugin, not from rutis-host call` |
| 没有宿主回答（没有在运行的，或它在别的环境下运行，见 [查看当前状态](#查看当前状态)） | `rutis-host: no rutis-host answers for /work/weather at /run/user/1000/rutis-host-1000/9b0e4d2a7c13f865.sock (XDG_RUNTIME_DIR=/run/user/1000): a host started in another environment (a service, another user) has its socket where that environment says, so run `rutis-host call` as its user with its XDG_RUNTIME_DIR; if none runs, start one with `rutis-host run` or `rutis-host dev`, or name its configuration with --config` |

`run` 和 `dev` 都接受 `call`。谁能连与 `status` 相同：socket 只有本用户能用。Windows 上不提供（`rutis-host call is not available on Windows`）。

## 在测试里运行插件：`rutis-host test`

`rutis-host test` 给各 SDK 的测试工具用：被测插件跑在真实的运行时里、面对真实的 rutis 内核，测试看到的就是宿主做的事。插件作者不用自己运行它，由测试工具运行。测试工具在 `PATH` 上找它，或用 `RUTIS_HOST` 指定的路径。

```console
rutis-host test <插件> -- <运行时命令…> <项目>
rutis-host test <插件> --channel <通道>
```

- 它起一个自己没有行的宿主（id 是 `host`），并像启动任何本机运行时那样启动运行时：`<运行时命令…> <通道> --id test <项目>`，通道在 fd 3 上；Windows 上（以及设了 `RUTIS_LOCAL_HANDOVER=loopback` 时）是一个本机回环地址加一次性 token。Node 是 `node <@arcships/rutis-runtime>/src/runner.mjs <package.json>`，Python 是 `python3 -m rutis <项目目录>`。运行时的输出与本机运行时一样整行转出。
- 宿主里有插件 `rutis-host/test`，提供服务 `rutis-host/test`：

| 方法 | 做什么 |
| --- | --- |
| `load(name, config?, options?)` | 让运行时以 `config` 运行插件 `name`（运行时认得的名字：Node 与 Bun 是文件或包，Python 是模块），成为单独一行（`test:<name>`，按 session 的 `run`）；返回这一行的 id。`options` 给这一行的字段：`id`（已有这一行时：`a row oslo is loaded already`），`isolate`，与 `rutis.json` 里一行的相同（`{ "forecast": true }`，或一个标签）。没有 `id` 时：文件名去掉扩展名（`/tests/weather.mjs` 是 `weather`），否则就是 `name`，已被占用时加 `-2`、`-3`……。这一行起不来时以这一行的状态行失败（`weather: config: city is required`，`failed in apply: …` 加位置行），不留下这一行 |
| `update(id, config)` | 像改了一行的配置那样给这一行 `config`：插件以它重启。插件拒绝它（这一行保留原配置）或以它失败时失败 |
| `unload(id)` | 删掉这一行；插件在运行时里卸载完才返回 |
| `reported(id)` | 宿主报告过的这一行的事：它的监听器在 `emit` 里失败、它的 `emit` 的过滤器失败，文字与宿主打印的相同（`weather: listener of weather/ask failed: Error: boom`） |
| `state(id)` | 这一行不在跑时它在做什么：`null`（在跑），或 `{ line, code, data }`——`line` 就是 `run` 与 `dev` 给这一行打印的那一行（`waiting for llm (nothing provides it yet)`、`failed in apply: …` 加位置行），`code`、`data` 是它错误的码与细节。测试工具用它说清"在等什么"，没有这一步它们各自猜 |

- `<插件>` 在运行时完成握手后最先加载（等同 `load(<插件>)`）：它是驱动测试的插件。它 inject `rutis-host/test`，提供被测插件要用的假服务（`ctx.provide`），像任何插件一样监听（`ctx.on`）和发出事件（`ctx.emit`）。它在 `apply` 之外调用 `load`（在它起的任务里，或在监听器里）：它的 `apply` 运行时，loader 正在启动它。
- 这样加载的插件与驱动测试的插件在同一个运行时里，共用一条事件总线；服务对它们都可见，与任何宿主相同。
- 运行时结束时它退出：所有清理都完成时退出码 0。驱动测试的插件以结束自己的运行时来结束测试（Node `process.exit(0)`，Python `os._exit(0)`），运行时会说出来（`runtime test: row tester called process.exit(0)`）。Ctrl-C 与 SIGTERM 的停止方式与 `run` 相同。

测试工具要做的：运行 `rutis-host test <驱动测试的插件> -- <运行时命令…> <项目>`，从输出里读驱动测试的插件报告的结果，等它退出。

要在测试进程里调用被测插件的语言（Go、Swift、Kotlin）在自己的进程里跑运行时，用 `--channel`：测试工具像宿主启动本机运行时那样把通道交给 `rutis-host test`，`<通道>` 是 `fd:<n>`（继承的 socket，Unix）或 `tcp:<主机>:<端口>`（测试工具在本机回环地址上监听，`rutis-host` 连上后先发 `RUTIS_CHANNEL_TOKEN` 里的一次性 token 和换行；Windows 上只有这一种），运行时以 id `test` 打招呼。其余与上面相同；运行时的输出由测试工具自己处理。

0.19 里测试工具只用本机运行时。设备上的测试（Android instrumented 测试、iOS 模拟器）不用 `rutis-host test`：那里由应用自己装插件。

| 情况 | 输出 |
| --- | --- |
| 运行时起不来 | `rutis-host: test: cannot start /usr/bin/nodee: No such file or directory (os error 2)`（退出码 1） |
| 运行时在握手前结束 | `rutis-host: test: <原因>`（退出码 1） |
| 驱动测试的插件起不来 | `rutis-host: ` 加上它那一行的状态行，与 `load` 失败相同（`rutis-host: tester: unresolved: …`；退出码 1） |
| 没有 `--`，或运行时命令之后没有项目 | `rutis-host: usage: rutis-host test <plugin> -- <runtime command...> <project>`，下一行是 `--channel` 的用法（退出码 1） |
| `--channel` 的通道不在或写法不对 | `rutis-host: test: fd:97: no such descriptor`、`rutis-host: test: tcp:127.0.0.1:1: Connection refused (os error 61)`、`rutis-host: test: pipe:x: a channel is fd:<n> or tcp:<host>:<port>`（退出码 1） |
| 对不是 `load` 加的行 `update` 或 `unload` | `no row weather was loaded` |

## 输出

运行时进程（Node、Bun、Python、Go、Swift）的标准输出和标准错误不直接写到 `rutis-host` 的输出上：`rutis-host` 经管道读出它们，一次一整行地写出——插件写到 stdout 的行出现在 `rutis-host` 的 stdout，写到 stderr 的出现在 stderr。`rutis-host` 自己的状态行写到 stderr，同样一次写一整行。所以插件的行和 `rutis-host` 的行、两个运行时的行不会拼到一起，即使插件把一行分几次写（Python 的 `print` 先写内容、再写换行），也即使 stdout 和 stderr 是同一个文件（`2>&1`）。

插件写的每一行可以带上写它的行的名字（0.18 起，#678）：

```text
[weather] fetching forecast for Berlin
[go-net-probe] probing 10.0.0.1
```

| | 默认 | 切换 |
| --- | --- | --- |
| `rutis-host dev` | 加 | `--no-prefix-output` |
| `rutis-host run` | 不加，插件的输出原样 | `--prefix-output` |

- Node、Bun、Python 运行时里几行共用一个进程，运行时按当前在跑的行加名字；追不到是哪一行的输出（Python 插件自己开的线程、不在任何一行里运行的代码）加运行时的名字（`[py] `）。直接写文件描述符的输出（插件启动的子进程、`os.write`、原生模块）不加。规则见[插件 API](plugin-api.md#输出)。
- Go、Swift 运行时一个进程一个插件，`rutis-host` 读它们的输出时加运行时的名字（`[go-<二进制>] `、`[swift-<二进制>] `），SDK 不变。
- `rutis-host` 自己的行和运行时自己的行（`runtime py: …`）不加。
- `dev --debug` 下 Python 运行时读这个终端（pdb），它的输出不经管道，不加名字也不等换行；Node、Bun、Go 照常加。

Node、Bun、Python 运行时里，一个服务方法一口气占住运行时 5 秒时，运行时在 stderr 写一次是哪一行的哪个方法、其他行在等、怎么改（`runtime py: forecast.tomorrow of row weather has held the runtime for 5 s, …`，见[插件 API](plugin-api.md#同一运行时里的插件共用一个进程)）。只写不打断；`dev --debug` 下不写。

- 一行在它的换行到来时写出，没有按时间的刷新：不带换行的提示、用 `\r` 重画的进度条，要到换行时才出现。运行时结束时，没有换行的最后一行作为单独的一行写出。
- 超过 64 KiB 还没有换行的行分段写出。
- 同一个运行时进程里的插件共用这个进程的输出：两个插件在同一个进程里各写半行，仍会拼在一起。
- 运行时进程的 stdout、stderr 是管道而不是终端：按是否终端决定颜色等的库，按非终端输出。
- 管道一直有人读：输出很多的插件不会因为管道满了而停住；只有 `rutis-host` 自己的输出写不出去时（终端暂停、下游不读），它们才像以前一样等。
- `rutis-host` 退出前写完运行时剩下的输出。运行时启动的进程在运行时退出后还在运行时，它也拿着这份输出，`rutis-host` 最多再等它 2 秒，之后它写的输出不再出现。

## rutis.json

```json
{
  "format": 1,
  "id": "main",
  "runtimes": {
    "node": { "project": "." },
    "py": { "project": "plugins", "python": ".venv/bin/python" },
    "go": { "dir": "plugins/go" },
    "swift": { "dir": "plugins/swift", "restart": "on-failure" }
  },
  "listen": [
    { "name": "public", "address": "0.0.0.0:7443", "cert": "tls/server.pem", "key": "tls/server.key" }
  ],
  "installed": {
    "py:summarize": { "from": "pypi:bo-summarize" }
  },
  "rows": [
    { "id": "weather", "name": "weather-plugin", "config": { "city": "Oslo" } },
    { "id": "summarize", "name": "py:summarize" },
    { "id": "llm", "name": "py:llm_gateway" },
    { "id": "dns", "name": "go:dns" },
    { "id": "calendar", "name": "swift:calendar" },
    { "id": "local-tool", "name": "./tools/tool.ts" },
    { "id": "gpu", "name": "rutis-host/dial", "config": { "address": "wss://gpu.example.com/rutis" } },
    { "id": "embedder", "name": "gpu:embedder" },
    { "id": "phone", "name": "rutis-host/listen", "config": { "listener": "public" } }
  ]
}
```

文件里的相对路径都相对于文件所在的目录。

不认识的字段是错误：启动失败，指出文件、行列号和这里可用的字段。`rows` 里不认识的字段是警告：这一行照常运行（不带这个字段），启动前打印警告，指出文件、第几行、和它接近的已知字段（有的话）和行可用的字段（`check --strict` 下是错误，见 [检查配置](#检查配置)）。拼错的字段因此不会被悄悄忽略。

### format

文件的格式版本，目前是 `1`。可以省略，省略按 `1` 读（0.10 之前的文件都没有这个字段，照常能读）；`rutis-host new` 生成的 `rutis.dev.json` 写上了它。比这个 `rutis-host` 支持的版本新的文件不会被读，启动前报错，例如：

```text
rutis.json: this file is format 2, this rutis-host reads up to 1: upgrade rutis-host
```

这时升级 `rutis-host`。格式版本只在 `rutis.json` 的含义变化时增加，并写在发布说明里。

### id

这个节点的端点 id，连接到它的节点看到的名字。默认 `host`。

### runtimes

| 键 | 字段 | 作用 |
| --- | --- | --- |
| `node` | `project`（默认 `.`）、`runtime`、`restart` | 启动 Node 运行时。插件包从 `project` 的 `package.json` 解析；`@arcships/rutis-runtime` 装在这里（或由 `runtime` 指定，或用 npm 版 rutis-host 自带的） |
| `bun` | `project`（默认 `.`）、`runtime`、`program`、`restart` | 启动 Bun 运行时，行名 `bun:<模块>`。模块从 `project` 解析（`node_modules` 里的包、`./相对路径`）；`@arcships/rutis-bun` 装在这里（或由 `runtime` 指定）；`program` 是 Bun 可执行文件，默认 `PATH` 上的 `bun`。见 [写一个 Bun 插件](bun-plugin.md) |
| `py` | `project`（默认 `.`）、`python`、`restart` | 启动 Python 运行时。解释器默认依次为 `$VIRTUAL_ENV/bin/python`、`<project>/.venv/bin/python`、`python3`（Windows 上为 `Scripts\python.exe` 和 `python`），它的环境里要装 `rutis` 和插件 |
| `go` | `dir`、`binaries`、`start`（`on-demand` 默认 / `eager`）、`idle`（秒，默认 60）、`project`（默认 `.`）、`restart` | Go 插件：一个二进制一个运行时进程。`dir` 里含 Go SDK 标记的可执行文件都算（整个目录被视为受信任，应是专用目录），`binaries` 列出单个文件。运行时名由文件名得出（`netkit` → `go-netkit`）。按需启动的运行时在第一次有行用到时启动、空闲 `idle` 秒后停下（别处持有它交出的对象不算在用：停下后对这些对象的调用以 `peer-gone` 失败）；`eager` 全部启动并一直运行（不能同时写 `idle`）。换了二进制，重启宿主后生效 |
| `swift` | 同 `go` | Swift 插件（macOS）：与 `go` 相同，针对用 Swift SDK 构建的二进制（`plugin-binary` → `swift-plugin-binary`）；见 [Swift 插件](swift-plugin.md) |
缺少运行时包时，启动失败并给出安装命令。文件里写的路径不存在时报错，说出这个路径；`run`、`dev`、`check` 和 `add` 都一样，不会换用别的（0.19.1 不声不响地用项目里那份）：

```
rutis-host: runtimes.node.runtime names /srv/app/no-runtime, which does not exist
rutis-host: runtimes.node.runtime names /srv/app/empty, which is no npm package (it has no package.json)
rutis-host: runtimes.py.project names /srv/app/plugins, which does not exist
```

`runtimes.bun.runtime` 一样。`python`、`program` 不存在时本来就报错并说出路径。

Python 的环境不存在（`python` 指向的 `.venv/bin/python` 还没有建）、或解释器里没有 `rutis` 包时，报错写明创建环境、安装与本宿主同版本 `rutis` 的命令（`uv venv <环境>` 和 `uv pip install --python <解释器> rutis==<版本>`，或用 `python3 -m venv` 和 pip）；没有任何环境、只找到没有 `rutis` 的 `python3` 时，给出在 `<project>/.venv` 创建环境的命令，建好后宿主自动用它。

行用到某种语言、`runtimes` 里却没有声明它时（例如有 `py:llmbox` 行、没有 `runtimes.py`），宿主按默认设置启用这个运行时，等于写了 `"py": {}`，并在 stderr 写一条告警：

```
rutis-host: warning: rutis.json: rows use the py runtime (py:llmbox), which runtimes does not declare: it runs with its defaults; declare "runtimes": { "py": {} } to say so
```

`py:` 行启用 `py`，`bun:` 行启用 `bun`，按路径或 `file:` 写的 JavaScript/TypeScript 文件（`.js`、`.mjs`、`.cjs`、`.ts`、`.mts`、`.cts`）启用 `node`；npm 包名不推断（它也可能是别的解析器的名字）。被禁用的行不算。Go 和 Swift 需要写明二进制，不会自动启用：这样的行（`go:<插件>`）在 `check` 里提示声明 `runtimes.go`（`runtimes.swift`）。`rutis-host dev` 里，项目自己的运行时由 `dev` 设置：`rutis.dev.json` 里在这个运行时运行的行（TypeScript 项目的 `./dev/fake-llm.ts`、Python 项目的 `py:fake_llm`）没有告警；由别的运行时运行的行（TypeScript 项目里的 `py:` 行）告警一次，重新读 `rutis.dev.json` 时不再重复。

这样启用的运行时按默认设置起不来时（例如没有 `package.json`、没装 `@arcships/rutis-runtime`，或 Python 环境里没有 `rutis`），宿主不退出：stderr 写一条告警，说明原因和该怎么做（`rutis-host: warning: the node runtime, which rows use but runtimes does not declare, cannot run with its defaults: …; its rows do not run`），它的行和以前一样失败（`unresolved: no plugin named …`），其他行照常运行。在 `runtimes` 里写明的运行时起不来时，仍然启动失败。

`node`、`py`、`bun`、`go`、`swift` 的 `restart`（`"no"` 默认、`"on-failure"`、`"exit"`）决定运行时进程自己结束时怎么办（`go`、`swift` 是其每个运行时各自的），见 [运行时结束时](#运行时结束时)。

### listen

别的节点和 `rutis-host/listen` 的对面连进来用的 WebSocket 监听器。`cert` / `key` 是 TLS 证书和私钥（PEM），也可以由 `RUTIS_CERT` / `RUTIS_KEY` 给出（文件里写的优先）。两者要成对：只有其中一个时启动失败，而不是退回不带 TLS。不带 TLS 时只能监听回环地址。

### installed

`rutis-host add` 装的插件，以插件的行名为键（`@ana/wordcount`、`bun:<包>`、`py:<入口点>`、`go:<插件>`、`swift:<插件>`），每条只有一个字段：

| 字段 | 含义 |
| --- | --- |
| `from` | 不带版本的插件引用（`npm:@ana/wordcount`、`pypi:bo-llm`、Go 模块路径、本地路径）：`remove`、`upgrade` 用它找到包。同一个包的几个插件 `from` 相同 |

语言由键的前缀得出（没有前缀是 Node）。记录不改变行的解析：行名照旧解析，有没有记录都一样。键不是这几种写法时报错：

```text
rutis-host: rutis.json: installed.ruby:geo: name it by its row: a Node package, or bun:, py:, go: or swift: and the plugin
```

不记版本：装上的版本由包管理器自己的文件记着（`package.json` 与锁文件、Python 环境），要看版本用 `check`。0.19 以前的 `rutis-host` 读到带 `installed` 的文件时报不认识的字段。

### rows

要运行的插件，每一行：

| 字段 | 含义 |
| --- | --- |
| `id` | 行的名字，在本文件内唯一 |
| `name` | 插件：npm 包名（或包的子路径）、`py:<名字>`（Python 入口点或模块）、`bun:<模块>`（Bun 运行时里的模块）、`go:<插件>`（含这个插件的 Go 二进制；一个插件名只能在一个二进制里）、`swift:<插件>`（同上，Swift 二进制）、`./相对路径`（插件文件）、`rutis-host/dial` / `rutis-host/listen`（连接，见 [远程运行时与设备](#远程运行时与设备)）（节点也这样连，见 [连接节点](nodes.md)）、`<连接行>:<插件>`（在连接的对面运行的插件） |
| `config` | 插件的配置 |
| `inject` | 额外要等的服务名。运行时的行（Node、Bun、Python、Go、Swift、Kotlin 的行）只等其中服务目录共享的名字，其余名字交给运行时自己解析：Node 的行停在进程里的 Cordis 门控上等，其余语言 `use` 报 `service <名字> is not available`（[运行时行的行 `inject`](../design-row-inject-gate-2026-10-31.md)） |
| `isolate` | `{ "服务名": true }` 让这一行用自己的那份服务；`{ "服务名": "标签" }` 让同标签的行共用一份 |
| `disabled` | `true` 时不运行 |
| `group` | `true` 时这一行是一个分组：不写 `name`，`config` 是它的子行（同样格式的数组）；禁用、删除分组时子行一起卸载 |
| `instanced` | 和 `group: true` 一起写：这个分组只按实例运行，每个实例一份子行。`rutis-host` 自己不建实例，所以这样的分组和它的子行不运行（`run` 打印 `<分组>: inactive`，`status` 里子行是 `stopped (a group around it is not running)`）；实例由嵌入 rutis-loader 的 Rust 宿主用 `Loader::create_instance` 建 |

服务按名字在所有插件之间共享：任何语言、任何节点上提供的 `weather`，所有声明了 `inject: ["weather"]` 的插件都能用。

### 远程运行时与设备

别的机器上的语言运行时、连进来的设备应用都写成**连接行**。rutis-host 自带两个连接插件 `rutis-host/dial` 与 `rutis-host/listen`，连接行的 id 就是这条连接的名字（输出的前缀、token 的名字）。本机运行时照旧写在 [`runtimes`](#runtimes) 里，不变：

| 插件 | 做什么 | 配置 |
| --- | --- | --- |
| `rutis-host/dial` | 去连 `address`，连上后对面的插件在本地出现；断开后退避重连 | `address`：`wss://…`（或回环地址的 `ws://…`） |
| `rutis-host/listen` | 在 [`listen`](#listen) 的一个监听器上等对面连进来，每条连接各自独立；同一个 id 的新连接顶替旧的 | `listener`：`listen` 里一个监听器的名字 |

```json
{
  "id": "main",
  "listen": [{ "name": "public", "address": "0.0.0.0:7443", "cert": "server.pem", "key": "server.key" }],
  "runtimes": { "py": { "project": "plugins" } },
  "rows": [
    { "id": "gpu", "name": "rutis-host/dial", "config": { "address": "wss://gpu.example.com:7443/rutis" } },
    { "id": "embedder", "name": "gpu:embedder" },
    { "id": "phone", "name": "rutis-host/listen", "config": { "listener": "public" } }
  ]
}
```

- 在对面运行的插件写成行 `<连接行>:<插件>`（`gpu:embedder`），配置写在这一行的 `config` 里：对面没连上时这一行等待，连上后 rutis 让对面运行它。插件名在对面解析，不用写语言。对面不含这个插件时只有这一行失败，其他行不受影响，新增这样的行也不会被拒绝：`embedder: unresolved: entry "embedder" rejected: runtime gpu: this connection does not contain plugin embedder`。
- `<连接行>:<插件>` 的行用于 `rutis-host/dial`：要由宿主决定对面跑什么插件时，让对面的运行时监听、宿主去连。`rutis-host/listen` 的对面只带来它自己装着、提供着服务的插件。
- 对面自己装着的插件（设备上的应用自己装的、对面在运行着的）注册为 `<对面的 id>:<插件>`（`phone-1:health`），不用在 rutis.json 里列出。它们提供的服务和本机的一样全局可见；同名的按内核规则，后注册的被拒绝，那个远程插件失败并说明，例如 `office:weather: weather is provided here by row weather: not registered from office`。
- 宿主不为每条连接建实例。要每台设备各算一份的逻辑放在设备上，或由宿主上的插件自己按设备区分（例子见 [Swift 应用](swift-app.md#每台设备各算一份)）。
- token 是 `RUTIS_TOKEN_<行 id>`（大写，`-` 写作 `_`）：dial 出示它（没有设时不带 token 去连）；listen 用它核对连进来的对面，所有连进来的共用这一个。listen 没有 token 时这一行失败：`phone: set RUTIS_TOKEN_PHONE: the token the far ends present when they connect`。宿主一侧不读单独的 `RUTIS_TOKEN`。
- dial 额外信任 `RUTIS_CA` 里的 CA（自签证书时用）。
- listen 的监听器不存在时这一行失败：`no listener named private: add it to listen`。一个监听器上可以有多个 listen 行，连接按 token 分给它们；两个条目会接受同一个 token 时启动前报错（见 [凭据](#凭据)）。
- 顶替：listen 上同一个 id 的新连接握手完成后，先把旧连接的远程插件全部卸载（逆序，清理全部执行），再以关闭码 4002 关闭旧连接，然后才注册新连接的插件。握手失败的连接不影响已有的连接。
- 宿主停止或这一行停下时，它的连接以关闭码 1000 关闭；对面按自己的规则重连。
- 两个插件的配置都不收别的字段：写错的字段由 `check` 按 Schema 报出。
- 连接的变化见 [run 打印什么](#run-打印什么)，当前状态见 [查看当前状态](#查看当前状态) 的 `connections`；对面运行时的启动命令见 [连接节点](nodes.md#别的机器上的语言运行时)。
- 0.18 的 `runtimes.remote` 在 0.19 删除，写了是不认识的字段；改法见 [迁移到 0.19](../migration-0.19.md)。
- 自己的连接方式（别的传输、自己的认证）：交出一条 Channel：写一个连接插件，调 `Session::new(channel)`；其他语言用服务 `rutis/sessions` 的 `open`。见 [在 Rust 应用里嵌入](rust-host.md) 与 [插件 API](plugin-api.md)。

## 凭据

凭据不写在文件里，在拨号和对面连进来时从环境变量读：

| 环境变量 | 作用 |
| --- | --- |
| `RUTIS_TOKEN_<名字>` | 按名字的 token（名字大写，`-` 写作 `_`）：`rutis-host/dial`、`rutis-host/listen` 的行按行 id，dial 时出示，listen 时核对连进来的对面（所有连进来的共用这一个）。宿主一侧只读按名字的变量，不读单独的 `RUTIS_TOKEN` |
| `RUTIS_CA` | 额外信任的 CA 证书（PEM），用于 `wss://` 连接 |
| `RUTIS_CERT` / `RUTIS_KEY` | 监听器的证书和私钥（`listen` 里没有写时） |

同一个监听器上，每个 `rutis-host/listen` 行要接受不同的 token，被禁用的行也算（重新启用时就会撞上）。两个行会接受同一个 token 时（两个 `RUTIS_TOKEN_<名字>` 设成了同一个值），连接到达时分不出是给谁的，`run`、`check` 和重新读配置都在启动前报错，写明是哪两行、哪两个变量要换一个值：

```
rutis-host: listener public: row main accepts RUTIS_TOKEN_MAIN and row phone accepts RUTIS_TOKEN_PHONE, the same token, so a connection presenting it cannot be told apart: give RUTIS_TOKEN_MAIN or RUTIS_TOKEN_PHONE another value
```

环境变量在进程外改不了，所以这些 token 运行中不能吊销：要切断一个相连的节点或连进来的设备，换掉 token 后重启 `rutis-host`，重启会断开所有连接。运行中断开现有连接靠停掉那一行：连接它的那一行停掉，它的连接随之关闭。

## 部署

把 `rutis.json`、Node 项目（装好插件和 `@arcships/rutis-runtime`）、Python 环境（装好 `rutis` 和插件）、Go 与 Swift 插件目录（对应平台的二进制）放在一起，用进程管理器（systemd、launchd 等）运行 `rutis-host run /srv/app/rutis.json`。`rutis-host` 结束时，它启动的运行时进程随之结束。

### systemd

完整的 unit，`/etc/systemd/system/rutis.service`，以用户 `app` 运行宿主：

```ini
[Unit]
Description=rutis-host
After=network-online.target
Wants=network-online.target

[Service]
User=app
WorkingDirectory=/srv/app
ExecStart=/usr/local/bin/rutis-host run /srv/app/rutis.json
ExecReload=/bin/kill -USR1 $MAINPID
KillMode=mixed
TimeoutStopSec=20
Restart=on-failure
# Where `rutis-host status` and `call` find it (below).
RuntimeDirectory=rutis
RuntimeDirectoryMode=0700
Environment=XDG_RUNTIME_DIR=/run/rutis

[Install]
WantedBy=multi-user.target
```

- `ExecReload` 让 `systemctl reload rutis` 重读 `rutis.json`（见 [运行中改配置](#运行中改配置)）。`systemctl reload` 只是发信号：重读被拒绝时它也以 0 返回，拒绝只写在宿主的日志里。用 `journalctl -u rutis -n 20` 看，里面是 `rutis-host: reloaded <file> (…)` 或 `rutis-host: reload rejected: <reason>; nothing changed`。
- `KillMode=mixed`：停止时 systemd 只给 `rutis-host` 发 SIGTERM，由它卸载各行。systemd 默认（`KillMode=control-group`）会同时给运行时进程发 SIGTERM，它们来不及执行清理。
- `TimeoutStopSec` 大于清理截止时间（默认 10 秒，`--shutdown-timeout`），免得清理还在进行时 systemd 强行结束宿主。
- `Restart=on-failure`：宿主以非 0 状态退出时再启动它：1（不能启动或运行）、2（停止没有完成）、3（`"restart": "exit"` 的运行时结束了，见 [运行时结束时](#运行时结束时)）。
- Node 运行时（以及 npm 装法的启动器）运行 `PATH` 上的 `node`；文件里没写时，`bun`、`python3` 也在 `PATH` 上找。它们不在 systemd 的 `PATH`（`/usr/local/bin:/usr/bin:/bin` 等）里时，加 `Environment=PATH=<Node 所在目录>:/usr/bin:/bin`。
- 服务有自己的环境：unit 不给就没有 `XDG_RUNTIME_DIR`（上面的 unit 给的是 `/run/rutis`，systemd 为 `app` 创建它），所以它的 socket 不在登录终端里的 `rutis-host status` 找的地方。`status` 和 `call` 要在和服务相同的环境下运行，用它的用户和它的 `XDG_RUNTIME_DIR`：

  ```console
  $ sudo -u app env XDG_RUNTIME_DIR=/run/rutis /usr/local/bin/rutis-host status /srv/app/rutis.json
  ```

  不这样时它们说在哪里找过（见 [查看当前状态](#查看当前状态)），不是说宿主没在运行：别因此再起一个宿主。

用 npm 安装时（`ExecStart=/srv/app/node_modules/.bin/rutis-host run /srv/app/rutis.json`），`MAINPID` 是启动器 `bin/rutis-host.mjs`，一个运行 `rutis-host` 二进制的 Node 进程。它把 SIGTERM 和 SIGUSR1 转发给二进制，所以 `systemctl stop`、`systemctl reload` 和直接运行二进制时一样，二进制怎样退出它就怎样退出。SIGINT 和 SIGHUP 它不转发（终端会直接发给二进制）：单独发给启动器的 SIGINT 不起作用，停止时发 SIGTERM。GitHub Releases、crates.io 的二进制，以及用 PyPI 安装时放进环境里的那个（`.venv/bin/rutis-host`），都没有启动器。

### launchd（macOS）

完整的 agent，`~/Library/LaunchAgents/com.example.rutis.plist`，用 `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.example.rutis.plist` 加载：

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.example.rutis</string>
  <key>ProgramArguments</key>
  <array>
    <string>/srv/app/node_modules/.bin/rutis-host</string>
    <string>run</string>
    <string>/srv/app/rutis.json</string>
  </array>
  <key>WorkingDirectory</key>
  <string>/srv/app</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>/opt/homebrew/bin:/usr/bin:/bin</string>
    <key>XDG_RUNTIME_DIR</key>
    <string>/tmp</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ExitTimeOut</key>
  <integer>20</integer>
  <key>StandardOutPath</key>
  <string>/srv/app/rutis.log</string>
  <key>StandardErrorPath</key>
  <string>/srv/app/rutis.log</string>
</dict>
</plist>
```

- launchd 不给用户的 `PATH`：任务拿到的是 `/usr/bin:/bin:/usr/sbin:/sbin`。npm 装法的 `.bin/rutis-host` 用 `PATH` 上的 `node` 运行，Node 运行时也是（不管 rutis-host 怎么装的）；`bun`（`runtimes.bun.program` 没写时）和 `python3`（没有指定也没找到 Python 环境时）也在那里找。所以 `EnvironmentVariables` 要写 Node 所在的目录：在终端里 `dirname $(which node)` 看（Homebrew 是 `/opt/homebrew/bin`，nvm 是那个版本的 `bin`）。
- `XDG_RUNTIME_DIR` 设成 `/tmp`，socket 就在终端能写出来的地方：任务的临时目录不一定是终端的。`status` 和 `call` 用同样的值运行：`XDG_RUNTIME_DIR=/tmp rutis-host status /srv/app/rutis.json`。
- `KeepAlive` 里 `SuccessfulExit` 为 false：以非 0 状态退出时再启动，和 `Restart=on-failure` 一样；`ExitTimeOut` 是 launchd 发 SIGTERM 后等多少秒再发 SIGKILL，要大于清理截止时间。
- 重读配置发 SIGUSR1：`launchctl kill SIGUSR1 gui/$(id -u)/com.example.rutis`。和 systemd 一样，重读被拒绝时它也以 0 返回，拒绝只在日志里（`StandardErrorPath`）。

### 被强制结束时

`rutis-host` 被强制结束（SIGKILL、Windows 上结束进程）时没有机会卸载各行：Windows 上运行时进程随之被结束；Unix 上运行时进程发现通道断开，自己卸载各行后退出；被插件占着一直在忙的运行时，在清理截止时间过后一秒结束。

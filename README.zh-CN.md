<div align="center">

# do-anything

**一个二进制，测试一切——为编程 Agent 和与它们协作的人而做。**

用 YAML 写测试，用 `da` 运行，得到明确的结论、精确的退出码和机器可读的证据。

[![CI](https://github.com/LnYo-Cly/do-anything/actions/workflows/ci.yml/badge.svg)](https://github.com/LnYo-Cly/do-anything/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/do-anything.svg)](https://crates.io/crates/do-anything)
[![Release](https://img.shields.io/github/v/release/LnYo-Cly/do-anything?sort=semver)](https://github.com/LnYo-Cly/do-anything/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](https://www.rust-lang.org)
![Platforms](https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-lightgrey.svg)

[English](README.md) · **简体中文**

[安装](#安装) · [快速开始](#快速开始) · [使用指南](docs/guide.md) · [参与贡献](CONTRIBUTING.zh-CN.md)

</div>

---

## 为什么用 `da`？

- **单个小巧的静态二进制。** 不需要运行时、包管理器，也不用下载浏览器。支持 Linux、macOS、Windows 的 x86_64 与 Arm64。
- **为 Agent 设计。** 每次运行都可以输出为一个 JSON 对象，每种结果都有独立的退出码，每次失败都会在磁盘上留下失败包，终端输出消失后 Agent 仍能读取。
- **声明式用例。** 步骤、断言、变量都写在普通 YAML 里，人能审阅，Agent 能编写。无效用例在执行前就被拒绝，并给出行号和列号。
- **天生跨层。** 动作从用户或客户端发起的地方开始（接口、命令，以后还有界面）；任何步骤的输出都可以用 JSONPath 断言。
- **插件化。** 内置步骤通过注册表接入，以后的外部驱动也走同一个注册表。核心不知道 HTTP 或进程的存在。
- **自己测试自己。** 项目自身的自测套件用 `da` 编写，在 CI 的每个平台上运行。

## 安装

**Linux 和 macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/LnYo-Cly/do-anything/main/install.sh | sh
```

**Windows（PowerShell）**

```powershell
irm https://raw.githubusercontent.com/LnYo-Cly/do-anything/main/install.ps1 | iex
```

脚本会按你的系统和 CPU 选择对应构建、按 `SHA256SUMS` 校验，且不需要管理员权限。

如果访问 `raw.githubusercontent.com` 较慢或无法访问，可改用 jsDelivr 镜像：

```sh
curl -fsSL https://cdn.jsdelivr.net/gh/LnYo-Cly/do-anything@main/install.sh | sh
```

```powershell
irm https://cdn.jsdelivr.net/gh/LnYo-Cly/do-anything@main/install.ps1 | iex
```

**Cargo（crates.io，需要 Rust 1.89+）**

```sh
cargo install do-anything --locked
# 可选开启 Android 和桌面端驱动：
# cargo install do-anything --locked --features android,desktop
```

包名为 `do-anything`，安装后的命令行程序为 `da`。

指定版本、下载镜像等选项见[安装说明](docs/guide.md#installation)；也可以在 [Releases](https://github.com/LnYo-Cly/do-anything/releases) 页面直接下载压缩包。

## 快速开始

创建 `cases/smoke.yaml`：

```yaml
name: GitHub API returns the repository
steps:
  - http.request:
      url: https://api.github.com/repos/LnYo-Cly/do-anything
      headers: { User-Agent: da-demo }
    expect:
      - path: $.status
        equals: 200
      - path: $.body.license.spdx_id
        equals: MIT
```

再创建 `cases/git.yaml`，测试一个命令行程序：

```yaml
name: git is installed
steps:
  - cli.run:
      command: git
      args: ["--version"]
    expect:
      - path: $.exit_code
        equals: 0
      - path: $.stdout
        contains: "git version 3"
```

运行：

```console
$ da run cases/
FAIL cases/git.yaml [git is installed] 70 ms
  cli.run: 1 of 2 assertions failed
    $.stdout contains "git version 3" (actual "git version 2.45.1\n")
  bundle: .da/failures/1794581562319-43704/0-git-is-installed
PASS cases/smoke.yaml [GitHub API returns the repository] 1857 ms
Summary: 2 cases (1 passed, 1 failed, 0 errors), 2 steps (1 passed, 1 failed, 0 errors, 0 skipped), 1936 ms
$ echo $?
1
```

失败的用例指出了哪条断言失败、实际值是什么，证据保存在 `.da/failures/…` 中。加上 `--output json` 可得到单个 JSON 对象而不是文本。

如果想连通过的用例也留下证据，并把整次运行变成一个可以直接阅读的文件：

```sh
da run cases/ --record evidence/
da report evidence/                 # 生成 evidence/report.html
```

HTML 是自包含的，离线可打开。`--shareable` 不嵌入任何截图，`-o <file.html>` 可指定其他输出路径。详见[运行录制与 HTML 报告](docs/guide.md#run-records-and-html-reports)。

用例只对已经运行的程序或服务发起调用：`da` 不负责启动、重启或停止它们。[被测服务](docs/guide.md#the-service-under-test)一节给出“先启动、再运行、最后停止”的模式，[在 Windows 上保存 JSON](docs/guide.md#capturing-json-on-windows)一节说明如何避免被 shell 重新编码。

## 现在能测什么

| 步骤 | 测试对象 | 可断言的结果 |
| --- | --- | --- |
| `http.request` | HTTP 与 HTTPS 接口 | `status`、`headers`、`body`（JSON 会被解析） |
| `cli.run` | 命令行程序（不经 shell 启动） | `exit_code`、`stdout`、`stderr`、`json` |
| `db.query` | 用 SQLite、PostgreSQL 或可选 MySQL（`--features mysql`）读回前一步写入的数据 | `columns`、`rows`、`row_count`、`truncated` |
| `redis.command` | 以严格只读白名单校验 Redis / Valkey 缓存状态（可选 `--features redis`） | `command`、`type`、`value` |
| `browser.*` | 用无界面 Chrome 操作网页（默认启用）：打开、点击、输入、上传文件、按键、等待、读取、截图、切换标签页 | `url`、`title`、`text`、`value`（`testid`、`role`、`text`、`css`、`xpath` 定位与 `within`/`nth` 修饰，严格唯一匹配与可操作性检查） |
| `android.*` | 通过 `adb` 操作 Android 设备（需 `--features android`）：枚举设备、启动/停止/清数据、端口正向与反向转发（会话结束自动清理）、点击、长按、滑动、按键、输入、密码区域自动遮罩截图、按 `text`/`contains`/`resource_id`/`content_desc`/`class`（含 `nth` 消歧）读取/等待/点击 UI 树节点、`--jobs` 同设备跨进程独占锁，以及 `da session` 交互探索（`snapshot`/`locate`/`act`/`extract`）导出零 token 确定性 YAML | `devices`、`package`、`component`、`stopped`、`cleared`、`direction`、`active`、`count`、`nodes`、`target`、`center`、`from`/`to`、`keycode`、`waited_ms`、`path`、`masked_regions`、`characters` |
| `ios.*` / `harmony.*` | 外置 `--plugin` 参考移动端驱动（iOS WebDriverAgent 与 HarmonyOS `hdc` + `uitest`），遵循 [docs/mobile-plugins.md](docs/mobile-plugins.md) 统一契约，不增加主二进制体积 | 与 `android.*` 一致的定位器、回放报告焦点标记及 `da session`（`snapshot`/`locate`/`act`/`extract`/`export`）工作流 |
| `desktop.*` | 在 Windows（UI Automation）、Linux（AT-SPI2 + X11）与 macOS（`AXUIElement`）上操作原生桌面窗口（需 `--features desktop`）：启动、附着、点击、输入、发送快捷键、等待、读取控件、截取脱敏截图 | `pid`、`hwnd`、`title`、`window`、`name`、`value`、`role`、`automation_id`、`bounds`、`enabled`、`path`；`da session` 可导出确定性 YAML，失败包默认遮盖 `Edit` 与密码输入区域 |

断言：在任意 [JSONPath](https://www.rfc-editor.org/rfc/rfc9535.html) 上使用 `equals`、`not_equals`、`contains`、`exists`、`gt`、`gte`、`lt`、`lte`、`length`、`matches`、`any_matches` 与 `all_match`。变量：`vars`、`save`、`--var name=value` 和 `--vars-file`，以 `${name}` 引用；`${env:NAME}` 读取环境变量，其值在输出与失败包中替换为 `***`。

### 嵌入式 Rust SDK

除了命令行外，也可以通过 `do_anything::sdk` 将 `do-anything` 作为 Rust 库直接嵌入 `cargo test`（提供 `Da`、`CaseBuilder`、`StepBuilder`、各驱动强类型 Builder 以及带自动清理的 `LiveSession`），无需拉起子进程即可复用同一套断言、脱敏、失败包与离线 HTML 报告能力。详见[嵌入式 Rust SDK](docs/guide.md#embedded-rust-sdk)。

用 `project`、`suite`、`layer` 和 `tags` 给用例分类，再用 `--project`、`--suite`、`--layer`、`--tag`、`--skip-tag` 选择要运行的部分。

用例默认逐个执行；`--jobs N` 同时执行最多 N 个用例，输出顺序与退出码不变。

用 `observe:` 声明观察者：每个步骤前后只读采集其他层的证据（内置 `log.file` 报告步骤期间日志文件新增的行），结果并入步骤结果的 `observed.<名字>`，可用现有 `expect` 断言并写入失败包。详见[观察者](docs/guide.md#observers)。

`db.query` 用一条只读语句把数据读回来：接口说成功时，用例还可以直接确认库里到底写了什么。SQLite 与 PostgreSQL 都支持，`INSERT`、`UPDATE`、`DELETE`、DDL 和一次多条语句一律被拒绝。详见[数据库查询](docs/guide.md#dbquery)。

## 给编程 Agent 用

`da` 的设计目标是由 Agent 驱动，不需要人去看终端：

| 需要 | `da` 提供 |
| --- | --- |
| 结论 | 退出码：`0` 通过、`1` 失败、`2` 用法错误、`3` 用例无效、`4` 环境错误、`5` 超时 |
| 细节 | `da --output json run …`：一个 JSON 对象，包含每个步骤的结果和每条断言 |
| 运行后的证据 | 每个失败用例一个失败包：`case.yaml`、`report.json`、`meta.json`（最后写入） |
| 每个用例的证据 | `da run --record evidence/` 记录通过、失败与出错的用例；`da report evidence/` 渲染成一个离线 HTML 文件 |
| 外部输入 | 用 `--var name=value` 传入地址、令牌和路径 |
| 不执行就检查用例 | `da lint cases/`：与 `da run` 相同的校验，一次报出所有文件的所有问题，不执行任何步骤 |
| 按改动文件选用例 | 用例和 `da.yaml` 项目可声明 `covers:` 路径通配符；`da list`、`da lint`、`da run` 支持 `--changed-file <PATH>` / `--changed-files-from <FILE\|->`；`da list --output json` 不执行也不 lint 步骤，并给出每个用例的 `matched_by` |
| 交互式探测与用例导出 | `da session start \| step \| snapshot \| select-ref \| locate \| judge \| extract \| act \| export \| stop`：跨命令保持会话状态，按需调用内置 `--model`（支持 `--reasoning-effort`）或外置 `--model-hook`，导出无模型依赖的确定性 YAML 用例 |
| 宿主没有 shell | `da mcp`：把同一套会话协议通过标准输入输出暴露为 MCP 工具（默认 6 个，启用 `--model` / `DA_MODEL` 或 `--model-hook` 时为 11 个），参数不合法时直接返回该步骤的 JSON Schema |
| 机器可读的用例格式 | `da schema`：包含所有已注册步骤的 JSON Schema，编辑器也能直接使用 |
| Agent 技能文件 | [skills/do-anything/SKILL.md](skills/do-anything/SKILL.md)：供编程 Agent 加载的精简操作指南（探索、导出、重放与读取失败包） |

完整说明见[使用指南](docs/guide.md)：[用例格式](docs/guide.md#case-files)、[输出](docs/guide.md#output)、[失败包](docs/guide.md#failure-bundles)、[用例检查](docs/guide.md#linting)、[Schema](docs/guide.md#schema)、[退出码](docs/guide.md#exit-codes)。使用指南目前只有英文版。

## GitHub Actions 集成

直接使用仓库根目录的组合 Action（`action.yml`）即可自动下载并按 `SHA256SUMS` 校验安装 `da`（支持 Runner 工具缓存）、运行 YAML 用例、生成离线 `report.html` 并把脱敏 Markdown 摘要写入 `$GITHUB_STEP_SUMMARY`：

```yaml
- name: Run do-anything tests
  id: da
  uses: LnYo-Cly/do-anything@v0.4.0
  with:
    paths: cases/
    jobs: 4
    retries: 1
    trace-steps: true
```

省略 `paths` 时仅安装 `da` 并加入 `PATH`（输出 `outputs.da-path`）。完整输入与输出说明见 [GitHub Actions](docs/guide.md#github-actions)。

## 文档

- [使用指南](docs/guide.md)——安装选项、用例格式、步骤、失败包、输出、退出码（英文）
- [发布说明](https://github.com/LnYo-Cly/do-anything/releases)
- [贡献指南](CONTRIBUTING.zh-CN.md)——工作流程、代码规范、依赖政策

## 参与贡献

欢迎提交 Issue 和 Pull Request。请先阅读 [CONTRIBUTING.zh-CN.md](CONTRIBUTING.zh-CN.md)（[English](CONTRIBUTING.md)），其中说明了提交与 PR 格式、项目结构以及如何选择新依赖。本地构建与测试：

```sh
cargo build
cargo test
```

## 许可证

[MIT](LICENSE)

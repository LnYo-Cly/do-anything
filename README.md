<div align="center">

# do-anything

**One binary to test anything — built for coding agents and the people who work with them.**

Write a test as YAML, run it with `da`, get a clear verdict, a precise exit code and machine-readable evidence.

[![CI](https://github.com/LnYo-Cly/do-anything/actions/workflows/ci.yml/badge.svg)](https://github.com/LnYo-Cly/do-anything/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/do-anything.svg)](https://crates.io/crates/do-anything)
[![Release](https://img.shields.io/github/v/release/LnYo-Cly/do-anything?sort=semver)](https://github.com/LnYo-Cly/do-anything/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](https://www.rust-lang.org)
![Platforms](https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-lightgrey.svg)

**English** · [简体中文](README.zh-CN.md)

[Install](#install) · [Quick start](#quick-start) · [Guide](docs/guide.md) · [Contributing](CONTRIBUTING.md)

</div>

---

## Why `da`?

- **One small static binary.** No runtime, no package manager, no browser download. Linux, macOS and Windows on x86_64 and Arm64.
- **Made for agents.** Every run can be one JSON object, every outcome has its own exit code, and every failure leaves a bundle on disk that an agent can read after the terminal output is gone.
- **Declarative cases.** Steps, assertions and variables in plain YAML that people can review and agents can write. Invalid cases are rejected before anything runs, with line and column.
- **Cross-layer by design.** Actions start where a user or client starts them (an API, a command, later a UI); results are asserted with JSONPath on any step's output.
- **Pluggable.** Built-in steps register through the same registry that external drivers will use. The core knows nothing about HTTP or processes.
- **Tests itself.** The project's own self-test suite is written in `da` and runs on every platform in CI.

## Install

**Linux and macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/LnYo-Cly/do-anything/main/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://raw.githubusercontent.com/LnYo-Cly/do-anything/main/install.ps1 | iex
```

The scripts pick the right build for your system and CPU, verify it against `SHA256SUMS`, and need no administrator rights. Mirror, version pinning and other options are in the [installation guide](docs/guide.md#installation); archives are also on the [Releases](https://github.com/LnYo-Cly/do-anything/releases) page.

**Cargo (crates.io, Rust 1.89+)**

```sh
cargo install do-anything --locked
# Include optional Android and desktop drivers:
# cargo install do-anything --locked --features android,desktop
```

The crate name is `do-anything`; it installs the `da` command.

## Quick start

Create `cases/smoke.yaml`:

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

and `cases/git.yaml`, which checks a command-line program:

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

Run them:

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

The failed case says which assertion failed and what the real value was, and its evidence is in `.da/failures/…`. Add `--output json` for a single JSON object instead of text.

To keep evidence for passing cases too and turn the whole run into one file a person can read, record it and render the report:

```sh
da run cases/ --record evidence/
da report evidence/                 # writes evidence/report.html
```

The HTML is self-contained and works offline. `--shareable` leaves every screenshot out, and `-o <file.html>` chooses another output path. See [run records and HTML reports](docs/guide.md#run-records-and-html-reports).

A case talks to a program or service that is already running: `da` never starts, restarts or stops it. [The service under test](docs/guide.md#the-service-under-test) shows the start–run–stop pattern, and [capturing JSON on Windows](docs/guide.md#capturing-json-on-windows) how to save the output without the shell re-encoding it.

## What you can test today

| Step | Tests | Result you assert on |
| --- | --- | --- |
| `http.request` | HTTP and HTTPS APIs | `status`, `headers`, `body` (parsed when JSON) |
| `cli.run` | Command-line programs, run without a shell | `exit_code`, `stdout`, `stderr`, `json` |
| `db.query` | Data an earlier step wrote, read back through SQLite, PostgreSQL, or opt-in MySQL (`--features mysql`) | `columns`, `rows`, `row_count`, `truncated` |
| `redis.command` | Read-only Redis / Valkey state checks behind a strict command allowlist (opt-in with `--features redis`) | `command`, `type`, `value` |
| `browser.*` | Web pages in headless Chrome (enabled by default): open, click, type, upload, press, wait, read, screenshot, switch tabs | `url`, `title`, `text`, `value` (`testid`, `role`, `text`, `css`, `xpath` with `within`/`nth`, strict unique match, and actionability checks) |
| `android.*` | Android devices over `adb` (opt-in with `--features android`): list devices, launch/stop/clear apps, port forward/reverse with automatic cleanup, tap, long-press, swipe, press, type, password-masked screenshots, dump/read/wait on the UI tree (`text`, `contains`, `resource_id`, `content_desc`, `class`, `nth`), per-device exclusive lock under `--jobs`, plus interactive `da session` (`snapshot`, `locate`, `act`, `extract`, deterministic YAML `export`) | `devices`, `package`, `component`, `stopped`, `cleared`, `direction`, `active`, `count`, `nodes`, `target`, `center`, `from`/`to`, `keycode`, `waited_ms`, `path`, `masked_regions`, `characters` |
| `ios.*` / `harmony.*` | Reference external `--plugin` mobile drivers (iOS via WebDriverAgent, HarmonyOS via `hdc` + `uitest`) following the shared mobile contract in [docs/mobile-plugins.md](docs/mobile-plugins.md) without bloating the default `da` binary | Same locator, replay, `da report` focus overlay, and `da session` (`snapshot`/`locate`/`act`/`extract`/`export`) workflow as `android.*` |
| `desktop.*` | Native desktop GUI apps on Windows (UI Automation), Linux (AT-SPI2 + X11), and macOS (`AXUIElement`) (opt-in with `--features desktop`): launch, attach, click, type, press shortcuts, wait, read controls, capture input-masked screenshots | `pid`, `hwnd`, `title`, `window`, `name`, `value`, `role`, `automation_id`, `bounds`, `enabled`, `path`; interactive `da session` exports deterministic YAML and masks `Edit`/password inputs in failure screenshots |

Assertions: `equals`, `not_equals`, `contains`, `exists`, `gt`, `gte`, `lt`, `lte`, `length`, `matches`, `any_matches`, and `all_match` on any [JSONPath](https://www.rfc-editor.org/rfc/rfc9535.html). Variables: `vars`, `save`, `--var name=value` and `--vars-file`, referenced as `${name}`; `${env:NAME}` reads the environment and its value is redacted from output and bundles.

### Embedded Rust SDK

You can also embed `do-anything` directly inside Rust `#[test]` suites via `do_anything::sdk` (`Da`, `CaseBuilder`, `StepBuilder`, typed driver builders, and RAII `LiveSession` over `da session`), generating the same failure bundles and offline HTML reports without spawning the CLI. See [Embedded Rust SDK](docs/guide.md#embedded-rust-sdk).

Classify a case with `project`, `suite`, `layer` and `tags`, then run only what you need with `--project`, `--suite`, `--layer`, `--tag` and `--skip-tag`.

Cases run one after another by default; `--jobs N` runs up to N of them at the same time and still reports them in the same order, with the same exit code.

An `observe:` block watches another layer with a read-only observer: the built-in `log.file` reports the log lines a step added, the value appears in the step result as `observed.<name>`, and an ordinary `expect` entry asserts on it and gets it into the failure bundle. See [observers](docs/guide.md#observers).

`db.query` reads the data back with one read-only statement, so a case can confirm what an API call actually stored: SQLite and PostgreSQL are supported, and `INSERT`, `UPDATE`, `DELETE`, DDL and more than one statement are always refused. See [database queries](docs/guide.md#dbquery).

## For coding agents

`da` is meant to be driven by an agent without a human reading the terminal:

| Need | What `da` gives |
| --- | --- |
| A verdict | Exit code `0` passed, `1` failed, `2` usage, `3` invalid case, `4` environment, `5` timeout |
| Details | `da --output json run …`: one JSON object with every step result and assertion |
| Evidence after the run | A failure bundle per failed case: `case.yaml`, `report.json`, `meta.json` (written last) |
| Evidence for every case | `da run --record evidence/` records passed, failed and errored cases; `da report evidence/` renders one offline HTML file |
| Inputs from outside | `--var name=value` for URLs, tokens and paths |
| Check a case without running it | `da lint cases/`: the same validation as `da run`, every problem in every file, no step executed |
| Select cases for a changed diff | `covers:` globs on cases and `da.yaml` projects, plus `--changed-file <PATH>` / `--changed-files-from <FILE\|->` on `da list`, `da lint` and `da run`; `da list --output json` reports each case's `matched_by` without executing or linting steps |
| Exploratory driving & export | `da session start \| step \| snapshot \| select-ref \| locate \| judge \| extract \| act \| export \| stop`: keep one session, optionally call built-in `--model` (with `--reasoning-effort`) or `--model-hook`, and export a deterministic, model-free YAML case |
| A host with no shell | `da mcp`: the same session protocol over stdio (6 base tools, or 11 with `--model` / `DA_MODEL` / `--model-hook`), returning a step's JSON Schema when arguments are wrong |
| The case format, machine-readable | `da schema`: a JSON Schema with every registered step, also usable by editors |
| Agent skill | [skills/do-anything/SKILL.md](skills/do-anything/SKILL.md): concise instructions for coding agents to explore, export, replay and inspect failure bundles |

Everything is in the [guide](docs/guide.md): [case format](docs/guide.md#case-files), [output](docs/guide.md#output), [failure bundles](docs/guide.md#failure-bundles), [linting](docs/guide.md#linting), [schema](docs/guide.md#schema), [exit codes](docs/guide.md#exit-codes).

## GitHub Actions

Use the root composite action (`action.yml`) to install `da` (verified via `SHA256SUMS` with runner tool caching), execute YAML cases, render an offline `report.html`, and publish a redacted Markdown summary to `$GITHUB_STEP_SUMMARY`:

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

Leave `paths` empty for setup-only mode (adds `da` to `PATH` and exposes `outputs.da-path`). See [GitHub Actions](docs/guide.md#github-actions) for every input and output.

## Documentation

- [Guide](docs/guide.md) — installation options, case format, steps, failure bundles, output, exit codes
- [Release notes](https://github.com/LnYo-Cly/do-anything/releases)
- [Contributing](CONTRIBUTING.md) — workflow, code rules, dependency policy

## Contributing

Issues and pull requests are welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md) ([简体中文](CONTRIBUTING.zh-CN.md)) first: it covers the commit and pull request format, project structure and how new dependencies are chosen. To build and test locally:

```sh
cargo build
cargo test
```

## License

[MIT](LICENSE)

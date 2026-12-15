# OSWorld Hybrid OS Harness — Three-Phase Engineering Roadmap

Decision: `dec_4D48873489ACB1301085F709D1`.
Work root: `task_6fd0cf4515ac04a2924ded270f`.

## Overview

Modern OS benchmarks—**OSWorld-Verified** (369 real Ubuntu desktop tasks) and **OSWorld 2.1** (108 long-horizon tasks averaging ~318 tool calls)—are dominated by **Hybrid Execution + Verification Harnesses** that combine deterministic CLI/Shell operations, Chrome DevTools Protocol (CDP) DOM automation, accessibility-tree + local OCR desktop automation, and bounded visual grounding.

`do-anything` (`da`) already ships several asymmetric advantages for this setting: a single static Rust binary, Linux AT-SPI2 + X11 desktop automation, Chrome CDP `connect: "auto"`, zero-token local template/OCR locators, interactive `da session` / `da mcp` servers, and self-contained offline HTML reports (`da report`) with URL hash deep links. However, six concrete gaps previously limited OSWorld competitiveness:

1. `desktop.*` was single-window bound and lacked scroll, drag, hover, clipboard, multi-window enumeration/focus, and full-screen attach primitives.
2. Linux X11 input/capture queried `GetKeyboardMapping` + `conn.sync()` per character and reconnected X11 per operation.
3. `act_available_actions` mutually excluded `browser.*` and `desktop.*`, and `MAX_ACT_MAX_STEPS` capped autonomous loops at 50 steps.
4. Default `mask_inputs = true` masked editors inside credential-free benchmark sandboxes, with no explicit opt-in unmasked mode.
5. Long-horizon trajectories lacked pinned constraints, sliding-window history compaction, a deterministic verify-before-done gate, action chunking, and coarse-to-fine ROI zoom grounding.
6. No opt-in stateful `shell.*` driver or OSWorld evaluation adapter + failure attribution flywheel existed.

This roadmap closes all six gaps across **three phases delivered by four parallel, disjoint engineering streams**, while strictly preserving `do-anything`'s core invariants:

- Strict domain neutrality in `src/core/` (enforced by `tests/architecture.rs`).
- `#![forbid(unsafe_code)]`, `clippy::print_stdout = "deny"`, `clippy::print_stderr = "deny"`, and zero `unwrap`/`expect`/`panic!` on production paths.
- Zero-token, deterministic `da run` by default; AI execution remains strictly opt-in.
- Zero new third-party Cargo crates (`Cargo.lock` unchanged) and stdlib-only Python 3 in `benchmarks/osworld/`.
- `cli.run` retains its shell-free security guarantee; stateful shell execution is an explicit opt-in Cargo feature (`--features shell`).
- Input masking (`mask_inputs = true`) remains the default everywhere; unmasked capture is an explicit sandbox opt-in.
- Uniform `Secrets` redaction across clipboard payloads, shell commands/env/output, session logs, MCP responses, and reports.

---

## Architecture Boundaries & Four-Stream Decomposition

Each stream owns a disjoint write surface so work proceeds in parallel and integrates cleanly through `Registry` and session/MCP contracts without modifying `src/core/`:

| Stream | Harness Task | Owned Paths | Responsibility |
| --- | --- | --- | --- |
| Stream 1 (`desktop-primitives`) | `task_cc5d2c599f4d9861fccec4c232` | `src/drivers/desktop/**`, `tests/desktop*.rs` | P0 desktop primitives, full-screen attach, opt-in unmasked capture, Linux X11 keymap cache & persistent connection |
| Stream 2 (`hybrid-session`) | `task_41180df3e9b03dd099eb9efb68` | `src/session/**`, `src/mcp/**`, `src/main.rs` (session/act flags), `tests/session*.rs`, `tests/mcp*.rs` | P1/P2 hybrid multi-driver `act`, step cap 500, pinned constraints, compaction, verify-before-done gate, action chunking, ROI zoom-in |
| Stream 3 (`shell-driver`) | `task_8e5447efaff22dd5e412440581` | `src/drivers/shell.rs`, `src/drivers/mod.rs` (feature-gated wire), `Cargo.toml` (`shell` feature), `tests/shell.rs` | P1 opt-in stateful `shell.exec` / `shell.reset` driver with process-tree timeout cleanup and secret redaction |
| Stream 4 (`osworld-harness`) | `task_9794247a0cdb9dd475d79b1d8d` | `benchmarks/osworld/**`, `docs/plans/2026-12-15-osworld-hybrid-roadmap.md` | P2 OSWorld / OSWorld 2.1 adapter, deterministic hybrid routing, app skill playbooks, failure attribution flywheel, roadmap spec |

---

## Phase 0 (P0) — Desktop Primitives & Linux X11 Full-Screen Performance

### New `desktop.*` Steps (Stream 1)

Seven primitives align `desktop.*` ergonomics with `browser.*`:

| Step | Input Contract | Output / Notes |
| --- | --- | --- |
| `desktop.scroll` | `{ delta_x?: f64, delta_y?: f64, at?, <locator>?\|image?\|ocr?\|ref?, timeout_ms? }` | Returns `{ scrolled: true, delta_x, delta_y, at, window, viewport }`; Linux XTEST buttons 4/5/6/7; Windows `SendInput` wheel; macOS/unsupported clean implementation |
| `desktop.drag` | `{ from: <point\|locator\|image\|ocr\|ref>, to: <point\|locator\|image\|ocr\|ref>, button?: "left"\|"right"\|"middle" (default "left"), steps?: u32 (1..=200, default 10), duration_ms?: u64 (0..=30000, default 200), timeout_ms? }` | Returns `{ dragged: true, button, steps, duration_ms, from, to, window, viewport }` for GIMP selections, sliders, file DnD, window resizing |
| `desktop.hover` | `{ at?, <locator>?\|image?\|ocr?\|ref?, timeout_ms? }` | Returns `{ hovered: true, at, window, viewport }` for tooltips, hover menus, and canvas inspection |
| `desktop.set_clipboard` | `{ text: string, timeout_ms? }` | Returns `{ set: true, characters }`; arg redactor masks `text` via `Secrets` (preserving `${env:...}`/`${var}`); Linux X11/`xclip`/`xsel`, safe Windows without `unsafe`, macOS `pbcopy` |
| `desktop.read_clipboard` | `{ timeout_ms? }` | Read-only / retryable; returns `{ text }` (redacted when tracked as secret) |
| `desktop.list_windows` | `{ title_contains?, executable?, limit?: usize (min 1, default 50) }` | Read-only / retryable; returns `{ count, windows: [{ pid, hwnd, title, executable?, bounds: { x, y, width, height }, active? }] }` |
| `desktop.focus_window` | `{ pid?, hwnd?, title_contains?, executable?, timeout_ms? }` | Returns `{ focused: true, pid, hwnd, title, bounds, window, viewport, screen }`; switches active target window on live `DesktopSession` |

### Extensions to Existing `desktop.*` Steps

- **`desktop.attach`**: adds optional `screen: bool` (default `false`, mutually exclusive with `pid`/`executable`/`title_contains`) for full-screen root capture and multi-window desktop workflows, plus optional `mask_inputs: bool` (default `true`), returning `{ pid, hwnd, title, window, viewport, bounds?, screen, mask_inputs, owned: false, local_only: true }`.
- **`desktop.click`**: adds `"triple"` to `ClickButton` (`left|right|double|triple`) and optional `modifiers: ["ctrl" | "shift" | "alt" | "meta"]` (echoed back when non-empty).
- **Opt-in unmasked capture**: preserves default `mask_inputs: true` everywhere while exposing explicit `mask_inputs: false` on `desktop.attach`, `desktop.screenshot`, and `DesktopSession` (`mask_inputs()`, `set_mask_inputs(bool)`, `viewport_capture(bool)`) for credential-free benchmark sandboxes.

### Linux X11 Performance Optimizations (`src/drivers/desktop/linux.rs`)

- **Cached X11 keymap**: load keyboard mapping once per connection and reuse across `x11_type_string`, batching XTEST key events instead of invoking `GetKeyboardMapping` + `conn.sync()` per character.
- **Persistent X11 connection**: retain a persistent `RustConnection` on `DesktopBackend` with automatic reconnect on socket drop instead of reconnecting on every frame capture, click, or chord.
- **Root-screen & EWMH enumeration**: capture root screen directly in `screen: true` mode and enumerate/focus top-level windows via `_NET_CLIENT_LIST` / `_NET_ACTIVE_WINDOW` alongside AT-SPI2.

---

## Phase 1 (P1) — Hybrid Session Engine, Stateful Shell, Compaction & Verify-Before-Done

### Opt-In Stateful Shell Driver (`shell.*`, Stream 3)

- **Feature gate**: `shell` is an opt-in Cargo feature in `Cargo.toml` reusing existing optional crates (`schemars`, `wait-timeout`, `process-wrap`) and is **excluded from `default` features**. `cli.run` remains completely untouched and shell-free.
- **`shell.exec`**:
  - Input (`deny_unknown_fields`): `{ command: string (minLength 1), cwd?: string, env?: map<string,string>, stdin?: string, timeout_ms?: u64 (min 1, default 30000), max_output_bytes?: usize (min 1, default 65536), shell?: string (minLength 1) }`.
  - Output: `{ exit_code: i32|null, stdout: string, stderr: string, cwd: string, truncated: bool, duration_ms: u64 }`.
  - Behavior: persists working directory (`cwd`) and exported environment variables across sequential calls (including `da session` detach/reattach), with per-call `cwd`/`env` acting as non-clobbering overrides unless mutated by the command; runs via `bash -c` / `/bin/sh -c` on Unix and `pwsh`/`powershell`/`cmd` on Windows; kills the full child process tree on timeout via `process-wrap`; bounds output size to prevent OOM; applies `Secrets` redaction to commands, env, and outputs.
- **`shell.reset`**:
  - Input (`deny_unknown_fields`): `{}`.
  - Output: `{ reset: true, cwd: string }`.
  - Behavior: resets persisted session `cwd` and environment overrides to initial defaults.

### Hybrid Multi-Driver Session Mode (Stream 2)

- **Unified action exposure**: when `hybrid: true` (`--hybrid` on `da session act` or `hybrid: true` on MCP `act`), `act_available_actions` exposes all registered automation drivers simultaneously (`desktop.*`, `browser.*`, `cli.run`, `proc.*`, `shell.*`, `db.query`, `http.request`, etc.) instead of mutually excluding `browser.*` and `desktop.*`. Legacy single-driver isolation remains unchanged when `hybrid: false`.
- **Hybrid system prompt**: `build_act_step_system_prompt` selects a dedicated concise hybrid prompt encoding the routing hierarchy:
  1. `shell.exec` / `cli.run` for file operations, config edits, batch transformations, scripts, and deterministic verification.
  2. `browser.*` (Chrome CDP on port `9222` via `connect: "auto"`) for web tasks.
  3. `desktop.*` (AT-SPI2 / OCR / keyboard shortcuts) for native GUI applications.
  4. Visual grounding (`locate` / `desktop.click` / `desktop.drag`) + ROI zoom-in for custom canvases and dense toolbars.

### Long-Horizon OSWorld 2.1 Controls (Stream 2)

- **Step budget**: `MAX_ACT_MAX_STEPS` increases from `50` to `500` (keeping `DEFAULT_ACT_MAX_STEPS = 8` so existing CLI callers are unaffected).
- **Pinned constraints**: repeatable `--constraint <TEXT>` (MCP `constraints: string[]`) is injected verbatim into every `act_step` turn so hard output requirements (exact file paths, formats, sheet names, strings) never drop out during 100+ step runs.
- **Sliding-window history compaction**: once `history.len()` exceeds the compaction threshold (20 steps), `compact_history` folds older steps into a compact structured summary (`compacted_summary`, `compacted_steps_count`) while keeping the recent execution window (last 12 steps) verbatim.

### Verify-Before-Done Gate & Opt-In Unmasked Sandbox Flag (Stream 2)

- **`--verify-before-done` (`verify_before_done: bool`, default `false`)**:
  - When the model returns `status: "done"`, the session engine checks whether at least one deterministic read-only verification step (`cli.run`, `shell.exec`, `db.query`, `desktop.read`, `browser.read`, `http.request`, `desktop.read_clipboard`, `browser.read_clipboard`) ran after the most recent mutating action.
  - If not, the gate rejects the premature `done` (bounded to at most 1 interception by default so it cannot infinite-loop), appends an explicit verification prompt to `history`, sets `verification_gate_triggered: true` in telemetry, and resumes the loop so the agent verifies persisted disk/application state before confirming `done`.
- **`--allow-unmasked` (`allow_unmasked: bool`, default `false`)**:
  - Explicit sandbox-only opt-in plumbed through `ActRequest` / MCP `act` to permit unmasked captures in benchmark VMs while keeping masking strictly enabled by default in CI and production.

---

## Phase 2 (P2) — Action Chunking, ROI Zoom-In Grounding & OSWorld Attribution Flywheel

### Bounded Action Chunking with Early-Stop (Stream 2)

- **Schema**: `ActStepOutcome` remains 100% backward compatible with legacy single `action`, while accepting an optional `actions: ActAction[]` (bounded to `1..=5` actions per model turn; mutually exclusive with `action`).
- **Execution & early-stop circuit breaker**: actions execute sequentially within one turn, recording every executed step in `steps.jsonl`. Execution halts immediately if any action errors or triggers an unexpected modal/window/origin error, reporting `chunk_stopped_at` and `chunk_remaining_skipped` into `history` so the model re-plans on fresh state.

### Two-Stage ROI Zoom-In Grounding (Stream 2)

- **`--roi-zoom` (`roi_zoom: bool`, default `false`)**: when a visual `locate`/`act` prediction returns a coarse bounding box smaller than the fine-detail threshold (for example, toolbar icons `< 20px` in GIMP or LibreOffice) or requests refinement, the engine crops the full-resolution viewport PNG around the ROI with padding, runs one bounded refinement inference pass, and maps the refined local `(x, y)` back into full-viewport coordinates.

### OSWorld Benchmark Adapter & Failure Attribution Flywheel (`benchmarks/osworld/`, Stream 4)

A zero-dependency stdlib Python 3 package connects OSWorld-Verified and OSWorld 2.1 directly to `da`:

- **`transport.py`**: pluggable stdio JSON-RPC 2.0 `DaMcpClient` (supporting both newline-delimited and `Content-Length` framing with cross-platform timeouts and `structuredContent` decoding) and CLI `DaSessionClient` (`da --output json session ...`), paired with deterministic in-memory mocks for offline CI.
- **`routing.py`**:
  - Deterministic four-tier **Hybrid Routing Policy** (`shell` -> `browser_cdp` -> `desktop_semantic` -> `desktop_visual_zoom`).
  - **App Playbooks & Read-Only Verification Recipes** for OSWorld's highest-frequency applications: LibreOffice Calc, LibreOffice Writer, LibreOffice Impress, GIMP, VS Code, Chrome (CDP `9222`), Thunderbird, and Ubuntu Files.
  - **Constraint Extractor** parsing hard file paths, filenames, formats, exact quoted strings, and save/overwrite requirements into `constraints` for `--constraint`.
- **`agent.py`**: `DoAnythingHybridAgent` implementing OSWorld's standard `reset()` / `predict(instruction, obs) -> (response, actions)` interface in both single-call autonomous mode and step-sliced mode, exporting per-task `steps.jsonl`, `report.json`, `osworld_trace.json`, and `meta.json` directly readable by `da report`.
- **`attribution.py`**: library + CLI parsing OSWorld evaluation outputs and `da` trajectories to classify every failed task into one of eight canonical buckets (`grounding_miss`, `missing_primitive`, `atspi_blind`, `silent_save_failure`, `planning_drift`, `timeout_budget`, `grader_mismatch`, `environment_error`), computing pass rate, median/p95 steps, hybrid tool mix (`shell` vs `browser` vs `desktop`), and emitting JSON + Markdown reports with clickable `da report` HTML deep links (`report.html#case=<slug>&step=last-error`).

---

## Cross-Stream Interface Contract Matrix

| Layer | CLI / Step / Tool Name | Key Fields / Flags | Produced By | Consumed By |
| --- | --- | --- | --- | --- |
| Desktop primitives | `desktop.attach`, `desktop.click`, `desktop.scroll`, `desktop.drag`, `desktop.hover`, `desktop.set_clipboard`, `desktop.read_clipboard`, `desktop.list_windows`, `desktop.focus_window`, `desktop.screenshot` | `screen`, `button: "triple"`, `modifiers`, `mask_inputs`, `from`/`to`, `delta_x`/`delta_y`, `pid`/`hwnd`/`title_contains` | Stream 1 | Streams 2, 4 |
| Stateful shell | `shell.exec`, `shell.reset` | `command`, `cwd`, `env`, `stdin`, `timeout_ms`, `max_output_bytes`, `shell` -> `exit_code`, `stdout`, `stderr`, `cwd`, `truncated`, `duration_ms` | Stream 3 | Streams 2, 4 |
| Session CLI | `da --output json session act <id>` | `--goal`, `--max-steps` (`1..=500`), `--hybrid`, `--constraint` (repeatable), `--verify-before-done`, `--allow-unmasked`, `--roi-zoom`, `--screenshot`, `--som`, `--coord-mode`, `--evidence` | Stream 2 | Stream 4 (`DaSessionClient`) |
| MCP server | `da mcp` tool `act` | `session_id`, `goal`, `max_steps`, `hybrid`, `constraints`, `verify_before_done`, `allow_unmasked`, `roi_zoom`, `screenshot`, `som`, `coord_mode`, `evidence` | Stream 2 | Stream 4 (`DaMcpClient`) |
| Report & Flywheel | `da report <dir> -o report.html` + `benchmarks/osworld/attribution.py` | `steps.jsonl`, `report.json`, `meta.json` (1-level `<domain>__<task_id>/` dirs), `#case=<slug>&step=last-error`, canonical failure buckets | Core + Stream 4 | Operators & CI |

---

## Verification & Rollout Gates

1. **Stream 1**: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo clippy --all-targets --features desktop -- -D warnings`, `cargo test --features desktop`, `cargo test --test architecture`.
2. **Stream 2**: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `cargo test --test architecture`.
3. **Stream 3**: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo clippy --all-targets --features shell -- -D warnings`, `cargo test --no-default-features`, `cargo test --features shell`, `cargo test --test architecture`.
4. **Stream 4**: `python -m unittest discover -s benchmarks/osworld/tests -v`, `git diff --check`.
5. **End-to-end OSWorld Flywheel**: build static Linux binary `cargo build --release --features desktop,shell`, inject into OSWorld Ubuntu VM, run `DoAnythingHybridAgent` on OSWorld-Verified / OSWorld 2.1 subsets, render `da report`, and iterate on the top failure bucket reported by `benchmarks/osworld/attribution.py`.

---

## 中文摘要

本路线图对应决策 `dec_4D48873489ACB1301085F709D1` 与根任务 `task_6fd0cf4515ac04a2924ded270f`，旨在将 `do-anything`（`da`）升级为面向 **OSWorld-Verified（369 任务）** 与 **OSWorld 2.1（108 长程任务）** 的混合操作系统执行与验证基座（Hybrid OS Harness），同时 100% 保留 `src/core/` 领域中立、`#![forbid(unsafe_code)]`、默认零 token 确定性执行、`Secrets` 全链路脱敏、默认 `mask_inputs = true`、`cli.run` 无 shell 安全契约以及零新增第三方依赖等核心不变量。

三阶段架构通过 4 个零交集写表面并行交付：

- **P0 桌面原语与 Linux X11 性能（Stream 1）**：补齐 `desktop.{scroll, drag, hover, set_clipboard, read_clipboard, list_windows, focus_window}` 与全屏 `desktop.attach { screen: true }`、`triple` 点击及修饰键组合，提供沙箱显式 `mask_inputs: false` 开关，并在 Linux 后端实现 X11 键位映射缓存与持久化 `RustConnection` 连接复用。
- **P1 混合会话引擎与有状态 Shell 驱动（Stream 2 & 3）**：新增显式 opt-in 的 `--features shell` 驱动（`shell.exec` / `shell.reset`，会话级持久化 `cwd`/环境变量、进程树超时清理与输出截断）；在 `da session act` / `da mcp` 中解锁 `--hybrid` 多驱动协同，将步数上限提升至 500，引入 `--constraint` 强约束钉住、超长历史滑动窗口压缩、`--verify-before-done` 终态确定性自检闸门与 `--allow-unmasked` 沙箱开关。
- **P2 动作分块、ROI 局部放大与归因飞轮（Stream 2 & 4）**：支持单轮最多 5 步的受控 Action Chunking 及早停熔断器、`--roi-zoom` 二阶段粗到精坐标细化；交付零第三方依赖的 `benchmarks/osworld/` Python 适配层（JSON-RPC/CLI 传输、`shell -> browser_cdp -> desktop_semantic -> desktop_visual_zoom` 四层路由、高频应用 Playbook 与只读核验配方、`DoAnythingHybridAgent`）及失败归因分析器（8 类规范失败桶 + `da report` HTML 深链 `#case=<slug>&step=last-error`），形成可持续提分的评测闭环。

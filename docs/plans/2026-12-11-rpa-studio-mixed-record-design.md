# RPA Studio Workbench & Unified Browser + Desktop Mixed Recording Roadmap

Decision: `dec_55174615412FF27D5333437BD8` (`in_effect`).

## Overview

Phases 1–4 (`dec_75947F89AB607506089DE27A92`, PRs `#168`–`#171`) delivered the complete underlying RPA execution engine in `do-anything`: multi-context / incognito browsers, cross-context recording with variable extraction and network capture, PII-safe data-driven batch execution with checkpoint resume, and standalone tiered AI flow optimization (`da optimize`).

However, real-world daily usability still suffers from three interaction gaps:

1. **High CLI startup friction**: Operators must assemble long `--context <name>=<spec>` strings, quote pipes in PowerShell, manually start browsers with `--remote-debugging-port`, remember invisible hotkeys (`Alt+Shift+E`, `Alt+Shift+U`), and switch back to the terminal to press `Enter`.
2. **Fragmented workflow loop**: Recording (`da record`), editing/binding CSV columns, reviewing AI diffs (`da optimize`), and monitoring batch runs/resumes (`da run --data --checkpoint --resume`) are split across separate commands and raw YAML files.
3. **No real point-and-click desktop or mixed recording**: `src/record/desktop.rs` is currently a line-oriented terminal REPL (`snap`, `click`, `type`) and `da record` forbids combining browser and desktop sources in one recording session, preventing seamless capture of workflows spanning browsers plus third-party Windows apps (WeChat, VS Code, Electron clients, custom native apps).

This roadmap delivers four sequential, independently shippable phases (`CH1`–`CH4`) that close all three gaps while strictly preserving every repository invariant:

- Strict domain neutrality in `src/core/` (`tests/architecture.rs`).
- `#![forbid(unsafe_code)]`, `clippy::print_stdout = "deny"`, `clippy::print_stderr = "deny"`, and zero production `unwrap`/`expect`/`panic!`.
- Zero new third-party crate dependencies and zero Node/SPA frontend build toolchains (single-file embedded UI alongside Rust loopback server, matching `src/playground.rs`).
- Standard `da` YAML files as the single source of truth (100% interoperable between `da studio` and CLI `da run` / `da lint` / `da optimize`).
- Default zero-token deterministic execution during `da run` and uniform `Secrets` redaction across HTTP/WS responses, recordings, checkpoints, and AI optimization prompts.
- Clean `--no-default-features` and cross-platform (Linux, macOS, Windows) CI compatibility.

---

## Architecture & Layering

```text
[Mixed Recording Layer]                 [Loopback Studio Layer]                [Zero-Token Core Engine]
src/record/browser.rs (Shadow HUD) ──┐
                                     ├─▶ src/studio/ (HTTP + WS + HTML) ──▶ src/core/case.rs   (YAML parse/lint)
src/record/desktop_live.rs (Win)  ──┤     ├── Single-active state machine ──▶ src/core/data.rs   (CSV/PII preview)
src/record/mixed.rs (Timeline)    ──┘     ├── Step-card <-> YAML editor   ──▶ src/optimize.rs    (Tier 1/2 diff)
                                          └── EventBus WS progress relay  ──▶ src/core/runner.rs (0-token batch)
```

- `src/studio/` lives alongside `src/playground.rs` behind `#[cfg(feature = "live-preview")]`, leaving `da playground` fully backward-compatible for single-session interactive exploration.
- `src/record/desktop_live.rs` is compiled strictly under `#[cfg(all(windows, feature = "desktop"))]` using existing workspace crates (`winsafe`, `uiautomation`, `win-screenshot`, `sysinfo`) with zero `unsafe` code; non-Windows or non-`desktop` builds provide explicit capability discovery so the UI degrades gracefully.

---

## Phase S1 — In-Browser Recording HUD & `da studio` Foundation (`CH1`)

### Problem

Browser recording requires memorizing CLI syntax and invisible hotkeys, and editing recorded steps or binding CSV columns requires hand-editing YAML.

### Design

#### 1. `da studio` Entry & Security Model (`src/studio/`)

- New CLI subcommand `da studio` (`--port`, `--workspace <DIR>`, `--file <FLOW.yaml>`, `--no-open`):
  - Binds strictly to `127.0.0.1` (ephemeral port by default).
  - Generates a 256-bit CSPRNG Bearer token (reusing `session::live_preview` auth/origin primitives), rejects non-loopback `Origin` headers with `403`, and requires constant-time token verification (`401`) on all `/api/*` and `/ws/studio` routes.
  - Auto-opens the system browser to the local workbench URL unless `--no-open` is passed.
  - Enforces a **workspace path sandbox**: all file reads/writes (`.yaml`, `.csv`, `.jsonl`, `assets/*.png`, checkpoints) resolve canonically under `--workspace` (default: current directory) and reject traversal (`..`) or out-of-workspace paths.
  - Maintains a **single-active-session state machine** (`Idle` / `Recording` / `Optimizing` / `Running`) with graceful teardown of all owned browsers and background threads on shutdown or `Ctrl+C`.

#### 2. In-Browser Closed Shadow DOM Recording HUD (`src/record/browser.rs`)

- Inject a compact draggable floating control bar inside a Closed Shadow DOM root via the existing `addScriptToEvaluateOnNewDocument` hook across every managed browser context:
  - Displays live context badge (`● Recording · reg (incognito)`) and 4 one-click controls: **`Extract Text`**, **`Capture URL`**, **`Pause / Resume`**, and **`Stop`**.
  - Event handlers ignore all pointer/keyboard events originating inside the HUD host so HUD interactions never emit spurious YAML steps.
  - Clicking **`Extract Text`** activates hover-highlight element picking (reusing the existing picker logic) and emits `browser.read` + `save:`.
  - Pause/resume and stop actions synchronize immediately over CDP bindings to the studio backend and all sibling contexts while preserving existing `Alt+Shift+E` / `Alt+Shift+U` shortcuts.

#### 3. Visual Step-Card Editor & CSV Column Binding

- Embedded single-file UI (`src/studio/studio.html`, zero external build tools) organized into a clear 4-step workflow header (`1. Record` -> `2. Edit & Bind Data` -> `3. AI Optimize` -> `4. Batch Run`):
  - **Record setup**: visual target builder for browser contexts (`incognito`, persistent `profile`, `connect` endpoint including `auto` / Chrome Bridge, or plain URL) plus optional `--capture-network` toggle and live step feed over `/ws/studio`.
  - **Bidirectional Step Cards <-> YAML**: `GET/PUT /api/flow`, `POST /api/flow/parse`, `POST /api/flow/render`. Each card shows context/driver badge, human-readable action summary, inline value editing, delete/reorder buttons, `${env:...}` secret conversion, and live `runner::preflight` error badges. Users can switch between Cards and raw YAML at any time.
  - **CSV/JSONL preview & binding**: `POST /api/data/preview` reuses `core::data::load_dataset` + `SecretColumnPolicy` to show columns, row count, redacted sample rows, auto-flagged PII columns, one-click dropdown binding of step inputs to `${column}`, and `--row-key` / `--export-vars` selectors.

---

## Phase S2 — Workbench AI Optimize Diff Review & Live Batch Execution Dashboard (`CH2`)

### Problem

Even after recording and binding CSV data visually, operators still need CLI commands to run `da optimize`, inspect unified diffs, launch batch runs, monitor progress, and resume failed rows.

### Design

#### 1. One-Click AI Optimize Review (`POST /api/optimize`, `POST /api/optimize/apply`)

- Wraps `optimize::run_optimize` in dry-run preview mode (`dry_run: true`), automatically supplying the recorded `--network` capture file and latest `--trace` bundle when present.
- Exposes Tier 1 (safe UI optimization, default) vs Tier 2 (`--allow-api-shortcuts`, opt-in), optional `--verify` zero-token replay toggle, and model/hook selection (referencing env vars for API keys; never persisting raw API keys in YAML or disk config).
- Renders step count delta (`steps_before -> steps_after`), structured `changes` list, colorized unified diff, `required_env_vars` / `unset_env_vars` warnings, and read-only `api_shortcut_suggestions` cards.
- Updates the workspace YAML file **only** when the user explicitly clicks **Apply** (`POST /api/optimize/apply`, re-validating preflight before write).

#### 2. Live Zero-Token Batch Execution & Resume (`POST /api/run/start`, `POST /api/run/stop`, `GET /api/run/checkpoint`)

- Executes via `core::data` + `core::runner::run` (strictly zero-token by default) on a background worker thread with `EventBus` subscriber forwarding redacted `run.progress` events over `/ws/studio`:
  - Streams total/completed/passed/failed/skipped counts, active row identity (redacted/hashed for secret keys), current step status, duration, and failure bundle links.
  - Supports `--jobs`, `--retries`, `--bail`, `--checkpoint`, `--row-key`, `--export-vars`, and graceful cancellation (`POST /api/run/stop` triggering orderly teardown/finally hooks without leaving zombie browsers).
  - One-click **Resume Failed/Remaining Rows** (`resume: true`) skips rows already recorded as `passed` in the checkpoint JSONL.

---

## Phase S3 — True Windows Native Desktop Action Recording (`CH3`)

### Problem

`src/record/desktop.rs` is a terminal command REPL (`snap`, `click`, `type`) rather than a real point-and-click recorder, making it impractical to record third-party Windows apps (WeChat, VS Code, Electron, or custom desktop software).

### Design (`src/record/desktop_live.rs`, `#[cfg(all(windows, feature = "desktop"))]`)

- **Zero-`unsafe`, zero-new-crate capture loop**:
  - Dedicated background thread polling `winsafe::GetAsyncKeyState` + `winsafe::GetCursorPos` + foreground `HWND` at ~20 ms cadence (zero system-wide Win32 hook callbacks, zero mouse lag, zero AV hook risk).
  - Dedicated STA/MTA UIA worker thread (matching `src/drivers/desktop/windows.rs` safety architecture) performing `UIAutomation::element_from_point` on click capture and focused-element inspection on typing boundaries.
- **Visible window enumeration**: `EnumWindows` + `sysinfo` exposes active top-level desktop windows (`hwnd`, `pid`, `executable`, `title`) to `da studio` and CLI.
- **Global hotkeys**:
  - `F9`: pause / resume recording.
  - `F10`: stop recording cleanly.
  - `Ctrl+Shift+E`: extract text from the UIA control under the cursor and emit `desktop.read` + `save:`.
- **Locator synthesis with automatic visual/OCR fallback for custom-drawn controls**:
  - Priority order: `automation_id` -> `role + name` (with `within` container disambiguation) -> `class_name + index`.
  - When UIA returns no usable semantic control (common in WeChat custom widgets or unlabeled Electron/VS Code panes), capture a bounded crop around `(x, y)` (e.g. `96x48` PNG) via `win-screenshot` into `<flow-dir>/assets/rec-step-N.png` and emit `desktop.click { image: "assets/rec-step-N.png" }` (annotated in step cards so the user can review or switch to OCR/text).
- **Typing, shortcuts, and password protection**:
  - Standard control shortcuts (`Ctrl+C`, `Ctrl+V`, `Ctrl+S`, `Enter`, `Tab`, `Escape`, `Alt+...`) emit `desktop.press`.
  - Text entry commits on focus loss, `Enter`, or ~600 ms idle pause by reading focused control value delta.
  - **Hard password guard**: if UIA reports `IsPassword == true` or the control name matches `SecretColumnPolicy`, never read or persist plaintext; emit `${env:DESKTOP_PASSWORD_N}` and flag the step card for env var naming.
- **UIPI privilege detection**: when targeting an elevated window returns `E_ACCESSDENIED`, surface an immediate structured warning to the user rather than silently dropping clicks.

---

## Phase S4 — Unified Browser + Desktop Mixed-Timeline Recording (`CH4`)

### Problem

Real workflows frequently jump between isolated browser contexts and third-party desktop apps (WeChat, VS Code, local clients), but `da record` currently forbids combining browser and desktop sources and has no deduplication or cross-app dataflow correlation.

### Design (`src/record/mixed.rs`)

#### 1. Monotonic Unified Timeline & Anti-Double-Recording

- Both browser CDP listeners and the Windows desktop collector emit timestamped `RecordedEvent` values into a single bounded `mpsc` coordinator channel (`MixedRecorder`).
- **Strict deduplication**:
  - All managed browser context PIDs/HWNDs and the `da studio` browser window are registered in a live exclusion registry.
  - The desktop collector ignores pointer/typing events landing inside any excluded window (while keeping global `F9`/`F10` hotkeys active), ensuring browser clicks produce exactly one high-precision CDP step and desktop clicks produce exactly one native `desktop.*` step.
- **Scope filtering**:
  - Defaults to **full-desktop capture (excluding `da studio` itself)** so unexpected popups or third-party windows are never missed.
  - One-click toggle in `da studio` narrows desktop capture to an explicit whitelist of selected window processes/titles.

#### 2. Context Transitions & Cross-App Clipboard Variable Correlation

- Automatically emits `browser.switch_context` when switching between managed browser contexts and `desktop.attach { executable, title_contains }` when transitioning from browser to desktop or between distinct desktop apps.
- **Transient in-memory clipboard correlation (`Ctrl+C` -> `Ctrl+V`)**:
  - Watches clipboard sequence counter in memory during active recording only (cleared immediately on stop; never logged in plaintext; password/secret patterns redacted via `Secrets`).
  - When a value extracted via HUD / `Ctrl+Shift+E` or copied via `Ctrl+C` in one app is pasted via `Ctrl+V` or typed into another app, `MixedRecorder` automatically links source (`save: var_n`) and consumer (`${var_n}`) across browser and desktop boundaries.

---

## Verification & Quality Gates

Every phase PR (`S1`–`S4`) must pass:

- `cargo fmt --check` and LF (`crlf=0`) on all modified/added files.
- `cargo clippy --all-targets -- -D warnings` and `cargo clippy --no-default-features --all-targets -- -D warnings`.
- `cargo test --test architecture` (`src/core/` remains strictly driver- and UI-free).
- Zero production `unwrap`/`expect`/`panic!`/`println!`/`eprintln!`/`unsafe` in all modified/added code.
- Targeted unit tests + loopback HTTP/WS / mock-hook / Shadow HUD / mixed-timeline integration tests covering every new API and security boundary, plus full GitHub Actions CI matrix (Linux, macOS, Windows) and independent Harness closeout review.

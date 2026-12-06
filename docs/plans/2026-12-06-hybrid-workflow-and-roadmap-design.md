# Hybrid Workflow & Post-v0.2.5 Engineering Roadmap Design

## Roadmap Order

After releasing `do-anything v0.2.5` to GitHub Releases and crates.io (closing #39), the next four engineering phases are ordered by cross-driver leverage, empirical grounding, and public API stability:

1. **Phase 1 — Android Unicode/percent text input + cross-driver hybrid replay (`da session replay`)**
   - **PR 1A (`feat(android): support unicode and percent text input`)**: Extend `android.input_text` with `method: auto | input | clipboard | adb_keyboard` while preserving zero silent APK installation, strict argument redaction, and full backward compatibility for safe ASCII input.
   - **PR 1B (`feat(session): add parameterized yaml replay and local ai heal`)**: Add `SessionRequest::Replay`, CLI `da session replay`, and MCP tool `da_session_replay` so any driver (Web, Desktop, Android, iOS/HarmonyOS plugins) can execute a parameterized 0-token YAML skeleton inside a live session, keep handles/vars alive for local `da session act` takeover, optionally run bounded `--on-failure ai-heal`, and export updated deterministic YAML via `da session export`. `da run` remains strictly deterministic and zero-model.
2. **Phase 2 — Windows native desktop (`desktop.*` + `da session`) real-app stress test and hardening**
   - Exercise real Win32, UWP, and Electron apps through AI explore, YAML export, 0-token replay, and local takeover; fix empirically observed defects (DPI scaling, focus handoff, CJK text input, UIA depth/truncation).
3. **Phase 3 — Backend & data-layer verification expansion**
   - Add structured SQL result assertions (zero extra crates), then opt-in read-only MySQL (`mysql://`) and opt-in read-only Redis command allowlist behind dedicated Cargo features after dependency evaluation per `CONTRIBUTING.md`.
4. **Phase 4 — Embedded Rust Fluent SDK (`src/sdk.rs`)**
   - Once Phases 1–3 stabilize the core session/driver semantics, expose a thin, ergonomic Rust facade over `Registry`, `runner`, and `SessionRequest` for crates.io consumers writing in-process `#[test]` suites, targeting `v0.3.0`.

## Phase 1A Design: `android.input_text` Unicode and `%` Support

### Problem

`adb shell input text` synthesizes Android `KeyEvent` codes via `KeyCharacterMap`, which only accepts printable ASCII and interprets `%s` as a space. As a result, `android.input_text` previously rejected `%` and failed or dropped characters on CJK / Unicode input.

### Decision: Tiered, Zero-Silent-Install Strategy

Add an optional `method` argument to `android.input_text`:

- `auto` (default):
  - When `text` contains only printable ASCII without `%`, use native `adb shell input text` (identical fast path, ~30 ms, zero extra commands).
  - When `text` contains non-ASCII Unicode, `%`, `\n`, or `\t`:
    1. Probe `settings get secure default_input_method` (and, if another keyboard is active, `ime list -a -s`). If an ADBKeyboard-compatible IME (`com.android.adbkeyboard/.AdbIME` or matching `adbkeyboard`, case-insensitive) is active or installed, activate it (saving the previous IME in `AndroidSession` so it is automatically restored on case completion or `da session stop`) and dispatch via `ADB_INPUT_B64`.
    2. Otherwise probe the open-source Clipper broadcast (`am broadcast -a clipper.set --es text <quoted>`), requiring explicit receiver acknowledgment (`result=-1` or `data=`) before sending `input keyevent 279` (`KEYCODE_PASTE`) so stale clipboard contents are never pasted when no receiver exists. (AOSP Android 10–16 provides no native `cmd clipboard` shell command.)
    3. If neither receiver is installed, return an actionable error explaining how to install/enable ADBKeyboard or Clipper without ever silently installing an APK onto the device.
- `input`: Force native `adb shell input text`. Rejects non-ASCII, `%`, and control characters at validation time so misconfigured cases fail fast before touching the device.
- `adb_keyboard`: Force `am broadcast -a ADB_INPUT_B64 --es msg <base64>` (standard open-source ADBKeyboard UTF-8 Base64 protocol). Auto-enables/activates an installed ADBKeyboard IME and restores the previous IME on session close. Supports Unicode, `%`, tabs, and newlines; never silently installs an APK.
- `clipboard`: Force Clipper broadcast (`am broadcast -a clipper.set --es text <quoted>`) verified by receiver acknowledgment, followed by `input keyevent 279` (`KEYCODE_PASTE`). Supports Unicode, `%`, tabs, and newlines; refuses to paste when no receiver acknowledges the broadcast.

### Security, Redaction, and Dependencies

- **Zero new crates**: Reuse `crate::report::base64_encode` for UTF-8 Base64 encoding.
- **No secret/text leakage**: Extend `adb.rs` redaction so `android.input_text` never echoes typed text, clipboard payloads, or Base64 broadcast arguments in timeout/execution error messages (all appear as `<redacted>`).
- **Deterministic output & export**: Return `{ "characters": <count>, "method": "<resolved-method>" }` from `android.input_text`. `da session export` preserves explicit non-default `method` and emits clean Unicode text directly in YAML.

## Phase 1B Design Preview: `da session replay`

- Lives exclusively in `src/session/` and `src/mcp/`, keeping `src/core/` domain-neutral and `da run` strictly zero-model.
- Command surface: `da session replay <id> <case.yaml> [--var k=v ...] [--from-step N] [--until-step M] [--on-failure stop|ai-heal] [--heal-max-steps N]`.
- Reuses `core::case::load_case` (vars, env secret tracking without persisting plaintext, observations, expectations, saves, optional steps, retries) and `runner::run_single_step_with_observations` against the live session's `Sessions`, `handles`, and `vars`.
- Records `origin` (`step` / `replayed` / `healed`) on `StepRecord` in `steps.jsonl` so `da session export` can turn a replay + local takeover / heal run into an updated reviewable YAML case.

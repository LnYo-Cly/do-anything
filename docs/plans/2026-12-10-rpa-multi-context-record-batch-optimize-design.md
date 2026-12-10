# End-to-End RPA Workflow Roadmap: Multi-Context Browser, Cross-Context Recording, Data-Driven Batch Execution, and AI Flow Optimization

Decision: `dec_75947F89AB607506089DE27A92` (`proposed` — awaiting review acceptance).

## Overview

Real-world browser RPA workflows frequently span multiple isolated browser contexts in one logical transaction—for example: reading rows of personal details and URLs from a file, registering in a clean incognito window, switching to an authenticated platform in Browser A to generate an auth link, returning to the incognito window to complete login and extract auth credentials, and recording the result in Browser B.

While `do-anything` already provides deterministic zero-token `da run` execution, `da record`, `da session`, `da repair`, and `da run --allow-ai`, four sequential capability gaps prevent this class of workflow from being recorded once, optimized cleanly, and executed reliably at batch scale:

1. **Phase 1 — Multi-Browser Contexts (`CH1`)**: Named browser contexts (`context:`), CDP incognito contexts (`incognito: true`), `browser.switch_context`, optional `browser.close_context`, multi-context evidence, and `browser.network` scoping.
2. **Phase 2 — Multi-Context & Dataflow Recording (`CH2`)**: Single-command multi-context `da record` (`--context`), automatic `switch_context`/`switch_tab`, explicit hotkey/picker `browser.read` + `save:`, copy-to-paste/navigation `${var}` correlation, and optional `--capture-network`.
3. **Phase 3 — Data-Driven Batch Execution & Checkpoint Resume (`CH3`)**: `da run --data <csv|jsonl|yaml>` row expansion, `--checkpoint` + `--resume` with `--row-key`, and PII-safe `--secret-cols` redaction.
4. **Phase 4 — Tiered AI Flow Analysis & Path Optimization (`CH4`)**: `da optimize` with safe default UI optimization, structured API-shortcut proposals, opt-in `--allow-api-shortcuts`, unconditional offline `da lint` + contract preservation, and opt-in `--verify`.

All phases are delivered sequentially as focused, single-purpose PRs preserving every repository invariant:

- Strict domain neutrality in `src/core/` (`tests/architecture.rs`).
- `#![forbid(unsafe_code)]`, `clippy::print_stdout = "deny"`, `clippy::print_stderr = "deny"`, and zero production `unwrap`/`expect`/`panic!`.
- 100% deterministic, zero-token `da run` by default.
- Full backward compatibility for single-context cases, single-URL `da record`, and existing evidence layouts.
- Uniform `Secrets` redaction across stdout, JSON output, HTML reports, failure bundles, checkpoints, network captures, and AI prompts/diffs.
- Minimal dependencies (any new crate requires crates.io/lib.rs/GitHub comparison per `CONTRIBUTING.md`).

---

## Phase 1 — Multi-Browser Contexts (`CH1`)

### Problem

`src/drivers/browser/mod.rs` registers a single `BrowserSession` under `SESSION_KIND = "browser"`, and `run_open` rejects any second `browser.open` whose `connect` or `profile` options differ (`ensure_same_options`). One YAML case cannot simultaneously drive an isolated incognito context, an authenticated Browser A endpoint, and a separate Browser B endpoint or profile.

### Design

#### 1. YAML Contract (Symmetric with `browser.switch_tab`)

- **`browser.open`** gains two optional fields:
  - `context`: optional ASCII context identifier (`[A-Za-z0-9_-]+`, defaults to `"default"`). Opening a new context name creates that context and sets it as the active context. Calling `browser.open` on an existing context name activates it, verifies option compatibility (`ensure_same_options`), and navigates to `url`.
  - `incognito`: optional `bool` (default `false`).
    - When combined with `connect`: calls CDP `Target.createBrowserContext` on the connected browser, opens the tab inside that isolated `browserContextId`, and calls `Target.disposeBrowserContext` during teardown without touching the user's normal tabs or cookies. Cannot be combined with `profile` (validated statically in schema `allOf` + `check_open`).
    - When `connect` is omitted: launches a fresh temporary Chrome/Edge process (already profile-isolated), optionally passing `--incognito` for clean visual parity when `headless: false`.
  - Independent contexts within the same case may freely mix modes: e.g. `context: reg` (`incognito: true`), `context: platform_a` (`connect: http://127.0.0.1:9222` or `profile: platform_a`), and `context: browser_b` (`connect: http://127.0.0.1:9223` or `profile: browser_b`).
- **`browser.switch_context`** (new step):
  - Schema: `{ context: "<name>" }` (required non-empty valid context name).
  - Switches the active browser context to an already-open named context and returns `{ "context": "<name>", "url": "...", "title": "..." }`.
  - Fails with an actionable error listing currently open context names if `context` does not exist or was closed.
- **`browser.close_context`** (new step):
  - Schema: `{ context: "<name>" }` (optional; defaults to current active context).
  - Deterministically closes that context (disposing its CDP `browserContextId`, closing its owned tabs, or shutting down its launched browser process and releasing any `NamedProfileLock`) and returns `{ "closed": "<name>", "active_context": <string|null> }`.
  - If the closed context was active, falls back to the most recently active remaining open context (or `null` if none remain).
- **Zero schema bloat on the other 17 `browser.*` steps**:
  - `browser.click`, `browser.type`, `browser.read`, `browser.wait`, `browser.switch_tab`, etc. continue operating on the active context unchanged, keeping LLM tool schemas compact and matching `browser.switch_tab` semantics.

#### 2. Internal Architecture (`src/drivers/browser/`)

- Keep `SESSION_KIND = "browser"` in `Sessions` (zero changes required in `src/core/session.rs` — preserves strict core domain neutrality!).
- Refactor `BrowserSession` into a multi-context coordinator holding:
  - `contexts: BTreeMap<String, BrowserContextInstance>` (plus insertion/activation order for deterministic reverse-order teardown and `close_context` fallback), where each `BrowserContextInstance` owns its own `Connection`, `Origin`, `Tabs`, `page`, `browser_context_id: Option<String>`, `network`, `refs`, `allowed_origins`, `emulation`, and `mock_rules`.
  - `active_context: String` (default `"default"`).
  - **Shared CDP Connection Optimization**: When two contexts use the exact same `connect` endpoint (e.g. `platform_a` normal tab + `reg` with `connect` + `incognito: true`), each context can either hold its own target-scoped connection or share safe lifecycle disposal so closing `reg` calls `Target.disposeBrowserContext` without terminating `platform_a`'s tabs.
- **Teardown (`Session::close`)**: Closes all remaining contexts in reverse creation order; a failure closing one context does not prevent closing the others, and every `browserContextId` and `NamedProfileLock` is released cleanly.
- **`da session` Detach / Reattach**:
  - Extend the serialized browser handle JSON with backward-compatible `active_context` and `contexts` map (legacy single-context handles deserialize directly as `"default"`).
  - `da session snapshot`, `locate`, `act`, and `export` operate on `active_context` and emit `browser.switch_context` / `browser.close_context` cleanly when exporting.

#### 3. Failure Evidence & `browser.network` Scoping

- **Failure Evidence**:
  - When only `"default"` exists: emit the exact existing filenames (`screenshot.png`, `dom.html`, `url.txt`, etc.) — 100% backward compatible.
  - When multiple contexts exist (or a non-default named context exists): capture redacted evidence for every open context using safe flat or prefixed names (note `Evidence::name` enforces a single safe path segment under `src/core/session.rs`, so e.g. `context-<name>-screenshot.png`, `context-<name>-dom.html`, `context-<name>-meta.json` — or update `Evidence` safely only if needed while keeping `src/core/` domain-neutral; single-segment prefixed names require zero `src/core/` changes and work seamlessly in `da report`!).
  - Propagate `evidence_is_local_only` if *any* open context uses `connect:` or `profile:`.
- **`browser.network` Observer**:
  - Add optional `context: "<name>"` argument to `browser.network` observer args.
  - Default (omitted): observes the active context at each step.
  - Explicit `context`: observes only that named context (returns empty list while that context is not yet open).

#### 4. Example Multi-Context YAML

```yaml
name: Cross-browser registration and verification
vars:
  reg_url: ""
  email: ""
steps:
  - browser.open:
      context: reg
      incognito: true
      url: "${reg_url}"
  - browser.type:
      role: textbox
      name: Email
      text: "${email}"
  - browser.click:
      role: button
      name: Register

  - browser.open:
      context: platform_a
      connect: http://127.0.0.1:9222
      url: https://platform-a.example/auth-generator
  - browser.click:
      role: button
      name: Generate Link
  - browser.read:
      testid: auth-link
    save:
      auth_link: $.text

  - browser.switch_context:
      context: reg
  - browser.open:
      context: reg
      url: "${auth_link}"
  - browser.read:
      testid: auth-code
    save:
      auth_code: $.text

  - browser.open:
      context: browser_b
      connect: http://127.0.0.1:9223
      url: https://records-b.example/new
  - browser.type:
      role: textbox
      name: Auth Code
      text: "${auth_code}"
  - browser.click:
      role: button
      name: Save
```

#### 5. Phase 1 Verification Plan

- Unit tests: schema validation (`incognito` + `profile` mutual exclusion, valid context names, `switch_context` / `close_context` validation, legacy handle deserialization).
- Mock CDP tests: `Target.createBrowserContext` / `Target.disposeBrowserContext` call sequence, multi-context switching, reverse-order teardown, `browser.network` context filtering, multi-context evidence naming & redaction.
- Real headless Chrome tests (`tests/browser_session.rs`): two isolated contexts (proving cookie/localStorage isolation between `incognito` and named context), switching back and forth while passing `save:` variables, explicit `browser.close_context`, and `da session` detach/reattach across contexts.

---

## Phase 2 — Multi-Context & Dataflow Recording (`CH2`)

### Problem

`da record --url <URL>` attaches to one CDP target on one browser and emits only clicks, fills, selects, presses, and navigations. Recording a real cross-window workflow misses context switches, new tabs, `browser.read` + `save:` data extractions, copy-paste dataflow links, and network traces needed for optimization.

### Design

#### 1. Multi-Context CLI Surface

- Keep `--url`, `--connect`, `--profile` 100% unchanged for single-context recording.
- Add repeatable `--context <NAME>=<SPEC>` (mutually exclusive with top-level `--url`/`--connect`/`--profile`):
  - `<NAME>=incognito:<URL>` — fresh isolated context (or `<NAME>=connect+incognito:<ENDPOINT>|<URL>` for incognito inside an existing browser)
  - `<NAME>=connect:<ENDPOINT>|<URL>` — attach/open tab on an existing Chrome/Edge debug endpoint
  - `<NAME>=profile:<PROFILE>|<URL>` — named persistent profile
  - `<NAME>=<URL>` — fresh ephemeral browser context
- Optional `--capture-network <FILE>` (JSONL): enables CDP `Network` logging across all attached contexts during recording, stripping `Cookie`/`Set-Cookie`/`Authorization`/`Proxy-Authorization` headers and passing bodies/URLs through `Secrets` redaction before writing.

#### 2. Simultaneous Multi-Context & Multi-Tab Monitoring

- Maintain a `RecordedTargetRegistry` tracking all active CDP connections, context names, owned `target_id`s, and `session_id`s.
- Listen to `Target.attachedToTarget` / `Target.targetCreated` (for opener-owned new tabs) and automatically inject `Runtime.addBinding("__da_record")` + `RECORDER_JS` into every owned tab across every context.
- Whenever an event arrives from `(context, tab)` different from the last active `(context, tab)`:
  - Emit `RecordedEvent::SwitchContext { context }` (synthesizing `browser.switch_context`) if context changed.
  - Emit `RecordedEvent::SwitchTab { url_contains, title_contains, index }` (synthesizing `browser.switch_tab`) if tab within that context changed.

#### 3. Variable Extraction & Clipboard Dataflow Correlation

- **Explicit Extraction Mode (Hotkey / Minimal Picker)**:
  - Pressing `Alt+Shift+E` (customizable / non-conflicting shortcut) toggles a tiny non-intrusive highlight picker overlay in the recorded page:
    - Clicking an element captures its locator + current text/value and emits `RecordedEvent::Read { locator, var_name, field }` -> synthesizes `browser.read` with `save: { <var_name>: $.text }` (or `$.value`).
    - Pressing `Alt+Shift+U` captures the current page URL as `save: { <var_name>: $.url }`.
- **Automatic Copy-to-Paste / Navigation Correlation**:
  - `RECORDER_JS` listens to `copy` events (capturing selected text / target input value and element locator in memory — never written in plaintext if marked sensitive) and `paste` events.
  - During synthesis (`synthesize_recording`), if a later `Fill` or `Navigate` uses an exact string (`len >= 6`, non-trivial) previously copied from an element or extracted via `Read`:
    - If not already extracted, automatically insert a `browser.read` + `save: { captured_1: $.text }` step at the copy site (if a stable locator was captured) and replace the downstream literal with `"${captured_1}"`!
    - Sensitive values remain redacted / routed through `${env:...}` and are never leaked into stdout or recorded YAML.

#### 4. Phase 2 Verification Plan

- Deterministic event-stream synthesis tests (`--from-events`) covering multi-context switches, multi-tab switches, explicit `Read` -> `save:`, copy-to-paste/navigate `${var}` correlation, and sensitive field redaction.
- Real headless Chrome live recording tests exercising two contexts, `Alt+Shift+E` extraction, and `--capture-network` credential stripping.

---

## Phase 3 — Data-Driven Batch Execution & Checkpoint Resume (`CH3`)

### Problem

Repeatedly running one YAML case across dozens or hundreds of rows from a personal-info/URL file currently requires an external wrapper script, lacks built-in PII redaction for data columns, and offers no built-in checkpoint/resume after partial failures or `Ctrl+C`.

### Design

#### 1. CLI Flags & Row Expansion (`src/main.rs` + domain-neutral loader in `src/core/data.rs`)

- `--data <FILE>` on `da run` (and `da lint` for static validation of row columns against `${var}` references):
  - Auto-detects format by extension: `.csv` (RFC 4180 header row -> `BTreeMap<String, String>`), `.jsonl` (one JSON object per line), `.yaml`/`.yml` (top-level sequence of mappings).
  - Dependency policy: prefer a small, strict, zero-dependency RFC 4180 CSV parser in safe Rust (`std`) + existing `serde_json` / `serde_saphyr` (zero new Cargo crates; if edge-case needs warrant `csv`, perform full `CONTRIBUTING.md` comparison before adding).
  - Expands each selected case × each data row into an independent `LoadedCase` named `<case.name> [row <1-based-or-key>]`, merging vars with precedence: `CLI --var > --vars-file > --data row > case vars`.
  - Automatically inherits `--jobs N`, `--retries N`, `--bail`, `Ctrl+C` (`CancelToken`), per-row failure bundles, `--summary-md`, and `da report`.
  - Preflight warning when `--jobs > 1` is combined with a case using `browser.open.profile` (since `NamedProfileLock` is exclusive per profile directory).

#### 2. PII / Secret Column Protection

- `--secret-cols <COL1,COL2,...>` (repeatable or comma-separated) explicitly marks columns as secrets.
- **Default sensitive-column heuristic** (enabled by default; opt-out via `--no-auto-secret-cols`): automatically marks columns whose lowercased name matches sensitive keywords (`password`, `passwd`, `pwd`, `secret`, `token`, `cookie`, `auth`, `api_key`, `apikey`, `private_key`, `ssn`, `id_card`, `phone`, `mobile`, `email`).
- Every marked secret column value is registered in `Secrets` for that row before step execution, ensuring complete redaction across stdout, JSON output, HTML reports, failure bundles, and `--allow-ai` payloads.
- Row display labels never print secret column values in plaintext (using `[row 12]` or redacted hash prefix instead).

#### 3. Checkpoint Ledger & Resume

- `--checkpoint <FILE.jsonl>`: appends one durable atomic JSONL record per finished row:
  - Fields: `row_index`, `row_key` (or `row_key_sha256` via `src/core/sha256.rs` when `--row-key` names a secret column!), `status` (`passed` | `failed` | `error` | `interrupted`), `attempts`, `duration_ms`, `timestamp`, `error` (redacted), and `exports` (populated ONLY for non-secret variables explicitly requested via `--export-vars <VAR1,VAR2>`).
  - Secret columns and redacted saved vars are **never** written in plaintext to the checkpoint file.
- `--row-key <COL>`: selects a stable column (e.g. `id` or `email`) as row identity instead of 1-based line number (rejects duplicate keys in preflight).
- `--resume`: requires `--checkpoint <FILE.jsonl>`. Before execution, reads existing checkpoint entries and skips any row whose key already recorded `status == "passed"`, reporting `skipped_resumed` count cleanly in text, JSON, and `--summary-md`.

#### 4. Phase 3 Verification Plan

- Unit tests: CSV (RFC 4180 quotes/escaped quotes/newlines/UTF-8 BOM), JSONL, and YAML sequence parsing; var precedence; secret-column auto-detection + `--secret-cols` + `--no-auto-secret-cols`; SHA-256 hashing of secret `--row-key`; duplicate `--row-key` preflight rejection.
- End-to-end integration tests: batch run with `--data`, intentional failure on row 2 + `Ctrl+C`/resume skipping row 1 and completing rows 2–3, verifying zero plaintext PII in stdout, JSON report, failure bundles, and checkpoint JSONL.

---

## Phase 4 — Tiered AI Flow Analysis & Path Optimization (`CH4`)

### Problem

Raw recorded YAML flows often contain redundant clicks/scrolls, multi-hop UI navigation detours, hardcoded test inputs, brittle CSS selectors, missing waits, or slow UI sequences that map to simple backend endpoints. Users want AI to analyze a recorded workflow and propose an optimal, deterministic YAML without risking silent assertion loss, credential leaks, or accidental live mutations.

### Design

#### 1. CLI Surface (`da optimize`, mirroring `src/repair.rs`)

```text
da optimize <CASE.yaml> \
  [--trace <RECORD_OR_TRACE_DIR>] \
  [--network <CAPTURED_NETWORK.jsonl>] \
  [--model <SPEC> | --model-hook <CMD>] \
  [--allow-api-shortcuts] \
  [--verify [--var k=v ...] [--vars-file <FILE>]] \
  [--out <FILE> | --in-place]
```

- **Dry-run by default**: prints structured optimization summary, unified diff, and API-shortcut suggestions without touching `<CASE.yaml>`. Writing requires explicit `--out <FILE>` or `--in-place`.
- All inputs (YAML, trace snapshots, network JSONL) pass through `Secrets` redaction before reaching the model backend (`src/session/model_ai.rs` / external hook).

#### 2. Tiered Optimization Scope

- **Tier 1 — Safe UI Optimization (Default)**:
  - Remove provably redundant interactions (no-op clicks, duplicate focus clicks before `browser.type`, unused scrolls).
  - Collapse navigation detours into direct `browser.open` URLs when intermediate clicks carry no state side effects.
  - Parameterize repeated or personal-data hardcoded literals into `vars:` + `${...}` placeholders.
  - Upgrade brittle CSS selectors using DOM/AX snapshots from `--trace` (preferring `testid` > `role + name` > `text` > stable `css`).
  - Insert minimal `browser.wait` guards before timing-sensitive transitions observed in trace/network latency.
  - Emit a structured `api_shortcut_suggestions` section in the report identifying UI sequences backed by clean HTTP endpoints in `--network`, explaining required auth/CSRF dependencies, **without** rewriting them into `http.request` unless opted in.
- **Tier 2 — Cross-Layer API Shortcut Rewrites (Opt-In `--allow-api-shortcuts`)**:
  - Allows replacing network-evidenced UI segments with `http.request` steps.
  - **Hard Credential Guard**: rejects any candidate YAML containing literal `Cookie`, `Authorization: Bearer ...`, or raw token values; auth headers must reference `${env:...}` or previously `save:`d variables.

#### 3. Unconditional Offline Gates & Opt-In Live Verification

- **Always Enforced (Offline, Side-Effect-Free)**:
  1. `da lint` / `core::runner::preflight` on candidate YAML (valid syntax, registered steps, valid schemas, all `${var}` defined or declared in `vars:`).
  2. **Contract Preservation Gate** (`core::strength::compare_strength` + `save:` output check): verifies that no original `expect:` assertion was weakened/dropped and every original exported/final `save:` variable name is still produced by the optimized YAML.
  3. **Credential Hygiene Gate**: verifies zero leaked raw secrets/cookies/auth headers introduced by the model.
- **Opt-In Live Verification (`--verify`)**:
  - Because RPA workflows commonly mutate real external state (account registration, form submission, DB writes), `da optimize` **never** runs a live replay unless `--verify` is explicitly supplied.
  - With `--verify`, executes one fresh 0-token `da run` against the candidate YAML before writing to `--out` / `--in-place`.

#### 4. Phase 4 Verification Plan

- Mock-model integration tests (`tests/model_hooks.rs` pattern):
  - Redundant step pruning + URL shortcut + variable parameterization passing offline `da lint` and contract preservation gate.
  - Anti-Goodhart rejection when model drops an `expect:` or `save:` variable.
  - Default mode refuses/strips unrequested `http.request` rewrites and emits `api_shortcut_suggestions` instead.
  - `--allow-api-shortcuts` accepts clean `${env:...}`-authenticated `http.request` rewrites and rejects literal `Authorization`/`Cookie` leaks.
  - Verifies zero live browser/HTTP execution occurs unless `--verify` is explicitly set.

---

## Phased Delivery Order & Risks

| Phase | Deliverable | Primary Code Areas | Key Risk & Mitigation |
| --- | --- | --- | --- |
| **Phase 1** | Multi-browser contexts (`context`, `incognito`, `switch_context`, `close_context`) | `src/drivers/browser/` | Leaking `BrowserContext` or profile locks on crash/Ctrl+C -> strict reverse-order `Drop`/teardown + mock/real Chrome tests |
| **Phase 2** | Multi-context `da record`, extraction hotkeys, copy-paste `${var}`, `--capture-network` | `src/record/` | Noisy copy-paste false positives -> minimum length threshold, exact-match provenance, human-reviewable YAML output |
| **Phase 3** | `--data` batch runner, `--checkpoint`/`--resume`, PII `--secret-cols` | `src/core/data.rs`, `src/main.rs`, `src/core/runner.rs` | PII leakage into logs/checkpoints or `--jobs` profile lock contention -> default sensitive-column redaction, SHA-256 hashed secret row keys, preflight lock warning |
| **Phase 4** | `da optimize` tiered AI flow analyzer & rewriter | `src/optimize.rs`, `src/session/model_ai.rs`, `src/main.rs` | Hallucinated steps, dropped assertions, or unintended live side effects -> dry-run default, unconditional offline `lint` + contract preservation gate, opt-in `--verify` |

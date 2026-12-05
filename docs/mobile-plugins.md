# Shared Mobile Driver Plugin Contract (`ios.*`, `harmony.*`, and custom mobile platforms)

`do-anything` ships `android.*` as an opt-in Cargo feature (`--features android`) and supports additional mobile platforms such as **iOS (WebDriverAgent)** and **HarmonyOS (`hdc` + `uitest`)** as external `--plugin` executables over synchronous newline-delimited JSON-RPC 2.0. Keeping platform SDK protocols out-of-tree preserves `da`'s small default binary while giving every mobile platform identical `da schema`, `da lint`, `da run`, `da report`, `da session`, and `da mcp` workflows.

## 1. Shared Mobile Step Surface

Mobile plugins align their step names, argument fields, and result payloads with the built-in `android.*` driver using their platform prefix (`<p>` = `ios`, `harmony`, etc.):

| Step | Purpose | Required / Key Arguments | Standard Result Fields |
| --- | --- | --- | --- |
| `<p>.devices` | List ready targets / verify bridge status (`allow_retry: true`) | optional target/endpoint overrides | `devices` or `ready` + OS/target metadata |
| `<p>.launch` | Launch an application | `bundle_id` (iOS) or `bundle` + `ability` (HarmonyOS) | launched identifier / session id |
| `<p>.stop` | Terminate an application | `bundle_id` / `bundle` | `stopped: true` |
| `<p>.dump` | Dump accessibility / layout tree (`allow_retry: true`) | optional locator (`text`, `contains`, `resource_id`, `content_desc`, `class`, `nth`) | `count`, `nodes`, optional `target` |
| `<p>.tap` | Tap pixel coordinates | `x`, `y` | `x`, `y` |
| `<p>.tap_on` | Strictly resolve one node and tap its center (`session_ref: true`) | locator (or `ref` inside `da session`) | `target`, `center` |
| `<p>.long_press` | Long-press coordinates or a located node (`session_ref: true`) | (`x`, `y`) or locator (or `ref` inside `da session`), optional `duration_ms` | `x`/`y` or `target`/`center` |
| `<p>.input_text` | Type text into the focused control (never echoes text) | `text` | `characters` |
| `<p>.swipe` | Swipe/drag between two coordinates | `from_x`, `from_y`, `to_x`, `to_y`, optional `duration_ms`/`velocity` | `from`, `to` |
| `<p>.press` | Send a system/hardware key | `key` | `key` |
| `<p>.read` | Strictly resolve and read one node (`allow_retry: true`, `session_ref: true`) | locator (or `ref` inside `da session`) | `text`, `resource_id`, `content_desc`, `class`, `bounds`, `center`, `target` |
| `<p>.wait` | Wait for node `present`/`gone` or fixed `ms` (`allow_retry: true`, `session_ref: true`) | locator + `state`/`poll_ms`/`timeout_ms`, or `ms` | `waited_ms` (plus `attempts`, `state`, `target`) |
| `<p>.screenshot` | Write a PNG screenshot to `path` | `path` | `path`, `bytes` |

### Strict Locator Contract

Every mobile driver resolves locators using the same rules as `android.*`:

- Primary selectors (`text`, `contains`, `resource_id`, `content_desc`) are mutually exclusive (at most one per step).
- `class` may narrow any primary selector or stand alone (for example `class: Button, nth: 0`).
- Matching 0 nodes fails with the total node count; matching 2+ nodes without `nth` fails and asks for `nth` (0-based) or `class`.
- Password inputs (`XCUIElementTypeSecureTextField` on iOS, `password="true"` on HarmonyOS/Android) must omit `text` from `dump`, `read`, and `session/snapshot`, and must never be echoed by `input_text`.

## 2. Visual, Replay, and `da session` Plugin Extensions

External plugins use the standard stdio JSON-RPC 2.0 protocol (`plugin/manifest`, `step/validate`, `step/run`, `session/snapshot`, `session/evidence`, `session/detach`, `session/reattach`, `session/close`) plus the following optional extensions (gracefully skipped when a plugin returns `-32601` Method Not Found):

- **`session_ref: true` in `plugin/manifest` steps**: registers an interactive session validator. Static `da lint` / `da run` sends `step/validate` without `in_session` (plugins reject `ref:`), whereas `da session` sends `"in_session": true` (plugins accept `{ "ref": "eN" }`).
- **`target_bounds` and `step_metadata` in `step/run` responses**:
  - `target_bounds`: `{ x, y, width, height, point?, from?, to?, viewport? }` feeds `da report` interactive focus overlays and click/swipe markers.
  - `step_metadata`: `{ used_ref, synthesized_locator, fragile }` allows `da session export` to rewrite `ref:` calls into zero-token, deterministic semantic locators.
- **`session/capture`**: `{ kind, handle }` -> `{ png_base64, width, height }`, enabling `da session locate`, `act --screenshot`, `extract --screenshot`, and `preview` on external UI plugins.
- **`session/synthesize_ref`**: `{ kind, handle, ref }` -> `{ locator, fragile }`.
- **`session/synthesize_point`**: `{ kind, handle, x, y }` -> `{ locator, fragile }`, allowing `locate --click` and `act` (`locate_click` / `locate_type`) to emit semantic `<p>.tap_on` steps and fall back to `<p>.tap` on opaque surfaces.
- **`bytes_base64` in `session/evidence` files**: compact binary screenshot transfer alongside `text` and `bytes`.

When a plugin registers both `<kind>.tap_on` and `<kind>.tap`, `da session` automatically dispatches visual `locate --click` and `act` (`locate_click` / `locate_type`) to `<kind>.tap_on` / `<kind>.tap` / `<kind>.input_text` and exports clean, zero-token YAML cases.

## 3. Reference Plugins Included in This Repository

Two self-contained, zero-extra-dependency reference plugins ship under `examples/plugins/`:

### iOS (`da-plugin-ios` — WebDriverAgent)

- Source: `examples/plugins/ios_wda.rs`
- Build: `cargo build --release --bin da-plugin-ios`
- Configuration: `DA_IOS_WDA_URL` (default `http://127.0.0.1:8100`, typically forwarded from an iOS device or Simulator running WebDriverAgent via `iproxy 8100 8100`) or per-step `wda_url`.
- Example:

```sh
DA_IOS_WDA_URL=http://127.0.0.1:8100 da run --plugin target/release/da-plugin-ios --trace-steps ios-case.yaml
```

### HarmonyOS (`da-plugin-harmony` — `hdc` + `uitest`)

- Source: `examples/plugins/harmony_hdc.rs`
- Build: `cargo build --release --bin da-plugin-harmony`
- Configuration: `DA_HDC` (default `hdc`) and optional `DA_HARMONY_TARGET` (or per-step `target`).
- Example:

```sh
da run --plugin target/release/da-plugin-harmony --trace-steps harmony-case.yaml
```

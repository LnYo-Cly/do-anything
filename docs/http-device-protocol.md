# HTTP Physical Screen & Arbitrary Device Plugin (`da-plugin-http-device`)

`do-anything` ships `da-plugin-http-device` (`examples/plugins/http_device.rs`) as a zero-extra-crate external `--plugin` executable (`std` + `serde_json` only) that connects any physical display or custom hardware device to `da` over a minimal HTTP/1.1 bridge.

Use it to automate automotive head units, embedded Linux/RTOS touchscreens, HDMI capture + KVM switches, robotic touch arms, Bluetooth HID dongles, or custom simulators without requiring a DOM or accessibility tree and without bloating the default `da` binary.

## 1. Build and Run

```sh
cargo build --release --bin da-plugin-http-device

DA_DEVICE_URL=http://127.0.0.1:9100 \
  DA_DEVICE_TOKEN="$DEVICE_TOKEN" \
  da run --plugin target/release/da-plugin-http-device --record .da/device-evidence --trace-steps case.yaml
```

The plugin also integrates with `da schema`, `da lint`, `da report` (with click/swipe `target_bounds` highlights and device screenshots), `da session` (`capture`, `locate --click`, `act`, `export`), and `da mcp`:

```sh
DA_DEVICE_URL=http://127.0.0.1:9100 \
  da session start --plugin target/release/da-plugin-http-device
da session step <session-id> device.health --with '{}'
da session locate <session-id> --model gpt-4o --click --query "the red start button"
da session export <session-id> --out device-case.yaml
da session stop <session-id>
```

## 2. HTTP Bridge Contract

Any device bridge implementing these six HTTP/1.1 endpoints works out of the box. For remote bridges over untrusted networks, forward the bridge over SSH (`ssh -L 9100:127.0.0.1:9100 ...`) or place a local TLS reverse proxy in front of it.

| Endpoint | Request | Expected Response |
| --- | --- | --- |
| `GET /health` | Optional `Authorization: Bearer <token>` | `200 OK` JSON object, e.g. `{"ok": true, "name": "head-unit-1", "width": 1280, "height": 720}` |
| `GET /screenshot` | Optional `Authorization: Bearer <token>` | `200 OK` raw `image/png` bytes **or** JSON `{"png_base64": "<base64>"}` (also accepts `data` or `image`, with or without `data:image/png;base64,` prefix) |
| `POST /tap` | JSON `{"x": 420, "y": 310, "duration_ms"?: 120}` | `200 OK` (empty body or JSON `{"ok": true}`) |
| `POST /swipe` | JSON `{"from_x": 100, "from_y": 500, "to_x": 100, "to_y": 150, "duration_ms": 300}` | `200 OK` (empty body or JSON `{"ok": true}`) |
| `POST /input_text` | JSON `{"text": "hello"}` | `200 OK` (empty body or JSON `{"ok": true}`) |
| `POST /key` | JSON `{"key": "Enter"}` | `200 OK` (empty body or JSON `{"ok": true}`) |

### Authentication & Redaction

- Supply a Bearer token via `DA_DEVICE_TOKEN` or per-step `token: "${env:DEVICE_TOKEN}"`.
- `da-plugin-http-device` sends `Authorization: Bearer <token>` on every HTTP call, never writes the token into `da session` handle files, and never echoes tokens or `device.input_text` payloads in step results, reports, or error messages.
- HTTP `401` and `403` responses return an actionable auth error without printing the token.

### Standard Step Surface

Every step binds the detachable `device` session and accepts optional `url`, `token`, and `timeout_ms` (`1..=120000`, default `15000` or `DA_DEVICE_TIMEOUT_MS`):

| Step | Purpose | Key Arguments | Result Fields |
| --- | --- | --- | --- |
| `device.health` | Verify bridge readiness and cache screen dimensions (`allow_retry: true`) | optional `url`, `token`, `timeout_ms` | `ok`, `url`, `health`, optional `viewport` |
| `device.screenshot` | Save current screen PNG to disk (`allow_retry: true`) | `path` | `path`, `bytes`, optional `width`, `height` |
| `device.tap` | Tap pixel coordinates (`target_bounds` recorded for `da report`) | `x`, `y`, optional `duration_ms` | `x`, `y`, optional `duration_ms` |
| `device.swipe` | Drag/swipe between two pixel points (`target_bounds` recorded for `da report`) | `from_x`, `from_y`, `to_x`, `to_y`, optional `duration_ms` (default `300`) | `from`, `to`, `duration_ms` |
| `device.input_text` | Send text input without echoing it | `text` | `characters` |
| `device.key` | Send a hardware or HID key name | `key` | `key` |
| `device.wait` | Sleep for `ms` (`1..=60000`) or poll `GET /health` until ready (`allow_retry: true`) | `ms` **or** `health: true` (+ optional `poll_ms`, `timeout_ms`) | `waited_ms` (+ `ok`, `attempts`, `health` when `health: true`) |

## 3. Example Case

```yaml
name: Embedded panel navigation
steps:
  - device.wait:
      health: true
      timeout_ms: 10000
      poll_ms: 250
    expect:
      - path: $.ok
        equals: true
  - device.tap:
      x: 320
      y: 240
  - device.input_text:
      text: "route-42"
    expect:
      - path: $.characters
        equals: 8
  - device.key:
      key: Enter
  - device.screenshot:
      path: artifacts/panel-after.png
    expect:
      - path: $.bytes
        gt: 0
```

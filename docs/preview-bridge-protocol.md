# `preview-bridge` protocol (version 1)

`da session preview-bridge <session-id>` is the loopback (`127.0.0.1`) CDP
Screencast and human-takeover bridge used by `ai4j-desktop` and other IDE
hosts. This document freezes protocol version `1`, which is announced as
`protocol_version: 1` in the startup announcement line and in every
`GET /status` response. A host that reads a different `protocol_version` must
refuse the bridge instead of guessing.

## 1. Startup announcement

The bridge writes exactly one JSON object followed by a newline to standard
output before it accepts connections:

```json
{
  "ok": true,
  "protocol_version": 1,
  "session_id": "s-...",
  "bind": "127.0.0.1:39420",
  "http_url": "http://127.0.0.1:39420",
  "ws_url": "ws://127.0.0.1:39420/ws",
  "token": "<256-bit url-safe bearer token>",
  "target_id": "<owned CDP page target>",
  "format": "jpeg",
  "quality": 80
}
```

The token is per-process, 256-bit and URL-safe. It is required on every HTTP
and WebSocket request and is never provided without authentication.

## 2. Security boundary

- The listener binds strictly to `127.0.0.1` (IPv4 loopback). Remote hosts
  must tunnel over SSH or TLS.
- Every request must carry a loopback `Host` header (`127.0.0.1`,
  `localhost`, `[::1]` with optional port); otherwise the bridge answers
  `403 Forbidden`.
- Every request carrying an `Origin` header must use a loopback origin;
  otherwise `403 Forbidden`. Non-loopback origins are refused before
  authentication.
- Every request must carry `Authorization: Bearer <token>`. The token is
  compared in constant time; a missing or wrong token answers
  `401 Unauthorized`.
- Error responses use `{"ok": false, "error": "<message>"}` and never echo
  the token.
- The bridge only attaches to the session's owned target persisted in
  `state.json` and only forwards mouse, key and text input. Arbitrary CDP
  methods (for example `Page.navigate`) are refused with a WebSocket
  `error` message.
- The session's `env_names` redaction list is persisted without secret
  values; the bridge never writes the token to disk.

## 3. HTTP endpoints

All HTTP responses use `Content-Type: application/json` and
`Cache-Control: no-store`.

| Endpoint | Body | Success | Purpose |
| --- | --- | --- | --- |
| `GET /status` | none | `200 OK` status object | Current pause/privacy/screencast state |
| `POST /pause` | optional `{"reason"?: string, "suppress_recording"?: bool}` | `200 OK` state object | Pause agent steps; with `suppress_recording: true` also enable privacy mode |
| `POST /resume` | optional `{"keep_privacy"?: bool}` | `200 OK` state object | Resume agent steps; privacy mode clears unless `keep_privacy: true` |
| `POST /privacy` | required `{"enabled": bool}` | `200 OK` state object | Toggle privacy mode without changing the pause state |

An unknown route answers `404 Not Found`. An invalid JSON body or wrong field
type answers `400 Bad Request`.

### `GET /status`

```json
{
  "ok": true,
  "protocol_version": 1,
  "session_id": "s-...",
  "target_id": "<owned CDP page target>",
  "paused_for_human": false,
  "privacy_mode": false,
  "screencast_active": true,
  "frames_sent": 42,
  "paused_reason": "optional human-readable reason"
}
```

`paused_reason` is present only while a reason is recorded.

### State object (`POST /pause`, `POST /resume`, `POST /privacy`)

```json
{
  "ok": true,
  "session_id": "s-...",
  "paused_for_human": true,
  "privacy_mode": true,
  "paused_at_ms": 1766100000000,
  "paused_reason": "optional human-readable reason",
  "preview_path": "optional preview.png path",
  "preview_meta_path": "optional preview.json path"
}
```

`paused_at_ms` is returned by `/pause`. `paused_reason` is returned while the
session is paused for a human. `preview_path` and `preview_meta_path` are
returned only when `preview.json` exists and privacy mode is not active.

## 4. Privacy mode

While `privacy_mode` is true, `da` guarantees no disk writes for the session
that could record human-typed credentials:

- `steps.jsonl` is not appended (`da` step, replay and model-hook writers all
  check the lock-free `paused.json` flag before writing);
- `preview.png` and `preview.json` are not written or updated;
- agent steps, snapshots, act loops, replay and wait-for calls are refused
  with `error.kind = "paused_for_human"` while paused, or
  `error.kind = "privacy_mode"` when only privacy mode is active.

Privacy mode is fail-closed: it is stored in both `paused.json` and
`state.json`; if `paused.json` exists, its `privacy_mode` field is
authoritative. Toggling privacy mode with `POST /privacy` does not pause
agent steps; pausing with `suppress_recording: true` enables both flags
together.

`POST /resume` clears privacy mode automatically. Pass `{"keep_privacy": true}`
to keep it active after the pause is lifted and clear it later with
`POST /privacy` `{"enabled": false}`.

## 5. WebSocket `/ws`

Connect to `ws_url` with `Authorization: Bearer <token>`. The bridge attaches
to the session's owned CDP target, starts `Page.startScreencast`, and relays
input and state events until the client closes or the process stops.

### Server to client

| `type` | Fields | Meaning |
| --- | --- | --- |
| `ready` | `session_id`, `target_id`, `format` | Screencast started |
| `frame` | `format`, `data` (base64 image), `metadata`, `frame_session_id` | One screencast frame |
| `state` | Same fields as HTTP state object | Reply to a `pause`, `resume` or `privacy` message |
| `ack` | `for`: `"mouse"`, `"key"` or `"insert_text"` | Human input forwarded to CDP |
| `error` | `message` | Invalid message, unsupported method or CDP failure |
| `closed` | `reason` | CDP connection closed |

### Client to server

| `type` | Fields | Meaning |
| --- | --- | --- |
| `mouse` | `event_type` (`mousePressed`/`mouseReleased`/`mouseMoved`/`mouseWheel`), finite `x`, `y`, optional `button`, `click_count`, `modifiers`, `delta_x`, `delta_y` | Forward `Input.dispatchMouseEvent` to the owned page |
| `key` | `event_type` (`keyDown`/`keyUp`/`rawKeyDown`/`char`), optional `key`, `code`, `text`, `unmodified_text`, `modifiers`, `windows_virtual_key_code` | Forward `Input.dispatchKeyEvent` |
| `insert_text` | `text` | Forward `Input.insertText` |
| `pause` | optional `reason`, `suppress_recording` | Same semantics as `POST /pause`; replies with a `state` message |
| `resume` | optional `keep_privacy` | Same semantics as `POST /resume`; replies with a `state` message |
| `privacy` | `enabled` (bool) | Same semantics as `POST /privacy`; replies with a `state` message |

Any other `type` answers with `error` and is not forwarded to CDP.

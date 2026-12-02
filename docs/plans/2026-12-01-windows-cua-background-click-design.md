# Opt-in Windows background click prototype

## Decision

Keep native `desktop.*` behavior and the default build unchanged. Implement a standalone Windows `da --plugin` adapter for one already-open, explicitly authorized window. In the baseline Windows WinForms comparison, both drivers clicked an occluded custom canvas 3/3 times; only Cua preserved the foreground, keyboard focus and real pointer throughout. That experiment is not an app compatibility matrix.

Two independent MCP servers can demonstrate the behavior but do not put actions into a reproducible da case. Building a background mode into the native driver before testing compatibility risks changing unrelated cases. The existing da plugin host is the smallest user-facing integration seam. There is no new runtime API or Cargo dependency.

## Flow and failure contract

- The operator builds and explicitly loads the Windows adapter, provides an absolute path to the pinned Cua Driver and explicitly authorizes one target executable. A case uses the deliberately narrow `cua.attach` and `cua.click` steps; the adapter never launches the target. The first supported surface is a visible, non-minimized top-level WinForms window (which may be fully covered).
- `attach` records the exact process/window identity for one case. `click` revalidates it and establishes a private stdio connection to Cua Driver. The driver policy limits it to fresh window capture and one background left click to the attached PID/HWND. The required click coordinate and frame size are in **Cua capture pixels**, not screen coordinates or native da window coordinates. The adapter rejects missing/stale capture, geometry drift, mismatched identity and cases outside the prototype scope.
- The adapter never calls a foreground route, retries an uncertain write, restores/raises a window, or passes full-screen capture, image bytes, or untrusted driver diagnostics into the case result. The child is bounded in time and contained in the plugin's lifetime. A driver acknowledgment is distinct from effect verification: use a separate application readback and `expect` before claiming success.
- The first slice targets single-case `da run`; no cross-command desktop session, portable live window handles, browser replacement, key input, drag, scroll, or other toolkit support.

## Acceptance and implementation order

1. Add a local protocol test with an injected upstream fixture; demonstrate it fails before the adapter exists. Validate the shape, exact requested scope, one click, revalidation, wrong frame and timeout paths.
2. Implement the adapter as a separate Windows executable. Keep tests runnable without Cua or a desktop via the fake upstream; do not add a switch that disables verification in the production binary.
3. Run the real entry point against the pinned Cua binary and covered disposable fixtures. In three cases the target must independently acknowledge one click, with no foreground/focus/cursor transition or stray input. A known bad target or frame must dispatch nothing. Document repro, explicit build/install boundaries, and limits. Do not use the user's own applications or publish or merge without authorization.

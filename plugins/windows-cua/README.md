# Windows background-click prototype

The optional `da-cua-plugin` asks Cua Driver for one coordinate-based background left-click in an explicitly authorized Windows Forms window. It does not replace `desktop.click` or add anything to the default `da` installation. It is meant for a local, single-case `da run`, not a persistent `da session` or a general desktop agent.

## Build and opt in

- Use x64 Windows with an interactive desktop and the Windows .NET Framework C# compiler. Build the adapter from the repository root with `.\plugins\windows-cua\build.ps1`. Run `.\plugins\windows-cua\build.ps1 -Test` for the local contract tests (no desktop, driver, or network required).
- Use a `da` build with the `plugin` feature (on by default). The example also uses the default `cli` feature for an independent application assertion.
- Manually extract `cua-driver.exe` and `cua-driver-uia.exe` side by side into a trusted local directory from the [official Windows x64 Cua Driver 0.69.0 prerelease](https://github.com/trycua/cua/releases/tag/cua-driver-rs-v0.69.0). The release ZIP SHA-256 is `5c15c75b7c9e3d675dd68a4bb3b619ce4c64afee55cfd1d4c537b9dce9299088`. The adapter also checks the hashes of both executables. It never downloads, updates or installs the driver.
- In the terminal that will run the case, set `DA_CUA_DRIVER` to the driver's absolute local path and `DA_CUA_TARGET_EXE` to the exact executable you authorize this case to operate. Do not point them at downloads or directories shared with untrusted users. Keep the plugin host's timeout at its default unless you have a specific reason to lower it. A killed adapter's Windows Job Object stops its children; forced termination may leave its temporary configuration directory behind.

```powershell
$env:DA_CUA_DRIVER = 'C:\local\cua\cua-driver.exe'
$env:DA_CUA_TARGET_EXE = 'C:\local\test\my-test-fixture.exe'
da --plugin .\plugins\windows-cua\bin\da-cua-plugin.exe lint case.yaml
da --plugin .\plugins\windows-cua\bin\da-cua-plugin.exe run case.yaml
```

## Write the case

Start the test app separately, then create a local copy of the following example. Replace the PID and HWND with the live values for the exact top-level window (for an app with just one window, PowerShell `Get-Process -Id <pid>` provides `Id` and `MainWindowHandle`). Enter numbers in decimal, not text. Handles are session-local: regenerate rather than committing them or carrying them to the next launch. Replace the frame and point with the native-size pixels of the intended **Cua window capture**; they are not screen coordinates and not interchangeable with `desktop.click` window coordinates. The frame size must match exactly. The prototype does not display or export captures; obtain these values from a controlled fixture or a trusted authorized window-preview workflow. Use only windows and data you are authorized to capture.

```yaml
name: Confirm a background click changed the fixture
steps:
  - cua.attach:
      pid: 1234
      hwnd: 5678
  - cua.click:
      at: {x: 160, y: 191}
      frame: {width: 438, height: 298}
    expect:
      - path: $.dispatch
        equals: acknowledged
  - cli.run:
      command: fixture-readback.exe
    expect:
      - path: $.exit_code
        equals: 0
      - path: $.json.canvas_count
        equals: 1
```

`fixture-readback.exe` is an example of your own fixture's read-only status command. Substitute your actual readback (a windowless local helper, API, or app-owned log) and assert the expected state. The click result deliberately has `application_verified: false`; acknowledgment does not mean the app handled it. A timeout or an unexpected acknowledgment does not prove a no-op either. Check the application before repeating a case. Do not mark the click optional or enable whole-case repetition for an operation that must only happen once.

## Boundaries

Each click checks the binding, requests a window-scoped capture on the same private MCP connection, and passes its capture token with the exact window and `delivery_mode: background`. Missing captures and identity or frame mismatches are refused. There is no foreground escalation or auto-retry. Screen contents, the accessibility tree, and raw driver diagnostics are not returned to `da`.

Use this prototype on controlled, fixed-layout test fixtures with predetermined coordinates. The pinned driver can fall back to a screen-region crop and rejects that crop when it detects occlusion. Its response does not identify the capture backend, and occlusion detection samples only a few points. The token binds a frame to the target identity and dimensions, not to the provenance of every pixel or to unchanged content. Do not use the prototype to infer a click location on unfamiliar or partially covered screens, or where the overlap itself may contain sensitive data.

The measured surface is a disposable, non-minimized and fully covered WinForms canvas, not every WinForms control. A target's own event handlers may activate the window. Other toolkits, elevated or minimized windows, typing, dragging, and scrolling are outside the prototype.

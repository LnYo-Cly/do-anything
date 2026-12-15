#![cfg(feature = "desktop")]

//! Unit, schema, validation, redaction, lint, and platform integration tests
//! for expanded `desktop.*` primitives (`scroll`, `drag`, `hover`, clipboard,
//! `list_windows`, `focus_window`), full-screen `desktop.attach`, click
//! modifiers/triple-click, and opt-in unmasked capture.

#[cfg(windows)]
mod support;

use do_anything::core::registry::Registry;
#[cfg(windows)]
use serde_json::Value;
use serde_json::json;

fn built_in_registry() -> Registry {
    let mut registry = Registry::new();
    do_anything::drivers::register(&mut registry).expect("register built-in drivers");
    registry
}

#[cfg(windows)]
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::{Child, Command, Output, Stdio};
#[cfg(windows)]
use std::sync::{Mutex, OnceLock};
#[cfg(windows)]
use support::TempDir;

#[cfg(windows)]
static TEST_PRIMITIVES_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

#[cfg(windows)]
fn desktop_test_guard() -> std::sync::MutexGuard<'static, ()> {
    TEST_PRIMITIVES_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(windows)]
struct ProcessGuard(Option<Child>);

#[cfg(windows)]
impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn desktop_primitives_all_registered_with_expected_retryability() {
    let registry = built_in_registry();

    let expected_steps = [
        ("desktop.launch", false),
        ("desktop.attach", false),
        ("desktop.click", false),
        ("desktop.scroll", false),
        ("desktop.drag", false),
        ("desktop.hover", false),
        ("desktop.type", false),
        ("desktop.press", false),
        ("desktop.wait", true),
        ("desktop.read", true),
        ("desktop.screenshot", true),
        ("desktop.set_clipboard", false),
        ("desktop.read_clipboard", true),
        ("desktop.list_windows", true),
        ("desktop.focus_window", false),
    ];

    for (name, should_allow_retry) in expected_steps {
        let def = registry
            .get(name)
            .unwrap_or_else(|| panic!("expected `{name}` to be registered"));
        let retry_res = def.check_retry(&json!({}));
        if should_allow_retry {
            assert!(
                retry_res.is_ok(),
                "`{name}` must allow retry, got: {retry_res:?}"
            );
        } else {
            assert!(
                retry_res.is_err(),
                "`{name}` is side-effectful and must disallow retry"
            );
        }
    }
}

#[test]
fn desktop_attach_screen_and_mask_inputs_validation() {
    let registry = built_in_registry();
    let def = registry.get("desktop.attach").expect("desktop.attach");

    for valid in [
        json!({ "screen": true }),
        json!({ "screen": true, "mask_inputs": false }),
        json!({ "screen": true, "mask_inputs": true, "timeout_ms": 2000 }),
        json!({ "pid": 42 }),
        json!({ "pid": 42, "mask_inputs": false }),
        json!({ "title_contains": "Main" }),
        json!({ "executable": "app.exe" }),
    ] {
        assert!(
            def.validate(&valid).is_ok(),
            "expected valid desktop.attach args: {valid}"
        );
    }

    for (label, invalid) in [
        ("empty without screen", json!({})),
        ("screen false without filter", json!({ "screen": false })),
        ("screen with pid", json!({ "screen": true, "pid": 42 })),
        (
            "screen with title_contains",
            json!({ "screen": true, "title_contains": "Main" }),
        ),
        (
            "screen with executable",
            json!({ "screen": true, "executable": "app.exe" }),
        ),
        ("zero pid", json!({ "pid": 0 })),
        ("zero timeout", json!({ "screen": true, "timeout_ms": 0 })),
    ] {
        assert!(
            def.validate(&invalid).is_err(),
            "desktop.attach ({label}) must be rejected: {invalid}"
        );
    }
}

#[test]
fn desktop_click_triple_and_modifiers_validation_and_session() {
    let registry = built_in_registry();
    let def = registry.get("desktop.click").expect("desktop.click");

    for valid in [
        json!({ "automation_id": "row1", "button": "triple" }),
        json!({ "automation_id": "row1", "modifiers": ["ctrl", "shift"] }),
        json!({ "automation_id": "row1", "button": "triple", "modifiers": ["ctrl", "alt", "meta"] }),
        json!({ "at": { "x": 10, "y": 20 }, "modifiers": ["control", "option", "cmd"] }),
        json!({ "at": { "x": 10, "y": 20 }, "modifiers": ["super", "shift"] }),
    ] {
        assert!(
            def.validate(&valid).is_ok(),
            "expected valid desktop.click args: {valid}"
        );
    }

    for (label, invalid) in [
        (
            "unknown modifier",
            json!({ "automation_id": "ok", "modifiers": ["hyper"] }),
        ),
        (
            "empty modifier",
            json!({ "automation_id": "ok", "modifiers": [""] }),
        ),
        (
            "duplicate ctrl",
            json!({ "automation_id": "ok", "modifiers": ["ctrl", "control"] }),
        ),
        (
            "duplicate meta alias",
            json!({ "automation_id": "ok", "modifiers": ["meta", "command"] }),
        ),
        (
            "duplicate alt alias",
            json!({ "automation_id": "ok", "modifiers": ["alt", "option"] }),
        ),
    ] {
        assert!(
            def.validate(&invalid).is_err(),
            "desktop.click ({label}) must be rejected: {invalid}"
        );
    }

    assert!(
        registry
            .validate_for_session(
                "desktop.click",
                &json!({ "ref": "e1", "button": "triple", "modifiers": ["ctrl"] }),
            )
            .is_ok()
    );
    assert!(
        registry
            .validate_for_session(
                "desktop.click",
                &json!({ "ref": "e1", "modifiers": ["ctrl", "control"] }),
            )
            .is_err()
    );
    assert!(
        registry
            .validate_for_session(
                "desktop.click",
                &json!({ "ref": "e1", "automation_id": "ok" }),
            )
            .is_err()
    );
}

#[test]
fn desktop_scroll_validation_session_and_lint_warnings() {
    let registry = built_in_registry();
    let def = registry.get("desktop.scroll").expect("desktop.scroll");

    for valid in [
        json!({ "delta_y": 240 }),
        json!({ "delta_x": -120 }),
        json!({ "delta_x": 60, "delta_y": -180, "at": { "x": 10, "y": 20 } }),
        json!({ "delta_y": 120, "automation_id": "list" }),
        json!({ "delta_y": 120, "name": "Items", "role": "List" }),
    ] {
        assert!(
            def.validate(&valid).is_ok(),
            "expected valid desktop.scroll args: {valid}"
        );
    }

    for (label, invalid) in [
        ("missing deltas", json!({})),
        ("both zero deltas", json!({ "delta_x": 0, "delta_y": 0 })),
        (
            "negative at x",
            json!({ "delta_y": 120, "at": { "x": -1, "y": 0 } }),
        ),
        (
            "at combined with locator",
            json!({ "delta_y": 120, "at": { "x": 5, "y": 5 }, "automation_id": "list" }),
        ),
        ("zero timeout", json!({ "delta_y": 120, "timeout_ms": 0 })),
    ] {
        assert!(
            def.validate(&invalid).is_err(),
            "desktop.scroll ({label}) must be rejected: {invalid}"
        );
    }

    assert!(
        registry
            .validate_for_session("desktop.scroll", &json!({ "ref": "e2", "delta_y": 240 }))
            .is_ok()
    );
    assert!(
        registry
            .validate_for_session(
                "desktop.scroll",
                &json!({ "ref": "e2", "at": { "x": 1, "y": 2 }, "delta_y": 240 }),
            )
            .is_err()
    );

    let warn_unpinned = def.lint_warnings(&json!({ "delta_y": 120, "at": { "x": 5, "y": 5 } }));
    assert_eq!(
        warn_unpinned.len(),
        2,
        "unpinned scroll `at` should warn on coordinates and missing window size: {warn_unpinned:?}"
    );
    let warn_pinned = def.lint_warnings(&json!({
        "delta_y": 120,
        "at": { "x": 5, "y": 5, "window": { "width": 800, "height": 600 } }
    }));
    assert_eq!(
        warn_pinned.len(),
        1,
        "pinned `at` should emit only the coordinate advisory, not missing-window warning: {warn_pinned:?}"
    );
    assert!(
        !warn_pinned[0].contains("no `window` size"),
        "pinned `at` must not warn about missing window size: {warn_pinned:?}"
    );
    let warn_locator = def.lint_warnings(&json!({ "delta_y": 120, "automation_id": "list" }));
    assert!(warn_locator.is_empty(), "locator target must not warn");
}

#[test]
fn desktop_hover_validation_session_and_lint_warnings() {
    let registry = built_in_registry();
    let def = registry.get("desktop.hover").expect("desktop.hover");

    for valid in [
        json!({ "at": { "x": 10, "y": 20 } }),
        json!({ "automation_id": "menuItem" }),
        json!({ "name": "File", "role": "MenuItem" }),
    ] {
        assert!(
            def.validate(&valid).is_ok(),
            "expected valid desktop.hover args: {valid}"
        );
    }

    for (label, invalid) in [
        ("empty", json!({})),
        ("negative y", json!({ "at": { "x": 0, "y": -2 } })),
        (
            "at and locator",
            json!({ "at": { "x": 5, "y": 5 }, "name": "File" }),
        ),
        (
            "zero timeout",
            json!({ "automation_id": "btn", "timeout_ms": 0 }),
        ),
    ] {
        assert!(
            def.validate(&invalid).is_err(),
            "desktop.hover ({label}) must be rejected: {invalid}"
        );
    }

    assert!(
        registry
            .validate_for_session("desktop.hover", &json!({ "ref": "e3" }))
            .is_ok()
    );
    assert!(
        registry
            .validate_for_session("desktop.hover", &json!({ "ref": "e3", "name": "File" }))
            .is_err()
    );

    let warn_unpinned = def.lint_warnings(&json!({ "at": { "x": 5, "y": 5 } }));
    assert!(
        !warn_unpinned.is_empty(),
        "expected lint warning for unpinned hover `at`"
    );
}

#[test]
fn desktop_drag_validation_session_and_lint_warnings() {
    let registry = built_in_registry();
    let def = registry.get("desktop.drag").expect("desktop.drag");

    for valid in [
        json!({ "from": { "x": 10, "y": 20 }, "to": { "x": 100, "y": 120 } }),
        json!({
            "from": { "at": { "x": 10, "y": 20, "window": { "width": 800, "height": 600 } } },
            "to": { "automation_id": "dropZone" },
            "button": "right",
            "steps": 5,
            "duration_ms": 100
        }),
        json!({
            "from": { "name": "Handle", "role": "Thumb" },
            "to": { "x": 200, "y": 50, "window": { "width": 800, "height": 600 } },
            "button": "middle",
            "steps": 1,
            "duration_ms": 0
        }),
    ] {
        assert!(
            def.validate(&valid).is_ok(),
            "expected valid desktop.drag args: {valid}"
        );
    }

    for (label, invalid) in [
        ("missing to", json!({ "from": { "x": 1, "y": 1 } })),
        (
            "empty from",
            json!({ "from": {}, "to": { "x": 1, "y": 1 } }),
        ),
        (
            "only x without y",
            json!({ "from": { "x": 1 }, "to": { "x": 10, "y": 10 } }),
        ),
        (
            "negative x",
            json!({ "from": { "x": -1, "y": 0 }, "to": { "x": 10, "y": 10 } }),
        ),
        (
            "mixed x and at",
            json!({ "from": { "x": 1, "y": 1, "at": { "x": 2, "y": 2 } }, "to": { "x": 10, "y": 10 } }),
        ),
        (
            "mixed x and locator",
            json!({ "from": { "x": 1, "y": 1, "automation_id": "a" }, "to": { "x": 10, "y": 10 } }),
        ),
        (
            "zero steps",
            json!({ "from": { "x": 1, "y": 1 }, "to": { "x": 10, "y": 10 }, "steps": 0 }),
        ),
        (
            "excessive steps",
            json!({ "from": { "x": 1, "y": 1 }, "to": { "x": 10, "y": 10 }, "steps": 501 }),
        ),
        (
            "excessive duration_ms",
            json!({ "from": { "x": 1, "y": 1 }, "to": { "x": 10, "y": 10 }, "duration_ms": 60001 }),
        ),
        (
            "invalid button",
            json!({ "from": { "x": 1, "y": 1 }, "to": { "x": 10, "y": 10 }, "button": "double" }),
        ),
        (
            "zero timeout",
            json!({ "from": { "x": 1, "y": 1 }, "to": { "x": 10, "y": 10 }, "timeout_ms": 0 }),
        ),
    ] {
        assert!(
            def.validate(&invalid).is_err(),
            "desktop.drag ({label}) must be rejected: {invalid}"
        );
    }

    assert!(
        registry
            .validate_for_session(
                "desktop.drag",
                &json!({ "from": { "ref": "e1" }, "to": { "ref": "e2" } }),
            )
            .is_ok()
    );
    assert!(
        registry
            .validate_for_session(
                "desktop.drag",
                &json!({ "from": { "ref": "e1" }, "to": { "x": 20, "y": 30 } }),
            )
            .is_ok()
    );
    assert!(
        registry
            .validate_for_session(
                "desktop.drag",
                &json!({ "from": { "ref": "" }, "to": { "x": 20, "y": 30 } }),
            )
            .is_err()
    );
    assert!(
        registry
            .validate_for_session(
                "desktop.drag",
                &json!({ "from": { "ref": "e1", "x": 1, "y": 2 }, "to": { "x": 20, "y": 30 } }),
            )
            .is_err()
    );

    let warn_raw = def.lint_warnings(&json!({
        "from": { "x": 1, "y": 2 },
        "to": { "x": 10, "y": 20 }
    }));
    assert_eq!(
        warn_raw.len(),
        4,
        "both unpinned endpoints should emit coordinate + missing-window warnings: {warn_raw:?}"
    );

    let warn_pinned = def.lint_warnings(&json!({
        "from": { "x": 1, "y": 2, "window": { "width": 800, "height": 600 } },
        "to": { "automation_id": "dropZone" }
    }));
    assert_eq!(
        warn_pinned.len(),
        1,
        "pinned `from` + locator `to` should emit only 1 coordinate advisory: {warn_pinned:?}"
    );
    assert!(
        !warn_pinned[0].contains("no `window` size"),
        "pinned `from` must not warn about missing window size: {warn_pinned:?}"
    );

    let warn_locators = def.lint_warnings(&json!({
        "from": { "automation_id": "dragSource" },
        "to": { "automation_id": "dropZone" }
    }));
    assert!(
        warn_locators.is_empty(),
        "locator-to-locator drag must emit zero lint warnings: {warn_locators:?}"
    );
}

#[test]
fn desktop_clipboard_list_and_focus_window_validation() {
    let registry = built_in_registry();

    let set_clip = registry
        .get("desktop.set_clipboard")
        .expect("desktop.set_clipboard");
    assert!(set_clip.validate(&json!({ "text": "hello" })).is_ok());
    assert!(set_clip.validate(&json!({ "text": "" })).is_ok());
    assert!(set_clip.validate(&json!({})).is_err());
    assert!(
        set_clip
            .validate(&json!({ "text": "a", "timeout_ms": 0 }))
            .is_err()
    );

    let read_clip = registry
        .get("desktop.read_clipboard")
        .expect("desktop.read_clipboard");
    assert!(read_clip.validate(&json!({})).is_ok());
    assert!(read_clip.validate(&json!({ "timeout_ms": 500 })).is_ok());
    assert!(read_clip.validate(&json!({ "timeout_ms": 0 })).is_err());
    assert!(read_clip.validate(&json!({ "extra": true })).is_err());

    let list_win = registry
        .get("desktop.list_windows")
        .expect("desktop.list_windows");
    assert!(list_win.validate(&json!({})).is_ok());
    assert!(
        list_win
            .validate(&json!({
                "title_contains": "Editor",
                "executable": "code.exe",
                "limit": 10
            }))
            .is_ok()
    );
    assert!(
        list_win
            .validate(&json!({ "title_contains": "   " }))
            .is_err()
    );
    assert!(list_win.validate(&json!({ "executable": "" })).is_err());
    assert!(list_win.validate(&json!({ "limit": 0 })).is_err());
    assert!(list_win.validate(&json!({ "extra": true })).is_err());

    let focus_win = registry
        .get("desktop.focus_window")
        .expect("desktop.focus_window");
    for valid in [
        json!({ "pid": 42 }),
        json!({ "hwnd": 1024 }),
        json!({ "title_contains": "Main" }),
        json!({ "executable": "notepad.exe" }),
    ] {
        assert!(
            focus_win.validate(&valid).is_ok(),
            "expected valid desktop.focus_window args: {valid}"
        );
    }
    for (label, invalid) in [
        ("empty", json!({})),
        ("zero pid", json!({ "pid": 0 })),
        ("zero hwnd", json!({ "hwnd": 0 })),
        ("blank title", json!({ "title_contains": "  " })),
        ("blank executable", json!({ "executable": "" })),
        ("zero timeout", json!({ "pid": 42, "timeout_ms": 0 })),
    ] {
        assert!(
            focus_win.validate(&invalid).is_err(),
            "desktop.focus_window ({label}) must be rejected: {invalid}"
        );
    }
}

#[test]
fn desktop_set_clipboard_args_are_redacted_while_preserving_placeholders() {
    let registry = built_in_registry();

    // Runtime args redaction always masks non-empty text (including placeholders).
    let runtime_literal = registry.redact_step_args(
        "desktop.set_clipboard",
        &json!({ "text": "super-secret-value" }),
    );
    assert_eq!(runtime_literal["text"], json!("***"));

    let runtime_placeholder = registry.redact_step_args(
        "desktop.set_clipboard",
        &json!({ "text": "${env:API_KEY}" }),
    );
    assert_eq!(runtime_placeholder["text"], json!("***"));

    let runtime_empty = registry.redact_step_args("desktop.set_clipboard", &json!({ "text": "" }));
    assert_eq!(runtime_empty["text"], json!("***"));

    // Template args redaction masks literal & mixed strings but preserves whole placeholders.
    let tmpl_literal = registry.redact_template_args(
        "desktop.set_clipboard",
        &json!({ "text": "super-secret-value" }),
    );
    assert_eq!(tmpl_literal["text"], json!("***"));

    let tmpl_env = registry.redact_template_args(
        "desktop.set_clipboard",
        &json!({ "text": "${env:API_KEY}" }),
    );
    assert_eq!(tmpl_env["text"], json!("${env:API_KEY}"));

    let tmpl_var =
        registry.redact_template_args("desktop.set_clipboard", &json!({ "text": "${clip_token}" }));
    assert_eq!(tmpl_var["text"], json!("${clip_token}"));

    let tmpl_mixed = registry.redact_template_args(
        "desktop.set_clipboard",
        &json!({ "text": "Bearer ${env:API_KEY}" }),
    );
    assert_eq!(tmpl_mixed["text"], json!("***"));
}

#[cfg(windows)]
fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

#[cfg(windows)]
fn run_da(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(da());
    cmd.current_dir(dir).args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to run the da binary")
}

#[cfg(windows)]
fn json_stdout(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "expected valid JSON on stdout: {err}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

#[cfg(windows)]
fn find_csc() -> PathBuf {
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    for candidate in [
        system_root.join(r"Microsoft.NET\Framework64\v4.0.30319\csc.exe"),
        system_root.join(r"Microsoft.NET\Framework\v4.0.30319\csc.exe"),
        PathBuf::from("csc.exe"),
    ] {
        if candidate.is_file() || candidate == Path::new("csc.exe") {
            return candidate;
        }
    }
    panic!("could not locate Windows csc.exe");
}

#[cfg(windows)]
const PRIMITIVES_FIXTURE_CS: &str = r#"
using System;
using System.Drawing;
using System.Windows.Forms;

public class PrimitivesForm : Form {
    private readonly Label _statusLabel;
    private readonly Label _scrollLabel;
    private readonly Label _dragLabel;
    private readonly Label _clickLabel;
    private readonly Panel _surface;
    private int _wheelTotal = 0;
    private int _clickCount = 0;
    private bool _sawCtrlClick = false;
    private bool _dragging = false;
    private Point _dragStart = Point.Empty;

    public PrimitivesForm(string title, int x, int y, string tagText) {
        this.Text = title;
        this.ClientSize = new Size(420, 300);
        this.FormBorderStyle = FormBorderStyle.FixedSingle;
        this.MaximizeBox = false;
        this.MinimizeBox = false;
        this.StartPosition = FormStartPosition.Manual;
        this.Location = new Point(x, y);
        this.BackColor = Color.FromArgb(245, 245, 250);

        _statusLabel = new Label();
        _statusLabel.Name = "statusLabel";
        _statusLabel.Text = "Tag:" + tagText;
        _statusLabel.Location = new Point(16, 12);
        _statusLabel.Size = new Size(380, 22);
        this.Controls.Add(_statusLabel);

        _scrollLabel = new Label();
        _scrollLabel.Name = "scrollLabel";
        _scrollLabel.Text = "Scroll:0";
        _scrollLabel.Location = new Point(16, 38);
        _scrollLabel.Size = new Size(380, 22);
        this.Controls.Add(_scrollLabel);

        _dragLabel = new Label();
        _dragLabel.Name = "dragLabel";
        _dragLabel.Text = "Drag:none";
        _dragLabel.Location = new Point(16, 64);
        _dragLabel.Size = new Size(380, 22);
        this.Controls.Add(_dragLabel);

        _clickLabel = new Label();
        _clickLabel.Name = "clickLabel";
        _clickLabel.Text = "Clicks:0|Ctrl:False";
        _clickLabel.Location = new Point(16, 90);
        _clickLabel.Size = new Size(380, 22);
        this.Controls.Add(_clickLabel);

        _surface = new Panel();
        _surface.Name = "surfacePanel";
        _surface.AccessibleName = "Interactive Surface";
        _surface.Location = new Point(16, 120);
        _surface.Size = new Size(380, 160);
        _surface.BackColor = Color.FromArgb(210, 225, 245);

        _surface.MouseMove += (s, e) => {
            if (!_dragging) {
                _statusLabel.Text = "Hover:" + e.X + "," + e.Y;
            }
        };
        _surface.MouseWheel += (s, e) => {
            _wheelTotal += e.Delta;
            _scrollLabel.Text = "Scroll:" + _wheelTotal;
        };
        this.MouseWheel += (s, e) => {
            _wheelTotal += e.Delta;
            _scrollLabel.Text = "Scroll:" + _wheelTotal;
        };
        _surface.MouseDown += (s, e) => {
            if (e.Button == MouseButtons.Left) {
                _dragging = true;
                _dragStart = e.Location;
                _clickCount++;
                if ((Control.ModifierKeys & Keys.Control) == Keys.Control) {
                    _sawCtrlClick = true;
                }
                _clickLabel.Text = "Clicks:" + _clickCount + "|Ctrl:" + _sawCtrlClick;
            }
        };
        _surface.MouseUp += (s, e) => {
            if (_dragging && e.Button == MouseButtons.Left) {
                _dragging = false;
                if (Math.Abs(e.X - _dragStart.X) > 20 || Math.Abs(e.Y - _dragStart.Y) > 20) {
                    _dragLabel.Text = "Dragged:" + _dragStart.X + "," + _dragStart.Y + "->" + e.X + "," + e.Y;
                }
            }
        };
        this.Controls.Add(_surface);
    }

    [STAThread]
    public static void Main(string[] args) {
        string title = "DA Primitives Fixture";
        string tagText = "A";
        int x = 80;
        int y = 80;
        for (int i = 0; i < args.Length; i++) {
            if (args[i] == "--title" && i + 1 < args.Length) title = args[++i];
            else if (args[i] == "--tag" && i + 1 < args.Length) tagText = args[++i];
            else if (args[i] == "--x" && i + 1 < args.Length) int.TryParse(args[++i], out x);
            else if (args[i] == "--y" && i + 1 < args.Length) int.TryParse(args[++i], out y);
        }
        Application.EnableVisualStyles();
        Application.Run(new PrimitivesForm(title, x, y, tagText));
    }
}
"#;

#[cfg(windows)]
fn compile_primitives_fixture(dir: &Path) -> PathBuf {
    let cs = dir.join("primitives_fixture.cs");
    let exe = dir.join("primitives_fixture.exe");
    std::fs::write(&cs, PRIMITIVES_FIXTURE_CS).expect("write primitives fixture cs");
    let output = Command::new(find_csc())
        .args([
            "/nologo",
            "/target:winexe",
            "/r:System.Windows.Forms.dll",
            "/r:System.Drawing.dll",
            &format!("/out:{}", exe.display()),
            cs.to_str().expect("utf8 cs path"),
        ])
        .output()
        .expect("invoke csc.exe");
    assert!(
        output.status.success(),
        "csc.exe failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    exe
}

#[cfg(windows)]
#[test]
fn desktop_windows_clipboard_roundtrip_and_secret_redaction() {
    let _guard = desktop_test_guard();
    let dir = TempDir::new("desktop-win-clipboard");
    let marker = format!("DA-CLIP-MARKER-{}", std::process::id());
    let secret = format!("DA-CLIP-SECRET-{}", std::process::id());
    let case_path = dir.path().join("clipboard.yaml");

    std::fs::write(
        &case_path,
        format!(
            "\
name: Clipboard roundtrip and secret redaction
steps:
  - desktop.read_clipboard: {{}}
    save:
      original_clip: $.text
  - desktop.set_clipboard:
      text: \"{marker}\"
    expect:
      - path: \"$.set\"
        equals: true
  - desktop.read_clipboard: {{}}
    expect:
      - path: \"$.text\"
        equals: \"{marker}\"
  - desktop.set_clipboard:
      text: \"${{env:DA_CLIP_TEST_SECRET}}\"
    expect:
      - path: \"$.set\"
        equals: true
      - path: \"$.characters\"
        equals: {}
  - desktop.read_clipboard: {{}}
  - desktop.set_clipboard:
      text: \"${{original_clip}}\"
",
            secret.chars().count()
        ),
    )
    .expect("write clipboard case");

    let output = run_da(
        dir.path(),
        &[
            "run",
            "--output",
            "json",
            "--no-bundle",
            case_path.to_str().expect("utf8 case path"),
        ],
        &[("DA_CLIP_TEST_SECRET", &secret)],
    );
    let report = json_stdout(&output);
    assert!(
        output.status.success(),
        "clipboard roundtrip failed: {report}"
    );
    assert_eq!(report["summary"]["cases_passed"], 1);
    let steps = report["cases"][0]["steps"].as_array().expect("steps array");
    // Step args for `desktop.set_clipboard` must always be redacted, even for non-secret literals.
    assert_eq!(steps[1]["args"]["text"], json!("***"));
    assert_eq!(steps[3]["args"]["text"], json!("***"));
    // Secret read back from the OS clipboard must be redacted in the JSON report.
    assert_eq!(steps[4]["result"]["text"], json!("***"));
    let report_text = report.to_string();
    assert!(
        !report_text.contains(&secret),
        "clipboard secret leaked into JSON report: {report_text}"
    );
}

#[cfg(windows)]
#[test]
fn desktop_windows_list_windows_fullscreen_attach_and_unmasked_opt_in() {
    let _guard = desktop_test_guard();
    let dir = TempDir::new("desktop-win-screen");
    let exe = compile_primitives_fixture(dir.path());
    let title = format!("DA ScreenFixture {}", std::process::id());
    let child = Command::new(&exe)
        .args([
            "--title", &title, "--tag", "Screen", "--x", "40", "--y", "40",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn screen fixture window");
    let child_pid = child.id();
    let _child_guard = ProcessGuard(Some(child));

    // Wait briefly for the WinForms window to appear so `desktop.list_windows` is deterministic
    // even on an isolated desktop with zero pre-existing windows.
    let case_path = dir.path().join("fullscreen.yaml");
    std::fs::write(
        &case_path,
        format!(
            "\
name: List windows and full-screen attach
steps:
  - desktop.list_windows:
      title_contains: \"{title}\"
      limit: 10
    retry:
      until:
        - path: \"$.count\"
          gt: 0
      interval_ms: 100
      timeout_ms: 10000
    expect:
      - path: \"$.count\"
        gt: 0
  - desktop.attach:
      screen: true
      mask_inputs: false
    expect:
      - path: \"$.screen\"
        equals: true
      - path: \"$.mask_inputs\"
        equals: false
      - path: \"$.window.width\"
        gt: 0
      - path: \"$.window.height\"
        gt: 0
  - desktop.screenshot:
      path: screen-masked-default.png
    expect:
      - path: \"$.masked_inputs\"
        equals: true
  - desktop.screenshot:
      path: screen-unmasked.png
      mask_inputs: false
    expect:
      - path: \"$.masked_inputs\"
        equals: false
"
        ),
    )
    .expect("write fullscreen case");

    let output = run_da(
        dir.path(),
        &[
            "run",
            "--output",
            "json",
            "--no-bundle",
            case_path.to_str().expect("utf8 case path"),
        ],
        &[],
    );
    let report = json_stdout(&output);
    let case_res = &report["cases"][0];
    let steps = case_res["steps"].as_array().expect("steps array");
    assert_eq!(steps[0]["status"], json!("passed"), "{report}");
    assert_eq!(steps[1]["status"], json!("passed"), "{report}");
    assert_eq!(case_res["local_only"], true);

    let windows = steps[0]["result"]["windows"]
        .as_array()
        .expect("windows array");
    assert!(!windows.is_empty());
    assert!(
        windows
            .iter()
            .any(|w| w["pid"].as_u64() == Some(u64::from(child_pid))),
        "expected spawned fixture PID {child_pid} in desktop.list_windows: {windows:?}"
    );
    for win in windows {
        assert!(win["pid"].as_u64().unwrap_or(0) > 0, "{win}");
        assert!(win["hwnd"].as_i64().unwrap_or(0) != 0, "{win}");
        assert!(win["bounds"]["width"].as_i64().unwrap_or(0) > 0, "{win}");
        assert!(win["bounds"]["height"].as_i64().unwrap_or(0) > 0, "{win}");
        assert!(win["active"].is_boolean(), "{win}");
    }

    let screen_shot_blocked_locally = !output.status.success()
        && std::env::var_os("CI").is_none()
        && steps[2]["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("StretchBltIsZero"));

    if screen_shot_blocked_locally {
        assert_eq!(steps[2]["error"]["kind"], json!("environment"), "{report}");
        assert!(
            steps[2]["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("unlocked active interactive desktop"),
            "{report}"
        );
    } else {
        assert!(
            output.status.success(),
            "full-screen desktop attach case failed: {report}"
        );
        assert!(dir.path().join("screen-masked-default.png").is_file());
        assert!(dir.path().join("screen-unmasked.png").is_file());
    }

    // Also verify window-bound `desktop.attach { mask_inputs: false }` + default-masked and
    // explicit-unmasked `desktop.screenshot` (PrintWindow works on both locked and unlocked hosts).
    let win_case = dir.path().join("window-mask-optin.yaml");
    std::fs::write(
        &win_case,
        format!(
            "\
name: Window attach mask_inputs opt-in
steps:
  - desktop.attach:
      pid: {child_pid}
      title_contains: \"{title}\"
      mask_inputs: false
    expect:
      - path: \"$.screen\"
        equals: false
      - path: \"$.mask_inputs\"
        equals: false
  - desktop.screenshot:
      path: win-masked-default.png
    expect:
      - path: \"$.masked_inputs\"
        equals: true
  - desktop.screenshot:
      path: win-unmasked.png
      mask_inputs: false
    expect:
      - path: \"$.masked_inputs\"
        equals: false
"
        ),
    )
    .expect("write window mask opt-in case");
    let win_out = run_da(
        dir.path(),
        &[
            "run",
            "--output",
            "json",
            "--no-bundle",
            win_case.to_str().expect("utf8 win case path"),
        ],
        &[],
    );
    let win_report = json_stdout(&win_out);
    assert!(
        win_out.status.success(),
        "window attach mask_inputs opt-in case failed: {win_report}"
    );
    assert!(dir.path().join("win-masked-default.png").is_file());
    assert!(dir.path().join("win-unmasked.png").is_file());
}

#[cfg(windows)]
fn is_locked_desktop_sendinput_error(step_json: &Value) -> bool {
    step_json["step"]["error"]["message"]
        .as_str()
        .is_some_and(|msg| msg.contains("Windows blocked SendInput"))
}

#[cfg(windows)]
#[test]
fn desktop_windows_focus_window_hover_scroll_drag_and_ctrl_triple_click() {
    let _guard = desktop_test_guard();
    let dir = TempDir::new("desktop-win-primitives-live");
    let exe = compile_primitives_fixture(dir.path());
    let title_a = format!("DA PrimA {}", std::process::id());
    let title_b = format!("DA PrimB {}", std::process::id());

    // Spawn an external second window (Window B) to test `list_windows` + `focus_window`
    // switching without transferring ownership away from Window A.
    let ext_child = Command::new(&exe)
        .args([
            "--title", &title_b, "--tag", "WindowB", "--x", "520", "--y", "80",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn external window B");
    let ext_pid = ext_child.id();
    let mut ext_guard = ProcessGuard(Some(ext_child));

    let started = json_stdout(&run_da(
        dir.path(),
        &["session", "start", "--output", "json"],
        &[],
    ));
    let session_id = started["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let launch = json_stdout(&run_da(
        dir.path(),
        &[
            "session",
            "step",
            &session_id,
            "desktop.launch",
            "--output",
            "json",
            "--with",
            &json!({
                "command": exe,
                "args": ["--title", title_a, "--tag", "WindowA", "--x", "60", "--y", "80"],
                "window_title_contains": title_a,
                "timeout_ms": 15000
            })
            .to_string(),
        ],
        &[],
    ));
    assert!(launch["ok"].as_bool().unwrap_or(false), "{launch}");

    // 1. Focus Window B via `desktop.focus_window` and confirm `desktop.read` reads Window B.
    let focus_b = json_stdout(&run_da(
        dir.path(),
        &[
            "session",
            "step",
            &session_id,
            "desktop.focus_window",
            "--output",
            "json",
            "--with",
            &json!({ "pid": ext_pid, "title_contains": title_b, "timeout_ms": 10000 }).to_string(),
        ],
        &[],
    ));
    assert!(focus_b["ok"].as_bool().unwrap_or(false), "{focus_b}");
    assert_eq!(focus_b["step"]["result"]["pid"], json!(ext_pid));

    let read_b = json_stdout(&run_da(
        dir.path(),
        &[
            "session",
            "step",
            &session_id,
            "desktop.read",
            "--output",
            "json",
            "--with",
            &json!({ "automation_id": "statusLabel" }).to_string(),
        ],
        &[],
    ));
    assert_eq!(read_b["step"]["result"]["name"], json!("Tag:WindowB"));

    // 2. Switch back to Window A via `desktop.focus_window`.
    let focus_a = json_stdout(&run_da(
        dir.path(),
        &[
            "session",
            "step",
            &session_id,
            "desktop.focus_window",
            "--output",
            "json",
            "--with",
            &json!({ "title_contains": title_a, "timeout_ms": 10000 }).to_string(),
        ],
        &[],
    ));
    assert!(focus_a["ok"].as_bool().unwrap_or(false), "{focus_a}");

    // 3. `desktop.list_windows` finds both Window A and Window B when filtered by common prefix.
    let listed = json_stdout(&run_da(
        dir.path(),
        &[
            "session",
            "step",
            &session_id,
            "desktop.list_windows",
            "--output",
            "json",
            "--with",
            &json!({ "title_contains": "DA Prim" }).to_string(),
        ],
        &[],
    ));
    assert!(listed["ok"].as_bool().unwrap_or(false), "{listed}");
    assert!(
        listed["step"]["result"]["count"].as_u64().unwrap_or(0) >= 2,
        "expected both Window A and Window B in list_windows: {listed}"
    );

    // 4. `desktop.hover` over surfacePanel. On unlocked interactive desktops (including CI),
    // verify real WinForms mouse events across hover, scroll, drag, and Ctrl+triple-click.
    // On a locked local workstation where Windows blocks SendInput with ERROR_ACCESS_DENIED,
    // verify every SendInput-backed primitive surfaces the actionable UIPI/locked-desktop error.
    let hover = json_stdout(&run_da(
        dir.path(),
        &[
            "session",
            "step",
            &session_id,
            "desktop.hover",
            "--output",
            "json",
            "--with",
            &json!({ "automation_id": "surfacePanel" }).to_string(),
        ],
        &[],
    ));
    let send_input_blocked_locally = !hover["ok"].as_bool().unwrap_or(false)
        && std::env::var_os("CI").is_none()
        && is_locked_desktop_sendinput_error(&hover);

    let surf_read = json_stdout(&run_da(
        dir.path(),
        &[
            "session",
            "step",
            &session_id,
            "desktop.read",
            "--output",
            "json",
            "--with",
            &json!({ "automation_id": "surfacePanel" }).to_string(),
        ],
        &[],
    ));
    let sb = &surf_read["step"]["result"]["bounds"];
    let sx = sb["x"].as_i64().unwrap();
    let sy = sb["y"].as_i64().unwrap();

    if send_input_blocked_locally {
        let scroll = json_stdout(&run_da(
            dir.path(),
            &[
                "session",
                "step",
                &session_id,
                "desktop.scroll",
                "--output",
                "json",
                "--with",
                &json!({ "automation_id": "surfacePanel", "delta_y": 240 }).to_string(),
            ],
            &[],
        ));
        assert!(is_locked_desktop_sendinput_error(&scroll), "{scroll}");

        let drag = json_stdout(&run_da(
            dir.path(),
            &[
                "session",
                "step",
                &session_id,
                "desktop.drag",
                "--output",
                "json",
                "--with",
                &json!({
                    "from": { "x": sx + 30, "y": sy + 40 },
                    "to": { "x": sx + 220, "y": sy + 100 },
                    "button": "left",
                    "steps": 6,
                    "duration_ms": 60
                })
                .to_string(),
            ],
            &[],
        ));
        assert!(is_locked_desktop_sendinput_error(&drag), "{drag}");

        let triple_click = json_stdout(&run_da(
            dir.path(),
            &[
                "session",
                "step",
                &session_id,
                "desktop.click",
                "--output",
                "json",
                "--with",
                &json!({
                    "automation_id": "surfacePanel",
                    "button": "triple",
                    "modifiers": ["ctrl"]
                })
                .to_string(),
            ],
            &[],
        ));
        assert!(
            is_locked_desktop_sendinput_error(&triple_click),
            "{triple_click}"
        );
    } else {
        assert!(hover["ok"].as_bool().unwrap_or(false), "{hover}");
        let after_hover = json_stdout(&run_da(
            dir.path(),
            &[
                "session",
                "step",
                &session_id,
                "desktop.read",
                "--output",
                "json",
                "--with",
                &json!({ "automation_id": "statusLabel" }).to_string(),
            ],
            &[],
        ));
        assert!(
            after_hover["step"]["result"]["name"]
                .as_str()
                .unwrap_or_default()
                .starts_with("Hover:"),
            "expected Hover status update: {after_hover}"
        );

        // 5. `desktop.scroll` down (delta_y: 240 -> negative Win32 wheel delta) updates scrollLabel.
        let scroll = json_stdout(&run_da(
            dir.path(),
            &[
                "session",
                "step",
                &session_id,
                "desktop.scroll",
                "--output",
                "json",
                "--with",
                &json!({ "automation_id": "surfacePanel", "delta_y": 240 }).to_string(),
            ],
            &[],
        ));
        assert!(scroll["ok"].as_bool().unwrap_or(false), "{scroll}");
        let after_scroll = json_stdout(&run_da(
            dir.path(),
            &[
                "session",
                "step",
                &session_id,
                "desktop.read",
                "--output",
                "json",
                "--with",
                &json!({ "automation_id": "scrollLabel" }).to_string(),
            ],
            &[],
        ));
        let scroll_text = after_scroll["step"]["result"]["name"]
            .as_str()
            .unwrap_or_default();
        assert!(
            scroll_text.starts_with("Scroll:-"),
            "expected negative Win32 wheel delta for positive delta_y, got: {after_scroll}"
        );

        // 6. Run `desktop.drag` across surfacePanel.
        let drag = json_stdout(&run_da(
            dir.path(),
            &[
                "session",
                "step",
                &session_id,
                "desktop.drag",
                "--output",
                "json",
                "--with",
                &json!({
                    "from": { "x": sx + 30, "y": sy + 40 },
                    "to": { "x": sx + 220, "y": sy + 100 },
                    "button": "left",
                    "steps": 6,
                    "duration_ms": 60
                })
                .to_string(),
            ],
            &[],
        ));
        assert!(drag["ok"].as_bool().unwrap_or(false), "{drag}");
        let after_drag = json_stdout(&run_da(
            dir.path(),
            &[
                "session",
                "step",
                &session_id,
                "desktop.read",
                "--output",
                "json",
                "--with",
                &json!({ "automation_id": "dragLabel" }).to_string(),
            ],
            &[],
        ));
        assert!(
            after_drag["step"]["result"]["name"]
                .as_str()
                .unwrap_or_default()
                .starts_with("Dragged:"),
            "expected Dragged status update: {after_drag}"
        );

        // 7. `desktop.click` with `button: "triple"` and `modifiers: ["ctrl"]`.
        let triple_click = json_stdout(&run_da(
            dir.path(),
            &[
                "session",
                "step",
                &session_id,
                "desktop.click",
                "--output",
                "json",
                "--with",
                &json!({
                    "automation_id": "surfacePanel",
                    "button": "triple",
                    "modifiers": ["ctrl"]
                })
                .to_string(),
            ],
            &[],
        ));
        assert!(
            triple_click["ok"].as_bool().unwrap_or(false),
            "{triple_click}"
        );
        assert_eq!(triple_click["step"]["result"]["button"], json!("triple"));
        assert_eq!(triple_click["step"]["result"]["modifiers"], json!(["ctrl"]));

        let after_triple = json_stdout(&run_da(
            dir.path(),
            &[
                "session",
                "step",
                &session_id,
                "desktop.read",
                "--output",
                "json",
                "--with",
                &json!({ "automation_id": "clickLabel" }).to_string(),
            ],
            &[],
        ));
        let click_text = after_triple["step"]["result"]["name"]
            .as_str()
            .unwrap_or_default();
        assert!(
            click_text.contains("|Ctrl:True"),
            "expected Ctrl modifier held during click: {after_triple}"
        );
        let click_count: u32 = click_text
            .strip_prefix("Clicks:")
            .and_then(|rest| rest.split('|').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        // Drag added 1 MouseDown and triple click added 3 more (>= 4 total).
        assert!(
            click_count >= 4,
            "expected drag + triple click to register >= 4 MouseDown events, got {click_text}"
        );
    }

    // 8. Stop session: must close owned Window A while leaving external Window B alive!
    let stopped = json_stdout(&run_da(
        dir.path(),
        &["session", "stop", &session_id, "--output", "json"],
        &[],
    ));
    assert!(stopped["ok"].as_bool().unwrap_or(false), "{stopped}");
    assert!(
        ext_guard
            .0
            .as_mut()
            .expect("ext child")
            .try_wait()
            .expect("try_wait")
            .is_none(),
        "stopping desktop session must NEVER terminate unowned window focused via desktop.focus_window"
    );
}

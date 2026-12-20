//! The `browser.*` steps: drive one Chrome page across a case.
//!
//! The first `browser.open` of a case creates a [`BrowserSession`] through the
//! session contract. Every later step of the same case asks [`Sessions`] for the
//! same session, so it sees the page the first step opened; the runner closes
//! the browser when the case ends, whatever the case's result was.
//!
//! A case either starts its own browser or, with `connect`, drives a browser the
//! user already runs with a debug port. The connected browser is never closed:
//! only the tabs this case opened and the tabs its pages opened are.
//!
//! A page action such as `<a target="_blank">` or `window.open` opens a tab the
//! session does not follow by itself; `browser.switch_tab` moves the session to
//! one of them. [`tabs`] keeps the set of tabs this case owns, which is also the
//! set teardown closes.
//!
//! Locators are deterministic on purpose: a CSS selector, an XPath expression,
//! visible text or an accessibility role and name, never a coordinate or a
//! screenshot. Element lookup waits for the element to appear and to be visible,
//! so a step does not race the page's own scripts.
//!
//! The protocol lives in [`cdp`], the process in [`launch`], the loopback
//! DevTools lookup in [`connect`], and the `browser.network` observer in
//! [`network`]; this module turns their messages into step results and step
//! errors.

pub(crate) mod cdp;
pub(crate) mod connect;
pub(crate) mod launch;
mod mock;
mod network;
mod snapshot;
mod synthesis;
mod tabs;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use schemars::{JsonSchema, schema_for};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use self::cdp::{
    CdpError, Connection, Deadline, DialogPolicy, DialogWatch, OpenedDialog, RemoteResult,
};
use self::connect::{ConnectTarget, Endpoint};
use self::launch::Launched;
use crate::core::paths;
use crate::core::registry::{
    Registry, SessionDefinition, StepDefinition, StepError, allow_retry, disallow_retry,
};
use crate::core::session::{
    Evidence, MaskedSomCapture, MaskedSomMark, MaskedViewportCapture, Session, Sessions,
    SynthesizedTarget,
};
use crate::drivers::vision::{self, ImageLocator, OcrLocator, VisionOffset, ocr};

/// Session kind the browser steps share.
pub const SESSION_KIND: &str = "browser";

/// Default browser context name used when `browser.open.context` is omitted.
const DEFAULT_CONTEXT_NAME: &str = "default";

/// Validates a named browser context identifier (`^[A-Za-z0-9_-]+$`).
fn validate_context_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(format!(
            "invalid arguments: `context` must be non-empty ASCII letters, digits, `-`, or `_`, got `{name}`"
        ));
    }
    Ok(())
}

/// Step names, in the order they are registered.
pub const STEP_NAMES: [&str; 20] = [
    "browser.open",
    "browser.click",
    "browser.type",
    "browser.upload",
    "browser.press",
    "browser.wait",
    "browser.read",
    "browser.screenshot",
    "browser.set_cookies",
    "browser.save_state",
    "browser.switch_tab",
    "browser.scroll",
    "browser.hover",
    "browser.drag",
    "browser.set_clipboard",
    "browser.read_clipboard",
    "browser.select",
    "browser.mock",
    "browser.switch_context",
    "browser.close_context",
];

const DEFAULT_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_NAVIGATION_TIMEOUT_MS: u64 = 30_000;

/// Environment variable that overrides the default navigation budget.
const NAVIGATION_TIMEOUT_ENV: &str = "DA_BROWSER_NAVIGATION_TIMEOUT_MS";

/// Environment variable that overrides the browser launch budget.
const LAUNCH_TIMEOUT_ENV: &str = "DA_BROWSER_LAUNCH_TIMEOUT_MS";
/// Optional loopback DevTools endpoint (`http://127.0.0.1:<port>`) of a warm
/// headless Chrome pool. When set and `browser.open` launches an ephemeral
/// headless session (`headless: true`, no `profile`, no `connect`), `da`
/// allocates an isolated CDP `BrowserContext` on that warm browser and disposes
/// only that context and its tabs on teardown.
const POOL_ENDPOINT_ENV: &str = "DA_BROWSER_POOL_ENDPOINT";
const DEFAULT_WIDTH: u32 = 1280;
const DEFAULT_HEIGHT: u32 = 800;
/// How long starting the browser and opening its page may take.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum number of fresh browser launches tried when post-startup connect/attach stalls.
const MAX_LAUNCH_ATTEMPTS: usize = 2;
/// How often an element or URL is looked at again.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Registers every browser step and the network observer.
pub fn register(registry: &mut Registry) -> Result<(), String> {
    for definition in [
        open_step()?,
        click_step()?,
        type_step()?,
        upload_step()?,
        press_step()?,
        wait_step(
            STEP_NAMES[5],
            "Waits for the element the locator names, or for the URL to contain `url_contains`, and returns the `url`.",
            validate_wait,
            run_wait,
        )?,
        read_step()?,
        screenshot_step()?,
        set_cookies_step()?,
        save_state_step()?,
        switch_tab_step()?,
        scroll_step()?,
        hover_step()?,
        drag_step()?,
        set_clipboard_step()?,
        read_clipboard_step()?,
        select_step()?,
        mock_step()?,
        switch_context_step()?,
        close_context_step()?,
    ] {
        registry.register(definition)?;
    }
    network::register(registry)?;
    registry.register_session(SessionDefinition {
        kind: SESSION_KIND,
        reattach: BrowserSessionPool::reattach_boxed,
        dispose_handle: BrowserSessionPool::dispose_handle,
    })?;
    registry.register_session_validator("browser.click", validate_click_session)?;
    registry.register_session_validator("browser.type", validate_type_session)?;
    registry.register_session_validator("browser.select", validate_select_session)?;
    registry.register_session_validator("browser.upload", validate_upload_session)?;
    registry.register_session_validator("browser.wait", validate_wait_session)?;
    registry.register_session_validator("browser.read", validate_read_session)?;
    registry.register_session_validator("browser.scroll", validate_scroll_session)?;
    registry.register_session_validator("browser.hover", validate_hover_session)?;
    registry.register_session_validator("browser.drag", validate_drag_session)?;
    registry.register_arg_redactor("browser.set_cookies", redact_set_cookies_args)?;
    registry.register_arg_redactor("browser.mock", mock::redact_mock_args)?;
    Ok(())
}

/// Default HTML attribute matched by `testid` locators.
const DEFAULT_TESTID_ATTRIBUTE: &str = "data-testid";

/// CDP `Browser.PermissionType` values accepted by `browser.open.permissions`.
const EMULATION_PERMISSIONS: [&str; 19] = [
    "geolocation",
    "notifications",
    "clipboardReadWrite",
    "clipboardSanitizedWrite",
    "midi",
    "midiSysex",
    "audioCapture",
    "videoCapture",
    "backgroundSync",
    "sensors",
    "accessibilityEvents",
    "paymentHandler",
    "idleDetection",
    "periodicBackgroundSync",
    "wakeLockScreen",
    "wakeLockSystem",
    "nfc",
    "storageAccess",
    "topLevelStorageAccess",
];

/// Builds `browser.open`, whose `context`, `incognito`, `connect`, `profile`,
/// `storage_state`, and emulation options have self-contained JSON schemas without `$defs`.
fn open_step() -> Result<StepDefinition, String> {
    let mut definition = step::<OpenArgs>(
        STEP_NAMES[0],
        "Opens `url` in the named browser context (`context`, default `\"default\"`), in a named persistent profile when `profile` is given, in an isolated incognito CDP BrowserContext when `incognito: true`, or in a browser the user already runs when `connect` is given, and returns the page's `url` and `title`. Supports optional `storage_state` and device/UA/locale/timezone/geolocation/permissions emulation for `da`-launched browsers.",
        validate_open,
        run_open,
    )?;
    string_property(&mut definition.args_schema, "context");
    boolean_property(&mut definition.args_schema, "incognito");
    string_property(&mut definition.args_schema, "connect");
    string_property(&mut definition.args_schema, "profile");
    string_property(&mut definition.args_schema, "storage_state");
    string_property(&mut definition.args_schema, "testid_attribute");
    string_property(&mut definition.args_schema, "user_agent");
    number_property(&mut definition.args_schema, "device_scale_factor");
    boolean_property(&mut definition.args_schema, "mobile");
    string_property(&mut definition.args_schema, "locale");
    string_property(&mut definition.args_schema, "timezone");
    apply_allowed_origins_schema(&mut definition.args_schema);
    apply_emulation_schema(&mut definition.args_schema);
    apply_dialog_schema(&mut definition.args_schema);
    if let Value::Object(entries) = &mut definition.args_schema {
        entries.insert(
            "allOf".to_string(),
            json!([
                { "not": { "required": ["connect", "profile"] } },
                { "not": { "required": ["connect", "storage_state"] } },
                { "not": { "required": ["connect", "user_agent"] } },
                { "not": { "required": ["connect", "device_scale_factor"] } },
                { "not": { "required": ["connect", "mobile"] } },
                { "not": { "required": ["connect", "locale"] } },
                { "not": { "required": ["connect", "timezone"] } },
                { "not": { "required": ["connect", "geolocation"] } },
                { "not": { "required": ["connect", "permissions"] } },
                {
                    "not": {
                        "allOf": [
                            { "required": ["profile"] },
                            {
                                "properties": { "incognito": { "const": true } },
                                "required": ["incognito"]
                            }
                        ]
                    }
                },
            ]),
        );
    }
    Ok(definition)
}

/// Builds `browser.save_state`, whose `path` names the JSON file to write.
fn save_state_step() -> Result<StepDefinition, String> {
    let mut definition = step::<SaveStateArgs>(
        STEP_NAMES[9],
        "Saves the browser's cookies and the current origin's `localStorage` to `path` so a later run can load them with `browser.open: { storage_state: ... }`, and returns the `path` and how many items it wrote.",
        validate_save_state,
        run_save_state,
    )?;
    string_property(&mut definition.args_schema, "path");
    Ok(definition)
}

/// Builds `browser.switch_tab`, which moves the session to another tab of the
/// case, selected by a URL or title fragment or by creation order.
fn switch_tab_step() -> Result<StepDefinition, String> {
    let mut definition = step::<SwitchTabArgs>(
        STEP_NAMES[10],
        "Switches the session to a tab this case's pages opened, selected by `url_contains`, `title_contains` or `index`, waits up to `timeout_ms` for it to appear and returns its `url` and `title`; every later `browser.*` step, the failure evidence and the network observation then apply to that tab.",
        validate_switch_tab,
        run_switch_tab,
    )?;
    string_property(&mut definition.args_schema, "url_contains");
    string_property(&mut definition.args_schema, "title_contains");
    Ok(definition)
}

/// Builds `browser.switch_context`, which switches the active named browser
/// context of the case to another already-open context.
fn switch_context_step() -> Result<StepDefinition, String> {
    step::<SwitchContextArgs>(
        STEP_NAMES[18],
        "Switches the active browser context of this case to an already-open named `context` and returns `{ context, url, title }`; every later `browser.*` step and default `browser.network` observation then apply to that context.",
        validate_switch_context,
        run_switch_context,
    )
}

/// Builds `browser.close_context`, which closes one open browser context early
/// and falls back to the most recently active remaining context if any.
fn close_context_step() -> Result<StepDefinition, String> {
    let mut definition = step::<CloseContextArgs>(
        STEP_NAMES[19],
        "Closes an open named browser `context` (defaulting to the currently active context), releasing its incognito BrowserContext, tabs, browser process, and profile lock, and returns `{ closed, active_context }`.",
        validate_close_context,
        run_close_context,
    )?;
    string_property(&mut definition.args_schema, "context");
    Ok(definition)
}

/// Builds `browser.scroll`, which scrolls the viewport, a container, an `at`
/// wheel target, or brings a uniquely matched element into view.
fn scroll_step() -> Result<StepDefinition, String> {
    let mut definition = step::<ScrollArgs>(
        STEP_NAMES[11],
        "Scrolls the viewport, an explicit coordinate target (`at`), or a uniquely matched container by `delta_x`/`delta_y`, or scrolls a matched element into view (`into_view: true`).",
        validate_scroll,
        run_scroll,
    )?;
    apply_locator_schema(&mut definition.args_schema, STEP_NAMES[11]);
    number_property(&mut definition.args_schema, "delta_x");
    number_property(&mut definition.args_schema, "delta_y");
    if let Some(properties) = definition
        .args_schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
    {
        properties.insert("at".to_string(), at_schema_value());
        properties.insert(
            "into_view".to_string(),
            json!({
                "description": "Scroll the uniquely matched target element into view; cannot be combined with `delta_x`, `delta_y`, or `at`.",
                "type": "boolean",
                "const": true,
            }),
        );
    }
    apply_dialog_schema(&mut definition.args_schema);

    let non_locator_forbidden = [
        json!({"required": ["css"]}),
        json!({"required": ["xpath"]}),
        json!({"required": ["text"]}),
        json!({"required": ["role"]}),
        json!({"required": ["testid"]}),
        json!({"required": ["within"]}),
        json!({"required": ["nth"]}),
        json!({"required": ["name"]}),
        json!({"required": ["into_view"]}),
    ];
    let mut viewport_forbidden = non_locator_forbidden.to_vec();
    viewport_forbidden.push(json!({"required": ["at"]}));

    let delta_required = json!({
        "anyOf": [
            { "required": ["delta_x"] },
            { "required": ["delta_y"] }
        ]
    });
    let mut branches = vec![
        json!({
            "allOf": [delta_required],
            "not": { "anyOf": viewport_forbidden },
        }),
        json!({
            "allOf": [
                { "required": ["at"] },
                delta_required,
            ],
            "not": { "anyOf": non_locator_forbidden },
        }),
    ];
    for locator_key in ["css", "xpath", "text", "role", "testid"] {
        branches.push(json!({
            "required": [locator_key],
            "not": {
                "anyOf": [
                    { "required": ["at"] },
                    {
                        "allOf": [
                            { "required": ["into_view"] },
                            delta_required,
                        ]
                    }
                ]
            }
        }));
    }
    if let Value::Object(entries) = &mut definition.args_schema {
        entries.insert("oneOf".to_string(), Value::Array(branches));
    }
    definition.lint_warnings = coordinate_lint_warnings;
    Ok(definition)
}

/// Builds `browser.hover`, which moves the pointer onto the actionable target.
fn hover_step() -> Result<StepDefinition, String> {
    let mut definition = locator_step::<HoverArgs>(
        STEP_NAMES[12],
        "Moves the pointer onto the element the locator names (or explicit viewport coordinates `at`), triggering hover styles and pointer/mouse enter events.",
        validate_hover,
        run_hover,
    )?;
    apply_dialog_schema(&mut definition.args_schema);
    apply_at_schema(&mut definition.args_schema, at_branch(&[]));
    definition.lint_warnings = coordinate_lint_warnings;
    Ok(definition)
}

/// Self-contained JSON Schema for one endpoint (`from` or `to`) of `browser.drag`.
fn drag_endpoint_schema(step_name: &str, side: &str) -> Value {
    json!({
        "description": format!("Drag {side} target: either one uniquely matched element locator or explicit `at` viewport coordinates."),
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "css": { "type": "string" },
            "xpath": { "type": "string" },
            "text": { "type": "string" },
            "role": { "type": "string" },
            "name": { "type": "string" },
            "testid": { "type": "string", "minLength": 1 },
            "within": within_schema(&format!("{step_name}:{side}")),
            "nth": {
                "type": "integer",
                "format": "uint64",
                "minimum": 0
            },
            "at": at_schema_value(),
        },
        "oneOf": [
            { "required": ["css"], "not": { "required": ["at"] } },
            { "required": ["xpath"], "not": { "required": ["at"] } },
            { "required": ["text"], "not": { "required": ["at"] } },
            { "required": ["role"], "not": { "required": ["at"] } },
            { "required": ["testid"], "not": { "required": ["at"] } },
            at_branch(&[])
        ],
        "dependentRequired": {
            "name": ["role"]
        }
    })
}

/// Builds `browser.drag`, which drags from `from` to `to`.
fn drag_step() -> Result<StepDefinition, String> {
    let mut definition = step::<DragArgs>(
        STEP_NAMES[13],
        "Drags from `from` to `to` (each a uniquely matched element locator or explicit `at` viewport coordinates), firing real pointer and HTML5 drag events.",
        validate_drag,
        run_drag,
    )?;
    if let Value::Object(entries) = &mut definition.args_schema {
        entries.remove("$defs");
    }
    if let Some(properties) = definition
        .args_schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
    {
        properties.insert(
            "from".to_string(),
            drag_endpoint_schema(STEP_NAMES[13], "from"),
        );
        properties.insert("to".to_string(), drag_endpoint_schema(STEP_NAMES[13], "to"));
    }
    apply_dialog_schema(&mut definition.args_schema);
    definition.lint_warnings = drag_lint_warnings;
    Ok(definition)
}

/// Builds `browser.set_clipboard`, writing text into the browser-scoped clipboard.
fn set_clipboard_step() -> Result<StepDefinition, String> {
    step::<SetClipboardArgs>(
        STEP_NAMES[14],
        "Writes `text` to the browser-scoped clipboard in an isolated `headless: true` browser without touching the host OS clipboard, returning `{ \"characters\": ... }`.",
        validate_set_clipboard,
        run_set_clipboard,
    )
}

/// Builds `browser.read_clipboard`, reading text from the browser-scoped clipboard.
fn read_clipboard_step() -> Result<StepDefinition, String> {
    let mut definition = step::<ReadClipboardArgs>(
        STEP_NAMES[15],
        "Reads `{ \"text\": ... }` from the browser-scoped clipboard in an isolated `headless: true` browser; safe to pair with `retry`.",
        validate_read_clipboard,
        run_read_clipboard,
    )?;
    definition.check_retry = allow_retry;
    Ok(definition)
}

/// Builds `browser.set_cookies`, keeping its nested schema self-contained without `$defs`.
fn set_cookies_step() -> Result<StepDefinition, String> {
    let args_schema = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "cookies": {
                "type": "array",
                "minItems": 1,
                "description": "Cookies to inject into the browser session via CDP `Network.setCookies`.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["name", "value"],
                    "anyOf": [
                        { "required": ["url"] },
                        { "required": ["domain"] }
                    ],
                    "properties": {
                        "name": { "type": "string", "minLength": 1 },
                        "value": { "type": "string", "minLength": 1 },
                        "url": { "type": "string", "minLength": 1 },
                        "domain": { "type": "string", "minLength": 1 },
                        "path": { "type": "string", "minLength": 1 },
                        "http_only": { "type": "boolean" },
                        "secure": { "type": "boolean" },
                        "same_site": { "type": "string", "enum": ["Strict", "Lax", "None"] }
                    }
                }
            },
            "local_storage": {
                "type": "object",
                "minProperties": 1,
                "description": "Per-origin `localStorage` entries (origin URL or `current`) to inject into the browser session.",
                "additionalProperties": {
                    "type": "object",
                    "minProperties": 1,
                    "additionalProperties": { "type": "string" }
                }
            }
        },
        "anyOf": [
            { "required": ["cookies"] },
            { "required": ["local_storage"] }
        ]
    });
    Ok(StepDefinition {
        name: STEP_NAMES[8],
        description: "Injects cookies and optional `localStorage` entries into the browser session, returning `cookies_set` and `local_storage_set`.",
        args_schema,
        validate: validate_set_cookies,
        check_retry: disallow_retry,
        lint_warnings: crate::core::registry::no_lint_warnings,
        run: run_set_cookies,
    })
}

/// Builds `browser.click`, with optional `button`, `count`, `at`, and `dialog` handling.
fn click_step() -> Result<StepDefinition, String> {
    let mut definition = locator_step::<ClickArgs>(
        STEP_NAMES[1],
        "Clicks the element the locator names, or explicit `at` coordinates for content that has no element to name (optionally with `button: left|right|middle` and `count: 1|2`), and returns the element's `text` when it has one or the clicked `x`, `y` and `viewport` for coordinates.",
        validate_click,
        run_click,
    )?;
    if let Some(properties) = definition
        .args_schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
    {
        properties.insert(
            "button".to_string(),
            json!({
                "description": "Mouse button to click (`left`, `right`, or `middle`). Defaults to `left`.",
                "type": "string",
                "enum": ["left", "right", "middle"],
                "default": "left",
            }),
        );
    }
    apply_at_schema(
        &mut definition.args_schema,
        at_branch(&[json!({ "required": ["text"] })]),
    );
    apply_vision_schema(&mut definition.args_schema, true, &["at"]);
    apply_dialog_schema(&mut definition.args_schema);
    definition.lint_warnings = coordinate_lint_warnings;
    Ok(definition)
}

/// Builds `browser.select`, which selects one `<option>` on a `<select>` element by
/// `value`, `label`, or 0-based `index`.
fn select_step() -> Result<StepDefinition, String> {
    let mut definition = step::<SelectArgs>(
        STEP_NAMES[16],
        "Selects one `<option>` on the `<select>` element the locator names by `value`, visible `label`, or 0-based `index`, fires `input` and `change` events, and returns the selected `{ \"value\", \"label\", \"index\" }`.",
        validate_select,
        run_select,
    )?;
    apply_locator_schema(&mut definition.args_schema, STEP_NAMES[16]);
    string_property(&mut definition.args_schema, "value");
    string_property(&mut definition.args_schema, "label");
    integer_property(&mut definition.args_schema, "index");
    apply_dialog_schema(&mut definition.args_schema);
    if let Value::Object(entries) = &mut definition.args_schema {
        entries.insert(
            "allOf".to_string(),
            json!([
                {
                    "oneOf": [
                        { "required": ["css"] },
                        { "required": ["xpath"] },
                        { "required": ["text"] },
                        { "required": ["role"] },
                        { "required": ["testid"] }
                    ]
                },
                {
                    "oneOf": [
                        { "required": ["value"] },
                        { "required": ["label"] },
                        { "required": ["index"] }
                    ]
                }
            ]),
        );
    }
    Ok(definition)
}

/// Builds `browser.mock`, which registers or clears declarative CDP `Fetch` mock rules.
fn mock_step() -> Result<StepDefinition, String> {
    Ok(StepDefinition {
        name: STEP_NAMES[17],
        description: "Registers a declarative CDP `Fetch` network mock rule (`url_pattern` with optional `method`, `status`, `headers`, `body`/`json`, `abort`, `delay_ms`, `times`) or clears all active rules (`clear: true`).",
        args_schema: mock::mock_args_schema(),
        validate: validate_mock,
        check_retry: disallow_retry,
        lint_warnings: crate::core::registry::no_lint_warnings,
        run: run_mock,
    })
}

/// Builds `browser.type`, whose `value` is a plain string in the schema.
///
/// `text` has two meanings here: it is the typing text unless `value` is also
/// given, and only then does it name the element. The schema must accept the
/// common `css` + `text` form, so its `text` branch also requires `value`.
fn type_step() -> Result<StepDefinition, String> {
    let mut definition = locator_step::<TypeArgs>(
        STEP_NAMES[2],
        "Types `text`, or `value` when `text` names the element, into the element the locator names, or after the focus click `at` coordinates name.",
        validate_type,
        run_type,
    )?;
    string_property(&mut definition.args_schema, "value");
    apply_dialog_schema(&mut definition.args_schema);
    definition.args_schema["oneOf"] = json!([
        { "required": ["css"] },
        { "required": ["xpath"] },
        { "required": ["text", "value"] },
        { "required": ["role"] },
        { "required": ["testid"] }
    ]);
    // With `at` there is no element for `text` to name, so it is the typing
    // text; giving both `text` and `value` would silently drop one.
    let mut coordinates = at_branch(&[json!({ "required": ["text", "value"] })]);
    coordinates["anyOf"] = json!([{ "required": ["text"] }, { "required": ["value"] }]);
    apply_at_schema(&mut definition.args_schema, coordinates);
    definition.lint_warnings = coordinate_lint_warnings;
    Ok(definition)
}

/// Builds `browser.upload`, whose `files` list becomes the input's selection.
///
/// An empty `files` list clears the selection, so it stays a valid value and
/// the schema does not declare a minimum length.
fn upload_step() -> Result<StepDefinition, String> {
    locator_step::<UploadArgs>(
        STEP_NAMES[3],
        "Sets the files of the `<input type=\"file\">` element the locator names from the `files` paths, which resolve against the case file's directory, and returns the number of `files` set and their `names`; an empty `files` clears the selection.",
        validate_upload,
        run_upload,
    )
}

/// Builds `browser.press`, with optional `dialog` handling and modifier key chords.
fn press_step() -> Result<StepDefinition, String> {
    let mut definition = step::<PressArgs>(
        STEP_NAMES[4],
        "Presses `key`, such as `Enter`, `Tab`, or a modifier chord like `Control+s`, `Ctrl+Shift+Z`, `Alt+Enter`, or `Meta+a`, on the focused element.",
        validate_press,
        run_press,
    )?;
    apply_dialog_schema(&mut definition.args_schema);
    Ok(definition)
}

/// Builds `browser.read`, which is read-only and allows `retry`.
fn read_step() -> Result<StepDefinition, String> {
    let mut definition = locator_step::<ReadArgs>(
        STEP_NAMES[6],
        "Returns the `text` of the element the locator names (plus its `value` when `attribute` is given), or performs local zero-token `image:` template matching or `ocr:` text extraction.",
        validate_read,
        run_read,
    )?;
    apply_vision_schema(&mut definition.args_schema, false, &["attribute"]);
    definition.check_retry = allow_retry;
    Ok(definition)
}

/// Builds `browser.screenshot`, with optional `full_page` capture.
fn screenshot_step() -> Result<StepDefinition, String> {
    step::<ScreenshotArgs>(
        STEP_NAMES[7],
        "Writes a PNG of the viewport (or the full scrollable page when `full_page: true`) to `path` after covering every visible editable field, and returns the `path` and the number of `bytes` written.",
        validate_screenshot,
        run_screenshot,
    )
}

/// Builds one step from its argument type.
fn step<T: JsonSchema>(
    name: &'static str,
    description: &'static str,
    validate: fn(&Value) -> Result<(), String>,
    run: fn(&Value, &mut Sessions) -> Result<Value, StepError>,
) -> Result<StepDefinition, String> {
    let args_schema = serde_json::to_value(schema_for!(T))
        .map_err(|error| format!("could not build the schema of `{name}`: {error}"))?;
    Ok(StepDefinition {
        name,
        description,
        args_schema,
        validate,
        check_retry: disallow_retry,
        lint_warnings: crate::core::registry::no_lint_warnings,
        run,
    })
}

/// Builds a step whose locator arguments are exactly one of the five forms.
fn locator_step<T: JsonSchema>(
    name: &'static str,
    description: &'static str,
    validate: fn(&Value) -> Result<(), String>,
    run: fn(&Value, &mut Sessions) -> Result<Value, StepError>,
) -> Result<StepDefinition, String> {
    let mut definition = step::<T>(name, description, validate, run)?;
    apply_locator_schema(&mut definition.args_schema, name);
    exactly_one_of(
        &mut definition.args_schema,
        &["css", "xpath", "text", "role", "testid"],
    );
    Ok(definition)
}

/// Builds `browser.wait`, which takes a locator or `url_contains`.
fn wait_step(
    name: &'static str,
    description: &'static str,
    validate: fn(&Value) -> Result<(), String>,
    run: fn(&Value, &mut Sessions) -> Result<Value, StepError>,
) -> Result<StepDefinition, String> {
    let mut definition = step::<WaitArgs>(name, description, validate, run)?;
    definition.check_retry = allow_retry;
    apply_locator_schema(&mut definition.args_schema, name);
    string_property(&mut definition.args_schema, "url_contains");
    apply_dialog_schema(&mut definition.args_schema);
    definition.args_schema["oneOf"] = json!([
        { "required": ["css"] },
        { "required": ["xpath"] },
        { "required": ["text"] },
        { "required": ["role"] },
        { "required": ["testid"] },
        {
            "required": ["url_contains"],
            "not": {
                "anyOf": [
                    { "required": ["within"] },
                    { "required": ["nth"] },
                    { "required": ["name"] }
                ]
            }
        }
    ]);
    apply_vision_schema(&mut definition.args_schema, true, &["url_contains"]);
    Ok(definition)
}

/// Normalizes optional locator properties, `within` embedding, and `name -> role`
/// dependency on a step schema.
fn apply_locator_schema(schema: &mut Value, step_name: &str) {
    for property in ["css", "xpath", "text", "role", "name", "testid"] {
        string_property(schema, property);
    }
    integer_property(schema, "nth");
    if let Value::Object(entries) = schema {
        // Root `da schema` embeds step schemas under `$defs[step_name]`, so keep
        // recursive `within` self-contained with its own `$id` instead of `#/$defs/...`.
        entries.remove("$defs");
        entries.insert("dependentRequired".to_string(), json!({ "name": ["role"] }));
    }
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.insert("within".to_string(), within_schema(step_name));
    }
}

/// Self-contained JSON Schema resource for recursive `within` containers.
fn within_schema(step_name: &str) -> Value {
    json!({
        "$id": format!("urn:da:schema:{step_name}:within"),
        "description": "Container locator to narrow the search to a uniquely matched element subtree.",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "css": { "type": "string" },
            "xpath": { "type": "string" },
            "text": { "type": "string" },
            "role": { "type": "string" },
            "name": { "type": "string" },
            "testid": { "type": "string", "minLength": 1 },
            "within": { "$ref": "#" },
            "nth": {
                "type": "integer",
                "format": "uint64",
                "minimum": 0
            }
        },
        "oneOf": [
            { "required": ["css"] },
            { "required": ["xpath"] },
            { "required": ["text"] },
            { "required": ["role"] },
            { "required": ["testid"] }
        ],
        "dependentRequired": {
            "name": ["role"]
        }
    })
}

/// Replaces `dialog` with a self-contained schema that rejects `null`.
fn apply_allowed_origins_schema(schema: &mut Value) {
    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return;
    };
    let description = properties
        .get("allowed_origins")
        .and_then(|v| v.get("description"))
        .and_then(Value::as_str)
        .unwrap_or(
            "Optional allowlist of origins (`http://<host>[:<port>]` or `https://<host>[:<port>]`) this browser session may open, redirect to, or switch tabs into.",
        )
        .to_string();
    properties.insert(
        "allowed_origins".to_string(),
        json!({
            "type": "array",
            "minItems": 1,
            "items": {
                "type": "string",
                "minLength": 1,
                "pattern": "^https?://[^/?#@\\s]+/?$",
            },
            "description": description,
        }),
    );
}

/// Replaces `geolocation` and `permissions` with self-contained schemas that reject `null`.
fn apply_emulation_schema(schema: &mut Value) {
    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return;
    };
    let perm_enum: Vec<Value> = EMULATION_PERMISSIONS
        .iter()
        .map(|s| Value::String((*s).to_string()))
        .collect();
    properties.insert(
        "geolocation".to_string(),
        json!({
            "description": "Emulated geographic coordinates (`latitude`, `longitude`, optional `accuracy` in meters). Only supported for `da`-launched browsers; cannot be combined with `connect`.",
            "type": "object",
            "additionalProperties": false,
            "required": ["latitude", "longitude"],
            "properties": {
                "latitude": { "type": "number", "minimum": -90, "maximum": 90 },
                "longitude": { "type": "number", "minimum": -180, "maximum": 180 },
                "accuracy": { "type": "number", "minimum": 0 }
            }
        }),
    );
    properties.insert(
        "permissions".to_string(),
        json!({
            "description": "Browser permissions granted to the target URL origin before navigation (for example `geolocation`, `notifications`). Only supported for `da`-launched browsers; cannot be combined with `connect`.",
            "type": "array",
            "minItems": 1,
            "uniqueItems": true,
            "items": {
                "type": "string",
                "enum": perm_enum
            }
        }),
    );
}

fn apply_dialog_schema(schema: &mut Value) {
    if let Value::Object(entries) = schema {
        entries.remove("$defs");
    }
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.insert("dialog".to_string(), dialog_schema_value());
    }
}

/// Self-contained JSON Schema for the optional `dialog` step option.
fn dialog_schema_value() -> Value {
    json!({
        "description": "How to respond if this step opens a JavaScript dialog (`alert`, `confirm`, `prompt`, or `beforeunload`).",
        "oneOf": [
            {
                "type": "string",
                "enum": ["accept", "dismiss"]
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["accept", "dismiss"]
                    },
                    "prompt_text": {
                        "type": "string"
                    }
                }
            }
        ]
    })
}

/// Action taken when a step encounters a JavaScript dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum DialogAction {
    Accept,
    Dismiss,
}

impl DialogAction {
    fn is_accept(self) -> bool {
        matches!(self, Self::Accept)
    }
}

/// Detailed dialog handling configuration for a browser step.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct DialogOptions {
    action: DialogAction,
    #[serde(default)]
    prompt_text: Option<String>,
}

/// Optional `dialog` argument accepted by interactive browser steps.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
enum DialogArg {
    Action(DialogAction),
    Options(DialogOptions),
}

impl DialogArg {
    fn to_policy(&self) -> DialogPolicy {
        match self {
            Self::Action(action) => DialogPolicy::Handle {
                accept: action.is_accept(),
                prompt_text: None,
            },
            Self::Options(options) => DialogPolicy::Handle {
                accept: options.action.is_accept(),
                prompt_text: options.prompt_text.clone(),
            },
        }
    }
}

impl JsonSchema for DialogArg {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("DialogArg")
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        // Replaced by `apply_dialog_schema` so `Option<DialogArg>` never emits `null`.
        schemars::Schema::from(serde_json::Map::new())
    }
}

/// Per-step dialog watch state passed through page-session CDP waits.
struct DialogContext {
    policy: DialogPolicy,
    opened: Option<OpenedDialog>,
}

impl DialogContext {
    fn fail_fast() -> Self {
        Self {
            policy: DialogPolicy::FailFast,
            opened: None,
        }
    }

    fn from_arg(arg: Option<&DialogArg>) -> Self {
        match arg {
            None => Self::fail_fast(),
            Some(arg) => Self {
                policy: arg.to_policy(),
                opened: None,
            },
        }
    }

    fn watch<'a>(&'a mut self, session_id: &'a str) -> DialogWatch<'a> {
        DialogWatch {
            session_id,
            policy: &self.policy,
            opened: &mut self.opened,
        }
    }

    fn is_fail_fast_triggered(&self) -> bool {
        matches!(self.policy, DialogPolicy::FailFast) && self.opened.is_some()
    }

    fn take_result(&mut self) -> Option<Value> {
        self.opened.take().map(|dialog| {
            json!({
                "type": dialog.dialog_type,
                "message": dialog.message,
                "accepted": dialog.accepted,
            })
        })
    }
}

/// Attaches the handled `dialog` summary to `result` when a dialog opened.
fn attach_dialog(mut result: Value, dialog: &mut DialogContext) -> Value {
    if let Some(info) = dialog.take_result()
        && let Some(entries) = result.as_object_mut()
    {
        entries.insert("dialog".to_string(), info);
    }
    result
}

/// Makes one optional property a string in the emitted schema.
///
/// `Option<String>` would otherwise also accept `null`; the step's `validate`
/// refuses it, so the schema must refuse it too.
fn string_property(schema: &mut Value, field: &str) {
    let Some(property) = schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .and_then(|properties| properties.get_mut(field))
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    property.insert("type".to_string(), json!("string"));
}

/// Makes one optional property an integer in the emitted schema.
fn integer_property(schema: &mut Value, field: &str) {
    let Some(property) = schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .and_then(|properties| properties.get_mut(field))
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    property.insert("type".to_string(), json!("integer"));
}

/// Makes one optional property a number in the emitted schema.
fn number_property(schema: &mut Value, field: &str) {
    let Some(property) = schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .and_then(|properties| properties.get_mut(field))
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    property.insert("type".to_string(), json!("number"));
}

/// Makes one optional property a boolean in the emitted schema.
fn boolean_property(schema: &mut Value, field: &str) {
    let Some(property) = schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .and_then(|properties| properties.get_mut(field))
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    property.insert("type".to_string(), json!("boolean"));
}

/// Requires exactly one of `fields` to be present.
///
/// `oneOf` is the JSON Schema form of "exactly one": a value with two of the
/// fields matches two branches and is refused, and a value with none matches
/// none.
fn exactly_one_of(schema: &mut Value, fields: &[&str]) {
    let branches: Vec<Value> = fields
        .iter()
        .map(|field| json!({ "required": [field] }))
        .collect();
    if let Value::Object(entries) = schema {
        entries.insert("oneOf".to_string(), Value::Array(branches));
    }
}

/// Adds the `at` coordinate form to a step schema.
///
/// Every existing `oneOf` branch refuses `at`, and `at_branch` refuses every
/// locator and modifier, so a step with `at` and a locator matches no branch.
fn apply_at_schema(schema: &mut Value, at_branch: Value) {
    if let Value::Object(entries) = schema {
        entries.remove("$defs");
    }
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.insert("at".to_string(), at_schema_value());
    }
    let Some(branches) = schema.get_mut("oneOf").and_then(Value::as_array_mut) else {
        return;
    };
    for branch in branches.iter_mut() {
        if let Value::Object(entries) = branch {
            entries.insert("not".to_string(), json!({"required": ["at"]}));
        }
    }
    branches.push(at_branch);
}

/// Adds mutually-exclusive local zero-token `image:` and `ocr:` locator forms
/// to a browser step schema.
fn apply_vision_schema(schema: &mut Value, require_ocr_text: bool, extra_excluded: &[&str]) {
    if let Value::Object(entries) = schema {
        entries.remove("$defs");
    }
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.insert("image".to_string(), vision::image_locator_schema());
        properties.insert(
            "ocr".to_string(),
            vision::ocr_locator_schema(require_ocr_text),
        );
    }
    let Some(branches) = schema.get_mut("oneOf").and_then(Value::as_array_mut) else {
        return;
    };
    for branch in branches.iter_mut() {
        exclude_required_fields(branch, &["image", "ocr"]);
    }
    let mut base_excluded: Vec<&str> = vec![
        "css", "xpath", "text", "role", "testid", "within", "nth", "name",
    ];
    base_excluded.extend_from_slice(extra_excluded);

    let mut image_excluded: Vec<Value> = base_excluded
        .iter()
        .map(|f| json!({ "required": [f] }))
        .collect();
    image_excluded.push(json!({ "required": ["ocr"] }));
    branches.push(json!({
        "required": ["image"],
        "not": { "anyOf": image_excluded }
    }));

    let mut ocr_excluded: Vec<Value> = base_excluded
        .iter()
        .map(|f| json!({ "required": [f] }))
        .collect();
    ocr_excluded.push(json!({ "required": ["image"] }));
    branches.push(json!({
        "required": ["ocr"],
        "not": { "anyOf": ocr_excluded }
    }));
}

fn exclude_required_fields(branch: &mut Value, fields: &[&str]) {
    let Some(obj) = branch.as_object_mut() else {
        return;
    };
    let mut clauses: Vec<Value> = fields.iter().map(|f| json!({ "required": [f] })).collect();
    match obj.get_mut("not") {
        Some(existing_not) => {
            if let Some(any_of) = existing_not.get_mut("anyOf").and_then(Value::as_array_mut) {
                any_of.extend(clauses);
            } else {
                let prev = existing_not.clone();
                clauses.insert(0, prev);
                *existing_not = json!({ "anyOf": clauses });
            }
        }
        None => {
            obj.insert("not".to_string(), json!({ "anyOf": clauses }));
        }
    }
}

/// One `oneOf` branch that accepts `at` alone, plus the extra combinations the
/// step refuses alongside coordinates.
fn at_branch(extra_excluded: &[Value]) -> Value {
    let mut excluded = vec![
        json!({"required": ["css"]}),
        json!({"required": ["xpath"]}),
        json!({"required": ["role"]}),
        json!({"required": ["testid"]}),
        json!({"required": ["within"]}),
        json!({"required": ["nth"]}),
        json!({"required": ["name"]}),
    ];
    excluded.extend(extra_excluded.iter().cloned());
    json!({
        "required": ["at"],
        "not": { "anyOf": excluded },
    })
}

/// Self-contained JSON Schema for the optional `at` coordinate argument.
fn at_schema_value() -> Value {
    json!({
        "description": "Explicit viewport coordinates, in CSS pixels, for content that has no element to name, such as a `<canvas>`. `viewport` records the size the coordinates were measured at: when it is given and the live viewport differs, the step fails instead of clicking the wrong place.",
        "type": "object",
        "additionalProperties": false,
        "required": ["x", "y"],
        "properties": {
            "x": { "type": "number", "minimum": 0 },
            "y": { "type": "number", "minimum": 0 },
            "viewport": {
                "description": "Width and height in CSS pixels the coordinates were recorded at.",
                "type": "object",
                "additionalProperties": false,
                "required": ["width", "height"],
                "properties": {
                    "width": { "type": "integer", "minimum": 1 },
                    "height": { "type": "integer", "minimum": 1 }
                }
            }
        }
    })
}

/// Emulated geographic coordinates for `browser.open.geolocation`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GeolocationArg {
    /// Latitude in degrees (-90 to 90).
    #[schemars(extend("minimum" = -90, "maximum" = 90))]
    latitude: f64,
    /// Longitude in degrees (-180 to 180).
    #[schemars(extend("minimum" = -180, "maximum" = 180))]
    longitude: f64,
    /// Optional accuracy in meters (>= 0). Defaults to 1.
    #[schemars(extend("minimum" = 0))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accuracy: Option<f64>,
}

/// Persisted session-level emulation settings applied to `da`-launched browsers.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
struct EmulationConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device_scale_factor: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mobile: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    locale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timezone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    geolocation: Option<GeolocationArg>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    permissions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    permissions_origin: Option<String>,
}

impl EmulationConfig {
    fn from_open_args(args: &OpenArgs) -> Self {
        let permissions = args.permissions.clone().unwrap_or_default();
        let permissions_origin = if permissions.is_empty() {
            None
        } else {
            url_origin(&args.url)
        };
        Self {
            user_agent: args.user_agent.clone(),
            device_scale_factor: args.device_scale_factor,
            mobile: args.mobile,
            locale: args.locale.clone(),
            timezone: args.timezone.clone(),
            geolocation: args.geolocation.clone(),
            permissions,
            permissions_origin,
        }
    }

    fn is_empty(&self) -> bool {
        self.user_agent.is_none()
            && self.device_scale_factor.is_none()
            && self.mobile.is_none()
            && self.locale.is_none()
            && self.timezone.is_none()
            && self.geolocation.is_none()
            && self.permissions.is_empty()
    }
}

/// Arguments of `browser.open`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct OpenArgs {
    /// Absolute URL of the page to open, including the scheme.
    #[schemars(extend("minLength" = 1))]
    url: String,
    /// Named browser context inside this case (`^[A-Za-z0-9_-]+$`). Defaults to
    /// `"default"`. Opening a new context creates and activates it; opening an
    /// existing context activates it and navigates to `url`.
    #[schemars(extend("minLength" = 1, "pattern" = "^[A-Za-z0-9_-]+$"))]
    #[serde(default)]
    context: Option<String>,
    /// Open this context inside an isolated CDP incognito BrowserContext
    /// (`Target.createBrowserContext`), disposed on teardown. Cannot be combined
    /// with `profile`. Defaults to `false` when creating a new context.
    #[serde(default)]
    incognito: Option<bool>,
    /// Loopback DevTools endpoint of a browser the user already runs, for
    /// example `http://127.0.0.1:9222`, or `"auto"` to discover a local
    /// Chrome/Edge debug port (`DA_BROWSER_CONNECT`, `DevToolsActivePort`, or
    /// loopback ports 9222/9229). The case opens a new tab there and closes
    /// only that tab. Cannot be combined with `headless`, `width`, `height`,
    /// `profile`, `storage_state`, or emulation options.
    #[serde(default)]
    connect: Option<String>,
    /// Optional allowlist of origins (`http://<host>[:<port>]` or
    /// `https://<host>[:<port>]`) this browser session may open, redirect to,
    /// or switch tabs into. Recommended when attaching to an authenticated
    /// local browser (`connect`).
    #[serde(default)]
    allowed_origins: Option<Vec<String>>,
    /// Named persistent browser profile directory under `.da/profiles/<name>`,
    /// preserved across runs. Cannot be combined with `connect`.
    #[schemars(extend("minLength" = 1, "pattern" = "^[A-Za-z0-9_-]+$"))]
    #[serde(default)]
    profile: Option<String>,
    /// JSON file written by `browser.save_state` whose cookies and
    /// `localStorage` are applied before the navigation. Cannot be combined
    /// with `connect`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    storage_state: Option<String>,
    /// Run Chrome without a visible window. Defaults to `true`.
    #[serde(default = "default_headless")]
    headless: bool,
    /// Window width in pixels. Defaults to 1280.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_width")]
    width: u32,
    /// Window height in pixels. Defaults to 800.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_height")]
    height: u32,
    /// How long the page may take to finish loading, in milliseconds. Defaults
    /// to 30000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_navigation_timeout_ms")]
    timeout_ms: u64,
    /// Attribute name matched by `testid` locators. Defaults to `data-testid`.
    #[schemars(extend("minLength" = 1, "pattern" = "^\\S+$"))]
    #[serde(default)]
    testid_attribute: Option<String>,
    /// Custom HTTP `User-Agent` header and `navigator.userAgent`. Cannot be combined with `connect`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    user_agent: Option<String>,
    /// Emulated device pixel ratio (`> 0`). Cannot be combined with `connect`.
    #[schemars(extend("exclusiveMinimum" = 0))]
    #[serde(default)]
    device_scale_factor: Option<f64>,
    /// Emulate a mobile viewport (`Emulation.setDeviceMetricsOverride`). Cannot be combined with `connect`.
    #[serde(default)]
    mobile: Option<bool>,
    /// Emulated BCP-47 locale (for example `en-US`, `zh-CN`). Cannot be combined with `connect`.
    #[schemars(extend("minLength" = 1, "pattern" = "^\\S+$"))]
    #[serde(default)]
    locale: Option<String>,
    /// Emulated IANA timezone identifier (for example `Asia/Shanghai`, `UTC`). Cannot be combined with `connect`.
    #[schemars(extend("minLength" = 1, "pattern" = "^\\S+$"))]
    #[serde(default)]
    timezone: Option<String>,
    /// Emulated geographic coordinates (`latitude`, `longitude`, optional `accuracy`). Cannot be combined with `connect`.
    #[serde(default)]
    geolocation: Option<GeolocationArg>,
    /// Permissions granted to the opened origin before navigation. Cannot be combined with `connect`.
    #[serde(default)]
    permissions: Option<Vec<String>>,
    /// How to respond if navigating opens a JavaScript dialog.
    #[serde(default)]
    dialog: Option<DialogArg>,
}

/// Arguments of `browser.switch_context`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SwitchContextArgs {
    /// Name of the already-open browser context to activate (`^[A-Za-z0-9_-]+$`).
    #[schemars(extend("minLength" = 1, "pattern" = "^[A-Za-z0-9_-]+$"))]
    context: String,
}

/// Arguments of `browser.close_context`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CloseContextArgs {
    /// Optional name of the open browser context to close (`^[A-Za-z0-9_-]+$`).
    /// Defaults to the currently active context.
    #[schemars(extend("minLength" = 1, "pattern" = "^[A-Za-z0-9_-]+$"))]
    #[serde(default)]
    context: Option<String>,
}

/// Cookie `SameSite` attribute for `browser.set_cookies` and `browser.save_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
enum CookieSameSite {
    Strict,
    Lax,
    None,
}

impl CookieSameSite {
    fn as_cdp(self) -> &'static str {
        match self {
            Self::Strict => "Strict",
            Self::Lax => "Lax",
            Self::None => "None",
        }
    }

    fn from_cdp(value: Option<&str>) -> Option<Self> {
        match value {
            Some("Strict") => Some(Self::Strict),
            Some("Lax") => Some(Self::Lax),
            Some("None") => Some(Self::None),
            _ => None,
        }
    }
}

/// One cookie passed to `browser.set_cookies`, or stored in a storage-state file.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CookieArg {
    name: String,
    value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    http_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secure: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    same_site: Option<CookieSameSite>,
}

/// Arguments of `browser.set_cookies`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetCookiesArgs {
    #[serde(default)]
    cookies: Option<Vec<CookieArg>>,
    #[serde(default)]
    local_storage: Option<BTreeMap<String, BTreeMap<String, String>>>,
}

/// Version of the storage-state file this `da` reads and writes.
const STORAGE_STATE_VERSION: u32 = 1;

/// Largest storage-state file `browser.open` reads, in bytes.
const STORAGE_STATE_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// A JSON file that carries cookies and `localStorage` between runs.
///
/// `browser.save_state` writes it and `browser.open: { storage_state: ... }`
/// reads it. The shape intentionally matches the `browser.set_cookies`
/// arguments, so a file can also be copied into a case.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StorageStateFile {
    #[serde(default = "storage_state_version")]
    version: u32,
    #[serde(default)]
    cookies: Vec<CookieArg>,
    #[serde(default)]
    local_storage: BTreeMap<String, BTreeMap<String, String>>,
}

fn storage_state_version() -> u32 {
    STORAGE_STATE_VERSION
}

/// Arguments of `browser.save_state`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SaveStateArgs {
    /// File that receives the cookies and `localStorage`. A relative path is
    /// resolved against the directory that holds the case file.
    #[schemars(extend("minLength" = 1))]
    path: String,
}

/// Container locator used by `within` to narrow a search to a subtree.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WithinArgs {
    /// CSS selector of the container element.
    #[serde(default)]
    css: Option<String>,
    /// XPath expression of the container element.
    #[serde(default)]
    xpath: Option<String>,
    /// Visible text of the container element, with whitespace normalized.
    #[serde(default)]
    text: Option<String>,
    /// Accessibility role of the container element, for example `region`.
    #[serde(default)]
    role: Option<String>,
    /// Accessibility name of the container element; only meaningful with `role`.
    #[serde(default)]
    name: Option<String>,
    /// Test id attribute value of the container element.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    testid: Option<String>,
    /// Outer container locator to narrow this container further.
    #[serde(default)]
    within: Option<Box<WithinArgs>>,
    /// Zero-based index when this container locator matches more than one element.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    nth: Option<u64>,
}

/// A viewport size a coordinate step was recorded at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ViewportSize {
    /// Width in CSS pixels.
    #[schemars(extend("minimum" = 1))]
    width: u32,
    /// Height in CSS pixels.
    #[schemars(extend("minimum" = 1))]
    height: u32,
}

/// Explicit viewport coordinates for content that has no DOM node to name, such
/// as a `<canvas>`, a WebGL scene or a map control.
///
/// `viewport` records the viewport the coordinates were measured at. When it is
/// present the step fails if the live viewport differs, so a different window
/// size can never silently click the wrong place.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AtArgs {
    /// Horizontal offset in CSS pixels from the left edge of the viewport.
    #[schemars(extend("minimum" = 0))]
    x: f64,
    /// Vertical offset in CSS pixels from the top edge of the viewport.
    #[schemars(extend("minimum" = 0))]
    y: f64,
    /// Viewport the coordinates were recorded at; the step refuses to run when
    /// the live viewport differs.
    #[serde(default)]
    viewport: Option<ViewportSize>,
}

/// Mouse button for `browser.click`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

impl MouseButton {
    fn as_cdp(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }

    fn buttons_mask(self) -> u32 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
            Self::Middle => 4,
        }
    }
}

fn default_click_count() -> u32 {
    1
}

/// Arguments of `browser.click`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ClickArgs {
    /// CSS selector of the element.
    #[serde(default)]
    css: Option<String>,
    /// XPath expression of the element.
    #[serde(default)]
    xpath: Option<String>,
    /// Visible text of the element, with whitespace normalized.
    #[serde(default)]
    text: Option<String>,
    /// Accessibility role of the element, for example `button`.
    #[serde(default)]
    role: Option<String>,
    /// Accessibility name of the element; only meaningful with `role`.
    #[serde(default)]
    name: Option<String>,
    /// Test id attribute value of the element.
    #[serde(default)]
    testid: Option<String>,
    /// Container locator to narrow the search to a uniquely matched element.
    #[serde(default)]
    within: Option<Box<WithinArgs>>,
    /// Zero-based index when the locator matches more than one element.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    nth: Option<u64>,
    /// Explicit viewport coordinates, for content that has no element to name,
    /// for example a `<canvas>`. Cannot be combined with a locator.
    #[serde(default)]
    at: Option<AtArgs>,
    /// Local zero-token PNG template anchor locator for `<canvas>` or visual targets.
    #[serde(default)]
    image: Option<ImageLocator>,
    /// Local zero-token OCR text locator for `<canvas>` or visual targets.
    #[serde(default)]
    ocr: Option<OcrLocator>,
    /// Mouse button to click (`left`, `right`, or `middle`). Defaults to `left`.
    #[serde(default)]
    button: MouseButton,
    /// Number of clicks to perform (`1` for single-click, `2` for double-click). Defaults to `1`.
    #[schemars(extend("minimum" = 1, "maximum" = 2))]
    #[serde(default = "default_click_count")]
    count: u32,
    /// How long to wait for the element, in milliseconds. Defaults to 5000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
    /// How to respond if clicking opens a JavaScript dialog.
    #[serde(default)]
    dialog: Option<DialogArg>,
}

/// Arguments of `browser.select`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SelectArgs {
    /// CSS selector of the `<select>` element.
    #[serde(default)]
    css: Option<String>,
    /// XPath expression of the `<select>` element.
    #[serde(default)]
    xpath: Option<String>,
    /// Visible text of the `<select>` element, with whitespace normalized.
    #[serde(default)]
    text: Option<String>,
    /// Accessibility role of the `<select>` element, for example `combobox`.
    #[serde(default)]
    role: Option<String>,
    /// Accessibility name of the `<select>` element; only meaningful with `role`.
    #[serde(default)]
    name: Option<String>,
    /// Test id attribute value of the `<select>` element.
    #[serde(default)]
    testid: Option<String>,
    /// Container locator to narrow the search to a uniquely matched `<select>` element.
    #[serde(default)]
    within: Option<Box<WithinArgs>>,
    /// Zero-based index when the locator matches more than one element.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    nth: Option<u64>,
    /// Select the `<option>` whose `value` attribute matches this string.
    #[serde(default)]
    value: Option<String>,
    /// Select the `<option>` whose normalized visible label matches this string.
    #[serde(default)]
    label: Option<String>,
    /// Select the `<option>` at this 0-based index.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    index: Option<u64>,
    /// How long to wait for the `<select>` element, in milliseconds. Defaults to 5000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
    /// How to respond if changing the selection opens a JavaScript dialog.
    #[serde(default)]
    dialog: Option<DialogArg>,
}

/// Arguments of `browser.type`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TypeArgs {
    /// CSS selector of the element.
    #[serde(default)]
    css: Option<String>,
    /// XPath expression of the element.
    #[serde(default)]
    xpath: Option<String>,
    /// Text to type into the element, or the visible text of the element when
    /// `value` gives the text to type.
    #[serde(default)]
    text: Option<String>,
    /// Accessibility role of the element, for example `textbox`.
    #[serde(default)]
    role: Option<String>,
    /// Accessibility name of the element; only meaningful with `role`.
    #[serde(default)]
    name: Option<String>,
    /// Test id attribute value of the element.
    #[serde(default)]
    testid: Option<String>,
    /// Text to type when `text` names the element instead.
    #[serde(default)]
    value: Option<String>,
    /// Container locator to narrow the search to a uniquely matched element.
    #[serde(default)]
    within: Option<Box<WithinArgs>>,
    /// Zero-based index when the locator matches more than one element.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    nth: Option<u64>,
    /// Explicit viewport coordinates, for content that has no element to name,
    /// for example a `<canvas>`. Cannot be combined with a locator.
    #[serde(default)]
    at: Option<AtArgs>,
    /// How long to wait for the element, in milliseconds. Defaults to 5000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
    /// How to respond if typing opens a JavaScript dialog.
    #[serde(default)]
    dialog: Option<DialogArg>,
}

/// Arguments of `browser.upload`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UploadArgs {
    /// CSS selector of the `<input type="file">` element.
    #[serde(default)]
    css: Option<String>,
    /// XPath expression of the `<input type="file">` element.
    #[serde(default)]
    xpath: Option<String>,
    /// Visible text of the `<input type="file">` element, with whitespace
    /// normalized.
    #[serde(default)]
    text: Option<String>,
    /// Accessibility role of the `<input type="file">` element, for example
    /// `button`.
    #[serde(default)]
    role: Option<String>,
    /// Accessibility name of the element; only meaningful with `role`.
    #[serde(default)]
    name: Option<String>,
    /// Test id attribute value of the element.
    #[serde(default)]
    testid: Option<String>,
    /// Local files to set on the input, in order. A relative path resolves
    /// against the directory that holds the case file; an empty list clears the
    /// current selection.
    #[schemars(extend("items" = { "type": "string", "minLength": 1 }))]
    files: Vec<String>,
    /// Container locator to narrow the search to a uniquely matched element.
    #[serde(default)]
    within: Option<Box<WithinArgs>>,
    /// Zero-based index when the locator matches more than one element.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    nth: Option<u64>,
    /// How long to wait for the element, in milliseconds. Defaults to 5000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Arguments of `browser.press`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PressArgs {
    /// Key name or modifier chord, for example `Enter`, `Tab`, `Control+s`,
    /// `Ctrl+Shift+Z`, `Alt+Enter`, or `Meta+a`.
    #[schemars(extend("minLength" = 1))]
    key: String,
    /// How to respond if pressing the key opens a JavaScript dialog.
    #[serde(default)]
    dialog: Option<DialogArg>,
}

/// Arguments of `browser.wait`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WaitArgs {
    /// CSS selector of the element.
    #[serde(default)]
    css: Option<String>,
    /// XPath expression of the element.
    #[serde(default)]
    xpath: Option<String>,
    /// Visible text of the element, with whitespace normalized.
    #[serde(default)]
    text: Option<String>,
    /// Accessibility role of the element, for example `button`.
    #[serde(default)]
    role: Option<String>,
    /// Accessibility name of the element; only meaningful with `role`.
    #[serde(default)]
    name: Option<String>,
    /// Test id attribute value of the element.
    #[serde(default)]
    testid: Option<String>,
    /// Text the current URL must contain.
    #[serde(default)]
    url_contains: Option<String>,
    /// Local zero-token PNG template anchor locator.
    #[serde(default)]
    image: Option<ImageLocator>,
    /// Local zero-token OCR text locator.
    #[serde(default)]
    ocr: Option<OcrLocator>,
    /// Container locator to narrow the search to a uniquely matched element.
    #[serde(default)]
    within: Option<Box<WithinArgs>>,
    /// Zero-based index when the locator matches more than one element.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    nth: Option<u64>,
    /// How long to wait, in milliseconds. Defaults to 5000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
    /// How to respond if waiting encounters a JavaScript dialog.
    #[serde(default)]
    dialog: Option<DialogArg>,
}

/// Arguments of `browser.screenshot`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ScreenshotArgs {
    /// File to write. A relative path is resolved against the directory that
    /// holds the case file.
    #[schemars(extend("minLength" = 1))]
    path: String,
    /// Capture the full scrollable page instead of only the current viewport.
    /// Defaults to `false`.
    #[serde(default)]
    full_page: bool,
}

/// Arguments of `browser.read`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    /// CSS selector of the element.
    #[serde(default)]
    css: Option<String>,
    /// XPath expression of the element.
    #[serde(default)]
    xpath: Option<String>,
    /// Visible text of the element, with whitespace normalized.
    #[serde(default)]
    text: Option<String>,
    /// Accessibility role of the element, for example `button`.
    #[serde(default)]
    role: Option<String>,
    /// Accessibility name of the element; only meaningful with `role`.
    #[serde(default)]
    name: Option<String>,
    /// Test id attribute value of the element.
    #[serde(default)]
    testid: Option<String>,
    /// Container locator to narrow the search to a uniquely matched element.
    #[serde(default)]
    within: Option<Box<WithinArgs>>,
    /// Zero-based index when the locator matches more than one element.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    nth: Option<u64>,
    /// How long to wait for the element, in milliseconds. Defaults to 5000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
    /// Attribute whose value is returned as `value`.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    attribute: Option<String>,
    /// Local zero-token PNG template anchor locator.
    #[serde(default)]
    image: Option<ImageLocator>,
    /// Local zero-token OCR text locator (omit `ocr.text` to extract all visible text).
    #[serde(default)]
    ocr: Option<OcrLocator>,
}

/// Arguments of `browser.switch_tab`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SwitchTabArgs {
    /// Text the URL of the tab must contain.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    url_contains: Option<String>,
    /// Text the title of the tab must contain.
    #[schemars(extend("minLength" = 1))]
    #[serde(default)]
    title_contains: Option<String>,
    /// Zero-based position of the tab in the order this case created its tabs;
    /// `0` is the tab `browser.open` opened. Defaults to the tab a page action
    /// opened most recently.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    index: Option<usize>,
    /// How long to wait for a matching tab, in milliseconds. Defaults to 5000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Arguments of `browser.scroll`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ScrollArgs {
    /// CSS selector of the target container or element.
    #[serde(default)]
    css: Option<String>,
    /// XPath expression of the target container or element.
    #[serde(default)]
    xpath: Option<String>,
    /// Visible text of the target container or element.
    #[serde(default)]
    text: Option<String>,
    /// Accessibility role of the target container or element.
    #[serde(default)]
    role: Option<String>,
    /// Accessibility name of the target; only meaningful with `role`.
    #[serde(default)]
    name: Option<String>,
    /// Test id attribute value of the target container or element.
    #[serde(default)]
    testid: Option<String>,
    /// Container locator to narrow the search to a uniquely matched element.
    #[serde(default)]
    within: Option<Box<WithinArgs>>,
    /// Zero-based index when the locator matches more than one element.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    nth: Option<u64>,
    /// Explicit viewport coordinates to dispatch the wheel scroll at. Cannot be combined with a locator or `into_view`.
    #[serde(default)]
    at: Option<AtArgs>,
    /// Horizontal scroll delta in CSS pixels (positive scrolls right, negative scrolls left).
    #[serde(default)]
    delta_x: Option<f64>,
    /// Vertical scroll delta in CSS pixels (positive scrolls down, negative scrolls up).
    #[serde(default)]
    delta_y: Option<f64>,
    /// Scroll the uniquely matched target element into view; cannot be combined with `delta_x`, `delta_y`, or `at`.
    #[serde(default)]
    into_view: Option<bool>,
    /// How long to wait for the target element, in milliseconds. Defaults to 5000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
    /// How to respond if scrolling opens a JavaScript dialog.
    #[serde(default)]
    dialog: Option<DialogArg>,
}

/// Arguments of `browser.hover`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct HoverArgs {
    /// CSS selector of the element.
    #[serde(default)]
    css: Option<String>,
    /// XPath expression of the element.
    #[serde(default)]
    xpath: Option<String>,
    /// Visible text of the element, with whitespace normalized.
    #[serde(default)]
    text: Option<String>,
    /// Accessibility role of the element, for example `button`.
    #[serde(default)]
    role: Option<String>,
    /// Accessibility name of the element; only meaningful with `role`.
    #[serde(default)]
    name: Option<String>,
    /// Test id attribute value of the element.
    #[serde(default)]
    testid: Option<String>,
    /// Container locator to narrow the search to a uniquely matched element.
    #[serde(default)]
    within: Option<Box<WithinArgs>>,
    /// Zero-based index when the locator matches more than one element.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    nth: Option<u64>,
    /// Explicit viewport coordinates to hover at. Cannot be combined with a locator.
    #[serde(default)]
    at: Option<AtArgs>,
    /// How long to wait for the element, in milliseconds. Defaults to 5000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
    /// How to respond if hovering opens a JavaScript dialog.
    #[serde(default)]
    dialog: Option<DialogArg>,
}

/// One endpoint (`from` or `to`) of `browser.drag`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DragEndpointArgs {
    /// CSS selector of the endpoint element.
    #[serde(default)]
    css: Option<String>,
    /// XPath expression of the endpoint element.
    #[serde(default)]
    xpath: Option<String>,
    /// Visible text of the endpoint element, with whitespace normalized.
    #[serde(default)]
    text: Option<String>,
    /// Accessibility role of the endpoint element.
    #[serde(default)]
    role: Option<String>,
    /// Accessibility name of the endpoint element; only meaningful with `role`.
    #[serde(default)]
    name: Option<String>,
    /// Test id attribute value of the endpoint element.
    #[serde(default)]
    testid: Option<String>,
    /// Container locator to narrow the search to a uniquely matched element.
    #[serde(default)]
    within: Option<Box<WithinArgs>>,
    /// Zero-based index when the locator matches more than one element.
    #[schemars(extend("minimum" = 0))]
    #[serde(default)]
    nth: Option<u64>,
    /// Explicit viewport coordinates of the endpoint. Cannot be combined with a locator.
    #[serde(default)]
    at: Option<AtArgs>,
    /// Interactive session element reference, only allowed inside `da session`.
    #[serde(rename = "ref", default)]
    #[schemars(skip)]
    ref_id: Option<String>,
}

/// Arguments of `browser.drag`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DragArgs {
    /// Start endpoint (`css`, `xpath`, `text`, `role`, `testid`, or `at`).
    from: DragEndpointArgs,
    /// Destination endpoint (`css`, `xpath`, `text`, `role`, `testid`, or `at`).
    to: DragEndpointArgs,
    /// How long to wait for endpoints, in milliseconds. Defaults to 5000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
    /// How to respond if dragging opens a JavaScript dialog.
    #[serde(default)]
    dialog: Option<DialogArg>,
}

/// Arguments of `browser.set_clipboard`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetClipboardArgs {
    /// Plain text to write into the browser-scoped clipboard (supports `${env:NAME}` secrets).
    text: String,
    /// How long to wait for the clipboard write, in milliseconds. Defaults to 5000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

/// Arguments of `browser.read_clipboard`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadClipboardArgs {
    /// How long to wait for the clipboard read, in milliseconds. Defaults to 5000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

fn default_headless() -> bool {
    true
}

fn default_width() -> u32 {
    DEFAULT_WIDTH
}

fn default_height() -> u32 {
    DEFAULT_HEIGHT
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

fn default_navigation_timeout_ms() -> u64 {
    navigation_timeout_default()
}

/// The navigation budget a case gets when it does not name one.
///
/// A contended CI runner can spend longer than the built-in thirty seconds in
/// `Page.navigate` on a page that loads instantly elsewhere, so the default is
/// configurable through `DA_BROWSER_NAVIGATION_TIMEOUT_MS`. An unset, malformed
/// or implausible value falls back to the built-in default instead of failing a
/// case: the variable is an operator knob, not case content.
fn launch_timeout() -> Duration {
    static TIMEOUT: LazyLock<Duration> = LazyLock::new(|| {
        std::env::var(LAUNCH_TIMEOUT_ENV)
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|value| (1_000..=600_000).contains(value))
            .map(Duration::from_millis)
            .unwrap_or(LAUNCH_TIMEOUT)
    });
    *TIMEOUT
}

fn navigation_timeout_default() -> u64 {
    static TIMEOUT: LazyLock<u64> = LazyLock::new(|| {
        std::env::var(NAVIGATION_TIMEOUT_ENV)
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|value| (1_000..=600_000).contains(value))
            .unwrap_or(DEFAULT_NAVIGATION_TIMEOUT_MS)
    });
    *TIMEOUT
}

/// How long all failure evidence of one browser session may take.
const EVIDENCE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one explicit `browser.screenshot` may take.
const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long removing the masks may take after the screenshot itself.
const MASK_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);

/// Shared JavaScript helpers for frame traversal, coordinate transforms, and visibility.
const FRAME_GEOMETRY_HELPERS_JS: &str = r#"
var isBoxVisible = function (node, win) {
  if (!node || node.nodeType !== 1) return false;
  var view = win || (node.ownerDocument && node.ownerDocument.defaultView) || window;
  var style = view.getComputedStyle(node);
  var rect = node.getBoundingClientRect();
  return style.display !== 'none' &&
    style.visibility !== 'hidden' &&
    style.visibility !== 'collapse' &&
    rect.width > 0 &&
    rect.height > 0;
};
var collectEnclosingFrames = function (node) {
  var frames = [];
  var doc = node.nodeType === 9 ? node : node.ownerDocument;
  var win = doc && doc.defaultView;
  var topWin = window;
  try {
    topWin = window.top || window;
  } catch (e) {
    return null;
  }
  while (win && win !== topWin) {
    var frame = null;
    try {
      frame = win.frameElement;
    } catch (e) {
      return null;
    }
    if (!frame || !frame.isConnected) return null;
    frames.unshift(frame);
    doc = frame.ownerDocument;
    win = doc && doc.defaultView;
  }
  return frames;
};
var areEnclosingFramesVisible = function (frames) {
  for (var i = 0; i < frames.length; i++) {
    if (!isBoxVisible(frames[i], null)) return false;
  }
  return true;
};
var clipVisibleRect = function (target, win, doc, scrollableOnly) {
  var view = win || (target.ownerDocument && target.ownerDocument.defaultView) || window;
  var d = doc || target.ownerDocument || document;
  var r = target.getBoundingClientRect();
  var vW = view.innerWidth || (d.documentElement && d.documentElement.clientWidth) || 0;
  var vH = view.innerHeight || (d.documentElement && d.documentElement.clientHeight) || 0;
  var left = Math.max(0, r.left), top = Math.max(0, r.top);
  var right = Math.min(vW, r.right), bottom = Math.min(vH, r.bottom);
  var tcs = view.getComputedStyle(target);
  var isFixed = tcs && tcs.position === 'fixed';
  var anc = target.parentElement || (target.getRootNode && target.getRootNode().host) || null;
  while (anc && anc !== d.documentElement && anc !== d.body) {
    var acs = view.getComputedStyle(anc);
    var clipsFixed = acs.transform !== 'none' || acs.filter !== 'none' || acs.perspective !== 'none' || (acs.contain && acs.contain !== 'none');
    if (isFixed && clipsFixed) isFixed = false;
    if (!isFixed) {
      var ox = acs.overflowX, oy = acs.overflowY;
      var clipX = scrollableOnly
        ? ((ox === 'auto' || ox === 'scroll' || ox === 'overlay') && anc.scrollWidth > anc.clientWidth + 1)
        : ox !== 'visible';
      var clipY = scrollableOnly
        ? ((oy === 'auto' || oy === 'scroll' || oy === 'overlay') && anc.scrollHeight > anc.clientHeight + 1)
        : oy !== 'visible';
      if (clipX || clipY) {
        var ar = anc.getBoundingClientRect();
        var isSvg = anc.namespaceURI === 'http://www.w3.org/2000/svg';
        if (clipX) {
          var aLeft = ar.left + (isSvg ? 0 : (anc.clientLeft || 0));
          var aW = (!isSvg && typeof anc.clientWidth === 'number') ? anc.clientWidth : ar.width;
          left = Math.max(left, aLeft);
          right = Math.min(right, aLeft + aW);
        }
        if (clipY) {
          var aTop = ar.top + (isSvg ? 0 : (anc.clientTop || 0));
          var aH = (!isSvg && typeof anc.clientHeight === 'number') ? anc.clientHeight : ar.height;
          top = Math.max(top, aTop);
          bottom = Math.min(bottom, aTop + aH);
        }
      }
    }
    if (acs.position === 'fixed') isFixed = true;
    anc = anc.parentElement || (anc.getRootNode && anc.getRootNode().host) || null;
  }
  return { rect: r, left: left, top: top, right: right, bottom: bottom };
};
var isTopLayerElement = function (node) {
  if (!node || node.nodeType !== 1 || typeof node.matches !== 'function') return false;
  try {
    if (node.matches(':modal, :popover-open, :fullscreen')) return true;
  } catch (e) {}
  try {
    if (node.matches(':-webkit-full-screen')) return true;
  } catch (e) {}
  return false;
};
var checkAxisAlignedTransform = function (node, win, zoomOnly) {
  var cs = win.getComputedStyle(node);
  var sx = 1;
  var sy = 1;
  if (!zoomOnly) {
    if (win.SVGElement && node instanceof win.SVGElement) {
      return { ok: false, reason: 'SVG ancestor transforms cannot be mapped to viewport coordinates' };
    }
    if (cs.transform && cs.transform !== 'none') {
      var m = null;
      try {
        m = new (win.DOMMatrix || DOMMatrix)(cs.transform);
      } catch (e) {
        return { ok: false, reason: 'CSS transform `' + cs.transform + '` could not be parsed' };
      }
      if (!m.is2D || !isFinite(m.a) || !isFinite(m.b) || !isFinite(m.c) || !isFinite(m.d) || !isFinite(m.e) || !isFinite(m.f)) {
        return { ok: false, reason: '3D CSS transform `' + cs.transform + '` cannot be mapped as a 2D viewport coordinate' };
      }
      if (Math.abs(m.b) > 1e-6 || Math.abs(m.c) > 1e-6) {
        return { ok: false, reason: 'rotated or skewed CSS transform `' + cs.transform + '` cannot be mapped to axis-aligned viewport coordinates' };
      }
      if (m.a <= 0 || m.d <= 0) {
        return { ok: false, reason: 'non-positive or reflected CSS transform `' + cs.transform + '` cannot be mapped' };
      }
      sx *= m.a;
      sy *= m.d;
    }
    if (cs.rotate && cs.rotate !== 'none') {
      var rm = String(cs.rotate).trim().match(/^([+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?)(deg|rad|grad|turn)$/i);
      if (!rm || !isFinite(parseFloat(rm[1])) || Math.abs(parseFloat(rm[1])) > 1e-6) {
        return { ok: false, reason: 'CSS `rotate: ' + cs.rotate + '` cannot be mapped to axis-aligned viewport coordinates' };
      }
    }
    if (cs.scale && cs.scale !== 'none') {
      var sp = String(cs.scale).trim().split(/\s+/);
      var s0 = Number(sp[0]);
      var s1 = sp.length > 1 ? Number(sp[1]) : s0;
      var s2 = sp.length > 2 ? Number(sp[2]) : 1;
      if (sp.length > 3 || !isFinite(s0) || !isFinite(s1) || !isFinite(s2) || s0 <= 0 || s1 <= 0 || Math.abs(s2 - 1) > 1e-6) {
        return { ok: false, reason: 'CSS `scale: ' + cs.scale + '` cannot be mapped to 2D viewport coordinates' };
      }
      sx *= s0;
      sy *= s1;
    }
    if (cs.translate && cs.translate !== 'none') {
      var tp = String(cs.translate).trim().split(/\s+/);
      if (tp.length > 2) {
        var tz = parseFloat(tp[2]);
        if (!isFinite(tz) || Math.abs(tz) > 1e-6) {
          return { ok: false, reason: '3D CSS `translate: ' + cs.translate + '` cannot be mapped' };
        }
      }
    }
    if (cs.offsetPath && cs.offsetPath !== 'none') {
      return { ok: false, reason: 'CSS `offset-path` transform cannot be mapped' };
    }
  }
  if (cs.zoom && cs.zoom !== 'normal') {
    var zm = parseFloat(cs.zoom);
    if (String(cs.zoom).indexOf('%') !== -1) zm /= 100;
    if (!isFinite(zm) || zm <= 0) {
      return { ok: false, reason: 'non-positive CSS `zoom: ' + cs.zoom + '` cannot be mapped' };
    }
    sx *= zm;
    sy *= zm;
  }
  return { ok: true, sx: sx, sy: sy };
};
var checkTransformChain = function (startNode, doc) {
  var win = (doc && doc.defaultView) || window;
  var sx = 1;
  var sy = 1;
  var cur = startNode;
  var crossedTopLayer = false;
  while (cur && cur.nodeType === 1) {
    var step = checkAxisAlignedTransform(cur, win, crossedTopLayer);
    if (!step.ok) return step;
    sx *= step.sx;
    sy *= step.sy;
    // Top-layer elements use the initial containing block and escape ancestor
    // CSS transforms, while CSS `zoom` still inherits across the tree.
    if (isTopLayerElement(cur)) crossedTopLayer = true;
    cur = cur.parentElement || (cur.parentNode && cur.parentNode.host) || null;
  }
  return { ok: true, sx: sx, sy: sy };
};
var frameTransform = function (frame) {
  var doc = frame.ownerDocument || document;
  var fv = doc.defaultView || window;
  var chain = checkTransformChain(frame, doc);
  if (!chain.ok) return chain;
  var fr = frame.getBoundingClientRect();
  var fs = fv.getComputedStyle(frame);
  var cssBl = parseFloat(fs.borderLeftWidth) || 0;
  var cssBt = parseFloat(fs.borderTopWidth) || 0;
  var borderLeft = frame.clientLeft > cssBl + 0.5 ? frame.clientLeft : (cssBl || frame.clientLeft || 0);
  var borderTop = frame.clientTop > cssBt + 0.5 ? frame.clientTop : (cssBt || frame.clientTop || 0);
  var padLeft = parseFloat(fs.paddingLeft) || 0;
  var padTop = parseFloat(fs.paddingTop) || 0;
  var borderRight = parseFloat(fs.borderRightWidth) || 0;
  var borderBottom = parseFloat(fs.borderBottomWidth) || 0;
  var padRight = parseFloat(fs.paddingRight) || 0;
  var padBottom = parseFloat(fs.paddingBottom) || 0;
  var cssW = parseFloat(fs.width);
  var cssH = parseFloat(fs.height);
  var isBorderBox = fs.boxSizing === 'border-box';
  var localW = isFinite(cssW) && cssW > 0
    ? (isBorderBox ? cssW : cssW + borderLeft + borderRight + padLeft + padRight)
    : frame.offsetWidth;
  var localH = isFinite(cssH) && cssH > 0
    ? (isBorderBox ? cssH : cssH + borderTop + borderBottom + padTop + padBottom)
    : frame.offsetHeight;
  if (!isFinite(localW) || localW <= 0 || !isFinite(localH) || localH <= 0 || !isFinite(fr.width) || fr.width <= 0 || !isFinite(fr.height) || fr.height <= 0) {
    return { ok: false, reason: 'enclosing frame has non-positive layout dimensions' };
  }
  if (Math.abs(fr.width - localW * chain.sx) > Math.max(2, localW * chain.sx * 0.02) ||
      Math.abs(fr.height - localH * chain.sy) > Math.max(2, localH * chain.sy * 0.02)) {
    return { ok: false, reason: 'enclosing frame bounding box does not match axis-aligned transform geometry' };
  }
  var sx = fr.width / localW;
  var sy = fr.height / localH;
  return {
    ok: true,
    rect: fr,
    sx: sx,
    sy: sy,
    ox: fr.left + sx * (borderLeft + padLeft),
    oy: fr.top + sy * (borderTop + padTop),
    contentRight: fr.right - sx * (borderRight + padRight),
    contentBottom: fr.bottom - sy * (borderBottom + padBottom)
  };
};
var mapLocalPointToViewport = function (el, lx, ly) {
  var frames = collectEnclosingFrames(el);
  if (!frames) return { ok: false, reason: 'cross-origin or detached enclosing frame' };
  var curX = lx;
  var curY = ly;
  for (var i = frames.length - 1; i >= 0; i--) {
    var f = frames[i];
    var fDoc = f.ownerDocument || document;
    var fWin = fDoc.defaultView || window;
    var fb = frameTransform(f);
    if (!fb.ok) return { ok: false, reason: fb.reason };
    var px = fb.ox + fb.sx * curX;
    var py = fb.oy + fb.sy * curY;
    var fVw = fWin.innerWidth || (fDoc.documentElement && fDoc.documentElement.clientWidth) || 0;
    var fVh = fWin.innerHeight || (fDoc.documentElement && fDoc.documentElement.clientHeight) || 0;
    if (px < 0 || px >= fVw || py < 0 || py >= fVh) {
      f.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
      fb = frameTransform(f);
      if (!fb.ok) return { ok: false, reason: fb.reason };
      px = fb.ox + fb.sx * curX;
      py = fb.oy + fb.sy * curY;
      if (px < 0 || px >= fVw || py < 0 || py >= fVh) {
        fWin.scrollBy(px - fVw / 2, py - fVh / 2);
        fb = frameTransform(f);
        if (!fb.ok) return { ok: false, reason: fb.reason };
        px = fb.ox + fb.sx * curX;
        py = fb.oy + fb.sy * curY;
      }
    }
    curX = px;
    curY = py;
  }
  return { ok: true, x: curX, y: curY };
};
"#;

/// Composed-tree helpers shared by every script that must see into open shadow
/// roots.
///
/// `collectDeepElements` walks `root` in composed pre-order: it yields each
/// element, then the elements of the element's open `shadowRoot`, then the
/// element's light children. That is the order `querySelectorAll` would use if it
/// pierced roots, so `nth` keeps naming the element a reader sees first.
///
/// `composedContains` answers `Node.contains` across shadow boundaries by
/// climbing through a `ShadowRoot` to its host. A closed root has no accessible
/// `shadowRoot`, so both helpers stop at the host, which is why the driver
/// reports closed roots instead of pretending to search them.
const COMPOSED_HELPERS_JS: &str = r#"
var collectDeepElements = function (root) {
  if (!root) return [];
  var out = [];
  var walk = function (node) {
    var kids = node ? node.children : null;
    if (!kids) return;
    for (var i = 0; i < kids.length; i++) {
      var child = kids[i];
      out.push(child);
      if (child.shadowRoot) walk(child.shadowRoot);
      walk(child);
    }
  };
  if (root.shadowRoot) walk(root.shadowRoot);
  walk(root);
  return out;
};
var collectDeepMatches = function (root, selector) {
  // querySelectorAll keeps standard `:scope` semantics per search root, so it is
  // evaluated once on the root and once on every open shadow root instead of
  // testing candidates with matches(), where `:scope` would name the candidate.
  if (!root) return [];
  var out = [];
  var push = function (nodes) {
    for (var i = 0; i < nodes.length; i++) {
      if (out.indexOf(nodes[i]) === -1) out.push(nodes[i]);
    }
  };
  push(root.querySelectorAll(selector));
  // A `within` container can itself be a shadow host, and its own root's
  // contents are not part of `root.querySelectorAll`.
  if (root.shadowRoot) push(root.shadowRoot.querySelectorAll(selector));
  var elements = collectDeepElements(root);
  for (var i = 0; i < elements.length; i++) {
    if (elements[i].shadowRoot) push(elements[i].shadowRoot.querySelectorAll(selector));
  }
  return out;
};
var composedContains = function (ancestor, node) {
  if (!ancestor || !node) return false;
  var cur = node;
  while (cur) {
    if (cur === ancestor) return true;
    if (cur.parentNode) {
      cur = cur.parentNode;
      continue;
    }
    cur = cur.nodeType === 11 && cur.host ? cur.host : null;
  }
  return false;
};
// Returns true only when `candidateHost` is a built-in browser user-agent
// shadow host (elements where author `attachShadow()` is forbidden by the DOM
// spec, such as `<input type="date">` / `<input type="time">` hosting internal
// `spinbutton` controls) enclosing `node` across a shadow boundary. Author
// closed shadow roots (`attachShadow({ mode: 'closed' })` on `<div>` or custom
// elements) remain unpierced so `da` reports them honestly.
var isUserAgentShadowHostOf = function (candidateHost, node) {
  if (!candidateHost || !node || candidateHost.shadowRoot) return false;
  var tag = candidateHost.tagName ? candidateHost.tagName.toUpperCase() : '';
  if (
    tag !== 'INPUT' &&
    tag !== 'TEXTAREA' &&
    tag !== 'SELECT' &&
    tag !== 'VIDEO' &&
    tag !== 'AUDIO' &&
    tag !== 'DETAILS' &&
    tag !== 'METER' &&
    tag !== 'PROGRESS'
  ) {
    return false;
  }
  var root = typeof node.getRootNode === 'function' ? node.getRootNode() : null;
  while (root && root.nodeType === 11 && root.host) {
    var host = root.host;
    if (host === candidateHost) return true;
    root = typeof host.getRootNode === 'function' ? host.getRootNode() : null;
  }
  return false;
};
"#;

/// Frame traversal, coordinate transforms and visibility checks, plus the
/// composed-tree helpers.
static FRAME_HELPERS_JS: LazyLock<String> =
    LazyLock::new(|| format!("{FRAME_GEOMETRY_HELPERS_JS}\n{COMPOSED_HELPERS_JS}"));

/// Builds the JavaScript that covers every visible editable field with an opaque
/// `#000` box, including fields inside open shadow roots, accessible same-origin
/// and nested iframes, and browser top-layer elements (`:modal`, `:popover-open`,
/// `:fullscreen`).
///
/// When `mask_cross_origin_frames` is `true` (used by `model/locate`), any visible
/// `<iframe>` or `<frame>` whose `contentDocument` is inaccessible (`null` or
/// cross-origin `SecurityError`) is covered across its entire bounding box so raw
/// pixels inside cross-origin frames can never reach external vision hooks.
///
/// Normal-flow targets use `position: fixed` masks on `document.documentElement`
/// at the highest `z-index` (or on each `<frame>` document in `<frameset>` pages).
/// Targets in or inside a top-layer element use a `popover="manual"` mask layer
/// opened after existing top-layer entries so modal `<dialog>`s, popovers, and
/// fullscreen elements cannot paint over `#000` masks, while normal-flow masks
/// stay behind open top-layer dialogs. Fails clearly instead of leaving uncovered
/// pixels if a frame, root element, or top-layer host cannot be mapped accurately.
fn build_mask_inputs_script(mask_cross_origin_frames: bool, full_page: bool) -> String {
    let helpers = FRAME_HELPERS_JS.as_str();
    let mask_xorigin = if mask_cross_origin_frames {
        "true"
    } else {
        "false"
    };
    let full_page_js = if full_page { "true" } else { "false" };
    format!(
        r#"(function () {{
{helpers}
  var maskCrossOriginFrames = {mask_xorigin};
  var fullPage = {full_page_js};
  var normalPosition = fullPage ? 'absolute' : 'fixed';
  var skipped = ['button', 'submit', 'reset', 'checkbox', 'radio', 'image', 'hidden', 'range', 'color'];
  var masks = [];
  var cleanupNodes = [];
  var topLayers = [];
  var isFrameset = Boolean(document.body && document.body.tagName === 'FRAMESET');
  var fail = function (reason) {{
    for (var m = 0; m < cleanupNodes.length; m++) {{
      cleanupNodes[m].remove();
    }}
    return {{ ok: false, reason: reason }};
  }};
  var createHtmlEl = function (hostDoc, tag) {{
    return typeof hostDoc.createElementNS === 'function'
      ? hostDoc.createElementNS('http://www.w3.org/1999/xhtml', tag)
      : hostDoc.createElement(tag);
  }};
  var measureProbeMap = function (hostDoc, parent, positionMode, collapsedReason) {{
    var probe = createHtmlEl(hostDoc, 'div');
    probe.style.cssText = 'position:' + positionMode + '!important;inset:auto!important;right:auto!important;bottom:auto!important;box-sizing:border-box!important;left:0px!important;top:0px!important;width:100px!important;height:100px!important;border:0!important;padding:0!important;margin:0!important;visibility:hidden!important;pointer-events:none!important;';
    parent.appendChild(probe);
    var pr = probe.getBoundingClientRect();
    probe.remove();
    if (!isFinite(pr.width) || !isFinite(pr.height) || pr.width <= 0 || pr.height <= 0) {{
      return {{ ok: false, reason: collapsedReason }};
    }}
    return {{ ok: true, ox: pr.left, oy: pr.top, sx: pr.width / 100, sy: pr.height / 100 }};
  }};
  var measureHostMap = function (hostDoc) {{
    var root = hostDoc && hostDoc.documentElement;
    if (!root) return {{ ok: false, reason: 'document root element is missing' }};
    var win = hostDoc.defaultView || window;
    var chain = checkTransformChain(root, hostDoc);
    if (!chain.ok) return chain;
    var rcs = win.getComputedStyle(root);
    var rootMoved = fullPage ||
      (rcs.transform && rcs.transform !== 'none') ||
      (rcs.scale && rcs.scale !== 'none') ||
      (rcs.translate && rcs.translate !== 'none') ||
      Math.abs(chain.sx - 1) > 1e-6 ||
      Math.abs(chain.sy - 1) > 1e-6;
    if (!rootMoved) {{
      return {{ ok: true, ox: 0, oy: 0, sx: 1, sy: 1 }};
    }}
    return measureProbeMap(hostDoc, root, normalPosition, 'document root has collapsed transform geometry');
  }};
  var ensureTopLayer = function (hostDoc) {{
    for (var i = 0; i < topLayers.length; i++) {{
      if (topLayers[i].doc === hostDoc) return topLayers[i].entry;
    }}
    var root = hostDoc && hostDoc.documentElement;
    if (!root) {{
      var missing = {{ ok: false, reason: 'document root element is missing' }};
      topLayers.push({{ doc: hostDoc, entry: missing }});
      return missing;
    }}
    try {{
      var st = createHtmlEl(hostDoc, 'style');
      st.setAttribute('data-da-screenshot-mask-style', '');
      st.textContent = '[data-da-screenshot-mask-layer]::backdrop{{display:none!important;background:transparent!important;opacity:0!important;}}';
      (hostDoc.head || root).appendChild(st);
      cleanupNodes.push(st);
    }} catch (e) {{}}
    var layer = createHtmlEl(hostDoc, 'div');
    layer.setAttribute('data-da-screenshot-mask-layer', '');
    layer.setAttribute('popover', 'manual');
    layer.style.cssText = 'position:fixed!important;inset:auto!important;left:0px!important;top:0px!important;right:auto!important;bottom:auto!important;width:0px!important;height:0px!important;min-width:0!important;min-height:0!important;max-width:none!important;max-height:none!important;border:0!important;padding:0!important;margin:0!important;overflow:visible!important;background:transparent!important;transform:none!important;rotate:none!important;scale:none!important;translate:none!important;clip-path:none!important;filter:none!important;contain:none!important;opacity:1!important;visibility:visible!important;pointer-events:none!important;z-index:2147483647!important;';
    root.appendChild(layer);
    cleanupNodes.push(layer);
    var opened = false;
    try {{
      if (typeof layer.showPopover === 'function') {{
        layer.showPopover();
        layer.style.setProperty('display', 'block', 'important');
        opened = typeof layer.matches === 'function' && layer.matches(':popover-open');
      }}
    }} catch (e) {{
      opened = false;
    }}
    if (!opened) {{
      var failed = {{ ok: false, reason: 'screenshot mask could not enter the browser top layer' }};
      topLayers.push({{ doc: hostDoc, entry: failed }});
      return failed;
    }}
    var map = measureProbeMap(hostDoc, layer, 'fixed', 'top-layer mask container has collapsed geometry');
    var entry = map.ok ? {{ ok: true, layer: layer, map: map }} : map;
    topLayers.push({{ doc: hostDoc, entry: entry }});
    return entry;
  }};
  var hasTopLayerAncestor = function (node) {{
    var cur = node;
    while (cur) {{
      if (cur.nodeType === 1 && isTopLayerElement(cur)) return true;
      cur = cur.parentElement || (cur.parentNode && cur.parentNode.host) || null;
    }}
    return false;
  }};
  var topHost = isFrameset ? {{ ok: true, ox: 0, oy: 0, sx: 1, sy: 1 }} : measureHostMap(document);
  var appendMask = function (hostDoc, parent, hostMap, positionMode, left, top, width, height) {{
    if (!hostDoc || !parent || width <= 0 || height <= 0) return true;
    var cssLeft = (left - hostMap.ox) / hostMap.sx;
    var cssTop = (top - hostMap.oy) / hostMap.sy;
    var cssW = width / hostMap.sx;
    var cssH = height / hostMap.sy;
    var mask = createHtmlEl(hostDoc, 'div');
    mask.setAttribute('data-da-screenshot-mask', '');
    mask.style.cssText = 'position:' + positionMode + '!important;inset:auto!important;right:auto!important;bottom:auto!important;box-sizing:border-box!important;display:block!important;visibility:visible!important;left:' + cssLeft + 'px!important;top:' + cssTop + 'px!important;width:' + cssW + 'px!important;height:' + cssH + 'px!important;min-width:0!important;min-height:0!important;max-width:none!important;max-height:none!important;background:#000!important;opacity:1!important;border:0!important;padding:0!important;margin:0!important;transform:none!important;clip-path:none!important;filter:none!important;contain:none!important;z-index:2147483647!important;pointer-events:none!important;';
    parent.appendChild(mask);
    masks.push(mask);
    cleanupNodes.push(mask);
    var mr = mask.getBoundingClientRect();
    if (!isFinite(mr.width) || mr.width <= 0 || !isFinite(mr.height) || mr.height <= 0 ||
        mr.left > left + 1 || mr.top > top + 1 ||
        mr.right < left + width - 1 || mr.bottom < top + height - 1) {{
      return false;
    }}
    return true;
  }};
  var coverRect = function (doc, target, rect, ox, oy, sx, sy, clip, parentInTopLayer, frameBlocked, coverErrMsg) {{
    if (frameBlocked) return fail(frameBlocked);
    var useTopLayer = parentInTopLayer || hasTopLayerAncestor(target);
    var inChildFrameDoc = isFrameset && doc !== document;
    var hostDoc = inChildFrameDoc ? doc : document;
    var left = inChildFrameDoc ? rect.left : ox + sx * rect.left;
    var top = inChildFrameDoc ? rect.top : oy + sy * rect.top;
    var right = inChildFrameDoc ? rect.right : ox + sx * rect.right;
    var bottom = inChildFrameDoc ? rect.bottom : oy + sy * rect.bottom;
    if (!inChildFrameDoc && clip) {{
      left = Math.max(left, clip.left);
      top = Math.max(top, clip.top);
      right = Math.min(right, clip.right);
      bottom = Math.min(bottom, clip.bottom);
    }}
    if (right <= left || bottom <= top) return null;
    left = Math.floor(left);
    top = Math.floor(top);
    right = Math.ceil(right);
    bottom = Math.ceil(bottom);
    var parent;
    var hostMap;
    var positionMode;
    if (useTopLayer) {{
      var layerEntry = ensureTopLayer(hostDoc);
      if (!layerEntry.ok) return fail(layerEntry.reason);
      parent = layerEntry.layer;
      hostMap = layerEntry.map;
      positionMode = 'fixed';
    }} else {{
      hostMap = hostDoc === document ? topHost : measureHostMap(hostDoc);
      if (!hostMap.ok) return fail(hostMap.reason);
      parent = hostDoc.documentElement;
      positionMode = normalPosition;
    }}
    if (!appendMask(hostDoc, parent, hostMap, positionMode, left, top, right - left, bottom - top)) {{
      return fail(coverErrMsg);
    }}
    return null;
  }};
  var collectDoc = function (doc, ox, oy, sx, sy, clip, parentInTopLayer, frameBlocked) {{
    var win = doc.defaultView || window;
    var all = collectDeepElements(doc);
    for (var i = 0; i < all.length; i++) {{
      var el = all[i];
      if (el.nodeType !== 1 || !el.matches('input, textarea, select, [contenteditable]')) continue;
      var tag = el.tagName;
      var field = tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT';
      if (!field && !el.isContentEditable) continue;
      if (tag === 'INPUT' && skipped.indexOf((el.type || 'text').toLowerCase()) !== -1) continue;
      if (!isBoxVisible(el, win)) continue;
      var fieldErr = coverRect(doc, el, el.getBoundingClientRect(), ox, oy, sx, sy, clip, parentInTopLayer, frameBlocked, 'screenshot mask could not cover transformed field');
      if (fieldErr) return fieldErr;
    }}
    for (var j = 0; j < all.length; j++) {{
      var frame = all[j];
      if (frame.nodeType !== 1 || !frame.matches('iframe, frame')) continue;
      if (!isBoxVisible(frame, win)) continue;
      var childDoc = null;
      try {{
        childDoc = frame.contentDocument;
      }} catch (e) {{
        childDoc = null;
      }}
      if (!childDoc) {{
        if (!maskCrossOriginFrames) continue;
        var xChain = checkTransformChain(frame, doc);
        if (!xChain.ok) return fail(xChain.reason);
        var xErr = coverRect(doc, frame, frame.getBoundingClientRect(), ox, oy, sx, sy, clip, parentInTopLayer, frameBlocked, 'screenshot mask could not cover cross-origin frame');
        if (xErr) return xErr;
        continue;
      }}
      var childInTopLayer = !isFrameset && (parentInTopLayer || hasTopLayerAncestor(frame));
      if (frameBlocked) {{
        var blockedErr = collectDoc(childDoc, 0, 0, 1, 1, null, childInTopLayer, frameBlocked);
        if (blockedErr) return blockedErr;
        continue;
      }}
      var fTr = frameTransform(frame);
      if (!fTr.ok) {{
        var trErr = collectDoc(childDoc, 0, 0, 1, 1, null, childInTopLayer, fTr.reason);
        if (trErr) return trErr;
        continue;
      }}
      var childOx = ox + sx * fTr.ox;
      var childOy = oy + sy * fTr.oy;
      var childSx = sx * fTr.sx;
      var childSy = sy * fTr.sy;
      var nextClip = {{
        left: childOx,
        top: childOy,
        right: ox + sx * fTr.contentRight,
        bottom: oy + sy * fTr.contentBottom
      }};
      if (clip) {{
        nextClip.left = Math.max(nextClip.left, clip.left);
        nextClip.top = Math.max(nextClip.top, clip.top);
        nextClip.right = Math.min(nextClip.right, clip.right);
        nextClip.bottom = Math.min(nextClip.bottom, clip.bottom);
      }}
      if (nextClip.right <= nextClip.left || nextClip.bottom <= nextClip.top) continue;
      var childErr = collectDoc(childDoc, childOx, childOy, childSx, childSy, nextClip, childInTopLayer, null);
      if (childErr) return childErr;
    }}
    return null;
  }};
  var err = collectDoc(document, 0, 0, 1, 1, null, false, null);
  if (err) return err;
  return {{ ok: true, count: masks.length, hidden: document.visibilityState === 'hidden' }};
}})()"#
    )
}

static MASK_INPUTS_SCRIPT: LazyLock<String> =
    LazyLock::new(|| build_mask_inputs_script(false, false));

static MASK_INPUTS_FULL_PAGE_SCRIPT: LazyLock<String> =
    LazyLock::new(|| build_mask_inputs_script(false, true));

static MASK_INPUTS_AND_CROSS_ORIGIN_FRAMES_SCRIPT: LazyLock<String> =
    LazyLock::new(|| build_mask_inputs_script(true, false));

/// JavaScript that removes every mask, top-layer mask host, helper style, and
/// Set-of-Mark badge overlay this module added across the top document and any
/// accessible same-origin frames, including elements inside open shadow roots.
static REMOVE_MASKS_SCRIPT: LazyLock<String> = LazyLock::new(|| {
    format!(
        r#"(function () {{
  {COMPOSED_HELPERS_JS}
  var removed = 0;
  var cleanDoc = function (doc) {{
    var all = collectDeepElements(doc);
    for (var i = 0; i < all.length; i++) {{
      var node = all[i];
      if (node.hasAttribute('data-da-screenshot-mask') ||
          node.hasAttribute('data-da-som-badge')) {{
        node.remove();
        removed++;
      }} else if (node.hasAttribute('data-da-screenshot-mask-layer') ||
                 node.hasAttribute('data-da-screenshot-mask-style')) {{
        node.remove();
      }}
    }}
    for (var j = 0; j < all.length; j++) {{
      var frame = all[j];
      if (!frame.matches('iframe, frame')) continue;
      var childDoc = null;
      try {{
        childDoc = frame.contentDocument;
      }} catch (e) {{
        childDoc = null;
      }}
      if (childDoc) cleanDoc(childDoc);
    }}
  }};
  cleanDoc(document);
  return removed;
}})()"#
    )
});

/// Maximum number of Set-of-Mark badges drawn on a single viewport capture.
const MAX_SOM_MARKS: usize = 80;

/// JavaScript that draws non-occluding Set-of-Mark (SoM) outlines and compact
/// numeric pills over visible interactive elements after `#000000` input masks
/// are already installed.
///
/// Security invariant: for any editable element (`input`, `textarea`, `select`,
/// `[contenteditable]`, or editable ARIA roles), labels read ONLY static
/// non-value metadata (`aria-label`, non-editable `aria-labelledby`, `<label>`,
/// `placeholder`, `title`, `name`) and NEVER read `.value`, `.innerText`, or
/// `.textContent`.
static SOM_ANNOTATE_SCRIPT: LazyLock<String> = LazyLock::new(|| {
    let helpers = FRAME_HELPERS_JS.as_str();
    format!(
        r#"(function () {{
{helpers}
  var maxMarks = {MAX_SOM_MARKS};
  var vpW = window.innerWidth || (document.documentElement && document.documentElement.clientWidth) || 0;
  var vpH = window.innerHeight || (document.documentElement && document.documentElement.clientHeight) || 0;
  if (vpW <= 0 || vpH <= 0 || !document.documentElement) return {{ ok: true, marks: [] }};

  var norm = function (s) {{
    return String(s === null || s === undefined ? '' : s).replace(/\s+/g, ' ').trim();
  }};
  var interactiveRoles = {{
    button: 1, link: 1, textbox: 1, searchbox: 1, checkbox: 1, radio: 1,
    switch: 1, combobox: 1, listbox: 1, option: 1, menuitem: 1,
    menuitemcheckbox: 1, menuitemradio: 1, tab: 1, slider: 1, spinbutton: 1, treeitem: 1
  }};
  var editableRoles = {{
    textbox: 1, searchbox: 1, combobox: 1, spinbutton: 1
  }};
  var isEditable = function (el, tag) {{
    if (tag === 'input' || tag === 'textarea' || tag === 'select') return true;
    if (el.isContentEditable) return true;
    var ce = el.getAttribute && el.getAttribute('contenteditable');
    if (ce !== null && ce !== undefined && norm(ce).toLowerCase() !== 'false') return true;
    var r = norm(el.getAttribute && el.getAttribute('role')).toLowerCase();
    return Boolean(r && editableRoles[r]);
  }};
  var safeStaticText = function (root) {{
    if (!root) return '';
    var out = [];
    var walk = function (node) {{
      if (!node) return;
      if (node.nodeType === 3) {{
        var txt = norm(node.nodeValue);
        if (txt) out.push(txt);
        return;
      }}
      if (node.nodeType !== 1) return;
      var cTag = node.tagName ? node.tagName.toLowerCase() : '';
      if (cTag === 'script' || cTag === 'style' || cTag === 'noscript' || cTag === 'option' || cTag === 'optgroup') return;
      if (node.hasAttribute && (node.hasAttribute('data-da-screenshot-mask') || node.hasAttribute('data-da-som-badge') || node.hasAttribute('data-da-screenshot-mask-layer'))) return;
      if (isEditable(node, cTag)) return;
      if (node.shadowRoot) {{
        var sKids = node.shadowRoot.childNodes;
        for (var s = 0; s < sKids.length; s++) walk(sKids[s]);
      }}
      var kids = node.childNodes;
      for (var k = 0; k < kids.length; k++) walk(kids[k]);
    }};
    walk(root);
    return norm(out.join(' '));
  }};
  var inferredRole = function (el, tag) {{
    var explicit = norm(el.getAttribute && el.getAttribute('role')).toLowerCase();
    if (explicit) return explicit;
    if (tag === 'button' || tag === 'summary') return 'button';
    if (tag === 'a') return 'link';
    if (tag === 'textarea') return 'textbox';
    if (tag === 'select') return 'combobox';
    if (tag === 'input') {{
      var ty = norm(el.type || 'text').toLowerCase();
      if (ty === 'checkbox') return 'checkbox';
      if (ty === 'radio') return 'radio';
      if (ty === 'search') return 'searchbox';
      if (ty === 'number') return 'spinbutton';
      if (ty === 'range') return 'slider';
      if (ty === 'submit' || ty === 'button' || ty === 'reset') return 'button';
      return 'textbox';
    }}
    if (el.isContentEditable) return 'textbox';
    return 'button';
  }};
  var isInteractive = function (el, tag, win) {{
    if (!el || el.nodeType !== 1) return false;
    if (el.hasAttribute('data-da-screenshot-mask') || el.hasAttribute('data-da-som-badge') || el.hasAttribute('data-da-screenshot-mask-layer')) return false;
    if (tag === 'button' || tag === 'select' || tag === 'textarea' || tag === 'summary') return true;
    if (tag === 'a' && el.hasAttribute('href')) return true;
    if (tag === 'input' && norm(el.type || 'text').toLowerCase() !== 'hidden') return true;
    if (el.isContentEditable) return true;
    var role = norm(el.getAttribute('role')).toLowerCase();
    if (role && interactiveRoles[role]) return true;
    if (el.hasAttribute('onclick')) return true;
    var ti = el.getAttribute('tabindex');
    if (ti !== null && ti !== '' && parseInt(ti, 10) >= 0) return true;
    return false;
  }};
  var safeLabel = function (el, tag, editable) {{
    var aria = norm(el.getAttribute('aria-label'));
    if (aria) return aria.slice(0, 64);
    var labelledBy = norm(el.getAttribute('aria-labelledby'));
    if (labelledBy && el.ownerDocument) {{
      var parts = [];
      var ids = labelledBy.split(' ');
      for (var i = 0; i < ids.length; i++) {{
        var refEl = el.ownerDocument.getElementById(ids[i]);
        if (refEl) {{
          var lt = safeStaticText(refEl);
          if (lt) parts.push(lt);
        }}
      }}
      if (parts.length > 0) return parts.join(' ').slice(0, 64);
    }}
    if (el.labels && el.labels.length > 0) {{
      var lparts = [];
      for (var j = 0; j < el.labels.length; j++) {{
        var ltxt = safeStaticText(el.labels[j]);
        if (ltxt) lparts.push(ltxt);
      }}
      if (lparts.length > 0) return lparts.join(' ').slice(0, 64);
    }}
    var ph = norm(el.getAttribute('placeholder'));
    if (ph) return ph.slice(0, 64);
    var title = norm(el.getAttribute('title'));
    if (title) return title.slice(0, 64);
    if (editable) {{
      return norm(el.getAttribute('name')).slice(0, 64);
    }}
    return safeStaticText(el).slice(0, 64);
  }};

  var marks = [];
  var collectDoc = function (doc, ox, oy, sx, sy, clip) {{
    if (marks.length >= maxMarks) return;
    var win = doc.defaultView || window;
    var all = collectDeepElements(doc);
    for (var i = 0; i < all.length && marks.length < maxMarks; i++) {{
      var el = all[i];
      var tag = el.tagName ? el.tagName.toLowerCase() : '';
      if (tag === 'iframe' || tag === 'frame') {{
        var childDoc = null;
        try {{
          childDoc = el.contentDocument;
          if (childDoc) void childDoc.URL;
        }} catch (e) {{
          childDoc = null;
        }}
        if (childDoc && childDoc.documentElement) {{
          var fr = el.getBoundingClientRect();
          if (fr.width > 0 && fr.height > 0) {{
            var fcs = win.getComputedStyle(el);
            var bl = el.clientLeft || parseFloat(fcs.borderLeftWidth) || 0;
            var bt = el.clientTop || parseFloat(fcs.borderTopWidth) || 0;
            var pl = parseFloat(fcs.paddingLeft) || 0;
            var pt = parseFloat(fcs.paddingTop) || 0;
            var childOx = ox + (fr.left + bl + pl) * sx;
            var childOy = oy + (fr.top + bt + pt) * sy;
            var childClip = {{
              left: clip ? Math.max(clip.left, childOx) : childOx,
              top: clip ? Math.max(clip.top, childOy) : childOy,
              right: clip ? Math.min(clip.right, ox + fr.right * sx) : (ox + fr.right * sx),
              bottom: clip ? Math.min(clip.bottom, oy + fr.bottom * sy) : (oy + fr.bottom * sy)
            }};
            if (childClip.right > childClip.left && childClip.bottom > childClip.top) {{
              collectDoc(childDoc, childOx, childOy, sx, sy, childClip);
            }}
          }}
        }}
        continue;
      }}
      if (!isInteractive(el, tag, win)) continue;
      var cs = win.getComputedStyle(el);
      if (!cs || cs.display === 'none' || cs.visibility === 'hidden' || parseFloat(cs.opacity) === 0) continue;
      var r = el.getBoundingClientRect();
      if (!r || r.width < 4 || r.height < 4) continue;
      var left = ox + r.left * sx;
      var top = oy + r.top * sy;
      var right = ox + r.right * sx;
      var bottom = oy + r.bottom * sy;
      if (clip) {{
        left = Math.max(left, clip.left);
        top = Math.max(top, clip.top);
        right = Math.min(right, clip.right);
        bottom = Math.min(bottom, clip.bottom);
      }}
      left = Math.max(0, left);
      top = Math.max(0, top);
      right = Math.min(vpW, right);
      bottom = Math.min(vpH, bottom);
      var w = right - left;
      var h = bottom - top;
      if (w < 4 || h < 4) continue;

      var editable = isEditable(el, tag);
      var id = marks.length + 1;
      marks.push({{
        id: id,
        role: inferredRole(el, tag),
        label: safeLabel(el, tag, editable),
        x: Math.round(left * 100) / 100,
        y: Math.round(top * 100) / 100,
        width: Math.round(w * 100) / 100,
        height: Math.round(h * 100) / 100
      }});
    }}
  }};

  collectDoc(document, 0, 0, 1, 1, null);

  var createHtmlEl = function (tag) {{
    return document.createElementNS
      ? document.createElementNS('http://www.w3.org/1999/xhtml', tag)
      : document.createElement(tag);
  }};
  var root = document.documentElement;
  for (var m = 0; m < marks.length; m++) {{
    var mark = marks[m];
    var box = createHtmlEl('div');
    box.setAttribute('data-da-som-badge', '');
    box.style.cssText = 'position:fixed!important;inset:auto!important;box-sizing:border-box!important;display:block!important;visibility:visible!important;left:' + mark.x + 'px!important;top:' + mark.y + 'px!important;width:' + mark.width + 'px!important;height:' + mark.height + 'px!important;border:1.5px solid #e11d48!important;background:transparent!important;padding:0!important;margin:0!important;z-index:2147483647!important;pointer-events:none!important;';
    root.appendChild(box);

    var pillTop = mark.y >= 14 ? (mark.y - 13) : (mark.y + mark.height + 1 <= vpH - 13 ? mark.y + mark.height + 1 : 0);
    var pillLeft = Math.max(0, Math.min(vpW - 22, mark.x));
    var pill = createHtmlEl('div');
    pill.setAttribute('data-da-som-badge', '');
    pill.textContent = String(mark.id);
    pill.style.cssText = 'position:fixed!important;inset:auto!important;box-sizing:border-box!important;display:block!important;visibility:visible!important;left:' + pillLeft + 'px!important;top:' + pillTop + 'px!important;padding:0 2px!important;margin:0!important;border:1px solid #9f1239!important;background:#fef08a!important;color:#000000!important;font:700 10px/11px monospace!important;z-index:2147483647!important;pointer-events:none!important;white-space:nowrap!important;';
    root.appendChild(pill);
  }}
  return {{ ok: true, marks: marks }};
}})()"#
    )
});

/// A deterministic way to name one element.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Locator {
    /// A CSS selector.
    Css(String),
    /// An XPath expression.
    Xpath(String),
    /// The visible text of an element, with whitespace normalized.
    Text(String),
    /// One accessibility role, optionally narrowed by an exact name.
    Role { role: String, name: Option<String> },
    /// An exact match on the session's configured test-id attribute.
    TestId(String),
}

/// One element target: a locator optionally narrowed by `within` and indexed by `nth`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ElementTarget {
    locator: Locator,
    within: Option<Box<ElementTarget>>,
    nth: Option<usize>,
}

impl ElementTarget {
    /// Builds a target from a parsed locator and its optional `within` / `nth` modifiers.
    fn from_parts(
        locator: Locator,
        within: Option<&WithinArgs>,
        nth: Option<u64>,
    ) -> Result<Self, String> {
        let within = within.map(Self::from_within).transpose()?.map(Box::new);
        let nth = nth
            .map(|index| {
                usize::try_from(index).map_err(|_| {
                    "invalid arguments: `nth` is too large for this platform".to_string()
                })
            })
            .transpose()?;
        Ok(Self {
            locator,
            within,
            nth,
        })
    }

    /// Parses a recursive `within` container into an [`ElementTarget`].
    fn from_within(args: &WithinArgs) -> Result<Self, String> {
        let locator = Locator::from_args(
            &args.css,
            &args.xpath,
            &args.text,
            &args.role,
            &args.name,
            &args.testid,
        )?;
        Self::from_parts(locator, args.within.as_deref(), args.nth)
    }

    /// Human-readable description of the target, including modifiers.
    fn describe_with(&self, testid_attribute: &str) -> String {
        let mut out = self.locator.describe_with(testid_attribute);
        if let Some(index) = self.nth {
            out.push_str(&format!(" (nth: {index})"));
        }
        if let Some(container) = &self.within {
            out.push_str(&format!(
                " within ({})",
                container.describe_with(testid_attribute)
            ));
        }
        out
    }
}

impl Locator {
    /// Reads exactly one locator from the optional arguments.
    ///
    /// `name` is not a locator of its own: it narrows `role`, so a case that
    /// gives only `name` is refused instead of being read as a broad match.
    fn from_args(
        css: &Option<String>,
        xpath: &Option<String>,
        text: &Option<String>,
        role: &Option<String>,
        name: &Option<String>,
        testid: &Option<String>,
    ) -> Result<Self, String> {
        if name.is_some() && role.is_none() {
            return Err(
                "invalid arguments: `name` can only be used with `role`; give `role` and `name` together"
                    .to_string(),
            );
        }
        let given = [
            css.is_some(),
            xpath.is_some(),
            text.is_some(),
            role.is_some(),
            testid.is_some(),
        ]
        .into_iter()
        .filter(|present| *present)
        .count();
        if given == 0 {
            return Err(
                "invalid arguments: give one locator: `css`, `xpath`, `text`, `role` or `testid`"
                    .to_string(),
            );
        }
        if given > 1 {
            return Err(
                "invalid arguments: locator fields cannot both be set; give exactly one of `css`, `xpath`, `text`, `role` and `testid`"
                    .to_string(),
            );
        }
        if let Some(value) = css {
            if value.trim().is_empty() {
                return Err("invalid arguments: `css` must not be empty".to_string());
            }
            return Ok(Self::Css(value.to_string()));
        }
        if let Some(value) = xpath {
            if value.trim().is_empty() {
                return Err("invalid arguments: `xpath` must not be empty".to_string());
            }
            return Ok(Self::Xpath(value.to_string()));
        }
        if let Some(value) = text {
            if value.trim().is_empty() {
                return Err("invalid arguments: `text` must not be empty".to_string());
            }
            return Ok(Self::Text(value.to_string()));
        }
        if let Some(value) = testid {
            if value.trim().is_empty() {
                return Err("invalid arguments: `testid` must not be empty".to_string());
            }
            return Ok(Self::TestId(value.to_string()));
        }
        let Some(role) = role else {
            return Err(
                "invalid arguments: give one locator: `css`, `xpath`, `text`, `role` or `testid`"
                    .to_string(),
            );
        };
        if role.trim().is_empty() {
            return Err("invalid arguments: `role` must not be empty".to_string());
        }
        if let Some(name) = name
            && name.trim().is_empty()
        {
            return Err("invalid arguments: `name` must not be empty".to_string());
        }
        Ok(Self::Role {
            role: role.clone(),
            name: name.clone(),
        })
    }

    /// The locator as an error message names it, using `testid_attribute` for `TestId`.
    fn describe_with(&self, testid_attribute: &str) -> String {
        match self {
            Self::Css(selector) => format!("CSS selector `{selector}`"),
            Self::Xpath(expression) => format!("XPath `{expression}`"),
            Self::Text(text) => format!("visible text `{text}`"),
            Self::Role {
                role,
                name: Some(name),
            } => format!("role `{role}` named `{name}`"),
            Self::Role { role, name: None } => format!("role `{role}`"),
            Self::TestId(id) => format!("test id `{id}` (`{testid_attribute}`)"),
        }
    }

    /// A JavaScript function body that resolves all candidates inside `root`
    /// (`document` or a `within` element) and returns either the selected
    /// element or a JSON status string (`missing`, `ambiguous`, `out_of_range`).
    ///
    /// Every user string is passed through `serde_json` so a quote or a
    /// backslash in it can never end the string literal or add code.
    ///
    /// `css` and `testid` walk the composed tree, so they reach elements inside
    /// any number of nested open shadow roots. `xpath` deliberately does not:
    /// `document.evaluate` cannot see into a shadow root (see `docs/guide.md`).
    fn resolve_body_with(&self, testid_attribute: &str, nth: Option<usize>) -> Option<String> {
        let collect = match self {
            Self::Css(selector) => format!(
                "{COMPOSED_HELPERS_JS}
var selector = {};
var matches = collectDeepMatches(root, selector);
var hiddenFound = false;",
                json_string(selector)
            ),
            Self::Xpath(expression) => format!(
                "var doc = root.nodeType === 9 ? root : (root.ownerDocument || document);\nvar snap = doc.evaluate({}, root, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null);\nvar matches = [];\nfor (var i = 0; i < snap.snapshotLength; i++) {{\n  var node = snap.snapshotItem(i);\n  if (node && node.nodeType === 1 && (root === doc || (node !== root && root.contains(node)))) matches.push(node);\n}}\nvar hiddenFound = false;",
                json_string(expression)
            ),
            Self::TestId(id) => format!(
                "{COMPOSED_HELPERS_JS}\nvar attr = {};\nvar wanted = {};\nvar all = collectDeepElements(root);\nvar matches = [];\nfor (var i = 0; i < all.length; i++) {{\n  if (all[i].getAttribute(attr) === wanted) matches.push(all[i]);\n}}\nvar hiddenFound = false;",
                json_string(testid_attribute),
                json_string(id)
            ),
            Self::Text(text) => text_collect_script(text),
            // The accessibility tree names this element; there is no selector
            // to evaluate in the page.
            Self::Role { .. } => return None,
        };
        let wanted_nth = match nth {
            Some(index) => index.to_string(),
            None => "null".to_string(),
        };
        Some(format!(
            "{collect}\nvar wantedNth = {wanted_nth};\n{RESOLVE_CANDIDATES_HELPER}"
        ))
    }
}

/// The body of a focus lookup, run with the located element as `el`.
///
/// `document.activeElement` reports the outermost shadow host, so the check
/// descends each open root to find the element that really holds focus.
const FOCUS_BODY: &str = "if (!el || !el.isConnected) return false; el.focus(); var doc = el.ownerDocument || document; var active = doc.activeElement; while (active && active.shadowRoot && active.shadowRoot.activeElement) active = active.shadowRoot.activeElement; if (active === el) return true; if (!active || active.shadowRoot) return false; var tag = active.tagName ? active.tagName.toUpperCase() : ''; if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT' && tag !== 'VIDEO' && tag !== 'AUDIO' && tag !== 'DETAILS' && tag !== 'METER' && tag !== 'PROGRESS') return false; var root = typeof el.getRootNode === 'function' ? el.getRootNode() : null; while (root && root.nodeType === 11 && root.host) { if (root.host === active) return true; root = typeof root.host.getRootNode === 'function' ? root.host.getRootNode() : null; } return false;";

/// The body of a text read, run with the located element as `el`.
const TEXT_BODY: &str =
    "if (!el) return ''; return String(el.textContent === null ? '' : el.textContent).trim();";

/// The body of a `browser.read` text read, run with the located element as `el`.
///
/// For `<textarea>` and allowlisted non-secret `<input>` types, reads live `.value`
/// so dynamically populated form controls return their current text instead of an
/// empty `textContent`. `<input type="password">` and `<input type="hidden">` fail
/// closed to `""` and never expose `.value`.
const READ_TEXT_BODY: &str = r#"if (!el) return '';
var tag = el.tagName ? el.tagName.toUpperCase() : '';
if (tag === 'TEXTAREA') {
  return String(el.value === undefined || el.value === null ? '' : el.value).trim();
}
if (tag === 'INPUT') {
  var attrType = String(el.getAttribute ? (el.getAttribute('type') || '') : '').toLowerCase();
  var propType = String(el.type || '').toLowerCase();
  if (attrType === 'password' || attrType === 'hidden' || propType === 'password' || propType === 'hidden') {
    return '';
  }
  if (
    propType === 'text' ||
    propType === 'search' ||
    propType === 'email' ||
    propType === 'url' ||
    propType === 'tel' ||
    propType === 'number' ||
    propType === 'date' ||
    propType === 'time' ||
    propType === 'datetime-local' ||
    propType === 'month' ||
    propType === 'week' ||
    propType === 'color' ||
    propType === 'range'
  ) {
    return String(el.value === undefined || el.value === null ? '' : el.value).trim();
  }
  return '';
}
return String(el.textContent === null ? '' : el.textContent).trim();"#;

/// The body of a visibility read, run with the located element as `el`.
static VISIBLE_BODY: LazyLock<String> = LazyLock::new(|| {
    let helpers = FRAME_HELPERS_JS.as_str();
    format!(
        r#"{helpers}
if (!el || el.nodeType !== 1 || !el.isConnected) return false;
var frames = collectEnclosingFrames(el);
if (!frames || !areEnclosingFramesVisible(frames)) return false;
return isBoxVisible(el, null);"#
    )
});

/// Inspects the element `browser.upload` resolved and reports whether it can
/// take files: a `<input type="file">` that is present and enabled.
///
/// A status object keeps "this is not a file input" and "this file input is
/// disabled" distinguishable without throwing, so the step can name the element
/// it actually matched.
const FILE_INPUT_STATE_BODY: &str = r#"if (!el || el.nodeType !== 1 || !el.isConnected) return { status: 'detached' };
var tag = el.tagName ? el.tagName.toLowerCase() : '';
var type = String(el.getAttribute('type') || '').toLowerCase();
if (tag !== 'input' || type !== 'file') {
  return { status: 'not_file_input', tag: tag, type: type };
}
var disabled = false;
try {
  disabled = el.matches(':disabled');
} catch (e) {
  disabled = Boolean(el.disabled);
}
return { status: 'ok', disabled: disabled, multiple: Boolean(el.multiple) };"#;

/// Reads back the file names the input holds after `DOM.setFileInputFiles`.
///
/// The names are the browser's own view of the selection, so the step reports
/// what the page sees instead of what it asked for.
const FILE_INPUT_NAMES_BODY: &str = r#"var names = [];
if (el && el.files) {
  for (var i = 0; i < el.files.length; i++) names.push(String(el.files[i].name));
}
return names;"#;

/// Replaces a matched `<label>` with the control it labels.
///
/// A file input is usually hidden behind its label or a styled button, so a
/// locator that names the visible label — by its `text`, for example — must
/// upload to the input the label controls. Anything else is returned unchanged.
const FOLLOW_LABEL_SCRIPT: &str = r#"function () {
  var el = this;
  if (!el || el.nodeType !== 1) return null;
  var tag = el.tagName ? el.tagName.toUpperCase() : '';
  if (tag === 'LABEL' && el.control) return el.control;
  return el;
}"#;

/// Clears the selection of the file input `el`.
///
/// `DOM.setFileInputFiles` with an empty list leaves the current files in place
/// (Chrome treats an empty list as "nothing to do"), so an empty `files` list is
/// applied in the page instead: assigning `value` empties the `FileList`, and
/// the `input` and `change` events the browser fires for a new selection are
/// dispatched so the page sees the clear. An input that held nothing keeps its
/// handlers quiet.
const CLEAR_FILE_INPUT_BODY: &str = r#"var hadSelection = Boolean(el && el.files && el.files.length > 0);
el.value = '';
if (hadSelection) {
  el.dispatchEvent(new Event('input', { bubbles: true }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
}
return true;"#;

/// The status [`FILE_INPUT_STATE_BODY`] reports.
#[derive(Debug, PartialEq, Eq, Deserialize)]
struct FileInputState {
    status: String,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    r#type: String,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    multiple: bool,
}

/// Inspects a matched `within` container (`this`) and returns either the
/// container element itself, the `contentDocument` of a ready same-origin frame,
/// or a JSON status string (`missing`, `loading`, `cross_origin`).
const ENTER_CONTAINER_SCRIPT: &str = r#"function () {
  var el = this;
  if (!el || el.nodeType !== 1) {
    return JSON.stringify({ status: 'missing' });
  }
  var tag = el.tagName ? el.tagName.toUpperCase() : '';
  if (tag !== 'IFRAME' && tag !== 'FRAME') {
    return el;
  }
  if (!el.isConnected) {
    return JSON.stringify({ status: 'missing' });
  }
  var doc = null;
  try {
    doc = el.contentDocument;
  } catch (e) {
    return JSON.stringify({ status: 'cross_origin' });
  }
  if (!doc) {
    var hasWindow = false;
    try {
      hasWindow = el.contentWindow !== null;
    } catch (e) {
      hasWindow = true;
    }
    if (hasWindow || el.hasAttribute('sandbox')) {
      return JSON.stringify({ status: 'cross_origin' });
    }
    return JSON.stringify({ status: 'missing' });
  }
  if (!el.hasAttribute('srcdoc')) {
    var rawSrc = el.getAttribute('src');
    if (rawSrc !== null) {
      var trimmed = String(rawSrc).trim();
      if (trimmed !== '' && trimmed.toLowerCase().indexOf('javascript:') !== 0) {
        try {
          var base = (el.ownerDocument && el.ownerDocument.baseURI) || location.href;
          var targetUrl = new URL(trimmed, base);
          var docUrl = String(doc.URL || '');
          if (targetUrl.href !== 'about:blank' && docUrl === 'about:blank') {
            var hostOrigin = (el.ownerDocument && el.ownerDocument.defaultView && el.ownerDocument.defaultView.location)
              ? el.ownerDocument.defaultView.location.origin
              : location.origin;
            if (targetUrl.origin !== hostOrigin) {
              return JSON.stringify({ status: 'cross_origin' });
            }
            return JSON.stringify({ status: 'loading' });
          }
        } catch (e) {
        }
      }
    }
  }
  if (doc.readyState === 'loading') {
    return JSON.stringify({ status: 'loading' });
  }
  return doc;
}"#;

/// Summarizes one DOM element (`el`) as `{ tag, id, text }` for multi-match diagnostics.
const SUMMARIZE_ELEMENT_BODY: &str = r#"
if (!el || el.nodeType !== 1) return { tag: 'element', id: '', text: '' };
var tag = el.tagName ? el.tagName.toLowerCase() : 'element';
var id = el.id ? String(el.id) : '';
var raw = (el.innerText && el.innerText.trim()) ? el.innerText : el.textContent;
var text = String(raw === null || raw === undefined ? '' : raw).replace(/\s+/g, ' ').trim();
if (text.length > 240) text = text.slice(0, 240);
return { tag: tag, id: id, text: text };
"#;

/// Shared tail for `resolve_body_with`: checks candidate count / `nth` and
/// returns either the matched `Element` or a JSON status string.
const RESOLVE_CANDIDATES_HELPER: &str = r#"
var summarize = function (list) {
  var out = [];
  for (var i = 0; i < list.length && i < 5; i++) {
    var el = list[i];
    var tag = el.tagName ? el.tagName.toLowerCase() : 'element';
    var id = el.id ? String(el.id) : '';
    var raw = (el.innerText && el.innerText.trim()) ? el.innerText : el.textContent;
    var text = String(raw === null || raw === undefined ? '' : raw).replace(/\s+/g, ' ').trim();
    if (text.length > 240) text = text.slice(0, 240);
    out.push({ tag: tag, id: id, text: text });
  }
  return out;
};
if (matches.length === 0) {
  return JSON.stringify({ status: 'missing', hidden_found: hiddenFound });
}
if (wantedNth === null) {
  if (matches.length > 1) {
    return JSON.stringify({ status: 'ambiguous', count: matches.length, candidates: summarize(matches) });
  }
  return matches[0];
}
if (wantedNth >= matches.length) {
  return JSON.stringify({ status: 'out_of_range', count: matches.length, hidden_found: hiddenFound });
}
return matches[wantedNth];
"#;

/// JavaScript that collects every innermost visible element inside `root`
/// whose normalized `innerText` equals `__DA_WANTED__`.
///
/// The candidates come from the composed walk, and "innermost" is composed
/// containment: a host whose `innerText` includes the text of its open shadow
/// root therefore yields to the element that actually renders it instead of
/// making the locator look ambiguous.
const TEXT_COLLECT_TEMPLATE: &str = r#"var wanted = __DA_WANTED__;
var normalize = function (value) {
  return String(value === null || value === undefined ? '' : value).replace(/\s+/g, ' ').trim();
};
var rootFrames = collectEnclosingFrames(root);
var framesVisible = rootFrames !== null && areEnclosingFramesVisible(rootFrames);
var all = collectDeepElements(root);
var hiddenFound = false;
var visibleMatches = [];
for (var i = 0; i < all.length; i++) {
  var el = all[i];
  if (normalize(el.innerText) === wanted) {
    if (framesVisible && isBoxVisible(el, null)) visibleMatches.push(el);
    else hiddenFound = true;
  }
}
var matches = [];
for (var j = 0; j < visibleMatches.length; j++) {
  var candidate = visibleMatches[j];
  var innermost = true;
  for (var k = 0; k < visibleMatches.length; k++) {
    if (k !== j && composedContains(candidate, visibleMatches[k])) { innermost = false; break; }
  }
  if (innermost) matches.push(candidate);
}"#;

/// Builds the text candidate collection snippet for one value.
fn text_collect_script(text: &str) -> String {
    let helpers = FRAME_HELPERS_JS.as_str();
    format!(
        "{helpers}\n{}",
        TEXT_COLLECT_TEMPLATE.replace("__DA_WANTED__", &json_string(text))
    )
}

/// One matched element summary returned for ambiguous-locator and occlusion errors.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct CandidateInfo {
    tag: String,
    id: String,
    text: String,
}

impl CandidateInfo {
    /// Formats `<tag#id> "text"` with text truncated to at most 60 characters.
    fn format_label(&self) -> String {
        let mut label = format!("<{}", self.tag);
        if !self.id.is_empty() {
            label.push('#');
            label.push_str(&self.id);
        }
        label.push('>');
        let text = truncate_chars(self.text.trim(), 60);
        if !text.is_empty() {
            label.push_str(&format!(" \"{text}\""));
        }
        label
    }
}

/// Inspects an element (`el`) for visibility, disabled state, geometry, and hit-test,
/// accumulating viewport offsets and checking `elementFromPoint` across enclosing frames.
static ACTIONABLE_INSPECT_BODY: LazyLock<String> = LazyLock::new(|| {
    let helpers = FRAME_HELPERS_JS.as_str();
    format!(
        r#"{helpers}
var summarizeNode = function (node) {{
  var tag = node.tagName ? node.tagName.toLowerCase() : 'element';
  var id = node.id ? String(node.id) : '';
  var raw = (node.innerText && node.innerText.trim()) ? node.innerText : node.textContent;
  var text = String(raw === null || raw === undefined ? '' : raw).replace(/\s+/g, ' ').trim();
  if (text.length > 240) text = text.slice(0, 240);
  return {{ tag: tag, id: id, text: text }};
}};
// `document.elementFromPoint` returns the outermost shadow host at the point.
// Descending each open root in turn reaches the element that really receives
// the click; a closed root has no `shadowRoot`, so the host stays the hit.
var deepHit = function (doc, x, y) {{
  var hit = doc.elementFromPoint(x, y);
  while (hit && hit.shadowRoot) {{
    var deeper = null;
    try {{
      deeper = hit.shadowRoot.elementFromPoint(x, y);
    }} catch (e) {{
      deeper = null;
    }}
    if (!deeper || deeper === hit) break;
    hit = deeper;
  }}
  return hit;
}};
if (!el || el.nodeType !== 1 || !el.isConnected) return {{ status: 'not_visible' }};
if (el.tagName === 'OPTION') {{
  var ownerSelect = typeof el.closest === 'function' ? el.closest('select') : null;
  if (ownerSelect && !ownerSelect.multiple && !(ownerSelect.size > 1) && !isBoxVisible(el, null)) {{
    return {{ status: 'native_select_option' }};
  }}
}}
var frames = collectEnclosingFrames(el);
if (!frames || !areEnclosingFramesVisible(frames) || !isBoxVisible(el, null)) {{
  return {{ status: 'not_visible' }};
}}
var fs = typeof el.closest === 'function' ? el.closest('fieldset[disabled]') : null;
var inDisabledFieldset = false;
if (fs) {{
  var legend = fs.querySelector('legend');
  if (!legend || !legend.contains(el)) inDisabledFieldset = true;
}}
var ariaNode = typeof el.closest === 'function' ? el.closest('[aria-disabled]') : null;
var ariaDisabled = ariaNode !== null && String(ariaNode.getAttribute('aria-disabled') || '').toLowerCase() === 'true';
if (el.disabled === true || el.hasAttribute('disabled') || inDisabledFieldset || ariaDisabled) {{
  return {{ status: 'disabled' }};
}}
var elDoc = el.ownerDocument || document;
var elWin = elDoc.defaultView || window;
var vis0 = clipVisibleRect(el, elWin, elDoc, true);
var rect = vis0.rect;
var lx0 = rect.left + rect.width / 2;
var ly0 = rect.top + rect.height / 2;
if (vis0.left >= vis0.right || vis0.top >= vis0.bottom || lx0 < vis0.left || lx0 >= vis0.right || ly0 < vis0.top || ly0 >= vis0.bottom) {{
  el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }});
  rect = el.getBoundingClientRect();
}}
var curX = rect.left + rect.width / 2;
var curY = rect.top + rect.height / 2;
for (var i = frames.length - 1; i >= 0; i--) {{
  var f = frames[i];
  var fDoc = f.ownerDocument || document;
  var fWin = fDoc.defaultView || window;
  var fb = frameTransform(f);
  if (!fb.ok) {{
    return {{ status: 'unmappable_transform', reason: fb.reason }};
  }}
  var px = fb.ox + fb.sx * curX;
  var py = fb.oy + fb.sy * curY;
  var fVw = fWin.innerWidth || (fDoc.documentElement && fDoc.documentElement.clientWidth) || 0;
  var fVh = fWin.innerHeight || (fDoc.documentElement && fDoc.documentElement.clientHeight) || 0;
  if (px < 0 || px >= fVw || py < 0 || py >= fVh) {{
    f.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }});
    fb = frameTransform(f);
    if (!fb.ok) {{
      return {{ status: 'unmappable_transform', reason: fb.reason }};
    }}
    px = fb.ox + fb.sx * curX;
    py = fb.oy + fb.sy * curY;
    if (px < 0 || px >= fVw || py < 0 || py >= fVh) {{
      fWin.scrollBy(px - fVw / 2, py - fVh / 2);
      fb = frameTransform(f);
      if (!fb.ok) {{
        return {{ status: 'unmappable_transform', reason: fb.reason }};
      }}
      px = fb.ox + fb.sx * curX;
      py = fb.oy + fb.sy * curY;
    }}
  }}
  curX = px;
  curY = py;
}}
var vis = clipVisibleRect(el, elWin, elDoc);
rect = vis.rect;
var lx = rect.left + rect.width / 2;
var ly = rect.top + rect.height / 2;
if (vis.left < vis.right && vis.top < vis.bottom && (lx < vis.left || lx >= vis.right || ly < vis.top || ly >= vis.bottom)) {{
  lx = (vis.left + vis.right) / 2;
  ly = (vis.top + vis.bottom) / 2;
}}
var accX = lx;
var accY = ly;
var accLeft = rect.left;
var accTop = rect.top;
var accW = rect.width;
var accH = rect.height;
var levelChecks = [];
for (var j = frames.length - 1; j >= 0; j--) {{
  var frame = frames[j];
  var fTr = frameTransform(frame);
  if (!fTr.ok) {{
    return {{ status: 'unmappable_transform', reason: fTr.reason }};
  }}
  accX = fTr.ox + fTr.sx * accX;
  accY = fTr.oy + fTr.sy * accY;
  accLeft = fTr.ox + fTr.sx * accLeft;
  accTop = fTr.oy + fTr.sy * accTop;
  accW = fTr.sx * accW;
  accH = fTr.sy * accH;
  levelChecks.unshift({{
    doc: frame.ownerDocument || document,
    x: accX,
    y: accY,
    target: frame
  }});
}}
var topX = accX;
var topY = accY;
var topRect = {{ x: accLeft, y: accTop, width: accW, height: accH }};
for (var k = 0; k < levelChecks.length; k++) {{
  var check = levelChecks[k];
  var fHit = deepHit(check.doc, check.x, check.y);
  if (fHit !== check.target) {{
    return {{
      status: 'ready_candidate',
      rect: topRect,
      x: topX,
      y: topY,
      hit_ok: false,
      blocker: fHit ? summarizeNode(fHit) : null
    }};
  }}
}}
var hit = deepHit(elDoc, lx, ly);
var hitOk = hit !== null && (hit === el || composedContains(el, hit) || isUserAgentShadowHostOf(hit, el));
var blocker = !hitOk && hit ? summarizeNode(hit) : null;
var vpW = 0;
var vpH = 0;
try {{
  var topWin = window.top || window;
  vpW = Math.round(topWin.innerWidth || (topWin.document && topWin.document.documentElement ? topWin.document.documentElement.clientWidth : 0) || 0);
  vpH = Math.round(topWin.innerHeight || (topWin.document && topWin.document.documentElement ? topWin.document.documentElement.clientHeight : 0) || 0);
}} catch (e) {{
  vpW = Math.round(window.innerWidth || 0);
  vpH = Math.round(window.innerHeight || 0);
}}
return {{
  status: 'ready_candidate',
  rect: topRect,
  x: topX,
  y: topY,
  viewport: vpW > 0 && vpH > 0 ? {{ width: vpW, height: vpH }} : null,
  hit_ok: hitOk,
  blocker: blocker
}};
"#
    )
});

/// Viewport rectangle used to check stability across consecutive polls.
#[derive(Clone, Copy, Debug, Deserialize)]
struct ElementRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl ElementRect {
    fn same_geometry(self, other: Self) -> bool {
        (self.x - other.x).abs() <= 0.5
            && (self.y - other.y).abs() <= 0.5
            && (self.width - other.width).abs() <= 0.5
            && (self.height - other.height).abs() <= 0.5
    }
}

/// JSON result returned by `ACTIONABLE_INSPECT_BODY`.
#[derive(Debug, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ActionableInspect {
    NotVisible,
    NativeSelectOption,
    Disabled,
    UnmappableTransform {
        reason: String,
    },
    ReadyCandidate {
        rect: ElementRect,
        x: f64,
        y: f64,
        hit_ok: bool,
        blocker: Option<CandidateInfo>,
    },
}

/// JavaScript returning the frame-index path from `window.top` to the document
/// holding `this`, or `null` if detached / cross-origin.
const FRAME_PATH_BODY: &str = r#"function () {
  var doc = this && this.nodeType === 9 ? this : (this && this.ownerDocument);
  var win = doc && doc.defaultView;
  if (!win) return null;
  var path = [];
  try {
    var topWin = window.top;
    while (win !== topWin) {
      var parent = win.parent;
      var idx = -1;
      for (var i = 0; i < parent.frames.length; i++) {
        if (parent.frames[i] === win) {
          idx = i;
          break;
        }
      }
      if (idx < 0) return null;
      path.unshift(idx);
      win = parent;
    }
  } catch (e) {
    return null;
  }
  return path;
}"#;

/// Status returned by `ENTER_CONTAINER_SCRIPT` when a `within` frame is missing, loading, or cross-origin.
#[derive(Debug, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum WithinContainerStatus {
    Missing,
    Loading,
    CrossOrigin,
}

/// Status returned by the page candidate-resolution script when no single element was picked.
#[derive(Debug, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum PageResolveStatus {
    Missing {
        hidden_found: bool,
    },
    Ambiguous {
        count: usize,
        candidates: Vec<CandidateInfo>,
    },
    OutOfRange {
        count: usize,
        hidden_found: bool,
    },
}

/// Formats up to 5 candidates with tag name, id, and `<= 60`-char text.
fn format_candidates(candidates: &[CandidateInfo], total: usize) -> String {
    let mut parts = Vec::with_capacity(candidates.len().min(5));
    for (index, candidate) in candidates.iter().take(5).enumerate() {
        parts.push(format!("{}: {}", index + 1, candidate.format_label()));
    }
    if total > 5 {
        format!("{} (showing 5 of {total})", parts.join(", "))
    } else {
        parts.join(", ")
    }
}

/// Truncates `text` to at most `max_chars` Unicode scalar values.
fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = text.chars().take(keep).collect();
    out.push_str("...");
    out
}

/// Builds the immediate failure error when a locator without `nth` matches multiple elements.
fn ambiguous_error(target_desc: &str, total: usize, candidates: &[CandidateInfo]) -> StepError {
    StepError::Execution(format!(
        "{target_desc} matched {total} elements; narrow the locator or pass `nth` (candidates: {})",
        format_candidates(candidates, total)
    ))
}

/// Encodes text as a JavaScript string literal.
fn json_string(value: &str) -> String {
    // `to_string` of a JSON string cannot fail: the value is already UTF-8.
    Value::String(value.to_string()).to_string()
}

/// What `browser.wait` waits for.
enum WaitTarget {
    /// An element.
    Element(ElementTarget),
    /// The current URL containing some text.
    Url(String),
    /// A local zero-token PNG template match.
    Image(ImageLocator),
    /// A local zero-token OCR text match.
    Ocr(OcrLocator),
}

impl WaitTarget {
    /// Reads exactly one of the accepted forms.
    fn from_args(args: &WaitArgs) -> Result<Self, String> {
        let has_locator = args.css.is_some()
            || args.xpath.is_some()
            || args.text.is_some()
            || args.role.is_some()
            || args.testid.is_some();
        let has_modifiers = args.name.is_some() || args.within.is_some() || args.nth.is_some();
        let modes = usize::from(has_locator || args.name.is_some())
            + usize::from(args.url_contains.is_some())
            + usize::from(args.image.is_some())
            + usize::from(args.ocr.is_some());
        if modes == 0 {
            return Err(
                "invalid arguments: give exactly one of `css`, `xpath`, `text`, `role`, `testid`, `url_contains`, `image` or `ocr`"
                    .to_string(),
            );
        }
        if modes > 1 {
            return Err(
                "invalid arguments: target modes cannot be combined in `browser.wait`; give exactly one of `css`, `xpath`, `text`, `role`, `testid`, `url_contains`, `image` or `ocr`"
                    .to_string(),
            );
        }
        if let Some(image) = &args.image {
            if has_modifiers {
                return Err(
                    "invalid arguments: `image` cannot be combined with `within`, `nth`, or `name`"
                        .to_string(),
                );
            }
            vision::validate_image_locator(image)?;
            return Ok(Self::Image(image.clone()));
        }
        if let Some(ocr) = &args.ocr {
            if has_modifiers {
                return Err(
                    "invalid arguments: `ocr` cannot be combined with `within`, `nth`, or `name`"
                        .to_string(),
                );
            }
            vision::validate_ocr_locator(ocr, true)?;
            return Ok(Self::Ocr(ocr.clone()));
        }
        if let Some(text) = args.url_contains.as_deref() {
            if has_modifiers {
                return Err(
                    "invalid arguments: `url_contains` cannot be combined with a locator or modifier (`within`, `nth`, `name`); give exactly one of `css`, `xpath`, `text`, `role`, `testid`, `url_contains`, `image` or `ocr`"
                        .to_string(),
                );
            }
            if text.trim().is_empty() {
                return Err("invalid arguments: `url_contains` must not be empty".to_string());
            }
            return Ok(Self::Url(text.to_string()));
        }
        let locator = Locator::from_args(
            &args.css,
            &args.xpath,
            &args.text,
            &args.role,
            &args.name,
            &args.testid,
        )?;
        ElementTarget::from_parts(locator, args.within.as_deref(), args.nth).map(Self::Element)
    }
}

/// One key `browser.press` can send.
struct Key {
    key: String,
    code: String,
    virtual_key_code: i64,
    text: Option<String>,
}

impl Key {
    /// Reads a named key or one printable character.
    fn parse(value: &str) -> Result<Self, String> {
        if let Some((key, code, virtual_key_code, text)) = named_key(value) {
            return Ok(Self {
                key: key.to_string(),
                code: code.to_string(),
                virtual_key_code,
                text: text.map(str::to_string),
            });
        }
        let mut characters = value.chars();
        if let (Some(character), None) = (characters.next(), characters.next())
            && !character.is_control()
        {
            return Ok(Self {
                key: character.to_string(),
                code: code_for_char(character),
                virtual_key_code: if character.is_ascii() {
                    i64::from(character.to_ascii_uppercase() as u8)
                } else {
                    0
                },
                text: Some(character.to_string()),
            });
        }
        Err(format!(
            "invalid arguments: `{value}` is not a key name; use `Enter`, `Tab`, `Escape`, `Backspace`, `Delete`, an arrow key, `Home`, `End`, `PageUp`, `PageDown`, `Space`, or a single printable character"
        ))
    }

    /// The parameters of the key-down event this key sends.
    fn down_params(&self) -> Value {
        self.event_params(
            if self.text.is_some() {
                "keyDown"
            } else {
                "rawKeyDown"
            },
            true,
        )
    }

    /// The parameters of the key-up event this key sends.
    fn up_params(&self) -> Value {
        self.event_params("keyUp", false)
    }

    /// One `Input.dispatchKeyEvent` parameter object, optionally with CDP `modifiers`.
    fn event_params_with_modifiers(
        &self,
        event_type: &str,
        with_text: bool,
        modifiers: i64,
    ) -> Value {
        let mut params = json!({
            "type": event_type,
            "key": self.key,
            "windowsVirtualKeyCode": self.virtual_key_code,
            "nativeVirtualKeyCode": self.virtual_key_code,
        });
        if modifiers != 0 {
            params["modifiers"] = json!(modifiers);
        }
        if !self.code.is_empty() {
            params["code"] = json!(self.code);
        }
        if with_text && let Some(text) = &self.text {
            params["text"] = json!(text);
            params["unmodifiedText"] = json!(text);
        }
        params
    }

    /// One `Input.dispatchKeyEvent` parameter object.
    fn event_params(&self, event_type: &str, with_text: bool) -> Value {
        self.event_params_with_modifiers(event_type, with_text, 0)
    }
}

/// One modifier key held during a `browser.press` key chord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Modifier {
    Alt,
    Control,
    Meta,
    Shift,
}

impl Modifier {
    fn parse(token: &str) -> Option<Self> {
        match token.to_ascii_lowercase().as_str() {
            "alt" | "option" => Some(Self::Alt),
            "control" | "ctrl" => Some(Self::Control),
            "meta" | "command" | "cmd" => Some(Self::Meta),
            "shift" => Some(Self::Shift),
            _ => None,
        }
    }

    /// CDP `Input.dispatchKeyEvent.modifiers` bitmask bit.
    fn bit(self) -> i64 {
        match self {
            Self::Alt => 1,
            Self::Control => 2,
            Self::Meta => 4,
            Self::Shift => 8,
        }
    }

    fn key_info(self) -> (&'static str, &'static str, i64) {
        match self {
            Self::Alt => ("Alt", "AltLeft", 18),
            Self::Control => ("Control", "ControlLeft", 17),
            Self::Meta => ("Meta", "MetaLeft", 91),
            Self::Shift => ("Shift", "ShiftLeft", 16),
        }
    }

    fn event_params(self, event_type: &str, modifiers: i64) -> Value {
        let (key, code, vk) = self.key_info();
        let mut params = json!({
            "type": event_type,
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk,
        });
        if modifiers != 0 {
            params["modifiers"] = json!(modifiers);
        }
        params
    }
}

/// A parsed key or modifier chord (`Control+s`, `Ctrl+Shift+Z`, `Enter`, etc.).
struct KeyChord {
    modifiers: Vec<Modifier>,
    key: Key,
}

impl KeyChord {
    fn parse(value: &str) -> Result<Self, String> {
        if value == "+" || !value.contains('+') {
            return Ok(Self {
                modifiers: Vec::new(),
                key: Key::parse(value)?,
            });
        }
        let (raw_mods, raw_key): (Vec<&str>, &str) = if let Some(prefix) = value.strip_suffix("++")
        {
            if prefix.is_empty() {
                return Err(format!(
                    "invalid arguments: `{value}` is not a valid key chord; use a modifier like `Control++` or single key `+`"
                ));
            }
            (prefix.split('+').collect(), "+")
        } else {
            let mut parts: Vec<&str> = value.split('+').collect();
            let last = parts.pop().unwrap_or_default();
            (parts, last)
        };
        if raw_key.is_empty() {
            return Err(format!(
                "invalid arguments: `{value}` is missing the main key after `+`"
            ));
        }
        let mut modifiers = Vec::with_capacity(raw_mods.len());
        for token in raw_mods {
            if token.is_empty() {
                return Err(format!(
                    "invalid arguments: `{value}` contains an empty modifier segment"
                ));
            }
            let Some(modifier) = Modifier::parse(token) else {
                return Err(format!(
                    "invalid arguments: `{token}` in `{value}` is not a supported modifier; use `Control`/`Ctrl`, `Alt`/`Option`, `Meta`/`Cmd`/`Command`, or `Shift`"
                ));
            };
            if modifiers.contains(&modifier) {
                return Err(format!(
                    "invalid arguments: `{value}` repeats modifier `{token}`"
                ));
            }
            modifiers.push(modifier);
        }
        let mut key = Key::parse(raw_key)?;
        // Shift + single ASCII letter yields uppercase DOM `key` and `text` when no command modifier is held.
        let has_shift = modifiers.contains(&Modifier::Shift);
        let has_command_mod = modifiers
            .iter()
            .any(|m| matches!(m, Modifier::Control | Modifier::Alt | Modifier::Meta));
        if has_shift && !has_command_mod && key.key.len() == 1 {
            let ch = key.key.chars().next().unwrap_or_default();
            if ch.is_ascii_lowercase() {
                let upper = ch.to_ascii_uppercase().to_string();
                key.key = upper.clone();
                key.text = Some(upper);
            }
        }
        Ok(Self { modifiers, key })
    }

    /// Builds the ordered `Input.dispatchKeyEvent` payloads for this key or chord.
    fn events(&self) -> Vec<Value> {
        if self.modifiers.is_empty() {
            return vec![self.key.down_params(), self.key.up_params()];
        }
        let mut events = Vec::with_capacity(self.modifiers.len() * 2 + 2);
        let mut held = 0_i64;
        for modifier in &self.modifiers {
            held |= modifier.bit();
            events.push(modifier.event_params("rawKeyDown", held));
        }
        let suppress_text =
            (held & (Modifier::Alt.bit() | Modifier::Control.bit() | Modifier::Meta.bit())) != 0;
        let with_text = !suppress_text && self.key.text.is_some();
        let down_type = if with_text { "keyDown" } else { "rawKeyDown" };
        events.push(
            self.key
                .event_params_with_modifiers(down_type, with_text, held),
        );
        events.push(self.key.event_params_with_modifiers("keyUp", false, held));
        for modifier in self.modifiers.iter().rev() {
            held &= !modifier.bit();
            events.push(modifier.event_params("keyUp", held));
        }
        events
    }
}

/// The named keys `browser.press` accepts, with their DOM key, code, virtual
/// key code and the text a key-down event carries.
fn named_key(name: &str) -> Option<(&'static str, &'static str, i64, Option<&'static str>)> {
    Some(match name {
        "Enter" => ("Enter", "Enter", 13, Some("\r")),
        "Tab" => ("Tab", "Tab", 9, None),
        "Escape" => ("Escape", "Escape", 27, None),
        "Backspace" => ("Backspace", "Backspace", 8, None),
        "Delete" => ("Delete", "Delete", 46, None),
        "Insert" => ("Insert", "Insert", 45, None),
        "ArrowUp" => ("ArrowUp", "ArrowUp", 38, None),
        "ArrowDown" => ("ArrowDown", "ArrowDown", 40, None),
        "ArrowLeft" => ("ArrowLeft", "ArrowLeft", 37, None),
        "ArrowRight" => ("ArrowRight", "ArrowRight", 39, None),
        "Home" => ("Home", "Home", 36, None),
        "End" => ("End", "End", 35, None),
        "PageUp" => ("PageUp", "PageUp", 33, None),
        "PageDown" => ("PageDown", "PageDown", 34, None),
        "Space" => (" ", "Space", 32, Some(" ")),
        "F1" => ("F1", "F1", 112, None),
        "F2" => ("F2", "F2", 113, None),
        "F3" => ("F3", "F3", 114, None),
        "F4" => ("F4", "F4", 115, None),
        "F5" => ("F5", "F5", 116, None),
        "F6" => ("F6", "F6", 117, None),
        "F7" => ("F7", "F7", 118, None),
        "F8" => ("F8", "F8", 119, None),
        "F9" => ("F9", "F9", 120, None),
        "F10" => ("F10", "F10", 121, None),
        "F11" => ("F11", "F11", 122, None),
        "F12" => ("F12", "F12", 123, None),
        _ => return None,
    })
}

/// The DOM `code` of a printable character, when it has a conventional one.
fn code_for_char(character: char) -> String {
    if character.is_ascii_alphabetic() {
        format!("Key{}", character.to_ascii_uppercase())
    } else if character.is_ascii_digit() {
        format!("Digit{character}")
    } else if character == ' ' {
        "Space".to_string()
    } else {
        String::new()
    }
}

/// How the case's browser was obtained.
enum Origin {
    /// The case started this browser process and ends it when the case ends.
    Launched(Box<Launched>),
    /// Reattached to a detached browser process started by an earlier `da session`.
    Detached { pid: u32, profile: PathBuf },
    /// The case connected to the user's browser and closes only its own tab.
    Connected,
    /// Isolated CDP `BrowserContext` allocated from an opt-in loopback warm pool.
    Pooled,
}

fn parse_pool_endpoint(raw: Option<&str>) -> Result<Option<Endpoint>, String> {
    let Some(trimmed) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    Endpoint::parse(trimmed).map(Some).map_err(|err| {
        format!("`{POOL_ENDPOINT_ENV}` is not a valid loopback DevTools endpoint: {err}")
    })
}

fn pool_endpoint_from_env() -> Result<Option<Endpoint>, String> {
    let raw = std::env::var(POOL_ENDPOINT_ENV).ok();
    parse_pool_endpoint(raw.as_deref())
}

/// One case's browser, its page, and the options that created it.
struct BrowserSession {
    /// Taken by [`Session::close`], which releases it before the case report is
    /// written. `Drop` only matters on the fallback path.
    connection: Option<Connection>,
    origin: Option<Origin>,
    /// Every tab this case owns, and the one the session drives now.
    tabs: tabs::Tabs,
    /// The target session every page command is sent with.
    page: String,
    /// The requests this page reported, bounded and merged by request id.
    network: network::NetworkState,
    port: u16,
    websocket_url: String,
    headless: bool,
    width: u32,
    height: u32,
    /// The connected endpoint, as `connect` named it; `None` when the case
    /// started its own browser.
    connect: Option<String>,
    /// Named persistent profile directory name, if `profile` was given.
    profile: Option<String>,
    /// Whether this context was opened with `incognito: true`.
    incognito: bool,
    /// CDP `browserContextId` created via `Target.createBrowserContext`, if any.
    browser_context_id: Option<String>,
    /// Pending one-shot `Page.addScriptToEvaluateOnNewDocument` `(origin, script_id)`
    /// pairs registered by `browser.set_cookies` for origins not yet loaded.
    pending_local_storage_scripts: Vec<(String, String)>,
    /// Attribute name matched by `testid` locators in this session.
    testid_attribute: String,
    /// Snapshot `ref` table for interactive sessions.
    refs: snapshot::RefStore,
    /// Per-step metadata (such as synthesized locator) collected by `da session`.
    step_metadata: Option<Value>,
    /// UI target geometry captured by the most recent browser interaction step.
    last_target_bounds: Option<Value>,
    /// Whether a browser step ran during the current interactive command.
    snapshot_pending: bool,
    /// Page session id that already has `Emulation.setFocusEmulationEnabled(true)` set.
    clipboard_focus_page: Option<String>,
    /// Origins granted clipboard access during this session so `da session` can
    /// restore permissions and focus emulation across detached CLI commands.
    clipboard_origins: Vec<String>,
    /// Canonical origin allowlist (`http://host[:port]` / `https://host[:port]`)
    /// enforced on navigation, redirects, and tab switches when non-empty.
    allowed_origins: Vec<String>,
    /// Emulation settings applied to `da`-launched browsers (re-applied on `da session` reattach).
    emulation: EmulationConfig,
    /// Active declarative CDP `Fetch` mock rules (synced to `Connection` and persisted on detach).
    mock_rules: Vec<mock::FetchMockRule>,
}

/// One element resolved from a target, held as a CDP DOM `objectId`.
struct Located(String);

impl BrowserSession {
    /// Creates the session described by `browser.open`.
    fn open(
        args: &OpenArgs,
        connect: Option<&Endpoint>,
        allowed_origins: Vec<String>,
        detached: bool,
    ) -> Result<Self, String> {
        let incognito = args.incognito.unwrap_or(false);
        match connect {
            Some(endpoint) => Self::connect_to(
                endpoint,
                args.testid_attribute.as_deref(),
                allowed_origins,
                incognito,
            ),
            None => Self::launch(args, allowed_origins, detached),
        }
    }

    /// Creates a default headless session when `browser.set_cookies` runs before
    /// `browser.open`.
    fn open_default(detached: bool) -> Result<Self, String> {
        let defaults = OpenArgs {
            url: "about:blank".to_string(),
            context: None,
            incognito: None,
            connect: None,
            allowed_origins: None,
            profile: None,
            storage_state: None,
            headless: default_headless(),
            width: default_width(),
            height: default_height(),
            timeout_ms: default_navigation_timeout_ms(),
            testid_attribute: None,
            user_agent: None,
            device_scale_factor: None,
            mobile: None,
            locale: None,
            timezone: None,
            geolocation: None,
            permissions: None,
            dialog: None,
        };
        Self::launch(&defaults, Vec::new(), detached)
    }

    /// Starts the browser described by `browser.open` and attaches its page.
    fn launch(
        args: &OpenArgs,
        allowed_origins: Vec<String>,
        detached: bool,
    ) -> Result<Self, String> {
        if args.headless
            && args.profile.is_none()
            && let Some(pool_endpoint) = pool_endpoint_from_env()?
        {
            return Self::open_pooled(&pool_endpoint, args, allowed_origins);
        }
        let incognito = args.incognito.unwrap_or(false);
        let deadline = Deadline::after(launch_timeout());
        let (browser, (connection, page, tabs, browser_context_id)) = launch_browser_with_retry(
            deadline,
            MAX_LAUNCH_ATTEMPTS,
            |attempt_deadline| {
                Launched::launch_with_mode_and_profile(
                    args.headless,
                    args.width,
                    args.height,
                    attempt_deadline,
                    detached,
                    args.profile.as_deref(),
                )
            },
            |browser, attempt_deadline| {
                let mut connection = Connection::connect(browser.websocket_url(), attempt_deadline)
                    .map_err(|error| {
                        format!("could not connect to the browser it started: {error}; set `DA_CHROME` to the Chrome or Chromium executable")
                    })?;
                let bc_id = if incognito {
                    Some(create_browser_context(&mut connection, attempt_deadline)?)
                } else {
                    None
                };
                let (page, target_id) =
                    match attach_in_context(&mut connection, bc_id.as_deref(), attempt_deadline) {
                        Ok(attached) => attached,
                        Err(err) => {
                            if let Some(id) = bc_id.as_deref() {
                                let mut ignored = Vec::new();
                                send_dispose_browser_context(&mut connection, id, &mut ignored);
                            }
                            return Err(err);
                        }
                    };
                let tabs = match tabs::Tabs::start(
                    &mut connection,
                    &target_id,
                    attempt_deadline.capped(TAB_QUERY_TIMEOUT),
                ) {
                    Ok(tabs) => tabs,
                    Err(err) => {
                        if let Some(id) = bc_id.as_deref() {
                            let mut ignored = Vec::new();
                            send_dispose_browser_context(&mut connection, id, &mut ignored);
                        }
                        return Err(err);
                    }
                };
                Ok((connection, page, tabs, bc_id))
            },
            Launched::abort,
        )?;
        let port = browser.port();
        let websocket_url = browser.websocket_url().to_string();
        let network = network::NetworkState::new(&page);
        let emulation = EmulationConfig::from_open_args(args);

        let mut session = Self {
            connection: Some(connection),
            origin: Some(Origin::Launched(Box::new(browser))),
            tabs,
            page,
            network,
            port,
            websocket_url,
            headless: args.headless,
            width: args.width,
            height: args.height,
            connect: None,
            profile: args.profile.clone(),
            incognito,
            browser_context_id,
            pending_local_storage_scripts: Vec::new(),
            testid_attribute: args
                .testid_attribute
                .clone()
                .unwrap_or_else(|| DEFAULT_TESTID_ATTRIBUTE.to_string()),
            refs: snapshot::RefStore::default(),
            step_metadata: None,
            last_target_bounds: None,
            snapshot_pending: false,
            clipboard_focus_page: None,
            clipboard_origins: Vec::new(),
            allowed_origins,
            emulation,
            mock_rules: Vec::new(),
        };
        if !session.emulation.is_empty() {
            let emu_deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
            let mut dialog = DialogContext::fail_fast();
            if let Err(err) = session.apply_emulation(emu_deadline, &mut dialog) {
                let _ = session.close();
                return Err(step_error_text(err));
            }
        }
        Ok(session)
    }

    /// Allocates an isolated CDP `BrowserContext` and page on a loopback warm
    /// headless Chrome pool (`DA_BROWSER_POOL_ENDPOINT`).
    fn open_pooled(
        endpoint: &Endpoint,
        args: &OpenArgs,
        allowed_origins: Vec<String>,
    ) -> Result<Self, String> {
        let websocket_url = endpoint.websocket_url(connect::CONNECT_TIMEOUT)?;
        let deadline = Deadline::after(launch_timeout());
        let mut connection = Connection::connect(&websocket_url, deadline).map_err(|error| {
            format!(
                "could not open DevTools connection to warm browser pool `{}` (`{POOL_ENDPOINT_ENV}`): {error}",
                endpoint.name()
            )
        })?;
        let bc_id = create_browser_context(&mut connection, deadline)?;
        let (page, target_id) =
            match attach_in_new_window_context(&mut connection, &bc_id, deadline) {
                Ok(attached) => attached,
                Err(err) => {
                    let mut ignored = Vec::new();
                    send_dispose_browser_context(&mut connection, &bc_id, &mut ignored);
                    return Err(err);
                }
            };
        let tabs = match tabs::Tabs::start(
            &mut connection,
            &target_id,
            deadline.capped(TAB_QUERY_TIMEOUT),
        ) {
            Ok(tabs) => tabs,
            Err(err) => {
                let mut ignored = Vec::new();
                send_target_close(&mut connection, &target_id, &mut ignored);
                send_dispose_browser_context(&mut connection, &bc_id, &mut ignored);
                return Err(err);
            }
        };
        let network = network::NetworkState::new(&page);
        let emulation = EmulationConfig::from_open_args(args);
        let mut session = Self {
            connection: Some(connection),
            origin: Some(Origin::Pooled),
            tabs,
            page,
            network,
            port: endpoint.port(),
            websocket_url,
            headless: true,
            width: args.width,
            height: args.height,
            connect: None,
            profile: None,
            incognito: args.incognito.unwrap_or(false),
            browser_context_id: Some(bc_id),
            pending_local_storage_scripts: Vec::new(),
            testid_attribute: args
                .testid_attribute
                .clone()
                .unwrap_or_else(|| DEFAULT_TESTID_ATTRIBUTE.to_string()),
            refs: snapshot::RefStore::default(),
            step_metadata: None,
            last_target_bounds: None,
            snapshot_pending: false,
            clipboard_focus_page: None,
            clipboard_origins: Vec::new(),
            allowed_origins,
            emulation,
            mock_rules: Vec::new(),
        };
        let emu_deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
        let mut dialog = DialogContext::fail_fast();
        if session.emulation.device_scale_factor.is_none()
            && session.emulation.mobile.is_none()
            && let Err(err) = session.apply_pooled_viewport(emu_deadline, &mut dialog)
        {
            let _ = session.close();
            return Err(step_error_text(err));
        }
        if !session.emulation.is_empty()
            && let Err(err) = session.apply_emulation(emu_deadline, &mut dialog)
        {
            let _ = session.close();
            return Err(step_error_text(err));
        }
        Ok(session)
    }

    /// Attaches a page in a browser the user already runs.
    fn connect_to(
        endpoint: &Endpoint,
        testid_attribute: Option<&str>,
        allowed_origins: Vec<String>,
        incognito: bool,
    ) -> Result<Self, String> {
        let websocket_url = endpoint.websocket_url(connect::CONNECT_TIMEOUT)?;
        let mut connection = Connection::connect(&websocket_url, Deadline::after(launch_timeout()))
            .map_err(|error| {
                endpoint.explain(format!("could not open the DevTools connection: {error}"))
            })?;
        let deadline = Deadline::after(launch_timeout());
        let browser_context_id = if incognito {
            Some(create_browser_context(&mut connection, deadline)?)
        } else {
            None
        };
        let (page, target_id) =
            match attach_in_context(&mut connection, browser_context_id.as_deref(), deadline) {
                Ok(attached) => attached,
                Err(err) => {
                    if let Some(id) = browser_context_id.as_deref() {
                        let mut ignored = Vec::new();
                        send_dispose_browser_context(&mut connection, id, &mut ignored);
                    }
                    return Err(err);
                }
            };
        let tabs = match tabs::Tabs::start(
            &mut connection,
            &target_id,
            deadline.capped(TAB_QUERY_TIMEOUT),
        ) {
            Ok(tabs) => tabs,
            Err(err) => {
                let mut ignored = Vec::new();
                send_target_close(&mut connection, &target_id, &mut ignored);
                if let Some(id) = browser_context_id.as_deref() {
                    send_dispose_browser_context(&mut connection, id, &mut ignored);
                }
                return Err(err);
            }
        };
        let network = network::NetworkState::new(&page);

        Ok(Self {
            connection: Some(connection),
            origin: Some(Origin::Connected),
            tabs,
            page,
            network,
            port: endpoint.port(),
            websocket_url,
            headless: true,
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            connect: Some(endpoint.name()),
            profile: None,
            incognito,
            browser_context_id,
            pending_local_storage_scripts: Vec::new(),
            testid_attribute: testid_attribute
                .unwrap_or(DEFAULT_TESTID_ATTRIBUTE)
                .to_string(),
            refs: snapshot::RefStore::default(),
            step_metadata: None,
            last_target_bounds: None,
            snapshot_pending: false,
            clipboard_focus_page: None,
            clipboard_origins: Vec::new(),
            allowed_origins,
            emulation: EmulationConfig::default(),
            mock_rules: Vec::new(),
        })
    }

    fn reattach(handle: &Value) -> Result<Self, String> {
        let parsed: DetachedBrowserHandle = serde_json::from_value(handle.clone())
            .map_err(|error| format!("invalid browser session handle: {error}"))?;
        Self::reattach_parsed(parsed, &std::env::temp_dir())
    }

    fn reattach_parsed(parsed: DetachedBrowserHandle, temp_root: &Path) -> Result<Self, String> {
        let (origin, port, websocket_url, target_id, profile_name) =
            match validate_detached_handle(&parsed, temp_root)? {
                ValidatedHandle::Launched {
                    pid,
                    profile,
                    profile_name,
                    port,
                    websocket_url,
                    target_id,
                } => (
                    Origin::Detached {
                        pid,
                        profile: profile.to_path_buf(),
                    },
                    port,
                    websocket_url.to_string(),
                    target_id.to_string(),
                    profile_name.map(str::to_string),
                ),
                ValidatedHandle::Connected {
                    port,
                    websocket_url,
                    ..
                } => (
                    Origin::Connected,
                    port,
                    websocket_url.to_string(),
                    parsed.target_id.clone(),
                    None,
                ),
                ValidatedHandle::Pooled {
                    port,
                    websocket_url,
                    ..
                } => (
                    Origin::Pooled,
                    port,
                    websocket_url.to_string(),
                    parsed.target_id.clone(),
                    None,
                ),
            };
        let deadline = Deadline::after(connect::CONNECT_TIMEOUT);
        let mut connection = Connection::connect(&websocket_url, deadline).map_err(|error| {
            format!("browser session is no longer reachable at `{websocket_url}`: {error}")
        })?;
        let page = attach_existing_target(
            &mut connection,
            &target_id,
            "could not attach to the page this session drives",
            deadline,
            ATTACH_ENABLE_TIMEOUT,
        )
        .map_err(|failure| failure.message)?;
        let mut tabs = tabs::Tabs::restored(&target_id, &parsed.tabs);
        tabs.enable_discovery(&mut connection, deadline)?;
        tabs.refresh(&mut connection, deadline)?;
        let mut clipboard_focus_page = None;
        if parsed.connect.is_none() && parsed.headless && !parsed.clipboard_origins.is_empty() {
            let scope = PageScope {
                target_id: tabs.current().to_string(),
                session_id: page.clone(),
            };
            let mut dialog = DialogContext::fail_fast();
            for origin in &parsed.clipboard_origins {
                grant_clipboard_permissions(
                    &mut connection,
                    &scope,
                    origin,
                    parsed.browser_context_id.as_deref(),
                    deadline,
                    &mut dialog,
                )
                .map_err(|failure| {
                    failure.describe("could not restore browser clipboard permissions")
                })?;
            }
            enable_focus_emulation(&mut connection, &scope, deadline, &mut dialog).map_err(
                |failure| failure.describe("could not restore focus emulation for clipboard"),
            )?;
            clipboard_focus_page = Some(page.clone());
        }
        let network = network::NetworkState::new(&page);
        let mut session = Self {
            connection: Some(connection),
            origin: Some(origin),
            tabs,
            page,
            network,
            port,
            websocket_url,
            headless: parsed.headless,
            width: parsed.width,
            height: parsed.height,
            connect: parsed.connect,
            profile: profile_name,
            incognito: parsed.incognito,
            browser_context_id: parsed.browser_context_id,
            pending_local_storage_scripts: parsed.pending_local_storage_scripts,
            testid_attribute: parsed.testid_attribute,
            refs: parsed.refs,
            step_metadata: None,
            last_target_bounds: None,
            snapshot_pending: false,
            clipboard_focus_page,
            clipboard_origins: parsed.clipboard_origins,
            allowed_origins: parsed.allowed_origins,
            emulation: parsed.emulation,
            mock_rules: parsed.mock_rules,
        };
        let mut dialog = DialogContext::fail_fast();
        if matches!(session.origin, Some(Origin::Pooled))
            && session.emulation.device_scale_factor.is_none()
            && session.emulation.mobile.is_none()
        {
            session
                .apply_pooled_viewport(deadline, &mut dialog)
                .map_err(step_error_text)?;
        }
        if session.connect.is_none() && !session.emulation.is_empty() {
            session
                .apply_emulation(deadline, &mut dialog)
                .map_err(step_error_text)?;
        }
        if !session.mock_rules.is_empty() {
            session
                .sync_fetch_mocks(deadline, &mut dialog)
                .map_err(step_error_text)?;
        }
        Ok(session)
    }

    fn dispose_handle(handle: &Value) -> Result<(), String> {
        dispose_handle_with_context(
            handle,
            &std::env::temp_dir(),
            record_close,
            launch::is_port_listening,
            launch::verify_launched_process_before_close,
            |websocket_url, errors| {
                let deadline = Deadline::after(Duration::from_secs(2));
                if let Ok(mut connection) = Connection::connect(websocket_url, deadline) {
                    send_browser_close(&mut connection, errors);
                }
            },
            |websocket_url, target_id, errors| {
                let deadline = Deadline::after(Duration::from_secs(2));
                if let Ok(mut connection) = Connection::connect(websocket_url, deadline) {
                    send_target_close(&mut connection, target_id, errors);
                }
            },
            |websocket_url, browser_context_id, errors| {
                let deadline = Deadline::after(Duration::from_secs(2));
                if let Ok(mut connection) = Connection::connect(websocket_url, deadline) {
                    send_dispose_browser_context(&mut connection, browser_context_id, errors);
                }
            },
            launch::dispose_detached,
        )
    }

    /// Reads the live `(url, title)` of this context's active tab and syncs the
    /// tracked tab metadata.
    fn current_url_and_title(&mut self, deadline: Deadline) -> Result<(String, String), StepError> {
        self.ensure_target_ready()?;
        self.ensure_current_page_origin_allowed()?;
        let scope = self.scope();
        let mut dialog = DialogContext::fail_fast();
        let connection = self.connection_mut()?;
        let url = page_evaluate(connection, &scope, "location.href", deadline, &mut dialog)
            .map(|value| value.as_str().unwrap_or_default().to_string())
            .map_err(|failure| {
                failure.environment("could not read the URL of the active browser context")
            })?;
        let title = page_evaluate(connection, &scope, "document.title", deadline, &mut dialog)
            .map(|value| value.as_str().unwrap_or_default().to_string())
            .map_err(|failure| {
                failure.environment("could not read the title of the active browser context")
            })?;
        let current_target = self.tabs.current().to_string();
        self.tabs.set_current(&current_target, &url, &title);
        Ok((url, title))
    }

    /// Refuses an option that only applies when the session is created.
    fn ensure_same_options(
        &self,
        args: &OpenArgs,
        connect: Option<&Endpoint>,
        allowed_origins: Option<&[String]>,
    ) -> Result<(), StepError> {
        let mut changes = Vec::new();
        if let Some(wanted) = connect.map(Endpoint::name)
            && self.connect.as_deref() != Some(wanted.as_str())
        {
            changes.push(format!(
                "`connect` from `{}` to `{}`",
                self.connect.as_deref().unwrap_or("none"),
                wanted
            ));
        }
        if let Some(wanted_origins) = allowed_origins
            && wanted_origins != self.allowed_origins.as_slice()
        {
            changes.push("`allowed_origins`".to_string());
        }
        if args.profile.as_deref() != self.profile.as_deref() {
            changes.push(format!(
                "`profile` from `{}` to `{}`",
                self.profile.as_deref().unwrap_or("none"),
                args.profile.as_deref().unwrap_or("none")
            ));
        }
        if let Some(wanted_incognito) = args.incognito
            && wanted_incognito != self.incognito
        {
            changes.push(format!(
                "`incognito` from `{}` to `{}`",
                self.incognito, wanted_incognito
            ));
        }
        if args.headless != self.headless {
            changes.push(format!(
                "`headless` from `{}` to `{}`",
                self.headless, args.headless
            ));
        }
        if args.width != self.width {
            changes.push(format!("`width` from {} to {}", self.width, args.width));
        }
        if args.height != self.height {
            changes.push(format!("`height` from {} to {}", self.height, args.height));
        }
        if let Some(ua) = &args.user_agent
            && self.emulation.user_agent.as_deref() != Some(ua.as_str())
        {
            changes.push("`user_agent`".to_string());
        }
        if let Some(dsf) = args.device_scale_factor
            && self.emulation.device_scale_factor != Some(dsf)
        {
            changes.push("`device_scale_factor`".to_string());
        }
        if let Some(mobile) = args.mobile
            && self.emulation.mobile != Some(mobile)
        {
            changes.push("`mobile`".to_string());
        }
        if let Some(locale) = &args.locale
            && self.emulation.locale.as_deref() != Some(locale.as_str())
        {
            changes.push("`locale`".to_string());
        }
        if let Some(tz) = &args.timezone
            && self.emulation.timezone.as_deref() != Some(tz.as_str())
        {
            changes.push("`timezone`".to_string());
        }
        if let Some(geo) = &args.geolocation
            && self.emulation.geolocation.as_ref() != Some(geo)
        {
            changes.push("`geolocation`".to_string());
        }
        if let Some(perms) = &args.permissions
            && perms.as_slice() != self.emulation.permissions.as_slice()
        {
            changes.push("`permissions`".to_string());
        }
        if changes.is_empty() {
            return Ok(());
        }
        Err(StepError::Execution(format!(
            "`browser.open` changed {} after the browser session was created; the initial browser step sets `connect`, `profile`, `headless`, `width`, `height` and emulation options, so call `browser.open` first with those options or open the page in a new case",
            changes.join(", ")
        )))
    }

    /// Applies the exact requested CSS viewport dimensions on a pooled page so
    /// cases with custom `width`/`height` match dedicated Chrome window sizes.
    fn apply_pooled_viewport(
        &mut self,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<(), StepError> {
        let scope = self.scope();
        let width = self.width;
        let height = self.height;
        let connection = self.connection_mut()?;
        page_call(
            connection,
            &scope,
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": width,
                "height": height,
                "deviceScaleFactor": 1.0,
                "mobile": false,
            }),
            deadline,
            dialog,
        )
        .map(|_| ())
        .map_err(|failure| {
            failure.step(
                "could not apply pooled browser viewport dimensions",
                timeout_or_execution,
            )
        })
    }

    /// Applies session-level device, UA, locale, timezone, geolocation, and permission emulation via CDP.
    fn apply_emulation(
        &mut self,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<(), StepError> {
        let scope = self.scope();
        let emu = self.emulation.clone();
        let width = self.width;
        let height = self.height;

        if emu.device_scale_factor.is_some() || emu.mobile.is_some() {
            let connection = self.connection_mut()?;
            page_call(
                connection,
                &scope,
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": width,
                    "height": height,
                    "deviceScaleFactor": emu.device_scale_factor.unwrap_or(1.0),
                    "mobile": emu.mobile.unwrap_or(false),
                }),
                deadline,
                dialog,
            )
            .map_err(|failure| {
                failure.step(
                    "could not apply device metrics emulation",
                    timeout_or_execution,
                )
            })?;
        }

        if let Some(locale) = &emu.locale {
            let connection = self.connection_mut()?;
            page_call(
                connection,
                &scope,
                "Emulation.setLocaleOverride",
                json!({ "locale": locale }),
                deadline,
                dialog,
            )
            .map_err(|failure| {
                failure.step(
                    &format!("could not apply locale emulation `{locale}`"),
                    timeout_or_execution,
                )
            })?;
        }

        if emu.user_agent.is_some() || emu.locale.is_some() {
            let effective_ua = match &emu.user_agent {
                Some(ua) => ua.clone(),
                None => {
                    let connection = self.connection_mut()?;
                    page_evaluate(connection, &scope, "navigator.userAgent", deadline, dialog)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_else(|| "Mozilla/5.0".to_string())
                }
            };
            let mut ua_params = json!({ "userAgent": effective_ua });
            if let Some(locale) = &emu.locale {
                ua_params["acceptLanguage"] = json!(locale);
            }
            let connection = self.connection_mut()?;
            page_call(
                connection,
                &scope,
                "Emulation.setUserAgentOverride",
                ua_params,
                deadline,
                dialog,
            )
            .map_err(|failure| {
                failure.step("could not apply user-agent emulation", timeout_or_execution)
            })?;
        }

        if let Some(timezone) = &emu.timezone {
            let connection = self.connection_mut()?;
            page_call(
                connection,
                &scope,
                "Emulation.setTimezoneOverride",
                json!({ "timezoneId": timezone }),
                deadline,
                dialog,
            )
            .map_err(|failure| {
                failure.step(
                    &format!("could not apply timezone emulation `{timezone}`"),
                    timeout_or_execution,
                )
            })?;
        }

        if let Some(geo) = &emu.geolocation {
            let connection = self.connection_mut()?;
            page_call(
                connection,
                &scope,
                "Emulation.setGeolocationOverride",
                json!({
                    "latitude": geo.latitude,
                    "longitude": geo.longitude,
                    "accuracy": geo.accuracy.unwrap_or(1.0),
                }),
                deadline,
                dialog,
            )
            .map_err(|failure| {
                failure.step(
                    "could not apply geolocation emulation",
                    timeout_or_execution,
                )
            })?;
        }

        if !emu.permissions.is_empty() {
            let mut perm_params = json!({ "permissions": emu.permissions });
            if let Some(origin) = &emu.permissions_origin {
                perm_params["origin"] = json!(origin);
            }
            if let Some(bc_id) = &self.browser_context_id {
                perm_params["browserContextId"] = json!(bc_id);
            }
            let connection = self.connection_mut()?;
            browser_call(
                connection,
                &scope,
                "Browser.grantPermissions",
                perm_params,
                deadline,
                dialog,
            )
            .map_err(|failure| {
                failure.step("could not grant browser permissions", timeout_or_execution)
            })?;
        }

        Ok(())
    }

    /// Synchronizes `self.mock_rules` with the active page session's CDP `Fetch` domain.
    fn sync_fetch_mocks(
        &mut self,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<(), StepError> {
        let scope = self.scope();
        let rules = self.mock_rules.clone();
        if rules.is_empty() {
            return self.disable_fetch_mocks(deadline, dialog);
        }
        let patterns: Vec<Value> = rules
            .iter()
            .map(|rule| {
                json!({
                    "urlPattern": rule.url_pattern,
                    "requestStage": "Request",
                })
            })
            .collect();
        let connection = self.connection_mut()?;
        connection.set_fetch_mocks(scope.session_id.clone(), rules);
        page_call(
            connection,
            &scope,
            "Fetch.enable",
            json!({ "patterns": patterns }),
            deadline,
            dialog,
        )
        .map(|_| ())
        .map_err(|failure| {
            failure.step(
                "could not enable CDP Fetch interception for `browser.mock`",
                timeout_or_execution,
            )
        })
    }

    /// Clears active CDP `Fetch` interception rules on the active page session.
    fn disable_fetch_mocks(
        &mut self,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<(), StepError> {
        let scope = self.scope();
        let connection = self.connection_mut()?;
        let res = page_call(
            connection,
            &scope,
            "Fetch.disable",
            json!({}),
            deadline,
            dialog,
        );
        connection.set_fetch_mocks(scope.session_id.clone(), Vec::new());
        res.map(|_| ()).map_err(|failure| {
            failure.step(
                "could not disable CDP Fetch interception for `browser.mock`",
                timeout_or_execution,
            )
        })
    }

    /// Merges the network events already received into the request table.
    ///
    /// Messages that are not network events go back to the queue, so the page
    /// events a later step waits for are still there.
    fn absorb_network(&mut self) {
        let Some(connection) = self.connection.as_mut() else {
            return;
        };
        self.network.absorb(connection);
    }

    /// Reads the network events that already arrived, without waiting.
    fn poll_network(&mut self) -> Result<(), String> {
        let Some(connection) = self.connection.as_mut() else {
            return Ok(());
        };
        self.network.poll(connection)
    }

    /// How many network messages and requests this page discarded so far.
    fn network_dropped(&self) -> u64 {
        self.network.dropped()
    }

    /// Takes the requests finished since the last collection.
    fn take_network_step(&mut self, dropped_baseline: u64) -> Value {
        self.network.take_step(dropped_baseline)
    }

    /// Refuses navigation or tab activation outside `allowed_origins` when configured.
    fn ensure_origin_allowed(&self, url: &str) -> Result<(), StepError> {
        check_origin_against_allowlist(url, &self.allowed_origins)
    }

    /// Verifies that the active tab's live `location.href` is within `allowed_origins`.
    ///
    /// Fails closed (neutralizing any disallowed page to `about:blank` and clearing
    /// `snapshot_pending`) if the page has drifted onto a disallowed origin via
    /// redirect, link click, or script navigation, or if the live URL cannot be read.
    fn ensure_current_page_origin_allowed(&mut self) -> Result<(), StepError> {
        let mut dialog = DialogContext::fail_fast();
        self.ensure_current_page_origin_allowed_with_dialog(&mut dialog)
    }

    /// Same as [`Self::ensure_current_page_origin_allowed`], honoring the active step's
    /// JavaScript dialog policy so expected dialogs are not disrupted while verifying origin.
    fn ensure_current_page_origin_allowed_with_dialog(
        &mut self,
        dialog: &mut DialogContext,
    ) -> Result<(), StepError> {
        if self.allowed_origins.is_empty() {
            return Ok(());
        }
        let scope = self.scope();
        let deadline = Deadline::after(TAB_QUERY_TIMEOUT);
        let connection = self.connection_mut()?;
        let current = page_evaluate(connection, &scope, "location.href", deadline, dialog)
            .map_err(|failure| {
                self.snapshot_pending = false;
                failure
                    .environment("could not verify the current page URL against `allowed_origins`")
            })?
            .as_str()
            .unwrap_or_default()
            .to_string();
        if let Err(err) = self.ensure_origin_allowed(&current) {
            if current == "about:blank" {
                self.snapshot_pending = false;
                self.refs = snapshot::RefStore::default();
                self.step_metadata = None;
            } else {
                self.neutralize_disallowed_page();
            }
            return Err(err);
        }
        Ok(())
    }

    /// Leaves a disallowed destination by parking the active tab on `about:blank`
    /// and clearing cached refs / pending snapshots so no disallowed DOM leaks.
    fn neutralize_disallowed_page(&mut self) {
        self.snapshot_pending = false;
        self.refs = snapshot::RefStore::default();
        self.step_metadata = None;
        let scope = self.scope();
        let deadline = Deadline::after(TAB_DETACH_TIMEOUT);
        let mut dialog = DialogContext::fail_fast();
        if let Some(connection) = self.connection.as_mut() {
            let _ = page_call(
                connection,
                &scope,
                "Page.navigate",
                json!({ "url": "about:blank" }),
                deadline,
                &mut dialog,
            );
            let _ = connection.poll_messages();
        }
        let current_target = self.tabs.current().to_string();
        self.tabs.set_current(&current_target, "about:blank", "");
    }

    /// Navigates the session's page and returns its current URL and title.
    fn navigate(
        &mut self,
        url: &str,
        timeout: Duration,
        dialog: &mut DialogContext,
    ) -> Result<(String, String), StepError> {
        self.ensure_origin_allowed(url)?;
        let scope = self.scope();
        let deadline = Deadline::after(timeout);
        // A preload script can only be retired after the page that runs it
        // loaded, so the origin is read only while one is pending.
        let has_pending_scripts = !self.pending_local_storage_scripts.is_empty();
        // Network events that arrive before a navigation still belong to a
        // request of this page, so they are merged before the rest is cleared.
        self.absorb_network();
        // Every tab a page action opened before this navigation keeps its place
        // in the case's tab set; the events that reported it must not be
        // cleared with the page events of the page being left.
        self.absorb_targets();
        let connection = self.connection_mut()?;
        // Events from the about:blank page must not be mistaken for this
        // navigation's load event, while any terminal target/session event or
        // pending dialog opening stays queued so navigation handles it at once.
        let terminal_events: Vec<Value> = connection
            .take_messages()
            .into_iter()
            .filter(|event| {
                scope.is_terminal(event) || cdp::is_dialog_opening_for(event, &scope.session_id)
            })
            .collect();
        connection.restore_messages(terminal_events);
        let reply = page_call(
            connection,
            &scope,
            "Page.navigate",
            json!({ "url": url }),
            deadline,
            dialog,
        )
        .map_err(|failure| {
            let action = if failure.is_timeout() {
                format!("could not open `{url}` within {} ms", timeout.as_millis())
            } else {
                format!("could not open `{url}`")
            };
            failure.step(&action, timeout_or_environment)
        })?;
        let beforeunload_dismissed = dialog
            .opened
            .as_ref()
            .is_some_and(|opened| opened.dialog_type == "beforeunload" && !opened.accepted);
        if let Some(error_text) = reply.get("errorText").and_then(Value::as_str)
            && !(beforeunload_dismissed && error_text == "net::ERR_ABORTED")
        {
            return Err(StepError::Environment(format!(
                "could not open `{url}`: {error_text}"
            )));
        }
        // Chrome omits `loaderId` for a same-document navigation (a fragment
        // or history change): no new document loads, so no load event fires.
        if reply.get("loaderId").is_some() && !beforeunload_dismissed {
            wait_for_load(connection, &scope, url, deadline, dialog)?;
        }

        let current = page_evaluate(connection, &scope, "location.href", deadline, dialog)
            .map(|value| value.as_str().unwrap_or(url).to_string())
            .map_err(|failure| load_error(failure, url, "read the URL of", deadline))?;
        let title = page_evaluate(connection, &scope, "document.title", deadline, dialog)
            .map(|value| value.as_str().unwrap_or_default().to_string())
            .map_err(|failure| load_error(failure, url, "read the title of", deadline))?;
        let loaded_origin = if has_pending_scripts {
            page_evaluate(connection, &scope, "location.origin", deadline, dialog)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
        } else {
            None
        };
        if let Some(origin) = loaded_origin {
            self.cleanup_pending_local_storage_scripts(&origin, deadline, dialog);
        }
        if let Err(err) = self.ensure_origin_allowed(&current) {
            self.neutralize_disallowed_page();
            return Err(err);
        }
        // The page is what `browser.switch_tab` reports for this tab and what a
        // `url_contains` or `title_contains` filter matches, so it is recorded
        // without waiting for the browser to report the same change again.
        let current_target = self.tabs.current().to_string();
        self.tabs.set_current(&current_target, &current, &title);
        Ok((current, title))
    }

    /// Merges the target events already received into the case's tab set.
    fn absorb_targets(&mut self) {
        if let Some(connection) = self.connection.as_mut() {
            self.tabs.absorb(connection);
        }
    }

    /// Switches the session to the tab `selector` names and returns its `url`
    /// and `title`.
    fn switch_tab(
        &mut self,
        selector: &tabs::Selector,
        deadline: Deadline,
    ) -> Result<Value, StepError> {
        let index = self.await_tab(selector, deadline)?;
        let (url, title) = self.activate_tab(index, deadline)?;
        Ok(json!({ "url": url, "title": title }))
    }

    /// Waits inside `deadline` for a tab the selector names.
    ///
    /// The browser's target list is read at least once and then every
    /// [`TAB_REFRESH_ROUNDS`] rounds, because a title often changes without an
    /// event that says so; between reads the target events Chrome already sent
    /// are merged, which is what keeps the creation order.
    fn await_tab(
        &mut self,
        selector: &tabs::Selector,
        deadline: Deadline,
    ) -> Result<usize, StepError> {
        let mut round: u32 = 0;
        loop {
            if let Some(connection) = self.connection.as_mut() {
                self.tabs.absorb(connection);
            }
            if round.is_multiple_of(TAB_REFRESH_ROUNDS) && !deadline.passed() {
                let refresh = match self.connection.as_mut() {
                    Some(connection) => self
                        .tabs
                        .refresh(connection, deadline.capped(TAB_QUERY_TIMEOUT)),
                    None => return Err(Self::no_connection_error()),
                };
                if let Err(message) = refresh {
                    if deadline.passed() {
                        return Err(StepError::Execution(
                            self.tabs.timeout_message(selector, deadline.timeout_ms()),
                        ));
                    }
                    return Err(StepError::Environment(message));
                }
            }
            round += 1;
            match self.tabs.select(selector) {
                tabs::Selection::Tab(index) => return Ok(index),
                tabs::Selection::Ambiguous(candidates) => {
                    return Err(StepError::Execution(
                        self.tabs.ambiguous_message(selector, &candidates),
                    ));
                }
                tabs::Selection::None => {}
            }
            if deadline.passed() {
                return Err(StepError::Execution(
                    self.tabs.timeout_message(selector, deadline.timeout_ms()),
                ));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Attaches the tab at `index`, waits for its document and makes it the
    /// session's page.
    fn activate_tab(
        &mut self,
        index: usize,
        deadline: Deadline,
    ) -> Result<(String, String), StepError> {
        let target_id = self
            .tabs
            .target(index)
            .ok_or_else(|| {
                StepError::Execution(format!(
                    "the tab at position {index} is no longer open; run `browser.switch_tab` again"
                ))
            })?
            .to_string();
        // Switching to the tab the session already drives changes nothing; it
        // must not detach and re-attach the same page.
        if target_id == self.tabs.current() {
            self.ensure_current_page_origin_allowed()?;
            return Ok(self.tabs.info(index).unwrap_or_default());
        }
        let tracked = self.tabs.info(index).unwrap_or_default();
        if !self.allowed_origins.is_empty()
            && !tracked.0.is_empty()
            && tracked.0 != "about:blank"
            && let Err(err) = self.ensure_origin_allowed(&tracked.0)
        {
            self.snapshot_pending = false;
            return Err(err);
        }
        let connection = self.connection_mut()?;
        let page = attach_existing_target(
            connection,
            &target_id,
            &format!("could not switch to the tab `{target_id}`"),
            deadline.capped(TAB_QUERY_TIMEOUT),
            ATTACH_ENABLE_TIMEOUT,
        )
        .map_err(|failure| StepError::Execution(failure.message))?;
        let (url, title) = self.read_ready_tab(&target_id, &page, tracked, deadline);
        if let Err(err) = self.ensure_origin_allowed(&url) {
            self.snapshot_pending = false;
            if let Some(connection) = self.connection.as_mut() {
                let _ = connection.call(
                    "Target.detachFromTarget",
                    json!({ "sessionId": page }),
                    None,
                    deadline.capped(TAB_DETACH_TIMEOUT),
                );
                let _ = connection.poll_messages();
                self.tabs.absorb(connection);
            }
            return Err(err);
        }
        let previous = std::mem::replace(&mut self.page, page);
        self.tabs.set_current(&target_id, &url, &title);
        // The observer of the tab being left keeps nothing: `browser.network`
        // reports the requests of the tab the session now drives.
        self.network = network::NetworkState::new(&self.page);
        // A snapshot `ref` names an element of the document being left, and a
        // preload script was registered on the page session being left.
        self.refs = snapshot::RefStore::default();
        self.pending_local_storage_scripts.clear();
        self.step_metadata = None;
        if let Some(connection) = self.connection.as_mut() {
            // Snapshot any remaining mock rules before detaching the old tab's CDP session.
            if !self.mock_rules.is_empty() {
                self.mock_rules = connection.fetch_mock_rules().to_vec();
            }
            // The previous session would otherwise keep reporting network and
            // page events of a tab no step looks at, filling the message queue.
            let _ = connection.call(
                "Target.detachFromTarget",
                json!({ "sessionId": previous }),
                None,
                deadline.capped(TAB_DETACH_TIMEOUT),
            );
            // `Target.detachedFromTarget` for a tab this session left is stale
            // news; reading it now keeps it from aborting a later attach.
            let _ = connection.poll_messages();
            self.tabs.absorb(connection);
        }
        let scope = self.scope();
        let mut dialog = DialogContext::fail_fast();
        if let Ok(connection) = self.connection_mut() {
            let _ = page_call(
                connection,
                &scope,
                "Page.bringToFront",
                json!({}),
                deadline.capped(TAB_QUERY_TIMEOUT),
                &mut dialog,
            );
        }
        if self.connect.is_none() && !self.emulation.is_empty() {
            self.apply_emulation(deadline, &mut dialog)?;
        }
        if !self.mock_rules.is_empty() {
            self.sync_fetch_mocks(deadline, &mut dialog)?;
        }
        Ok((url, title))
    }

    /// Reads the URL and title of a freshly attached tab once its document is
    /// the tab's own, not the blank document it was created with.
    ///
    /// The returned page may still be loading when `deadline` runs out; the
    /// switch itself succeeded, and a later `browser.wait` or `browser.read`
    /// waits for content. What must not be returned is the `about:blank`
    /// document of a tab whose navigation only just started.
    fn read_ready_tab(
        &mut self,
        target_id: &str,
        page: &str,
        tracked: (String, String),
        deadline: Deadline,
    ) -> (String, String) {
        let scope = PageScope {
            target_id: target_id.to_string(),
            session_id: page.to_string(),
        };
        let script = "[document.readyState, location.href, document.title]";
        let blank_expected = self.tabs.is_blank(target_id);
        let mut last = tracked.clone();
        loop {
            let mut dialog = DialogContext::fail_fast();
            let read = match self.connection.as_mut() {
                Some(connection) => {
                    page_evaluate(connection, &scope, script, deadline, &mut dialog)
                }
                None => return last,
            };
            match read {
                Ok(Value::Array(values)) => {
                    let ready = values.first().and_then(Value::as_str).unwrap_or("complete");
                    let url = values
                        .get(1)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let title = values
                        .get(2)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    last = (url.clone(), title.clone());
                    if ready != "loading"
                        && (url != "about:blank" || blank_expected || deadline.passed())
                    {
                        return last;
                    }
                }
                // A navigation that commits while the session is attached
                // destroys the document the read addressed; the next read sees
                // the new one. A page that died is reported by the next step.
                Ok(_) => return last,
                Err(_) if deadline.passed() => return last,
                Err(_) => {}
            }
            if deadline.passed() {
                return last;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    fn cleanup_pending_local_storage_scripts(
        &mut self,
        loaded_origin: &str,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) {
        if self.pending_local_storage_scripts.is_empty() {
            return;
        }
        let scope = self.scope();
        let mut remaining = Vec::new();
        let scripts = std::mem::take(&mut self.pending_local_storage_scripts);
        for (origin, identifier) in scripts {
            if origin == loaded_origin {
                if let Some(connection) = self.connection.as_mut() {
                    let _ = page_call(
                        connection,
                        &scope,
                        "Page.removeScriptToEvaluateOnNewDocument",
                        json!({ "identifier": identifier }),
                        deadline,
                        dialog,
                    );
                }
            } else {
                remaining.push((origin, identifier));
            }
        }
        self.pending_local_storage_scripts = remaining;
    }

    /// Applies a storage-state file's cookies and `localStorage` to this
    /// session. Called before the first navigation, so the opened page is
    /// already signed in.
    fn apply_storage_state(
        &mut self,
        state: &StorageStateFile,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<(), StepError> {
        if let Some(connect) = &self.connect {
            return Err(StepError::InvalidArguments(format!(
                "invalid arguments: `storage_state` cannot be combined with `connect` (`{connect}`); a state file writes cookies into the browser it is loaded into"
            )));
        }
        if !state.cookies.is_empty() {
            apply_cookies(self, &state.cookies, deadline, dialog)?;
        }
        if !state.local_storage.is_empty() {
            apply_local_storage(self, &state.local_storage, deadline, dialog)?;
        }
        Ok(())
    }

    /// Reads the cookies of the current page and the current origin's
    /// `localStorage` into a storage-state value.
    fn capture_storage_state(
        &mut self,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<StorageStateFile, StepError> {
        let scope = self.scope();
        let connection = self.connection_mut()?;
        let url = page_evaluate(connection, &scope, "location.href", deadline, dialog)
            .map_err(|failure| {
                failure.step(
                    "could not read the current page URL",
                    timeout_or_environment,
                )
            })?
            .as_str()
            .unwrap_or_default()
            .to_string();
        let origin = page_evaluate(connection, &scope, "location.origin", deadline, dialog)
            .map_err(|failure| {
                failure.step(
                    "could not read the current page origin",
                    timeout_or_environment,
                )
            })?
            .as_str()
            .unwrap_or_default()
            .to_string();
        if !origin.starts_with("http://") && !origin.starts_with("https://") {
            return Err(StepError::Execution(format!(
                "`browser.save_state` needs an open http:// or https:// page; the current page is `{url}`, so open the signed-in page with `browser.open` first"
            )));
        }
        let reply = page_call(
            connection,
            &scope,
            "Network.getCookies",
            json!({ "urls": [url] }),
            deadline,
            dialog,
        )
        .map_err(|failure| {
            failure.step("could not read the browser cookies", timeout_or_environment)
        })?;
        let cookies = cookies_from_cdp(&reply, &origin);
        let storage = page_evaluate(
            connection,
            &scope,
            LOCAL_STORAGE_DUMP_BODY,
            deadline,
            dialog,
        )
        .map_err(|failure| failure.step("could not read `localStorage`", timeout_or_environment))?;
        let mut local_storage = BTreeMap::new();
        if let Some(entries) = storage.as_object() {
            let items: BTreeMap<String, String> = entries
                .iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|text| (key.clone(), text.to_string()))
                })
                .collect();
            if !items.is_empty() {
                local_storage.insert(origin.clone(), items);
            }
        }
        if cookies.is_empty() && local_storage.is_empty() {
            return Err(StepError::Execution(format!(
                "`browser.save_state` found no cookies or `localStorage` for `{origin}`; run it after the page signs in"
            )));
        }
        Ok(StorageStateFile {
            version: STORAGE_STATE_VERSION,
            cookies,
            local_storage,
        })
    }

    /// Waits for the target element to exist, match uniquely (or `nth`), and be visible.
    fn locate_target(
        &mut self,
        target: &ElementTarget,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<Located, StepError> {
        let is_locator_visible_only =
            matches!(target.locator, Locator::Text(_) | Locator::Role { .. });
        self.poll_target(
            target,
            deadline,
            dialog,
            |session, target_desc, object_id, dialog| {
                let visible = if is_locator_visible_only {
                    true
                } else {
                    session.call_function_poll(
                        target_desc,
                        &object_id,
                        VISIBLE_BODY.as_str(),
                        "check the visibility of",
                        deadline,
                        dialog,
                    )? == Value::Bool(true)
                };
                if visible {
                    Ok(Ok(Located(object_id)))
                } else {
                    Ok(Err(PendingReason::Hidden))
                }
            },
        )
    }

    /// Waits for the target element to exist, match uniquely (or `nth`), without
    /// requiring it to be painted.
    ///
    /// A file input is usually hidden behind a styled label or button, so the
    /// element the locator names must exist and be usable, not visible.
    fn locate_target_any_visibility(
        &mut self,
        target: &ElementTarget,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<Located, StepError> {
        self.poll_target(
            target,
            deadline,
            dialog,
            |_session, _target_desc, object_id, _dialog| Ok(Ok(Located(object_id))),
        )
    }

    /// Waits for the target element to exist, be visible, enabled, stable across
    /// two consecutive polls, and unoccluded at its click point.
    fn locate_actionable_target(
        &mut self,
        target: &ElementTarget,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<ActionableTarget, StepError> {
        let mut previous_rect: Option<ElementRect> = None;
        self.poll_target(
            target,
            deadline,
            dialog,
            |session, target_desc, object_id, dialog| {
                session.inspect_actionable_once(
                    target_desc,
                    object_id,
                    &mut previous_rect,
                    deadline,
                    dialog,
                )
            },
        )
    }

    /// Runs one non-blocking actionability check on a resolved `object_id`.
    fn inspect_actionable_once(
        &mut self,
        target_desc: &str,
        object_id: String,
        previous_rect: &mut Option<ElementRect>,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<Result<ActionableTarget, PendingReason>, LocateError> {
        let raw = self.call_function_poll(
            target_desc,
            &object_id,
            ACTIONABLE_INSPECT_BODY.as_str(),
            "inspect the actionability of",
            deadline,
            dialog,
        )?;
        let viewport = raw.get("viewport").and_then(|vp| {
            Some((
                viewport_dimension(vp, "width")?,
                viewport_dimension(vp, "height")?,
            ))
        });
        let inspect: ActionableInspect = serde_json::from_value(raw).map_err(|error| {
            LocateError::Step(StepError::Environment(format!(
                "the browser returned an invalid actionability state for {target_desc}: {error}"
            )))
        })?;
        match evaluate_actionable_inspect(previous_rect, inspect) {
            ActionablePoll::Ready(x, y) => Ok(Ok(ActionableTarget {
                located: Located(object_id),
                x,
                y,
                rect: *previous_rect,
                viewport,
            })),
            ActionablePoll::Pending(reason) => Ok(Err(reason)),
            ActionablePoll::UnmappableTransform(reason) => {
                Err(LocateError::Step(StepError::Execution(format!(
                    "could not map {target_desc} into viewport coordinates: {reason}"
                ))))
            }
            ActionablePoll::NativeSelectOption => {
                Err(LocateError::Step(StepError::Execution(format!(
                    "{target_desc} is an `<option>` inside a native `<select>` dropdown and cannot be clicked directly; use `browser.select` on the parent `<select>` instead"
                ))))
            }
        }
    }

    /// Resolves `ref_id` to a live element and its deterministic locator,
    /// without requiring the element to be painted.
    fn locate_ref_any_visibility(
        &mut self,
        ref_id: &str,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<Located, StepError> {
        let object_id = self.resolve_and_synthesize_ref(ref_id, deadline, dialog)?;
        Ok(Located(object_id))
    }

    /// Resolves `ref_id` to a live element, synthesizes its deterministic locator,
    /// and waits for visibility within `deadline`.
    fn locate_ref_visible(
        &mut self,
        ref_id: &str,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<Located, StepError> {
        let target_desc = format!("ref `{ref_id}`");
        let object_id = self.resolve_and_synthesize_ref(ref_id, deadline, dialog)?;
        loop {
            self.ensure_current_page_origin_allowed_with_dialog(dialog)?;
            match self.call_function_poll(
                &target_desc,
                &object_id,
                VISIBLE_BODY.as_str(),
                "check the visibility of",
                deadline,
                dialog,
            ) {
                Ok(Value::Bool(true)) => {
                    self.ensure_current_page_origin_allowed_with_dialog(dialog)?;
                    return Ok(Located(object_id));
                }
                Ok(_) => {
                    if deadline.passed() {
                        return Err(pending_timeout_error(
                            &target_desc,
                            PendingReason::Hidden,
                            deadline,
                        ));
                    }
                    std::thread::sleep(POLL_INTERVAL);
                }
                Err(LocateError::Timeout) => {
                    return Err(pending_timeout_error(
                        &target_desc,
                        PendingReason::Hidden,
                        deadline,
                    ));
                }
                Err(LocateError::Step(err)) => return Err(err),
            }
        }
    }

    /// Resolves `ref_id` to a live element, synthesizes its deterministic locator,
    /// and waits for full actionability within `deadline`.
    fn locate_ref_actionable(
        &mut self,
        ref_id: &str,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<ActionableTarget, StepError> {
        let target_desc = format!("ref `{ref_id}`");
        let object_id = self.resolve_and_synthesize_ref(ref_id, deadline, dialog)?;
        self.wait_located_actionable(&target_desc, object_id, deadline, dialog)
    }

    /// Resolves `ref_id` for one endpoint of `browser.drag`, returning its actionable
    /// target together with the synthesized locator and fragility flag without overwriting `step_metadata`.
    fn resolve_drag_ref_actionable(
        &mut self,
        ref_id: &str,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<(ActionableTarget, Value, bool), StepError> {
        let target_desc = format!("ref `{ref_id}`");
        let (object_id, locator, fragile) =
            self.resolve_ref_synthesized(ref_id, deadline, dialog)?;
        let actionable = self.wait_located_actionable(&target_desc, object_id, deadline, dialog)?;
        Ok((actionable, locator, fragile))
    }

    /// Waits for an already-resolved element `object_id` to become actionable within `deadline`.
    fn wait_located_actionable(
        &mut self,
        target_desc: &str,
        object_id: String,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<ActionableTarget, StepError> {
        let mut previous_rect: Option<ElementRect> = None;
        let mut last_reason = PendingReason::Hidden;
        loop {
            self.ensure_current_page_origin_allowed_with_dialog(dialog)?;
            match self.inspect_actionable_once(
                target_desc,
                object_id.clone(),
                &mut previous_rect,
                deadline,
                dialog,
            ) {
                Ok(Ok(ready)) => {
                    self.ensure_current_page_origin_allowed_with_dialog(dialog)?;
                    return Ok(ready);
                }
                Ok(Err(reason)) => {
                    last_reason = reason;
                    if deadline.passed() {
                        return Err(pending_timeout_error(target_desc, last_reason, deadline));
                    }
                    std::thread::sleep(POLL_INTERVAL);
                }
                Err(LocateError::Timeout) => {
                    return Err(pending_timeout_error(target_desc, last_reason, deadline));
                }
                Err(LocateError::Step(err)) => return Err(err),
            }
        }
    }

    fn resolve_ref_synthesized(
        &mut self,
        ref_id: &str,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<(String, Value, bool), StepError> {
        let scope = self.scope();
        let refs = self.refs.clone();
        let (object_id, _) = {
            let connection = self.connection_mut()?;
            snapshot::resolve_ref_object_id(connection, &scope, &refs, ref_id, deadline, dialog)?
        };
        let synth = synthesis::synthesize_for_object(self, &object_id, deadline, dialog)?;
        Ok((synth.object_id, synth.locator, synth.fragile))
    }

    fn resolve_and_synthesize_ref(
        &mut self,
        ref_id: &str,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<String, StepError> {
        let (object_id, locator, fragile) =
            self.resolve_ref_synthesized(ref_id, deadline, dialog)?;
        self.step_metadata = Some(json!({
            "ref": ref_id,
            "synthesized_locator": locator,
            "fragile": fragile,
        }));
        Ok(object_id)
    }

    /// Shared polling loop for `locate_target` and `locate_actionable_target`.
    fn poll_target<T>(
        &mut self,
        target: &ElementTarget,
        deadline: Deadline,
        dialog: &mut DialogContext,
        mut check: impl FnMut(
            &mut Self,
            &str,
            String,
            &mut DialogContext,
        ) -> Result<Result<T, PendingReason>, LocateError>,
    ) -> Result<T, StepError> {
        let target_desc = target.describe_with(&self.testid_attribute);
        let mut last_pending = (target_desc.clone(), PendingReason::Missing);
        loop {
            self.ensure_current_page_origin_allowed_with_dialog(dialog)?;
            // Every terminal return names the same pending reason, including the
            // timeout that ends the last poll, so a closed shadow root is
            // explained however the wait happened to expire.
            let poll = match self.resolve_target_once(target, deadline, dialog) {
                Ok(poll) => poll,
                Err(LocateError::Timeout) => {
                    return Err(self.pending_error(
                        &last_pending.0,
                        &last_pending.1,
                        deadline,
                        dialog,
                    ));
                }
                Err(LocateError::Step(error)) => return Err(error),
            };
            match poll {
                ResolvePoll::Found(object_id) => match check(self, &target_desc, object_id, dialog)
                {
                    Ok(Ok(ready)) => {
                        self.ensure_current_page_origin_allowed_with_dialog(dialog)?;
                        return Ok(ready);
                    }
                    Ok(Err(reason)) => {
                        last_pending = (target_desc.clone(), reason);
                    }
                    Err(LocateError::Timeout) => {
                        return Err(self.pending_error(
                            &last_pending.0,
                            &last_pending.1,
                            deadline,
                            dialog,
                        ));
                    }
                    Err(LocateError::Step(error)) => return Err(error),
                },
                ResolvePoll::Pending {
                    target_desc: desc,
                    reason,
                } => {
                    last_pending = (desc, reason);
                }
            }
            if deadline.passed() {
                return Err(self.pending_error(&last_pending.0, &last_pending.1, deadline, dialog));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Builds the terminal timeout error, naming a closed shadow root when that
    /// is why a locator could not reach the element.
    fn pending_error(
        &mut self,
        target_desc: &str,
        reason: &PendingReason,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> StepError {
        let error = pending_timeout_error(target_desc, reason.clone(), deadline);
        if !matches!(reason, PendingReason::Missing | PendingReason::Occluded(_))
            || !self.page_has_closed_shadow_root(dialog)
        {
            return error;
        }
        match error {
            StepError::Execution(message) => {
                StepError::Execution(format!("{message}{CLOSED_SHADOW_ROOT_HINT}"))
            }
            other => other,
        }
    }

    /// Whether the page holds a closed shadow root, which only DevTools can see.
    fn page_has_closed_shadow_root(&mut self, dialog: &mut DialogContext) -> bool {
        let scope = self.scope();
        let deadline = Deadline::after(CLOSED_SHADOW_PROBE_TIMEOUT);
        let Some(connection) = self.connection.as_mut() else {
            return false;
        };
        let document = page_call(
            connection,
            &scope,
            "DOM.getDocument",
            json!({ "depth": -1, "pierce": true }),
            deadline,
            dialog,
        );
        match document {
            Ok(value) => value
                .get("root")
                .is_some_and(nodes_include_closed_shadow_root),
            Err(_) => false,
        }
    }

    /// Runs one action body inside a poll loop, preserving `LocateError::Timeout`.
    fn call_function_poll(
        &mut self,
        target_desc: &str,
        object_id: &str,
        body: &str,
        action: &str,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<Value, LocateError> {
        let scope = self.scope();
        let function = format!("function () {{ var el = this; {body} }}");
        let connection = self.connection_mut().map_err(LocateError::Step)?;
        page_call_function(connection, &scope, object_id, &function, deadline, dialog)
            .map_err(|failure| action_poll_error(target_desc, action, failure))
    }

    /// Runs one non-blocking resolution pass over `target` and its `within` chain.
    fn resolve_target_once(
        &mut self,
        target: &ElementTarget,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<ResolvePoll, LocateError> {
        let testid_attribute = self.testid_attribute.clone();
        let root = match &target.within {
            Some(container) => match self.resolve_target_once(container, deadline, dialog)? {
                ResolvePoll::Found(container_id) => {
                    let container_desc = container.describe_with(&testid_attribute);
                    match self.enter_within_container(
                        &container_desc,
                        container_id,
                        deadline,
                        dialog,
                    )? {
                        ResolvePoll::Found(entered_id) => Some(entered_id),
                        pending @ ResolvePoll::Pending { .. } => return Ok(pending),
                    }
                }
                pending @ ResolvePoll::Pending { .. } => return Ok(pending),
            },
            None => None,
        };
        let target_desc = target.describe_with(&testid_attribute);
        if let Locator::Role { role, name } = &target.locator {
            return self.resolve_role_once(
                &target_desc,
                role,
                name.as_deref(),
                target.nth,
                root.as_deref(),
                deadline,
                dialog,
            );
        }
        let body = target
            .locator
            .resolve_body_with(&testid_attribute, target.nth)
            .ok_or_else(|| {
                LocateError::Step(StepError::Execution(format!(
                    "could not use {target_desc}: the locator has no page expression"
                )))
            })?;
        let scope = self.scope();
        let remote = match root.as_deref() {
            Some(root_id) => {
                let fn_decl = format!("function () {{ var root = this; {body} }}");
                let connection = self.connection_mut().map_err(LocateError::Step)?;
                page_call_function_remote(connection, &scope, root_id, &fn_decl, deadline, dialog)
            }
            None => {
                let expr = format!("(function () {{ var root = document; {body} }})()");
                let connection = self.connection_mut().map_err(LocateError::Step)?;
                page_evaluate_remote(connection, &scope, &expr, deadline, dialog)
            }
        }
        .map_err(|failure| locate_error(&target_desc, failure))?;

        match remote {
            RemoteResult::Object(object_id) => Ok(ResolvePoll::Found(object_id)),
            RemoteResult::Value(Value::String(raw_json)) => {
                let status: PageResolveStatus = serde_json::from_str(&raw_json).map_err(|error| {
                    LocateError::Step(StepError::Environment(format!(
                        "the browser returned an invalid resolution status for {target_desc}: {error}"
                    )))
                })?;
                match status {
                    PageResolveStatus::Missing { hidden_found } => Ok(ResolvePoll::Pending {
                        target_desc,
                        reason: if hidden_found {
                            PendingReason::Hidden
                        } else {
                            PendingReason::Missing
                        },
                    }),
                    PageResolveStatus::OutOfRange {
                        count,
                        hidden_found,
                    } => {
                        let index = target.nth.unwrap_or(0);
                        let reason = if count == 0 && hidden_found {
                            PendingReason::Hidden
                        } else if count == 0 {
                            PendingReason::Missing
                        } else {
                            PendingReason::OutOfRange { index, count }
                        };
                        Ok(ResolvePoll::Pending {
                            target_desc,
                            reason,
                        })
                    }
                    PageResolveStatus::Ambiguous { count, candidates } => Err(LocateError::Step(
                        ambiguous_error(&target_desc, count, &candidates),
                    )),
                }
            }
            RemoteResult::Value(other) => Err(LocateError::Step(StepError::Environment(format!(
                "the browser returned an unexpected value while looking up {target_desc}: {other}"
            )))),
        }
    }

    /// Resolves a matched `within` container into the DOM node whose subtree the
    /// inner locator searches: the element itself, or `contentDocument` when the
    /// element is an `<iframe>` or `<frame>`.
    fn enter_within_container(
        &mut self,
        container_desc: &str,
        object_id: String,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<ResolvePoll, LocateError> {
        let scope = self.scope();
        let connection = self.connection_mut().map_err(LocateError::Step)?;
        let remote = page_call_function_remote(
            connection,
            &scope,
            &object_id,
            ENTER_CONTAINER_SCRIPT,
            deadline,
            dialog,
        )
        .map_err(|failure| locate_error(container_desc, failure))?;

        match remote {
            RemoteResult::Object(root_id) => Ok(ResolvePoll::Found(root_id)),
            RemoteResult::Value(Value::String(raw_json)) => {
                let status: WithinContainerStatus = serde_json::from_str(&raw_json).map_err(|error| {
                    LocateError::Step(StepError::Environment(format!(
                        "the browser returned an invalid container status for {container_desc}: {error}"
                    )))
                })?;
                match status {
                    WithinContainerStatus::Missing => Ok(ResolvePoll::Pending {
                        target_desc: container_desc.to_string(),
                        reason: PendingReason::Missing,
                    }),
                    WithinContainerStatus::Loading => Ok(ResolvePoll::Pending {
                        target_desc: container_desc.to_string(),
                        reason: PendingReason::FrameLoading,
                    }),
                    WithinContainerStatus::CrossOrigin => {
                        Err(LocateError::Step(StepError::Execution(format!(
                            "cannot enter {container_desc}: cross-origin iframes are not supported; `within` only supports same-origin iframes"
                        ))))
                    }
                }
            }
            RemoteResult::Value(other) => Err(LocateError::Step(StepError::Environment(format!(
                "the browser returned an unexpected value while entering {container_desc}: {other}"
            )))),
        }
    }

    /// Runs one non-blocking resolution pass for a `role` locator inside `root`.
    #[allow(clippy::too_many_arguments)]
    // Splitting role, name, nth, root, deadline, and dialog across a single-use struct would obscure the direct poll arguments.
    fn resolve_role_once(
        &mut self,
        target_desc: &str,
        role: &str,
        name: Option<&str>,
        nth: Option<usize>,
        root: Option<&str>,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<ResolvePoll, LocateError> {
        let (matched, objects) =
            self.role_objects(target_desc, role, name, root, deadline, dialog)?;
        let mut visible_objects = Vec::new();
        for object_id in objects {
            let visible = self.call_function_poll(
                target_desc,
                &object_id,
                VISIBLE_BODY.as_str(),
                "check the visibility of",
                deadline,
                dialog,
            )?;
            if visible == Value::Bool(true) {
                visible_objects.push(object_id);
            }
        }
        if visible_objects.is_empty() {
            return Ok(ResolvePoll::Pending {
                target_desc: target_desc.to_string(),
                reason: if matched {
                    PendingReason::Hidden
                } else {
                    PendingReason::Missing
                },
            });
        }
        match nth {
            None => {
                if visible_objects.len() > 1 {
                    let mut candidates = Vec::with_capacity(visible_objects.len().min(5));
                    for object_id in visible_objects.iter().take(5) {
                        let summary_val = self.call_function_poll(
                            target_desc,
                            object_id,
                            SUMMARIZE_ELEMENT_BODY,
                            "summarize",
                            deadline,
                            dialog,
                        )?;
                        let candidate: CandidateInfo = serde_json::from_value(summary_val)
                            .unwrap_or(CandidateInfo {
                                tag: "element".to_string(),
                                id: String::new(),
                                text: String::new(),
                            });
                        candidates.push(candidate);
                    }
                    return Err(LocateError::Step(ambiguous_error(
                        target_desc,
                        visible_objects.len(),
                        &candidates,
                    )));
                }
                Ok(ResolvePoll::Found(
                    visible_objects.into_iter().next().unwrap_or_default(),
                ))
            }
            Some(index) => {
                if index >= visible_objects.len() {
                    Ok(ResolvePoll::Pending {
                        target_desc: target_desc.to_string(),
                        reason: PendingReason::OutOfRange {
                            index,
                            count: visible_objects.len(),
                        },
                    })
                } else {
                    Ok(ResolvePoll::Found(visible_objects.swap_remove(index)))
                }
            }
        }
    }

    /// Queries the accessibility tree and resolves its matching DOM nodes.
    ///
    /// `queryAXTree` already filters by role and accessible name; the checks
    /// repeat both so a browser that filters loosely cannot match the wrong
    /// name. Only non-ignored nodes count.
    fn role_objects(
        &mut self,
        target_desc: &str,
        role: &str,
        name: Option<&str>,
        root: Option<&str>,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<(bool, Vec<String>), LocateError> {
        let scope = self.scope();
        let mut params = if let Some(root_id) = root {
            json!({ "objectId": root_id, "role": role })
        } else {
            let connection = self.connection_mut().map_err(LocateError::Step)?;
            let document = page_call(
                connection,
                &scope,
                "DOM.getDocument",
                json!({ "depth": 0 }),
                deadline,
                dialog,
            )
            .map_err(|failure| locate_error(target_desc, failure))?;
            let node_id = document
                .pointer("/root/nodeId")
                .and_then(Value::as_i64)
                .ok_or_else(|| {
                    LocateError::Step(StepError::Environment(
                        "the browser did not return the document root while looking up a role"
                            .to_string(),
                    ))
                })?;
            json!({ "nodeId": node_id, "role": role })
        };
        if let Some(name) = name {
            params["accessibleName"] = json!(name);
        }
        let connection = self.connection_mut().map_err(LocateError::Step)?;
        let reply = page_call(
            connection,
            &scope,
            "Accessibility.queryAXTree",
            params,
            deadline,
            dialog,
        )
        .map_err(|failure| locate_error(target_desc, failure))?;
        let nodes = reply
            .get("nodes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let root_context = match root {
            Some(root_id) => {
                match self.resolve_role_root_context(target_desc, root_id, deadline, dialog)? {
                    Some(context) => Some(context),
                    None => return Ok((false, Vec::new())),
                }
            }
            None => None,
        };

        let mut matched = false;
        let mut objects = Vec::new();
        for node in nodes {
            if node.get("ignored").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if node.pointer("/role/value").and_then(Value::as_str) != Some(role) {
                continue;
            }
            if let Some(name) = name
                && node.pointer("/name/value").and_then(Value::as_str) != Some(name)
            {
                continue;
            }
            let Some(backend_node_id) = node.get("backendDOMNodeId").and_then(Value::as_i64) else {
                continue;
            };
            let connection = self.connection_mut().map_err(LocateError::Step)?;
            let resolved = page_call(
                connection,
                &scope,
                "DOM.resolveNode",
                json!({ "backendNodeId": backend_node_id }),
                deadline,
                dialog,
            )
            .map_err(|failure| locate_error(target_desc, failure))?;
            if let Some(object_id) = resolved.pointer("/object/objectId").and_then(Value::as_str)
                && self.node_matches_role_root(
                    target_desc,
                    object_id,
                    root_context.as_ref(),
                    deadline,
                    dialog,
                )?
            {
                matched = true;
                objects.push(object_id.to_string());
            }
        }
        Ok((matched, objects))
    }

    /// Resolves a `role` query's `within` root into its frame-index path and an
    /// `objectId` in that frame's own JavaScript world so the composed
    /// containment check runs in the same context as nodes returned by
    /// `DOM.resolveNode`.
    fn resolve_role_root_context(
        &mut self,
        target_desc: &str,
        root_id: &str,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<Option<(Vec<Value>, String)>, LocateError> {
        let scope = self.scope();
        let connection = self.connection_mut().map_err(LocateError::Step)?;
        let path = page_call_function(
            connection,
            &scope,
            root_id,
            FRAME_PATH_BODY,
            deadline,
            dialog,
        )
        .map_err(|failure| locate_error(target_desc, failure))?;
        let Some(path_array) = path.as_array().cloned() else {
            return Ok(None);
        };
        if path_array.is_empty() {
            return Ok(Some((path_array, root_id.to_string())));
        }
        let described = page_call(
            connection,
            &scope,
            "DOM.describeNode",
            json!({ "objectId": root_id, "depth": 0 }),
            deadline,
            dialog,
        )
        .map_err(|failure| locate_error(target_desc, failure))?;
        let Some(root_backend_id) = described
            .pointer("/node/backendNodeId")
            .and_then(Value::as_i64)
        else {
            return Ok(None);
        };
        let resolved_root = page_call(
            connection,
            &scope,
            "DOM.resolveNode",
            json!({ "backendNodeId": root_backend_id }),
            deadline,
            dialog,
        )
        .map_err(|failure| locate_error(target_desc, failure))?;
        Ok(resolved_root
            .pointer("/object/objectId")
            .and_then(Value::as_str)
            .map(|own_id| (path_array, own_id.to_string())))
    }

    /// Checks that an AX node belongs to the top-level document (when unscoped)
    /// or to the exact frame and composed subtree of `root_context` (when
    /// `within` is set), so a node inside the container's open shadow root
    /// counts as inside it.
    fn node_matches_role_root(
        &mut self,
        target_desc: &str,
        object_id: &str,
        root_context: Option<&(Vec<Value>, String)>,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<bool, LocateError> {
        let scope = self.scope();
        let inside = match root_context {
            Some((expected_path, root_id)) => {
                let connection = self.connection_mut().map_err(LocateError::Step)?;
                let el_path = page_call_function(
                    connection,
                    &scope,
                    object_id,
                    FRAME_PATH_BODY,
                    deadline,
                    dialog,
                )
                .map_err(|failure| locate_error(target_desc, failure))?;
                if el_path.as_array() != Some(expected_path) {
                    return Ok(false);
                }
                let connection = self.connection_mut().map_err(LocateError::Step)?;
                let contains_script = format!(
                    "function (el) {{ {COMPOSED_HELPERS_JS} return Boolean(el) && this !== el && composedContains(this, el); }}"
                );
                page_call_function_with_object(
                    connection,
                    &scope,
                    root_id,
                    object_id,
                    &contains_script,
                    deadline,
                    dialog,
                )
                .map_err(|failure| locate_error(target_desc, failure))?
            }
            None => {
                let connection = self.connection_mut().map_err(LocateError::Step)?;
                page_call_function(
                    connection,
                    &scope,
                    object_id,
                    "function () { return window === window.top && this.ownerDocument === document; }",
                    deadline,
                    dialog,
                )
                .map_err(|failure| locate_error(target_desc, failure))?
            }
        };
        Ok(inside == Value::Bool(true))
    }

    /// Runs one action body on a located element and maps its errors.
    fn run_on(
        &mut self,
        target_desc: &str,
        located: &Located,
        body: &str,
        action: &str,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<Value, StepError> {
        self.call_function_on(target_desc, &located.0, body, action, deadline, dialog)
    }

    /// Runs one action body with a resolved DOM node as `this`.
    fn call_function_on(
        &mut self,
        target_desc: &str,
        object_id: &str,
        body: &str,
        action: &str,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<Value, StepError> {
        self.ensure_current_page_origin_allowed_with_dialog(dialog)?;
        let scope = self.scope();
        let function = format!("function () {{ var el = this; {body} }}");
        let connection = self.connection_mut()?;
        page_call_function(connection, &scope, object_id, &function, deadline, dialog)
            .map_err(|failure| evaluate_error(target_desc, failure, action, deadline))
    }

    /// Sends one page command for a step and maps its errors.
    fn dispatch(
        &mut self,
        target_desc: &str,
        method: &str,
        params: Value,
        action: &str,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<(), StepError> {
        self.ensure_current_page_origin_allowed_with_dialog(dialog)?;
        let scope = self.scope();
        let connection = self.connection_mut()?;
        page_call(connection, &scope, method, params, deadline, dialog)
            .map(|_| ())
            .map_err(|failure| {
                failure.step(
                    &format!("could not {action} {target_desc}"),
                    execution_error,
                )
            })
    }

    /// Reads the CSS viewport size explicit coordinates are measured in.
    fn viewport_size(
        &mut self,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<(u32, u32), StepError> {
        let scope = self.scope();
        let value = page_evaluate(
            self.connection_mut()?,
            &scope,
            "({ width: window.innerWidth, height: window.innerHeight })",
            deadline,
            dialog,
        )
        .map_err(|failure| {
            failure.step("could not read the page viewport", timeout_or_execution)
        })?;
        let width = viewport_dimension(&value, "width");
        let height = viewport_dimension(&value, "height");
        match (width, height) {
            (Some(width), Some(height)) => Ok((width, height)),
            _ => Err(StepError::Environment(
                "the page reported no measurable viewport; wait for the page to finish loading and try again"
                    .to_string(),
            )),
        }
    }

    /// The open connection, or the error a step reports after a close.
    fn connection_mut(&mut self) -> Result<&mut Connection, StepError> {
        self.connection
            .as_mut()
            .ok_or_else(Self::no_connection_error)
    }

    /// The error a step reports once the session's browser is gone.
    fn no_connection_error() -> StepError {
        StepError::Execution(
            "the browser session is already closed; run `browser.open` again".to_string(),
        )
    }

    /// The target and session every page-session wait watches.
    fn scope(&self) -> PageScope {
        PageScope {
            target_id: self.tabs.current().to_string(),
            session_id: self.page.clone(),
        }
    }

    /// Fails fast with `StepError::Environment` when the current owned tab is
    /// already closed or a queued target/session termination event arrived.
    fn ensure_target_ready(&self) -> Result<(), StepError> {
        let Some(connection) = &self.connection else {
            return Err(Self::no_connection_error());
        };
        if !self.tabs.is_current_alive() {
            return Err(StepError::Environment(format!(
                "the browser tab `{}` is already closed; open or switch to an active tab before running another step",
                self.tabs.current()
            )));
        }
        let scope = self.scope();
        if connection.has_queued_matching(|event| scope.is_terminal(event)) {
            return Err(StepError::Environment(format!(
                "the browser target `{}` is no longer active (session or target already detached or destroyed)",
                self.tabs.current()
            )));
        }
        Ok(())
    }

    /// Reads the CSS viewport geometry and 1x scale clip for `model/locate` screenshots.
    fn viewport_capture_clip(
        &mut self,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) -> Result<ViewportClip, StepError> {
        let scope = self.scope();
        let value = page_evaluate(
            self.connection_mut()?,
            &scope,
            r#"({
                width: window.innerWidth,
                height: window.innerHeight,
                pageX: (window.visualViewport && isFinite(window.visualViewport.pageLeft))
                    ? window.visualViewport.pageLeft
                    : (window.scrollX || window.pageXOffset || 0),
                pageY: (window.visualViewport && isFinite(window.visualViewport.pageTop))
                    ? window.visualViewport.pageTop
                    : (window.scrollY || window.pageYOffset || 0),
                dpr: (isFinite(window.devicePixelRatio) && window.devicePixelRatio > 0)
                    ? window.devicePixelRatio
                    : 1
            })"#,
            deadline,
            dialog,
        )
        .map_err(|failure| {
            failure.step("could not read the page viewport", timeout_or_execution)
        })?;
        let (Some(width), Some(height)) = (
            viewport_dimension(&value, "width"),
            viewport_dimension(&value, "height"),
        ) else {
            return Err(StepError::Environment(
                "the page reported no measurable viewport; wait for the page to finish loading and try again"
                    .to_string(),
            ));
        };
        let x = value
            .get("pageX")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let y = value
            .get("pageY")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let dpr = value
            .get("dpr")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(1.0);
        Ok(ViewportClip {
            x,
            y,
            width,
            height,
            scale: 1.0 / dpr,
        })
    }

    /// Covers every editable field, captures a PNG and removes the covers.
    ///
    /// Cleanup runs after a failed capture as well; a browser that has already
    /// gone cannot be cleaned, and then the capture error is the one reported.
    fn capture_masked_png(&mut self, deadline: Deadline) -> Result<Vec<u8>, StepError> {
        self.capture_masked_png_with_options(deadline, false, None, false)
    }

    fn capture_masked_png_full_page(&mut self, deadline: Deadline) -> Result<Vec<u8>, StepError> {
        let scope = self.scope();
        let mut dialog = DialogContext::fail_fast();
        let metrics = page_call(
            self.connection_mut()?,
            &scope,
            "Page.getLayoutMetrics",
            json!({}),
            deadline,
            &mut dialog,
        )
        .map_err(|failure| {
            failure.step(
                "could not read full-page layout metrics for the screenshot",
                timeout_or_environment,
            )
        })?;
        let content = metrics
            .get("cssContentSize")
            .or_else(|| metrics.get("contentSize"))
            .ok_or_else(|| {
                StepError::Environment(
                    "the browser did not return layout metrics for full-page screenshot"
                        .to_string(),
                )
            })?;
        let width = content
            .get("width")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 1.0)
            .map(|v| v.ceil() as u32)
            .unwrap_or(self.width.max(1));
        let height = content
            .get("height")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 1.0)
            .map(|v| v.ceil() as u32)
            .unwrap_or(self.height.max(1));
        let clip = ViewportClip {
            x: 0.0,
            y: 0.0,
            width,
            height,
            scale: 1.0,
        };
        self.capture_masked_png_with_options(deadline, false, Some(clip), true)
    }

    /// Brings a backgrounded tab to the front before `Page.captureScreenshot`.
    ///
    /// In headed Chrome, clicking a `target="_blank"` link triggers `Page.windowOpen`,
    /// which backgrounds the current tab and pauses its compositor so
    /// `Page.captureScreenshot` otherwise stalls until its deadline. Best-effort:
    /// errors are ignored so capture still runs on minimal/mock CDP endpoints.
    fn bring_hidden_tab_to_front(
        &mut self,
        scope: &PageScope,
        mask_result: &Value,
        deadline: Deadline,
        dialog: &mut DialogContext,
    ) {
        if mask_result.get("hidden").and_then(Value::as_bool) != Some(true) {
            return;
        }
        if let Ok(connection) = self.connection_mut() {
            let _ = page_call(
                connection,
                scope,
                "Page.bringToFront",
                json!({}),
                deadline.capped(Duration::from_secs(2)),
                dialog,
            );
        }
    }

    fn capture_masked_png_with_options(
        &mut self,
        deadline: Deadline,
        mask_cross_origin_frames: bool,
        clip: Option<ViewportClip>,
        full_page: bool,
    ) -> Result<Vec<u8>, StepError> {
        let scope = self.scope();
        let mut dialog = DialogContext::fail_fast();
        let mask_script = if mask_cross_origin_frames {
            MASK_INPUTS_AND_CROSS_ORIGIN_FRAMES_SCRIPT.as_str()
        } else if full_page {
            MASK_INPUTS_FULL_PAGE_SCRIPT.as_str()
        } else {
            MASK_INPUTS_SCRIPT.as_str()
        };
        let mask_result = page_evaluate(
            self.connection_mut()?,
            &scope,
            mask_script,
            deadline,
            &mut dialog,
        )
        .map_err(|failure| {
            failure.environment("could not cover the editable fields before the screenshot")
        })?;
        if mask_result.get("ok").and_then(Value::as_bool) != Some(true) {
            let reason = mask_result
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("enclosing frame geometry could not be mapped");
            return Err(StepError::Execution(format!(
                "could not cover editable fields before the screenshot: {reason}"
            )));
        }

        let screenshot_params = match clip {
            Some(clip) => json!({
                "format": "png",
                "clip": {
                    "x": clip.x,
                    "y": clip.y,
                    "width": f64::from(clip.width),
                    "height": f64::from(clip.height),
                    "scale": clip.scale,
                },
                "captureBeyondViewport": full_page,
            }),
            None => json!({ "format": "png" }),
        };
        self.bring_hidden_tab_to_front(&scope, &mask_result, deadline, &mut dialog);
        let captured = page_call(
            self.connection_mut()?,
            &scope,
            "Page.captureScreenshot",
            screenshot_params,
            deadline,
            &mut dialog,
        );
        let cleaned = page_evaluate(
            self.connection_mut()?,
            &scope,
            REMOVE_MASKS_SCRIPT.as_str(),
            Deadline::after(MASK_CLEANUP_TIMEOUT),
            &mut dialog,
        );
        if let Err(failure) = cleaned {
            let mut message =
                failure.describe("could not remove the screenshot covers from the page");
            if let Err(capture_error) = captured {
                message.push_str(&format!(
                    "; the screenshot also failed: {}",
                    capture_error.describe("the screenshot")
                ));
            }
            return Err(StepError::Environment(message));
        }

        let reply = captured.map_err(|failure| {
            let prefix = if failure.is_timeout() {
                format!(
                    "the screenshot did not finish within {} ms",
                    deadline.timeout_ms()
                )
            } else {
                "could not capture the screenshot".to_string()
            };
            failure.step(&prefix, timeout_or_environment)
        })?;
        let data = reply.get("data").and_then(Value::as_str).ok_or_else(|| {
            StepError::Environment(
                "the browser did not return PNG data for the screenshot".to_string(),
            )
        })?;
        decode_base64(data).map_err(|error| {
            StepError::Environment(format!("the screenshot data is invalid: {error}"))
        })
    }

    /// Covers editable fields and cross-origin frames in `#000000`, injects
    /// non-occluding Set-of-Mark badges, captures the viewport PNG, and removes
    /// every injected mask and badge even if capture fails.
    fn capture_masked_som_png(
        &mut self,
        deadline: Deadline,
        clip: ViewportClip,
    ) -> Result<(Vec<u8>, Vec<MaskedSomMark>), StepError> {
        let scope = self.scope();
        let mut dialog = DialogContext::fail_fast();
        let mask_result = page_evaluate(
            self.connection_mut()?,
            &scope,
            MASK_INPUTS_AND_CROSS_ORIGIN_FRAMES_SCRIPT.as_str(),
            deadline,
            &mut dialog,
        )
        .map_err(|failure| {
            failure.environment("could not cover the editable fields before the SoM screenshot")
        })?;
        if mask_result.get("ok").and_then(Value::as_bool) != Some(true) {
            let reason = mask_result
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("enclosing frame geometry could not be mapped");
            return Err(StepError::Execution(format!(
                "could not cover editable fields before the SoM screenshot: {reason}"
            )));
        }

        let som_eval = page_evaluate(
            self.connection_mut()?,
            &scope,
            SOM_ANNOTATE_SCRIPT.as_str(),
            deadline,
            &mut dialog,
        );
        let screenshot_params = json!({
            "format": "png",
            "clip": {
                "x": clip.x,
                "y": clip.y,
                "width": f64::from(clip.width),
                "height": f64::from(clip.height),
                "scale": clip.scale,
            },
            "captureBeyondViewport": false,
        });
        let captured = match &som_eval {
            Ok(_) => {
                self.bring_hidden_tab_to_front(&scope, &mask_result, deadline, &mut dialog);
                Some(page_call(
                    self.connection_mut()?,
                    &scope,
                    "Page.captureScreenshot",
                    screenshot_params,
                    deadline,
                    &mut dialog,
                ))
            }
            Err(_) => None,
        };
        let cleaned = page_evaluate(
            self.connection_mut()?,
            &scope,
            REMOVE_MASKS_SCRIPT.as_str(),
            Deadline::after(MASK_CLEANUP_TIMEOUT),
            &mut dialog,
        );
        if let Err(failure) = cleaned {
            let mut message =
                failure.describe("could not remove the screenshot covers and SoM badges");
            if let Some(Err(capture_error)) = captured {
                message.push_str(&format!(
                    "; the screenshot also failed: {}",
                    capture_error.describe("the screenshot")
                ));
            }
            return Err(StepError::Environment(message));
        }

        let som_val = som_eval.map_err(|failure| {
            failure.environment("could not annotate interactive targets for SoM screenshot")
        })?;
        let marks: Vec<MaskedSomMark> = som_val
            .get("marks")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        let reply = captured
            .ok_or_else(|| {
                StepError::Environment(
                    "SoM screenshot capture did not run after annotation".to_string(),
                )
            })?
            .map_err(|failure| {
                let prefix = if failure.is_timeout() {
                    format!(
                        "the SoM screenshot did not finish within {} ms",
                        deadline.timeout_ms()
                    )
                } else {
                    "could not capture the SoM screenshot".to_string()
                };
                failure.step(&prefix, timeout_or_environment)
            })?;
        let data = reply.get("data").and_then(Value::as_str).ok_or_else(|| {
            StepError::Environment(
                "the browser did not return PNG data for the SoM screenshot".to_string(),
            )
        })?;
        let png = decode_base64(data).map_err(|error| {
            StepError::Environment(format!("the SoM screenshot data is invalid: {error}"))
        })?;
        Ok((png, marks))
    }
}

/// Maximum number of target/session CDP events summarized on a target/session failure.
const MAX_TARGET_DIAGNOSTIC_EVENTS: usize = 5;
/// Maximum number of fresh `about:blank` tabs tried during one `attach` call.
///
/// The tab is fresh (`about:blank`) and no navigation or user script has run in
/// it yet, so closing a stalled/crashed tab and opening a replacement is safe
/// and idempotent inside the existing `LAUNCH_TIMEOUT` budget.
const MAX_ATTACH_ATTEMPTS: usize = 3;
/// Per-attempt budget for `Target.createTarget`, `Target.attachToTarget`, and
/// domain setup (`Page.enable` / `Runtime.enable` / `Network.enable`).
///
/// Healthy targets answer in tens of milliseconds; capping each step at 5 s
/// lets a silent renderer or startup attach hang abort and retry within the 30 s
/// `LAUNCH_TIMEOUT`.
const ATTACH_ENABLE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `attach` waits for `Target.closeTarget` when cleaning up a failed fresh tab.
const ATTACH_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
/// Longest one `Target.getTargets` or `Target.setDiscoverTargets` may take.
///
/// They only list or subscribe; a browser that cannot answer them in this
/// budget is failing, and the wait for a tab must not spend its whole budget
/// on one listing.
const TAB_QUERY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long detaching the previous tab's page session may take.
const TAB_DETACH_TIMEOUT: Duration = Duration::from_secs(1);
/// How many polling rounds pass before `browser.switch_tab` re-reads the
/// browser's target list, so a title that never arrives as an event is still
/// seen.
const TAB_REFRESH_ROUNDS: u32 = 5;

/// Which phase of `attach` failed, used to classify whether target recreation can help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachStep {
    CreateTarget,
    AttachToTarget,
    EnableDomain,
}

/// Whether a failed `attach` attempt failed at the target/session layer or the browser layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachFailureKind {
    /// Target/session failed before domains were enabled while the browser WebSocket stayed open.
    TargetFailed,
    /// Browser-level WebSocket closed/errored or `Target.createTarget` itself failed.
    BrowserFailed,
}

/// Decision after an `attach` attempt fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachRetryDecision {
    Retry,
    GiveUp,
}

/// Outcome of one `attach_once` attempt.
struct AttachAttemptFailure {
    target_id: Option<String>,
    kind: AttachFailureKind,
    message: String,
    target_destroyed: bool,
}

/// Opens one new tab and attaches it as the session's page.
///
/// Creates an isolated incognito CDP BrowserContext via `Target.createBrowserContext`.
fn create_browser_context(
    connection: &mut Connection,
    deadline: Deadline,
) -> Result<String, String> {
    let result = connection
        .call(
            "Target.createBrowserContext",
            json!({}),
            None,
            deadline.capped(ATTACH_ENABLE_TIMEOUT),
        )
        .map_err(|error| format!("could not create an incognito browser context: {error}"))?;
    result
        .get("browserContextId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            "the browser did not return a `browserContextId` for `incognito: true`".to_string()
        })
}

/// Retries up to [`MAX_ATTACH_ATTEMPTS`] times inside `deadline` if a fresh
/// `about:blank` target crashes, detaches, or silently stalls before domain
/// setup completes; never retries once `attach` returns or navigation starts.
#[cfg(test)]
fn attach(connection: &mut Connection, deadline: Deadline) -> Result<(String, String), String> {
    attach_in_context(connection, None, deadline)
}

/// Like [`attach`], optionally targeting an isolated CDP `browserContextId`.
fn attach_in_context(
    connection: &mut Connection,
    browser_context_id: Option<&str>,
    deadline: Deadline,
) -> Result<(String, String), String> {
    attach_with_enable_timeout_in_context(
        connection,
        browser_context_id,
        false,
        deadline,
        ATTACH_ENABLE_TIMEOUT,
    )
}

/// Like [`attach_in_context`], creating the target inside its own top-level
/// window (`newWindow: true`) so concurrent pooled contexts never push each
/// other into background tabs.
fn attach_in_new_window_context(
    connection: &mut Connection,
    browser_context_id: &str,
    deadline: Deadline,
) -> Result<(String, String), String> {
    attach_with_enable_timeout_in_context(
        connection,
        Some(browser_context_id),
        true,
        deadline,
        ATTACH_ENABLE_TIMEOUT,
    )
}

/// Runs bounded target creation and domain setup with a configurable per-attempt
/// domain-enable timeout (used directly by unit tests without sleeping 5 s).
#[cfg(test)]
fn attach_with_enable_timeout(
    connection: &mut Connection,
    deadline: Deadline,
    enable_timeout: Duration,
) -> Result<(String, String), String> {
    attach_with_enable_timeout_in_context(connection, None, false, deadline, enable_timeout)
}

fn attach_with_enable_timeout_in_context(
    connection: &mut Connection,
    browser_context_id: Option<&str>,
    new_window: bool,
    deadline: Deadline,
    enable_timeout: Duration,
) -> Result<(String, String), String> {
    let mut attempt_errors = Vec::with_capacity(MAX_ATTACH_ATTEMPTS);
    for attempt in 1..=MAX_ATTACH_ATTEMPTS {
        match attach_once(
            connection,
            browser_context_id,
            new_window,
            deadline,
            enable_timeout,
        ) {
            Ok(attached) => return Ok(attached),
            Err(failure) => {
                let mut effective_kind = failure.kind;
                let mut attempt_error = failure.message;
                if let Some(target_id) = failure.target_id.as_deref()
                    && !failure.target_destroyed
                    && effective_kind == AttachFailureKind::TargetFailed
                    && !deadline.passed()
                    && attempt < MAX_ATTACH_ATTEMPTS
                {
                    if let Err(close_error) = connection.call(
                        "Target.closeTarget",
                        json!({ "targetId": target_id }),
                        None,
                        deadline.capped(ATTACH_CLOSE_TIMEOUT),
                    ) {
                        match close_error {
                            // The target may have closed itself right after failing.
                            CdpError::Method { message, .. } if message.contains("No target") => {}
                            other => {
                                effective_kind = AttachFailureKind::BrowserFailed;
                                attempt_error = format!(
                                    "{attempt_error}; cleanup failed (`Target.closeTarget` on `{target_id}`): {other}"
                                );
                            }
                        }
                    }
                    let _ = connection.take_messages();
                }
                attempt_errors.push(attempt_error);
                if decide_attach_retry(
                    attempt,
                    MAX_ATTACH_ATTEMPTS,
                    effective_kind,
                    deadline.passed(),
                ) == AttachRetryDecision::GiveUp
                {
                    return Err(format_attempts_error(&attempt_errors));
                }
            }
        }
    }
    Err(format_attempts_error(&attempt_errors))
}

/// Target and session identifiers known at a given point in `attach`.
#[derive(Clone, Copy)]
struct AttachScope<'a> {
    target_id: Option<&'a str>,
    session_id: Option<&'a str>,
}

/// Attempts to launch and attach a fresh browser up to `max_attempts` times
/// inside `deadline`.
///
/// Failures before a browser process reports its debug port (such as a missing
/// binary) fail immediately; post-startup connect/attach failures immediately
/// abort the wedged process and retry while `deadline` has budget left, or stop
/// and report both errors if abort/cleanup itself fails.
fn launch_browser_with_retry<B, C>(
    deadline: Deadline,
    max_attempts: usize,
    mut spawn_browser: impl FnMut(Deadline) -> Result<B, String>,
    mut connect_and_attach: impl FnMut(&B, Deadline) -> Result<C, String>,
    mut abort_browser: impl FnMut(B) -> Result<(), String>,
) -> Result<(B, C), String>
where
    C: Sized,
{
    let mut errors = Vec::with_capacity(max_attempts);
    for attempt in 1..=max_attempts {
        let browser = spawn_browser(deadline)?;
        match connect_and_attach(&browser, deadline) {
            Ok(attached) => return Ok((browser, attached)),
            Err(error) => {
                if let Err(cleanup_error) = abort_browser(browser) {
                    errors.push(format!("{error}; browser cleanup failed: {cleanup_error}"));
                    break;
                }
                errors.push(error);
                if attempt >= max_attempts || deadline.passed() {
                    break;
                }
            }
        }
    }
    if errors.len() == 1 {
        return Err(errors.pop().unwrap_or_default());
    }
    let summary = errors
        .into_iter()
        .enumerate()
        .map(|(index, error)| format!("launch attempt {}: {error}", index + 1))
        .collect::<Vec<_>>()
        .join("; ");
    Err(format!(
        "could not attach to a freshly started browser: {summary}"
    ))
}

/// Attempts once to create a fresh `about:blank` target, attach to it, and
/// enable `Page`, `Runtime`, and `Network`.
fn attach_once(
    connection: &mut Connection,
    browser_context_id: Option<&str>,
    new_window: bool,
    deadline: Deadline,
    enable_timeout: Duration,
) -> Result<(String, String), AttachAttemptFailure> {
    let mut create_params = json!({ "url": "about:blank" });
    if let Some(bc_id) = browser_context_id {
        create_params["browserContextId"] = json!(bc_id);
    }
    if new_window {
        create_params["newWindow"] = json!(true);
    }
    let target = attach_call(
        connection,
        AttachStep::CreateTarget,
        "could not open a page in the browser",
        "Target.createTarget",
        create_params,
        AttachScope {
            target_id: None,
            session_id: None,
        },
        deadline.capped(enable_timeout),
    )?;
    let target_id = target
        .get("targetId")
        .and_then(Value::as_str)
        .ok_or_else(|| AttachAttemptFailure {
            target_id: None,
            kind: AttachFailureKind::BrowserFailed,
            message: "the browser did not return a target id".to_string(),
            target_destroyed: false,
        })?
        .to_string();
    let page = attach_existing_target(
        connection,
        &target_id,
        "could not attach to the page the browser opened",
        deadline,
        enable_timeout,
    )?;
    Ok((page, target_id))
}

/// Attaches `target_id` and enables the domains every page step needs.
///
/// `action` starts the messages of a failed attach, so the error names what the
/// step was doing.
fn attach_existing_target(
    connection: &mut Connection,
    target_id: &str,
    action: &str,
    deadline: Deadline,
    enable_timeout: Duration,
) -> Result<String, AttachAttemptFailure> {
    let attached = attach_call(
        connection,
        AttachStep::AttachToTarget,
        action,
        "Target.attachToTarget",
        json!({ "targetId": target_id, "flatten": true }),
        AttachScope {
            target_id: Some(target_id),
            session_id: None,
        },
        deadline.capped(enable_timeout),
    )?;
    let page = attached
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| AttachAttemptFailure {
            target_id: Some(target_id.to_string()),
            kind: AttachFailureKind::TargetFailed,
            message: "the browser did not return a page session id".to_string(),
            target_destroyed: false,
        })?
        .to_string();
    let domain_deadline = deadline.capped(enable_timeout);
    let page_scope = AttachScope {
        target_id: Some(target_id),
        session_id: Some(&page),
    };
    attach_call(
        connection,
        AttachStep::EnableDomain,
        "could not enable page events",
        "Page.enable",
        json!({}),
        page_scope,
        domain_deadline,
    )?;
    attach_call(
        connection,
        AttachStep::EnableDomain,
        "could not enable page scripts",
        "Runtime.enable",
        json!({}),
        page_scope,
        domain_deadline,
    )?;
    // The first navigation may start right after this call, so the network
    // domain is enabled before the page can issue a request; an observer
    // enabled later would miss the document request.
    attach_call(
        connection,
        AttachStep::EnableDomain,
        "could not enable network events",
        "Network.enable",
        json!({}),
        page_scope,
        domain_deadline,
    )?;
    Ok(page)
}

/// Runs one CDP command while watching for terminal target/session events.
///
/// On failure, drains any burst sibling events after an abort and returns the
/// raw [`CdpError`] together with all queued messages for diagnostic formatting.
fn call_watching_target(
    connection: &mut Connection,
    method: &str,
    params: Value,
    target_id: Option<&str>,
    session_id: Option<&str>,
    deadline: Deadline,
) -> Result<Value, (CdpError, Vec<Value>)> {
    connection
        .call_until(method, params, session_id, deadline, |event| {
            is_terminal_target_event(event, target_id, session_id)
        })
        .map_err(|error| {
            let events = watched_failure(connection, &error);
            (error, events)
        })
}

/// The events that explain a failed wait, drained from the queue.
///
/// A crash is usually followed by sibling events, so an abort first reads the
/// burst already on the socket before the queue is taken.
fn watched_failure(connection: &mut Connection, error: &CdpError) -> Vec<Value> {
    if matches!(error, CdpError::Aborted { .. }) {
        let _ = connection.poll_messages();
    }
    connection.take_messages()
}

/// The page's target and session: the pair whose death ends a page-session wait.
#[derive(Clone)]
struct PageScope {
    /// The tab this session drives.
    target_id: String,
    /// The CDP session attached to that tab.
    session_id: String,
}

impl PageScope {
    /// Whether `event` proves this page's target or session ended.
    fn is_terminal(&self, event: &Value) -> bool {
        is_terminal_target_event(event, Some(&self.target_id), Some(&self.session_id))
    }

    /// Pairs a CDP failure of this page with the events that explain it.
    ///
    /// Only an abort or a timeout can name events; any other failure keeps its
    /// own message, so the queue is left alone for the network observer.
    fn failure(&self, connection: &mut Connection, error: CdpError) -> PageFailure {
        let events = if matches!(error, CdpError::Aborted { .. } | CdpError::Timeout { .. }) {
            watched_failure(connection, &error)
        } else {
            Vec::new()
        };
        PageFailure(Box::new(PageFailureDetail {
            error,
            events,
            scope: self.clone(),
        }))
    }
}

/// Boxed payload for [`PageFailure`] so `Result<_, PageFailure>` stays pointer-sized.
struct PageFailureDetail {
    /// The CDP failure that ended the wait.
    error: CdpError,
    /// The events received while waiting, when the failure can name them.
    events: Vec<Value>,
    /// The target and session the wait watched.
    scope: PageScope,
}

/// One failed CDP wait on the page session.
struct PageFailure(Box<PageFailureDetail>);

impl PageFailure {
    /// The underlying CDP error that ended the wait.
    pub(super) fn error(&self) -> &CdpError {
        &self.0.error
    }

    /// Whether a terminal target/session event, dead socket, or dead-target CDP
    /// error ended the wait.
    pub(super) fn is_death(&self) -> bool {
        match &self.0.error {
            CdpError::Aborted { .. } | CdpError::Transport(_) => true,
            CdpError::Method { message, .. } => is_target_death_method_message(message),
            _ => false,
        }
    }

    /// Whether the deadline passed before an answer arrived.
    fn is_timeout(&self) -> bool {
        matches!(self.0.error, CdpError::Timeout { .. })
    }

    /// The failure text: `prefix`, the CDP error, and what the watch saw.
    fn describe(&self, prefix: &str) -> String {
        format_target_error(
            prefix,
            &self.0.error,
            Some(&self.0.scope.target_id),
            Some(&self.0.scope.session_id),
            &self.0.events,
        )
    }

    /// The step error for this failure, keeping `kind` unless the page died
    /// or an unhandled JavaScript dialog opened.
    ///
    /// A page death is always an environment error, so the step exits with 4.
    /// An unhandled dialog is always an execution error, so the step exits with 1.
    fn step(self, prefix: &str, kind: fn(&CdpError) -> StepErrorKind) -> StepError {
        if let CdpError::Dialog(opened) = &self.0.error {
            return StepError::Execution(format_dialog_error(prefix, opened));
        }
        let message = self.describe(prefix);
        if self.is_death() {
            return StepError::Environment(message);
        }
        kind(&self.0.error).into_step(message)
    }

    /// The step error for a failure the page caused: always an environment error,
    /// except an unhandled JavaScript dialog which is an execution error.
    pub(super) fn environment(self, prefix: &str) -> StepError {
        if let CdpError::Dialog(opened) = &self.0.error {
            return StepError::Execution(format_dialog_error(prefix, opened));
        }
        StepError::Environment(self.describe(prefix))
    }
}

/// Whether a CDP protocol error message proves the page target or CDP session is gone.
fn is_target_death_method_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("session with given id not found")
        || lower.contains("no target with given id")
        || lower.contains("target closed")
        || lower.contains("target has been closed")
        || lower.contains("target crashed")
        || lower.contains("not attached to an active page")
}

/// Formats an unhandled JavaScript dialog failure with type, message, and guidance.
fn format_dialog_error(prefix: &str, dialog: &OpenedDialog) -> String {
    let detail = if dialog.message.is_empty() {
        format!(
            "unexpected JavaScript `{}` dialog opened (empty message)",
            dialog.dialog_type
        )
    } else {
        format!(
            "unexpected JavaScript `{}` dialog opened: {}",
            dialog.dialog_type, dialog.message
        )
    };
    format!("{prefix}: {detail}; add `dialog: \"accept\"` or `dialog: \"dismiss\"` to handle it")
}

/// The step error a page-wait failure reports unless the page died.
#[derive(Clone, Copy)]
enum StepErrorKind {
    /// The environment failed (exit 4).
    Environment,
    /// The step ran out of time (exit 5).
    Timeout,
    /// The step ran but could not finish its work (exit 1).
    Execution,
}

impl StepErrorKind {
    /// Wraps `message` in the step error of this kind.
    fn into_step(self, message: String) -> StepError {
        match self {
            Self::Environment => StepError::Environment(message),
            Self::Timeout => StepError::Timeout(message),
            Self::Execution => StepError::Execution(message),
        }
    }
}

/// Reports a timeout as a timeout and anything else as an environment error.
fn timeout_or_environment(error: &CdpError) -> StepErrorKind {
    if matches!(error, CdpError::Timeout { .. }) {
        StepErrorKind::Timeout
    } else {
        StepErrorKind::Environment
    }
}

/// Reports a timeout as a timeout and anything else as an execution error.
fn timeout_or_execution(error: &CdpError) -> StepErrorKind {
    if matches!(error, CdpError::Timeout { .. }) {
        StepErrorKind::Timeout
    } else {
        StepErrorKind::Execution
    }
}

/// Reports every failure as an execution error.
fn execution_error(_: &CdpError) -> StepErrorKind {
    StepErrorKind::Execution
}

/// Runs one CDP command on the page session, watching for terminal events and dialogs.
///
/// This is the only path a step uses to reach the page. `Target.*` and
/// `Browser.*` run on the browser itself, and `close` deliberately bypasses the
/// watch so a tab that already died still closes.
fn page_call(
    connection: &mut Connection,
    scope: &PageScope,
    method: &str,
    params: Value,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, PageFailure> {
    let watch = dialog.watch(&scope.session_id);
    connection
        .call_until_with_dialog(
            method,
            params,
            Some(&scope.session_id),
            deadline,
            |event| scope.is_terminal(event),
            Some(watch),
        )
        .map_err(|error| scope.failure(connection, error))
}

/// Sends one browser-domain CDP command (`Browser.*`) while still watching for
/// terminal target/session events and unhandled JavaScript dialogs on `scope`.
fn browser_call(
    connection: &mut Connection,
    scope: &PageScope,
    method: &str,
    params: Value,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, PageFailure> {
    let watch = dialog.watch(&scope.session_id);
    connection
        .call_until_with_dialog(
            method,
            params,
            None,
            deadline,
            |event| scope.is_terminal(event),
            Some(watch),
        )
        .map_err(|error| scope.failure(connection, error))
}

/// Evaluates one expression on the page session.
fn page_evaluate(
    connection: &mut Connection,
    scope: &PageScope,
    expression: &str,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, PageFailure> {
    let watch = dialog.watch(&scope.session_id);
    connection
        .evaluate(
            &scope.session_id,
            expression,
            deadline,
            |event| scope.is_terminal(event),
            Some(watch),
        )
        .map_err(|error| scope.failure(connection, error))
}

/// Evaluates one async expression on the page session (`awaitPromise: true`).
fn page_evaluate_async(
    connection: &mut Connection,
    scope: &PageScope,
    expression: &str,
    user_gesture: bool,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, PageFailure> {
    let watch = dialog.watch(&scope.session_id);
    connection
        .evaluate_async(
            &scope.session_id,
            expression,
            user_gesture,
            deadline,
            |event| scope.is_terminal(event),
            Some(watch),
        )
        .map_err(|error| scope.failure(connection, error))
}

/// Evaluates one expression on the page session, returning an object handle or a value.
fn page_evaluate_remote(
    connection: &mut Connection,
    scope: &PageScope,
    expression: &str,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<RemoteResult, PageFailure> {
    let watch = dialog.watch(&scope.session_id);
    connection
        .evaluate_remote(
            &scope.session_id,
            expression,
            deadline,
            |event| scope.is_terminal(event),
            Some(watch),
        )
        .map_err(|error| scope.failure(connection, error))
}

/// Calls one function with a DOM node as `this` on the page session.
fn page_call_function(
    connection: &mut Connection,
    scope: &PageScope,
    object_id: &str,
    function: &str,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, PageFailure> {
    let watch = dialog.watch(&scope.session_id);
    connection
        .call_function(
            &scope.session_id,
            object_id,
            function,
            deadline,
            |event| scope.is_terminal(event),
            Some(watch),
        )
        .map_err(|error| scope.failure(connection, error))
}

/// Calls one function with a DOM node as `this`, returning an object handle or a value.
fn page_call_function_remote(
    connection: &mut Connection,
    scope: &PageScope,
    object_id: &str,
    function: &str,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<RemoteResult, PageFailure> {
    let watch = dialog.watch(&scope.session_id);
    connection
        .call_function_remote(
            &scope.session_id,
            object_id,
            function,
            deadline,
            |event| scope.is_terminal(event),
            Some(watch),
        )
        .map_err(|error| scope.failure(connection, error))
}

/// Calls one function with a DOM node as `this` and one object argument.
fn page_call_function_with_object(
    connection: &mut Connection,
    scope: &PageScope,
    object_id: &str,
    arg_object_id: &str,
    function: &str,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, PageFailure> {
    let watch = dialog.watch(&scope.session_id);
    connection
        .call_function_with_object(
            &scope.session_id,
            (object_id, arg_object_id),
            function,
            deadline,
            |event| scope.is_terminal(event),
            Some(watch),
        )
        .map_err(|error| scope.failure(connection, error))
}

/// Waits for one page event, watching for terminal target/session events and dialogs.
fn page_wait_for_event(
    connection: &mut Connection,
    scope: &PageScope,
    method: &str,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, PageFailure> {
    let watch = dialog.watch(&scope.session_id);
    connection
        .wait_for_event_with_dialog(
            method,
            deadline,
            |event| scope.is_terminal(event),
            Some(watch),
        )
        .map_err(|error| scope.failure(connection, error))
}

/// Runs one CDP command during session creation, aborting early on terminal
/// target/session events and enriching any failure with diagnostics.
fn attach_call(
    connection: &mut Connection,
    step: AttachStep,
    action: &str,
    method: &str,
    params: Value,
    scope: AttachScope<'_>,
    deadline: Deadline,
) -> Result<Value, AttachAttemptFailure> {
    let outcome = match step {
        AttachStep::CreateTarget => connection
            .call(method, params, scope.session_id, deadline)
            .map_err(|error| (error, connection.take_messages())),
        AttachStep::AttachToTarget | AttachStep::EnableDomain => call_watching_target(
            connection,
            method,
            params,
            scope.target_id,
            scope.session_id,
            deadline,
        ),
    };
    outcome.map_err(|(error, events)| {
        let target_destroyed = events.iter().any(|event| {
            event_matches_target(event, scope.target_id, scope.session_id)
                && event.get("method").and_then(Value::as_str) == Some("Target.targetDestroyed")
        });
        AttachAttemptFailure {
            target_id: scope.target_id.map(str::to_string),
            kind: classify_attach_failure(step, &error),
            message: format_target_error(
                action,
                &error,
                scope.target_id,
                scope.session_id,
                &events,
            ),
            target_destroyed,
        }
    })
}

/// Classifies whether an `attach` error warrants recreating the target or giving up.
fn classify_attach_failure(step: AttachStep, error: &CdpError) -> AttachFailureKind {
    match step {
        AttachStep::CreateTarget => AttachFailureKind::BrowserFailed,
        AttachStep::AttachToTarget => match error {
            CdpError::Timeout { .. } | CdpError::Aborted { .. } | CdpError::Dialog(_) => {
                AttachFailureKind::TargetFailed
            }
            CdpError::Method { message, .. } if message.contains("No target") => {
                AttachFailureKind::TargetFailed
            }
            CdpError::Method { .. } | CdpError::Script(_) | CdpError::Transport(_) => {
                AttachFailureKind::BrowserFailed
            }
        },
        AttachStep::EnableDomain => match error {
            CdpError::Timeout { .. }
            | CdpError::Aborted { .. }
            | CdpError::Dialog(_)
            | CdpError::Method { .. } => AttachFailureKind::TargetFailed,
            CdpError::Script(_) | CdpError::Transport(_) => AttachFailureKind::BrowserFailed,
        },
    }
}

/// Decides whether `attach` should close the failed target and create a fresh one.
fn decide_attach_retry(
    attempt: usize,
    max_attempts: usize,
    failure_kind: AttachFailureKind,
    deadline_passed: bool,
) -> AttachRetryDecision {
    if failure_kind == AttachFailureKind::TargetFailed && attempt < max_attempts && !deadline_passed
    {
        AttachRetryDecision::Retry
    } else {
        AttachRetryDecision::GiveUp
    }
}

/// Formats one or more failed `attach` attempts into a single error message.
fn format_attempts_error(attempt_errors: &[String]) -> String {
    match attempt_errors {
        [] => "could not attach to a page in the browser".to_string(),
        [single] => single.clone(),
        many => many
            .iter()
            .enumerate()
            .map(|(index, message)| format!("attempt {}: {message}", index + 1))
            .collect::<Vec<_>>()
            .join("; "),
    }
}

/// Reports whether an event proves that the target or session has crashed or detached.
fn is_terminal_target_event(
    event: &Value,
    target_id: Option<&str>,
    session_id: Option<&str>,
) -> bool {
    if !event_matches_target(event, target_id, session_id) {
        return false;
    }
    matches!(
        event.get("method").and_then(Value::as_str),
        Some(
            "Target.targetCrashed"
                | "Inspector.targetCrashed"
                | "Target.detachedFromTarget"
                | "Inspector.detached"
                | "Target.targetDestroyed"
        )
    )
}

/// Formats a target/session CDP error with any diagnostic events received
/// for the target or session while waiting.
fn format_target_error(
    action: &str,
    error: &CdpError,
    target_id: Option<&str>,
    session_id: Option<&str>,
    events: &[Value],
) -> String {
    let mut matched = Vec::new();
    for event in events {
        if !event_matches_target(event, target_id, session_id) {
            continue;
        }
        if let Some(summary) = summarize_target_event(event)
            && !matched.contains(&summary)
        {
            matched.push(summary);
        }
    }

    if matched.is_empty() {
        return match error {
            CdpError::Timeout { .. } => format!(
                "{action}: {error}; browser never answered (no CDP events received for this target or session)"
            ),
            _ => format!("{action}: {error}"),
        };
    }

    let shown: Vec<&str> = matched
        .iter()
        .take(MAX_TARGET_DIAGNOSTIC_EVENTS)
        .map(String::as_str)
        .collect();
    let extra = matched.len().saturating_sub(MAX_TARGET_DIAGNOSTIC_EVENTS);
    let summary = if extra > 0 {
        format!("{}, +{extra} more", shown.join(", "))
    } else {
        shown.join(", ")
    };
    format!("{action}: {error}; browser events: {summary}")
}

/// Reports whether a queued CDP message is an event belonging to `target_id` or `session_id`.
fn event_matches_target(event: &Value, target_id: Option<&str>, session_id: Option<&str>) -> bool {
    if event.get("method").and_then(Value::as_str).is_none() {
        return false;
    }
    if let Some(sid) = session_id
        && (event.get("sessionId").and_then(Value::as_str) == Some(sid)
            || event.pointer("/params/sessionId").and_then(Value::as_str) == Some(sid))
    {
        return true;
    }
    if let Some(tid) = target_id
        && (event.pointer("/params/targetId").and_then(Value::as_str) == Some(tid)
            || event
                .pointer("/params/targetInfo/targetId")
                .and_then(Value::as_str)
                == Some(tid))
    {
        return true;
    }
    false
}

/// Formats one CDP event into a short human-readable diagnostic label.
fn summarize_target_event(event: &Value) -> Option<String> {
    let method = event.get("method").and_then(Value::as_str)?;
    let params = event.get("params");
    match method {
        "Target.targetCrashed" => {
            let status = params
                .and_then(|value| value.get("status"))
                .and_then(Value::as_str);
            let error_code = params
                .and_then(|value| value.get("errorCode"))
                .and_then(Value::as_i64);
            match (status, error_code) {
                (Some(status), Some(code)) => Some(format!(
                    "target crashed ({method}: status={status}, errorCode={code})"
                )),
                (Some(status), None) => Some(format!("target crashed ({method}: status={status})")),
                (None, Some(code)) => Some(format!("target crashed ({method}: errorCode={code})")),
                (None, None) => Some(format!("target crashed ({method})")),
            }
        }
        "Inspector.targetCrashed" => Some(format!("target crashed ({method})")),
        "Target.detachedFromTarget" => Some(format!("target detached ({method})")),
        "Inspector.detached" => {
            let reason = params
                .and_then(|value| value.get("reason"))
                .and_then(Value::as_str);
            match reason {
                Some(reason) if !reason.is_empty() => {
                    Some(format!("target detached ({method}: {reason})"))
                }
                _ => Some(format!("target detached ({method})")),
            }
        }
        "Target.targetDestroyed" => Some(format!("target destroyed ({method})")),
        _ => Some(method.to_string()),
    }
}

/// An actionable target with its verified viewport click coordinates.
struct ActionableTarget {
    located: Located,
    x: f64,
    y: f64,
    rect: Option<ElementRect>,
    viewport: Option<(u32, u32)>,
}

fn bounds_from_actionable(target: &ActionableTarget, fallback_vp: (u32, u32)) -> Value {
    let (x, y, width, height) = match target.rect {
        Some(rect) => (rect.x, rect.y, rect.width.max(0.0), rect.height.max(0.0)),
        None => (target.x, target.y, 0.0, 0.0),
    };
    let (vw, vh) = target.viewport.unwrap_or(fallback_vp);
    let mut obj = json!({
        "x": coordinate_number(x),
        "y": coordinate_number(y),
        "width": coordinate_number(width),
        "height": coordinate_number(height),
        "point": {
            "x": coordinate_number(target.x),
            "y": coordinate_number(target.y),
        },
    });
    if vw > 0 && vh > 0 {
        obj["viewport"] = json!({ "width": vw, "height": vh });
    }
    obj
}

fn bounds_from_point(x: f64, y: f64, width: u32, height: u32) -> Value {
    let mut obj = json!({
        "x": coordinate_number(x),
        "y": coordinate_number(y),
        "width": 0,
        "height": 0,
        "point": {
            "x": coordinate_number(x),
            "y": coordinate_number(y),
        },
    });
    if width > 0 && height > 0 {
        obj["viewport"] = json!({ "width": width, "height": height });
    }
    obj
}

/// Outcome of one resolution poll for an [`ElementTarget`].
enum ResolvePoll {
    /// A single element (or the `nth`-indexed element) resolved to a DOM `objectId`.
    Found(String),
    /// The target (or one of its `within` containers) is not ready yet.
    Pending {
        target_desc: String,
        reason: PendingReason,
    },
}

/// Why one poll did not yield an actionable element yet.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingReason {
    Missing,
    Hidden,
    FrameLoading,
    OutOfRange { index: usize, count: usize },
    Disabled,
    Unstable,
    Occluded(Option<CandidateInfo>),
}

/// Outcome of evaluating one actionability snapshot against the prior poll's geometry.
#[derive(Debug, PartialEq)]
enum ActionablePoll {
    Ready(f64, f64),
    Pending(PendingReason),
    UnmappableTransform(String),
    NativeSelectOption,
}

/// Evaluates one actionability snapshot against the prior poll's geometry.
fn evaluate_actionable_inspect(
    previous_rect: &mut Option<ElementRect>,
    inspect: ActionableInspect,
) -> ActionablePoll {
    match inspect {
        ActionableInspect::NotVisible => {
            *previous_rect = None;
            ActionablePoll::Pending(PendingReason::Hidden)
        }
        ActionableInspect::NativeSelectOption => {
            *previous_rect = None;
            ActionablePoll::NativeSelectOption
        }
        ActionableInspect::Disabled => {
            *previous_rect = None;
            ActionablePoll::Pending(PendingReason::Disabled)
        }
        ActionableInspect::UnmappableTransform { reason } => {
            *previous_rect = None;
            ActionablePoll::UnmappableTransform(reason)
        }
        ActionableInspect::ReadyCandidate {
            rect,
            x,
            y,
            hit_ok,
            blocker,
        } => {
            let stable = previous_rect.is_some_and(|prev| prev.same_geometry(rect));
            *previous_rect = Some(rect);
            if !hit_ok {
                return ActionablePoll::Pending(PendingReason::Occluded(blocker));
            }
            if !stable {
                return ActionablePoll::Pending(PendingReason::Unstable);
            }
            ActionablePoll::Ready(x, y)
        }
    }
}

/// Failure during one non-blocking resolution pass.
enum LocateError {
    Timeout,
    Step(StepError),
}

/// Maps a pending resolution reason at deadline expiry into a step error.
fn pending_timeout_error(
    target_desc: &str,
    reason: PendingReason,
    deadline: Deadline,
) -> StepError {
    let ms = deadline.timeout_ms();
    match reason {
        PendingReason::Missing => StepError::Execution(format!(
            "could not find {target_desc} within {ms} ms; check the page and the locator"
        )),
        PendingReason::Hidden => StepError::Execution(format!(
            "{target_desc} was found but not visible within {ms} ms; check the page and the locator"
        )),
        PendingReason::FrameLoading => StepError::Execution(format!(
            "frame {target_desc} did not finish loading within {ms} ms"
        )),
        PendingReason::OutOfRange { index, count } => {
            let noun = if count == 1 { "element" } else { "elements" };
            StepError::Execution(format!(
                "could not find {target_desc} within {ms} ms: `nth` index {index} is out of range for {count} matched {noun}"
            ))
        }
        PendingReason::Disabled => StepError::Execution(format!(
            "{target_desc} remained disabled (`disabled` or `aria-disabled=\"true\"`) within {ms} ms"
        )),
        PendingReason::Unstable => StepError::Execution(format!(
            "{target_desc} position or size was not stable across consecutive polls within {ms} ms"
        )),
        PendingReason::Occluded(Some(blocker)) => StepError::Execution(format!(
            "{target_desc} was occluded by {} at its click point within {ms} ms",
            blocker.format_label()
        )),
        PendingReason::Occluded(None) => StepError::Execution(format!(
            "{target_desc} was not hit-testable (`elementFromPoint` returned nothing) within {ms} ms"
        )),
    }
}

/// The sentence a terminal lookup failure adds when the page holds a closed
/// shadow root, which no page script can look into.
const CLOSED_SHADOW_ROOT_HINT: &str = "; the page contains a closed shadow root, which `da` cannot pierce: open it with `attachShadow({ mode: 'open' })` or select its host";

/// How long proving a closed shadow root may take on a terminal failure path.
const CLOSED_SHADOW_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Whether a `DOM.getDocument` node tree holds a closed shadow root.
///
/// `pierce: true` reports every shadow root of a host under `shadowRoots` with
/// its `shadowRootType`, which is the only way to see a closed root: JavaScript
/// reports `element.shadowRoot === null` for it.
fn nodes_include_closed_shadow_root(node: &Value) -> bool {
    if node.get("shadowRootType").and_then(Value::as_str) == Some("closed") {
        return true;
    }
    if ["shadowRoots", "children"]
        .iter()
        .filter_map(|key| node.get(*key).and_then(Value::as_array))
        .flatten()
        .any(nodes_include_closed_shadow_root)
    {
        return true;
    }
    ["contentDocument", "templateContent"]
        .iter()
        .filter_map(|key| node.get(*key))
        .any(nodes_include_closed_shadow_root)
}

/// Builds a step failure that names the target and what was attempted.
fn action_error(target_desc: &str, action: &str, error: impl std::fmt::Display) -> StepError {
    StepError::Execution(format!("could not {action} {target_desc}: {error}"))
}

/// Maps a failure while looking for an element into a poll-time error.
fn locate_error(target_desc: &str, failure: PageFailure) -> LocateError {
    if failure.is_timeout() {
        return LocateError::Timeout;
    }
    if let CdpError::Script(message) = failure.error() {
        return LocateError::Step(StepError::Execution(format!(
            "could not use {target_desc}: {message}"
        )));
    }
    LocateError::Step(failure.environment(&format!(
        "the browser failed while waiting for {target_desc}"
    )))
}

/// Maps a failed page action inside a poll loop into a poll-time error.
fn action_poll_error(target_desc: &str, action: &str, failure: PageFailure) -> LocateError {
    if failure.is_timeout() {
        return LocateError::Timeout;
    }
    LocateError::Step(failure.step(
        &format!("could not {action} {target_desc}"),
        execution_error,
    ))
}

/// Maps a failure of one element action to the error class a step uses.
///
/// A timeout keeps the message this step reported before the watch existed and
/// gains the watch note from [`PageFailure::describe`].
fn evaluate_error(
    target_desc: &str,
    failure: PageFailure,
    action: &str,
    deadline: Deadline,
) -> StepError {
    let prefix = if failure.is_timeout() {
        format!(
            "could not {action} {target_desc} within {} ms",
            deadline.timeout_ms()
        )
    } else {
        format!("could not {action} {target_desc}")
    };
    failure.step(&prefix, timeout_or_execution)
}

/// Waits for the loaded document, skipping an event that belongs to the page
/// the session started on.
fn wait_for_load(
    connection: &mut Connection,
    scope: &PageScope,
    url: &str,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(), StepError> {
    loop {
        if let Err(failure) =
            page_wait_for_event(connection, scope, "Page.loadEventFired", deadline, dialog)
        {
            let prefix = if failure.is_timeout() {
                format!(
                    "the page `{url}` did not finish loading within {} ms",
                    deadline.timeout_ms()
                )
            } else {
                format!("the browser failed while loading `{url}`")
            };
            return Err(failure.step(&prefix, timeout_or_environment));
        }
        let current = page_evaluate(connection, scope, "location.href", deadline, dialog)
            .map_err(|failure| load_error(failure, url, "read the URL of", deadline))?;
        let ready = page_evaluate(connection, scope, "document.readyState", deadline, dialog)
            .map_err(|failure| load_error(failure, url, "read the state of", deadline))?;
        if (url == "about:blank" || current.as_str() != Some("about:blank"))
            && ready.as_str() == Some("complete")
        {
            return Ok(());
        }
    }
}

/// Maps a failed read after navigation to the error class the step reports.
///
/// A timeout keeps the message this step reported before the watch existed and
/// gains the watch note from [`PageFailure::describe`].
fn load_error(failure: PageFailure, url: &str, action: &str, deadline: Deadline) -> StepError {
    let prefix = if failure.is_timeout() {
        format!(
            "the page `{url}` did not finish loading within {} ms",
            deadline.timeout_ms()
        )
    } else {
        format!("could not {action} `{url}`")
    };
    failure.step(&prefix, timeout_or_environment)
}

const BROWSER_POOL_HANDLE_SCHEMA: &str = "browser-pool/v1";

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct DetachedBrowserPoolHandle {
    schema: String,
    active_context: String,
    #[serde(default)]
    creation_order: Vec<String>,
    #[serde(default)]
    active_order: Vec<String>,
    contexts: BTreeMap<String, DetachedBrowserHandle>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct DetachedBrowserHandle {
    mode: String,
    websocket_url: String,
    target_id: String,
    port: u16,
    pid: Option<u32>,
    profile: Option<String>,
    #[serde(default)]
    profile_name: Option<String>,
    #[serde(default)]
    incognito: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    browser_context_id: Option<String>,
    headless: bool,
    width: u32,
    height: u32,
    connect: Option<String>,
    testid_attribute: String,
    #[serde(default)]
    refs: snapshot::RefStore,
    #[serde(default)]
    pending_local_storage_scripts: Vec<(String, String)>,
    /// Every tab this case owns, in creation order; the first entry is the tab
    /// `browser.open` opened. A handle written before tabs were tracked lists
    /// only `target_id`.
    #[serde(default)]
    tabs: Vec<String>,
    /// Origins granted clipboard permissions in this session, re-applied across `da session` reattach.
    #[serde(default)]
    clipboard_origins: Vec<String>,
    /// Canonical origin allowlist persisted across detached `da session` commands.
    #[serde(default)]
    allowed_origins: Vec<String>,
    /// Emulation settings persisted across detached `da session` commands.
    #[serde(default)]
    emulation: EmulationConfig,
    /// Declarative CDP `Fetch` mock rules persisted across detached `da session` commands.
    #[serde(default)]
    mock_rules: Vec<mock::FetchMockRule>,
}

/// The tabs a handle lists, as one entry per owned target.
///
/// The current target must be one of them: a handle that names it out of the
/// set would detach a session whose tab teardown never closes.
fn managed_tabs(parsed: &DetachedBrowserHandle) -> Result<Vec<&str>, String> {
    if parsed.tabs.is_empty() {
        return Ok(vec![parsed.target_id.as_str()]);
    }
    if parsed.tabs.len() > tabs::MAX_TABS {
        return Err(format!(
            "browser session handle lists {} tabs; at most {} are managed",
            parsed.tabs.len(),
            tabs::MAX_TABS
        ));
    }
    for target_id in &parsed.tabs {
        if target_id.trim().is_empty() {
            return Err("browser session handle has an empty `tabs` entry".to_string());
        }
    }
    if !parsed.tabs.iter().any(|id| id == &parsed.target_id) {
        return Err(
            "browser session handle `target_id` is not one of its managed `tabs`".to_string(),
        );
    }
    Ok(parsed.tabs.iter().map(String::as_str).collect())
}

#[derive(Debug, PartialEq, Eq)]
enum ValidatedHandle<'a> {
    Launched {
        pid: u32,
        profile: &'a Path,
        profile_name: Option<&'a str>,
        port: u16,
        websocket_url: &'a str,
        target_id: &'a str,
    },
    Connected {
        port: u16,
        websocket_url: &'a str,
        /// Every tab the case owns, so teardown closes exactly those.
        target_ids: Vec<&'a str>,
        /// Optional CDP incognito BrowserContext ID to dispose after closing tabs.
        browser_context_id: Option<&'a str>,
    },
    Pooled {
        port: u16,
        websocket_url: &'a str,
        /// Every tab the case owns inside its isolated pooled BrowserContext.
        target_ids: Vec<&'a str>,
        /// Required CDP BrowserContext ID to dispose after closing tabs.
        browser_context_id: &'a str,
    },
}

fn validate_detached_handle<'a>(
    parsed: &'a DetachedBrowserHandle,
    temp_root: &Path,
) -> Result<ValidatedHandle<'a>, String> {
    if parsed.port == 0 {
        return Err("browser session handle has invalid port 0".to_string());
    }
    if parsed.target_id.trim().is_empty() {
        return Err("browser session handle has empty `target_id`".to_string());
    }
    if let Some(bc_id) = parsed.browser_context_id.as_deref()
        && bc_id.trim().is_empty()
    {
        return Err("browser session handle has empty `browser_context_id`".to_string());
    }
    match parsed.mode.as_str() {
        "launched" => {
            if parsed.connect.is_some() {
                return Err(
                    "launched browser session handle must not specify `connect`".to_string()
                );
            }
            let pid = parsed
                .pid
                .ok_or_else(|| "launched browser session handle is missing `pid`".to_string())?;
            if pid == 0 {
                return Err("launched browser session handle has invalid pid 0".to_string());
            }
            let profile_raw = parsed.profile.as_deref().ok_or_else(|| {
                "launched browser session handle is missing `profile`".to_string()
            })?;
            let profile = Path::new(profile_raw);
            if let Some(name) = parsed.profile_name.as_deref() {
                launch::validate_named_profile_path(profile, name)?;
            } else {
                launch::validate_owned_profile_in(profile, temp_root)?;
            }
            validate_launched_ws_url(&parsed.websocket_url, parsed.port)?;
            // The tab list is checked for both modes: a launched handle also
            // drives tabs through `da session`, even though stopping it closes
            // the whole browser.
            managed_tabs(parsed)?;
            Ok(ValidatedHandle::Launched {
                pid,
                profile,
                profile_name: parsed.profile_name.as_deref(),
                port: parsed.port,
                websocket_url: &parsed.websocket_url,
                target_id: &parsed.target_id,
            })
        }
        "connected" => {
            if parsed.pid.is_some() || parsed.profile.is_some() || parsed.profile_name.is_some() {
                return Err(
                    "connected browser session handle must not specify `pid` or `profile`"
                        .to_string(),
                );
            }
            let connect = parsed.connect.as_deref().ok_or_else(|| {
                "connected browser session handle is missing `connect`".to_string()
            })?;
            let endpoint = Endpoint::parse(connect)?;
            if endpoint.port() != parsed.port {
                return Err(format!(
                    "connected browser session handle `port` ({}) does not match `connect` port ({})",
                    parsed.port,
                    endpoint.port()
                ));
            }
            validate_connected_ws_url(&parsed.websocket_url)?;
            Ok(ValidatedHandle::Connected {
                port: parsed.port,
                websocket_url: &parsed.websocket_url,
                target_ids: managed_tabs(parsed)?,
                browser_context_id: parsed.browser_context_id.as_deref(),
            })
        }
        "pooled" => {
            if parsed.pid.is_some()
                || parsed.profile.is_some()
                || parsed.profile_name.is_some()
                || parsed.connect.is_some()
            {
                return Err(
                    "pooled browser session handle must not specify `pid`, `profile`, or `connect`"
                        .to_string(),
                );
            }
            let browser_context_id = parsed.browser_context_id.as_deref().ok_or_else(|| {
                "pooled browser session handle is missing `browser_context_id`".to_string()
            })?;
            validate_connected_ws_url(&parsed.websocket_url)?;
            Ok(ValidatedHandle::Pooled {
                port: parsed.port,
                websocket_url: &parsed.websocket_url,
                target_ids: managed_tabs(parsed)?,
                browser_context_id,
            })
        }
        other => Err(format!("unknown browser session mode `{other}`")),
    }
}

fn validate_launched_ws_url(url: &str, port: u16) -> Result<(), String> {
    if url.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(format!(
            "launched browser session handle has invalid `websocket_url` `{url}`"
        ));
    }
    let expected_prefix = format!("ws://127.0.0.1:{port}/");
    if !url.starts_with(&expected_prefix) || url.len() == expected_prefix.len() {
        return Err(format!(
            "launched browser session handle `websocket_url` `{url}` does not match loopback port {port}"
        ));
    }
    Ok(())
}

fn validate_connected_ws_url(url: &str) -> Result<(), String> {
    connect::validate_loopback_ws_url(url).map_err(|detail| {
        format!("connected browser session handle `websocket_url` invalid: {detail}")
    })
}

#[cfg(test)]
#[allow(
    clippy::too_many_arguments,
    reason = "internal callback seam for verifying handle disposal without real sockets or disk"
)]
fn dispose_handle_with<R, P, V, CB, CT, D>(
    handle: &Value,
    temp_root: &Path,
    on_record_close: R,
    port_listening: P,
    verify_before_close: V,
    close_browser: CB,
    close_target: CT,
    dispose_detached_fn: D,
) -> Result<(), String>
where
    R: FnMut(u16),
    P: FnMut(u16) -> bool,
    V: FnMut(u32, u16, &Path) -> Result<bool, String>,
    CB: FnMut(&str, &mut Vec<String>),
    CT: FnMut(&str, &str, &mut Vec<String>),
    D: FnMut(Option<u32>, Option<u16>, Option<&Path>) -> Result<(), String>,
{
    dispose_handle_with_context(
        handle,
        temp_root,
        on_record_close,
        port_listening,
        verify_before_close,
        close_browser,
        close_target,
        |_ws, _bc_id, _errors| {},
        dispose_detached_fn,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal callback seam for verifying handle disposal without real sockets or disk"
)]
fn dispose_handle_with_context<R, P, V, CB, CT, DC, D>(
    handle: &Value,
    temp_root: &Path,
    mut on_record_close: R,
    port_listening: P,
    verify_before_close: V,
    mut close_browser: CB,
    mut close_target: CT,
    mut dispose_context: DC,
    dispose_detached_fn: D,
) -> Result<(), String>
where
    R: FnMut(u16),
    P: FnMut(u16) -> bool,
    V: FnMut(u32, u16, &Path) -> Result<bool, String>,
    CB: FnMut(&str, &mut Vec<String>),
    CT: FnMut(&str, &str, &mut Vec<String>),
    DC: FnMut(&str, &str, &mut Vec<String>),
    D: FnMut(Option<u32>, Option<u16>, Option<&Path>) -> Result<(), String>,
{
    let parsed: DetachedBrowserHandle = serde_json::from_value(handle.clone())
        .map_err(|error| format!("invalid browser session handle: {error}"))?;
    let validated = validate_detached_handle(&parsed, temp_root)?;

    match validated {
        ValidatedHandle::Connected {
            port,
            websocket_url,
            target_ids,
            browser_context_id,
        } => {
            on_record_close(port);
            let mut errors = Vec::new();
            for target_id in target_ids {
                close_target(websocket_url, target_id, &mut errors);
            }
            if let Some(bc_id) = browser_context_id {
                dispose_context(websocket_url, bc_id, &mut errors);
            }
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            }
        }
        ValidatedHandle::Pooled {
            port,
            websocket_url,
            target_ids,
            browser_context_id,
        } => {
            on_record_close(port);
            let mut errors = Vec::new();
            for target_id in target_ids {
                close_target(websocket_url, target_id, &mut errors);
            }
            dispose_context(websocket_url, browser_context_id, &mut errors);
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            }
        }
        ValidatedHandle::Launched {
            pid,
            profile,
            profile_name,
            port,
            websocket_url,
            ..
        } => {
            on_record_close(port);
            let mut errors = Vec::new();
            if let Some(name) = profile_name {
                close_and_dispose_detached_with(
                    pid,
                    port,
                    profile,
                    &mut errors,
                    port_listening,
                    |p, port, prof| launch::verify_named_process_before_close(p, port, prof, name),
                    |errs| close_browser(websocket_url, errs),
                    |p, port, prof| launch::dispose_detached_named(p, port, prof, name),
                );
            } else {
                close_and_dispose_detached_with(
                    pid,
                    port,
                    profile,
                    &mut errors,
                    port_listening,
                    verify_before_close,
                    |errs| close_browser(websocket_url, errs),
                    dispose_detached_fn,
                );
            }
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            }
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "shared teardown helper used by both dispose_handle_with and BrowserSession::close"
)]
fn close_and_dispose_detached_with<P, V, CB, D>(
    pid: u32,
    port: u16,
    profile: &Path,
    errors: &mut Vec<String>,
    mut port_listening: P,
    mut verify_before_close: V,
    mut close_browser: CB,
    mut dispose_detached_fn: D,
) where
    P: FnMut(u16) -> bool,
    V: FnMut(u32, u16, &Path) -> Result<bool, String>,
    CB: FnMut(&mut Vec<String>),
    D: FnMut(Option<u32>, Option<u16>, Option<&Path>) -> Result<(), String>,
{
    if port_listening(port) {
        match verify_before_close(pid, port, profile) {
            Ok(true) => close_browser(errors),
            Ok(false) => {}
            Err(error) => {
                errors.push(error);
                return;
            }
        }
    }
    if let Err(error) = dispose_detached_fn(Some(pid), Some(port), Some(profile)) {
        errors.push(error);
    }
}

#[derive(Clone, Copy)]
struct ViewportClip {
    x: f64,
    y: f64,
    width: u32,
    height: u32,
    scale: f64,
}

impl BrowserSession {
    /// Serializes this single context into a [`DetachedBrowserHandle`], releasing
    /// local ownership without shutting down the browser.
    fn detach_handle(&mut self) -> Result<DetachedBrowserHandle, String> {
        // A tab a page action opened after the last step is still reported by
        // the browser; it must be in the handle, or the next command neither
        // switches to it nor closes it.
        if let Some(connection) = self.connection.as_mut() {
            let _ = connection.poll_messages();
            self.tabs.absorb(connection);
            if !self.mock_rules.is_empty() {
                self.mock_rules = connection.fetch_mock_rules().to_vec();
            }
        }
        let _ = self.connection.take();
        let (mode, pid, profile, profile_name, port, websocket_url) = match self.origin.take() {
            Some(Origin::Launched(browser)) => {
                let detached = browser
                    .detach()
                    .ok_or_else(|| "the browser process handle was already released".to_string())?;
                (
                    "launched".to_string(),
                    Some(detached.pid),
                    Some(detached.profile.to_string_lossy().into_owned()),
                    detached.profile_name,
                    detached.port,
                    detached.websocket_url,
                )
            }
            Some(Origin::Detached { pid, profile }) => (
                "launched".to_string(),
                Some(pid),
                Some(profile.to_string_lossy().into_owned()),
                self.profile.clone(),
                self.port,
                self.websocket_url.clone(),
            ),
            Some(Origin::Connected) => (
                "connected".to_string(),
                None,
                None,
                None,
                self.port,
                self.websocket_url.clone(),
            ),
            Some(Origin::Pooled) => (
                "pooled".to_string(),
                None,
                None,
                None,
                self.port,
                self.websocket_url.clone(),
            ),
            None => {
                return Err("the browser session is already closed".to_string());
            }
        };

        Ok(DetachedBrowserHandle {
            mode,
            websocket_url,
            target_id: self.tabs.current().to_string(),
            port,
            pid,
            profile,
            profile_name,
            incognito: self.incognito,
            browser_context_id: self.browser_context_id.take(),
            headless: self.headless,
            width: self.width,
            height: self.height,
            connect: self.connect.clone(),
            testid_attribute: self.testid_attribute.clone(),
            refs: self.refs.clone(),
            pending_local_storage_scripts: self.pending_local_storage_scripts.clone(),
            tabs: self.tabs.ids(),
            clipboard_origins: self.clipboard_origins.clone(),
            allowed_origins: self.allowed_origins.clone(),
            emulation: self.emulation.clone(),
            mock_rules: self.mock_rules.clone(),
        })
    }

    /// Collects masked screenshot and DOM snapshot evidence, optionally prefixed
    /// with `context-<name>-` when multiple named contexts are open.
    fn evidence_with_prefix(
        &mut self,
        context_prefix: Option<&str>,
    ) -> Result<Vec<Evidence>, String> {
        let name_for = |base: &str| match context_prefix {
            Some(ctx) => format!("context-{ctx}-{base}"),
            None => base.to_string(),
        };
        if self.connection.is_none() {
            return Err(
                "the browser session is already closed; no evidence was collected".to_string(),
            );
        }
        self.ensure_current_page_origin_allowed()
            .map_err(step_error_text)?;
        let deadline = Deadline::after(EVIDENCE_TIMEOUT);
        let mut files = Vec::new();
        let mut errors = Vec::new();

        match self.capture_masked_png(deadline) {
            Ok(png) => files.push(
                Evidence::bytes(name_for("screenshot.png"), png)
                    .map_err(|error| format!("could not name the screenshot evidence: {error}"))?,
            ),
            Err(error) => errors.push(format!(
                "the screenshot could not be collected: {}",
                step_error_text(error)
            )),
        }

        if deadline.passed() {
            errors.push(format!(
                "the DOM snapshot was skipped because the {} ms evidence budget was spent",
                EVIDENCE_TIMEOUT.as_millis()
            ));
        } else {
            let scope = self.scope();
            let mut dialog = DialogContext::fail_fast();
            match self.connection_mut().and_then(|connection| {
                page_evaluate(
                    connection,
                    &scope,
                    "document.documentElement.outerHTML",
                    deadline,
                    &mut dialog,
                )
                .map_err(|failure| failure.environment("could not read the DOM snapshot"))
            }) {
                Ok(Value::String(html)) => files.push(
                    Evidence::text(name_for("dom.html"), html)
                        .map_err(|error| format!("could not name the DOM evidence: {error}"))?,
                ),
                Ok(_) => errors.push(
                    "the DOM snapshot was not a string; the page may have navigated".to_string(),
                ),
                Err(error) => errors.push(step_error_text(error)),
            }
        }

        if files.is_empty() && !errors.is_empty() {
            return Err(format!(
                "could not collect browser evidence: {}",
                errors.join("; ")
            ));
        }
        if !errors.is_empty() {
            files.push(
                Evidence::text(
                    name_for("evidence-error.txt"),
                    format!(
                        "some browser evidence could not be collected:\n{}\n",
                        errors.join("\n")
                    ),
                )
                .map_err(|error| format!("could not name the evidence error file: {error}"))?,
            );
        }
        Ok(files)
    }

    /// Drops transport and ownership metadata without sending `Browser.close`,
    /// closing tabs, disposing incognito contexts, or touching external PIDs
    /// and profiles. Used to abort a partial multi-context reattach safely so
    /// live sessions stay consistent with `state.json`.
    fn disarm_without_closing(&mut self) {
        self.connection = None;
        self.origin = None;
        self.browser_context_id = None;
    }
}

impl Session for BrowserSession {
    fn detach(&mut self) -> Result<Option<Value>, String> {
        let handle = self.detach_handle()?;
        serde_json::to_value(handle)
            .map(Some)
            .map_err(|error| format!("could not serialize browser session handle: {error}"))
    }

    fn local_only_reason(&self) -> Option<String> {
        if self.connect.is_some() {
            Some(
                "browser session connected to an external browser whose state is not managed by `da`"
                    .to_string(),
            )
        } else {
            self.profile.as_ref().map(|profile| {
                format!(
                    "browser session used persistent profile `{profile}` whose stored state is not managed by `da`"
                )
            })
        }
    }

    fn snapshot(
        &mut self,
        scope_ref: Option<&str>,
        max_depth: Option<usize>,
        max_nodes: Option<usize>,
    ) -> Result<Option<Value>, String> {
        self.ensure_target_ready().map_err(step_error_text)?;
        self.ensure_current_page_origin_allowed()
            .map_err(step_error_text)?;
        let scope = self.scope();
        let existing_refs = self.refs.clone();
        let deadline = Deadline::after(SCREENSHOT_TIMEOUT);
        let mut dialog = DialogContext::fail_fast();
        let connection = self.connection_mut().map_err(step_error_text)?;
        let (mut snap, new_refs) = snapshot::capture_snapshot(
            connection,
            &scope,
            &existing_refs,
            scope_ref,
            max_depth,
            max_nodes,
            deadline,
            &mut dialog,
        )?;
        self.refs = new_refs;
        let snap_url = snap
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let snap_title = snap
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Some(connection) = self.connection.as_mut() {
            let _ = connection.poll_messages();
            self.tabs.absorb(connection);
            let _ = self
                .tabs
                .refresh(connection, deadline.capped(TAB_QUERY_TIMEOUT));
        }
        let current_target = self.tabs.current().to_string();
        self.tabs
            .set_current(&current_target, &snap_url, &snap_title);
        let allowed_origins = &self.allowed_origins;
        let (tab_count, tabs_summary) = self.tabs.snapshot_tabs(|url| {
            allowed_origins.is_empty()
                || check_origin_against_allowlist(url, allowed_origins).is_ok()
        });
        if let Some(obj) = snap.as_object_mut() {
            obj.insert("tab_count".to_string(), json!(tab_count));
            if !tabs_summary.is_empty() {
                obj.insert("tabs".to_string(), Value::Array(tabs_summary));
            }
        }
        Ok(Some(snap))
    }

    fn snapshot_after_step(&mut self) -> Result<Option<Value>, String> {
        if !self.snapshot_pending {
            return Ok(None);
        }
        self.snapshot_pending = false;
        self.snapshot(None, None, None)
    }

    fn take_step_metadata(&mut self) -> Option<Value> {
        self.step_metadata.take()
    }

    fn take_target_bounds(&mut self) -> Option<Value> {
        self.last_target_bounds.take()
    }

    fn masked_viewport_capture(&mut self) -> Result<Option<MaskedViewportCapture>, String> {
        self.ensure_current_page_origin_allowed()
            .map_err(step_error_text)?;
        let deadline = Deadline::after(SCREENSHOT_TIMEOUT);
        let mut dialog = DialogContext::fail_fast();
        let clip = self
            .viewport_capture_clip(deadline, &mut dialog)
            .map_err(step_error_text)?;
        let width = clip.width;
        let height = clip.height;
        let png = self
            .capture_masked_png_with_options(deadline, true, Some(clip), false)
            .map_err(step_error_text)?;
        Ok(Some(MaskedViewportCapture { png, width, height }))
    }

    fn masked_region_capture(
        &mut self,
        x: f64,
        y: f64,
        width: u32,
        height: u32,
        scale: f64,
    ) -> Result<Option<MaskedViewportCapture>, String> {
        self.ensure_current_page_origin_allowed()
            .map_err(step_error_text)?;
        if !x.is_finite()
            || !y.is_finite()
            || width == 0
            || height == 0
            || !scale.is_finite()
            || !(0.25..=4.0).contains(&scale)
        {
            return Err(
                "invalid region capture bounds: width and height must be >= 1 and scale in 0.25..=4.0"
                    .to_string(),
            );
        }
        let deadline = Deadline::after(SCREENSHOT_TIMEOUT);
        let mut dialog = DialogContext::fail_fast();
        let base_clip = self
            .viewport_capture_clip(deadline, &mut dialog)
            .map_err(step_error_text)?;
        let clamped_x = x.clamp(0.0, f64::from(base_clip.width.saturating_sub(1)));
        let clamped_y = y.clamp(0.0, f64::from(base_clip.height.saturating_sub(1)));
        let max_w = (f64::from(base_clip.width) - clamped_x).floor().max(1.0) as u32;
        let max_h = (f64::from(base_clip.height) - clamped_y).floor().max(1.0) as u32;
        let region_w = width.min(max_w).max(1);
        let region_h = height.min(max_h).max(1);
        let clip = ViewportClip {
            x: base_clip.x + clamped_x,
            y: base_clip.y + clamped_y,
            width: region_w,
            height: region_h,
            scale: base_clip.scale * scale,
        };
        let png = self
            .capture_masked_png_with_options(deadline, true, Some(clip), false)
            .map_err(step_error_text)?;
        let (png_w, png_h) = png_ihdr_dimensions(&png).unwrap_or_else(|| {
            (
                (f64::from(region_w) * scale).round().max(1.0) as u32,
                (f64::from(region_h) * scale).round().max(1.0) as u32,
            )
        });
        Ok(Some(MaskedViewportCapture {
            png,
            width: png_w,
            height: png_h,
        }))
    }

    fn masked_som_capture(&mut self) -> Result<Option<MaskedSomCapture>, String> {
        self.ensure_current_page_origin_allowed()
            .map_err(step_error_text)?;
        let deadline = Deadline::after(SCREENSHOT_TIMEOUT);
        let mut dialog = DialogContext::fail_fast();
        let clip = self
            .viewport_capture_clip(deadline, &mut dialog)
            .map_err(step_error_text)?;
        let width = clip.width;
        let height = clip.height;
        let (png, marks) = self
            .capture_masked_som_png(deadline, clip)
            .map_err(step_error_text)?;
        Ok(Some(MaskedSomCapture {
            capture: MaskedViewportCapture { png, width, height },
            marks,
        }))
    }

    fn synthesize_ref(&mut self, ref_id: &str) -> Result<Option<SynthesizedTarget>, String> {
        self.ensure_current_page_origin_allowed()
            .map_err(step_error_text)?;
        let deadline = Deadline::after(SCREENSHOT_TIMEOUT);
        let mut dialog = DialogContext::fail_fast();
        let scope = self.scope();
        let refs = self.refs.clone();
        let (object_id, _) = {
            let connection = self.connection_mut().map_err(step_error_text)?;
            snapshot::resolve_ref_object_id(
                connection,
                &scope,
                &refs,
                ref_id,
                deadline,
                &mut dialog,
            )
            .map_err(step_error_text)?
        };
        let synth = synthesis::synthesize_for_object(self, &object_id, deadline, &mut dialog)
            .map_err(step_error_text)?;
        Ok(Some(SynthesizedTarget {
            locator: synth.locator,
            fragile: synth.fragile,
        }))
    }

    fn synthesize_at_point(&mut self, x: f64, y: f64) -> Result<Option<SynthesizedTarget>, String> {
        self.ensure_current_page_origin_allowed()
            .map_err(step_error_text)?;
        let deadline = Deadline::after(SCREENSHOT_TIMEOUT);
        let mut dialog = DialogContext::fail_fast();
        let synth =
            synthesize_for_point(self, x, y, deadline, &mut dialog).map_err(step_error_text)?;
        Ok(synth.map(|item| SynthesizedTarget {
            locator: item.locator,
            fragile: item.fragile,
        }))
    }

    fn step_evidence(&mut self) -> Result<Vec<Evidence>, String> {
        if self.connection.is_none() {
            return Ok(Vec::new());
        }
        self.evidence()
    }

    fn evidence(&mut self) -> Result<Vec<Evidence>, String> {
        self.evidence_with_prefix(None)
    }

    fn close(&mut self) -> Result<(), String> {
        let Some(mut connection) = self.connection.take() else {
            return Ok(());
        };
        if !self.mock_rules.is_empty() || !connection.fetch_mock_rules().is_empty() {
            let _ = connection.call(
                "Fetch.disable",
                json!({}),
                Some(&self.page),
                Deadline::after(Duration::from_secs(1)),
            );
            connection.set_fetch_mocks(self.page.clone(), Vec::new());
            self.mock_rules.clear();
        }
        record_close(self.port);
        let mut errors = Vec::new();
        match self.origin.take() {
            Some(Origin::Launched(browser)) => {
                self.browser_context_id = None;
                send_browser_close(&mut connection, &mut errors);
                drop(connection);
                if let Err(error) = browser.shutdown() {
                    errors.push(error);
                }
            }
            Some(Origin::Detached { pid, profile }) => {
                self.browser_context_id = None;
                let mut connection = Some(connection);
                if let Some(name) = self.profile.as_deref() {
                    close_and_dispose_detached_with(
                        pid,
                        self.port,
                        &profile,
                        &mut errors,
                        launch::is_port_listening,
                        |p, port, prof| {
                            launch::verify_named_process_before_close(p, port, prof, name)
                        },
                        |errs| {
                            if let Some(mut conn) = connection.take() {
                                send_browser_close(&mut conn, errs);
                            }
                        },
                        |p, port, prof| launch::dispose_detached_named(p, port, prof, name),
                    );
                } else {
                    close_and_dispose_detached_with(
                        pid,
                        self.port,
                        &profile,
                        &mut errors,
                        launch::is_port_listening,
                        launch::verify_launched_process_before_close,
                        |errs| {
                            if let Some(mut conn) = connection.take() {
                                send_browser_close(&mut conn, errs);
                            }
                        },
                        launch::dispose_detached,
                    );
                }
            }
            Some(Origin::Connected | Origin::Pooled) => {
                // Only the tabs this case owns are ours: the one `browser.open`
                // created and the ones its pages opened. `Browser.close` is
                // never sent: the browser belongs to the user or the warm pool,
                // whose other tabs/contexts must keep running.
                let _ = connection.poll_messages();
                self.tabs.absorb(&mut connection);
                for target_id in self.tabs.ids() {
                    send_target_close(&mut connection, &target_id, &mut errors);
                }
                if let Some(bc_id) = self.browser_context_id.take() {
                    send_dispose_browser_context(&mut connection, &bc_id, &mut errors);
                }
                drop(connection);
            }
            None => {
                self.browser_context_id = None;
                drop(connection);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

/// Multi-context browser session coordinator stored in [`Sessions`] under
/// [`SESSION_KIND`].
///
/// Owns one or more named [`BrowserSession`] contexts (default `"default"`),
/// tracks the active context for all `browser.*` steps, collects per-context
/// evidence on failure, and tears down every open context in reverse creation
/// order on close or drop.
struct BrowserSessionPool {
    contexts: BTreeMap<String, BrowserSession>,
    creation_order: Vec<String>,
    active_order: Vec<String>,
    active: Option<String>,
}

impl BrowserSessionPool {
    fn new() -> Self {
        Self {
            contexts: BTreeMap::new(),
            creation_order: Vec::new(),
            active_order: Vec::new(),
            active: None,
        }
    }

    fn single_default(session: BrowserSession) -> Self {
        let mut pool = Self::new();
        pool.insert_and_activate(DEFAULT_CONTEXT_NAME.to_string(), session);
        pool
    }

    fn open_default(detached: bool) -> Result<Self, String> {
        let session = BrowserSession::open_default(detached)?;
        Ok(Self::single_default(session))
    }

    fn is_single_default(&self) -> bool {
        self.contexts.len() == 1 && self.contexts.contains_key(DEFAULT_CONTEXT_NAME)
    }

    fn insert_and_activate(&mut self, name: String, session: BrowserSession) {
        if !self.contexts.contains_key(&name) {
            self.creation_order.push(name.clone());
        }
        self.contexts.insert(name.clone(), session);
        self.mark_active(&name);
    }

    fn mark_active(&mut self, name: &str) {
        self.active_order.retain(|item| item != name);
        self.active_order.push(name.to_string());
        self.active = Some(name.to_string());
    }

    fn active_name(&self) -> Option<&str> {
        self.active.as_deref()
    }

    fn active_mut(&mut self) -> Option<&mut BrowserSession> {
        let key = self.active.as_deref()?;
        self.contexts.get_mut(key)
    }

    fn context_mut(&mut self, name: &str) -> Option<&mut BrowserSession> {
        self.contexts.get_mut(name)
    }

    fn open_context_names(&self) -> Vec<&str> {
        self.creation_order
            .iter()
            .filter(|name| self.contexts.contains_key(name.as_str()))
            .map(String::as_str)
            .collect()
    }

    fn network_dropped_all(&self) -> BTreeMap<String, u64> {
        self.contexts
            .iter()
            .map(|(name, ctx)| (name.clone(), ctx.network_dropped()))
            .collect()
    }

    fn switch_context(&mut self, name: &str) -> Result<&mut BrowserSession, StepError> {
        if !self.contexts.contains_key(name) {
            let open = self.open_context_names();
            let detail = if open.is_empty() {
                "no browser contexts are currently open; run `browser.open` first".to_string()
            } else {
                format!(
                    "browser context `{name}` is not open; open contexts are: {}",
                    open.join(", ")
                )
            };
            return Err(StepError::Execution(detail));
        }
        self.mark_active(name);
        self.contexts.get_mut(name).ok_or_else(|| {
            StepError::Execution(format!("browser context `{name}` is no longer available"))
        })
    }

    fn remove(&mut self, name: &str) -> Option<BrowserSession> {
        let removed = self.contexts.remove(name)?;
        self.creation_order.retain(|item| item != name);
        self.active_order.retain(|item| item != name);
        self.active = self
            .active_order
            .iter()
            .rev()
            .find(|item| self.contexts.contains_key(item.as_str()))
            .cloned()
            .or_else(|| self.contexts.keys().next().cloned());
        Some(removed)
    }

    fn disarm_without_closing(&mut self) {
        self.creation_order.clear();
        self.active_order.clear();
        self.active = None;
        let contexts = std::mem::take(&mut self.contexts);
        for (_, mut ctx) in contexts {
            ctx.disarm_without_closing();
        }
    }

    fn reattach_boxed(handle: &Value) -> Result<Box<dyn Session>, String> {
        Self::reattach(handle).map(|pool| Box::new(pool) as Box<dyn Session>)
    }

    fn reattach(handle: &Value) -> Result<Self, String> {
        if handle.get("schema").and_then(Value::as_str) == Some(BROWSER_POOL_HANDLE_SCHEMA) {
            let mut parsed: DetachedBrowserPoolHandle = serde_json::from_value(handle.clone())
                .map_err(|error| format!("invalid browser pool session handle: {error}"))?;
            if parsed.contexts.is_empty() {
                return Err("browser pool session handle has no `contexts`".to_string());
            }
            validate_context_name(&parsed.active_context)?;
            if !parsed.contexts.contains_key(&parsed.active_context) {
                return Err(format!(
                    "browser pool session handle `active_context` `{}` is missing from `contexts`",
                    parsed.active_context
                ));
            }
            for name in parsed.contexts.keys() {
                validate_context_name(name)?;
            }
            let mut ordered: Vec<String> = Vec::with_capacity(parsed.contexts.len());
            for name in &parsed.creation_order {
                if parsed.contexts.contains_key(name) && !ordered.contains(name) {
                    ordered.push(name.clone());
                }
            }
            for name in parsed.contexts.keys() {
                if !ordered.contains(name) {
                    ordered.push(name.clone());
                }
            }
            // Validate every context handle upfront before opening any network
            // connection so an invalid entry fails closed without touching
            // healthy earlier contexts.
            let temp_root = std::env::temp_dir();
            for name in &ordered {
                if let Some(ctx_handle) = parsed.contexts.get(name) {
                    validate_detached_handle(ctx_handle, &temp_root)
                        .map_err(|err| format!("invalid browser context `{name}` handle: {err}"))?;
                }
            }
            let mut pool = Self::new();
            for name in ordered {
                if let Some(ctx_handle) = parsed.contexts.remove(&name) {
                    match BrowserSession::reattach_parsed(ctx_handle, &temp_root) {
                        Ok(session) => pool.insert_and_activate(name, session),
                        Err(err) => {
                            // Never call `pool.close()` here: `state.json` on disk
                            // remains untouched on reattach failure, so live
                            // already-reattached contexts must remain intact.
                            pool.disarm_without_closing();
                            return Err(format!(
                                "could not reattach browser context `{name}`: {err}"
                            ));
                        }
                    }
                }
            }
            let mut restored_active_order: Vec<String> = Vec::with_capacity(pool.contexts.len());
            for name in &parsed.active_order {
                if pool.contexts.contains_key(name) && !restored_active_order.contains(name) {
                    restored_active_order.push(name.clone());
                }
            }
            for name in &pool.creation_order {
                if !restored_active_order.contains(name) {
                    restored_active_order.push(name.clone());
                }
            }
            pool.active_order = restored_active_order;
            pool.mark_active(&parsed.active_context);
            return Ok(pool);
        }
        let session = BrowserSession::reattach(handle)?;
        Ok(Self::single_default(session))
    }

    fn dispose_handle(handle: &Value) -> Result<(), String> {
        if handle.get("schema").and_then(Value::as_str) == Some(BROWSER_POOL_HANDLE_SCHEMA) {
            let parsed: DetachedBrowserPoolHandle = serde_json::from_value(handle.clone())
                .map_err(|error| format!("invalid browser pool session handle: {error}"))?;
            if parsed.contexts.is_empty() {
                return Err("browser pool session handle has no `contexts`".to_string());
            }
            for name in parsed.contexts.keys() {
                validate_context_name(name)?;
            }
            let mut ordered: Vec<String> = Vec::with_capacity(parsed.contexts.len());
            for name in &parsed.creation_order {
                if parsed.contexts.contains_key(name) && !ordered.contains(name) {
                    ordered.push(name.clone());
                }
            }
            for name in parsed.contexts.keys() {
                if !ordered.contains(name) {
                    ordered.push(name.clone());
                }
            }
            let mut errors = Vec::new();
            for name in ordered.into_iter().rev() {
                if let Some(ctx_handle) = parsed.contexts.get(&name) {
                    match serde_json::to_value(ctx_handle) {
                        Ok(raw) => {
                            if let Err(err) = BrowserSession::dispose_handle(&raw) {
                                errors.push(format!("context `{name}`: {err}"));
                            }
                        }
                        Err(err) => errors.push(format!("context `{name}`: {err}")),
                    }
                }
            }
            return if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            };
        }
        BrowserSession::dispose_handle(handle)
    }
}

impl Session for BrowserSessionPool {
    fn detach(&mut self) -> Result<Option<Value>, String> {
        if self.contexts.is_empty() {
            return Ok(None);
        }
        if self.is_single_default() && self.active.as_deref() == Some(DEFAULT_CONTEXT_NAME) {
            let Some(mut default_ctx) = self.contexts.remove(DEFAULT_CONTEXT_NAME) else {
                return Ok(None);
            };
            self.creation_order.clear();
            self.active_order.clear();
            self.active = None;
            let handle = default_ctx.detach_handle()?;
            return serde_json::to_value(handle)
                .map(Some)
                .map_err(|error| format!("could not serialize browser session handle: {error}"));
        }
        let active_context = self
            .active
            .clone()
            .or_else(|| self.creation_order.last().cloned())
            .ok_or_else(|| "no open browser context to detach".to_string())?;
        let creation_order = self.creation_order.clone();
        let active_order = self.active_order.clone();
        let mut detached_map = BTreeMap::new();
        let mut errors = Vec::new();
        for name in &creation_order {
            if let Some(mut ctx) = self.contexts.remove(name) {
                match ctx.detach_handle() {
                    Ok(handle) => {
                        detached_map.insert(name.clone(), handle);
                    }
                    Err(err) => errors.push(format!("context `{name}`: {err}")),
                }
            }
        }
        self.creation_order.clear();
        self.active_order.clear();
        self.active = None;
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        let pool_handle = DetachedBrowserPoolHandle {
            schema: BROWSER_POOL_HANDLE_SCHEMA.to_string(),
            active_context,
            creation_order,
            active_order,
            contexts: detached_map,
        };
        serde_json::to_value(pool_handle)
            .map(Some)
            .map_err(|error| format!("could not serialize browser pool session handle: {error}"))
    }

    fn local_only_reason(&self) -> Option<String> {
        for name in &self.creation_order {
            if let Some(ctx) = self.contexts.get(name)
                && let Some(reason) = ctx.local_only_reason()
            {
                return Some(reason);
            }
        }
        None
    }

    fn snapshot(
        &mut self,
        scope_ref: Option<&str>,
        max_depth: Option<usize>,
        max_nodes: Option<usize>,
    ) -> Result<Option<Value>, String> {
        let Some(ctx) = self.active_mut() else {
            return Ok(None);
        };
        ctx.snapshot(scope_ref, max_depth, max_nodes)
    }

    fn snapshot_after_step(&mut self) -> Result<Option<Value>, String> {
        let Some(ctx) = self.active_mut() else {
            return Ok(None);
        };
        ctx.snapshot_after_step()
    }

    fn take_step_metadata(&mut self) -> Option<Value> {
        self.active_mut().and_then(Session::take_step_metadata)
    }

    fn take_target_bounds(&mut self) -> Option<Value> {
        self.active_mut().and_then(Session::take_target_bounds)
    }

    fn masked_viewport_capture(&mut self) -> Result<Option<MaskedViewportCapture>, String> {
        let Some(ctx) = self.active_mut() else {
            return Ok(None);
        };
        ctx.masked_viewport_capture()
    }

    fn masked_region_capture(
        &mut self,
        x: f64,
        y: f64,
        width: u32,
        height: u32,
        scale: f64,
    ) -> Result<Option<MaskedViewportCapture>, String> {
        let Some(ctx) = self.active_mut() else {
            return Ok(None);
        };
        ctx.masked_region_capture(x, y, width, height, scale)
    }

    fn masked_som_capture(&mut self) -> Result<Option<MaskedSomCapture>, String> {
        let Some(ctx) = self.active_mut() else {
            return Ok(None);
        };
        ctx.masked_som_capture()
    }

    fn synthesize_ref(&mut self, ref_id: &str) -> Result<Option<SynthesizedTarget>, String> {
        let Some(ctx) = self.active_mut() else {
            return Ok(None);
        };
        ctx.synthesize_ref(ref_id)
    }

    fn synthesize_at_point(&mut self, x: f64, y: f64) -> Result<Option<SynthesizedTarget>, String> {
        let Some(ctx) = self.active_mut() else {
            return Ok(None);
        };
        ctx.synthesize_at_point(x, y)
    }

    fn step_evidence(&mut self) -> Result<Vec<Evidence>, String> {
        if self.contexts.is_empty() {
            return Ok(Vec::new());
        }
        if self.is_single_default() {
            let Some(ctx) = self.contexts.get_mut(DEFAULT_CONTEXT_NAME) else {
                return Ok(Vec::new());
            };
            return ctx.step_evidence();
        }
        let Some(active_name) = self.active.clone() else {
            return Ok(Vec::new());
        };
        let Some(ctx) = self.contexts.get_mut(&active_name) else {
            return Ok(Vec::new());
        };
        if ctx.connection.is_none() {
            return Ok(Vec::new());
        }
        ctx.evidence_with_prefix(Some(&active_name))
    }

    fn evidence(&mut self) -> Result<Vec<Evidence>, String> {
        if self.contexts.is_empty() {
            return Ok(Vec::new());
        }
        if self.is_single_default() {
            let Some(ctx) = self.contexts.get_mut(DEFAULT_CONTEXT_NAME) else {
                return Ok(Vec::new());
            };
            return ctx.evidence_with_prefix(None);
        }
        let mut files = Vec::new();
        let mut errors = Vec::new();
        let order = self.creation_order.clone();
        for name in order {
            let Some(ctx) = self.contexts.get_mut(&name) else {
                continue;
            };
            match ctx.evidence_with_prefix(Some(&name)) {
                Ok(mut ctx_files) => files.append(&mut ctx_files),
                Err(err) => {
                    errors.push(format!("context `{name}`: {err}"));
                    if let Ok(err_file) = Evidence::text(
                        format!("context-{name}-evidence-error.txt"),
                        format!(
                            "browser evidence for context `{name}` could not be collected:\n{err}\n"
                        ),
                    ) {
                        files.push(err_file);
                    }
                }
            }
        }
        if files.is_empty() && !errors.is_empty() {
            return Err(format!(
                "could not collect browser evidence: {}",
                errors.join("; ")
            ));
        }
        Ok(files)
    }

    fn close(&mut self) -> Result<(), String> {
        let order = std::mem::take(&mut self.creation_order);
        self.active_order.clear();
        self.active = None;
        let mut errors = Vec::new();
        for name in order.into_iter().rev() {
            if let Some(mut ctx) = self.contexts.remove(&name)
                && let Err(err) = ctx.close()
            {
                errors.push(format!("context `{name}`: {err}"));
            }
        }
        // Close any straggler contexts if order ever diverged.
        let remaining: Vec<(String, BrowserSession)> =
            std::mem::take(&mut self.contexts).into_iter().collect();
        for (name, mut ctx) in remaining.into_iter().rev() {
            if let Err(err) = ctx.close() {
                errors.push(format!("context `{name}`: {err}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

impl Drop for BrowserSessionPool {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn send_dispose_browser_context(
    connection: &mut Connection,
    browser_context_id: &str,
    errors: &mut Vec<String>,
) {
    if let Err(error) = connection.call(
        "Target.disposeBrowserContext",
        json!({ "browserContextId": browser_context_id }),
        None,
        Deadline::after(Duration::from_secs(2)),
    ) {
        match error {
            CdpError::Transport(_) | CdpError::Timeout { .. } => {}
            CdpError::Method { message, .. }
                if message.contains("No browser context")
                    || message.contains("Failed to find context") => {}
            error => errors.push(format!(
                "could not dispose incognito browser context `{browser_context_id}`: {error}"
            )),
        }
    }
}

fn send_browser_close(connection: &mut Connection, errors: &mut Vec<String>) {
    if let Err(error) = connection.call(
        "Browser.close",
        json!({}),
        None,
        Deadline::after(Duration::from_secs(2)),
    ) {
        match error {
            // Chrome may close the socket as it answers, or never
            // answer. The process check in `shutdown` decides
            // whether the close worked.
            CdpError::Transport(_) | CdpError::Timeout { .. } => {}
            error => {
                errors.push(format!("could not ask the browser to close: {error}"));
            }
        }
    }
}

fn send_target_close(connection: &mut Connection, target_id: &str, errors: &mut Vec<String>) {
    if let Err(error) = connection.call(
        "Target.closeTarget",
        json!({ "targetId": target_id }),
        None,
        Deadline::after(Duration::from_secs(2)),
    ) {
        match error {
            // The tab may have closed itself; disconnecting is
            // enough in that case.
            CdpError::Transport(_) | CdpError::Timeout { .. } => {}
            CdpError::Method { message, .. } if message.contains("No target") => {}
            error => errors.push(format!("could not close the page: {error}")),
        }
    }
}

/// Records that [`Session::close`] ran, with the debug port it closed.
///
/// This is a test hook for the case-end test: the process also ends when the
/// fallback `Drop` runs, so the record is what tells an explicit close from the
/// fallback. It writes nothing unless `DA_TEST_BROWSER_CLOSE_LOG` names a file.
fn record_close(port: u16) {
    let Some(path) = std::env::var_os("DA_TEST_BROWSER_CLOSE_LOG") else {
        return;
    };
    if path.is_empty() {
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "browser session closed port={port}");
    }
}

/// The message of a step error, for a session method that reports strings.
fn step_error_text(error: StepError) -> String {
    match error {
        StepError::InvalidArguments(message)
        | StepError::Environment(message)
        | StepError::Timeout(message)
        | StepError::Execution(message) => message,
    }
}

/// Reads the exact raster `(width, height)` pixels from a PNG's IHDR chunk.
fn png_ihdr_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || &bytes[..8] != PNG_SIG || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

/// Decodes the base64 body Chrome returns for a screenshot.
///
/// The repository has no direct base64 dependency, and a screenshot only needs
/// this one direction. Padding and alphabet are checked, so corrupt data is an
/// error rather than a truncated PNG.
fn decode_base64(text: &str) -> Result<Vec<u8>, String> {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return Err("the base64 value is empty".to_string());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err(format!(
            "the base64 value has {} characters, which is not a multiple of 4",
            bytes.len()
        ));
    }

    let chunks = bytes.len() / 4;
    let mut output = Vec::with_capacity(chunks * 3);
    for (index, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let last = index + 1 == chunks;
        let mut values = [0_u8; 4];
        let mut padding = 0;
        for (position, byte) in chunk.iter().copied().enumerate() {
            if byte == b'=' {
                if !last || position < 2 {
                    return Err("base64 padding is only allowed at the end".to_string());
                }
                if padding > 0 && position != 3 {
                    return Err("base64 padding is not contiguous".to_string());
                }
                padding += 1;
                values[position] = 0;
            } else {
                if padding > 0 {
                    return Err("base64 data follows its padding".to_string());
                }
                values[position] = base64_value(byte).ok_or_else(|| {
                    format!(
                        "base64 contains `{}`, which is not in its alphabet",
                        byte as char
                    )
                })?;
            }
        }
        if padding > 2 {
            return Err("base64 ends with more than two padding characters".to_string());
        }

        output.push((values[0] << 2) | (values[1] >> 4));
        if padding < 2 {
            output.push((values[1] << 4) | (values[2] >> 2));
        }
        if padding < 1 {
            output.push((values[2] << 6) | values[3]);
        }
    }
    Ok(output)
}

/// One base64 alphabet value.
fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Rejects explicit `null` values in step arguments (including nested objects
/// and arrays), because `serde` otherwise maps `null` into `Option::None` while
/// JSON Schema refuses it.
fn reject_null_fields(value: &Value) -> Result<(), String> {
    match value {
        Value::Object(entries) => {
            for (key, field) in entries {
                if field.is_null() {
                    return Err(format!("invalid arguments: `{key}` must not be null"));
                }
                reject_null_fields(field)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                if item.is_null() {
                    return Err("invalid arguments: array elements must not be null".to_string());
                }
                reject_null_fields(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Parses a step's arguments.
fn parse<T: DeserializeOwned>(args: &Value) -> Result<T, StepError> {
    reject_null_fields(args).map_err(StepError::InvalidArguments)?;
    serde_json::from_value(args.clone())
        .map_err(|error| StepError::InvalidArguments(format!("invalid arguments: {error}")))
}

/// Parses a step's arguments for `validate`.
fn parse_for_validate<T: DeserializeOwned>(args: &Value) -> Result<T, String> {
    reject_null_fields(args)?;
    serde_json::from_value(args.clone()).map_err(|error| format!("invalid arguments: {error}"))
}

/// Checks a `timeout_ms` argument.
fn check_timeout(timeout_ms: u64) -> Result<(), String> {
    if timeout_ms == 0 {
        return Err("invalid arguments: `timeout_ms` must be at least 1".to_string());
    }
    Ok(())
}

fn check_open(raw: &Value, args: &OpenArgs) -> Result<(), String> {
    if args.url.trim().is_empty() {
        return Err(
            "invalid arguments: `url` must not be empty; give the page to open".to_string(),
        );
    }
    if raw.get("context").is_some_and(Value::is_null) {
        return Err(
            "invalid arguments: `context` must be a non-empty ASCII string like `reg`".to_string(),
        );
    }
    if let Some(ctx) = &args.context {
        validate_context_name(ctx)?;
    }
    if raw.get("incognito").is_some_and(Value::is_null) {
        return Err("invalid arguments: `incognito` must be a boolean".to_string());
    }
    if args.incognito == Some(true) && args.profile.is_some() {
        return Err(
            "invalid arguments: `incognito` and `profile` cannot both be set; remove one"
                .to_string(),
        );
    }
    if raw.get("connect").is_some_and(Value::is_null) {
        return Err(
            "invalid arguments: `connect` must be a string like `http://127.0.0.1:9222`"
                .to_string(),
        );
    }
    if raw.get("storage_state").is_some_and(Value::is_null) {
        return Err(
            "invalid arguments: `storage_state` must be a file path like `state.json`".to_string(),
        );
    }
    if let Some(path) = &args.storage_state
        && path.trim().is_empty()
    {
        return Err(
            "invalid arguments: `storage_state` must name the JSON file `browser.save_state` wrote"
                .to_string(),
        );
    }
    if let Some(connect) = &args.connect {
        if args.profile.is_some() {
            return Err(
                "invalid arguments: `profile` and `connect` cannot both be set; remove one"
                    .to_string(),
            );
        }
        if args.storage_state.is_some() {
            return Err(
                "invalid arguments: `storage_state` and `connect` cannot both be set; a state file writes cookies into your everyday browser, so load it into a browser `da` starts instead"
                    .to_string(),
            );
        }
        for field in [
            "headless",
            "width",
            "height",
            "user_agent",
            "device_scale_factor",
            "mobile",
            "locale",
            "timezone",
            "geolocation",
            "permissions",
        ] {
            if raw.get(field).is_some() {
                return Err(format!(
                    "invalid arguments: `connect` cannot be combined with `{field}`; emulation and window options only apply to browsers started by `da`"
                ));
            }
        }
        ConnectTarget::parse(connect)?;
    }
    if let Some(ua) = &args.user_agent
        && (ua.trim().is_empty() || ua.chars().any(char::is_control))
    {
        return Err(
            "invalid arguments: `user_agent` must be a non-empty string without control characters"
                .to_string(),
        );
    }
    if let Some(dsf) = args.device_scale_factor
        && (!dsf.is_finite() || dsf <= 0.0)
    {
        return Err(
            "invalid arguments: `device_scale_factor` must be a finite number greater than 0"
                .to_string(),
        );
    }
    if let Some(locale) = &args.locale
        && (locale.trim().is_empty()
            || locale
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control()))
    {
        return Err(
            "invalid arguments: `locale` must be a non-empty locale tag without whitespace (for example `en-US`)"
                .to_string(),
        );
    }
    if let Some(tz) = &args.timezone
        && (tz.trim().is_empty() || tz.chars().any(|ch| ch.is_whitespace() || ch.is_control()))
    {
        return Err(
            "invalid arguments: `timezone` must be a non-empty IANA timezone identifier without whitespace (for example `Asia/Shanghai` or `UTC`)"
                .to_string(),
        );
    }
    if let Some(geo) = &args.geolocation {
        if !geo.latitude.is_finite() || !(-90.0..=90.0).contains(&geo.latitude) {
            return Err(
                "invalid arguments: `geolocation.latitude` must be between -90 and 90".to_string(),
            );
        }
        if !geo.longitude.is_finite() || !(-180.0..=180.0).contains(&geo.longitude) {
            return Err(
                "invalid arguments: `geolocation.longitude` must be between -180 and 180"
                    .to_string(),
            );
        }
        if let Some(accuracy) = geo.accuracy
            && (!accuracy.is_finite() || accuracy < 0.0)
        {
            return Err(
                "invalid arguments: `geolocation.accuracy` must be a finite number >= 0"
                    .to_string(),
            );
        }
    }
    if let Some(permissions) = &args.permissions {
        if permissions.is_empty() {
            return Err(
                "invalid arguments: `permissions` must contain at least one permission".to_string(),
            );
        }
        let mut seen = Vec::with_capacity(permissions.len());
        for perm in permissions {
            if !EMULATION_PERMISSIONS.contains(&perm.as_str()) {
                return Err(format!(
                    "invalid arguments: unknown permission `{perm}`; supported permissions are {}",
                    EMULATION_PERMISSIONS.join(", ")
                ));
            }
            if seen.contains(&perm.as_str()) {
                return Err(format!(
                    "invalid arguments: duplicate permission `{perm}` in `permissions`"
                ));
            }
            seen.push(perm.as_str());
        }
    }
    if let Some(origins) = &args.allowed_origins {
        normalize_allowed_origins(origins)?;
    }
    if let Some(profile) = &args.profile {
        launch::validate_profile_name(profile)?;
    }
    if let Some(attribute) = &args.testid_attribute
        && (attribute.trim().is_empty() || attribute.chars().any(char::is_whitespace))
    {
        return Err(
            "invalid arguments: `testid_attribute` must not be empty or contain whitespace"
                .to_string(),
        );
    }
    if args.width == 0 {
        return Err("invalid arguments: `width` must be at least 1".to_string());
    }
    if args.height == 0 {
        return Err("invalid arguments: `height` must be at least 1".to_string());
    }
    check_timeout(args.timeout_ms)
}

/// Normalizes one allowed origin (`http://<host>[:<port>]` or `https://<host>[:<port>]`).
fn normalize_allowed_origin(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(format!(
            "invalid arguments: `allowed_origins` entry `{raw}` must be an `http://` or `https://` origin without whitespace"
        ));
    }
    let stripped = raw.strip_suffix('/').unwrap_or(raw);
    let (scheme, authority) = if let Some(rest) = stripped.strip_prefix("http://") {
        ("http", rest)
    } else if let Some(rest) = stripped.strip_prefix("https://") {
        ("https", rest)
    } else {
        return Err(format!(
            "invalid arguments: `allowed_origins` entry `{raw}` must start with `http://` or `https://`"
        ));
    };
    if authority.is_empty()
        || authority
            .chars()
            .any(|ch| matches!(ch, '/' | '?' | '#' | '@'))
    {
        return Err(format!(
            "invalid arguments: `allowed_origins` entry `{raw}` must be an origin without path, query, fragment, or userinfo"
        ));
    }
    let (host, port) = split_origin_authority(authority).ok_or_else(|| {
        format!("invalid arguments: `allowed_origins` entry `{raw}` has an invalid host or port")
    })?;
    let host_lower = host.to_ascii_lowercase();
    match (scheme, port) {
        ("http", Some(80)) | ("https", Some(443)) | (_, None) => {
            Ok(format!("{scheme}://{host_lower}"))
        }
        (_, Some(p)) => Ok(format!("{scheme}://{host_lower}:{p}")),
    }
}

fn normalize_allowed_origins(origins: &[String]) -> Result<Vec<String>, String> {
    if origins.is_empty() {
        return Err(
            "invalid arguments: `allowed_origins` must contain at least one origin".to_string(),
        );
    }
    let mut out = Vec::with_capacity(origins.len());
    for entry in origins {
        let normalized = normalize_allowed_origin(entry)?;
        if !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    Ok(out)
}

/// Extracts a canonical `scheme://host[:port]` origin from an `http://` or `https://` URL.
fn url_origin(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("http://") {
        ("http", r)
    } else {
        ("https", trimmed.strip_prefix("https://")?)
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = split_origin_authority(authority)?;
    let host_lower = host.to_ascii_lowercase();
    match (scheme, port) {
        ("http", Some(80)) | ("https", Some(443)) | (_, None) => {
            Some(format!("{scheme}://{host_lower}"))
        }
        (_, Some(p)) => Some(format!("{scheme}://{host_lower}:{p}")),
    }
}

fn split_origin_authority(authority: &str) -> Option<(&str, Option<u16>)> {
    if authority.starts_with('[') {
        let close = authority.find(']')?;
        let host = &authority[..=close];
        let rest = &authority[close + 1..];
        if rest.is_empty() {
            return Some((host, None));
        }
        let port_str = rest.strip_prefix(':')?;
        let port: u16 = port_str.parse().ok()?;
        return (port > 0).then_some((host, Some(port)));
    }
    if let Some((host, port_str)) = authority.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return None;
        }
        let port: u16 = port_str.parse().ok()?;
        return (port > 0).then_some((host, Some(port)));
    }
    (!authority.is_empty()).then_some((authority, None))
}

fn check_origin_against_allowlist(url: &str, allowed_origins: &[String]) -> Result<(), StepError> {
    if allowed_origins.is_empty() {
        return Ok(());
    }
    let origin = url_origin(url);
    if origin
        .as_deref()
        .is_some_and(|o| allowed_origins.iter().any(|allowed| allowed == o))
    {
        return Ok(());
    }
    let actual = origin.as_deref().unwrap_or("<non-http(s) origin>");
    Err(StepError::Execution(format!(
        "origin `{actual}` for `{url}` is not permitted by `allowed_origins` ({}); add the origin explicitly to `browser.open.allowed_origins` if navigation there is intended",
        allowed_origins.join(", ")
    )))
}

fn validate_open(raw: &Value) -> Result<(), String> {
    let args: OpenArgs = parse_for_validate(raw)?;
    check_open(raw, &args)
}

fn validate_switch_context(raw: &Value) -> Result<(), String> {
    let args: SwitchContextArgs = parse_for_validate(raw)?;
    validate_context_name(&args.context)
}

fn validate_close_context(raw: &Value) -> Result<(), String> {
    if raw.get("context").is_some_and(Value::is_null) {
        return Err(
            "invalid arguments: `context` must be a non-empty ASCII string like `reg`".to_string(),
        );
    }
    let args: CloseContextArgs = parse_for_validate(raw)?;
    if let Some(ctx) = &args.context {
        validate_context_name(ctx)?;
    }
    Ok(())
}

fn check_click_count(count: u32) -> Result<(), String> {
    if !(1..=2).contains(&count) {
        return Err("invalid arguments: `count` must be `1` or `2`".to_string());
    }
    Ok(())
}

fn validate_click(args: &Value) -> Result<(), String> {
    reject_click_select_fields(args)?;
    let args: ClickArgs = parse_for_validate(args)?;
    check_timeout(args.timeout_ms)?;
    check_click_count(args.count)?;
    if args.at.is_some() {
        return check_click_at(&args);
    }
    if args.image.is_some() || args.ocr.is_some() {
        return check_click_vision(&args);
    }
    let locator = Locator::from_args(
        &args.css,
        &args.xpath,
        &args.text,
        &args.role,
        &args.name,
        &args.testid,
    )?;
    ElementTarget::from_parts(locator, args.within.as_deref(), args.nth).map(|_| ())
}

fn check_click_vision(args: &ClickArgs) -> Result<(), String> {
    if args.image.is_some() && args.ocr.is_some() {
        return Err(
            "invalid arguments: choose only one of `image` or `ocr` in `browser.click`".to_string(),
        );
    }
    for (field, present) in [
        ("css", args.css.is_some()),
        ("xpath", args.xpath.is_some()),
        ("text", args.text.is_some()),
        ("role", args.role.is_some()),
        ("testid", args.testid.is_some()),
        ("name", args.name.is_some()),
        ("within", args.within.is_some()),
        ("nth", args.nth.is_some()),
        ("at", args.at.is_some()),
    ] {
        if present {
            let kind = if args.image.is_some() { "image" } else { "ocr" };
            return Err(format!(
                "invalid arguments: `{kind}` cannot be combined with `{field}` in `browser.click`"
            ));
        }
    }
    if let Some(image) = &args.image {
        vision::validate_image_locator(image)?;
    }
    if let Some(ocr) = &args.ocr {
        vision::validate_ocr_locator(ocr, true)?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
enum SelectOption {
    Value(String),
    Label(String),
    Index(usize),
}

fn parse_select_option(
    value: &Option<String>,
    label: &Option<String>,
    index: Option<u64>,
) -> Result<SelectOption, String> {
    match (value, label, index) {
        (Some(v), None, None) => Ok(SelectOption::Value(v.clone())),
        (None, Some(l), None) => Ok(SelectOption::Label(l.clone())),
        (None, None, Some(i)) => usize::try_from(i)
            .map(SelectOption::Index)
            .map_err(|_| "invalid arguments: `index` is too large for this platform".to_string()),
        (None, None, None) => Err(
            "invalid arguments: `browser.select` requires exactly one of `value`, `label`, or `index`"
                .to_string(),
        ),
        _ => Err(
            "invalid arguments: give only one of `value`, `label`, or `index` in `browser.select`"
                .to_string(),
        ),
    }
}

fn validate_select(args: &Value) -> Result<(), String> {
    let args: SelectArgs = parse_for_validate(args)?;
    check_timeout(args.timeout_ms)?;
    parse_select_option(&args.value, &args.label, args.index)?;
    let locator = Locator::from_args(
        &args.css,
        &args.xpath,
        &args.text,
        &args.role,
        &args.name,
        &args.testid,
    )?;
    ElementTarget::from_parts(locator, args.within.as_deref(), args.nth).map(|_| ())
}

fn validate_mock(args: &Value) -> Result<(), String> {
    let parsed: mock::MockArgs = parse_for_validate(args)?;
    mock::compile_mock_args(&parsed).map(|_| ())
}

/// The `at` checks of `browser.click`, shared by `da lint` and execution.
fn check_click_at(args: &ClickArgs) -> Result<(), String> {
    let Some(at) = &args.at else {
        return Ok(());
    };
    check_at(
        at,
        &[
            ("css", args.css.is_some()),
            ("xpath", args.xpath.is_some()),
            ("text", args.text.is_some()),
            ("role", args.role.is_some()),
            ("testid", args.testid.is_some()),
            ("name", args.name.is_some()),
            ("within", args.within.is_some()),
            ("nth", args.nth.is_some()),
            ("image", args.image.is_some()),
            ("ocr", args.ocr.is_some()),
        ],
    )
}

/// Checks one explicit coordinate form.
///
/// Coordinates are a locator of their own, so any other locator or element
/// modifier would name a second target. Both coordinates must be able to
/// address a pixel inside a positive-sized viewport.
fn check_at(at: &AtArgs, combined: &[(&str, bool)]) -> Result<(), String> {
    if let Some((field, _)) = combined.iter().find(|(_, present)| *present) {
        return Err(format!(
            "invalid arguments: `at` cannot be combined with `{field}`; give explicit coordinates or a locator, not both"
        ));
    }
    for (name, value) in [("x", at.x), ("y", at.y)] {
        if !value.is_finite() || value < 0.0 {
            return Err(format!(
                "invalid arguments: `at.{name}` must be a finite number that is not negative"
            ));
        }
    }
    if let Some(viewport) = &at.viewport
        && (viewport.width == 0 || viewport.height == 0)
    {
        return Err(
            "invalid arguments: `at.viewport.width` and `at.viewport.height` must be at least 1"
                .to_string(),
        );
    }
    Ok(())
}

/// Warns that explicit coordinates are a fragile way to name a target.
///
/// Coordinates are not refused: `<canvas>`, WebGL and map controls have no DOM
/// node or accessibility node to name, so a coordinate click is the only way in.
/// Lint still says so, and says how to pin the step to one viewport, because a
/// coordinate goes stale whenever the layout or the window size changes.
fn coordinate_lint_warnings(args: &Value) -> Vec<String> {
    let Some(at) = args.get("at") else {
        return Vec::new();
    };
    let mut warnings = vec![
        "uses explicit coordinates `at`; coordinates are a last resort for content that has no DOM element or accessibility node (for example `<canvas>`) and they click the wrong place when the layout or viewport changes, so prefer `css`, `xpath`, `text`, `role` or `testid` when one can name the target".to_string(),
    ];
    if at.get("viewport").is_none() {
        warnings.push(
            "records no `at.viewport`; the step clicks at the live page size, so record the viewport the coordinates were measured at and the step will fail on a different size instead of clicking the wrong place".to_string(),
        );
    }
    warnings
}

/// The text `browser.type` sends.
///
/// `text` is the typing text unless `value` is also given; then `text` names
/// the element and `value` is what is typed.
fn type_text(args: &TypeArgs) -> Result<&str, String> {
    args.value.as_deref().or(args.text.as_deref()).ok_or_else(|| {
        "invalid arguments: `text` is required; give the text to type, or `value` when `text` names the element"
            .to_string()
    })
}

/// The target locator `browser.type` uses.
fn type_target(args: &TypeArgs) -> Result<ElementTarget, String> {
    let locator = if args.value.is_some() {
        Locator::from_args(
            &args.css,
            &args.xpath,
            &args.text,
            &args.role,
            &args.name,
            &args.testid,
        )?
    } else {
        Locator::from_args(
            &args.css,
            &args.xpath,
            &None,
            &args.role,
            &args.name,
            &args.testid,
        )?
    };
    ElementTarget::from_parts(locator, args.within.as_deref(), args.nth)
}

fn validate_type(args: &Value) -> Result<(), String> {
    let args: TypeArgs = parse_for_validate(args)?;
    check_timeout(args.timeout_ms)?;
    type_text(&args)?;
    if args.at.is_some() {
        return check_type_at(&args);
    }
    type_target(&args).map(|_| ())
}

/// The target locator of `browser.upload`.
fn upload_target(args: &UploadArgs) -> Result<ElementTarget, String> {
    let locator = Locator::from_args(
        &args.css,
        &args.xpath,
        &args.text,
        &args.role,
        &args.name,
        &args.testid,
    )?;
    ElementTarget::from_parts(locator, args.within.as_deref(), args.nth)
}

/// Checks the `files` list: every entry must name a path.
///
/// Whether the path exists is a run-time fact the browser reports, so the
/// static check only refuses the values no file can ever have.
fn check_files(files: &[String]) -> Result<(), String> {
    for (index, file) in files.iter().enumerate() {
        if file.trim().is_empty() {
            return Err(format!(
                "invalid arguments: `files[{index}]` must not be empty; give a file path, or pass `files: []` to clear the input"
            ));
        }
    }
    Ok(())
}

fn validate_upload(args: &Value) -> Result<(), String> {
    let args: UploadArgs = parse_for_validate(args)?;
    check_timeout(args.timeout_ms)?;
    upload_target(&args)?;
    check_files(&args.files)
}

/// The `at` checks of `browser.type`, shared by `da lint` and execution.
fn check_type_at(args: &TypeArgs) -> Result<(), String> {
    let Some(at) = &args.at else {
        return Ok(());
    };
    // With `at` there is no element for `text` to name, so both `text` and
    // `value` would claim to be the typed text.
    if args.text.is_some() && args.value.is_some() {
        return Err(
            "invalid arguments: with `at`, `text` is the text to type, so give `text` or `value`, not both"
                .to_string(),
        );
    }
    check_at(
        at,
        &[
            ("css", args.css.is_some()),
            ("xpath", args.xpath.is_some()),
            ("role", args.role.is_some()),
            ("testid", args.testid.is_some()),
            ("name", args.name.is_some()),
            ("within", args.within.is_some()),
            ("nth", args.nth.is_some()),
        ],
    )
}

fn validate_press(args: &Value) -> Result<(), String> {
    let args: PressArgs = parse_for_validate(args)?;
    KeyChord::parse(&args.key).map(|_| ())
}

fn validate_wait(args: &Value) -> Result<(), String> {
    let args: WaitArgs = parse_for_validate(args)?;
    check_timeout(args.timeout_ms)?;
    WaitTarget::from_args(&args).map(|_| ())
}

fn validate_screenshot(args: &Value) -> Result<(), String> {
    let args: ScreenshotArgs = parse_for_validate(args)?;
    if args.path.trim().is_empty() {
        return Err("invalid arguments: `path` must name the PNG file to write".to_string());
    }
    Ok(())
}

fn validate_read(args: &Value) -> Result<(), String> {
    let args: ReadArgs = parse_for_validate(args)?;
    check_timeout(args.timeout_ms)?;
    if args.image.is_some() || args.ocr.is_some() {
        return check_read_vision(&args);
    }
    let locator = Locator::from_args(
        &args.css,
        &args.xpath,
        &args.text,
        &args.role,
        &args.name,
        &args.testid,
    )?;
    ElementTarget::from_parts(locator, args.within.as_deref(), args.nth)?;
    if let Some(attribute) = &args.attribute
        && attribute.trim().is_empty()
    {
        return Err("invalid arguments: `attribute` must not be empty".to_string());
    }
    Ok(())
}

fn check_read_vision(args: &ReadArgs) -> Result<(), String> {
    if args.image.is_some() && args.ocr.is_some() {
        return Err(
            "invalid arguments: choose only one of `image` or `ocr` in `browser.read`".to_string(),
        );
    }
    for (field, present) in [
        ("css", args.css.is_some()),
        ("xpath", args.xpath.is_some()),
        ("text", args.text.is_some()),
        ("role", args.role.is_some()),
        ("testid", args.testid.is_some()),
        ("name", args.name.is_some()),
        ("within", args.within.is_some()),
        ("nth", args.nth.is_some()),
        ("attribute", args.attribute.is_some()),
    ] {
        if present {
            let kind = if args.image.is_some() { "image" } else { "ocr" };
            return Err(format!(
                "invalid arguments: `{kind}` cannot be combined with `{field}` in `browser.read`"
            ));
        }
    }
    if let Some(image) = &args.image {
        vision::validate_image_locator(image)?;
    }
    if let Some(ocr) = &args.ocr {
        vision::validate_ocr_locator(ocr, false)?;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum StorageTarget {
    Current,
    Origin(String),
}

fn normalize_storage_origin(raw: &str) -> Result<StorageTarget, String> {
    if raw == "current" {
        return Ok(StorageTarget::Current);
    }
    if raw.is_empty() || raw.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(format!(
            "invalid arguments: `local_storage` key `{raw}` must be `current` or an `http://` / `https://` origin"
        ));
    }
    let stripped = raw.strip_suffix('/').unwrap_or(raw);
    let authority = stripped
        .strip_prefix("http://")
        .or_else(|| stripped.strip_prefix("https://"))
        .ok_or_else(|| {
            format!(
                "invalid arguments: `local_storage` key `{raw}` must be `current` or an `http://` / `https://` origin"
            )
        })?;
    if authority.is_empty()
        || authority
            .chars()
            .any(|ch| matches!(ch, '/' | '?' | '#' | '@'))
    {
        return Err(format!(
            "invalid arguments: `local_storage` key `{raw}` must be an origin without path, query, or fragment"
        ));
    }
    Ok(StorageTarget::Origin(stripped.to_string()))
}

fn check_set_cookies(args: &SetCookiesArgs) -> Result<(), String> {
    if args.cookies.is_none() && args.local_storage.is_none() {
        return Err(
            "invalid arguments: `browser.set_cookies` requires at least one of `cookies` or `local_storage`"
                .to_string(),
        );
    }
    if let Some(cookies) = &args.cookies {
        check_cookie_list(cookies).map_err(|error| format!("invalid arguments: {error}"))?;
    }
    if let Some(storage) = &args.local_storage {
        check_local_storage(storage, true)
            .map_err(|error| format!("invalid arguments: {error}"))?;
    }
    Ok(())
}

/// Checks one `cookies` array, as given to `browser.set_cookies` or stored in a
/// storage-state file.
fn check_cookie_list(cookies: &[CookieArg]) -> Result<(), String> {
    if cookies.is_empty() {
        return Err("`cookies` must contain at least one cookie".to_string());
    }
    for (index, cookie) in cookies.iter().enumerate() {
        let label = format!("cookies[{index}]");
        if cookie.name.trim().is_empty() {
            return Err(format!("`{label}.name` must not be empty"));
        }
        if cookie.value.is_empty() {
            return Err(format!("`{label}.value` must not be empty"));
        }
        if cookie.url.is_none() && cookie.domain.is_none() {
            return Err(format!("`{label}` must specify `url` or `domain`"));
        }
        if let Some(url) = &cookie.url {
            if url.is_empty() || url.chars().any(char::is_whitespace) {
                return Err(format!(
                    "`{label}.url` must not be empty or contain whitespace"
                ));
            }
            let rest = url
                .strip_prefix("http://")
                .or_else(|| url.strip_prefix("https://"))
                .ok_or_else(|| format!("`{label}.url` must start with `http://` or `https://`"))?;
            if rest.is_empty() || rest.starts_with('/') {
                return Err(format!("`{label}.url` must include a host"));
            }
        }
        if let Some(domain) = &cookie.domain
            && (domain.trim().is_empty() || domain.chars().any(char::is_whitespace))
        {
            return Err(format!(
                "`{label}.domain` must not be empty or contain whitespace"
            ));
        }
        if let Some(path) = &cookie.path
            && (path.trim().is_empty() || path.chars().any(char::is_whitespace))
        {
            return Err(format!(
                "`{label}.path` must not be empty or contain whitespace"
            ));
        }
    }
    Ok(())
}

/// Checks one `local_storage` map. `allow_current` is false for a storage-state
/// file, which is applied before a page exists, so `current` means nothing there.
fn check_local_storage(
    storage: &BTreeMap<String, BTreeMap<String, String>>,
    allow_current: bool,
) -> Result<(), String> {
    if storage.is_empty() {
        return Err("`local_storage` must contain at least one origin entry".to_string());
    }
    for (origin, items) in storage {
        let target = normalize_storage_origin(origin)
            .map_err(|error| error.trim_start_matches("invalid arguments: ").to_string())?;
        if matches!(target, StorageTarget::Current) && !allow_current {
            return Err(format!(
                "`local_storage` key `{origin}` is not valid in a storage-state file; name the full `http://` or `https://` origin"
            ));
        }
        if items.is_empty() {
            return Err(format!(
                "`local_storage` for `{origin}` must contain at least one key"
            ));
        }
        for key in items.keys() {
            if key.is_empty() {
                return Err(format!(
                    "`local_storage` key for `{origin}` must not be empty"
                ));
            }
        }
    }
    Ok(())
}

/// Checks the content of a storage-state file after it was parsed.
fn check_storage_state(state: &StorageStateFile) -> Result<(), String> {
    if state.version != STORAGE_STATE_VERSION {
        return Err(format!(
            "unsupported `version` {}; this `da` reads version {STORAGE_STATE_VERSION}",
            state.version
        ));
    }
    if state.cookies.is_empty() && state.local_storage.is_empty() {
        return Err(
            "it contains neither `cookies` nor `local_storage`; save it with `browser.save_state` after signing in"
                .to_string(),
        );
    }
    if !state.cookies.is_empty() {
        check_cookie_list(&state.cookies)?;
    }
    if !state.local_storage.is_empty() {
        check_local_storage(&state.local_storage, false)?;
    }
    Ok(())
}

fn validate_set_cookies(args: &Value) -> Result<(), String> {
    let parsed: SetCookiesArgs = parse_for_validate(args)?;
    check_set_cookies(&parsed)
}

fn validate_save_state(args: &Value) -> Result<(), String> {
    let parsed: SaveStateArgs = parse_for_validate(args)?;
    if parsed.path.trim().is_empty() {
        return Err(
            "invalid arguments: `path` must name the storage-state file to write".to_string(),
        );
    }
    Ok(())
}

fn validate_switch_tab(args: &Value) -> Result<(), String> {
    let parsed: SwitchTabArgs = parse_for_validate(args)?;
    check_timeout(parsed.timeout_ms)?;
    for (field, value) in [
        ("url_contains", &parsed.url_contains),
        ("title_contains", &parsed.title_contains),
    ] {
        if let Some(text) = value
            && text.is_empty()
        {
            return Err(format!(
                "invalid arguments: `{field}` must not be empty; give the text the tab's {} contains",
                field.trim_end_matches("_contains")
            ));
        }
    }
    Ok(())
}

fn check_scroll_deltas(delta_x: Option<f64>, delta_y: Option<f64>) -> Result<(bool, bool), String> {
    for (name, val) in [("delta_x", delta_x), ("delta_y", delta_y)] {
        if let Some(v) = val
            && !v.is_finite()
        {
            return Err(format!(
                "invalid arguments: `{name}` must be a finite number"
            ));
        }
    }
    let has_delta = delta_x.is_some() || delta_y.is_some();
    let nonzero = delta_x.is_some_and(|v| v != 0.0) || delta_y.is_some_and(|v| v != 0.0);
    if has_delta && !nonzero {
        return Err(
            "invalid arguments: `delta_x` or `delta_y` must be non-zero when scrolling by delta"
                .to_string(),
        );
    }
    Ok((has_delta, nonzero))
}

fn has_scroll_locator_field(args: &ScrollArgs) -> bool {
    args.css.is_some()
        || args.xpath.is_some()
        || args.text.is_some()
        || args.role.is_some()
        || args.name.is_some()
        || args.testid.is_some()
        || args.within.is_some()
        || args.nth.is_some()
}

fn validate_scroll(args: &Value) -> Result<(), String> {
    let parsed: ScrollArgs = parse_for_validate(args)?;
    check_timeout(parsed.timeout_ms)?;
    let (has_delta, nonzero_delta) = check_scroll_deltas(parsed.delta_x, parsed.delta_y)?;
    if parsed.into_view == Some(false) {
        return Err(
            "invalid arguments: `into_view` only accepts `true`; omit it to scroll by delta"
                .to_string(),
        );
    }
    if let Some(at) = &parsed.at {
        check_at(
            at,
            &[
                ("css", parsed.css.is_some()),
                ("xpath", parsed.xpath.is_some()),
                ("text", parsed.text.is_some()),
                ("role", parsed.role.is_some()),
                ("testid", parsed.testid.is_some()),
                ("name", parsed.name.is_some()),
                ("within", parsed.within.is_some()),
                ("nth", parsed.nth.is_some()),
                ("into_view", parsed.into_view.is_some()),
            ],
        )?;
        if !has_delta || !nonzero_delta {
            return Err(
                "invalid arguments: `browser.scroll` with `at` requires a non-zero `delta_x` or `delta_y`"
                    .to_string(),
            );
        }
        return Ok(());
    }
    if has_scroll_locator_field(&parsed) {
        let locator = Locator::from_args(
            &parsed.css,
            &parsed.xpath,
            &parsed.text,
            &parsed.role,
            &parsed.name,
            &parsed.testid,
        )?;
        let _ = ElementTarget::from_parts(locator, parsed.within.as_deref(), parsed.nth)?;
        if parsed.into_view == Some(true) && has_delta {
            return Err(
                "invalid arguments: `browser.scroll` cannot combine `into_view: true` with `delta_x` or `delta_y`"
                    .to_string(),
            );
        }
        return Ok(());
    }
    if parsed.into_view.is_some() {
        return Err(
            "invalid arguments: `into_view` requires a target locator (`css`, `xpath`, `text`, `role`, or `testid`)"
                .to_string(),
        );
    }
    if !has_delta || !nonzero_delta {
        return Err(
            "invalid arguments: `browser.scroll` requires `delta_x` or `delta_y`, or a target locator"
                .to_string(),
        );
    }
    Ok(())
}

fn validate_hover(args: &Value) -> Result<(), String> {
    let parsed: HoverArgs = parse_for_validate(args)?;
    check_timeout(parsed.timeout_ms)?;
    if let Some(at) = &parsed.at {
        return check_at(
            at,
            &[
                ("css", parsed.css.is_some()),
                ("xpath", parsed.xpath.is_some()),
                ("text", parsed.text.is_some()),
                ("role", parsed.role.is_some()),
                ("testid", parsed.testid.is_some()),
                ("name", parsed.name.is_some()),
                ("within", parsed.within.is_some()),
                ("nth", parsed.nth.is_some()),
            ],
        );
    }
    let locator = Locator::from_args(
        &parsed.css,
        &parsed.xpath,
        &parsed.text,
        &parsed.role,
        &parsed.name,
        &parsed.testid,
    )?;
    let _ = ElementTarget::from_parts(locator, parsed.within.as_deref(), parsed.nth)?;
    Ok(())
}

fn validate_drag_endpoint(
    endpoint: &DragEndpointArgs,
    side: &str,
    allow_ref: bool,
) -> Result<(), String> {
    if let Some(ref_id) = &endpoint.ref_id {
        if !allow_ref {
            return Err(format!(
                "invalid arguments: `{side}.ref` is only available inside `da session`"
            ));
        }
        check_ref_id(ref_id).map_err(|err| format!("{side}: {err}"))?;
        for (field, present) in [
            ("css", endpoint.css.is_some()),
            ("xpath", endpoint.xpath.is_some()),
            ("text", endpoint.text.is_some()),
            ("role", endpoint.role.is_some()),
            ("testid", endpoint.testid.is_some()),
            ("name", endpoint.name.is_some()),
            ("within", endpoint.within.is_some()),
            ("nth", endpoint.nth.is_some()),
            ("at", endpoint.at.is_some()),
        ] {
            if present {
                return Err(format!(
                    "invalid arguments: `{side}.ref` cannot be combined with `{side}.{field}`"
                ));
            }
        }
        return Ok(());
    }
    if let Some(at) = &endpoint.at {
        return check_at(
            at,
            &[
                ("css", endpoint.css.is_some()),
                ("xpath", endpoint.xpath.is_some()),
                ("text", endpoint.text.is_some()),
                ("role", endpoint.role.is_some()),
                ("testid", endpoint.testid.is_some()),
                ("name", endpoint.name.is_some()),
                ("within", endpoint.within.is_some()),
                ("nth", endpoint.nth.is_some()),
            ],
        )
        .map_err(|err| format!("{side}: {err}"));
    }
    let locator = Locator::from_args(
        &endpoint.css,
        &endpoint.xpath,
        &endpoint.text,
        &endpoint.role,
        &endpoint.name,
        &endpoint.testid,
    )
    .map_err(|err| format!("{side}: {err}"))?;
    let _ = ElementTarget::from_parts(locator, endpoint.within.as_deref(), endpoint.nth)
        .map_err(|err| format!("{side}: {err}"))?;
    Ok(())
}

fn validate_drag(args: &Value) -> Result<(), String> {
    let parsed: DragArgs = parse_for_validate(args)?;
    check_timeout(parsed.timeout_ms)?;
    validate_drag_endpoint(&parsed.from, "from", false)?;
    validate_drag_endpoint(&parsed.to, "to", false)?;
    Ok(())
}

fn drag_lint_warnings(args: &Value) -> Vec<String> {
    let mut warnings = Vec::new();
    for side in ["from", "to"] {
        if let Some(endpoint) = args.get(side) {
            for warning in coordinate_lint_warnings(endpoint) {
                warnings.push(format!("`{side}` {warning}"));
            }
        }
    }
    warnings
}

fn validate_set_clipboard(args: &Value) -> Result<(), String> {
    let parsed: SetClipboardArgs = parse_for_validate(args)?;
    check_timeout(parsed.timeout_ms)?;
    Ok(())
}

fn validate_read_clipboard(args: &Value) -> Result<(), String> {
    let parsed: ReadClipboardArgs = parse_for_validate(args)?;
    check_timeout(parsed.timeout_ms)?;
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefScrollArgs {
    #[serde(rename = "ref")]
    ref_id: String,
    #[serde(default)]
    delta_x: Option<f64>,
    #[serde(default)]
    delta_y: Option<f64>,
    #[serde(default)]
    into_view: Option<bool>,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefClickArgs {
    #[serde(rename = "ref")]
    ref_id: String,
    #[serde(default)]
    button: MouseButton,
    #[serde(default = "default_click_count")]
    count: u32,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefSelectArgs {
    #[serde(rename = "ref")]
    ref_id: String,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    index: Option<u64>,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefClickWaitArgs {
    #[serde(rename = "ref")]
    ref_id: String,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefTypeArgs {
    #[serde(rename = "ref")]
    ref_id: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    value: Option<String>,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefReadArgs {
    #[serde(rename = "ref")]
    ref_id: String,
    #[serde(default)]
    attribute: Option<String>,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefUploadArgs {
    #[serde(rename = "ref")]
    ref_id: String,
    files: Vec<String>,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

fn has_ref_field(args: &Value) -> bool {
    args.as_object().is_some_and(|map| map.contains_key("ref"))
}

fn check_ref_id(ref_id: &str) -> Result<(), String> {
    if ref_id.trim().is_empty() {
        return Err("invalid arguments: `ref` must not be empty".to_string());
    }
    Ok(())
}

fn reject_click_select_fields(args: &Value) -> Result<(), String> {
    let Some(map) = args.as_object() else {
        return Ok(());
    };
    for field in ["value", "label", "index"] {
        if map.contains_key(field) {
            return Err(format!(
                "invalid arguments: `browser.click` does not accept `{field}`; to choose an option in a `<select>`, use `browser.select` with `{{\"ref\":\"...\",\"label\":\"...\"}}` (or `\"value\"`/`\"index\"`)"
            ));
        }
    }
    Ok(())
}

fn validate_click_session(args: &Value) -> Result<(), String> {
    reject_click_select_fields(args)?;
    if has_ref_field(args) {
        let parsed: RefClickArgs = parse_for_validate(args)?;
        check_ref_id(&parsed.ref_id)?;
        check_click_count(parsed.count)?;
        return check_timeout(parsed.timeout_ms);
    }
    validate_click(args)
}

fn validate_select_session(args: &Value) -> Result<(), String> {
    if has_ref_field(args) {
        let parsed: RefSelectArgs = parse_for_validate(args)?;
        check_ref_id(&parsed.ref_id)?;
        check_timeout(parsed.timeout_ms)?;
        parse_select_option(&parsed.value, &parsed.label, parsed.index)?;
        return Ok(());
    }
    validate_select(args)
}

fn validate_type_session(args: &Value) -> Result<(), String> {
    if has_ref_field(args) {
        let parsed: RefTypeArgs = parse_for_validate(args)?;
        check_ref_id(&parsed.ref_id)?;
        check_timeout(parsed.timeout_ms)?;
        match (&parsed.text, &parsed.value) {
            (Some(_), Some(_)) => {
                return Err(
                    "invalid arguments: give either `text` or `value` with `ref`, not both"
                        .to_string(),
                );
            }
            (None, None) => {
                return Err("invalid arguments: give `text` (or `value`) with `ref`".to_string());
            }
            _ => {}
        }
        return Ok(());
    }
    validate_type(args)
}

fn validate_upload_session(args: &Value) -> Result<(), String> {
    if has_ref_field(args) {
        let parsed: RefUploadArgs = parse_for_validate(args)?;
        check_ref_id(&parsed.ref_id)?;
        check_timeout(parsed.timeout_ms)?;
        return check_files(&parsed.files);
    }
    validate_upload(args)
}

fn validate_wait_session(args: &Value) -> Result<(), String> {
    if has_ref_field(args) {
        let parsed: RefClickWaitArgs = parse_for_validate(args)?;
        check_ref_id(&parsed.ref_id)?;
        return check_timeout(parsed.timeout_ms);
    }
    validate_wait(args)
}

fn validate_read_session(args: &Value) -> Result<(), String> {
    if has_ref_field(args) {
        let parsed: RefReadArgs = parse_for_validate(args)?;
        check_ref_id(&parsed.ref_id)?;
        check_timeout(parsed.timeout_ms)?;
        if let Some(attribute) = &parsed.attribute
            && attribute.trim().is_empty()
        {
            return Err("invalid arguments: `attribute` must not be empty".to_string());
        }
        return Ok(());
    }
    validate_read(args)
}

fn validate_scroll_session(args: &Value) -> Result<(), String> {
    if has_ref_field(args) {
        let parsed: RefScrollArgs = parse_for_validate(args)?;
        check_ref_id(&parsed.ref_id)?;
        check_timeout(parsed.timeout_ms)?;
        let (has_delta, _) = check_scroll_deltas(parsed.delta_x, parsed.delta_y)?;
        if parsed.into_view == Some(false) {
            return Err(
                "invalid arguments: `into_view` only accepts `true`; omit it to scroll by delta"
                    .to_string(),
            );
        }
        if parsed.into_view == Some(true) && has_delta {
            return Err(
                "invalid arguments: `browser.scroll` cannot combine `into_view: true` with `delta_x` or `delta_y`"
                    .to_string(),
            );
        }
        return Ok(());
    }
    validate_scroll(args)
}

fn validate_hover_session(args: &Value) -> Result<(), String> {
    if has_ref_field(args) {
        let parsed: RefClickWaitArgs = parse_for_validate(args)?;
        check_ref_id(&parsed.ref_id)?;
        return check_timeout(parsed.timeout_ms);
    }
    validate_hover(args)
}

fn validate_drag_session(args: &Value) -> Result<(), String> {
    let parsed: DragArgs = parse_for_validate(args)?;
    check_timeout(parsed.timeout_ms)?;
    validate_drag_endpoint(&parsed.from, "from", true)?;
    validate_drag_endpoint(&parsed.to, "to", true)?;
    if (parsed.from.ref_id.is_some() || parsed.to.ref_id.is_some()) && parsed.dialog.is_some() {
        return Err(
            "invalid arguments: `dialog` cannot be combined with `from.ref` or `to.ref` in `da session`"
                .to_string(),
        );
    }
    Ok(())
}

/// Returns the active [`BrowserSession`] inside the case's [`BrowserSessionPool`]
/// without verifying current tab liveness (used by `browser.switch_tab` when
/// recovering away from a closed tab).
fn raw_session(sessions: &mut Sessions) -> Result<&mut BrowserSession, StepError> {
    let pool = sessions
        .get::<BrowserSessionPool>(SESSION_KIND)
        .map_err(StepError::Execution)?
        .ok_or_else(|| {
            StepError::Execution(
                "no browser session is open; run `browser.open` before this step".to_string(),
            )
        })?;
    let browser = pool.active_mut().ok_or_else(|| {
        StepError::Execution(
            "no browser context is currently open; run `browser.open` before this step".to_string(),
        )
    })?;
    browser.snapshot_pending = true;
    Ok(browser)
}

/// Returns the active [`BrowserSession`], opening a default headless context
/// when `browser.set_cookies` or `browser.mock` runs before `browser.open`.
fn active_or_default_session(
    sessions: &mut Sessions,
    interactive: bool,
) -> Result<&mut BrowserSession, StepError> {
    let launch_detached = interactive && !sessions.is_host_owned();
    let pool = sessions
        .get_or_create(SESSION_KIND, || {
            BrowserSessionPool::open_default(launch_detached)
        })
        .map_err(StepError::Environment)?;
    if pool.active_mut().is_none() {
        let default_ctx =
            BrowserSession::open_default(launch_detached).map_err(StepError::Environment)?;
        pool.insert_and_activate(DEFAULT_CONTEXT_NAME.to_string(), default_ctx);
    }
    pool.active_mut().ok_or_else(|| {
        StepError::Execution(
            "no browser context is currently open; run `browser.open` before this step".to_string(),
        )
    })
}

/// Returns the case's browser session after ensuring its current tab target is
/// alive and not already terminated by a queued event.
fn session(sessions: &mut Sessions) -> Result<&mut BrowserSession, StepError> {
    let browser = raw_session(sessions)?;
    browser.ensure_target_ready()?;
    browser.ensure_current_page_origin_allowed()?;
    Ok(browser)
}

fn run_open(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let raw = args;
    let args: OpenArgs = parse(raw)?;
    check_open(raw, &args).map_err(StepError::InvalidArguments)?;
    let context_name = args
        .context
        .as_deref()
        .unwrap_or(DEFAULT_CONTEXT_NAME)
        .to_string();
    let connect_target = args
        .connect
        .as_deref()
        .map(ConnectTarget::parse)
        .transpose()
        .map_err(StepError::InvalidArguments)?;
    let normalized_origins = args
        .allowed_origins
        .as_deref()
        .map(normalize_allowed_origins)
        .transpose()
        .map_err(StepError::InvalidArguments)?;
    if let Some(origins) = &normalized_origins {
        check_origin_against_allowlist(&args.url, origins)?;
    }
    // The state file is read before the browser starts, so a missing or
    // malformed file fails closed without leaving a browser behind.
    let storage_state = match args.storage_state.as_deref() {
        Some(raw_path) => {
            let path = resolve_path(raw_path, sessions);
            Some(load_storage_state(&path)?)
        }
        None => None,
    };
    let existing_connect = sessions
        .get::<BrowserSessionPool>(SESSION_KIND)
        .map_err(StepError::Execution)?
        .and_then(|pool| pool.context_mut(&context_name))
        .map(|s| s.connect.clone());
    let existing = existing_connect.is_some();
    let connect = match (&connect_target, &existing_connect) {
        (Some(ConnectTarget::Auto), Some(Some(already))) => {
            Some(Endpoint::parse(already).map_err(StepError::Environment)?)
        }
        (Some(target), _) => Some(target.resolve().map_err(StepError::Environment)?),
        (None, _) => None,
    };
    let interactive = sessions.is_interactive();
    // A daemon-hosted session owns the browser directly inside its long-lived
    // process, so it must not pay the per-launch PowerShell `Start-Process`
    // isolation used by short-lived standalone CLI invocations.
    let launch_detached = interactive && !sessions.is_host_owned();
    let initial_origins = normalized_origins.clone().unwrap_or_default();
    let pool = sessions
        .get_or_create(SESSION_KIND, || Ok(BrowserSessionPool::new()))
        .map_err(StepError::Environment)?;
    if existing {
        if let Some(session) = pool.context_mut(&context_name) {
            session.ensure_same_options(&args, connect.as_ref(), normalized_origins.as_deref())?;
        }
        pool.mark_active(&context_name);
    } else {
        let new_session =
            BrowserSession::open(&args, connect.as_ref(), initial_origins, launch_detached)
                .map_err(StepError::Environment)?;
        pool.insert_and_activate(context_name.clone(), new_session);
    }
    let session = pool.context_mut(&context_name).ok_or_else(|| {
        StepError::Execution(format!(
            "browser context `{context_name}` is no longer available"
        ))
    })?;
    if existing {
        session.ensure_target_ready()?;
        if let Some(attribute) = &args.testid_attribute {
            session.testid_attribute = attribute.clone();
        }
    }
    let mut dialog = DialogContext::from_arg(args.dialog.as_ref());
    session.snapshot_pending = true;
    if let Some(state) = &storage_state {
        session.apply_storage_state(
            state,
            Deadline::after(Duration::from_millis(args.timeout_ms)),
            &mut dialog,
        )?;
    }
    let (url, title) = session.navigate(
        &args.url,
        Duration::from_millis(args.timeout_ms),
        &mut dialog,
    )?;
    Ok(attach_dialog(
        json!({ "url": url, "title": title }),
        &mut dialog,
    ))
}

fn run_switch_context(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: SwitchContextArgs = parse(args)?;
    validate_context_name(&args.context).map_err(StepError::InvalidArguments)?;
    let pool = sessions
        .get::<BrowserSessionPool>(SESSION_KIND)
        .map_err(StepError::Execution)?
        .ok_or_else(|| {
            StepError::Execution(
                "no browser session is open; run `browser.open` before `browser.switch_context`"
                    .to_string(),
            )
        })?;
    let ctx = pool.switch_context(&args.context)?;
    ctx.snapshot_pending = true;
    let (url, title) =
        ctx.current_url_and_title(Deadline::after(Duration::from_millis(DEFAULT_TIMEOUT_MS)))?;
    Ok(json!({
        "context": args.context,
        "url": url,
        "title": title,
    }))
}

fn run_close_context(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if args.get("context").is_some_and(Value::is_null) {
        return Err(StepError::InvalidArguments(
            "invalid arguments: `context` must be a non-empty ASCII string like `reg`".to_string(),
        ));
    }
    let args: CloseContextArgs = parse(args)?;
    if let Some(ctx) = &args.context {
        validate_context_name(ctx).map_err(StepError::InvalidArguments)?;
    }
    let pool = sessions
        .get::<BrowserSessionPool>(SESSION_KIND)
        .map_err(StepError::Execution)?
        .ok_or_else(|| {
            StepError::Execution(
                "no browser session is open; run `browser.open` before `browser.close_context`"
                    .to_string(),
            )
        })?;
    let target_name = match args.context {
        Some(name) => name,
        None => pool
            .active_name()
            .ok_or_else(|| {
                StepError::Execution(
                    "no browser context is currently open; run `browser.open` first".to_string(),
                )
            })?
            .to_string(),
    };
    let Some(mut removed) = pool.remove(&target_name) else {
        let open = pool.open_context_names();
        let detail = if open.is_empty() {
            "no browser contexts are currently open; run `browser.open` first".to_string()
        } else {
            format!(
                "browser context `{target_name}` is not open; open contexts are: {}",
                open.join(", ")
            )
        };
        return Err(StepError::Execution(detail));
    };
    let active_after = pool.active_name().map(str::to_string);
    if let Some(next_active) = pool.active_mut() {
        next_active.snapshot_pending = true;
    }
    removed.close().map_err(StepError::Environment)?;
    Ok(json!({
        "closed": target_name,
        "active_context": active_after,
    }))
}

fn run_click(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    reject_click_select_fields(args).map_err(StepError::InvalidArguments)?;
    if has_ref_field(args) {
        if !sessions.is_interactive() {
            return Err(StepError::InvalidArguments(
                "invalid arguments: `ref` is only available inside `da session`".to_string(),
            ));
        }
        let parsed: RefClickArgs = parse(args)?;
        check_ref_id(&parsed.ref_id).map_err(StepError::InvalidArguments)?;
        check_click_count(parsed.count).map_err(StepError::InvalidArguments)?;
        check_timeout(parsed.timeout_ms).map_err(StepError::InvalidArguments)?;
        let deadline = Deadline::after(Duration::from_millis(parsed.timeout_ms));
        let mut dialog = DialogContext::fail_fast();
        let session = session(sessions)?;
        let target_desc = format!("ref `{}`", parsed.ref_id);
        let actionable = session.locate_ref_actionable(&parsed.ref_id, deadline, &mut dialog)?;
        return click_actionable(
            session,
            &target_desc,
            actionable,
            parsed.button,
            parsed.count,
            deadline,
            &mut dialog,
        );
    }
    let args: ClickArgs = parse(args)?;
    check_timeout(args.timeout_ms).map_err(StepError::InvalidArguments)?;
    check_click_count(args.count).map_err(StepError::InvalidArguments)?;
    if let Some(at) = &args.at {
        check_click_at(&args).map_err(StepError::InvalidArguments)?;
        let interactive = sessions.is_interactive();
        let deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
        let mut dialog = DialogContext::from_arg(args.dialog.as_ref());
        let session = session(sessions)?;
        return click_at(
            session,
            at,
            args.button,
            args.count,
            interactive,
            deadline,
            &mut dialog,
        );
    }
    if args.image.is_some() || args.ocr.is_some() {
        check_click_vision(&args).map_err(StepError::InvalidArguments)?;
        let deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
        let mut dialog = DialogContext::from_arg(args.dialog.as_ref());
        if let Some(image) = &args.image {
            let template_path = resolve_path(&image.path, sessions);
            let session = session(sessions)?;
            return click_visual_image(
                session,
                &template_path,
                image,
                args.button,
                args.count,
                deadline,
                &mut dialog,
            );
        }
        if let Some(ocr_loc) = &args.ocr {
            let session = session(sessions)?;
            return click_visual_ocr(
                session,
                ocr_loc,
                args.button,
                args.count,
                deadline,
                &mut dialog,
            );
        }
    }
    let locator = Locator::from_args(
        &args.css,
        &args.xpath,
        &args.text,
        &args.role,
        &args.name,
        &args.testid,
    )
    .map_err(StepError::InvalidArguments)?;
    let target = ElementTarget::from_parts(locator, args.within.as_deref(), args.nth)
        .map_err(StepError::InvalidArguments)?;
    let deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
    let mut dialog = DialogContext::from_arg(args.dialog.as_ref());
    let session = session(sessions)?;
    let target_desc = target.describe_with(&session.testid_attribute);
    let actionable = session.locate_actionable_target(&target, deadline, &mut dialog)?;
    click_actionable(
        session,
        &target_desc,
        actionable,
        args.button,
        args.count,
        deadline,
        &mut dialog,
    )
}

fn click_actionable(
    session: &mut BrowserSession,
    target_desc: &str,
    actionable: ActionableTarget,
    button: MouseButton,
    count: u32,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    let bounds = bounds_from_actionable(&actionable, (session.width, session.height));
    let located = actionable.located;
    let (x, y) = (actionable.x, actionable.y);
    // Omit a preceding `mouseMoved`: in Chromium `--headless=new`, `mouseMoved`
    // waits for `BeginMainFrame` and can hang on a backgrounded tab (for example
    // right after an earlier click opened a new foreground tab).
    let cdp_button = button.as_cdp();
    let mask = button.buttons_mask();
    for click_index in 1..=count {
        for (event_type, buttons) in [("mousePressed", mask), ("mouseReleased", 0)] {
            session.dispatch(
                target_desc,
                "Input.dispatchMouseEvent",
                json!({
                    "type": event_type,
                    "x": x,
                    "y": y,
                    "button": cdp_button,
                    "buttons": buttons,
                    "clickCount": click_index,
                }),
                "click",
                deadline,
                dialog,
            )?;
        }
    }
    settle_post_click_frames(session, deadline, dialog)?;
    session.last_target_bounds = Some(bounds);
    // A click may navigate, which detaches the element. The click itself
    // succeeded, so a text that can no longer be read is not a failure unless
    // an unhandled JavaScript dialog opened.
    let text = match session.run_on(
        target_desc,
        &located,
        TEXT_BODY,
        "read the text of",
        deadline,
        dialog,
    ) {
        Ok(value) => value.as_str().map(str::to_string),
        Err(error) if dialog.is_fail_fast_triggered() => return Err(error),
        Err(_) => None,
    };
    let result = match text {
        Some(text) if !text.trim().is_empty() => json!({ "text": text.trim() }),
        _ => json!({}),
    };
    session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
    Ok(attach_dialog(result, dialog))
}

fn run_select(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if has_ref_field(args) {
        if !sessions.is_interactive() {
            return Err(StepError::InvalidArguments(
                "invalid arguments: `ref` is only available inside `da session`".to_string(),
            ));
        }
        let parsed: RefSelectArgs = parse(args)?;
        check_ref_id(&parsed.ref_id).map_err(StepError::InvalidArguments)?;
        check_timeout(parsed.timeout_ms).map_err(StepError::InvalidArguments)?;
        let option = parse_select_option(&parsed.value, &parsed.label, parsed.index)
            .map_err(StepError::InvalidArguments)?;
        let deadline = Deadline::after(Duration::from_millis(parsed.timeout_ms));
        let mut dialog = DialogContext::fail_fast();
        let session = session(sessions)?;
        let target_desc = format!("ref `{}`", parsed.ref_id);
        let actionable = session.locate_ref_actionable(&parsed.ref_id, deadline, &mut dialog)?;
        return select_actionable(
            session,
            &target_desc,
            actionable,
            &option,
            deadline,
            &mut dialog,
        );
    }
    let args: SelectArgs = parse(args)?;
    check_timeout(args.timeout_ms).map_err(StepError::InvalidArguments)?;
    let option = parse_select_option(&args.value, &args.label, args.index)
        .map_err(StepError::InvalidArguments)?;
    let locator = Locator::from_args(
        &args.css,
        &args.xpath,
        &args.text,
        &args.role,
        &args.name,
        &args.testid,
    )
    .map_err(StepError::InvalidArguments)?;
    let target = ElementTarget::from_parts(locator, args.within.as_deref(), args.nth)
        .map_err(StepError::InvalidArguments)?;
    let deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
    let mut dialog = DialogContext::from_arg(args.dialog.as_ref());
    let session = session(sessions)?;
    let target_desc = target.describe_with(&session.testid_attribute);
    let actionable = session.locate_actionable_target(&target, deadline, &mut dialog)?;
    select_actionable(
        session,
        &target_desc,
        actionable,
        &option,
        deadline,
        &mut dialog,
    )
}

fn select_actionable(
    session: &mut BrowserSession,
    target_desc: &str,
    actionable: ActionableTarget,
    option: &SelectOption,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    let bounds = bounds_from_actionable(&actionable, (session.width, session.height));
    let (mode_js, target_js) = match option {
        SelectOption::Value(v) => ("\"value\"", json_string(v)),
        SelectOption::Label(l) => ("\"label\"", json_string(l)),
        SelectOption::Index(i) => ("\"index\"", i.to_string()),
    };
    let body = format!(
        r#"if (!el || !el.tagName || el.tagName.toLowerCase() !== 'select') {{
  return {{ ok: false, error: 'not_select', tag: el && el.tagName ? el.tagName.toLowerCase() : 'none' }};
}}
if (el.disabled) {{
  return {{ ok: false, error: 'disabled' }};
}}
var norm = function (s) {{
  return String(s === null || s === undefined ? '' : s).replace(/\s+/g, ' ').trim();
}};
var mode = {mode_js};
var wanted = {target_js};
var opts = el.options;
var matchedIndex = -1;
if (mode === 'index') {{
  if (wanted < 0 || wanted >= opts.length) {{
    return {{ ok: false, error: 'index_out_of_range', count: opts.length }};
  }}
  matchedIndex = wanted;
}} else if (mode === 'value') {{
  for (var i = 0; i < opts.length; i++) {{
    if (opts[i].value === wanted) {{ matchedIndex = i; break; }}
  }}
}} else if (mode === 'label') {{
  var wantedNorm = norm(wanted);
  for (var j = 0; j < opts.length; j++) {{
    var lbl = norm(opts[j].label || opts[j].textContent);
    if (lbl === wantedNorm) {{ matchedIndex = j; break; }}
  }}
}}
if (matchedIndex < 0) {{
  var available = [];
  for (var k = 0; k < Math.min(opts.length, 10); k++) {{
    available.push(opts[k].value + ' (' + norm(opts[k].label || opts[k].textContent) + ')');
  }}
  return {{ ok: false, error: 'option_not_found', count: opts.length, available: available }};
}}
var opt = opts[matchedIndex];
if (opt.disabled || (opt.parentElement && opt.parentElement.tagName === 'OPTGROUP' && opt.parentElement.disabled)) {{
  return {{ ok: false, error: 'option_disabled', value: opt.value, label: norm(opt.label || opt.textContent), index: matchedIndex }};
}}
if (typeof el.focus === 'function') el.focus();
el.selectedIndex = matchedIndex;
opt.selected = true;
el.dispatchEvent(new Event('input', {{ bubbles: true, composed: true }}));
el.dispatchEvent(new Event('change', {{ bubbles: true }}));
return {{
  ok: true,
  value: opt.value,
  label: norm(opt.label || opt.textContent),
  index: matchedIndex
}};"#
    );
    let raw = session.run_on(
        target_desc,
        &actionable.located,
        &body,
        "select an option on",
        deadline,
        dialog,
    )?;
    if raw.get("ok").and_then(Value::as_bool) != Some(true) {
        let code = raw
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let reason = match code {
            "not_select" => {
                let tag = raw.get("tag").and_then(Value::as_str).unwrap_or("unknown");
                format!("the matched element is `<{tag}>`, not `<select>`")
            }
            "disabled" => "the `<select>` element is disabled".to_string(),
            "index_out_of_range" => {
                let count = raw.get("count").and_then(Value::as_u64).unwrap_or(0);
                format!("option index is out of range for `<select>` with {count} option(s)")
            }
            "option_disabled" => {
                let lbl = raw.get("label").and_then(Value::as_str).unwrap_or_default();
                format!("the matched option `{lbl}` is disabled")
            }
            "option_not_found" => {
                let avail: Vec<&str> = raw
                    .get("available")
                    .and_then(Value::as_array)
                    .map(|items| items.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                if avail.is_empty() {
                    "no `<option>` matched (the `<select>` has no options)".to_string()
                } else {
                    format!(
                        "no `<option>` matched; available options: {}",
                        avail.join(", ")
                    )
                }
            }
            other => format!("unexpected select failure `{other}`"),
        };
        return Err(action_error(target_desc, "select an option on", &reason));
    }
    session.last_target_bounds = Some(bounds);
    session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
    let value = raw
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let label = raw
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let index = raw.get("index").and_then(Value::as_u64).unwrap_or(0);
    Ok(attach_dialog(
        json!({
            "value": value,
            "label": label,
            "index": index,
        }),
        dialog,
    ))
}

fn run_mock(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let parsed: mock::MockArgs = parse(args)?;
    let command = mock::compile_mock_args(&parsed).map_err(StepError::InvalidArguments)?;
    let interactive = sessions.is_interactive();
    let session = active_or_default_session(sessions, interactive)?;
    session.ensure_target_ready()?;
    let deadline = Deadline::after(Duration::from_millis(DEFAULT_TIMEOUT_MS));
    let mut dialog = DialogContext::fail_fast();
    if let Some(connection) = session.connection.as_mut()
        && !session.mock_rules.is_empty()
    {
        session.mock_rules = connection.fetch_mock_rules().to_vec();
    }
    match command {
        mock::MockCommand::Clear => {
            let cleared = session.mock_rules.len();
            session.mock_rules.clear();
            session.disable_fetch_mocks(deadline, &mut dialog)?;
            Ok(json!({
                "active_rules": 0,
                "cleared": cleared,
            }))
        }
        mock::MockCommand::Add(rule) => {
            if session.mock_rules.len() >= mock::MAX_ACTIVE_RULES {
                return Err(StepError::Execution(format!(
                    "`browser.mock` already has {} active rules; clear existing rules with `clear: true` before adding more",
                    mock::MAX_ACTIVE_RULES
                )));
            }
            session.mock_rules.push(rule);
            let rule_index = session.mock_rules.len() - 1;
            session.sync_fetch_mocks(deadline, &mut dialog)?;
            Ok(json!({
                "active_rules": session.mock_rules.len(),
                "rule_index": rule_index,
            }))
        }
    }
}

fn run_type(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if has_ref_field(args) {
        if !sessions.is_interactive() {
            return Err(StepError::InvalidArguments(
                "invalid arguments: `ref` is only available inside `da session`".to_string(),
            ));
        }
        validate_type_session(args).map_err(StepError::InvalidArguments)?;
        let parsed: RefTypeArgs = parse(args)?;
        let text = parsed
            .value
            .or(parsed.text)
            .ok_or_else(|| StepError::InvalidArguments("missing typing text".to_string()))?;
        let deadline = Deadline::after(Duration::from_millis(parsed.timeout_ms));
        let mut dialog = DialogContext::fail_fast();
        let session = session(sessions)?;
        let target_desc = format!("ref `{}`", parsed.ref_id);
        let actionable = session.locate_ref_actionable(&parsed.ref_id, deadline, &mut dialog)?;
        let bounds = bounds_from_actionable(&actionable, (session.width, session.height));
        let res = type_actionable(
            session,
            &target_desc,
            &actionable.located,
            &text,
            deadline,
            &mut dialog,
        )?;
        session.last_target_bounds = Some(bounds);
        return Ok(res);
    }
    let args: TypeArgs = parse(args)?;
    check_timeout(args.timeout_ms).map_err(StepError::InvalidArguments)?;
    let text = type_text(&args)
        .map_err(StepError::InvalidArguments)?
        .to_string();
    let deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
    let mut dialog = DialogContext::from_arg(args.dialog.as_ref());
    if let Some(at) = &args.at {
        check_type_at(&args).map_err(StepError::InvalidArguments)?;
        let interactive = sessions.is_interactive();
        let session = session(sessions)?;
        return type_at(session, at, &text, interactive, deadline, &mut dialog);
    }
    let target = type_target(&args).map_err(StepError::InvalidArguments)?;
    let session = session(sessions)?;
    let target_desc = target.describe_with(&session.testid_attribute);
    let actionable = session.locate_actionable_target(&target, deadline, &mut dialog)?;
    let bounds = bounds_from_actionable(&actionable, (session.width, session.height));
    let res = type_actionable(
        session,
        &target_desc,
        &actionable.located,
        &text,
        deadline,
        &mut dialog,
    )?;
    session.last_target_bounds = Some(bounds);
    Ok(res)
}

/// Classifies `el` (and `document.activeElement`) for `type_actionable`:
/// - `host`: HTML temporal `<input>` (`date`, `time`, `datetime-local`, `month`, `week`)
/// - `spinbutton`: UA shadow spinbutton inside a temporal `<input>`
/// - `editable`: native `<input>`, `<textarea>`, `contenteditable`, or a wrapper whose
///   focused `activeElement` is native-editable (uses fast `Input.insertText`)
/// - `non_editable`: non-editable key-driven target such as a web terminal `<div>` or
///   canvas widget where Chromium ignores `Input.insertText` (uses `Input.dispatchKeyEvent`)
const TYPE_TARGET_INSPECT_BODY: &str = r#"if (!el || el.nodeType !== 1) return { kind: 'editable' };
var temporalTypes = { date: 1, time: 1, 'datetime-local': 1, month: 1, week: 1 };
var tag = el.tagName ? el.tagName.toUpperCase() : '';
if (tag === 'INPUT') {
  var ty = String(el.type || '').toLowerCase();
  if (temporalTypes[ty]) return { kind: 'host', input_type: ty };
  return { kind: 'editable' };
}
if (tag === 'TEXTAREA' || el.isContentEditable) {
  return { kind: 'editable' };
}
var root = typeof el.getRootNode === 'function' ? el.getRootNode() : null;
while (root && root.nodeType === 11 && root.host) {
  var host = root.host;
  var hTag = host.tagName ? host.tagName.toUpperCase() : '';
  if (hTag === 'INPUT' && !host.shadowRoot) {
    var hTy = String(host.type || '').toLowerCase();
    if (temporalTypes[hTy]) return { kind: 'spinbutton', input_type: hTy };
  }
  root = typeof host.getRootNode === 'function' ? host.getRootNode() : null;
}
var doc = el.ownerDocument || document;
var active = doc ? doc.activeElement : null;
while (active && active.shadowRoot && active.shadowRoot.activeElement) {
  active = active.shadowRoot.activeElement;
}
if (active && active.nodeType === 1) {
  var aTag = active.tagName ? active.tagName.toUpperCase() : '';
  if (aTag === 'INPUT' || aTag === 'TEXTAREA' || active.isContentEditable) {
    return { kind: 'editable' };
  }
}
return { kind: 'non_editable' };"#;

fn max_days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap =
                (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
            if leap { 29 } else { 28 }
        }
        _ => 0,
    }
}

fn parse_u32_exact(s: &str, min_len: usize, max_len: usize) -> Option<u32> {
    if s.len() < min_len || s.len() > max_len || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

fn normalize_date_value(raw: &str) -> Option<String> {
    let s = raw.trim();
    let (year, month, day) = if let Some((a, rest)) = s.split_once('-') {
        let (b, c) = rest.split_once('-')?;
        (
            parse_u32_exact(a, 4, 4)?,
            parse_u32_exact(b, 1, 2)?,
            parse_u32_exact(c, 1, 2)?,
        )
    } else if let Some((a, rest)) = s.split_once('/') {
        let (b, c) = rest.split_once('/')?;
        if a.len() == 4 {
            (
                parse_u32_exact(a, 4, 4)?,
                parse_u32_exact(b, 1, 2)?,
                parse_u32_exact(c, 1, 2)?,
            )
        } else {
            (
                parse_u32_exact(c, 4, 4)?,
                parse_u32_exact(a, 1, 2)?,
                parse_u32_exact(b, 1, 2)?,
            )
        }
    } else {
        return None;
    };
    if year == 0 || !(1..=12).contains(&month) || day == 0 || day > max_days_in_month(year, month) {
        return None;
    }
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

fn normalize_time_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    let (body, meridiem) = if let Some(rest) = upper
        .strip_suffix("AM")
        .or_else(|| upper.strip_suffix("A.M."))
    {
        (rest.trim_end(), Some(false))
    } else if let Some(rest) = upper
        .strip_suffix("PM")
        .or_else(|| upper.strip_suffix("P.M."))
    {
        (rest.trim_end(), Some(true))
    } else {
        (upper.as_str(), None)
    };
    let parts: Vec<&str> = body.split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return None;
    }
    let mut hour = parse_u32_exact(parts[0], 1, 2)?;
    let minute = parse_u32_exact(parts[1], 2, 2)?;
    let second = if parts.len() == 3 {
        Some(parse_u32_exact(parts[2], 2, 2)?)
    } else {
        None
    };
    if minute > 59 || second.is_some_and(|sec| sec > 59) {
        return None;
    }
    if let Some(is_pm) = meridiem {
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour = match (is_pm, hour) {
            (false, 12) => 0,
            (true, 12) => 12,
            (true, h) => h + 12,
            (false, h) => h,
        };
    } else if hour > 23 {
        return None;
    }
    match second {
        Some(sec) if sec > 0 => Some(format!("{hour:02}:{minute:02}:{sec:02}")),
        _ => Some(format!("{hour:02}:{minute:02}")),
    }
}

/// Normalizes a user-supplied temporal string into the canonical HTML `<input>` value
/// format (`YYYY-MM-DD`, `HH:MM[:SS]`, `YYYY-MM-DDTHH:MM[:SS]`, `YYYY-MM`, `YYYY-Www`).
fn normalize_temporal_input_value(input_type: &str, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    match input_type {
        "date" => normalize_date_value(trimmed),
        "time" => normalize_time_value(trimmed),
        "datetime-local" => {
            let (date_part, time_part) = trimmed
                .split_once('T')
                .or_else(|| trimmed.split_once('t'))
                .or_else(|| trimmed.split_once(' '))?;
            let date = normalize_date_value(date_part)?;
            let time = normalize_time_value(time_part)?;
            Some(format!("{date}T{time}"))
        }
        "month" => {
            let (y, m) = trimmed.split_once('-')?;
            let year = parse_u32_exact(y, 4, 4)?;
            let month = parse_u32_exact(m, 1, 2)?;
            if year == 0 || !(1..=12).contains(&month) {
                return None;
            }
            Some(format!("{year:04}-{month:02}"))
        }
        "week" => {
            let (y, w) = trimmed
                .split_once("-W")
                .or_else(|| trimmed.split_once("-w"))?;
            let year = parse_u32_exact(y, 4, 4)?;
            let week = parse_u32_exact(w, 1, 2)?;
            if year == 0 || !(1..=53).contains(&week) {
                return None;
            }
            Some(format!("{year:04}-W{week:02}"))
        }
        _ => None,
    }
}

fn set_temporal_input_script(normalized: &str) -> String {
    format!(
        r#"if (!el || el.nodeType !== 1) return {{ ok: false, reason: 'detached' }};
var target = el;
var tag = target.tagName ? target.tagName.toUpperCase() : '';
if (tag !== 'INPUT') {{
  var root = typeof target.getRootNode === 'function' ? target.getRootNode() : null;
  while (root && root.nodeType === 11 && root.host) {{
    var host = root.host;
    if (host.tagName && host.tagName.toUpperCase() === 'INPUT' && !host.shadowRoot) {{
      target = host;
      break;
    }}
    root = typeof host.getRootNode === 'function' ? host.getRootNode() : null;
  }}
}}
if (!target || !target.tagName || target.tagName.toUpperCase() !== 'INPUT') {{
  return {{ ok: false, reason: 'not_input' }};
}}
var isDisabled = false;
try {{
  isDisabled = target.matches(':disabled');
}} catch (e) {{
  isDisabled = Boolean(target.disabled);
}}
if (isDisabled) {{
  return {{ ok: false, reason: 'disabled' }};
}}
if (target.readOnly) {{
  return {{ ok: false, reason: 'readonly' }};
}}
var wanted = {};
var prev = String(target.value || '');
var desc = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
var setValue = function (val) {{
  if (desc && typeof desc.set === 'function') {{
    desc.set.call(target, val);
  }} else {{
    target.value = val;
  }}
}};
setValue(wanted);
if (target.value !== wanted) {{
  var actual = String(target.value || '');
  setValue(prev);
  return {{ ok: false, reason: 'rejected', actual: actual }};
}}
target.dispatchEvent(new Event('input', {{ bubbles: true, composed: true }}));
target.dispatchEvent(new Event('change', {{ bubbles: true }}));
return {{ ok: true, value: String(target.value) }};"#,
        json_string(normalized)
    )
}

fn type_actionable(
    session: &mut BrowserSession,
    target_desc: &str,
    located: &Located,
    text: &str,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    let focused = session.run_on(target_desc, located, FOCUS_BODY, "focus", deadline, dialog)?;
    if focused != Value::Bool(true) {
        return Err(action_error(
            target_desc,
            "focus",
            "the element did not take focus",
        ));
    }

    let target_info = session.run_on(
        target_desc,
        located,
        TYPE_TARGET_INSPECT_BODY,
        "inspect",
        deadline,
        dialog,
    )?;
    let target_kind = target_info
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("editable");
    let temporal_input_type = target_info
        .get("input_type")
        .and_then(Value::as_str)
        .unwrap_or_default();

    if target_kind == "host" || target_kind == "spinbutton" {
        if let Some(normalized) = normalize_temporal_input_value(temporal_input_type, text) {
            let script = set_temporal_input_script(&normalized);
            let res =
                session.run_on(target_desc, located, &script, "type into", deadline, dialog)?;
            if res.get("ok").and_then(Value::as_bool) != Some(true) {
                let reason = res
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("rejected");
                let msg = match reason {
                    "disabled" => {
                        format!("`<input type=\"{temporal_input_type}\">` is disabled")
                    }
                    "readonly" => {
                        format!("`<input type=\"{temporal_input_type}\">` is read-only")
                    }
                    _ => format!(
                        "the browser rejected `{normalized}` for `<input type=\"{temporal_input_type}\">` ({reason})"
                    ),
                };
                return Err(action_error(target_desc, "type into", msg));
            }
            session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
            return Ok(attach_dialog(json!({}), dialog));
        }

        if target_kind == "host" {
            let expected = match temporal_input_type {
                "date" => "YYYY-MM-DD or MM/DD/YYYY",
                "time" => "HH:MM or H:MM AM/PM",
                "datetime-local" => "YYYY-MM-DDTHH:MM",
                "month" => "YYYY-MM",
                "week" => "YYYY-Www",
                _ => "a valid value",
            };
            return Err(action_error(
                target_desc,
                "type into",
                format!(
                    "`{text}` is not a valid `<input type=\"{temporal_input_type}\">` value (expected {expected})"
                ),
            ));
        }

        // Single-segment typing into a UA shadow spinbutton (`Month`, `Day`, `Hours`, `AM/PM`, etc.):
        // Chromium's `DateTimeFieldElement` ignores `Input.insertText` and expects key events.
        dispatch_text_key_events(session, target_desc, text, deadline, dialog)?;
        session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
        return Ok(attach_dialog(json!({}), dialog));
    }

    if target_kind == "non_editable" {
        // Non-editable key-driven targets (e.g. web terminals, canvas widgets) ignore
        // `Input.insertText` in Chromium and listen to `keydown`/`keypress`/`keyup` events.
        dispatch_text_key_events(session, target_desc, text, deadline, dialog)?;
        session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
        return Ok(attach_dialog(json!({}), dialog));
    }

    session.dispatch(
        target_desc,
        "Input.insertText",
        json!({ "text": text }),
        "type into",
        deadline,
        dialog,
    )?;
    session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
    Ok(attach_dialog(json!({}), dialog))
}

fn dispatch_text_key_events(
    session: &mut BrowserSession,
    target_desc: &str,
    text: &str,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(), StepError> {
    for ch in text.chars() {
        if ch == '\r' {
            continue;
        }
        let parsed = match ch {
            '\n' => Key::parse("Enter"),
            '\t' => Key::parse("Tab"),
            ' ' => Key::parse("Space"),
            other => {
                let s = other.to_string();
                Key::parse(&s)
            }
        };
        let Ok(key) = parsed else {
            continue;
        };
        session.dispatch(
            target_desc,
            "Input.dispatchKeyEvent",
            key.down_params(),
            "type into",
            deadline,
            dialog,
        )?;
        session.dispatch(
            target_desc,
            "Input.dispatchKeyEvent",
            key.up_params(),
            "type into",
            deadline,
            dialog,
        )?;
    }
    Ok(())
}

fn run_upload(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if has_ref_field(args) {
        if !sessions.is_interactive() {
            return Err(StepError::InvalidArguments(
                "invalid arguments: `ref` is only available inside `da session`".to_string(),
            ));
        }
        validate_upload_session(args).map_err(StepError::InvalidArguments)?;
        let parsed: RefUploadArgs = parse(args)?;
        let files = resolve_upload_files(&parsed.files, sessions)?;
        let deadline = Deadline::after(Duration::from_millis(parsed.timeout_ms));
        let mut dialog = DialogContext::fail_fast();
        let session = session(sessions)?;
        let target_desc = format!("ref `{}`", parsed.ref_id);
        let located = session.locate_ref_any_visibility(&parsed.ref_id, deadline, &mut dialog)?;
        return upload_to_located(
            session,
            &target_desc,
            &located,
            &files,
            deadline,
            &mut dialog,
        );
    }
    validate_upload(args).map_err(StepError::InvalidArguments)?;
    let args: UploadArgs = parse(args)?;
    let target = upload_target(&args).map_err(StepError::InvalidArguments)?;
    let files = resolve_upload_files(&args.files, sessions)?;
    let deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
    let mut dialog = DialogContext::fail_fast();
    let session = session(sessions)?;
    let target_desc = target.describe_with(&session.testid_attribute);
    let located = session.locate_target_any_visibility(&target, deadline, &mut dialog)?;
    upload_to_located(
        session,
        &target_desc,
        &located,
        &files,
        deadline,
        &mut dialog,
    )
}

/// Resolves and checks the `files` list of `browser.upload`.
///
/// A relative path resolves against the directory that holds the case file, the
/// same rule `browser.screenshot` uses for its output, and every path is checked
/// on this side first so a missing or unusable file is named in a step error
/// instead of surfacing as an opaque browser failure.
fn resolve_upload_files(files: &[String], sessions: &Sessions) -> Result<Vec<PathBuf>, StepError> {
    let mut resolved = Vec::with_capacity(files.len());
    for (index, raw) in files.iter().enumerate() {
        let path = PathBuf::from(raw);
        let candidate = match sessions.base_directory() {
            Some(directory) if !path.is_absolute() => directory.join(&path),
            _ => path,
        };
        let absolute = std::path::absolute(&candidate).map_err(|error| {
            StepError::Execution(format!(
                "could not upload `files[{index}]` `{raw}`: cannot make it absolute: {error}"
            ))
        })?;
        let metadata = std::fs::metadata(&absolute).map_err(|error| {
            let detail = if error.kind() == std::io::ErrorKind::NotFound {
                "does not exist; a relative `files` path resolves against the directory that holds the case file"
                    .to_string()
            } else {
                format!("cannot be read: {error}")
            };
            StepError::Execution(format!(
                "could not upload `files[{index}]` `{raw}`: it {detail} (looked at `{}`)",
                paths::display(&absolute)
            ))
        })?;
        if !metadata.is_file() {
            return Err(StepError::Execution(format!(
                "could not upload `files[{index}]` `{raw}`: `{}` is not a regular file; `files` must name files, not directories",
                paths::display(&absolute)
            )));
        }
        resolved.push(absolute);
    }
    Ok(resolved)
}

/// Sets `files` on the resolved element and reports what the page now holds.
fn upload_to_located(
    session: &mut BrowserSession,
    target_desc: &str,
    located: &Located,
    files: &[PathBuf],
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    let target = follow_label(session, target_desc, located, deadline, dialog)?;
    let raw = session.run_on(
        target_desc,
        &target,
        FILE_INPUT_STATE_BODY,
        "inspect",
        deadline,
        dialog,
    )?;
    let state: FileInputState = serde_json::from_value(raw).map_err(|error| {
        StepError::Environment(format!(
            "the browser returned an invalid file input state for {target_desc}: {error}"
        ))
    })?;
    match state.status.as_str() {
        "ok" => {}
        "detached" => {
            return Err(StepError::Execution(format!(
                "could not upload to {target_desc}: the element was removed from the page before its files could be set"
            )));
        }
        _ => {
            let matched = match matched_element_label(&state.tag, &state.r#type) {
                Some(label) => {
                    format!("the matched element is {label}, not an `<input type=\"file\">`")
                }
                None => "the matched element is not an `<input type=\"file\">`".to_string(),
            };
            return Err(StepError::Execution(format!(
                "could not upload to {target_desc}: {matched}; point the locator at the file input"
            )));
        }
    }
    if state.disabled {
        return Err(StepError::Execution(format!(
            "could not upload to {target_desc}: the file input is disabled (its own `disabled` attribute or an enclosing disabled `<fieldset>`), so it cannot take files"
        )));
    }
    if files.len() > 1 && !state.multiple {
        return Err(StepError::Execution(format!(
            "could not upload {} files to {target_desc}: the file input has no `multiple` attribute, so it accepts one file; add `multiple` to the input or pass a single path",
            files.len()
        )));
    }
    if files.is_empty() {
        session.run_on(
            target_desc,
            &target,
            CLEAR_FILE_INPUT_BODY,
            "clear the files of",
            deadline,
            dialog,
        )?;
    } else {
        let paths: Vec<String> = files.iter().map(|path| paths::display(path)).collect();
        session.dispatch(
            target_desc,
            "DOM.setFileInputFiles",
            json!({ "objectId": target.0, "files": paths }),
            "set the files of",
            deadline,
            dialog,
        )?;
    }
    let names = session.run_on(
        target_desc,
        &target,
        FILE_INPUT_NAMES_BODY,
        "read the files of",
        deadline,
        dialog,
    )?;
    let names: Vec<String> = serde_json::from_value(names).map_err(|error| {
        StepError::Environment(format!(
            "the browser returned an invalid file selection for {target_desc}: {error}"
        ))
    })?;
    if names.len() != files.len() {
        return Err(StepError::Execution(format!(
            "could not upload {} file(s) to {target_desc}: the browser selected {}; check that the browser can read every file",
            files.len(),
            names.len()
        )));
    }
    session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
    Ok(json!({ "files": names.len(), "names": names }))
}

/// Names the element a locator actually matched, for a "not a file input" error.
fn matched_element_label(tag: &str, input_type: &str) -> Option<String> {
    let tag = tag.trim();
    if tag.is_empty() {
        return None;
    }
    let input_type = input_type.trim();
    if tag == "input" && !input_type.is_empty() {
        return Some(format!("`<input type=\"{input_type}\">`"));
    }
    Some(format!("`<{tag}>`"))
}

/// Follows a matched `<label>` to the control it labels.
///
/// The label is what a person sees and clicks, and what a `text` locator can
/// name, so uploads through it must reach the input the label opens.
fn follow_label(
    session: &mut BrowserSession,
    target_desc: &str,
    located: &Located,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Located, StepError> {
    let scope = session.scope();
    let connection = session.connection_mut()?;
    let remote = page_call_function_remote(
        connection,
        &scope,
        &located.0,
        FOLLOW_LABEL_SCRIPT,
        deadline,
        dialog,
    )
    .map_err(|failure| {
        failure.step(
            &format!("could not follow the label of {target_desc}"),
            timeout_or_execution,
        )
    })?;
    match remote {
        RemoteResult::Object(object_id) => Ok(Located(object_id)),
        RemoteResult::Value(_) => Err(StepError::Execution(format!(
            "could not upload to {target_desc}: the element was removed from the page before its files could be set"
        ))),
    }
}

const REVERSE_HIT_TEST_TEMPLATE: &str = r#"(function (x, y, testidAttr) {
  var hitAt = function (doc, cx, cy, depth) {
    if (!doc || depth > 12 || typeof doc.elementFromPoint !== 'function') return null;
    var el = doc.elementFromPoint(cx, cy);
    var guard = 0;
    while (el && el.shadowRoot && typeof el.shadowRoot.elementFromPoint === 'function' && guard < 12) {
      var inner = el.shadowRoot.elementFromPoint(cx, cy);
      if (!inner || inner === el) break;
      el = inner;
      guard++;
    }
    if (el && el.nodeType === 1 && el.tagName && (el.tagName === 'IFRAME' || el.tagName === 'FRAME')) {
      try {
        var childDoc = el.contentDocument;
        if (childDoc && typeof childDoc.elementFromPoint === 'function') {
          var fr = el.getBoundingClientRect();
          var fv = (el.ownerDocument && el.ownerDocument.defaultView) || window;
          var fs = fv.getComputedStyle(el);
          var bl = el.clientLeft || parseFloat(fs.borderLeftWidth) || 0;
          var bt = el.clientTop || parseFloat(fs.borderTopWidth) || 0;
          var pl = parseFloat(fs.paddingLeft) || 0;
          var pt = parseFloat(fs.paddingTop) || 0;
          var childHit = hitAt(childDoc, cx - fr.left - bl - pl, cy - fr.top - bt - pt, depth + 1);
          if (childHit) return childHit;
        }
      } catch (e) {}
    }
    return el;
  };
  var hit = hitAt(document, x, y, 0);
  if (!hit || hit.nodeType !== 1) return null;
  var roles = {
    button: 1, link: 1, textbox: 1, searchbox: 1, checkbox: 1, radio: 1,
    switch: 1, combobox: 1, listbox: 1, option: 1, menuitem: 1,
    menuitemcheckbox: 1, menuitemradio: 1, tab: 1, slider: 1, spinbutton: 1, treeitem: 1
  };
  var isInteractive = function (node) {
    if (!node || node.nodeType !== 1) return false;
    var tag = node.tagName ? node.tagName.toLowerCase() : '';
    if (tag === 'button' || tag === 'select' || tag === 'textarea' || tag === 'summary' || tag === 'option' || tag === 'label') return true;
    if (tag === 'a' && node.hasAttribute('href')) return true;
    if (tag === 'input' && String(node.type || 'text').toLowerCase() !== 'hidden') return true;
    if (node.isContentEditable) return true;
    var r = (node.getAttribute('role') || '').trim().toLowerCase();
    return Boolean(r && roles[r]);
  };
  var cur = hit;
  var sawCanvas = false;
  while (cur && cur.nodeType === 1) {
    var tag = cur.tagName ? cur.tagName.toLowerCase() : '';
    if (tag === 'canvas') {
      sawCanvas = true;
    } else if (isInteractive(cur)) {
      return cur;
    }
    cur = cur.parentElement;
  }
  if (sawCanvas) return null;
  cur = hit;
  while (cur && cur.nodeType === 1) {
    var t = cur.tagName ? cur.tagName.toLowerCase() : '';
    if (t === 'body' || t === 'html') break;
    if (testidAttr && cur.hasAttribute && cur.hasAttribute(testidAttr)) {
      return cur;
    }
    cur = cur.parentElement;
  }
  return null;
})(__DA_X__, __DA_Y__, __DA_TESTID_ATTR__)"#;

fn synthesize_for_point(
    session: &mut BrowserSession,
    x: f64,
    y: f64,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Option<synthesis::SynthesizedLocator>, StepError> {
    if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
        return Ok(None);
    }
    let testid_json = serde_json::to_string(&session.testid_attribute)
        .unwrap_or_else(|_| "\"data-testid\"".to_string());
    let expr = REVERSE_HIT_TEST_TEMPLATE
        .replace("__DA_X__", &x.to_string())
        .replace("__DA_Y__", &y.to_string())
        .replace("__DA_TESTID_ATTR__", &testid_json);
    let scope = session.scope();
    let remote = {
        let connection = session.connection_mut()?;
        page_evaluate_remote(connection, &scope, &expr, deadline, dialog)
            .map_err(|failure| failure.environment("could not hit-test the page at coordinates"))?
    };
    let RemoteResult::Object(object_id) = remote else {
        return Ok(None);
    };
    let synth = synthesis::synthesize_for_object(session, &object_id, deadline, dialog)?;
    if synth.fragile {
        Ok(None)
    } else {
        Ok(Some(synth))
    }
}

/// Clicks explicit viewport coordinates after proving they still describe the
/// page they were measured on.
fn click_at(
    session: &mut BrowserSession,
    at: &AtArgs,
    button: MouseButton,
    count: u32,
    interactive: bool,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    let (width, height) = resolve_coordinates(session, at, deadline, dialog)?;
    if interactive
        && let Ok(Some(synth)) = synthesize_for_point(session, at.x, at.y, deadline, dialog)
    {
        session.step_metadata = Some(json!({
            "synthesized_locator": synth.locator,
            "fragile": synth.fragile,
        }));
    }
    dispatch_pointer_click(session, at, button, count, deadline, dialog)?;
    settle_post_click_frames(session, deadline, dialog)?;
    session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
    session.last_target_bounds = Some(bounds_from_point(at.x, at.y, width, height));
    Ok(attach_dialog(coordinate_result(at, width, height), dialog))
}

struct BrowserVisualFrame {
    scene: vision::RgbaImage,
    css_width: u32,
    css_height: u32,
    scale_x: f64,
    scale_y: f64,
}

fn capture_browser_visual_frame(
    session: &mut BrowserSession,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<BrowserVisualFrame, StepError> {
    let clip = session.viewport_capture_clip(deadline, dialog)?;
    let png = session.capture_masked_png(deadline)?;
    let scene = vision::decode_png(&png).map_err(|err| {
        StepError::Execution(format!(
            "failed to decode captured browser viewport PNG: {err}"
        ))
    })?;
    let scale_x = (f64::from(scene.width) / f64::from(clip.width.max(1))).max(0.01);
    let scale_y = (f64::from(scene.height) / f64::from(clip.height.max(1))).max(0.01);
    Ok(BrowserVisualFrame {
        scene,
        css_width: clip.width,
        css_height: clip.height,
        scale_x,
        scale_y,
    })
}

fn browser_image_scales(locator: &ImageLocator, dpr: f64) -> Vec<f64> {
    if let Some(scales) = &locator.scales {
        return scales.clone();
    }
    if (dpr - 1.0).abs() > 0.02 && (0.25..=4.0).contains(&dpr) {
        vec![1.0, dpr]
    } else {
        vec![1.0]
    }
}

fn poll_browser_image_match(
    session: &mut BrowserSession,
    template_path: &Path,
    locator: &ImageLocator,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(vision::ImageMatch, usize, BrowserVisualFrame), StepError> {
    let template = vision::load_template_image(template_path)?;
    let display_path = paths::display(template_path);
    let nth = locator.nth.unwrap_or(0);
    loop {
        let frame = capture_browser_visual_frame(session, deadline, dialog)?;
        let pixel_region = locator.region.map(|r| {
            vision::scale_region_to_pixels(
                r,
                frame.scale_x,
                frame.scale_y,
                frame.scene.width,
                frame.scene.height,
            )
        });
        let scales = browser_image_scales(locator, frame.scale_x);
        let res = vision::match_template_rgba(
            &frame.scene,
            &template,
            locator.threshold,
            pixel_region,
            &scales,
        )
        .map_err(StepError::Execution)?;
        if let Some(chosen) = res.matches.get(nth).cloned() {
            return Ok((chosen, res.matches.len(), frame));
        }
        if deadline.passed() {
            if !res.any_scale_fit {
                return Err(StepError::Timeout(format!(
                    "timed out after {}ms matching image template `{display_path}`: template ({}x{}) is larger than the searched viewport/region ({}x{})",
                    deadline.timeout_ms(),
                    template.width,
                    template.height,
                    frame.scene.width,
                    frame.scene.height
                )));
            }
            if !res.matches.is_empty() {
                return Err(StepError::Timeout(format!(
                    "timed out after {}ms matching image template `{display_path}` at nth={nth}: only {} match(es) met threshold {:.2} (best_score={:.3})",
                    deadline.timeout_ms(),
                    res.matches.len(),
                    locator.threshold,
                    res.best_score
                )));
            }
            return Err(StepError::Timeout(format!(
                "timed out after {}ms matching image template `{display_path}` (threshold={:.2}, best_score={:.3})",
                deadline.timeout_ms(),
                locator.threshold,
                res.best_score
            )));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn poll_browser_ocr_match(
    session: &mut BrowserSession,
    locator: &OcrLocator,
    query: &str,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(ocr::OcrMatch, usize, String, BrowserVisualFrame), StepError> {
    let nth = locator.nth.unwrap_or(0);
    loop {
        let frame = capture_browser_visual_frame(session, deadline, dialog)?;
        let pixel_region = locator.region.map(|r| {
            vision::scale_region_to_pixels(
                r,
                frame.scale_x,
                frame.scale_y,
                frame.scene.width,
                frame.scene.height,
            )
        });
        let doc = ocr::recognize_rgba(&frame.scene, pixel_region, locator.lang.as_deref())?;
        let matches = ocr::match_ocr_document(&doc, query, locator.exact);
        if let Some(chosen) = matches.get(nth).cloned() {
            return Ok((chosen, matches.len(), doc.engine, frame));
        }
        if deadline.passed() {
            let preview = vision::summarize_ocr_preview(&doc.text);
            if !matches.is_empty() {
                return Err(StepError::Timeout(format!(
                    "timed out after {}ms locating OCR text `{query}` at nth={nth} (engine={}, found {} match(es))",
                    deadline.timeout_ms(),
                    doc.engine,
                    matches.len()
                )));
            }
            return Err(StepError::Timeout(format!(
                "timed out after {}ms locating OCR text `{query}` (engine={}, recognized: {preview})",
                deadline.timeout_ms(),
                doc.engine
            )));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn css_box_and_click_point(
    px: u32,
    py: u32,
    pw: u32,
    ph: u32,
    offset: Option<VisionOffset>,
    frame: &BrowserVisualFrame,
) -> Result<(f64, f64, f64, f64, f64, f64), StepError> {
    let css_x = f64::from(px) / frame.scale_x;
    let css_y = f64::from(py) / frame.scale_y;
    let css_w = f64::from(pw) / frame.scale_x;
    let css_h = f64::from(ph) / frame.scale_y;
    let (ox, oy) = offset.map(|o| (o.x, o.y)).unwrap_or((0, 0));
    let click_x = css_x + css_w / 2.0 + f64::from(ox);
    let click_y = css_y + css_h / 2.0 + f64::from(oy);
    if !click_x.is_finite()
        || !click_y.is_finite()
        || click_x < 0.0
        || click_y < 0.0
        || click_x > f64::from(frame.css_width)
        || click_y > f64::from(frame.css_height)
    {
        return Err(StepError::Execution(format!(
            "visual target point ({click_x:.1}, {click_y:.1}) after offset ({ox}, {oy}) lies outside CSS viewport ({}x{})",
            frame.css_width, frame.css_height
        )));
    }
    Ok((css_x, css_y, css_w, css_h, click_x, click_y))
}

fn browser_visual_bounds_json(
    css_x: f64,
    css_y: f64,
    css_w: f64,
    css_h: f64,
    click_x: f64,
    click_y: f64,
    frame: &BrowserVisualFrame,
) -> Value {
    json!({
        "x": css_x,
        "y": css_y,
        "width": css_w,
        "height": css_h,
        "point": { "x": click_x, "y": click_y },
        "viewport": { "width": frame.css_width, "height": frame.css_height },
    })
}

fn read_checked_url(
    session: &mut BrowserSession,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<String, StepError> {
    let scope = session.scope();
    let connection = session.connection_mut()?;
    let url = page_evaluate(connection, &scope, "location.href", deadline, dialog).map_err(
        |failure| failure.step("could not read the current URL", timeout_or_environment),
    )?;
    let url_text = url.as_str().unwrap_or_default().to_string();
    if let Err(err) = session.ensure_origin_allowed(&url_text) {
        if url_text == "about:blank" {
            session.snapshot_pending = false;
        } else {
            session.neutralize_disallowed_page();
        }
        return Err(err);
    }
    Ok(url_text)
}

fn click_visual_image(
    session: &mut BrowserSession,
    template_path: &Path,
    locator: &ImageLocator,
    button: MouseButton,
    count: u32,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    let (matched, match_count, frame) =
        poll_browser_image_match(session, template_path, locator, deadline, dialog)?;
    let (css_x, css_y, css_w, css_h, click_x, click_y) = css_box_and_click_point(
        matched.x,
        matched.y,
        matched.width,
        matched.height,
        locator.offset,
        &frame,
    )?;
    let at = AtArgs {
        x: click_x,
        y: click_y,
        viewport: None,
    };
    dispatch_pointer_click(session, &at, button, count, deadline, dialog)?;
    settle_post_click_frames(session, deadline, dialog)?;
    session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
    session.last_target_bounds = Some(browser_visual_bounds_json(
        css_x, css_y, css_w, css_h, click_x, click_y, &frame,
    ));
    let mut image_meta =
        vision::image_match_json(&paths::display(template_path), &matched, match_count);
    image_meta["css_bounds"] = json!({
        "x": coordinate_number(css_x),
        "y": coordinate_number(css_y),
        "width": coordinate_number(css_w),
        "height": coordinate_number(css_h),
    });
    Ok(attach_dialog(
        json!({
            "x": coordinate_number(click_x),
            "y": coordinate_number(click_y),
            "viewport": { "width": frame.css_width, "height": frame.css_height },
            "dpr": frame.scale_x,
            "image": image_meta,
        }),
        dialog,
    ))
}

fn click_visual_ocr(
    session: &mut BrowserSession,
    locator: &OcrLocator,
    button: MouseButton,
    count: u32,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    let query = locator.text.as_deref().ok_or_else(|| {
        StepError::InvalidArguments("invalid arguments: `ocr.text` is required".to_string())
    })?;
    let (matched, match_count, engine, frame) =
        poll_browser_ocr_match(session, locator, query, deadline, dialog)?;
    let (css_x, css_y, css_w, css_h, click_x, click_y) = css_box_and_click_point(
        matched.bounds.x,
        matched.bounds.y,
        matched.bounds.width,
        matched.bounds.height,
        locator.offset,
        &frame,
    )?;
    let at = AtArgs {
        x: click_x,
        y: click_y,
        viewport: None,
    };
    dispatch_pointer_click(session, &at, button, count, deadline, dialog)?;
    settle_post_click_frames(session, deadline, dialog)?;
    session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
    session.last_target_bounds = Some(browser_visual_bounds_json(
        css_x, css_y, css_w, css_h, click_x, click_y, &frame,
    ));
    let mut ocr_meta = vision::ocr_match_json(&engine, &matched, match_count);
    ocr_meta["css_bounds"] = json!({
        "x": coordinate_number(css_x),
        "y": coordinate_number(css_y),
        "width": coordinate_number(css_w),
        "height": coordinate_number(css_h),
    });
    Ok(attach_dialog(
        json!({
            "x": coordinate_number(click_x),
            "y": coordinate_number(click_y),
            "text": matched.text,
            "viewport": { "width": frame.css_width, "height": frame.css_height },
            "dpr": frame.scale_x,
            "ocr": ocr_meta,
        }),
        dialog,
    ))
}

fn wait_visual_image(
    session: &mut BrowserSession,
    template_path: &Path,
    locator: &ImageLocator,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    let (matched, match_count, frame) =
        poll_browser_image_match(session, template_path, locator, deadline, dialog)?;
    let url = read_checked_url(session, deadline, dialog)?;
    let mut image_meta =
        vision::image_match_json(&paths::display(template_path), &matched, match_count);
    image_meta["css_bounds"] = json!({
        "x": coordinate_number(f64::from(matched.x) / frame.scale_x),
        "y": coordinate_number(f64::from(matched.y) / frame.scale_y),
        "width": coordinate_number(f64::from(matched.width) / frame.scale_x),
        "height": coordinate_number(f64::from(matched.height) / frame.scale_y),
    });
    Ok(attach_dialog(
        json!({
            "url": url,
            "viewport": { "width": frame.css_width, "height": frame.css_height },
            "dpr": frame.scale_x,
            "image": image_meta,
        }),
        dialog,
    ))
}

fn wait_visual_ocr(
    session: &mut BrowserSession,
    locator: &OcrLocator,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    let query = locator.text.as_deref().ok_or_else(|| {
        StepError::InvalidArguments("invalid arguments: `ocr.text` is required".to_string())
    })?;
    let (matched, match_count, engine, frame) =
        poll_browser_ocr_match(session, locator, query, deadline, dialog)?;
    let url = read_checked_url(session, deadline, dialog)?;
    let mut ocr_meta = vision::ocr_match_json(&engine, &matched, match_count);
    ocr_meta["css_bounds"] = json!({
        "x": coordinate_number(f64::from(matched.bounds.x) / frame.scale_x),
        "y": coordinate_number(f64::from(matched.bounds.y) / frame.scale_y),
        "width": coordinate_number(f64::from(matched.bounds.width) / frame.scale_x),
        "height": coordinate_number(f64::from(matched.bounds.height) / frame.scale_y),
    });
    Ok(attach_dialog(
        json!({
            "url": url,
            "text": matched.text,
            "viewport": { "width": frame.css_width, "height": frame.css_height },
            "dpr": frame.scale_x,
            "ocr": ocr_meta,
        }),
        dialog,
    ))
}

fn read_visual_image(
    session: &mut BrowserSession,
    template_path: &Path,
    locator: &ImageLocator,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    wait_visual_image(session, template_path, locator, deadline, dialog)
}

fn read_visual_ocr(
    session: &mut BrowserSession,
    locator: &OcrLocator,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    if locator.text.is_some() {
        return wait_visual_ocr(session, locator, deadline, dialog);
    }
    let frame = capture_browser_visual_frame(session, deadline, dialog)?;
    let pixel_region = locator.region.map(|r| {
        vision::scale_region_to_pixels(
            r,
            frame.scale_x,
            frame.scale_y,
            frame.scene.width,
            frame.scene.height,
        )
    });
    let doc = ocr::recognize_rgba(&frame.scene, pixel_region, locator.lang.as_deref())?;
    let url = read_checked_url(session, deadline, dialog)?;
    Ok(json!({
        "url": url,
        "engine": doc.engine,
        "text": doc.text,
        "lines": doc.lines,
        "viewport": { "width": frame.css_width, "height": frame.css_height },
        "dpr": frame.scale_x,
    }))
}

/// Clicks explicit viewport coordinates to focus the target, then types `text`.
fn type_at(
    session: &mut BrowserSession,
    at: &AtArgs,
    text: &str,
    interactive: bool,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    let (width, height) = resolve_coordinates(session, at, deadline, dialog)?;
    if interactive
        && let Ok(Some(synth)) = synthesize_for_point(session, at.x, at.y, deadline, dialog)
    {
        session.step_metadata = Some(json!({
            "synthesized_locator": synth.locator,
            "fragile": synth.fragile,
        }));
    }
    dispatch_pointer_click(session, at, MouseButton::Left, 1, deadline, dialog)?;
    let target = coordinate_target(at);
    session.dispatch(
        &target,
        "Input.insertText",
        json!({ "text": text }),
        "type into",
        deadline,
        dialog,
    )?;
    session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
    session.last_target_bounds = Some(bounds_from_point(at.x, at.y, width, height));
    Ok(attach_dialog(coordinate_result(at, width, height), dialog))
}

/// The `at` target as an error message names it.
fn coordinate_target(at: &AtArgs) -> String {
    format!("coordinates ({}, {})", at.x, at.y)
}

/// The JSON result of a coordinate step: where it clicked and at what size.
fn coordinate_result(at: &AtArgs, width: u32, height: u32) -> Value {
    json!({
        "x": coordinate_number(at.x),
        "y": coordinate_number(at.y),
        "viewport": { "width": width, "height": height },
    })
}

/// The JSON number for one coordinate.
///
/// A whole coordinate stays an integer so an `equals: 100` assertion matches the
/// number the case wrote instead of failing on `100.0`.
fn coordinate_number(value: f64) -> Value {
    let whole = value as i64;
    if value == whole as f64 {
        json!(whole)
    } else {
        serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number)
    }
}

/// One positive viewport dimension from the page's evaluate reply.
fn viewport_dimension(value: &Value, name: &str) -> Option<u32> {
    let number = value.get(name)?;
    let pixels = number
        .as_u64()
        .or_else(|| number.as_f64().map(|number| number.max(0.0) as u64))?;
    u32::try_from(pixels).ok().filter(|pixels| *pixels > 0)
}

/// Reads the live viewport and refuses coordinates that cannot describe it.
///
/// A declared `at.viewport` pins the step to the size it was measured at, so a
/// different window size fails loudly instead of clicking the wrong place. Every
/// coordinate must also still fall inside the live viewport.
fn resolve_coordinates(
    session: &mut BrowserSession,
    at: &AtArgs,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(u32, u32), StepError> {
    let (width, height) = session.viewport_size(deadline, dialog)?;
    if let Some(declared) = &at.viewport
        && (declared.width != width || declared.height != height)
    {
        return Err(StepError::Execution(format!(
            "the coordinates were recorded at viewport {}x{}, but the page viewport is {}x{}; record the coordinates at the run's viewport size or open the browser with `width: {}` and `height: {}`",
            declared.width, declared.height, width, height, declared.width, declared.height
        )));
    }
    if at.x >= f64::from(width) || at.y >= f64::from(height) {
        return Err(StepError::Execution(format!(
            "the coordinates ({}, {}) fall outside the {}x{} page viewport; both coordinates must be smaller than the viewport width and height",
            at.x, at.y, width, height
        )));
    }
    Ok((width, height))
}

/// Sends the move, press and release events a coordinate click is made of.
fn dispatch_pointer_click(
    session: &mut BrowserSession,
    at: &AtArgs,
    button: MouseButton,
    count: u32,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(), StepError> {
    let target = coordinate_target(at);
    session.dispatch(
        &target,
        "Input.dispatchMouseEvent",
        json!({ "type": "mouseMoved", "x": at.x, "y": at.y }),
        "click",
        deadline,
        dialog,
    )?;
    let cdp_button = button.as_cdp();
    let mask = button.buttons_mask();
    for click_index in 1..=count {
        for (event_type, buttons) in [("mousePressed", mask), ("mouseReleased", 0)] {
            session.dispatch(
                &target,
                "Input.dispatchMouseEvent",
                json!({
                    "type": event_type,
                    "x": at.x,
                    "y": at.y,
                    "button": cdp_button,
                    "buttons": buttons,
                    "clickCount": click_index,
                }),
                "click",
                deadline,
                dialog,
            )?;
        }
    }
    Ok(())
}

fn run_press(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: PressArgs = parse(args)?;
    let chord = KeyChord::parse(&args.key).map_err(StepError::InvalidArguments)?;
    let deadline = Deadline::after(Duration::from_secs(5));
    let mut dialog = DialogContext::from_arg(args.dialog.as_ref());
    let session = session(sessions)?;
    let scope = session.scope();
    for params in chord.events() {
        session.ensure_current_page_origin_allowed_with_dialog(&mut dialog)?;
        let connection = session.connection_mut()?;
        page_call(
            connection,
            &scope,
            "Input.dispatchKeyEvent",
            params,
            deadline,
            &mut dialog,
        )
        .map_err(|failure| {
            let prefix = if failure.is_timeout() {
                format!(
                    "could not press `{}` within {} ms",
                    args.key,
                    deadline.timeout_ms()
                )
            } else {
                format!("could not press `{}`", args.key)
            };
            failure.step(&prefix, timeout_or_execution)
        })?;
    }
    session.ensure_current_page_origin_allowed_with_dialog(&mut dialog)?;
    Ok(attach_dialog(json!({}), &mut dialog))
}

fn run_wait(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if has_ref_field(args) {
        if !sessions.is_interactive() {
            return Err(StepError::InvalidArguments(
                "invalid arguments: `ref` is only available inside `da session`".to_string(),
            ));
        }
        let parsed: RefClickWaitArgs = parse(args)?;
        check_ref_id(&parsed.ref_id).map_err(StepError::InvalidArguments)?;
        check_timeout(parsed.timeout_ms).map_err(StepError::InvalidArguments)?;
        let deadline = Deadline::after(Duration::from_millis(parsed.timeout_ms));
        let mut dialog = DialogContext::fail_fast();
        let session = session(sessions)?;
        session.locate_ref_visible(&parsed.ref_id, deadline, &mut dialog)?;
        let scope = session.scope();
        let connection = session.connection_mut()?;
        let url = page_evaluate(connection, &scope, "location.href", deadline, &mut dialog)
            .map_err(|failure| {
                failure.step("could not read the current URL", timeout_or_environment)
            })?;
        let url_text = url.as_str().unwrap_or_default();
        if let Err(err) = session.ensure_origin_allowed(url_text) {
            if url_text == "about:blank" {
                session.snapshot_pending = false;
            } else {
                session.neutralize_disallowed_page();
            }
            return Err(err);
        }
        return Ok(json!({ "url": url_text }));
    }
    let args: WaitArgs = parse(args)?;
    check_timeout(args.timeout_ms).map_err(StepError::InvalidArguments)?;
    let target = WaitTarget::from_args(&args).map_err(StepError::InvalidArguments)?;
    let deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
    let mut dialog = DialogContext::from_arg(args.dialog.as_ref());
    match target {
        WaitTarget::Image(image) => {
            let template_path = resolve_path(&image.path, sessions);
            let session = session(sessions)?;
            wait_visual_image(session, &template_path, &image, deadline, &mut dialog)
        }
        WaitTarget::Ocr(ocr_loc) => {
            let session = session(sessions)?;
            wait_visual_ocr(session, &ocr_loc, deadline, &mut dialog)
        }
        WaitTarget::Element(target) => {
            let session = session(sessions)?;
            session.locate_target(&target, deadline, &mut dialog)?;
            let scope = session.scope();
            let connection = session.connection_mut()?;
            let url = page_evaluate(connection, &scope, "location.href", deadline, &mut dialog)
                .map_err(|failure| {
                    failure.step("could not read the current URL", timeout_or_environment)
                })?;
            let url_text = url.as_str().unwrap_or_default();
            if let Err(err) = session.ensure_origin_allowed(url_text) {
                if url_text == "about:blank" {
                    session.snapshot_pending = false;
                } else {
                    session.neutralize_disallowed_page();
                }
                return Err(err);
            }
            Ok(attach_dialog(json!({ "url": url_text }), &mut dialog))
        }
        WaitTarget::Url(wanted) => {
            let session = session(sessions)?;
            let url = wait_for_url(session, &wanted, deadline, &mut dialog)?;
            let url_text = url.as_str().unwrap_or_default();
            if let Err(err) = session.ensure_origin_allowed(url_text) {
                if url_text == "about:blank" {
                    session.snapshot_pending = false;
                } else {
                    session.neutralize_disallowed_page();
                }
                return Err(err);
            }
            Ok(attach_dialog(json!({ "url": url_text }), &mut dialog))
        }
    }
}

/// Waits until the page's URL contains `wanted`.
fn wait_for_url(
    session: &mut BrowserSession,
    wanted: &str,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    let scope = session.scope();
    loop {
        let connection = session.connection_mut()?;
        match page_evaluate(connection, &scope, "location.href", deadline, dialog) {
            Ok(value) => {
                let url_text = value.as_str().unwrap_or_default();
                if let Err(err) = session.ensure_origin_allowed(url_text) {
                    if url_text == "about:blank" {
                        session.snapshot_pending = false;
                    } else {
                        session.neutralize_disallowed_page();
                    }
                    return Err(err);
                }
                if url_text.contains(wanted) {
                    return Ok(value);
                }
                if deadline.passed() {
                    return Err(StepError::Execution(format!(
                        "the URL did not contain `{wanted}` within {} ms",
                        deadline.timeout_ms()
                    )));
                }
            }
            Err(failure) if failure.is_timeout() => {
                return Err(StepError::Execution(format!(
                    "the URL did not contain `{wanted}` within {} ms",
                    deadline.timeout_ms()
                )));
            }
            Err(failure) => {
                return Err(failure.environment("the browser failed while waiting for the URL"));
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn run_screenshot(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: ScreenshotArgs = parse(args)?;
    if args.path.trim().is_empty() {
        return Err(StepError::InvalidArguments(
            "invalid arguments: `path` must name the PNG file to write".to_string(),
        ));
    }
    let path = resolve_path(&args.path, sessions);
    let session = session(sessions)?;
    let deadline = Deadline::after(SCREENSHOT_TIMEOUT);
    let png = if args.full_page {
        session.capture_masked_png_full_page(deadline)?
    } else {
        session.capture_masked_png(deadline)?
    };
    session.ensure_current_page_origin_allowed()?;
    write_png(&path, &png)?;
    Ok(json!({
        "path": paths::display(&path),
        "bytes": png.len(),
    }))
}

/// Resolves a relative output path against the directory that holds the case
/// file, so a case can keep its screenshots beside itself.
fn resolve_path(path: &str, sessions: &Sessions) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        return path;
    }
    match sessions.base_directory() {
        Some(directory) => directory.join(path),
        None => path,
    }
}

/// Writes one PNG, creating its parent directory when it is missing.
fn write_png(path: &Path, png: &[u8]) -> Result<(), StepError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            StepError::Environment(format!(
                "could not create the screenshot directory `{}`: {error}",
                paths::display(parent)
            ))
        })?;
    }
    std::fs::write(path, png).map_err(|error| {
        StepError::Environment(format!(
            "could not write the screenshot `{}`: {error}",
            paths::display(path)
        ))
    })
}

fn run_read(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if has_ref_field(args) {
        if !sessions.is_interactive() {
            return Err(StepError::InvalidArguments(
                "invalid arguments: `ref` is only available inside `da session`".to_string(),
            ));
        }
        validate_read_session(args).map_err(StepError::InvalidArguments)?;
        let parsed: RefReadArgs = parse(args)?;
        let deadline = Deadline::after(Duration::from_millis(parsed.timeout_ms));
        let mut dialog = DialogContext::fail_fast();
        let session = session(sessions)?;
        let target_desc = format!("ref `{}`", parsed.ref_id);
        let located = session.locate_ref_visible(&parsed.ref_id, deadline, &mut dialog)?;
        return read_located(
            session,
            &target_desc,
            &located,
            parsed.attribute.as_deref(),
            deadline,
            &mut dialog,
        );
    }
    let args: ReadArgs = parse(args)?;
    check_timeout(args.timeout_ms).map_err(StepError::InvalidArguments)?;
    if args.image.is_some() || args.ocr.is_some() {
        check_read_vision(&args).map_err(StepError::InvalidArguments)?;
        let deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
        let mut dialog = DialogContext::fail_fast();
        if let Some(image) = &args.image {
            let template_path = resolve_path(&image.path, sessions);
            let session = session(sessions)?;
            return read_visual_image(session, &template_path, image, deadline, &mut dialog);
        }
        if let Some(ocr_loc) = &args.ocr {
            let session = session(sessions)?;
            return read_visual_ocr(session, ocr_loc, deadline, &mut dialog);
        }
    }
    let locator = Locator::from_args(
        &args.css,
        &args.xpath,
        &args.text,
        &args.role,
        &args.name,
        &args.testid,
    )
    .map_err(StepError::InvalidArguments)?;
    let target = ElementTarget::from_parts(locator, args.within.as_deref(), args.nth)
        .map_err(StepError::InvalidArguments)?;
    let deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
    let mut dialog = DialogContext::fail_fast();
    let session = session(sessions)?;
    let target_desc = target.describe_with(&session.testid_attribute);
    let located = session.locate_target(&target, deadline, &mut dialog)?;
    read_located(
        session,
        &target_desc,
        &located,
        args.attribute.as_deref(),
        deadline,
        &mut dialog,
    )
}

fn read_located(
    session: &mut BrowserSession,
    target_desc: &str,
    located: &Located,
    attribute: Option<&str>,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    let text = session.run_on(
        target_desc,
        located,
        READ_TEXT_BODY,
        "read the text of",
        deadline,
        dialog,
    )?;
    let mut result = json!({ "text": text.as_str().unwrap_or_default() });
    if let Some(attribute) = attribute {
        let body = format!(
            "if (!el) return null; return el.getAttribute({});",
            json_string(attribute)
        );
        let value = session.run_on(
            target_desc,
            located,
            &body,
            "read the attribute of",
            deadline,
            dialog,
        )?;
        result["value"] = value;
    }
    session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
    Ok(result)
}

fn is_template_placeholder(value: &str) -> bool {
    let Some(inner) = value
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return false;
    };
    if inner.is_empty() || inner.contains(['{', '}']) {
        return false;
    }
    match inner.strip_prefix("env:") {
        Some(env_name) => {
            let mut chars = env_name.chars();
            chars
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
                && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        }
        None => true,
    }
}

fn mask_sensitive_value(slot: &mut Value, preserve_placeholders: bool) {
    match slot {
        Value::String(s) if preserve_placeholders && is_template_placeholder(s) => {}
        _ => *slot = Value::String("***".to_string()),
    }
}

/// Replaces concrete cookie values and `local_storage` values in
/// `browser.set_cookies` arguments before they enter step reports, HTML
/// reports, or session logs. When `preserve_placeholders` is true (unexpanded
/// session `raw_args`), whole-string `${env:NAME}` and `${var}` placeholders
/// stay intact for deterministic `da session export`.
fn redact_set_cookies_args(args: &Value, preserve_placeholders: bool) -> Value {
    let mut redacted = args.clone();
    let Some(root) = redacted.as_object_mut() else {
        return redacted;
    };
    if let Some(Value::Array(cookies)) = root.get_mut("cookies") {
        for cookie in cookies {
            if let Some(obj) = cookie.as_object_mut()
                && let Some(val) = obj.get_mut("value")
            {
                mask_sensitive_value(val, preserve_placeholders);
            }
        }
    }
    if let Some(Value::Object(origins)) = root.get_mut("local_storage") {
        for entries in origins.values_mut() {
            if let Some(map) = entries.as_object_mut() {
                for val in map.values_mut() {
                    mask_sensitive_value(val, preserve_placeholders);
                }
            }
        }
    }
    redacted
}

fn run_set_cookies(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: SetCookiesArgs = parse(args)?;
    check_set_cookies(&args).map_err(StepError::InvalidArguments)?;

    let interactive = sessions.is_interactive();
    let session = active_or_default_session(sessions, interactive)?;

    if !session.allowed_origins.is_empty() {
        session.ensure_current_page_origin_allowed()?;
        if let Some(cookies) = &args.cookies {
            for cookie in cookies {
                if let Some(url) = &cookie.url {
                    session.ensure_origin_allowed(url)?;
                }
            }
        }
        if let Some(storage) = &args.local_storage {
            for raw_origin in storage.keys() {
                if !raw_origin.eq_ignore_ascii_case("current") {
                    session.ensure_origin_allowed(raw_origin)?;
                }
            }
        }
    }

    let deadline = Deadline::after(Duration::from_millis(DEFAULT_NAVIGATION_TIMEOUT_MS));
    let mut dialog = DialogContext::fail_fast();

    let cookies_set = if let Some(cookies) = &args.cookies {
        apply_cookies(session, cookies, deadline, &mut dialog)?
    } else {
        0
    };
    let local_storage_set = if let Some(storage) = &args.local_storage {
        apply_local_storage(session, storage, deadline, &mut dialog)?
    } else {
        0
    };

    session.snapshot_pending = true;
    Ok(json!({
        "cookies_set": cookies_set,
        "local_storage_set": local_storage_set,
    }))
}

fn apply_cookies(
    session: &mut BrowserSession,
    cookies: &[CookieArg],
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<usize, StepError> {
    let mut params_list = Vec::with_capacity(cookies.len());
    for cookie in cookies {
        let mut entry = serde_json::Map::new();
        entry.insert("name".to_string(), json!(cookie.name));
        entry.insert("value".to_string(), json!(cookie.value));
        if let Some(url) = &cookie.url {
            entry.insert("url".to_string(), json!(url));
        }
        if let Some(domain) = &cookie.domain {
            entry.insert("domain".to_string(), json!(domain));
        }
        if let Some(path) = &cookie.path {
            entry.insert("path".to_string(), json!(path));
        }
        if let Some(http_only) = cookie.http_only {
            entry.insert("httpOnly".to_string(), json!(http_only));
        }
        if let Some(secure) = cookie.secure {
            entry.insert("secure".to_string(), json!(secure));
        }
        if let Some(same_site) = cookie.same_site {
            entry.insert("sameSite".to_string(), json!(same_site.as_cdp()));
        }
        params_list.push(Value::Object(entry));
    }

    let scope = session.scope();
    let connection = session.connection_mut()?;
    page_call(
        connection,
        &scope,
        "Network.setCookies",
        json!({ "cookies": params_list }),
        deadline,
        dialog,
    )
    .map_err(|failure| failure.step("could not set browser cookies", timeout_or_execution))?;
    Ok(cookies.len())
}

fn apply_local_storage(
    session: &mut BrowserSession,
    storage: &BTreeMap<String, BTreeMap<String, String>>,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<usize, StepError> {
    static GUARD_SEQ: AtomicU64 = AtomicU64::new(0);

    let scope = session.scope();
    let current_origin = {
        let connection = session.connection_mut()?;
        page_evaluate(connection, &scope, "location.origin", deadline, dialog)
            .map_err(|failure| failure.environment("could not read the current page origin"))?
            .as_str()
            .unwrap_or_default()
            .to_string()
    };

    let mut total = 0usize;
    for (raw_origin, entries) in storage {
        let target = normalize_storage_origin(raw_origin).map_err(StepError::InvalidArguments)?;
        let pairs: Vec<(&String, &String)> = entries.iter().collect();
        let encoded_pairs = serde_json::to_string(&pairs).map_err(|error| {
            StepError::Execution(format!("could not encode local_storage entries: {error}"))
        })?;

        let matches_current = match &target {
            StorageTarget::Current => {
                if current_origin.is_empty() || current_origin == "null" {
                    return Err(StepError::Execution(
                        "cannot set `local_storage` for `current` before opening an HTTP(S) page; pass an explicit origin such as `http://127.0.0.1:8080` or run `browser.open` first".to_string(),
                    ));
                }
                true
            }
            StorageTarget::Origin(origin) => current_origin == *origin,
        };

        if matches_current {
            let script = format!(
                "(function () {{ var items = {encoded_pairs}; for (var i = 0; i < items.length; i++) {{ window.localStorage.setItem(items[i][0], items[i][1]); }} return items.length; }})()"
            );
            let connection = session.connection_mut()?;
            page_evaluate(connection, &scope, &script, deadline, dialog).map_err(|failure| {
                failure.step(
                    &format!("could not set `local_storage` for `{raw_origin}`"),
                    timeout_or_execution,
                )
            })?;
        } else if let StorageTarget::Origin(origin) = target {
            let guard = format!(
                "__da_ls_{}_{}",
                std::process::id(),
                GUARD_SEQ.fetch_add(1, Ordering::Relaxed)
            );
            let script = format!(
                "(function () {{ try {{ if (window.location.origin !== {}) return; var guard = {}; if (window.sessionStorage.getItem(guard)) return; window.sessionStorage.setItem(guard, '1'); var items = {encoded_pairs}; for (var i = 0; i < items.length; i++) {{ window.localStorage.setItem(items[i][0], items[i][1]); }} }} catch (_) {{}} }})();",
                json_string(&origin),
                json_string(&guard),
            );
            let connection = session.connection_mut()?;
            let reply = page_call(
                connection,
                &scope,
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": script }),
                deadline,
                dialog,
            )
            .map_err(|failure| {
                failure.step(
                    &format!("could not register `local_storage` preload for `{origin}`"),
                    timeout_or_execution,
                )
            })?;
            if let Some(identifier) = reply.get("identifier").and_then(Value::as_str) {
                session
                    .pending_local_storage_scripts
                    .push((origin, identifier.to_string()));
            }
        }
        total += entries.len();
    }
    Ok(total)
}

/// Evaluates to an object with every current `localStorage` entry.
const LOCAL_STORAGE_DUMP_BODY: &str = "(function () { var out = {}; for (var index = 0; index < window.localStorage.length; index++) { var key = window.localStorage.key(index); out[key] = window.localStorage.getItem(key); } return out; })()";

/// Reads and validates a storage-state file, failing closed on anything a
/// later run could not apply.
fn load_storage_state(path: &Path) -> Result<StorageStateFile, StepError> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        StepError::Environment(format!(
            "could not read browser storage state `{}`: {error}; save it with `browser.save_state` or fix the path",
            paths::display(path)
        ))
    })?;
    if !metadata.is_file() {
        return Err(StepError::Environment(format!(
            "browser storage state `{}` is not a regular file",
            paths::display(path)
        )));
    }
    if metadata.len() > STORAGE_STATE_MAX_BYTES {
        return Err(StepError::Environment(format!(
            "browser storage state `{}` is larger than {STORAGE_STATE_MAX_BYTES} bytes",
            paths::display(path)
        )));
    }
    let text = std::fs::read_to_string(path).map_err(|error| {
        StepError::Environment(format!(
            "could not read browser storage state `{}`: {error}",
            paths::display(path)
        ))
    })?;
    let state: StorageStateFile = serde_json::from_str(&text).map_err(|error| {
        StepError::Environment(format!(
            "browser storage state `{}` is malformed: {error}; expected a JSON object written by `browser.save_state`",
            paths::display(path)
        ))
    })?;
    check_storage_state(&state).map_err(|error| {
        StepError::Environment(format!(
            "browser storage state `{}` is invalid: {error}",
            paths::display(path)
        ))
    })?;
    Ok(state)
}

/// Writes a storage-state file, creating its directory and keeping the file
/// readable only by its owner where the platform allows it.
fn write_storage_state(path: &Path, state: &StorageStateFile) -> Result<(), StepError> {
    let mut encoded = serde_json::to_string_pretty(state).map_err(|error| {
        StepError::Execution(format!(
            "could not encode the browser storage state: {error}"
        ))
    })?;
    encoded.push('\n');
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            StepError::Environment(format!(
                "could not create the storage-state directory `{}`: {error}",
                paths::display(parent)
            ))
        })?;
    }
    write_private_file(path, encoded.as_bytes()).map_err(|error| {
        StepError::Environment(format!(
            "could not write the browser storage state `{}`: {error}",
            paths::display(path)
        ))
    })
}

#[cfg(unix)]
fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // `mode` only applies to a newly created file; an existing state file must
    // not keep a wider mode than the owner.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    std::io::Write::write_all(&mut file, bytes)
}

#[cfg(not(unix))]
fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

/// Maps `Network.getCookies` cookies into the `browser.set_cookies` shape.
fn cookies_from_cdp(reply: &Value, origin: &str) -> Vec<CookieArg> {
    let Some(entries) = reply.get("cookies").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut cookies = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(name) = entry.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(value) = entry.get("value").and_then(Value::as_str) else {
            continue;
        };
        // A cookie with an empty name or value carries no state and the
        // `browser.set_cookies` shape refuses it; skip it instead of writing a
        // file that cannot be loaded.
        if name.is_empty() || value.is_empty() {
            continue;
        }
        let path = entry.get("path").and_then(Value::as_str);
        let domain = entry
            .get("domain")
            .and_then(Value::as_str)
            .map(str::to_string);
        let url = if domain.is_none() {
            Some(match path {
                Some(path) => format!("{origin}{path}"),
                None => format!("{origin}/"),
            })
        } else {
            None
        };
        cookies.push(CookieArg {
            name: name.to_string(),
            value: value.to_string(),
            url,
            domain,
            path: path.map(str::to_string),
            http_only: entry.get("httpOnly").and_then(Value::as_bool),
            secure: entry.get("secure").and_then(Value::as_bool),
            same_site: CookieSameSite::from_cdp(entry.get("sameSite").and_then(Value::as_str)),
        });
    }
    cookies
}

fn run_save_state(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: SaveStateArgs = parse(args)?;
    if args.path.trim().is_empty() {
        return Err(StepError::InvalidArguments(
            "invalid arguments: `path` must name the storage-state file to write".to_string(),
        ));
    }
    let path = resolve_path(&args.path, sessions);
    let session = session(sessions)?;
    if let Some(connect) = &session.connect {
        return Err(StepError::Execution(format!(
            "refusing to save browser storage state from a connected browser (`{connect}`): its cookies belong to your everyday browser; use `browser.open` with `profile` or without `connect`"
        )));
    }
    let mut dialog = DialogContext::fail_fast();
    let state = session.capture_storage_state(Deadline::after(SCREENSHOT_TIMEOUT), &mut dialog)?;
    session.ensure_current_page_origin_allowed_with_dialog(&mut dialog)?;
    let cookies = state.cookies.len();
    let local_storage: usize = state.local_storage.values().map(BTreeMap::len).sum();
    write_storage_state(&path, &state)?;
    Ok(json!({
        "path": paths::display(&path),
        "cookies": cookies,
        "local_storage": local_storage,
    }))
}

fn run_switch_tab(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: SwitchTabArgs = parse(args)?;
    check_timeout(args.timeout_ms).map_err(StepError::InvalidArguments)?;
    let selector = tabs::Selector {
        url_contains: args.url_contains,
        title_contains: args.title_contains,
        index: args.index,
    };
    let deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
    let session = raw_session(sessions)?;
    session.switch_tab(&selector, deadline)
}

/// Waits two animation frames so scroll / wheel layout effects settle.
fn flush_scroll_frames(
    session: &mut BrowserSession,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(), StepError> {
    let scope = session.scope();
    let connection = session.connection_mut()?;
    page_evaluate_async(
        connection,
        &scope,
        "new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))",
        false,
        deadline,
        dialog,
    )
    .map(|_| ())
    .map_err(|failure| failure.step("could not settle scroll state", timeout_or_execution))
}

/// Waits up to two animation frames (capped at 50 ms for throttled tabs, and
/// resolving immediately when the tab is or becomes hidden) so deferred click
/// handlers such as framework commits or short `setTimeout` redraws settle
/// before a subsequent read inspects the DOM.
///
/// Calls `Connection::evaluate_async` directly instead of `page_evaluate_async`
/// so a non-fatal settle timeout or navigation never calls `PageScope::failure`
/// (which drains `Target.*` and `Network.*` events from the connection queue).
/// Fail-fast JS dialogs opened by deferred handlers still propagate immediately.
fn settle_post_click_frames(
    session: &mut BrowserSession,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(), StepError> {
    if dialog.is_fail_fast_triggered() || deadline.passed() {
        return Ok(());
    }
    let scope = session.scope();
    let Ok(connection) = session.connection_mut() else {
        return Ok(());
    };
    let settle_deadline = deadline.capped(Duration::from_millis(250));
    let watch = dialog.watch(&scope.session_id);
    match connection.evaluate_async(
        &scope.session_id,
        "new Promise(resolve => { let done = false; const finish = () => { if (!done) { done = true; document.removeEventListener('visibilitychange', onVis); resolve(true); } }; const onVis = () => { if (document.visibilityState === 'hidden') finish(); }; if (document.visibilityState === 'hidden') { finish(); return; } document.addEventListener('visibilitychange', onVis, { once: true }); setTimeout(finish, 50); requestAnimationFrame(() => requestAnimationFrame(finish)); })",
        false,
        settle_deadline,
        |event| scope.is_terminal(event),
        Some(watch),
    ) {
        Ok(_) => Ok(()),
        Err(error) if dialog.is_fail_fast_triggered() => Err(scope
            .failure(connection, error)
            .step("could not settle click state", timeout_or_execution)),
        Err(_) => Ok(()),
    }
}

/// JavaScript capturing the current scroll offsets across the top document,
/// accessible same-origin iframes, open shadow roots, and scrollable elements.
const SCROLL_SNAPSHOT_SCRIPT: &str = r#"(function () {
  var entries = [];
  var visitedDocs = [];
  var num = function (v) {
    var n = Number(v);
    return isFinite(n) ? n : 0;
  };
  var nodeId = function (el) {
    if (!el || typeof el.getAttribute !== 'function') return '';
    var raw = el.getAttribute('id');
    return raw ? String(raw) : '';
  };
  var describeNode = function (el) {
    if (!el || el.nodeType !== 1) return 'element';
    var tag = el.tagName ? el.tagName.toLowerCase() : 'element';
    var id = nodeId(el);
    if (id) return tag + '#' + id;
    var tid = typeof el.getAttribute === 'function' ? el.getAttribute('data-testid') : '';
    if (tid) return tag + '[data-testid=' + JSON.stringify(String(tid)) + ']';
    var cls = '';
    if (typeof el.className === 'string' && el.className.trim()) {
      var parts = el.className.trim().split(/\s+/).slice(0, 2);
      if (parts.length > 0) cls = '.' + parts.join('.');
    }
    return tag + cls;
  };
  var canScrollAxis = function (overflow) {
    return overflow === 'auto' || overflow === 'scroll' || overflow === 'overlay' || overflow === 'hidden';
  };
  var walkRoot = function (root, doc, win, keyPrefix, scopeParts) {
    if (!root) return;
    var kids = root.children;
    if (!kids) return;
    var idCounts = Object.create(null);
    var tagCounts = Object.create(null);
    var se = doc.scrollingElement;
    for (var i = 0; i < kids.length; i++) {
      var child = kids[i];
      var cid = nodeId(child);
      var seg;
      if (cid) {
        var cIdx = idCounts[cid] || 0;
        idCounts[cid] = cIdx + 1;
        seg = '#' + cid + (cIdx > 0 ? '[' + cIdx + ']' : '');
      } else {
        var cTag = child.tagName ? child.tagName.toLowerCase() : 'el';
        var tIdx = tagCounts[cTag] || 0;
        tagCounts[cTag] = tIdx + 1;
        seg = cTag + '[' + tIdx + ']';
      }
      var childKey = keyPrefix + '/' + seg;
      if (child !== se) {
        var sx = num(child.scrollLeft);
        var sy = num(child.scrollTop);
        var sh = num(child.scrollHeight);
        var ch = num(child.clientHeight);
        var sw = num(child.scrollWidth);
        var cw = num(child.clientWidth);
        var track = sx !== 0 || sy !== 0;
        if (!track && (sh > ch || sw > cw)) {
          var cs = win ? win.getComputedStyle(child) : null;
          if (cs && (
            (sh > ch && canScrollAxis(cs.overflowY)) ||
            (sw > cw && canScrollAxis(cs.overflowX))
          )) {
            track = true;
          }
        }
        if (track) {
          var label = describeNode(child);
          if (scopeParts.length > 0) {
            label += ' (in ' + scopeParts.join(' > ') + ')';
          }
          entries.push({
            key: childKey,
            label: label,
            x: sx,
            y: sy
          });
        }
      }
      if (child.shadowRoot) {
        var nextScope = scopeParts.concat(['shadow root of ' + describeNode(child)]);
        walkRoot(child.shadowRoot, doc, win, childKey + '/::shadow', nextScope);
      }
      var tag = child.tagName ? child.tagName.toUpperCase() : '';
      if (tag === 'IFRAME' || tag === 'FRAME') {
        var subDoc = null;
        try {
          subDoc = child.contentDocument;
        } catch (e) {
          subDoc = null;
        }
        if (subDoc && visitedDocs.indexOf(subDoc) === -1) {
          var frameScope = scopeParts.concat([describeNode(child)]);
          walkDoc(subDoc, childKey + '/::frame', frameScope);
        }
      }
      walkRoot(child, doc, win, childKey, scopeParts);
    }
  };
  var walkDoc = function (doc, docKey, scopeParts) {
    if (!doc || visitedDocs.indexOf(doc) !== -1) return;
    visitedDocs.push(doc);
    var win = doc.defaultView || null;
    var se = doc.scrollingElement;
    var vx = num(win && typeof win.scrollX === 'number' ? win.scrollX : (se ? se.scrollLeft : 0));
    var vy = num(win && typeof win.scrollY === 'number' ? win.scrollY : (se ? se.scrollTop : 0));
    entries.push({
      key: docKey,
      label: scopeParts.length === 0 ? 'the page' : scopeParts.join(' > '),
      x: vx,
      y: vy
    });
    if (doc.documentElement) {
      walkRoot(doc.documentElement, doc, win, docKey, scopeParts);
    }
  };
  walkDoc(document, 'doc', []);
  return entries;
})()"#;

/// One scroll container entry captured by [`SCROLL_SNAPSHOT_SCRIPT`].
#[derive(Clone, Debug, PartialEq, Deserialize)]
struct ScrollEntry {
    key: String,
    label: String,
    x: f64,
    y: f64,
}

/// Snapshot of scroll offsets across the page, same-origin iframes, and open shadow roots.
#[derive(Clone, Debug, PartialEq)]
struct ScrollSnapshot {
    entries: Vec<ScrollEntry>,
}

/// One container whose scroll offset moved beyond the subpixel tolerance.
#[derive(Clone, Debug, PartialEq)]
struct ScrollChange {
    label: String,
    from: (f64, f64),
    to: (f64, f64),
}

/// Captures scroll offsets across the top document, accessible iframes,
/// open shadow roots, and scrollable ancestor containers.
fn read_drag_scroll_snapshot(
    session: &mut BrowserSession,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<ScrollSnapshot, StepError> {
    let scope = session.scope();
    let value = page_evaluate(
        session.connection_mut()?,
        &scope,
        SCROLL_SNAPSHOT_SCRIPT,
        deadline,
        dialog,
    )
    .map_err(|failure| failure.step("could not read the scroll state", timeout_or_execution))?;
    let entries: Vec<ScrollEntry> = serde_json::from_value(value).map_err(|error| {
        StepError::Environment(format!(
            "the browser returned an invalid scroll snapshot: {error}"
        ))
    })?;
    Ok(ScrollSnapshot { entries })
}

/// Returns every scroll container whose `(x, y)` moved by more than `0.5` px
/// between `before` and `after`.
fn diff_scroll_snapshots(before: &ScrollSnapshot, after: &ScrollSnapshot) -> Vec<ScrollChange> {
    let before_map: BTreeMap<&str, &ScrollEntry> = before
        .entries
        .iter()
        .map(|entry| (entry.key.as_str(), entry))
        .collect();
    let mut changes = Vec::new();
    for entry in &after.entries {
        let from = before_map
            .get(entry.key.as_str())
            .map_or((0.0, 0.0), |prev| (prev.x, prev.y));
        let to = (entry.x, entry.y);
        if (to.0 - from.0).abs() > 0.5 || (to.1 - from.1).abs() > 0.5 {
            changes.push(ScrollChange {
                label: entry.label.clone(),
                from,
                to,
            });
        }
    }
    changes
}

/// Formats the fail-closed error when resolving one endpoint of a mixed `at` +
/// locator drag scrolled the page or an inner container.
fn format_mixed_drag_scroll_error(
    from_desc: &str,
    to_desc: &str,
    resolved_desc: &str,
    at_side: &str,
    changes: &[ScrollChange],
) -> String {
    let details: Vec<String> = changes
        .iter()
        .map(|change| {
            format!(
                "{} from ({}, {}) to ({}, {})",
                change.label,
                coordinate_number(change.from.0),
                coordinate_number(change.from.1),
                coordinate_number(change.to.0),
                coordinate_number(change.to.1),
            )
        })
        .collect();
    format!(
        "cannot drag from {from_desc} to {to_desc}: resolving {resolved_desc} scrolled {}, invalidating the fixed `{at_side}.at` viewport coordinates; scroll first with `browser.scroll` or use deterministic locators for both endpoints",
        details.join(" and "),
    )
}

/// Fails closed when resolving one endpoint of a mixed `at` + located drag
/// scrolled the page or any container between `before` and `after`.
fn check_mixed_drag_scroll(
    from_desc: &str,
    to_desc: &str,
    resolved_desc: &str,
    at_side: &str,
    before: Option<&ScrollSnapshot>,
    after: Option<&ScrollSnapshot>,
) -> Result<(), StepError> {
    if let (Some(before), Some(after)) = (before, after) {
        let changes = diff_scroll_snapshots(before, after);
        if !changes.is_empty() {
            return Err(StepError::Execution(format_mixed_drag_scroll_error(
                from_desc,
                to_desc,
                resolved_desc,
                at_side,
                &changes,
            )));
        }
    }
    Ok(())
}

fn read_window_scroll(
    session: &mut BrowserSession,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(f64, f64), StepError> {
    let scope = session.scope();
    let value = page_evaluate(
        session.connection_mut()?,
        &scope,
        "({ x: window.scrollX || 0, y: window.scrollY || 0 })",
        deadline,
        dialog,
    )
    .map_err(|failure| {
        failure.step(
            "could not read the window scroll position",
            timeout_or_execution,
        )
    })?;
    let sx = value.get("x").and_then(Value::as_f64).unwrap_or(0.0);
    let sy = value.get("y").and_then(Value::as_f64).unwrap_or(0.0);
    Ok((sx, sy))
}

fn dispatch_mouse_move(
    session: &mut BrowserSession,
    target_desc: &str,
    action: &str,
    point: (f64, f64),
    buttons: u64,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(), StepError> {
    let mut params = json!({
        "type": "mouseMoved",
        "x": point.0,
        "y": point.1,
        "buttons": buttons,
    });
    if buttons != 0 {
        params["button"] = json!("left");
    }
    session.dispatch(
        target_desc,
        "Input.dispatchMouseEvent",
        params,
        action,
        deadline,
        dialog,
    )
}

/// Scrolls any enclosing same-origin frames into view when the local point `(px, py)`
/// lies outside that frame's viewport. `collectEnclosingFrames` returns
/// `[outermost, ..., innermost]`, so local coordinates transform outward from
/// `frames.length - 1` down to `0` (matching `mapLocalPointToViewport`).
const SCROLL_ENCLOSING_FRAMES_JS: &str = r#"var scrollEnclosingFrames = function (target, px, py) {
  var frames = collectEnclosingFrames(target);
  if (!frames) return;
  var curX = px;
  var curY = py;
  for (var i = frames.length - 1; i >= 0; i--) {
    var f = frames[i];
    var fDoc = f.ownerDocument || document;
    var fWin = fDoc.defaultView || window;
    var fb = frameTransform(f);
    if (!fb || !fb.ok) return;
    var nextX = fb.ox + fb.sx * curX;
    var nextY = fb.oy + fb.sy * curY;
    var fVw = fWin.innerWidth || (fDoc.documentElement && fDoc.documentElement.clientWidth) || 0;
    var fVh = fWin.innerHeight || (fDoc.documentElement && fDoc.documentElement.clientHeight) || 0;
    if (nextX < 0 || nextX >= fVw || nextY < 0 || nextY >= fVh) {
      f.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
      var fbAfter = frameTransform(f);
      if (fbAfter && fbAfter.ok) {
        nextX = fbAfter.ox + fbAfter.sx * curX;
        nextY = fbAfter.oy + fbAfter.sy * curY;
      }
      if (nextX < 0 || nextX >= fVw || nextY < 0 || nextY >= fVh) {
        fWin.scrollBy(nextX - fVw / 2, nextY - fVh / 2);
        var fbScrolled = frameTransform(f);
        if (fbScrolled && fbScrolled.ok) {
          nextX = fbScrolled.ox + fbScrolled.sx * curX;
          nextY = fbScrolled.oy + fbScrolled.sy * curY;
        }
      }
    }
    curX = nextX;
    curY = nextY;
  }
};"#;

fn scroll_located(
    session: &mut BrowserSession,
    target_desc: &str,
    located: Located,
    delta_x: Option<f64>,
    delta_y: Option<f64>,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    let helpers = FRAME_HELPERS_JS.as_str();
    let frame_scroll_helper = SCROLL_ENCLOSING_FRAMES_JS;
    if delta_x.is_none() && delta_y.is_none() {
        let into_view_fn = format!(
            r#"{helpers}
{frame_scroll_helper}
if (!el || !el.isConnected) return {{ ok: false }};
el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }});
var rect = el.getBoundingClientRect();
scrollEnclosingFrames(el, rect.left + rect.width / 2, rect.top + rect.height / 2);
return {{ ok: true }};"#
        );
        let outcome = session.run_on(
            target_desc,
            &located,
            &into_view_fn,
            "scroll into view",
            deadline,
            dialog,
        )?;
        if !outcome.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return Err(StepError::Execution(format!(
                "{target_desc} became detached before scrolling into view"
            )));
        }
        flush_scroll_frames(session, deadline, dialog)?;
        let (sx, sy) = read_window_scroll(session, deadline, dialog)?;
        session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
        return Ok(attach_dialog(
            json!({
                "scrolled": true,
                "into_view": true,
                "scroll_x": coordinate_number(sx),
                "scroll_y": coordinate_number(sy),
            }),
            dialog,
        ));
    }

    let dx = delta_x.unwrap_or(0.0);
    let dy = delta_y.unwrap_or(0.0);
    let container_fn = format!(
        r#"{helpers}
{frame_scroll_helper}
if (!el || !el.isConnected) return {{ status: 'detached' }};
var doc = el.ownerDocument || document;
var win = doc.defaultView || window;
var cs = win.getComputedStyle(el);
var isRoot = el === doc.documentElement || el === doc.body;
var canScrollY = (cs.overflowY === 'auto' || cs.overflowY === 'scroll' || cs.overflowY === 'overlay') && el.scrollHeight > el.clientHeight;
var canScrollX = (cs.overflowX === 'auto' || cs.overflowX === 'scroll' || cs.overflowX === 'overlay') && el.scrollWidth > el.clientWidth;
if (isRoot || canScrollX || canScrollY) {{
  if (isRoot) {{
    win.scrollBy({{ left: {dx}, top: {dy}, behavior: 'instant' }});
  }} else if (typeof el.scrollBy === 'function') {{
    el.scrollBy({{ left: {dx}, top: {dy}, behavior: 'instant' }});
  }} else {{
    el.scrollLeft += {dx};
    el.scrollTop += {dy};
  }}
  return {{
    status: 'scrolled',
    scroll_left: Number(el.scrollLeft || 0),
    scroll_top: Number(el.scrollTop || 0),
  }};
}}
var vis = clipVisibleRect(el, win, doc);
if (vis.left >= vis.right || vis.top >= vis.bottom) {{
  el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }});
  vis = clipVisibleRect(el, win, doc);
}}
var cx = vis.left < vis.right ? (vis.left + vis.right) / 2 : vis.rect.left + vis.rect.width / 2;
var cy = vis.top < vis.bottom ? (vis.top + vis.bottom) / 2 : vis.rect.top + vis.rect.height / 2;
scrollEnclosingFrames(el, cx, cy);
var mapped = mapLocalPointToViewport(el, cx, cy);
if (!mapped || !mapped.ok) return {{ status: 'unmappable', reason: mapped ? mapped.reason : 'could not map target' }};
return {{ status: 'wheel', x: mapped.x, y: mapped.y }};"#
    );
    let outcome = session.run_on(
        target_desc,
        &located,
        &container_fn,
        "scroll",
        deadline,
        dialog,
    )?;
    match outcome.get("status").and_then(Value::as_str) {
        Some("scrolled") => {
            flush_scroll_frames(session, deadline, dialog)?;
            let (sx, sy) = read_window_scroll(session, deadline, dialog)?;
            let left = outcome
                .get("scroll_left")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let top = outcome
                .get("scroll_top")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
            Ok(attach_dialog(
                json!({
                    "scrolled": true,
                    "scroll_left": coordinate_number(left),
                    "scroll_top": coordinate_number(top),
                    "scroll_x": coordinate_number(sx),
                    "scroll_y": coordinate_number(sy),
                }),
                dialog,
            ))
        }
        Some("wheel") => {
            let x = outcome.get("x").and_then(Value::as_f64).unwrap_or(0.0);
            let y = outcome.get("y").and_then(Value::as_f64).unwrap_or(0.0);
            dispatch_mouse_move(session, target_desc, "scroll", (x, y), 0, deadline, dialog)?;
            session.dispatch(
                target_desc,
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseWheel",
                    "x": x,
                    "y": y,
                    "deltaX": dx,
                    "deltaY": dy,
                }),
                "scroll",
                deadline,
                dialog,
            )?;
            flush_scroll_frames(session, deadline, dialog)?;
            let (sx, sy) = read_window_scroll(session, deadline, dialog)?;
            session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
            Ok(attach_dialog(
                json!({
                    "scrolled": true,
                    "scroll_x": coordinate_number(sx),
                    "scroll_y": coordinate_number(sy),
                }),
                dialog,
            ))
        }
        Some("unmappable") => Err(StepError::Execution(format!(
            "could not scroll {target_desc}: {}",
            outcome
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("transform could not be mapped")
        ))),
        _ => Err(StepError::Execution(format!(
            "{target_desc} became detached before scrolling"
        ))),
    }
}

fn run_scroll(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if has_ref_field(args) {
        if !sessions.is_interactive() {
            return Err(StepError::InvalidArguments(
                "invalid arguments: `ref` is only available inside `da session`".to_string(),
            ));
        }
        validate_scroll_session(args).map_err(StepError::InvalidArguments)?;
        let parsed: RefScrollArgs = parse(args)?;
        let deadline = Deadline::after(Duration::from_millis(parsed.timeout_ms));
        let mut dialog = DialogContext::fail_fast();
        let session = session(sessions)?;
        let target_desc = format!("ref `{}`", parsed.ref_id);
        let located = session.locate_ref_visible(&parsed.ref_id, deadline, &mut dialog)?;
        return scroll_located(
            session,
            &target_desc,
            located,
            parsed.delta_x,
            parsed.delta_y,
            deadline,
            &mut dialog,
        );
    }

    validate_scroll(args).map_err(StepError::InvalidArguments)?;
    let args: ScrollArgs = parse(args)?;
    let deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
    let mut dialog = DialogContext::from_arg(args.dialog.as_ref());

    if let Some(at) = &args.at {
        let session = session(sessions)?;
        let (width, height) = resolve_coordinates(session, at, deadline, &mut dialog)?;
        let target_desc = coordinate_target(at);
        let dx = args.delta_x.unwrap_or(0.0);
        let dy = args.delta_y.unwrap_or(0.0);
        dispatch_mouse_move(
            session,
            &target_desc,
            "scroll",
            (at.x, at.y),
            0,
            deadline,
            &mut dialog,
        )?;
        session.dispatch(
            &target_desc,
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseWheel",
                "x": at.x,
                "y": at.y,
                "deltaX": dx,
                "deltaY": dy,
            }),
            "scroll",
            deadline,
            &mut dialog,
        )?;
        flush_scroll_frames(session, deadline, &mut dialog)?;
        let (sx, sy) = read_window_scroll(session, deadline, &mut dialog)?;
        session.ensure_current_page_origin_allowed_with_dialog(&mut dialog)?;
        let mut result = coordinate_result(at, width, height);
        result["scrolled"] = json!(true);
        result["scroll_x"] = coordinate_number(sx);
        result["scroll_y"] = coordinate_number(sy);
        session.last_target_bounds = Some(bounds_from_point(at.x, at.y, width, height));
        return Ok(attach_dialog(result, &mut dialog));
    }

    if has_scroll_locator_field(&args) {
        let locator = Locator::from_args(
            &args.css,
            &args.xpath,
            &args.text,
            &args.role,
            &args.name,
            &args.testid,
        )
        .map_err(StepError::InvalidArguments)?;
        let target = ElementTarget::from_parts(locator, args.within.as_deref(), args.nth)
            .map_err(StepError::InvalidArguments)?;
        let session = session(sessions)?;
        let target_desc = target.describe_with(&session.testid_attribute);
        let located = session.locate_target(&target, deadline, &mut dialog)?;
        return scroll_located(
            session,
            &target_desc,
            located,
            args.delta_x,
            args.delta_y,
            deadline,
            &mut dialog,
        );
    }

    let dx = args.delta_x.unwrap_or(0.0);
    let dy = args.delta_y.unwrap_or(0.0);
    let session = session(sessions)?;
    {
        let scope = session.scope();
        let connection = session.connection_mut()?;
        page_evaluate(
            connection,
            &scope,
            &format!("window.scrollBy({{ left: {dx}, top: {dy}, behavior: 'instant' }})"),
            deadline,
            &mut dialog,
        )
        .map_err(|failure| failure.step("could not scroll the viewport", timeout_or_execution))?;
    }
    flush_scroll_frames(session, deadline, &mut dialog)?;
    let (sx, sy) = read_window_scroll(session, deadline, &mut dialog)?;
    session.ensure_current_page_origin_allowed_with_dialog(&mut dialog)?;
    Ok(attach_dialog(
        json!({
            "scrolled": true,
            "scroll_x": coordinate_number(sx),
            "scroll_y": coordinate_number(sy),
        }),
        &mut dialog,
    ))
}

fn hover_actionable(
    session: &mut BrowserSession,
    target_desc: &str,
    actionable: ActionableTarget,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<Value, StepError> {
    let bounds = bounds_from_actionable(&actionable, (session.width, session.height));
    let located = actionable.located;
    dispatch_mouse_move(
        session,
        target_desc,
        "hover",
        (actionable.x, actionable.y),
        0,
        deadline,
        dialog,
    )?;
    flush_scroll_frames(session, deadline, dialog)?;
    session.last_target_bounds = Some(bounds);
    let text = match session.run_on(
        target_desc,
        &located,
        TEXT_BODY,
        "read the text of",
        deadline,
        dialog,
    ) {
        Ok(value) => value.as_str().map(str::to_string),
        Err(error) if dialog.is_fail_fast_triggered() => return Err(error),
        Err(_) => None,
    };
    let mut result = json!({ "hovered": true });
    if let Some(text) = text
        && !text.trim().is_empty()
    {
        result["text"] = json!(text.trim());
    }
    session.ensure_current_page_origin_allowed_with_dialog(dialog)?;
    Ok(attach_dialog(result, dialog))
}

fn run_hover(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    if has_ref_field(args) {
        if !sessions.is_interactive() {
            return Err(StepError::InvalidArguments(
                "invalid arguments: `ref` is only available inside `da session`".to_string(),
            ));
        }
        validate_hover_session(args).map_err(StepError::InvalidArguments)?;
        let parsed: RefClickWaitArgs = parse(args)?;
        let deadline = Deadline::after(Duration::from_millis(parsed.timeout_ms));
        let mut dialog = DialogContext::fail_fast();
        let session = session(sessions)?;
        let target_desc = format!("ref `{}`", parsed.ref_id);
        let actionable = session.locate_ref_actionable(&parsed.ref_id, deadline, &mut dialog)?;
        return hover_actionable(session, &target_desc, actionable, deadline, &mut dialog);
    }

    validate_hover(args).map_err(StepError::InvalidArguments)?;
    let args: HoverArgs = parse(args)?;
    let deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
    let mut dialog = DialogContext::from_arg(args.dialog.as_ref());
    if let Some(at) = &args.at {
        let session = session(sessions)?;
        let (width, height) = resolve_coordinates(session, at, deadline, &mut dialog)?;
        let target_desc = coordinate_target(at);
        dispatch_mouse_move(
            session,
            &target_desc,
            "hover",
            (at.x, at.y),
            0,
            deadline,
            &mut dialog,
        )?;
        flush_scroll_frames(session, deadline, &mut dialog)?;
        session.ensure_current_page_origin_allowed_with_dialog(&mut dialog)?;
        let mut result = coordinate_result(at, width, height);
        result["hovered"] = json!(true);
        session.last_target_bounds = Some(bounds_from_point(at.x, at.y, width, height));
        return Ok(attach_dialog(result, &mut dialog));
    }

    let locator = Locator::from_args(
        &args.css,
        &args.xpath,
        &args.text,
        &args.role,
        &args.name,
        &args.testid,
    )
    .map_err(StepError::InvalidArguments)?;
    let target = ElementTarget::from_parts(locator, args.within.as_deref(), args.nth)
        .map_err(StepError::InvalidArguments)?;
    let session = session(sessions)?;
    let target_desc = target.describe_with(&session.testid_attribute);
    let actionable = session.locate_actionable_target(&target, deadline, &mut dialog)?;
    hover_actionable(session, &target_desc, actionable, deadline, &mut dialog)
}

#[derive(Default)]
struct DragEndpointSynth {
    locator: Option<Value>,
    ref_id: Option<String>,
    fragile: bool,
    viewport: Option<(u32, u32)>,
}

struct ResolvedDragEndpoint {
    desc: String,
    located: Option<Located>,
    x: f64,
    y: f64,
    rect: Option<ElementRect>,
    viewport: Option<(u32, u32)>,
    synth: DragEndpointSynth,
}

fn update_drag_metadata(
    session: &mut BrowserSession,
    from: &DragEndpointSynth,
    to: &DragEndpointSynth,
) {
    let has_any = from.ref_id.is_some()
        || to.ref_id.is_some()
        || from.viewport.is_some()
        || to.viewport.is_some();
    if !has_any {
        return;
    }
    let mut synth = serde_json::Map::new();
    if let Some(ref_id) = &from.ref_id {
        synth.insert("from_ref".to_string(), json!(ref_id));
    }
    if let Some(locator) = &from.locator {
        synth.insert("from".to_string(), locator.clone());
        synth.insert("from_fragile".to_string(), json!(from.fragile));
    }
    if let Some(ref_id) = &to.ref_id {
        synth.insert("to_ref".to_string(), json!(ref_id));
    }
    if let Some(locator) = &to.locator {
        synth.insert("to".to_string(), locator.clone());
        synth.insert("to_fragile".to_string(), json!(to.fragile));
    }
    if let Some((w, h)) = from.viewport.or(to.viewport) {
        synth.insert("viewport".to_string(), json!({ "width": w, "height": h }));
    }
    let combined_ref = match (&from.ref_id, &to.ref_id) {
        (Some(a), Some(b)) => Some(format!("{a}/{b}")),
        (Some(a), None) => Some(a.clone()),
        (None, Some(b)) => Some(b.clone()),
        (None, None) => None,
    };
    let mut meta = serde_json::Map::new();
    if let Some(r) = combined_ref {
        meta.insert("ref".to_string(), json!(r));
    }
    meta.insert("fragile".to_string(), json!(from.fragile || to.fragile));
    meta.insert("synthesized_locator".to_string(), Value::Object(synth));
    session.step_metadata = Some(Value::Object(meta));
}

fn resolve_drag_endpoint(
    session: &mut BrowserSession,
    endpoint: &DragEndpointArgs,
    side: &str,
    interactive: bool,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<ResolvedDragEndpoint, StepError> {
    if let Some(ref_id) = &endpoint.ref_id {
        if !interactive {
            return Err(StepError::InvalidArguments(format!(
                "invalid arguments: `{side}.ref` is only available inside `da session`"
            )));
        }
        let desc = format!("{side} ref `{ref_id}`");
        let (actionable, locator, fragile) =
            session.resolve_drag_ref_actionable(ref_id, deadline, dialog)?;
        return Ok(ResolvedDragEndpoint {
            desc,
            located: Some(actionable.located),
            x: actionable.x,
            y: actionable.y,
            rect: actionable.rect,
            viewport: actionable.viewport,
            synth: DragEndpointSynth {
                locator: Some(locator),
                ref_id: Some(ref_id.clone()),
                fragile,
                viewport: None,
            },
        });
    }
    if let Some(at) = &endpoint.at {
        let (width, height) = resolve_coordinates(session, at, deadline, dialog)?;
        return Ok(ResolvedDragEndpoint {
            desc: format!("{side} {}", coordinate_target(at)),
            located: None,
            x: at.x,
            y: at.y,
            rect: None,
            viewport: Some((width, height)),
            synth: DragEndpointSynth {
                viewport: Some((width, height)),
                ..DragEndpointSynth::default()
            },
        });
    }
    let locator = Locator::from_args(
        &endpoint.css,
        &endpoint.xpath,
        &endpoint.text,
        &endpoint.role,
        &endpoint.name,
        &endpoint.testid,
    )
    .map_err(|err| StepError::InvalidArguments(format!("{side}: {err}")))?;
    let target = ElementTarget::from_parts(locator, endpoint.within.as_deref(), endpoint.nth)
        .map_err(|err| StepError::InvalidArguments(format!("{side}: {err}")))?;
    let desc = format!("{side} {}", target.describe_with(&session.testid_attribute));
    let actionable = session.locate_actionable_target(&target, deadline, dialog)?;
    Ok(ResolvedDragEndpoint {
        desc,
        located: Some(actionable.located),
        x: actionable.x,
        y: actionable.y,
        rect: actionable.rect,
        viewport: actionable.viewport,
        synth: DragEndpointSynth::default(),
    })
}

fn poll_drag_intercepted(session: &mut BrowserSession) -> Result<Option<Value>, StepError> {
    let connection = session.connection_mut()?;
    let _ = connection.poll_messages();
    match connection.take_queued_method("Input.dragIntercepted") {
        Some(event) => Ok(Some(event)),
        None => {
            std::thread::sleep(Duration::from_millis(12));
            let _ = connection.poll_messages();
            Ok(connection.take_queued_method("Input.dragIntercepted"))
        }
    }
}

fn dispatch_drag_gesture(
    session: &mut BrowserSession,
    from: &ResolvedDragEndpoint,
    to: &mut ResolvedDragEndpoint,
    mid_drag_to: Option<Located>,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(), StepError> {
    session.dispatch(
        &from.desc,
        "Input.setInterceptDrags",
        json!({ "enabled": true }),
        "enable drag interception for",
        deadline,
        dialog,
    )?;

    let inner_result: Result<(), StepError> = (|| {
        dispatch_mouse_move(
            session,
            &from.desc,
            "drag",
            (from.x, from.y),
            0,
            deadline,
            dialog,
        )?;
        session.dispatch(
            &from.desc,
            "Input.dispatchMouseEvent",
            json!({
                "type": "mousePressed",
                "x": from.x,
                "y": from.y,
                "button": "left",
                "buttons": 1,
                "clickCount": 1,
            }),
            "press",
            deadline,
            dialog,
        )?;

        let mut intercepted = None;
        if let Some(to_loc) = mid_drag_to {
            // Kick off pointer motion across Chromium's drag threshold while `from`
            // is still under the pointer, then bring the offscreen target into view.
            let nudge_y = if from.y > 24.0 {
                from.y - 12.0
            } else {
                from.y + 12.0
            };
            const INIT_STEPS: u32 = 3;
            for step in 1..=INIT_STEPS {
                let ratio = f64::from(step) / f64::from(INIT_STEPS);
                let yi = from.y + (nudge_y - from.y) * ratio;
                dispatch_mouse_move(
                    session,
                    &from.desc,
                    "drag",
                    (from.x, yi),
                    1,
                    deadline,
                    dialog,
                )?;
                std::thread::sleep(Duration::from_millis(6));
            }
            intercepted = poll_drag_intercepted(session)?;

            let refreshed_to =
                session.wait_located_actionable(&to.desc, to_loc.0, deadline, dialog)?;
            to.x = refreshed_to.x;
            to.y = refreshed_to.y;

            const REM_STEPS: u32 = 7;
            for step in 1..=REM_STEPS {
                let ratio = f64::from(step) / f64::from(REM_STEPS);
                let xi = from.x + (to.x - from.x) * ratio;
                let yi = nudge_y + (to.y - nudge_y) * ratio;
                dispatch_mouse_move(session, &to.desc, "drag", (xi, yi), 1, deadline, dialog)?;
                std::thread::sleep(Duration::from_millis(6));
            }
        } else {
            const DRAG_STEPS: u32 = 10;
            for step in 1..=DRAG_STEPS {
                let ratio = f64::from(step) / f64::from(DRAG_STEPS);
                let xi = from.x + (to.x - from.x) * ratio;
                let yi = from.y + (to.y - from.y) * ratio;
                dispatch_mouse_move(session, &to.desc, "drag", (xi, yi), 1, deadline, dialog)?;
                std::thread::sleep(Duration::from_millis(6));
            }
        }

        if intercepted.is_none() {
            intercepted = poll_drag_intercepted(session)?;
        }

        if let Some(event) = intercepted {
            let data = event
                .pointer("/params/data")
                .cloned()
                .unwrap_or_else(|| json!({ "items": [], "dragOperationsMask": 1 }));
            for event_type in ["dragEnter", "dragOver", "drop"] {
                session.dispatch(
                    &to.desc,
                    "Input.dispatchDragEvent",
                    json!({
                        "type": event_type,
                        "x": to.x,
                        "y": to.y,
                        "data": data,
                    }),
                    event_type,
                    deadline,
                    dialog,
                )?;
            }
        }

        session.dispatch(
            &to.desc,
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseReleased",
                "x": to.x,
                "y": to.y,
                "button": "left",
                "buttons": 0,
                "clickCount": 1,
            }),
            "release",
            deadline,
            dialog,
        )?;
        Ok(())
    })();

    let disable_result = session.dispatch(
        &to.desc,
        "Input.setInterceptDrags",
        json!({ "enabled": false }),
        "disable drag interception after",
        deadline,
        dialog,
    );
    inner_result?;
    disable_result
}

fn run_drag(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let interactive = sessions.is_interactive();
    let parsed: DragArgs = parse(args)?;
    check_timeout(parsed.timeout_ms).map_err(StepError::InvalidArguments)?;
    validate_drag_endpoint(&parsed.from, "from", interactive)
        .map_err(StepError::InvalidArguments)?;
    validate_drag_endpoint(&parsed.to, "to", interactive).map_err(StepError::InvalidArguments)?;

    let deadline = Deadline::after(Duration::from_millis(parsed.timeout_ms));
    let has_ref = parsed.from.ref_id.is_some() || parsed.to.ref_id.is_some();
    let mut dialog = if interactive && has_ref {
        DialogContext::fail_fast()
    } else {
        DialogContext::from_arg(parsed.dialog.as_ref())
    };
    let session = session(sessions)?;

    let from_is_located = parsed.from.at.is_none();
    let to_is_located = parsed.to.at.is_none();
    let scroll_before_from = if from_is_located && !to_is_located {
        Some(read_drag_scroll_snapshot(session, deadline, &mut dialog)?)
    } else {
        None
    };

    let mut from = resolve_drag_endpoint(
        session,
        &parsed.from,
        "from",
        interactive,
        deadline,
        &mut dialog,
    )?;
    let empty_to = DragEndpointSynth::default();
    if interactive {
        update_drag_metadata(session, &from.synth, &empty_to);
    }
    let scroll_after_from = if from_is_located ^ to_is_located {
        Some(read_drag_scroll_snapshot(session, deadline, &mut dialog)?)
    } else {
        None
    };

    let mut to = resolve_drag_endpoint(
        session,
        &parsed.to,
        "to",
        interactive,
        deadline,
        &mut dialog,
    )?;
    if interactive {
        update_drag_metadata(session, &from.synth, &to.synth);
    }
    let scroll_after_to = if to_is_located {
        Some(read_drag_scroll_snapshot(session, deadline, &mut dialog)?)
    } else {
        None
    };

    // Guard mixed `at` + located drags: if resolving the located endpoint scrolled
    // the page or any container (including shadow roots or same-origin iframes),
    // the fixed viewport `at` coordinates no longer point at the same page content.
    // Fail closed before dispatching any mouse events.
    if from.located.is_none() && to.located.is_some() {
        check_mixed_drag_scroll(
            &from.desc,
            &to.desc,
            &to.desc,
            "from",
            scroll_after_from.as_ref(),
            scroll_after_to.as_ref(),
        )?;
    }
    if from.located.is_some() && to.located.is_none() {
        check_mixed_drag_scroll(
            &from.desc,
            &to.desc,
            &from.desc,
            "to",
            scroll_before_from.as_ref(),
            scroll_after_from.as_ref(),
        )?;
    }

    // Re-inspect `from` if resolving `to` may have scrolled the page or a container.
    // When `from` and `to` cannot fit in the viewport or container simultaneously,
    // bring `from` into view for `mousePressed` and defer bringing `to` back into
    // view until mid-drag.
    let mut mid_drag_to = None;
    if let (Some(from_loc), Some(to_loc)) = (from.located.take(), to.located.take()) {
        let refreshed_from =
            session.wait_located_actionable(&from.desc, from_loc.0, deadline, &mut dialog)?;
        let moved =
            (refreshed_from.x - from.x).abs() > 0.5 || (refreshed_from.y - from.y).abs() > 0.5;
        from.x = refreshed_from.x;
        from.y = refreshed_from.y;
        from.rect = refreshed_from.rect.or(from.rect);
        from.viewport = refreshed_from.viewport.or(from.viewport);
        let scroll_after_refresh = read_drag_scroll_snapshot(session, deadline, &mut dialog)?;
        let scrolled = scroll_after_to
            .as_ref()
            .is_some_and(|before| !diff_scroll_snapshots(before, &scroll_after_refresh).is_empty());
        if scrolled {
            mid_drag_to = Some(to_loc);
        } else if moved {
            let refreshed_to =
                session.wait_located_actionable(&to.desc, to_loc.0, deadline, &mut dialog)?;
            to.x = refreshed_to.x;
            to.y = refreshed_to.y;
            to.rect = refreshed_to.rect.or(to.rect);
            to.viewport = refreshed_to.viewport.or(to.viewport);
        }
    }

    dispatch_drag_gesture(session, &from, &mut to, mid_drag_to, deadline, &mut dialog)?;
    session.ensure_current_page_origin_allowed_with_dialog(&mut dialog)?;

    let min_x = from.x.min(to.x);
    let min_y = from.y.min(to.y);
    let span_w = (from.x - to.x).abs();
    let span_h = (from.y - to.y).abs();
    let mut drag_bounds = json!({
        "x": coordinate_number(min_x),
        "y": coordinate_number(min_y),
        "width": coordinate_number(span_w),
        "height": coordinate_number(span_h),
        "from": { "x": coordinate_number(from.x), "y": coordinate_number(from.y) },
        "to": { "x": coordinate_number(to.x), "y": coordinate_number(to.y) },
    });
    if let Some(rect) = from.rect {
        drag_bounds["from_bounds"] = json!({
            "x": coordinate_number(rect.x),
            "y": coordinate_number(rect.y),
            "width": coordinate_number(rect.width.max(0.0)),
            "height": coordinate_number(rect.height.max(0.0)),
        });
    }
    if let Some(rect) = to.rect {
        drag_bounds["to_bounds"] = json!({
            "x": coordinate_number(rect.x),
            "y": coordinate_number(rect.y),
            "width": coordinate_number(rect.width.max(0.0)),
            "height": coordinate_number(rect.height.max(0.0)),
        });
    }
    let vp = from
        .viewport
        .or(to.viewport)
        .or(from.synth.viewport)
        .or(to.synth.viewport)
        .unwrap_or((session.width, session.height));
    if vp.0 > 0 && vp.1 > 0 {
        drag_bounds["viewport"] = json!({ "width": vp.0, "height": vp.1 });
    }
    session.last_target_bounds = Some(drag_bounds);

    let mut result = json!({
        "dragged": true,
        "from": { "x": coordinate_number(from.x), "y": coordinate_number(from.y) },
        "to": { "x": coordinate_number(to.x), "y": coordinate_number(to.y) },
    });
    if let Some((w, h)) = from.synth.viewport.or(to.synth.viewport) {
        result["viewport"] = json!({ "width": w, "height": h });
    }
    Ok(attach_dialog(result, &mut dialog))
}

fn grant_clipboard_permissions(
    connection: &mut Connection,
    scope: &PageScope,
    origin: &str,
    browser_context_id: Option<&str>,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(), PageFailure> {
    let mut perm_params = json!({
        "permissions": ["clipboardReadWrite", "clipboardSanitizedWrite"],
    });
    if !origin.is_empty() && origin != "null" {
        perm_params["origin"] = json!(origin);
    }
    if let Some(bc_id) = browser_context_id {
        perm_params["browserContextId"] = json!(bc_id);
    }
    browser_call(
        connection,
        scope,
        "Browser.grantPermissions",
        perm_params,
        deadline,
        dialog,
    )
    .map(|_| ())
}

fn enable_focus_emulation(
    connection: &mut Connection,
    scope: &PageScope,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(), PageFailure> {
    page_call(
        connection,
        scope,
        "Emulation.setFocusEmulationEnabled",
        json!({ "enabled": true }),
        deadline,
        dialog,
    )
    .map(|_| ())
}

fn ensure_clipboard_isolated(session: &BrowserSession, step_name: &str) -> Result<(), StepError> {
    if session.connect.is_some() || matches!(session.origin, Some(Origin::Connected)) {
        let endpoint = session.connect.as_deref().unwrap_or("external browser");
        return Err(StepError::Environment(format!(
            "`{step_name}` cannot run on a connected external browser (`connect: {endpoint}`): `browser.set_clipboard` and `browser.read_clipboard` require an isolated `da`-launched `headless: true` browser so secrets and host OS clipboard contents never cross the session boundary"
        )));
    }
    if !session.headless {
        return Err(StepError::Environment(format!(
            "`{step_name}` cannot run with `headless: false`: headed browsers back `navigator.clipboard` onto the host OS clipboard; `browser.set_clipboard` and `browser.read_clipboard` require an isolated `da`-launched `headless: true` browser so secrets and host OS clipboard contents never cross the session boundary"
        )));
    }
    Ok(())
}

fn ensure_clipboard_ready(
    session: &mut BrowserSession,
    step_name: &str,
    deadline: Deadline,
    dialog: &mut DialogContext,
) -> Result<(), StepError> {
    ensure_clipboard_isolated(session, step_name)?;
    let scope = session.scope();
    let info = {
        let connection = session.connection_mut()?;
        page_evaluate(
            connection,
            &scope,
            "(() => ({ hasClipboard: Boolean(window.navigator && navigator.clipboard), origin: String(window.location && window.location.origin ? window.location.origin : ''), href: String(window.location && window.location.href ? window.location.href : '') }))()",
            deadline,
            dialog,
        )
        .map_err(|failure| failure.step("could not inspect clipboard availability", timeout_or_execution))?
    };
    let has_clipboard = info
        .get("hasClipboard")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !has_clipboard {
        let href = info
            .get("href")
            .and_then(Value::as_str)
            .unwrap_or("about:blank");
        return Err(StepError::Execution(format!(
            "clipboard access is unavailable on `{href}`: `navigator.clipboard` requires a secure context (`http://127.0.0.1`, `http://localhost`, `https://`, or `file://`)"
        )));
    }
    let origin = info.get("origin").and_then(Value::as_str).unwrap_or("");
    let browser_context_id = session.browser_context_id.clone();
    {
        let connection = session.connection_mut()?;
        grant_clipboard_permissions(
            connection,
            &scope,
            origin,
            browser_context_id.as_deref(),
            deadline,
            dialog,
        )
        .map_err(|failure| {
            failure.step(
                "could not grant browser clipboard permissions",
                timeout_or_execution,
            )
        })?;
    }
    if !session
        .clipboard_origins
        .iter()
        .any(|known| known == origin)
        && session.clipboard_origins.len() < tabs::MAX_TABS
    {
        session.clipboard_origins.push(origin.to_string());
    }
    if session.clipboard_focus_page.as_deref() != Some(session.page.as_str()) {
        {
            let connection = session.connection_mut()?;
            enable_focus_emulation(connection, &scope, deadline, dialog).map_err(|failure| {
                failure.step(
                    "could not enable focus emulation for browser clipboard access",
                    timeout_or_execution,
                )
            })?;
        }
        session.clipboard_focus_page = Some(session.page.clone());
    }
    Ok(())
}

fn run_set_clipboard(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: SetClipboardArgs = parse(args)?;
    check_timeout(args.timeout_ms).map_err(StepError::InvalidArguments)?;
    let deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
    let mut dialog = DialogContext::fail_fast();
    let session = session(sessions)?;
    ensure_clipboard_ready(session, STEP_NAMES[14], deadline, &mut dialog)?;

    let encoded_text = serde_json::to_string(&args.text).map_err(|error| {
        StepError::InvalidArguments(format!("could not encode clipboard text: {error}"))
    })?;
    let script = format!(
        "(async () => {{ await navigator.clipboard.writeText({encoded_text}); return true; }})()"
    );
    session.ensure_current_page_origin_allowed_with_dialog(&mut dialog)?;
    let scope = session.scope();
    let connection = session.connection_mut()?;
    page_evaluate_async(connection, &scope, &script, true, deadline, &mut dialog).map_err(
        |failure| {
            failure.step(
                "could not write text to the browser clipboard",
                timeout_or_execution,
            )
        },
    )?;
    session.ensure_current_page_origin_allowed_with_dialog(&mut dialog)?;
    Ok(json!({ "characters": args.text.chars().count() }))
}

fn run_read_clipboard(args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
    let args: ReadClipboardArgs = parse(args)?;
    check_timeout(args.timeout_ms).map_err(StepError::InvalidArguments)?;
    let deadline = Deadline::after(Duration::from_millis(args.timeout_ms));
    let mut dialog = DialogContext::fail_fast();
    let session = session(sessions)?;
    ensure_clipboard_ready(session, STEP_NAMES[15], deadline, &mut dialog)?;

    session.ensure_current_page_origin_allowed_with_dialog(&mut dialog)?;
    let scope = session.scope();
    let connection = session.connection_mut()?;
    let value = page_evaluate_async(
        connection,
        &scope,
        "(async () => String(await navigator.clipboard.readText()))()",
        true,
        deadline,
        &mut dialog,
    )
    .map_err(|failure| {
        failure.step(
            "could not read text from the browser clipboard",
            timeout_or_execution,
        )
    })?;
    session.ensure_current_page_origin_allowed_with_dialog(&mut dialog)?;
    let text = value.as_str().unwrap_or_default().to_string();
    Ok(json!({ "text": text }))
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;
    use crate::core::registry::Registry;

    fn registry() -> Registry {
        let mut registry = Registry::new();
        register(&mut registry).expect("the browser steps must register");
        registry
    }

    fn definition(name: &str) -> crate::core::registry::StepRef<'static> {
        static REGISTRY: std::sync::OnceLock<Registry> = std::sync::OnceLock::new();
        REGISTRY
            .get_or_init(registry)
            .get(name)
            .unwrap_or_else(|| panic!("`{name}` must be registered"))
    }

    /// Merges the keys of `extra` into the `base` mapping.
    fn add_fields(base: Value, extra: Value) -> Value {
        let mut merged = base;
        if let (Some(entries), Value::Object(extra)) = (merged.as_object_mut(), extra) {
            entries.extend(extra);
        }
        merged
    }

    #[test]
    fn every_browser_step_is_registered_with_a_schema_and_a_description() {
        let registry = registry();
        for name in STEP_NAMES {
            let definition = registry
                .get(name)
                .unwrap_or_else(|| panic!("`{name}` must be registered"));
            assert_eq!(definition.name, name);
            assert!(
                !definition.description.is_empty(),
                "`{name}` must describe itself"
            );
            assert_eq!(
                definition.args_schema["type"], "object",
                "`{name}` must take an object: {}",
                definition.args_schema
            );
            assert_eq!(
                definition.args_schema["additionalProperties"], false,
                "`{name}` must refuse unknown arguments: {}",
                definition.args_schema
            );
        }
        assert_eq!(
            registry.names().len(),
            STEP_NAMES.len(),
            "only the browser steps this module declares may be registered by it"
        );
        assert!(
            registry.observer(network::OBSERVER_NAME).is_some(),
            "the browser module must register its network observer"
        );
    }

    #[test]
    fn only_read_and_wait_allow_retry() {
        let within_args = json!({ "css": "#status", "within": { "css": "#embed" } });
        for name in ["browser.read", "browser.wait", "browser.read_clipboard"] {
            let def = definition(name);
            for args in [json!({}), within_args.clone()] {
                assert!(
                    def.check_retry(&args).is_ok(),
                    "`{name}` must allow retry for {args}"
                );
            }
        }
        for name in [
            "browser.open",
            "browser.click",
            "browser.type",
            "browser.upload",
            "browser.press",
            "browser.screenshot",
            "browser.set_cookies",
            "browser.save_state",
            "browser.switch_tab",
            "browser.scroll",
            "browser.hover",
            "browser.drag",
            "browser.set_clipboard",
            "browser.select",
            "browser.mock",
        ] {
            let def = definition(name);
            for args in [json!({}), within_args.clone()] {
                let error = def
                    .check_retry(&args)
                    .err()
                    .unwrap_or_else(|| panic!("`{name}` must reject retry for {args}"));
                assert!(error.contains("cannot use `retry`"), "{name}: {error}");
            }
        }
    }

    #[test]
    fn drag_lint_warnings_report_bare_coordinates_on_both_endpoints() {
        let def = definition("browser.drag");
        let both_bare = def.lint_warnings(&json!({
            "from": { "at": { "x": 10, "y": 20 } },
            "to": { "at": { "x": 50, "y": 60 } },
        }));
        assert_eq!(both_bare.len(), 4, "{both_bare:?}");
        assert!(both_bare[0].starts_with("`from` ") && both_bare[2].starts_with("`to` "));

        let pinned = def.lint_warnings(&json!({
            "from": { "at": { "x": 10, "y": 20, "viewport": { "width": 1280, "height": 720 } } },
            "to": { "css": "#drop" },
        }));
        assert_eq!(pinned.len(), 1, "{pinned:?}");
    }

    #[test]
    fn page_failure_treats_closed_target_method_and_transport_as_death() {
        let scope = PageScope {
            target_id: "t-1".to_string(),
            session_id: "s-1".to_string(),
        };
        for error in [
            CdpError::Transport("socket closed".to_string()),
            CdpError::Method {
                method: "Runtime.evaluate".to_string(),
                message: "Session with given id not found.".to_string(),
            },
            CdpError::Method {
                method: "Runtime.evaluate".to_string(),
                message: "No target with given id found".to_string(),
            },
        ] {
            let failure = PageFailure(Box::new(PageFailureDetail {
                error,
                events: Vec::new(),
                scope: scope.clone(),
            }));
            assert!(failure.is_death());
            assert!(matches!(
                failure.step("failed", execution_error),
                StepError::Environment(_)
            ));
        }

        let ordinary = PageFailure(Box::new(PageFailureDetail {
            error: CdpError::Method {
                method: "DOM.resolveNode".to_string(),
                message: "Could not find node with given id".to_string(),
            },
            events: Vec::new(),
            scope,
        }));
        assert!(!ordinary.is_death());
        assert!(matches!(
            ordinary.step("failed", execution_error),
            StepError::Execution(_)
        ));
    }

    #[test]
    fn open_defaults_and_bounds_are_in_the_schema_and_in_validate() {
        let definition = definition("browser.open");
        assert_eq!(
            definition.args_schema["required"],
            json!(["url"]),
            "only `url` is required: {}",
            definition.args_schema
        );
        assert_eq!(definition.args_schema["properties"]["width"]["minimum"], 1);
        assert_eq!(definition.args_schema["properties"]["height"]["minimum"], 1);
        assert_eq!(definition.args_schema["properties"]["url"]["minLength"], 1);
        assert_eq!(
            definition.args_schema["properties"]["timeout_ms"]["minimum"],
            1
        );
        assert_eq!(
            definition.args_schema["properties"]["connect"]["type"],
            "string"
        );

        assert!(
            definition
                .validate(&json!({"url": "http://127.0.0.1:1/"}))
                .is_ok()
        );
        assert!(
            definition
                .validate(&json!({"url": "http://127.0.0.1:1/", "timeout_ms": 30000}))
                .is_ok(),
            "a navigation timeout is a valid argument"
        );
        assert!(
            definition
                .validate(&json!({
                    "url": "http://127.0.0.1:1/",
                    "connect": "http://127.0.0.1:9222"
                }))
                .is_ok(),
            "a loopback connect endpoint is a valid argument"
        );
        for (label, args) in [
            ("missing url", json!({})),
            ("empty url", json!({"url": ""})),
            ("zero width", json!({"url": "http://x/", "width": 0})),
            ("zero height", json!({"url": "http://x/", "height": 0})),
            ("zero timeout", json!({"url": "http://x/", "timeout_ms": 0})),
            ("unknown", json!({"url": "http://x/", "bogus": true})),
            (
                "remote connect",
                json!({"url": "http://x/", "connect": "http://192.168.1.1:9222"}),
            ),
            (
                "connect with headless",
                json!({"url": "http://x/", "connect": "http://127.0.0.1:9222", "headless": true}),
            ),
            (
                "connect with width",
                json!({"url": "http://x/", "connect": "http://127.0.0.1:9222", "width": 800}),
            ),
            (
                "connect with height",
                json!({"url": "http://x/", "connect": "http://127.0.0.1:9222", "height": 600}),
            ),
        ] {
            assert!(
                definition.validate(&args).is_err(),
                "{label} must be refused: {args}"
            );
        }
    }

    #[test]
    fn a_locator_is_exactly_one_of_five_forms() {
        for step in [
            "browser.click",
            "browser.type",
            "browser.upload",
            "browser.read",
        ] {
            let definition = definition(step);
            let branches = definition.args_schema["oneOf"]
                .as_array()
                .unwrap_or_else(|| panic!("`{step}` must declare oneOf"));
            // Five locator forms, plus `at` and local zero-token `image`/`ocr`
            // forms where a step supports them.
            let coordinate_branches = usize::from(matches!(step, "browser.click" | "browser.type"));
            let vision_branches = 2 * usize::from(matches!(step, "browser.click" | "browser.read"));
            assert_eq!(
                branches.len(),
                5 + coordinate_branches + vision_branches,
                "`{step}`: {branches:?}"
            );
            for property in ["css", "xpath", "text", "role", "name", "testid"] {
                assert_eq!(
                    definition.args_schema["properties"][property]["type"], "string",
                    "`{step}`: `{property}` must be a string"
                );
            }

            let files = json!({"files": ["fixture.txt"]});
            let base = if step == "browser.type" {
                json!({"css": "#name", "text": "hello"})
            } else if step == "browser.upload" {
                json!({"css": "#name", "files": ["fixture.txt"]})
            } else {
                json!({"css": "#name"})
            };
            assert!(
                definition.validate(&base).is_ok(),
                "`{step}` must accept one locator: {base}"
            );
            let text = if step == "browser.type" {
                json!({"text": "Later", "value": "hello"})
            } else if step == "browser.upload" {
                json!({"text": "Later", "files": ["fixture.txt"]})
            } else {
                json!({"text": "Later"})
            };
            assert!(
                definition.validate(&text).is_ok(),
                "`{step}` must accept a text locator: {text}"
            );
            let role = if step == "browser.type" {
                json!({"role": "textbox", "name": "Name", "text": "hello"})
            } else if step == "browser.upload" {
                json!({"role": "textbox", "name": "Name", "files": ["fixture.txt"]})
            } else {
                json!({"role": "textbox", "name": "Name"})
            };
            assert!(
                definition.validate(&role).is_ok(),
                "`{step}` must accept a role locator: {role}"
            );
            let both = if step == "browser.type" {
                json!({"css": "#a", "xpath": "//*[@id='a']", "text": "hello"})
            } else if step == "browser.upload" {
                json!({"css": "#a", "xpath": "//*[@id='a']", "files": ["fixture.txt"]})
            } else {
                json!({"css": "#a", "xpath": "//*[@id='a']"})
            };
            let error = definition
                .validate(&both)
                .expect_err("both locators must be refused");
            assert!(error.contains("cannot both be set"), "{step}: {error}");
            let none = if step == "browser.type" {
                json!({"text": "hello"})
            } else if step == "browser.upload" {
                files.clone()
            } else {
                json!({})
            };
            let error = definition
                .validate(&none)
                .expect_err("a missing locator must be refused");
            assert!(error.contains("one locator"), "{step}: {error}");
            let name = if step == "browser.type" {
                json!({"name": "Submit", "text": "hello"})
            } else if step == "browser.upload" {
                json!({"name": "Submit", "files": ["fixture.txt"]})
            } else {
                json!({"name": "Submit"})
            };
            let error = definition
                .validate(&name)
                .expect_err("a name without a role must be refused");
            assert!(error.contains("role"), "{step}: {error}");
        }
    }

    #[test]
    fn upload_requires_a_files_list_and_accepts_every_locator() {
        let definition = definition("browser.upload");
        assert_eq!(
            definition.args_schema["required"],
            json!(["files"]),
            "`files` is required: {}",
            definition.args_schema
        );
        assert_eq!(
            definition.args_schema["properties"]["files"]["type"], "array",
            "`files` is a list: {}",
            definition.args_schema
        );
        assert_eq!(
            definition.args_schema["properties"]["files"]["items"]["minLength"], 1,
            "an empty path is refused by the schema: {}",
            definition.args_schema
        );

        for locator in [
            json!({"css": "#file"}),
            json!({"xpath": "//*[@id='file']"}),
            json!({"text": "Choose a file"}),
            json!({"role": "button", "name": "Choose a file"}),
            json!({"testid": "file"}),
        ] {
            let mut args = locator.clone();
            args["files"] = json!(["fixture.txt"]);
            assert!(
                definition.validate(&args).is_ok(),
                "every locator form must be accepted with `files`: {args}"
            );
        }
        assert!(
            definition
                .validate(&json!({"css": "#file", "files": []}))
                .is_ok(),
            "an empty `files` list clears the input and is valid"
        );
        assert!(
            definition
                .validate(&json!({
                    "css": "#file",
                    "files": ["a.txt"],
                    "within": {"css": "#form"},
                    "nth": 1,
                    "timeout_ms": 250
                }))
                .is_ok(),
            "the locator modifiers and `timeout_ms` are accepted"
        );

        let error = definition
            .validate(&json!({"css": "#file"}))
            .expect_err("a missing `files` list must be refused");
        assert!(error.contains("files"), "{error}");
        let error = definition
            .validate(&json!({"css": "#file", "files": [""]}))
            .expect_err("an empty path must be refused");
        assert!(error.contains("files[0]"), "{error}");
        let error = definition
            .validate(&json!({"css": "#file", "files": ["a.txt"], "timeout_ms": 0}))
            .expect_err("a zero timeout must be refused");
        assert!(error.contains("timeout_ms"), "{error}");
        let error = definition
            .validate(&json!({"css": "#file", "files": ["a.txt"], "bogus": 1}))
            .expect_err("an unknown argument must be refused");
        assert!(error.contains("bogus"), "{error}");
    }

    #[test]
    fn upload_paths_resolve_against_the_case_directory_before_the_browser_runs() {
        let base = std::env::temp_dir().join(format!("da-upload-paths-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("cases/sub")).expect("the fixture directory must exist");
        std::fs::write(base.join("cases/fixture.txt"), "hello")
            .expect("the fixture must be written");

        let mut sessions = Sessions::new();
        sessions.set_base_directory(base.join("cases"));

        let resolved = resolve_upload_files(&["fixture.txt".to_string()], &sessions)
            .expect("a relative path must resolve against the case directory");
        assert_eq!(
            resolved,
            vec![
                std::path::absolute(base.join("cases/fixture.txt"))
                    .expect("the fixture path must become absolute")
            ],
            "a relative path must resolve against the case file's directory"
        );

        let absolute = std::path::absolute(base.join("cases/fixture.txt"))
            .expect("the fixture path must become absolute");
        let resolved = resolve_upload_files(&[paths::display(&absolute)], &sessions)
            .expect("an absolute path must be used as given");
        assert_eq!(resolved, vec![absolute], "an absolute path must be kept");

        let error = resolve_upload_files(&["missing.txt".to_string()], &sessions)
            .expect_err("a missing file must be refused");
        assert!(
            step_error_text(error).contains("does not exist"),
            "a missing file must say so"
        );
        let error = resolve_upload_files(&["sub".to_string()], &sessions)
            .expect_err("a directory must be refused");
        assert!(
            step_error_text(error).contains("not a regular file"),
            "a directory must be named as one"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_matched_element_is_labelled_by_its_tag_and_input_type() {
        assert_eq!(matched_element_label("div", "").as_deref(), Some("`<div>`"));
        assert_eq!(
            matched_element_label("input", "text").as_deref(),
            Some("`<input type=\"text\">`")
        );
        assert_eq!(
            matched_element_label("input", "").as_deref(),
            Some("`<input>`")
        );
        assert_eq!(matched_element_label("", ""), None);
    }

    #[test]
    fn upload_session_accepts_a_ref_and_still_requires_files() {
        let registry = registry();
        for args in [
            json!({"ref": "e1", "files": ["fixture.txt"]}),
            json!({"ref": "e1", "files": [], "timeout_ms": 250}),
        ] {
            assert!(
                registry
                    .validate_for_session("browser.upload", &args)
                    .is_ok(),
                "a ref upload must be accepted: {args}"
            );
        }
        for (label, args) in [
            ("empty ref", json!({"ref": "", "files": ["a.txt"]})),
            ("missing files", json!({"ref": "e1"})),
            ("empty path", json!({"ref": "e1", "files": [""]})),
            (
                "zero timeout",
                json!({"ref": "e1", "files": ["a.txt"], "timeout_ms": 0}),
            ),
            (
                "ref with a locator",
                json!({"ref": "e1", "css": "#file", "files": ["a.txt"]}),
            ),
        ] {
            let error = registry
                .validate_for_session("browser.upload", &args)
                .expect_err("the session arguments must be refused");
            assert!(!error.is_empty(), "{label}: {error}");
        }
    }

    #[test]
    fn wait_accepts_a_locator_or_url_contains_but_not_both() {
        let definition = definition("browser.wait");
        let branches = definition.args_schema["oneOf"]
            .as_array()
            .expect("`browser.wait` must declare oneOf");
        assert_eq!(branches.len(), 8, "{branches:?}");

        for args in [
            json!({"css": "#late"}),
            json!({"xpath": "//*[@id='late']"}),
            json!({"text": "late result"}),
            json!({"role": "button", "name": "Later"}),
            json!({"testid": "late"}),
            json!({"url_contains": "/done"}),
            json!({"image": {"path": "btn.png"}}),
            json!({"ocr": {"text": "Ready"}}),
        ] {
            assert!(
                definition.validate(&args).is_ok(),
                "one target must be accepted: {args}"
            );
        }
        for (label, args, fragment) in [
            (
                "both locators",
                json!({"css": "#a", "xpath": "//*[@id='a']"}),
                "cannot both be set",
            ),
            (
                "locator and url",
                json!({"css": "#a", "url_contains": "/done"}),
                "cannot be combined",
            ),
            ("nothing", json!({}), "exactly one of"),
            (
                "empty url",
                json!({"url_contains": ""}),
                "must not be empty",
            ),
            ("name without role", json!({"name": "Later"}), "role"),
        ] {
            let error = definition
                .validate(&args)
                .expect_err("the target must be refused");
            assert!(error.contains(fragment), "{label}: {error}");
        }
    }

    #[test]
    fn coordinates_are_their_own_locator_form_on_click_and_type() {
        for step in ["browser.click", "browser.type"] {
            let definition = definition(step);
            let base = if step == "browser.type" {
                json!({"at": {"x": 12, "y": 34}, "text": "hello"})
            } else {
                json!({"at": {"x": 12, "y": 34}})
            };
            assert!(
                definition.validate(&base).is_ok(),
                "`{step}` must accept bare coordinates: {base}"
            );
            assert!(
                jsonschema::is_valid(definition.args_schema, &base),
                "the schema must accept bare coordinates: {base}"
            );
            let pinned = if step == "browser.type" {
                json!({"at": {"x": 12, "y": 34, "viewport": {"width": 800, "height": 600}}, "value": "hello"})
            } else {
                json!({"at": {"x": 12, "y": 34, "viewport": {"width": 800, "height": 600}}})
            };
            assert!(
                definition.validate(&pinned).is_ok(),
                "`{step}` must accept a recorded viewport: {pinned}"
            );
            assert!(
                jsonschema::is_valid(definition.args_schema, &pinned),
                "the schema must accept a recorded viewport: {pinned}"
            );

            for (label, extra) in [
                ("css", json!({"css": "#a"})),
                ("xpath", json!({"xpath": "//*[@id='a']"})),
                ("role", json!({"role": "button"})),
                ("testid", json!({"testid": "a"})),
                ("within", json!({"within": {"css": "#a"}})),
                ("nth", json!({"nth": 1})),
                ("name", json!({"name": "A"})),
            ] {
                let combined = add_fields(base.clone(), extra);
                let error = definition
                    .validate(&combined)
                    .expect_err("a locator must not be combined with coordinates");
                assert!(
                    error.contains("cannot be combined"),
                    "{step}/{label}: {error}"
                );
                assert!(
                    !jsonschema::is_valid(definition.args_schema, &combined),
                    "the schema must refuse `at` with {label} on `{step}`: {combined}"
                );
            }

            if step == "browser.click" {
                let combined = add_fields(base.clone(), json!({"text": "Later"}));
                assert!(
                    definition.validate(&combined).is_err(),
                    "`browser.click` must refuse `at` with a text locator"
                );
                assert!(
                    !jsonschema::is_valid(definition.args_schema, &combined),
                    "the schema must refuse `at` with a text locator: {combined}"
                );
            } else {
                let combined = add_fields(base.clone(), json!({"value": "hello"}));
                assert!(
                    definition.validate(&combined).is_err(),
                    "`browser.type` must refuse both `text` and `value` with `at`"
                );
                assert!(
                    !jsonschema::is_valid(definition.args_schema, &combined),
                    "the schema must refuse both `text` and `value` with `at`: {combined}"
                );
                let value_only = json!({"at": {"x": 1, "y": 2}, "value": "hello"});
                assert!(
                    definition.validate(&value_only).is_ok(),
                    "`browser.type` must accept `value` as the typed text with `at`"
                );
                assert!(
                    jsonschema::is_valid(definition.args_schema, &value_only),
                    "the schema must accept `value` as the typed text with `at`: {value_only}"
                );
            }

            for (label, at) in [
                ("negative x", json!({"x": -1, "y": 2})),
                ("negative y", json!({"x": 1, "y": -2})),
                ("missing x", json!({"y": 2})),
                (
                    "zero viewport width",
                    json!({"x": 1, "y": 2, "viewport": {"width": 0, "height": 600}}),
                ),
                (
                    "zero viewport height",
                    json!({"x": 1, "y": 2, "viewport": {"width": 800, "height": 0}}),
                ),
                ("unknown at field", json!({"x": 1, "y": 2, "z": 3})),
            ] {
                let args = if step == "browser.type" {
                    json!({"at": at, "text": "hello"})
                } else {
                    json!({"at": at})
                };
                assert!(
                    definition.validate(&args).is_err(),
                    "`{step}` must refuse {label}: {args}"
                );
                assert!(
                    !jsonschema::is_valid(definition.args_schema, &args),
                    "the schema must refuse {label} on `{step}`: {args}"
                );
            }
        }
    }

    #[test]
    fn coordinate_steps_warn_about_fragility_and_an_unrecorded_viewport() {
        for step in ["browser.click", "browser.type"] {
            let definition = definition(step);
            let base = if step == "browser.type" {
                json!({"at": {"x": 12, "y": 34}, "text": "hello"})
            } else {
                json!({"at": {"x": 12, "y": 34}})
            };
            let warnings = definition.lint_warnings(&base);
            assert_eq!(
                warnings.len(),
                2,
                "`{step}` must warn about coordinates and the missing viewport: {warnings:?}"
            );
            assert!(warnings[0].contains("coordinates"), "{warnings:?}");
            assert!(warnings[0].contains("canvas"), "{warnings:?}");
            assert!(warnings[1].contains("viewport"), "{warnings:?}");

            let pinned = if step == "browser.type" {
                json!({"at": {"x": 12, "y": 34, "viewport": {"width": 800, "height": 600}}, "text": "hello"})
            } else {
                json!({"at": {"x": 12, "y": 34, "viewport": {"width": 800, "height": 600}}})
            };
            let warnings = definition.lint_warnings(&pinned);
            assert_eq!(
                warnings.len(),
                1,
                "a recorded viewport must not warn about a missing one: {warnings:?}"
            );
            assert!(warnings[0].contains("coordinates"), "{warnings:?}");

            let locator = if step == "browser.type" {
                json!({"css": "#name", "text": "hello"})
            } else {
                json!({"css": "#name"})
            };
            assert!(
                definition.lint_warnings(&locator).is_empty(),
                "a locator step must not warn about coordinates"
            );
        }
        for step in [
            "browser.wait",
            "browser.read",
            "browser.open",
            "browser.press",
        ] {
            let definition = definition(step);
            assert!(
                definition.lint_warnings(&json!({})).is_empty(),
                "`{step}` has no fragile arguments"
            );
        }
    }

    #[test]
    fn a_coordinate_result_keeps_whole_numbers_and_names_the_viewport() {
        let at = AtArgs {
            x: 100.0,
            y: 12.5,
            viewport: None,
        };
        assert_eq!(coordinate_number(at.x), json!(100));
        assert_eq!(
            coordinate_result(&at, 1280, 800),
            json!({
                "x": 100,
                "y": 12.5,
                "viewport": {"width": 1280, "height": 800},
            })
        );
        assert_eq!(coordinate_target(&at), "coordinates (100, 12.5)");
    }

    #[test]
    fn timeouts_and_keys_are_checked_by_validate() {
        for step in [
            "browser.click",
            "browser.type",
            "browser.upload",
            "browser.wait",
            "browser.read",
        ] {
            let definition = definition(step);
            let mut args = match step {
                "browser.type" => json!({"css": "#a", "text": "x"}),
                "browser.upload" => json!({"css": "#a", "files": ["a.txt"]}),
                "browser.wait" => json!({"css": "#a"}),
                _ => json!({"css": "#a"}),
            };
            args["timeout_ms"] = json!(0);
            let error = definition
                .validate(&args)
                .expect_err("a zero timeout must be refused");
            assert!(error.contains("timeout_ms"), "{step}: {error}");
        }

        let press = definition("browser.press");
        assert!(press.validate(&json!({"key": "Enter"})).is_ok());
        assert!(press.validate(&json!({"key": "x"})).is_ok());
        let error = press
            .validate(&json!({"key": ""}))
            .expect_err("an empty key must be refused");
        assert!(error.contains("key"), "{error}");
        let error = press
            .validate(&json!({"key": "NotAKey"}))
            .expect_err("an unknown key name must be refused");
        assert!(error.contains("not a key"), "{error}");
        assert_eq!(press.args_schema["properties"]["key"]["minLength"], 1);
    }

    #[test]
    fn read_returns_the_attribute_only_when_one_is_named() {
        let definition = definition("browser.read");
        assert!(
            definition.validate(&json!({"css": "#a"})).is_ok(),
            "an attribute is optional"
        );
        assert!(
            definition
                .validate(&json!({"css": "#a", "attribute": "data-state"}))
                .is_ok()
        );
        let error = definition
            .validate(&json!({"css": "#a", "attribute": ""}))
            .expect_err("an empty attribute must be refused");
        assert!(error.contains("attribute"), "{error}");
        assert_eq!(
            definition.args_schema["properties"]["attribute"]["minLength"],
            1
        );
    }

    #[test]
    fn a_locator_names_itself_in_an_error_and_in_its_script() {
        assert_eq!(
            Locator::Css("#name".to_string()).describe_with(DEFAULT_TESTID_ATTRIBUTE),
            "CSS selector `#name`"
        );
        assert_eq!(
            Locator::Xpath("//*[@id='name']".to_string()).describe_with(DEFAULT_TESTID_ATTRIBUTE),
            "XPath `//*[@id='name']`"
        );
        assert_eq!(
            Locator::Text("Later".to_string()).describe_with(DEFAULT_TESTID_ATTRIBUTE),
            "visible text `Later`"
        );
        assert_eq!(
            Locator::TestId("save".to_string()).describe_with("data-qa"),
            "test id `save` (`data-qa`)"
        );
        assert_eq!(
            Locator::Role {
                role: "button".to_string(),
                name: Some("Later".to_string()),
            }
            .describe_with(DEFAULT_TESTID_ATTRIBUTE),
            "role `button` named `Later`"
        );

        let quoted = Locator::Css("a\"b\\c".to_string())
            .resolve_body_with(DEFAULT_TESTID_ATTRIBUTE, None)
            .expect("a CSS locator has a page expression");
        assert!(
            quoted.contains(r#"var selector = "a\"b\\c";"#)
                && quoted.contains("collectDeepElements(root)"),
            "a selector must be passed as a JSON string literal and matched over \
             the composed tree: {quoted}"
        );

        let text = Locator::Text("a\"b\\c".to_string())
            .resolve_body_with(DEFAULT_TESTID_ATTRIBUTE, Some(2))
            .expect("a text locator has a page expression");
        assert!(
            text.contains(r#""a\"b\\c""#) && text.contains("var wantedNth = 2;"),
            "the wanted text and nth must be encoded safely: {text}"
        );

        let testid = Locator::TestId("a\"b\\c".to_string())
            .resolve_body_with("data-qa", None)
            .expect("a testid locator has a page expression");
        assert!(
            testid.contains(r#""data-qa""#) && testid.contains(r#""a\"b\\c""#),
            "the testid attribute and value must be encoded safely: {testid}"
        );

        assert!(
            Locator::Role {
                role: "button".to_string(),
                name: None,
            }
            .resolve_body_with(DEFAULT_TESTID_ATTRIBUTE, None)
            .is_none(),
            "a role locator has no page expression"
        );
    }

    #[test]
    fn candidate_formatting_caps_at_five_and_sixty_characters() {
        let long_text = "x".repeat(75);
        let candidates: Vec<CandidateInfo> = (1..=7)
            .map(|index| CandidateInfo {
                tag: "button".to_string(),
                id: if index == 2 {
                    "two".to_string()
                } else {
                    String::new()
                },
                text: if index == 1 {
                    long_text.clone()
                } else {
                    format!("Btn {index}")
                },
            })
            .collect();

        let truncated = truncate_chars(&long_text, 60);
        assert_eq!(truncated.chars().count(), 60);
        assert!(truncated.ends_with("..."));

        let summary = format_candidates(&candidates, 7);
        assert!(summary.contains("1: <button> \""));
        assert!(summary.contains("2: <button#two> \"Btn 2\""));
        assert!(summary.contains("5: <button> \"Btn 5\""));
        assert!(!summary.contains("Btn 6"));
        assert!(summary.contains("showing 5 of 7"));
    }

    #[test]
    fn type_reads_the_value_only_when_text_names_the_element() {
        let typed = TypeArgs {
            css: Some("#name".to_string()),
            xpath: None,
            text: Some("Ada".to_string()),
            role: None,
            name: None,
            testid: None,
            value: None,
            within: None,
            nth: None,
            at: None,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            dialog: None,
        };
        assert_eq!(type_text(&typed).ok(), Some("Ada"));
        assert_eq!(
            type_target(&typed).ok().map(|target| target.locator),
            Some(Locator::Css("#name".to_string()))
        );

        let located = TypeArgs {
            css: None,
            xpath: None,
            text: Some("Editor".to_string()),
            role: None,
            name: None,
            testid: None,
            value: Some(" typed".to_string()),
            within: None,
            nth: None,
            at: None,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            dialog: None,
        };
        assert_eq!(type_text(&located).ok(), Some(" typed"));
        assert_eq!(
            type_target(&located).ok().map(|target| target.locator),
            Some(Locator::Text("Editor".to_string()))
        );

        let missing = TypeArgs {
            css: Some("#name".to_string()),
            xpath: None,
            text: None,
            role: None,
            name: None,
            testid: None,
            value: None,
            within: None,
            nth: None,
            at: None,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            dialog: None,
        };
        assert!(type_text(&missing).is_err());
    }

    #[test]
    fn named_and_printable_keys_produce_their_events() {
        let enter = Key::parse("Enter").expect("Enter is a key name");
        let down = enter.down_params();
        assert_eq!(down["type"], "keyDown");
        assert_eq!(down["key"], "Enter");
        assert_eq!(down["code"], "Enter");
        assert_eq!(down["windowsVirtualKeyCode"], 13);
        assert_eq!(down["text"], "\r");
        assert_eq!(enter.up_params()["type"], "keyUp");
        assert!(enter.up_params().get("text").is_none());

        let tab = Key::parse("Tab").expect("Tab is a key name");
        assert_eq!(tab.down_params()["type"], "rawKeyDown");
        assert_eq!(tab.down_params()["windowsVirtualKeyCode"], 9);
        assert!(tab.down_params().get("text").is_none());

        let letter = Key::parse("a").expect("one printable character is a key");
        assert_eq!(letter.down_params()["text"], "a");
        assert_eq!(letter.down_params()["code"], "KeyA");
        assert_eq!(letter.down_params()["type"], "keyDown");

        for value in ["", "NotAKey", "ab", "\u{1}"] {
            assert!(
                Key::parse(value).is_err(),
                "`{value}` must not be accepted as a key"
            );
        }
    }

    #[test]
    fn base64_screenshot_data_is_decoded_and_bad_padding_is_refused() {
        assert_eq!(decode_base64("TQ==").ok(), Some(vec![b'M']));
        assert_eq!(decode_base64("TWE=").ok(), Some(b"Ma".to_vec()));
        assert_eq!(decode_base64("TWFu").ok(), Some(b"Man".to_vec()));
        assert_eq!(
            decode_base64("iVBORw0KGgo=").ok(),
            Some(b"\x89PNG\r\n\x1a\n".to_vec())
        );
        for value in [
            "", "TQ=", "TQ===", "T===", "TQ=A", "TQ==TQ==", "T Q==", "TQ-_",
        ] {
            assert!(
                decode_base64(value).is_err(),
                "`{value}` must be refused as base64"
            );
        }
    }

    #[test]
    fn locator_modifiers_testid_within_nth_and_testid_attribute_are_validated() {
        let open = definition("browser.open");
        assert_eq!(
            open.args_schema["properties"]["testid_attribute"]["type"],
            "string"
        );
        assert!(
            open.validate(&json!({"url": "http://x/", "testid_attribute": "data-qa"}))
                .is_ok()
        );
        for bad_open in [
            json!({"url": "http://x/", "testid_attribute": ""}),
            json!({"url": "http://x/", "testid_attribute": "   "}),
            json!({"url": "http://x/", "testid_attribute": "data qa"}),
            json!({"url": "http://x/", "testid_attribute": null}),
        ] {
            assert!(
                open.validate(&bad_open).is_err(),
                "invalid open args must be refused: {bad_open}"
            );
        }

        for step in [
            "browser.click",
            "browser.type",
            "browser.read",
            "browser.wait",
        ] {
            let def = definition(step);
            let branches = def.args_schema["oneOf"]
                .as_array()
                .unwrap_or_else(|| panic!("`{step}` must declare oneOf"));
            let expected_branches = match step {
                "browser.wait" | "browser.click" => 8,
                "browser.read" => 7,
                "browser.type" => 6,
                _ => 5,
            };
            assert_eq!(branches.len(), expected_branches, "`{step}`: {branches:?}");
            assert_eq!(def.args_schema["properties"]["testid"]["type"], "string");
            assert_eq!(def.args_schema["properties"]["nth"]["type"], "integer");
            assert_eq!(def.args_schema["properties"]["nth"]["minimum"], 0);
            assert_eq!(def.args_schema["properties"]["within"]["type"], "object");
            assert!(
                def.args_schema["properties"]["within"]["$id"].is_string(),
                "`{step}` within schema must declare an embedded $id: {}",
                def.args_schema["properties"]["within"]
            );

            let valid_testid = if step == "browser.type" {
                json!({"testid": "submit-btn", "text": "hello"})
            } else {
                json!({"testid": "submit-btn"})
            };
            assert!(
                def.validate(&valid_testid).is_ok(),
                "`{step}` must accept testid: {valid_testid}"
            );

            let valid_nested = if step == "browser.type" {
                json!({
                    "role": "textbox",
                    "name": "Email",
                    "text": "ada@example.com",
                    "nth": 0,
                    "within": {
                        "css": "section.card",
                        "nth": 1,
                        "within": {
                            "testid": "auth-panel"
                        }
                    }
                })
            } else {
                json!({
                    "testid": "save",
                    "nth": 0,
                    "within": {
                        "css": "section.card",
                        "nth": 1,
                        "within": {
                            "role": "dialog",
                            "name": "Settings"
                        }
                    }
                })
            };
            assert!(
                def.validate(&valid_nested).is_ok(),
                "`{step}` must accept nested within + nth: {valid_nested}"
            );

            let mut invalid_cases = vec![
                ("empty testid", json!({"testid": ""})),
                ("blank testid", json!({"testid": "  "})),
                ("null testid", json!({"testid": null})),
                ("css + testid", json!({"css": "#a", "testid": "b"})),
                ("name + testid", json!({"testid": "b", "name": "Ok"})),
                ("negative nth", json!({"testid": "b", "nth": -1})),
                ("float nth", json!({"testid": "b", "nth": 1.5})),
                ("string nth", json!({"testid": "b", "nth": "0"})),
                ("null nth", json!({"testid": "b", "nth": null})),
                ("null within", json!({"testid": "b", "within": null})),
                ("empty within", json!({"testid": "b", "within": {}})),
                (
                    "within two locators",
                    json!({"testid": "b", "within": {"css": "#a", "testid": "c"}}),
                ),
                (
                    "within name without role",
                    json!({"testid": "b", "within": {"css": "#a", "name": "Ok"}}),
                ),
                (
                    "within negative nth",
                    json!({"testid": "b", "within": {"css": "#a", "nth": -1}}),
                ),
            ];
            for (label, mut args) in invalid_cases.drain(..) {
                if step == "browser.type"
                    && !args.as_object().is_some_and(|o| o.contains_key("text"))
                {
                    args["text"] = json!("hello");
                }
                assert!(
                    def.validate(&args).is_err(),
                    "`{step}` must refuse {label}: {args}"
                );
            }
        }

        let wait = definition("browser.wait");
        for (label, args) in [
            (
                "url_contains + within",
                json!({"url_contains": "/done", "within": {"css": "#a"}}),
            ),
            (
                "url_contains + nth",
                json!({"url_contains": "/done", "nth": 0}),
            ),
            (
                "url_contains + testid",
                json!({"url_contains": "/done", "testid": "ok"}),
            ),
            (
                "url_contains + name",
                json!({"url_contains": "/done", "name": "Ok"}),
            ),
        ] {
            assert!(
                wait.validate(&args).is_err(),
                "`browser.wait` must refuse {label}: {args}"
            );
        }

        let target = ElementTarget {
            locator: Locator::TestId("save".to_string()),
            within: Some(Box::new(ElementTarget {
                locator: Locator::Css("form".to_string()),
                within: None,
                nth: Some(1),
            })),
            nth: Some(0),
        };
        assert_eq!(
            target.describe_with("data-qa"),
            "test id `save` (`data-qa`) (nth: 0) within (CSS selector `form` (nth: 1))"
        );
    }

    #[test]
    fn element_rect_same_geometry_handles_subpixel_jitter() {
        let base = ElementRect {
            x: 10.0,
            y: 20.0,
            width: 160.0,
            height: 36.0,
        };
        let subpixel = ElementRect {
            x: 10.5,
            y: 19.5,
            width: 160.25,
            height: 35.75,
        };
        let shifted = ElementRect {
            x: 11.0,
            y: 20.0,
            width: 160.0,
            height: 36.0,
        };
        assert!(base.same_geometry(base));
        assert!(base.same_geometry(subpixel));
        assert!(!base.same_geometry(shifted));
    }

    #[test]
    fn actionable_inspect_reports_occlusion_on_first_poll_and_tracks_stability() {
        let rect = ElementRect {
            x: 8.0,
            y: 8.0,
            width: 160.0,
            height: 36.0,
        };
        let moved = ElementRect {
            x: 24.0,
            y: 8.0,
            width: 160.0,
            height: 36.0,
        };
        let host = CandidateInfo {
            tag: "div".to_string(),
            id: "shadow-host".to_string(),
            text: String::new(),
        };

        // First poll observing an occluded element must report Occluded, not Unstable,
        // so a deadline hit before poll 2 finishes does not mask the blocker.
        let mut previous = None;
        let first = evaluate_actionable_inspect(
            &mut previous,
            ActionableInspect::ReadyCandidate {
                rect,
                x: 88.0,
                y: 26.0,
                hit_ok: false,
                blocker: Some(host.clone()),
            },
        );
        assert_eq!(
            first,
            ActionablePoll::Pending(PendingReason::Occluded(Some(host.clone())))
        );
        assert!(previous.is_some());

        // Second poll with unchanged geometry still reports Occluded.
        let second = evaluate_actionable_inspect(
            &mut previous,
            ActionableInspect::ReadyCandidate {
                rect,
                x: 88.0,
                y: 26.0,
                hit_ok: false,
                blocker: Some(host.clone()),
            },
        );
        assert_eq!(
            second,
            ActionablePoll::Pending(PendingReason::Occluded(Some(host)))
        );

        // Second poll with changed geometry reports Unstable even if poll 1 was occluded.
        let moved_second = evaluate_actionable_inspect(
            &mut previous,
            ActionableInspect::ReadyCandidate {
                rect: moved,
                x: 104.0,
                y: 26.0,
                hit_ok: true,
                blocker: None,
            },
        );
        assert_eq!(
            moved_second,
            ActionablePoll::Pending(PendingReason::Unstable)
        );

        // Unoccluded element still requires two matching polls, and Hidden resets history.
        let mut fresh = None;
        assert_eq!(
            evaluate_actionable_inspect(
                &mut fresh,
                ActionableInspect::ReadyCandidate {
                    rect,
                    x: 88.0,
                    y: 26.0,
                    hit_ok: true,
                    blocker: None,
                },
            ),
            ActionablePoll::Pending(PendingReason::Unstable)
        );
        assert_eq!(
            evaluate_actionable_inspect(&mut fresh, ActionableInspect::NotVisible),
            ActionablePoll::Pending(PendingReason::Hidden)
        );
        assert!(fresh.is_none());
        assert_eq!(
            evaluate_actionable_inspect(
                &mut fresh,
                ActionableInspect::ReadyCandidate {
                    rect,
                    x: 88.0,
                    y: 26.0,
                    hit_ok: true,
                    blocker: None,
                },
            ),
            ActionablePoll::Pending(PendingReason::Unstable)
        );
        assert_eq!(
            evaluate_actionable_inspect(
                &mut fresh,
                ActionableInspect::ReadyCandidate {
                    rect,
                    x: 88.0,
                    y: 26.0,
                    hit_ok: true,
                    blocker: None,
                },
            ),
            ActionablePoll::Ready(88.0, 26.0)
        );
        assert_eq!(
            evaluate_actionable_inspect(
                &mut fresh,
                ActionableInspect::UnmappableTransform {
                    reason: "rotated CSS transform".to_string()
                }
            ),
            ActionablePoll::UnmappableTransform("rotated CSS transform".to_string())
        );
        assert!(fresh.is_none());
        assert_eq!(
            evaluate_actionable_inspect(&mut fresh, ActionableInspect::NativeSelectOption),
            ActionablePoll::NativeSelectOption
        );
        assert!(fresh.is_none());
        let native_opt: ActionableInspect =
            serde_json::from_str(r#"{"status":"native_select_option"}"#)
                .expect("native_select_option deserializes");
        assert!(matches!(native_opt, ActionableInspect::NativeSelectOption));
    }

    fn spawn_mock_cdp<F>(handler: F) -> (String, thread::JoinHandle<()>)
    where
        F: FnOnce(tungstenite::WebSocket<std::net::TcpStream>) + Send + 'static,
    {
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("must bind mock CDP listener");
        let port = listener
            .local_addr()
            .expect("must read mock CDP port")
            .port();
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("mock CDP must accept connection");
            let _ = stream.set_nodelay(true);
            let socket = tungstenite::accept(stream).expect("mock CDP handshake must succeed");
            handler(socket);
        });
        (
            format!("ws://127.0.0.1:{port}/devtools/browser/mock"),
            handle,
        )
    }

    fn read_cdp_request(socket: &mut tungstenite::WebSocket<std::net::TcpStream>) -> Value {
        loop {
            match socket.read().expect("mock CDP must read command") {
                tungstenite::Message::Text(text) => {
                    return serde_json::from_str(text.as_str())
                        .expect("mock CDP command must be JSON");
                }
                tungstenite::Message::Ping(_)
                | tungstenite::Message::Pong(_)
                | tungstenite::Message::Binary(_)
                | tungstenite::Message::Frame(_) => {}
                tungstenite::Message::Close(_) => panic!("client closed mock CDP unexpectedly"),
            }
        }
    }

    #[test]
    fn attach_aborts_fast_and_reports_target_crashed_event() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let create = read_cdp_request(&mut socket);
            assert_eq!(create["method"], "Target.createTarget");
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "id": create["id"],
                        "result": { "targetId": "target-1" }
                    })
                    .to_string(),
                ))
                .expect("send createTarget reply");

            let attach_cmd = read_cdp_request(&mut socket);
            assert_eq!(attach_cmd["method"], "Target.attachToTarget");
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "id": attach_cmd["id"],
                        "result": { "sessionId": "session-1" }
                    })
                    .to_string(),
                ))
                .expect("send attachToTarget reply");

            let page_enable = read_cdp_request(&mut socket);
            assert_eq!(page_enable["method"], "Page.enable");
            for event in [
                json!({
                    "method": "Target.targetInfoChanged",
                    "params": { "targetInfo": { "targetId": "other-target" } }
                }),
                json!({
                    "method": "Target.targetCrashed",
                    "params": {
                        "targetId": "target-1",
                        "status": "crashed",
                        "errorCode": 11
                    }
                }),
            ] {
                socket
                    .send(tungstenite::Message::text(event.to_string()))
                    .expect("send diagnostic CDP event");
            }
            while socket.read().is_ok() {}
        });

        let mut conn = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2)))
            .expect("must connect to mock CDP");
        let started = std::time::Instant::now();
        let err = attach(&mut conn, Deadline::after(Duration::from_millis(250)))
            .expect_err("attach must fail when Page.enable never answers");
        drop(conn);
        server.join().expect("mock CDP thread must finish");

        assert!(
            started.elapsed() < Duration::from_secs(1),
            "crash event must abort attach fast instead of waiting 30s"
        );
        assert!(err.contains("Page.enable"), "missing method name: {err}");
        assert!(
            err.contains("Target.targetCrashed") && err.contains("target crashed"),
            "missing crashed event detail: {err}"
        );
        assert!(
            !err.contains("other-target"),
            "unrelated target event must not leak into error: {err}"
        );
    }

    #[test]
    fn attach_aborts_fast_and_reports_detached_event() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let create = read_cdp_request(&mut socket);
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "id": create["id"],
                        "result": { "targetId": "target-1" }
                    })
                    .to_string(),
                ))
                .expect("send createTarget reply");

            let attach_cmd = read_cdp_request(&mut socket);
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "id": attach_cmd["id"],
                        "result": { "sessionId": "session-1" }
                    })
                    .to_string(),
                ))
                .expect("send attachToTarget reply");

            let page_enable = read_cdp_request(&mut socket);
            assert_eq!(page_enable["method"], "Page.enable");
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "method": "Target.detachedFromTarget",
                        "params": {
                            "sessionId": "session-1",
                            "targetId": "target-1"
                        }
                    })
                    .to_string(),
                ))
                .expect("send detached event");
            while socket.read().is_ok() {}
        });

        let mut conn = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2)))
            .expect("must connect to mock CDP");
        let started = std::time::Instant::now();
        // Large outer deadline proves we fail fast on the event instead of waiting 30 s.
        let err = attach(&mut conn, Deadline::after(Duration::from_millis(250)))
            .expect_err("attach must fail when target detaches");
        drop(conn);
        server.join().expect("mock CDP thread must finish");

        assert!(
            started.elapsed() < Duration::from_secs(1),
            "detached event must abort attach fast"
        );
        assert!(err.contains("Page.enable"), "missing method name: {err}");
        assert!(
            err.contains("Target.detachedFromTarget") && err.contains("detached"),
            "missing detached event detail: {err}"
        );
    }

    #[test]
    fn attach_recovers_by_recreating_target_after_crash_and_silent_timeout() {
        // Case 1: attempt 1 emits Inspector.targetCrashed during Page.enable;
        // attach closes target-1, creates target-2, and succeeds fast inside 30s.
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let create1 = read_cdp_request(&mut socket);
            assert_eq!(create1["method"], "Target.createTarget");
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": create1["id"], "result": { "targetId": "target-1" } })
                        .to_string(),
                ))
                .expect("create target-1");

            let attach1 = read_cdp_request(&mut socket);
            assert_eq!(attach1["method"], "Target.attachToTarget");
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": attach1["id"], "result": { "sessionId": "session-1" } })
                        .to_string(),
                ))
                .expect("attach session-1");

            let page1 = read_cdp_request(&mut socket);
            assert_eq!(page1["method"], "Page.enable");
            socket
                .send(tungstenite::Message::text(
                    json!({ "method": "Inspector.targetCrashed", "sessionId": "session-1" })
                        .to_string(),
                ))
                .expect("emit crash on session-1");

            let close1 = read_cdp_request(&mut socket);
            assert_eq!(close1["method"], "Target.closeTarget");
            assert_eq!(close1["params"]["targetId"], "target-1");
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": close1["id"], "result": { "success": true } }).to_string(),
                ))
                .expect("close target-1");

            let create2 = read_cdp_request(&mut socket);
            assert_eq!(create2["method"], "Target.createTarget");
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": create2["id"], "result": { "targetId": "target-2" } })
                        .to_string(),
                ))
                .expect("create target-2");

            let attach2 = read_cdp_request(&mut socket);
            assert_eq!(attach2["method"], "Target.attachToTarget");
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": attach2["id"], "result": { "sessionId": "session-2" } })
                        .to_string(),
                ))
                .expect("attach session-2");

            for expected in ["Page.enable", "Runtime.enable", "Network.enable"] {
                let cmd = read_cdp_request(&mut socket);
                assert_eq!(cmd["method"], expected);
                assert_eq!(cmd["sessionId"], "session-2");
                socket
                    .send(tungstenite::Message::text(
                        json!({ "id": cmd["id"], "result": {} }).to_string(),
                    ))
                    .expect("reply domain enable on session-2");
            }
            while socket.read().is_ok() {}
        });

        let mut conn =
            Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2))).expect("connect");
        let started = std::time::Instant::now();
        let (page, target) = attach(&mut conn, Deadline::after(Duration::from_secs(10)))
            .expect("attach must recover on target-2 after target-1 crashed");
        drop(conn);
        server.join().expect("mock server finish");
        assert_eq!((page.as_str(), target.as_str()), ("session-2", "target-2"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "crash recovery must not wait out 30s timeout"
        );

        // Case 2: attempt 1 hangs silently on Page.enable beyond per-attempt cap;
        // attach closes target-1, creates target-2, and succeeds.
        let (ws_url2, server2) = spawn_mock_cdp(|mut socket| {
            let create1 = read_cdp_request(&mut socket);
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": create1["id"], "result": { "targetId": "target-1" } })
                        .to_string(),
                ))
                .expect("create target-1");
            let attach1 = read_cdp_request(&mut socket);
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": attach1["id"], "result": { "sessionId": "session-1" } })
                        .to_string(),
                ))
                .expect("attach session-1");
            let page1 = read_cdp_request(&mut socket);
            assert_eq!(page1["method"], "Page.enable");
            // Never answer page1; wait for Target.closeTarget after enable_timeout expires.
            let close1 = read_cdp_request(&mut socket);
            assert_eq!(close1["method"], "Target.closeTarget");
            assert_eq!(close1["params"]["targetId"], "target-1");
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": close1["id"], "result": { "success": true } }).to_string(),
                ))
                .expect("close target-1");

            let create2 = read_cdp_request(&mut socket);
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": create2["id"], "result": { "targetId": "target-2" } })
                        .to_string(),
                ))
                .expect("create target-2");
            let attach2 = read_cdp_request(&mut socket);
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": attach2["id"], "result": { "sessionId": "session-2" } })
                        .to_string(),
                ))
                .expect("attach session-2");
            for expected in ["Page.enable", "Runtime.enable", "Network.enable"] {
                let cmd = read_cdp_request(&mut socket);
                assert_eq!(cmd["method"], expected);
                socket
                    .send(tungstenite::Message::text(
                        json!({ "id": cmd["id"], "result": {} }).to_string(),
                    ))
                    .expect("reply on session-2");
            }
            while socket.read().is_ok() {}
        });

        let mut conn2 = Connection::connect(&ws_url2, Deadline::after(Duration::from_secs(2)))
            .expect("connect");
        let (page2, target2) = attach_with_enable_timeout(
            &mut conn2,
            Deadline::after(Duration::from_secs(5)),
            Duration::from_millis(120),
        )
        .expect("attach must recover on target-2 after silent hang on target-1");
        drop(conn2);
        server2.join().expect("mock server 2 finish");
        assert_eq!(
            (page2.as_str(), target2.as_str()),
            ("session-2", "target-2")
        );
    }

    #[test]
    fn attach_recovers_when_attach_to_target_stalls_silently() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let create1 = read_cdp_request(&mut socket);
            assert_eq!(create1["method"], "Target.createTarget");
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": create1["id"], "result": { "targetId": "target-1" } })
                        .to_string(),
                ))
                .expect("create target-1");

            let attach1 = read_cdp_request(&mut socket);
            assert_eq!(attach1["method"], "Target.attachToTarget");
            assert_eq!(attach1["params"]["targetId"], "target-1");
            // Never answer Target.attachToTarget on target-1; wait for Target.closeTarget.
            let close1 = read_cdp_request(&mut socket);
            assert_eq!(close1["method"], "Target.closeTarget");
            assert_eq!(close1["params"]["targetId"], "target-1");
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": close1["id"], "result": { "success": true } }).to_string(),
                ))
                .expect("close target-1");

            let create2 = read_cdp_request(&mut socket);
            assert_eq!(create2["method"], "Target.createTarget");
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": create2["id"], "result": { "targetId": "target-2" } })
                        .to_string(),
                ))
                .expect("create target-2");
            let attach2 = read_cdp_request(&mut socket);
            assert_eq!(attach2["method"], "Target.attachToTarget");
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": attach2["id"], "result": { "sessionId": "session-2" } })
                        .to_string(),
                ))
                .expect("attach session-2");
            for expected in ["Page.enable", "Runtime.enable", "Network.enable"] {
                let cmd = read_cdp_request(&mut socket);
                assert_eq!(cmd["method"], expected);
                socket
                    .send(tungstenite::Message::text(
                        json!({ "id": cmd["id"], "result": {} }).to_string(),
                    ))
                    .expect("reply domain enable on session-2");
            }
            while socket.read().is_ok() {}
        });

        let mut conn =
            Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2))).expect("connect");
        let started = std::time::Instant::now();
        let (page, target) = attach_with_enable_timeout(
            &mut conn,
            Deadline::after(Duration::from_secs(3)),
            Duration::from_millis(120),
        )
        .expect("attach must recover on target-2 after silent Target.attachToTarget stall");
        drop(conn);
        server.join().expect("mock server finish");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "Target.attachToTarget hang must abort at enable_timeout instead of outer deadline, took {:?}",
            started.elapsed()
        );
        assert_eq!((page.as_str(), target.as_str()), ("session-2", "target-2"));
    }

    #[test]
    fn attach_fails_fast_when_attach_to_target_stalls_every_attempt() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            for attempt in 1..=MAX_ATTACH_ATTEMPTS {
                let tid = format!("target-{attempt}");
                let create = read_cdp_request(&mut socket);
                assert_eq!(create["method"], "Target.createTarget");
                socket
                    .send(tungstenite::Message::text(
                        json!({ "id": create["id"], "result": { "targetId": tid } }).to_string(),
                    ))
                    .expect("create target");

                let attach_cmd = read_cdp_request(&mut socket);
                assert_eq!(attach_cmd["method"], "Target.attachToTarget");
                if attempt < MAX_ATTACH_ATTEMPTS {
                    let close_cmd = read_cdp_request(&mut socket);
                    assert_eq!(close_cmd["method"], "Target.closeTarget");
                    assert_eq!(close_cmd["params"]["targetId"], tid);
                    socket
                        .send(tungstenite::Message::text(
                            json!({ "id": close_cmd["id"], "result": { "success": true } })
                                .to_string(),
                        ))
                        .expect("close target");
                }
            }
            while socket.read().is_ok() {}
        });

        let mut conn =
            Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2))).expect("connect");
        let started = std::time::Instant::now();
        let err = attach_with_enable_timeout(
            &mut conn,
            Deadline::after(Duration::from_secs(3)),
            Duration::from_millis(100),
        )
        .expect_err("attach must give up after MAX_ATTACH_ATTEMPTS");
        drop(conn);
        server.join().expect("mock server finish");

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "3 stalled Target.attachToTarget attempts must fail at 3 * enable_timeout, took {:?}",
            started.elapsed()
        );
        assert!(err.contains("attempt 1:"), "{err}");
        assert!(err.contains("attempt 3:"), "{err}");
        assert!(err.contains("Target.attachToTarget"), "{err}");
        assert!(err.contains("no CDP events"), "{err}");
    }

    #[test]
    fn launch_browser_with_retry_recovers_after_wedged_attach_and_respects_budget() {
        // 1. First launched browser stalls on attach; it is aborted and attempt 2 succeeds.
        let mut spawns = 0usize;
        let mut aborted = Vec::new();
        let (browser, session) = launch_browser_with_retry(
            Deadline::after(Duration::from_secs(5)),
            MAX_LAUNCH_ATTEMPTS,
            |_| {
                spawns += 1;
                Ok(format!("browser-{spawns}"))
            },
            |browser, _| {
                if browser == "browser-1" {
                    Err("Target.attachToTarget stalled".to_string())
                } else {
                    Ok("attached-2".to_string())
                }
            },
            |browser| {
                aborted.push(browser);
                Ok(())
            },
        )
        .expect("second browser launch must recover");
        assert_eq!(spawns, 2);
        assert_eq!(aborted, vec!["browser-1".to_string()]);
        assert_eq!(
            (browser.as_str(), session.as_str()),
            ("browser-2", "attached-2")
        );

        // 2. Pre-startup spawn failure (e.g. missing binary) does not retry.
        let mut spawn_calls = 0usize;
        let spawn_err = launch_browser_with_retry::<String, String>(
            Deadline::after(Duration::from_secs(5)),
            MAX_LAUNCH_ATTEMPTS,
            |_| {
                spawn_calls += 1;
                Err("could not find Chrome".to_string())
            },
            |_, _| unreachable!(),
            |_| unreachable!(),
        )
        .expect_err("spawn failure must fail immediately");
        assert_eq!(spawn_calls, 1);
        assert!(spawn_err.contains("could not find Chrome"), "{spawn_err}");

        // 3. Exhausting all launch attempts surfaces diagnostics from every attempt.
        let mut attempts = 0usize;
        let mut aborted_all = Vec::new();
        let err = launch_browser_with_retry::<String, String>(
            Deadline::after(Duration::from_secs(5)),
            MAX_LAUNCH_ATTEMPTS,
            |_| {
                attempts += 1;
                Ok(format!("b-{attempts}"))
            },
            |b, _| Err(format!("{b}: attach failed")),
            |b| {
                aborted_all.push(b);
                Ok(())
            },
        )
        .expect_err("exhausted launches must fail");
        assert_eq!(aborted_all, vec!["b-1".to_string(), "b-2".to_string()]);
        assert!(
            err.contains("launch attempt 1: b-1: attach failed"),
            "{err}"
        );
        assert!(
            err.contains("launch attempt 2: b-2: attach failed"),
            "{err}"
        );

        // 4. Exhausted outer deadline stops after attempt 1 instead of spawning past LAUNCH_TIMEOUT.
        let mut deadline_spawns = 0usize;
        let deadline_err = launch_browser_with_retry::<String, String>(
            Deadline::after(Duration::ZERO),
            MAX_LAUNCH_ATTEMPTS,
            |_| {
                deadline_spawns += 1;
                Ok("b-1".to_string())
            },
            |_, _| Err("stalled".to_string()),
            |_| Ok(()),
        )
        .expect_err("expired deadline must not spawn attempt 2");
        assert_eq!(deadline_spawns, 1);
        assert_eq!(deadline_err, "stalled");

        // 5. Abort/cleanup failure stops retrying and reports both attach and cleanup errors.
        let mut cleanup_spawns = 0usize;
        let cleanup_err = launch_browser_with_retry::<String, String>(
            Deadline::after(Duration::from_secs(5)),
            MAX_LAUNCH_ATTEMPTS,
            |_| {
                cleanup_spawns += 1;
                Ok(format!("b-{cleanup_spawns}"))
            },
            |_, _| Err("Target.attachToTarget stalled".to_string()),
            |b| Err(format!("could not kill {b}")),
        )
        .expect_err("abort failure must stop retrying and surface cleanup error");
        assert_eq!(cleanup_spawns, 1);
        assert!(
            cleanup_err.contains("Target.attachToTarget stalled"),
            "{cleanup_err}"
        );
        assert!(cleanup_err.contains("could not kill b-1"), "{cleanup_err}");
    }

    #[test]
    fn attach_stops_retrying_and_reports_target_close_cleanup_error() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let create1 = read_cdp_request(&mut socket);
            assert_eq!(create1["method"], "Target.createTarget");
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": create1["id"], "result": { "targetId": "target-1" } })
                        .to_string(),
                ))
                .expect("create target-1");

            let attach1 = read_cdp_request(&mut socket);
            assert_eq!(attach1["method"], "Target.attachToTarget");
            // Never answer Target.attachToTarget; fail Target.closeTarget cleanup with a protocol error.
            let close1 = read_cdp_request(&mut socket);
            assert_eq!(close1["method"], "Target.closeTarget");
            assert_eq!(close1["params"]["targetId"], "target-1");
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "id": close1["id"],
                        "error": { "code": -32000, "message": "close refused" }
                    })
                    .to_string(),
                ))
                .expect("send closeTarget error");
            while socket.read().is_ok() {}
        });

        let mut conn =
            Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2))).expect("connect");
        let err = attach_with_enable_timeout(
            &mut conn,
            Deadline::after(Duration::from_secs(3)),
            Duration::from_millis(100),
        )
        .expect_err("Target.closeTarget error must stop attach retry and report cleanup error");
        drop(conn);
        server.join().expect("mock server finish");

        assert!(err.contains("Target.attachToTarget"), "{err}");
        assert!(err.contains("Target.closeTarget"), "{err}");
        assert!(err.contains("close refused"), "{err}");
        assert!(
            !err.contains("attempt 2:"),
            "must not retry after cleanup failure: {err}"
        );
    }

    #[test]
    fn attach_treats_already_closed_target_on_cleanup_as_recoverable() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let create1 = read_cdp_request(&mut socket);
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": create1["id"], "result": { "targetId": "target-1" } })
                        .to_string(),
                ))
                .expect("create target-1");

            let attach1 = read_cdp_request(&mut socket);
            assert_eq!(attach1["method"], "Target.attachToTarget");
            let close1 = read_cdp_request(&mut socket);
            assert_eq!(close1["method"], "Target.closeTarget");
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "id": close1["id"],
                        "error": { "code": -32000, "message": "No target with given id found" }
                    })
                    .to_string(),
                ))
                .expect("send No target error");

            let create2 = read_cdp_request(&mut socket);
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": create2["id"], "result": { "targetId": "target-2" } })
                        .to_string(),
                ))
                .expect("create target-2");
            let attach2 = read_cdp_request(&mut socket);
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": attach2["id"], "result": { "sessionId": "session-2" } })
                        .to_string(),
                ))
                .expect("attach session-2");
            for expected in ["Page.enable", "Runtime.enable", "Network.enable"] {
                let cmd = read_cdp_request(&mut socket);
                assert_eq!(cmd["method"], expected);
                socket
                    .send(tungstenite::Message::text(
                        json!({ "id": cmd["id"], "result": {} }).to_string(),
                    ))
                    .expect("reply domain enable");
            }
            while socket.read().is_ok() {}
        });

        let mut conn =
            Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2))).expect("connect");
        let (page, target) = attach_with_enable_timeout(
            &mut conn,
            Deadline::after(Duration::from_secs(3)),
            Duration::from_millis(100),
        )
        .expect("already-closed target on cleanup must still allow retry");
        drop(conn);
        server.join().expect("mock server finish");
        assert_eq!((page.as_str(), target.as_str()), ("session-2", "target-2"));
    }

    #[test]
    fn attach_gives_up_after_max_attempts_and_reports_all_diagnostics() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            for attempt in 1..=MAX_ATTACH_ATTEMPTS {
                let tid = format!("target-{attempt}");
                let sid = format!("session-{attempt}");
                let create = read_cdp_request(&mut socket);
                assert_eq!(create["method"], "Target.createTarget");
                socket
                    .send(tungstenite::Message::text(
                        json!({ "id": create["id"], "result": { "targetId": tid } }).to_string(),
                    ))
                    .expect("create target");

                let attach_cmd = read_cdp_request(&mut socket);
                assert_eq!(attach_cmd["method"], "Target.attachToTarget");
                socket
                    .send(tungstenite::Message::text(
                        json!({ "id": attach_cmd["id"], "result": { "sessionId": sid } })
                            .to_string(),
                    ))
                    .expect("attach target");

                let page_enable = read_cdp_request(&mut socket);
                assert_eq!(page_enable["method"], "Page.enable");
                socket
                    .send(tungstenite::Message::text(
                        json!({
                            "method": "Inspector.detached",
                            "sessionId": sid,
                            "params": { "reason": "Render process gone." }
                        })
                        .to_string(),
                    ))
                    .expect("emit detached");

                if attempt < MAX_ATTACH_ATTEMPTS {
                    let close_cmd = read_cdp_request(&mut socket);
                    assert_eq!(close_cmd["method"], "Target.closeTarget");
                    socket
                        .send(tungstenite::Message::text(
                            json!({ "id": close_cmd["id"], "result": { "success": true } })
                                .to_string(),
                        ))
                        .expect("close target");
                }
            }
            while socket.read().is_ok() {}
        });

        let mut conn =
            Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2))).expect("connect");
        let started = std::time::Instant::now();
        let err = attach(&mut conn, Deadline::after(Duration::from_secs(10)))
            .expect_err("attach must give up after MAX_ATTACH_ATTEMPTS");
        drop(conn);
        server.join().expect("mock server finish");

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "all 3 crash/detach attempts must fail fast"
        );
        assert!(err.contains("attempt 1:"), "{err}");
        assert!(err.contains("attempt 3:"), "{err}");
        assert!(err.contains("Render process gone."), "{err}");
    }

    #[test]
    fn attach_retry_decision_handles_target_and_browser_failures() {
        assert_eq!(
            decide_attach_retry(1, 3, AttachFailureKind::TargetFailed, false),
            AttachRetryDecision::Retry
        );
        assert_eq!(
            decide_attach_retry(2, 3, AttachFailureKind::TargetFailed, false),
            AttachRetryDecision::Retry
        );
        assert_eq!(
            decide_attach_retry(3, 3, AttachFailureKind::TargetFailed, false),
            AttachRetryDecision::GiveUp
        );
        assert_eq!(
            decide_attach_retry(1, 3, AttachFailureKind::TargetFailed, true),
            AttachRetryDecision::GiveUp
        );
        assert_eq!(
            decide_attach_retry(1, 3, AttachFailureKind::BrowserFailed, false),
            AttachRetryDecision::GiveUp
        );

        let timeout = CdpError::Timeout {
            waiting_for: "Page.enable".to_string(),
            timeout: Duration::from_secs(5),
        };
        let aborted = CdpError::Aborted {
            waiting_for: "Page.enable".to_string(),
        };
        let transport = CdpError::Transport("socket closed".to_string());
        let no_target = CdpError::Method {
            method: "Target.attachToTarget".to_string(),
            message: "No target with given id found".to_string(),
        };

        assert_eq!(
            classify_attach_failure(AttachStep::CreateTarget, &timeout),
            AttachFailureKind::BrowserFailed
        );
        assert_eq!(
            classify_attach_failure(AttachStep::AttachToTarget, &no_target),
            AttachFailureKind::TargetFailed
        );
        assert_eq!(
            classify_attach_failure(AttachStep::AttachToTarget, &transport),
            AttachFailureKind::BrowserFailed
        );
        assert_eq!(
            classify_attach_failure(AttachStep::EnableDomain, &timeout),
            AttachFailureKind::TargetFailed
        );
        assert_eq!(
            classify_attach_failure(AttachStep::EnableDomain, &aborted),
            AttachFailureKind::TargetFailed
        );
        assert_eq!(
            classify_attach_failure(AttachStep::EnableDomain, &transport),
            AttachFailureKind::BrowserFailed
        );
    }

    #[test]
    fn attach_timeout_without_events_reports_browser_never_answered() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let create = read_cdp_request(&mut socket);
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "id": create["id"],
                        "result": { "targetId": "target-1" }
                    })
                    .to_string(),
                ))
                .expect("send createTarget reply");

            let attach_cmd = read_cdp_request(&mut socket);
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "id": attach_cmd["id"],
                        "result": { "sessionId": "session-1" }
                    })
                    .to_string(),
                ))
                .expect("send attachToTarget reply");

            let page_enable = read_cdp_request(&mut socket);
            assert_eq!(page_enable["method"], "Page.enable");
            while socket.read().is_ok() {}
        });

        let mut conn = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2)))
            .expect("must connect to mock CDP");
        let err = attach(&mut conn, Deadline::after(Duration::from_millis(250)))
            .expect_err("attach must fail when Page.enable never answers");
        drop(conn);
        server.join().expect("mock CDP thread must finish");

        assert!(err.contains("Page.enable"), "missing method name: {err}");
        assert!(
            err.contains("never answered") && err.contains("no CDP events"),
            "bare timeout must explain that the browser never answered and sent no events: {err}"
        );
    }

    #[test]
    fn target_error_formatter_summarizes_inspector_crash_detach_and_bounds_events() {
        let timeout = CdpError::Timeout {
            waiting_for: "Page.enable".to_string(),
            timeout: Duration::from_secs(30),
        };
        let inspector = format_target_error(
            "could not enable page events",
            &timeout,
            Some("t-1"),
            Some("s-1"),
            &[
                json!({ "id": 99, "result": {} }),
                json!({ "method": "Inspector.targetCrashed", "sessionId": "s-1" }),
                json!({
                    "method": "Inspector.detached",
                    "sessionId": "s-1",
                    "params": { "reason": "Render process gone" }
                }),
                json!({
                    "method": "Target.targetDestroyed",
                    "params": { "targetId": "t-1" }
                }),
            ],
        );
        assert!(
            inspector.contains("target crashed (Inspector.targetCrashed)"),
            "{inspector}"
        );
        assert!(
            inspector.contains("target detached (Inspector.detached: Render process gone)"),
            "{inspector}"
        );
        assert!(
            inspector.contains("target destroyed (Target.targetDestroyed)"),
            "{inspector}"
        );

        let many_events: Vec<Value> = (0..7)
            .map(|i| {
                json!({
                    "method": format!("Page.event{i}"),
                    "sessionId": "s-1"
                })
            })
            .collect();
        let bounded = format_target_error(
            "could not enable page events",
            &timeout,
            Some("t-1"),
            Some("s-1"),
            &many_events,
        );
        assert!(bounded.contains("Page.event0"), "{bounded}");
        assert!(bounded.contains("Page.event4"), "{bounded}");
        assert!(!bounded.contains("Page.event5"), "{bounded}");
        assert!(bounded.contains("+2 more"), "{bounded}");

        let transport = CdpError::Transport("socket closed".to_string());
        let closed = format_target_error(
            "could not enable page events",
            &transport,
            Some("t-1"),
            Some("s-1"),
            &[json!({
                "method": "Target.targetCrashed",
                "params": { "targetId": "t-1", "status": "killed" }
            })],
        );
        assert!(
            closed.contains("socket closed")
                && closed.contains("target crashed (Target.targetCrashed: status=killed)"),
            "{closed}"
        );
    }

    fn mock_session(connection: Connection, target_id: &str, session_id: &str) -> BrowserSession {
        BrowserSession {
            connection: Some(connection),
            origin: Some(Origin::Connected),
            tabs: tabs::Tabs::attached(target_id),
            page: session_id.to_string(),
            network: network::NetworkState::new(session_id),
            port: 9222,
            websocket_url: "ws://127.0.0.1:9222/devtools/browser/mock".to_string(),
            headless: true,
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            connect: Some("http://127.0.0.1:9222".to_string()),
            profile: None,
            incognito: false,
            browser_context_id: None,
            pending_local_storage_scripts: Vec::new(),
            testid_attribute: DEFAULT_TESTID_ATTRIBUTE.to_string(),
            refs: snapshot::RefStore::default(),
            step_metadata: None,
            last_target_bounds: None,
            snapshot_pending: false,
            clipboard_focus_page: None,
            clipboard_origins: Vec::new(),
            allowed_origins: Vec::new(),
            emulation: EmulationConfig::default(),
            mock_rules: Vec::new(),
        }
    }

    #[test]
    fn navigate_aborts_fast_on_arriving_detach_and_reports_events() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let nav = read_cdp_request(&mut socket);
            assert_eq!(nav["method"], "Page.navigate");
            for event in [
                json!({
                    "method": "Target.targetInfoChanged",
                    "params": { "targetInfo": { "targetId": "other-target" } }
                }),
                json!({
                    "method": "Inspector.detached",
                    "sessionId": "session-1",
                    "params": { "reason": "target closed" }
                }),
                json!({
                    "method": "Target.targetDestroyed",
                    "params": { "targetId": "target-1" }
                }),
            ] {
                socket
                    .send(tungstenite::Message::text(event.to_string()))
                    .expect("send diagnostic CDP event");
            }
            while socket.read().is_ok() {}
        });

        let conn = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2)))
            .expect("must connect to mock CDP");
        let mut session = mock_session(conn, "target-1", "session-1");
        let started = std::time::Instant::now();
        let err = session
            .navigate(
                "http://127.0.0.1/page",
                Duration::from_secs(5),
                &mut DialogContext::fail_fast(),
            )
            .expect_err("navigate must abort when session detaches");
        drop(session);
        server.join().expect("mock CDP thread must finish");

        assert!(
            started.elapsed() < Duration::from_secs(1),
            "detach event must abort navigate fast, took {:?}",
            started.elapsed()
        );
        match err {
            StepError::Environment(message) => {
                assert!(message.contains("Page.navigate"), "{message}");
                assert!(
                    message.contains("target detached (Inspector.detached: target closed)"),
                    "{message}"
                );
                assert!(
                    !message.contains("other-target"),
                    "unrelated target event must not appear: {message}"
                );
            }
            other => panic!("expected environment error on target death, got {other:?}"),
        }
    }

    #[test]
    fn navigate_preserves_already_queued_terminal_event_across_stale_clear() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let enable = read_cdp_request(&mut socket);
            assert_eq!(enable["method"], "Page.enable");
            for payload in [
                json!({ "method": "Page.loadEventFired", "sessionId": "session-1" }),
                json!({
                    "method": "Target.targetCrashed",
                    "params": { "targetId": "target-1", "status": "killed", "errorCode": 9 }
                }),
                json!({ "id": enable["id"], "result": {} }),
            ] {
                socket
                    .send(tungstenite::Message::text(payload.to_string()))
                    .expect("send queued events and reply");
            }
            while socket.read().is_ok() {}
        });

        let mut conn = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2)))
            .expect("must connect to mock CDP");
        conn.call(
            "Page.enable",
            json!({}),
            Some("session-1"),
            Deadline::after(Duration::from_secs(2)),
        )
        .expect("Page.enable completes after emitting queued events");
        let mut session = mock_session(conn, "target-1", "session-1");
        let started = std::time::Instant::now();
        let err = session
            .navigate(
                "http://127.0.0.1/page",
                Duration::from_secs(5),
                &mut DialogContext::fail_fast(),
            )
            .expect_err("navigate must abort immediately on queued crash event");
        drop(session);
        server.join().expect("mock CDP thread must finish");

        assert!(
            started.elapsed() < Duration::from_secs(1),
            "already-queued crash event must abort navigate fast, took {:?}",
            started.elapsed()
        );
        match err {
            StepError::Environment(message) => {
                assert!(
                    message.contains(
                        "target crashed (Target.targetCrashed: status=killed, errorCode=9)"
                    ),
                    "{message}"
                );
                assert!(
                    !message.contains("Page.loadEventFired"),
                    "stale load event must remain cleared: {message}"
                );
            }
            other => panic!("expected environment error on queued crash event, got {other:?}"),
        }
    }

    #[test]
    fn load_wait_aborts_fast_and_names_the_terminal_event() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let nav = read_cdp_request(&mut socket);
            assert_eq!(nav["method"], "Page.navigate");
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": nav["id"], "result": { "loaderId": "loader-1" } }).to_string(),
                ))
                .expect("send navigate reply");
            // `Page.loadEventFired` never arrives: the page dies instead.
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "method": "Target.targetCrashed",
                        "params": {
                            "targetId": "target-1",
                            "status": "crashed",
                            "errorCode": 11
                        }
                    })
                    .to_string(),
                ))
                .expect("send crash event");
            while socket.read().is_ok() {}
        });

        let conn = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2)))
            .expect("must connect to mock CDP");
        let mut session = mock_session(conn, "target-1", "session-1");
        let started = std::time::Instant::now();
        let err = session
            .navigate(
                "http://127.0.0.1/page",
                Duration::from_secs(5),
                &mut DialogContext::fail_fast(),
            )
            .expect_err("the load wait must abort when the page crashes");
        drop(session);
        server.join().expect("mock CDP thread must finish");

        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the load wait must abort at once instead of waiting 5 s, took {:?}",
            started.elapsed()
        );
        match err {
            StepError::Environment(message) => {
                assert!(message.contains("Target.targetCrashed"), "{message}");
                assert!(message.contains("target crashed"), "{message}");
            }
            other => panic!("expected an environment error on page death, got {other:?}"),
        }
    }

    #[test]
    fn load_wait_timeout_reports_that_no_target_event_arrived() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let nav = read_cdp_request(&mut socket);
            assert_eq!(nav["method"], "Page.navigate");
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": nav["id"], "result": { "loaderId": "loader-1" } }).to_string(),
                ))
                .expect("send navigate reply");
            while socket.read().is_ok() {}
        });

        let conn = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2)))
            .expect("must connect to mock CDP");
        let mut session = mock_session(conn, "target-1", "session-1");
        let err = session
            .navigate(
                "http://127.0.0.1/page",
                Duration::from_millis(250),
                &mut DialogContext::fail_fast(),
            )
            .expect_err("a silent load wait must time out");
        drop(session);
        server.join().expect("mock CDP thread must finish");

        match err {
            StepError::Timeout(message) => {
                assert!(
                    message.contains(
                        "the page `http://127.0.0.1/page` did not finish loading within 250 ms"
                    ),
                    "{message}"
                );
                assert!(message.contains("no CDP events"), "{message}");
            }
            other => panic!("expected a timeout error, got {other:?}"),
        }
    }

    #[test]
    fn locator_action_timeout_keeps_its_wording_and_notes_no_events() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let evaluate = read_cdp_request(&mut socket);
            assert_eq!(evaluate["method"], "Runtime.evaluate");
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "id": evaluate["id"],
                        "result": { "result": { "objectId": "element-1" } }
                    })
                    .to_string(),
                ))
                .expect("send locator reply");

            let visible = read_cdp_request(&mut socket);
            assert_eq!(visible["method"], "Runtime.callFunctionOn");
            assert!(
                visible["params"]["functionDeclaration"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("getComputedStyle"),
                "the first action must be the visibility check: {visible}"
            );
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": visible["id"], "result": { "result": { "value": true } } })
                        .to_string(),
                ))
                .expect("send visibility reply");

            // The text read never answers; only the session close follows.
            let text = read_cdp_request(&mut socket);
            assert_eq!(text["method"], "Runtime.callFunctionOn");
            loop {
                match socket.read() {
                    Ok(tungstenite::Message::Text(frame)) => {
                        let command: Value = serde_json::from_str(frame.as_str())
                            .expect("mock CDP command must be JSON");
                        if command["method"] == "Target.closeTarget" {
                            socket
                                .send(tungstenite::Message::text(
                                    json!({ "id": command["id"], "result": { "success": true } })
                                        .to_string(),
                                ))
                                .expect("send close reply");
                        }
                    }
                    Ok(tungstenite::Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        let conn = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2)))
            .expect("must connect to mock CDP");
        let mut sessions = Sessions::new();
        sessions
            .get_or_create(SESSION_KIND, || {
                Ok(BrowserSessionPool::single_default(mock_session(
                    conn,
                    "target-1",
                    "session-1",
                )))
            })
            .expect("must store the mock browser session");
        let err = run_read(&json!({ "css": "#go", "timeout_ms": 250 }), &mut sessions)
            .expect_err("a silent text read must time out");
        drop(sessions);
        server.join().expect("mock CDP thread must finish");

        match err {
            StepError::Timeout(message) => {
                assert!(
                    message.contains("could not read the text of CSS selector `#go` within 250 ms"),
                    "{message}"
                );
                assert!(message.contains("no CDP events"), "{message}");
            }
            other => panic!("expected a timeout error, got {other:?}"),
        }
    }

    #[test]
    fn press_timeout_keeps_its_wording_and_notes_no_events() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let press = read_cdp_request(&mut socket);
            assert_eq!(press["method"], "Input.dispatchKeyEvent");
            // The key event never answers; the press waits out its 5 s budget.
            loop {
                match socket.read() {
                    Ok(tungstenite::Message::Text(frame)) => {
                        let command: Value = serde_json::from_str(frame.as_str())
                            .expect("mock CDP command must be JSON");
                        if command["method"] == "Target.closeTarget" {
                            socket
                                .send(tungstenite::Message::text(
                                    json!({ "id": command["id"], "result": { "success": true } })
                                        .to_string(),
                                ))
                                .expect("send close reply");
                        }
                    }
                    Ok(tungstenite::Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        let conn = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2)))
            .expect("must connect to mock CDP");
        let mut sessions = Sessions::new();
        sessions
            .get_or_create(SESSION_KIND, || {
                Ok(BrowserSessionPool::single_default(mock_session(
                    conn,
                    "target-1",
                    "session-1",
                )))
            })
            .expect("must store the mock browser session");
        let err = run_press(&json!({ "key": "Enter" }), &mut sessions)
            .expect_err("a silent press must time out");
        drop(sessions);
        server.join().expect("mock CDP thread must finish");

        match err {
            StepError::Timeout(message) => {
                assert!(
                    message.contains("could not press `Enter` within 5000 ms"),
                    "{message}"
                );
                assert!(message.contains("no CDP events"), "{message}");
            }
            other => panic!("expected a timeout error, got {other:?}"),
        }
    }

    #[test]
    fn element_step_aborts_fast_when_the_page_dies_mid_evaluate() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let evaluate = read_cdp_request(&mut socket);
            assert_eq!(evaluate["method"], "Runtime.evaluate");
            // The locator expression never answers; the page dies instead.
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "method": "Target.targetCrashed",
                        "params": {
                            "targetId": "target-1",
                            "status": "crashed",
                            "errorCode": 11
                        }
                    })
                    .to_string(),
                ))
                .expect("send crash event");
            while socket.read().is_ok() {}
        });

        let conn = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2)))
            .expect("must connect to mock CDP");
        let mut sessions = Sessions::new();
        sessions
            .get_or_create(SESSION_KIND, || {
                Ok(BrowserSessionPool::single_default(mock_session(
                    conn,
                    "target-1",
                    "session-1",
                )))
            })
            .expect("must store the mock browser session");
        let started = std::time::Instant::now();
        let err = run_click(&json!({ "css": "#go", "timeout_ms": 3000 }), &mut sessions)
            .expect_err("a click must fail at once when the page crashes");
        // The step's own duration is what matters; closing the dead session has
        // its own budget.
        let elapsed = started.elapsed();
        drop(sessions);
        server.join().expect("mock CDP thread must finish");

        assert!(
            elapsed < Duration::from_secs(1),
            "the element step must abort at once instead of waiting 3 s, took {elapsed:?}"
        );
        match err {
            StepError::Environment(message) => {
                assert!(message.contains("Target.targetCrashed"), "{message}");
                assert!(message.contains("target crashed"), "{message}");
            }
            other => panic!("expected an environment error on page death, got {other:?}"),
        }
    }

    #[test]
    fn close_after_a_page_death_returns_without_an_error() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let evaluate = read_cdp_request(&mut socket);
            assert_eq!(evaluate["method"], "Runtime.evaluate");
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "method": "Inspector.detached",
                        "sessionId": "session-1",
                        "params": { "reason": "Render process gone." }
                    })
                    .to_string(),
                ))
                .expect("send detached event");
            // Nothing answers `Target.closeTarget`: the tab is already gone.
            while socket.read().is_ok() {}
        });

        let conn = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2)))
            .expect("must connect to mock CDP");
        let mut session = mock_session(conn, "target-1", "session-1");
        let target = ElementTarget::from_parts(Locator::Css("#go".to_string()), None, None)
            .expect("a css locator needs no modifiers");
        let err = match session.locate_target(
            &target,
            Deadline::after(Duration::from_secs(5)),
            &mut DialogContext::fail_fast(),
        ) {
            Ok(_) => panic!("locating must abort when the page detaches"),
            Err(error) => error,
        };
        assert!(
            matches!(err, StepError::Environment(_)),
            "expected an environment error on page death, got {err:?}"
        );
        let started = std::time::Instant::now();
        let closed = session.close();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "close must not hang on a dead page, took {:?}",
            started.elapsed()
        );
        assert!(closed.is_ok(), "close must accept a dead page: {closed:?}");
        drop(session);
        server.join().expect("mock CDP thread must finish");
    }

    #[test]
    fn navigate_timeout_reports_non_terminal_events_or_none_received() {
        // 1. Silent timeout: no events received for this target or session.
        let (silent_url, silent_server) = spawn_mock_cdp(|mut socket| {
            let nav = read_cdp_request(&mut socket);
            assert_eq!(nav["method"], "Page.navigate");
            while socket.read().is_ok() {}
        });
        let silent_conn = Connection::connect(&silent_url, Deadline::after(Duration::from_secs(2)))
            .expect("must connect to mock CDP");
        let mut silent_session = mock_session(silent_conn, "target-1", "session-1");
        let silent_err = silent_session
            .navigate(
                "http://127.0.0.1/silent",
                Duration::from_millis(250),
                &mut DialogContext::fail_fast(),
            )
            .expect_err("silent navigate must time out");
        drop(silent_session);
        silent_server.join().expect("silent server must finish");
        match silent_err {
            StepError::Timeout(message) => {
                assert!(message.contains("Page.navigate"), "{message}");
                assert!(
                    message.contains("never answered") && message.contains("no CDP events"),
                    "{message}"
                );
            }
            other => panic!("expected timeout error, got {other:?}"),
        }

        // 2. Timeout with non-terminal events: names the events received while waiting.
        let (noisy_url, noisy_server) = spawn_mock_cdp(|mut socket| {
            let nav = read_cdp_request(&mut socket);
            assert_eq!(nav["method"], "Page.navigate");
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "method": "Page.frameStartedLoading",
                        "sessionId": "session-1",
                        "params": { "frameId": "frame-1" }
                    })
                    .to_string(),
                ))
                .expect("send frameStartedLoading");
            while socket.read().is_ok() {}
        });
        let noisy_conn = Connection::connect(&noisy_url, Deadline::after(Duration::from_secs(2)))
            .expect("must connect to mock CDP");
        let mut noisy_session = mock_session(noisy_conn, "target-1", "session-1");
        let noisy_err = noisy_session
            .navigate(
                "http://127.0.0.1/noisy",
                Duration::from_millis(250),
                &mut DialogContext::fail_fast(),
            )
            .expect_err("non-terminal event must not abort before timeout");
        drop(noisy_session);
        noisy_server.join().expect("noisy server must finish");
        match noisy_err {
            StepError::Timeout(message) => {
                assert!(message.contains("Page.navigate"), "{message}");
                assert!(
                    message.contains("browser events: Page.frameStartedLoading"),
                    "{message}"
                );
            }
            other => panic!("expected timeout error, got {other:?}"),
        }
    }

    #[test]
    fn dialog_option_schema_and_validate_agree() {
        let cases: [(&str, Value); 5] = [
            ("browser.open", json!({"url": "http://127.0.0.1:1/"})),
            ("browser.click", json!({"css": "#go"})),
            ("browser.type", json!({"css": "#go", "text": "hello"})),
            ("browser.press", json!({"key": "Enter"})),
            ("browser.wait", json!({"css": "#go"})),
        ];
        for (step_name, base) in cases {
            let def = definition(step_name);
            for valid_dialog in [
                json!("accept"),
                json!("dismiss"),
                json!({"action": "accept"}),
                json!({"action": "dismiss"}),
                json!({"action": "accept", "prompt_text": ""}),
                json!({"action": "accept", "prompt_text": "hello"}),
            ] {
                let mut args = base.clone();
                args["dialog"] = valid_dialog.clone();
                assert!(
                    def.validate(&args).is_ok(),
                    "`{step_name}` validate must accept {valid_dialog}: {args}"
                );
            }
            for invalid_dialog in [
                json!(null),
                json!("cancel"),
                json!(123),
                json!({}),
                json!({"action": null}),
                json!({"action": "cancel"}),
                json!({"action": "accept", "prompt_text": null}),
                json!({"action": "accept", "prompt_text": 42}),
                json!({"action": "accept", "extra": true}),
            ] {
                let mut args = base.clone();
                args["dialog"] = invalid_dialog.clone();
                assert!(
                    def.validate(&args).is_err(),
                    "`{step_name}` validate must refuse {invalid_dialog}: {args}"
                );
            }
        }
    }

    #[test]
    fn beforeunload_dismiss_stays_on_page_without_environment_error() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            let nav = read_cdp_request(&mut socket);
            assert_eq!(nav["method"], "Page.navigate");
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "method": "Page.javascriptDialogOpening",
                        "sessionId": "session-1",
                        "params": { "type": "beforeunload", "message": "" }
                    })
                    .to_string(),
                ))
                .expect("send beforeunload");

            let handle = read_cdp_request(&mut socket);
            assert_eq!(handle["method"], "Page.handleJavaScriptDialog");
            assert_eq!(handle["params"]["accept"], false);
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": handle["id"], "result": {} }).to_string(),
                ))
                .expect("reply handleJavaScriptDialog");

            socket
                .send(tungstenite::Message::text(
                    json!({
                        "id": nav["id"],
                        "result": { "frameId": "frame-1", "errorText": "net::ERR_ABORTED" }
                    })
                    .to_string(),
                ))
                .expect("reply aborted Page.navigate");

            let href = read_cdp_request(&mut socket);
            assert_eq!(href["method"], "Runtime.evaluate");
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": href["id"], "result": { "result": { "value": "http://127.0.0.1/stay" } } })
                        .to_string(),
                ))
                .expect("reply location.href");

            let title = read_cdp_request(&mut socket);
            assert_eq!(title["method"], "Runtime.evaluate");
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": title["id"], "result": { "result": { "value": "Stay" } } })
                        .to_string(),
                ))
                .expect("reply document.title");
            while socket.read().is_ok() {}
        });

        let conn = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2)))
            .expect("must connect to mock CDP");
        let mut session = mock_session(conn, "target-1", "session-1");
        let mut dialog = DialogContext::from_arg(Some(&DialogArg::Action(DialogAction::Dismiss)));
        let (url, title) = session
            .navigate(
                "http://127.0.0.1/leave",
                Duration::from_secs(5),
                &mut dialog,
            )
            .expect("dismissing beforeunload must keep the current page");
        drop(session);
        server.join().expect("mock server finish");

        assert_eq!(url, "http://127.0.0.1/stay");
        assert_eq!(title, "Stay");
        assert_eq!(
            dialog.opened,
            Some(OpenedDialog {
                dialog_type: "beforeunload".to_string(),
                message: String::new(),
                accepted: false,
            })
        );
    }

    type MockSocket = tungstenite::WebSocket<std::net::TcpStream>;

    fn send_mock_reply(socket: &mut MockSocket, id: &Value, result: Value) {
        socket
            .send(tungstenite::Message::text(
                json!({ "id": id, "result": result }).to_string(),
            ))
            .expect("send mock CDP reply");
    }

    fn send_mock_dialog(socket: &mut MockSocket, dialog_type: &str, message: &str) {
        socket
            .send(tungstenite::Message::text(
                json!({
                    "sessionId": "session-1",
                    "method": "Page.javascriptDialogOpening",
                    "params": { "type": dialog_type, "message": message }
                })
                .to_string(),
            ))
            .expect("send mock dialog opening");
    }

    fn mock_open_handshake(socket: &mut MockSocket, on_navigate: impl FnOnce(&mut MockSocket)) {
        let create = read_cdp_request(socket);
        assert_eq!(create["method"], "Target.createTarget");
        send_mock_reply(socket, &create["id"], json!({ "targetId": "target-1" }));

        let attach_cmd = read_cdp_request(socket);
        assert_eq!(attach_cmd["method"], "Target.attachToTarget");
        send_mock_reply(
            socket,
            &attach_cmd["id"],
            json!({ "sessionId": "session-1" }),
        );

        for expected in ["Page.enable", "Runtime.enable", "Network.enable"] {
            let cmd = read_cdp_request(socket);
            assert_eq!(cmd["method"], expected);
            send_mock_reply(socket, &cmd["id"], json!({}));
        }

        // `browser.open` starts tracking the tabs a page action opens.
        let discover = read_cdp_request(socket);
        assert_eq!(discover["method"], "Target.setDiscoverTargets");
        send_mock_reply(socket, &discover["id"], json!({}));

        let nav = read_cdp_request(socket);
        assert_eq!(nav["method"], "Page.navigate");
        on_navigate(socket);
        socket
            .send(tungstenite::Message::text(
                json!({ "sessionId": "session-1", "method": "Page.loadEventFired" }).to_string(),
            ))
            .expect("send loadEventFired");
        send_mock_reply(socket, &nav["id"], json!({ "loaderId": "loader-1" }));

        for expected_val in [
            "http://127.0.0.1/app",
            "complete",
            "http://127.0.0.1/app",
            "App",
        ] {
            let req = read_cdp_request(socket);
            assert_eq!(req["method"], "Runtime.evaluate");
            send_mock_reply(
                socket,
                &req["id"],
                json!({ "result": { "value": expected_val } }),
            );
        }
    }

    fn mock_close_loop(socket: &mut MockSocket) {
        loop {
            match socket.read() {
                Ok(tungstenite::Message::Text(frame)) => {
                    let cmd: Value = serde_json::from_str(frame.as_str())
                        .expect("mock CDP command must be JSON");
                    if cmd["method"] == "Target.closeTarget" {
                        send_mock_reply(socket, &cmd["id"], json!({ "success": true }));
                        break;
                    }
                }
                Ok(tungstenite::Message::Close(_)) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }

    fn run_mock_browser_retry_case(
        name: &str,
        observe: Vec<crate::core::case::Observation>,
        second_step: crate::core::case::Step,
        cdp_handler: impl FnOnce(MockSocket) + Send + 'static,
    ) -> crate::core::report::RunReport {
        use std::collections::BTreeMap;
        use std::io::Read as _;
        use std::net::TcpListener;

        use crate::core::case::{Case, LoadedCase, Step};
        use crate::core::events::EventBus;
        use crate::core::filter::Filters;
        use crate::core::report::RunOutcome;
        use crate::core::runner;
        use crate::core::secrets::Secrets;
        use serde_saphyr::Location;

        let (ws_url, cdp_server) = spawn_mock_cdp(cdp_handler);
        let http_listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock /json/version");
        let http_port = http_listener.local_addr().expect("http port").port();
        let http_server = thread::spawn(move || {
            let (mut stream, _) = http_listener.accept().expect("accept /json/version");
            let mut buf = [0_u8; 512];
            let _ = stream.read(&mut buf);
            let body = json!({ "webSocketDebuggerUrl": ws_url }).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .expect("write /json/version response");
        });

        let mut reg = Registry::new();
        register(&mut reg).expect("browser module must register");

        let case = Case {
            name: name.to_string(),
            vars: BTreeMap::new(),
            project: None,
            suite: None,
            layer: None,
            tags: Vec::new(),
            covers: Vec::new(),
            always_run: false,
            observe,
            on_overlay: Vec::new(),
            steps: vec![
                Step {
                    action: "browser.open".to_string(),
                    args: json!({
                        "connect": format!("http://127.0.0.1:{http_port}"),
                        "url": "http://127.0.0.1/app",
                    }),
                    optional: false,
                    retry: None,
                    expect: Vec::new(),
                    save: Vec::new(),
                    location: Location::UNKNOWN,
                    args_location: Location::UNKNOWN,
                    retry_location: Location::UNKNOWN,
                    arg_locations: Vec::new(),
                },
                second_step,
            ],
            finally: Vec::new(),
        };

        let outcome = runner::run(
            &[LoadedCase::new("mock-browser-retry.yaml".into(), case)],
            &reg,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut Secrets::new(),
            1,
        );

        http_server
            .join()
            .expect("mock /json/version server must finish");
        cdp_server.join().expect("mock CDP server must finish");

        let RunOutcome::Completed(report) = outcome else {
            panic!("expected completed run, got {outcome:?}");
        };
        report
    }

    fn mock_read_step(
        timeout_ms: u64,
        retry: crate::core::case::RetryPolicy,
    ) -> crate::core::case::Step {
        use serde_saphyr::Location;
        crate::core::case::Step {
            action: "browser.read".to_string(),
            args: json!({ "css": "#status", "timeout_ms": timeout_ms }),
            optional: false,
            retry: Some(retry),
            expect: Vec::new(),
            save: Vec::new(),
            location: Location::UNKNOWN,
            args_location: Location::UNKNOWN,
            retry_location: Location::UNKNOWN,
            arg_locations: Vec::new(),
        }
    }

    fn mock_wait_step(
        dialog: Option<Value>,
        timeout_ms: u64,
        retry: crate::core::case::RetryPolicy,
    ) -> crate::core::case::Step {
        use serde_saphyr::Location;
        let mut args = json!({ "css": "#status", "timeout_ms": timeout_ms });
        if let Some(dialog) = dialog {
            args["dialog"] = dialog;
        }
        crate::core::case::Step {
            action: "browser.wait".to_string(),
            args,
            optional: false,
            retry: Some(retry),
            expect: Vec::new(),
            save: Vec::new(),
            location: Location::UNKNOWN,
            args_location: Location::UNKNOWN,
            retry_location: Location::UNKNOWN,
            arg_locations: Vec::new(),
        }
    }

    fn send_mock_network_request(
        socket: &mut MockSocket,
        request_id: &str,
        url: &str,
        status: i64,
    ) {
        for payload in [
            json!({
                "sessionId": "session-1",
                "method": "Network.requestWillBeSent",
                "params": {
                    "requestId": request_id,
                    "type": "Fetch",
                    "request": { "method": "GET", "url": url }
                }
            }),
            json!({
                "sessionId": "session-1",
                "method": "Network.responseReceived",
                "params": {
                    "requestId": request_id,
                    "type": "Fetch",
                    "response": { "url": url, "status": status }
                }
            }),
            json!({
                "sessionId": "session-1",
                "method": "Network.loadingFinished",
                "params": { "requestId": request_id }
            }),
        ] {
            socket
                .send(tungstenite::Message::text(payload.to_string()))
                .expect("send mock network event");
        }
    }

    #[test]
    fn retry_with_browser_network_discards_failed_attempt_requests() {
        use crate::core::case::{Expectation, Matcher, Observation, RetryPolicy};
        use crate::core::report::CaseStatus;
        use serde_saphyr::Location;

        let mut step = mock_read_step(
            20,
            RetryPolicy {
                until: vec![Expectation {
                    path: "$.text".to_string(),
                    matcher: Matcher::Equals(json!("ready")),
                }],
                timeout_ms: 3000,
                interval_ms: 10,
            },
        );
        step.expect = vec![Expectation {
            path: "$.observed.net.requests".to_string(),
            matcher: Matcher::Equals(json!([{
                "method": "GET",
                "url": "http://127.0.0.1/attempt3-ok",
                "status": 200,
                "type": "Fetch",
                "failed": null
            }])),
        }];

        let report = run_mock_browser_retry_case(
            "browser network retry isolation",
            vec![Observation {
                name: "net".to_string(),
                kind: network::OBSERVER_NAME.to_string(),
                args: json!({}),
                location: Location::UNKNOWN,
                args_location: Location::UNKNOWN,
            }],
            step,
            move |mut socket| {
                mock_open_handshake(&mut socket, |sock| {
                    send_mock_network_request(sock, "req-doc", "http://127.0.0.1/app", 200);
                });

                // attempt 1: Execution (ambiguous)
                let attempt1 = read_cdp_request(&mut socket);
                assert_eq!(attempt1["method"], "Runtime.evaluate");
                send_mock_network_request(
                    &mut socket,
                    "req-exec",
                    "http://127.0.0.1/attempt1-exec",
                    500,
                );
                send_mock_reply(
                    &mut socket,
                    &attempt1["id"],
                    json!({
                        "result": {
                            "type": "string",
                            "value": serde_json::to_string(&json!({
                                "status": "ambiguous",
                                "count": 2,
                                "candidates": []
                            })).expect("serialize status")
                        }
                    }),
                );

                // attempt 2: Timeout
                let attempt2_loc = read_cdp_request(&mut socket);
                assert_eq!(attempt2_loc["method"], "Runtime.evaluate");
                send_mock_network_request(
                    &mut socket,
                    "req-timeout",
                    "http://127.0.0.1/attempt2-timeout",
                    504,
                );
                thread::sleep(Duration::from_millis(30));
                send_mock_reply(
                    &mut socket,
                    &attempt2_loc["id"],
                    json!({
                        "result": {
                            "type": "string",
                            "value": serde_json::to_string(&json!({
                                "status": "missing",
                                "hidden_found": false
                            })).expect("serialize missing status")
                        }
                    }),
                );

                // The terminal timeout names a closed shadow root when the page
                // has one, so it asks the DOM agent before the attempt fails.
                let probe = read_cdp_request(&mut socket);
                assert_eq!(probe["method"], "DOM.getDocument");
                send_mock_reply(
                    &mut socket,
                    &probe["id"],
                    json!({ "result": { "root": { "nodeId": 1, "nodeType": 9, "nodeName": "#document" } } }),
                );

                // attempt 3: succeeds
                let attempt3_loc = read_cdp_request(&mut socket);
                assert_eq!(attempt3_loc["method"], "Runtime.evaluate");
                send_mock_reply(
                    &mut socket,
                    &attempt3_loc["id"],
                    json!({ "result": { "objectId": "elem-3" } }),
                );
                let attempt3_vis = read_cdp_request(&mut socket);
                assert_eq!(attempt3_vis["method"], "Runtime.callFunctionOn");
                send_mock_reply(
                    &mut socket,
                    &attempt3_vis["id"],
                    json!({ "result": { "value": true } }),
                );
                let attempt3_text = read_cdp_request(&mut socket);
                assert_eq!(attempt3_text["method"], "Runtime.callFunctionOn");
                send_mock_network_request(
                    &mut socket,
                    "req-ok",
                    "http://127.0.0.1/attempt3-ok",
                    200,
                );
                send_mock_reply(
                    &mut socket,
                    &attempt3_text["id"],
                    json!({ "result": { "value": "ready" } }),
                );

                mock_close_loop(&mut socket);
            },
        );
        assert_eq!(
            report.cases[0].status,
            CaseStatus::Passed,
            "stale failed-attempt network requests leaked into final observation: {report:?}"
        );
        let net = &report.cases[0].steps[1]
            .result
            .as_ref()
            .expect("browser.read result must exist")["observed"]["net"];
        assert_eq!(
            net["requests"],
            json!([{
                "method": "GET",
                "url": "http://127.0.0.1/attempt3-ok",
                "status": 200,
                "type": "Fetch",
                "failed": null
            }]),
            "only attempt 3's request may appear in observed.net: {net}"
        );
    }

    #[test]
    fn retry_browser_read_fails_fast_on_unexpected_dialog_and_recovers() {
        use crate::core::case::{Expectation, Matcher, RetryPolicy};
        use crate::core::report::CaseStatus;

        let started = std::time::Instant::now();
        let report = run_mock_browser_retry_case(
            "read retry dialog recovery",
            Vec::new(),
            mock_read_step(
                5000,
                RetryPolicy {
                    until: vec![Expectation {
                        path: "$.text".to_string(),
                        matcher: Matcher::Equals(json!("ready")),
                    }],
                    timeout_ms: 2000,
                    interval_ms: 10,
                },
            ),
            |mut socket| {
                mock_open_handshake(&mut socket, |_| {});

                // Attempt 1: unexpected alert opens -> driver must dismiss (accept: false) and fail fast
                let attempt1 = read_cdp_request(&mut socket);
                assert_eq!(attempt1["method"], "Runtime.evaluate");
                send_mock_dialog(&mut socket, "alert", "transient");
                let handle = read_cdp_request(&mut socket);
                assert_eq!(handle["method"], "Page.handleJavaScriptDialog");
                assert_eq!(handle["params"]["accept"], false);
                send_mock_reply(&mut socket, &handle["id"], json!({}));
                // Send late reply for the abandoned Runtime.evaluate so `ignored_reply_ids` is exercised.
                send_mock_reply(
                    &mut socket,
                    &attempt1["id"],
                    json!({ "result": { "value": null } }),
                );

                // Attempt 2: element resolves and reads "ready"
                let attempt2_loc = read_cdp_request(&mut socket);
                assert_eq!(attempt2_loc["method"], "Runtime.evaluate");
                send_mock_reply(
                    &mut socket,
                    &attempt2_loc["id"],
                    json!({ "result": { "objectId": "elem-2" } }),
                );
                let attempt2_vis = read_cdp_request(&mut socket);
                assert_eq!(attempt2_vis["method"], "Runtime.callFunctionOn");
                send_mock_reply(
                    &mut socket,
                    &attempt2_vis["id"],
                    json!({ "result": { "value": true } }),
                );
                let attempt2_text = read_cdp_request(&mut socket);
                assert_eq!(attempt2_text["method"], "Runtime.callFunctionOn");
                send_mock_reply(
                    &mut socket,
                    &attempt2_text["id"],
                    json!({ "result": { "value": "ready" } }),
                );

                mock_close_loop(&mut socket);
            },
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "unexpected dialog must fail fast instead of waiting step timeout_ms"
        );
        assert_eq!(report.cases[0].status, CaseStatus::Passed, "{report:?}");
        assert_eq!(
            report.cases[0].steps[1].result,
            Some(json!({ "text": "ready" }))
        );
    }

    #[test]
    fn retry_browser_read_expires_fast_reporting_unexpected_dialog_error() {
        use crate::core::case::{Expectation, Matcher, RetryPolicy};
        use crate::core::report::{CaseStatus, ProblemKind, StepStatus};

        let started = std::time::Instant::now();
        let report = run_mock_browser_retry_case(
            "read retry dialog expiry",
            Vec::new(),
            mock_read_step(
                5000,
                RetryPolicy {
                    until: vec![Expectation {
                        path: "$.text".to_string(),
                        matcher: Matcher::Equals(json!("ready")),
                    }],
                    timeout_ms: 80,
                    interval_ms: 10,
                },
            ),
            |mut socket| {
                mock_open_handshake(&mut socket, |_| {});
                loop {
                    let cmd = match socket.read() {
                        Ok(tungstenite::Message::Text(frame)) => {
                            serde_json::from_str::<Value>(frame.as_str()).expect("valid JSON")
                        }
                        Ok(tungstenite::Message::Close(_)) | Err(_) => break,
                        Ok(_) => continue,
                    };
                    match cmd["method"].as_str() {
                        Some("Runtime.evaluate") => {
                            send_mock_dialog(&mut socket, "confirm", "still blocked");
                            let handle = read_cdp_request(&mut socket);
                            assert_eq!(handle["method"], "Page.handleJavaScriptDialog");
                            assert_eq!(handle["params"]["accept"], false);
                            send_mock_reply(&mut socket, &handle["id"], json!({}));
                            send_mock_reply(
                                &mut socket,
                                &cmd["id"],
                                json!({ "result": { "value": null } }),
                            );
                        }
                        Some("Target.closeTarget") => {
                            send_mock_reply(&mut socket, &cmd["id"], json!({ "success": true }));
                            break;
                        }
                        other => panic!("unexpected CDP command: {other:?}"),
                    }
                }
            },
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "retry expiry with unexpected dialogs must not wait 5000ms step timeout"
        );
        assert_eq!(report.cases[0].status, CaseStatus::Error, "{report:?}");
        let step = &report.cases[0].steps[1];
        assert_eq!(step.status, StepStatus::Error);
        let err = step.error.as_ref().expect("step error must exist");
        assert_eq!(err.kind, ProblemKind::Execution);
        assert!(
            err.message.contains("confirm") && err.message.contains("still blocked"),
            "unexpected dialog detail missing from error: {}",
            err.message
        );
    }

    #[test]
    fn retry_browser_wait_without_dialog_fails_fast_on_unexpected_dialog_and_recovers() {
        use crate::core::case::{Expectation, Matcher, RetryPolicy};
        use crate::core::report::CaseStatus;

        let report = run_mock_browser_retry_case(
            "wait retry without dialog",
            Vec::new(),
            mock_wait_step(
                None,
                5000,
                RetryPolicy {
                    until: vec![Expectation {
                        path: "$.url".to_string(),
                        matcher: Matcher::Equals(json!("http://127.0.0.1/ready")),
                    }],
                    timeout_ms: 2000,
                    interval_ms: 10,
                },
            ),
            |mut socket| {
                mock_open_handshake(&mut socket, |_| {});

                // Attempt 1: unexpected alert during wait
                let attempt1 = read_cdp_request(&mut socket);
                assert_eq!(attempt1["method"], "Runtime.evaluate");
                send_mock_dialog(&mut socket, "alert", "wait-alert");
                let handle = read_cdp_request(&mut socket);
                assert_eq!(handle["method"], "Page.handleJavaScriptDialog");
                assert_eq!(handle["params"]["accept"], false);
                send_mock_reply(&mut socket, &handle["id"], json!({}));

                // Attempt 2: locates element and reads location.href
                let attempt2_loc = read_cdp_request(&mut socket);
                assert_eq!(attempt2_loc["method"], "Runtime.evaluate");
                send_mock_reply(
                    &mut socket,
                    &attempt2_loc["id"],
                    json!({ "result": { "objectId": "elem-2" } }),
                );
                let attempt2_vis = read_cdp_request(&mut socket);
                assert_eq!(attempt2_vis["method"], "Runtime.callFunctionOn");
                send_mock_reply(
                    &mut socket,
                    &attempt2_vis["id"],
                    json!({ "result": { "value": true } }),
                );
                let attempt2_href = read_cdp_request(&mut socket);
                assert_eq!(attempt2_href["method"], "Runtime.evaluate");
                send_mock_reply(
                    &mut socket,
                    &attempt2_href["id"],
                    json!({ "result": { "value": "http://127.0.0.1/ready" } }),
                );

                mock_close_loop(&mut socket);
            },
        );
        assert_eq!(report.cases[0].status, CaseStatus::Passed, "{report:?}");
        assert_eq!(
            report.cases[0].steps[1].result,
            Some(json!({ "url": "http://127.0.0.1/ready" }))
        );
    }

    #[test]
    fn retry_browser_wait_with_dialog_handles_delayed_dialog_for_until() {
        use crate::core::case::{Expectation, Matcher, RetryPolicy};
        use crate::core::report::CaseStatus;

        let report = run_mock_browser_retry_case(
            "wait retry with dialog",
            Vec::new(),
            mock_wait_step(
                Some(json!({ "action": "accept", "prompt_text": "ok-token" })),
                200,
                RetryPolicy {
                    until: vec![
                        Expectation {
                            path: "$.dialog.type".to_string(),
                            matcher: Matcher::Equals(json!("prompt")),
                        },
                        Expectation {
                            path: "$.dialog.accepted".to_string(),
                            matcher: Matcher::Equals(json!(true)),
                        },
                    ],
                    timeout_ms: 2000,
                    interval_ms: 10,
                },
            ),
            |mut socket| {
                mock_open_handshake(&mut socket, |_| {});

                // Attempt 1: element exists before dialog arrives -> returns without `dialog`
                let a1_loc = read_cdp_request(&mut socket);
                send_mock_reply(
                    &mut socket,
                    &a1_loc["id"],
                    json!({ "result": { "objectId": "elem-1" } }),
                );
                let a1_vis = read_cdp_request(&mut socket);
                send_mock_reply(
                    &mut socket,
                    &a1_vis["id"],
                    json!({ "result": { "value": true } }),
                );
                let a1_href = read_cdp_request(&mut socket);
                send_mock_reply(
                    &mut socket,
                    &a1_href["id"],
                    json!({ "result": { "value": "http://127.0.0.1/app" } }),
                );

                // Attempt 2: prompt dialog opens while waiting -> accept with prompt_text
                let a2_loc = read_cdp_request(&mut socket);
                send_mock_dialog(&mut socket, "prompt", "enter");
                let handle = read_cdp_request(&mut socket);
                assert_eq!(handle["method"], "Page.handleJavaScriptDialog");
                assert_eq!(handle["params"]["accept"], true);
                assert_eq!(handle["params"]["promptText"], "ok-token");
                send_mock_reply(&mut socket, &handle["id"], json!({}));
                send_mock_reply(
                    &mut socket,
                    &a2_loc["id"],
                    json!({ "result": { "objectId": "elem-2" } }),
                );
                let a2_vis = read_cdp_request(&mut socket);
                send_mock_reply(
                    &mut socket,
                    &a2_vis["id"],
                    json!({ "result": { "value": true } }),
                );
                let a2_href = read_cdp_request(&mut socket);
                send_mock_reply(
                    &mut socket,
                    &a2_href["id"],
                    json!({ "result": { "value": "http://127.0.0.1/app" } }),
                );

                mock_close_loop(&mut socket);
            },
        );
        assert_eq!(report.cases[0].status, CaseStatus::Passed, "{report:?}");
        assert_eq!(
            report.cases[0].steps[1].result,
            Some(json!({
                "url": "http://127.0.0.1/app",
                "dialog": {
                    "type": "prompt",
                    "message": "enter",
                    "accepted": true
                }
            }))
        );
    }

    #[test]
    fn validate_detached_handle_rejects_incomplete_and_inconsistent_launched_handles() {
        let temp_root = std::env::temp_dir();
        let owned_profile = temp_root
            .join(format!("{}-9999-0", launch::PROFILE_PREFIX))
            .to_string_lossy()
            .into_owned();
        let base = || DetachedBrowserHandle {
            mode: "launched".to_string(),
            websocket_url: "ws://127.0.0.1:9222/devtools/browser/abc".to_string(),
            target_id: "target-1".to_string(),
            port: 9222,
            pid: Some(4242),
            profile: Some(owned_profile.clone()),
            profile_name: None,
            incognito: false,
            browser_context_id: None,
            headless: true,
            width: 1280,
            height: 800,
            connect: None,
            testid_attribute: DEFAULT_TESTID_ATTRIBUTE.to_string(),
            refs: snapshot::RefStore::default(),
            pending_local_storage_scripts: Vec::new(),
            tabs: Vec::new(),
            clipboard_origins: Vec::new(),
            allowed_origins: Vec::new(),
            emulation: EmulationConfig::default(),
            mock_rules: Vec::new(),
        };

        assert!(matches!(
            validate_detached_handle(&base(), &temp_root),
            Ok(ValidatedHandle::Launched {
                pid: 4242,
                port: 9222,
                ..
            })
        ));

        let mut missing_pid = base();
        missing_pid.pid = None;
        assert!(validate_detached_handle(&missing_pid, &temp_root).is_err());

        let mut zero_pid = base();
        zero_pid.pid = Some(0);
        assert!(validate_detached_handle(&zero_pid, &temp_root).is_err());

        let mut missing_profile = base();
        missing_profile.profile = None;
        assert!(validate_detached_handle(&missing_profile, &temp_root).is_err());

        let mut unowned_profile = base();
        unowned_profile.profile = Some(temp_root.join("unrelated").to_string_lossy().into_owned());
        assert!(validate_detached_handle(&unowned_profile, &temp_root).is_err());

        let mut zero_port = base();
        zero_port.port = 0;
        assert!(validate_detached_handle(&zero_port, &temp_root).is_err());

        let mut empty_target = base();
        empty_target.target_id = "  ".to_string();
        assert!(validate_detached_handle(&empty_target, &temp_root).is_err());

        let mut hybrid_connect = base();
        hybrid_connect.connect = Some("http://127.0.0.1:9222".to_string());
        assert!(validate_detached_handle(&hybrid_connect, &temp_root).is_err());

        let mut mismatched_port = base();
        mismatched_port.websocket_url = "ws://127.0.0.1:9333/devtools/browser/abc".to_string();
        assert!(validate_detached_handle(&mismatched_port, &temp_root).is_err());

        let mut remote_ws = base();
        remote_ws.websocket_url = "ws://192.0.2.10:9222/devtools/browser/abc".to_string();
        assert!(validate_detached_handle(&remote_ws, &temp_root).is_err());
    }

    #[test]
    fn validate_detached_handle_preserves_connected_semantics_and_rejects_hybrid_fields() {
        let temp_root = std::env::temp_dir();
        let owned_profile = temp_root
            .join(format!("{}-9999-1", launch::PROFILE_PREFIX))
            .to_string_lossy()
            .into_owned();
        let base = || DetachedBrowserHandle {
            mode: "connected".to_string(),
            websocket_url: "ws://127.0.0.1:9333/devtools/browser/mock".to_string(),
            target_id: "target-1".to_string(),
            port: 9222,
            pid: None,
            profile: None,
            profile_name: None,
            incognito: false,
            browser_context_id: None,
            headless: true,
            width: 1280,
            height: 800,
            connect: Some("http://127.0.0.1:9222".to_string()),
            testid_attribute: DEFAULT_TESTID_ATTRIBUTE.to_string(),
            refs: snapshot::RefStore::default(),
            pending_local_storage_scripts: Vec::new(),
            tabs: Vec::new(),
            clipboard_origins: Vec::new(),
            allowed_origins: Vec::new(),
            emulation: EmulationConfig::default(),
            mock_rules: Vec::new(),
        };

        assert!(matches!(
            validate_detached_handle(&base(), &temp_root),
            Ok(ValidatedHandle::Connected { port: 9222, .. })
        ));

        let mut with_pid = base();
        with_pid.pid = Some(4242);
        assert!(validate_detached_handle(&with_pid, &temp_root).is_err());

        let mut with_profile = base();
        with_profile.profile = Some(owned_profile);
        assert!(validate_detached_handle(&with_profile, &temp_root).is_err());

        let mut no_connect = base();
        no_connect.connect = None;
        assert!(validate_detached_handle(&no_connect, &temp_root).is_err());

        let mut remote_ws = base();
        remote_ws.websocket_url = "ws://192.0.2.10:9333/devtools/browser/mock".to_string();
        assert!(validate_detached_handle(&remote_ws, &temp_root).is_err());
    }

    #[test]
    fn dispose_handle_with_rejects_bad_handles_and_preserves_connected_ownership() {
        let temp_root = std::env::temp_dir();
        let owned_profile = temp_root
            .join(format!("{}-8888-0", launch::PROFILE_PREFIX))
            .to_string_lossy()
            .into_owned();

        let mut record_calls = 0usize;
        let mut close_browser_calls = 0usize;
        let mut close_target_calls = 0usize;
        let mut dispose_detached_calls = 0usize;

        // 1. Incomplete launched handle must fail before any callback runs.
        let incomplete = json!({
            "mode": "launched",
            "websocket_url": "ws://127.0.0.1:9222/devtools/browser/abc",
            "target_id": "target-1",
            "port": 9222,
            "pid": null,
            "profile": owned_profile,
            "headless": true,
            "width": 1280,
            "height": 800,
            "connect": null,
            "testid_attribute": "data-testid",
            "refs": {}
        });
        assert!(
            dispose_handle_with(
                &incomplete,
                &temp_root,
                |_| record_calls += 1,
                |_| true,
                |_, _, _| Ok(true),
                |_, _| close_browser_calls += 1,
                |_, _, _| close_target_calls += 1,
                |_, _, _| {
                    dispose_detached_calls += 1;
                    Ok(())
                },
            )
            .is_err()
        );
        assert_eq!(record_calls, 0);
        assert_eq!(close_browser_calls, 0);
        assert_eq!(close_target_calls, 0);
        assert_eq!(dispose_detached_calls, 0);

        // 2. Open port with unverified pid must refuse Browser.close and dispose_detached.
        let unverified = json!({
            "mode": "launched",
            "websocket_url": "ws://127.0.0.1:9222/devtools/browser/abc",
            "target_id": "target-1",
            "port": 9222,
            "pid": 4242,
            "profile": owned_profile,
            "headless": true,
            "width": 1280,
            "height": 800,
            "connect": null,
            "testid_attribute": "data-testid",
            "refs": {}
        });
        assert!(
            dispose_handle_with(
                &unverified,
                &temp_root,
                |_| record_calls += 1,
                |_| true,
                |_, _, _| Err("pid 4242 does not match temporary profile".to_string()),
                |_, _| close_browser_calls += 1,
                |_, _, _| close_target_calls += 1,
                |_, _, _| {
                    dispose_detached_calls += 1;
                    Ok(())
                },
            )
            .is_err()
        );
        assert_eq!(close_browser_calls, 0);
        assert_eq!(close_target_calls, 0);
        assert_eq!(dispose_detached_calls, 0);

        // 3. Connected handle closes only its target tab and never sends Browser.close or disposes.
        let connected = json!({
            "mode": "connected",
            "websocket_url": "ws://127.0.0.1:9222/devtools/browser/abc",
            "target_id": "target-tab-1",
            "port": 9222,
            "pid": null,
            "profile": null,
            "headless": true,
            "width": 1280,
            "height": 800,
            "connect": "http://127.0.0.1:9222",
            "testid_attribute": "data-testid",
            "refs": {}
        });
        assert!(
            dispose_handle_with(
                &connected,
                &temp_root,
                |_| record_calls += 1,
                |_| true,
                |_, _, _| Ok(true),
                |_, _| close_browser_calls += 1,
                |_, target_id, _| {
                    assert_eq!(target_id, "target-tab-1");
                    close_target_calls += 1;
                },
                |_, _, _| {
                    dispose_detached_calls += 1;
                    Ok(())
                },
            )
            .is_ok()
        );
        assert_eq!(close_target_calls, 1);
        assert_eq!(close_browser_calls, 0);
        assert_eq!(dispose_detached_calls, 0);
    }

    #[test]
    fn reattach_rejects_invalid_handle_before_connecting() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind listener");
        let port = listener.local_addr().expect("port").port();
        listener.set_nonblocking(true).expect("nonblocking");

        let bad_handle = json!({
            "mode": "launched",
            "websocket_url": format!("ws://127.0.0.1:{port}/devtools/browser/mock"),
            "target_id": "tab-1",
            "port": port,
            "pid": 4242,
            "profile": std::env::temp_dir().join("not-da-profile").to_string_lossy(),
            "headless": true,
            "width": 1280,
            "height": 800,
            "connect": null,
            "testid_attribute": DEFAULT_TESTID_ATTRIBUTE,
            "refs": {}
        });
        let err = match BrowserSession::reattach(&bad_handle) {
            Ok(_) => panic!("unowned profile handle must fail reattach before connecting"),
            Err(err) => err,
        };
        assert!(err.contains("refusing"), "{err}");
        assert!(
            matches!(listener.accept(), Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "reattach must not open a TCP/WS connection on an invalid handle"
        );
    }

    #[test]
    fn connected_session_detach_reattach_and_dispose_closes_only_target_tab() {
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("must bind mock CDP listener");
        let port = listener.local_addr().expect("port").port();
        let ws_url = format!("ws://127.0.0.1:{port}/devtools/browser/mock");
        let server = std::thread::spawn(move || {
            // Connection 1: BrowserSession::reattach
            let (stream1, _) = listener.accept().expect("accept reattach connection");
            let _ = stream1.set_nodelay(true);
            let mut socket1 = tungstenite::accept(stream1).expect("handshake 1");
            let attach_cmd = read_cdp_request(&mut socket1);
            assert_eq!(attach_cmd["method"], "Target.attachToTarget");
            assert_eq!(attach_cmd["params"]["targetId"], "tab-connected");
            socket1
                .send(tungstenite::Message::text(
                    json!({
                        "id": attach_cmd["id"],
                        "result": { "sessionId": "session-1" }
                    })
                    .to_string(),
                ))
                .expect("send attach reply");

            for method in ["Page.enable", "Runtime.enable", "Network.enable"] {
                let req = read_cdp_request(&mut socket1);
                assert_eq!(req["method"], method);
                socket1
                    .send(tungstenite::Message::text(
                        json!({ "id": req["id"], "result": {} }).to_string(),
                    ))
                    .expect("send domain reply");
            }
            // A reattached session resumes tracking the tabs this case owns and
            // reads their current URL and title.
            let discover = read_cdp_request(&mut socket1);
            assert_eq!(discover["method"], "Target.setDiscoverTargets");
            socket1
                .send(tungstenite::Message::text(
                    json!({ "id": discover["id"], "result": {} }).to_string(),
                ))
                .expect("send discover reply");
            let targets = read_cdp_request(&mut socket1);
            assert_eq!(targets["method"], "Target.getTargets");
            socket1
                .send(tungstenite::Message::text(
                    json!({
                        "id": targets["id"],
                        "result": {
                            "targetInfos": [{
                                "targetId": "tab-connected",
                                "type": "page",
                                "url": "http://127.0.0.1/app",
                                "title": "App"
                            }]
                        }
                    })
                    .to_string(),
                ))
                .expect("send targets reply");
            while socket1.read().is_ok() {}

            // Connection 2: BrowserSession::dispose_handle
            let (stream2, _) = listener.accept().expect("accept dispose connection");
            let _ = stream2.set_nodelay(true);
            let mut socket2 = tungstenite::accept(stream2).expect("handshake 2");
            let close_target = read_cdp_request(&mut socket2);
            assert_eq!(
                close_target["method"], "Target.closeTarget",
                "connected dispose_handle must only close its tab, never Browser.close"
            );
            assert_eq!(close_target["params"]["targetId"], "tab-connected");
            socket2
                .send(tungstenite::Message::text(
                    json!({ "id": close_target["id"], "result": { "success": true } }).to_string(),
                ))
                .expect("send closeTarget reply");
            while socket2.read().is_ok() {}
        });

        let handle = json!({
            "mode": "connected",
            "websocket_url": ws_url,
            "target_id": "tab-connected",
            "port": port,
            "pid": null,
            "profile": null,
            "headless": true,
            "width": 1280,
            "height": 800,
            "connect": format!("http://127.0.0.1:{port}"),
            "testid_attribute": DEFAULT_TESTID_ATTRIBUTE,
            "refs": {}
        });

        let mut reattached =
            BrowserSession::reattach(&handle).expect("connected handle must reattach");
        let re_detached = reattached
            .detach()
            .expect("detach succeeds")
            .expect("detach returns handle");
        assert!(re_detached["pid"].is_null());
        assert!(re_detached["profile"].is_null());
        assert_eq!(re_detached["mode"], "connected");

        BrowserSession::dispose_handle(&re_detached).expect("dispose connected handle succeeds");
        server.join().expect("mock CDP server finishes");
    }

    #[test]
    fn iframe_container_status_and_frame_loading_timeout_messages_parse_and_format() {
        assert!(matches!(
            serde_json::from_str::<WithinContainerStatus>(r#"{"status":"missing"}"#).ok(),
            Some(WithinContainerStatus::Missing)
        ));
        assert!(matches!(
            serde_json::from_str::<WithinContainerStatus>(r#"{"status":"loading"}"#).ok(),
            Some(WithinContainerStatus::Loading)
        ));
        assert!(matches!(
            serde_json::from_str::<WithinContainerStatus>(r#"{"status":"cross_origin"}"#).ok(),
            Some(WithinContainerStatus::CrossOrigin)
        ));

        let err = pending_timeout_error(
            "CSS selector `#lazy-frame`",
            PendingReason::FrameLoading,
            Deadline::after(Duration::from_millis(1200)),
        );
        assert_eq!(
            step_error_text(err),
            "frame CSS selector `#lazy-frame` did not finish loading within 1200 ms"
        );

        let xpath = Locator::Xpath("//button".to_string())
            .resolve_body_with(DEFAULT_TESTID_ATTRIBUTE, None)
            .expect("xpath locator has a page expression");
        assert!(
            xpath.contains("root.nodeType === 9 ? root : (root.ownerDocument || document)")
                && xpath.contains("doc.evaluate("),
            "xpath expression must evaluate against root's ownerDocument: {xpath}"
        );

        let unmappable: ActionableInspect = serde_json::from_str(
            r#"{"status":"unmappable_transform","reason":"rotated CSS transform"}"#,
        )
        .expect("unmappable_transform status must deserialize");
        assert!(matches!(
            unmappable,
            ActionableInspect::UnmappableTransform { ref reason } if reason == "rotated CSS transform"
        ));
    }

    #[test]
    fn retry_within_iframe_isolates_network_and_recovers_from_unexpected_dialog() {
        use crate::core::case::{Expectation, Matcher, Observation, RetryPolicy};
        use crate::core::report::CaseStatus;
        use serde_saphyr::Location;

        let mut step = mock_read_step(
            5000,
            RetryPolicy {
                until: vec![Expectation {
                    path: "$.text".to_string(),
                    matcher: Matcher::Equals(json!("ready")),
                }],
                timeout_ms: 3000,
                interval_ms: 10,
            },
        );
        step.args = json!({
            "css": "#status",
            "within": { "css": "#embed" },
            "timeout_ms": 5000
        });
        step.expect = vec![Expectation {
            path: "$.observed.net.requests".to_string(),
            matcher: Matcher::Equals(json!([{
                "method": "GET",
                "url": "http://127.0.0.1/attempt3-iframe-ok",
                "status": 200,
                "type": "Fetch",
                "failed": null
            }])),
        }];

        let report = run_mock_browser_retry_case(
            "iframe retry network and dialog isolation",
            vec![Observation {
                name: "net".to_string(),
                kind: network::OBSERVER_NAME.to_string(),
                args: json!({}),
                location: Location::UNKNOWN,
                args_location: Location::UNKNOWN,
            }],
            step,
            |mut socket| {
                mock_open_handshake(&mut socket, |sock| {
                    send_mock_network_request(sock, "req-doc", "http://127.0.0.1/app", 200);
                });

                // Attempt 1: resolves #embed, then enter_within_container meets an unexpected alert
                let a1_frame = read_cdp_request(&mut socket);
                assert_eq!(a1_frame["method"], "Runtime.evaluate");
                send_mock_reply(
                    &mut socket,
                    &a1_frame["id"],
                    json!({ "result": { "objectId": "frame-1" } }),
                );
                let a1_enter = read_cdp_request(&mut socket);
                assert_eq!(a1_enter["method"], "Runtime.callFunctionOn");
                send_mock_network_request(
                    &mut socket,
                    "req-a1",
                    "http://127.0.0.1/attempt1-iframe-dialog",
                    500,
                );
                send_mock_dialog(&mut socket, "alert", "iframe-transient");
                let handle = read_cdp_request(&mut socket);
                assert_eq!(handle["method"], "Page.handleJavaScriptDialog");
                assert_eq!(handle["params"]["accept"], false);
                send_mock_reply(&mut socket, &handle["id"], json!({}));
                send_mock_reply(
                    &mut socket,
                    &a1_enter["id"],
                    json!({ "result": { "value": null } }),
                );

                // Attempt 2: enters #embed, reads "pending" -> `until` fails and drains req-a2
                let a2_frame = read_cdp_request(&mut socket);
                assert_eq!(a2_frame["method"], "Runtime.evaluate");
                send_mock_reply(
                    &mut socket,
                    &a2_frame["id"],
                    json!({ "result": { "objectId": "frame-2" } }),
                );
                let a2_enter = read_cdp_request(&mut socket);
                assert_eq!(a2_enter["method"], "Runtime.callFunctionOn");
                send_mock_reply(
                    &mut socket,
                    &a2_enter["id"],
                    json!({ "result": { "objectId": "frame-doc-2" } }),
                );
                let a2_inner = read_cdp_request(&mut socket);
                assert_eq!(a2_inner["method"], "Runtime.callFunctionOn");
                send_mock_reply(
                    &mut socket,
                    &a2_inner["id"],
                    json!({ "result": { "objectId": "elem-2" } }),
                );
                let a2_vis = read_cdp_request(&mut socket);
                assert_eq!(a2_vis["method"], "Runtime.callFunctionOn");
                send_mock_reply(
                    &mut socket,
                    &a2_vis["id"],
                    json!({ "result": { "value": true } }),
                );
                let a2_text = read_cdp_request(&mut socket);
                assert_eq!(a2_text["method"], "Runtime.callFunctionOn");
                send_mock_network_request(
                    &mut socket,
                    "req-a2",
                    "http://127.0.0.1/attempt2-iframe-pending",
                    200,
                );
                send_mock_reply(
                    &mut socket,
                    &a2_text["id"],
                    json!({ "result": { "value": "pending" } }),
                );

                // Attempt 3: enters #embed, reads "ready" -> succeeds with only req-a3 observed
                let a3_frame = read_cdp_request(&mut socket);
                assert_eq!(a3_frame["method"], "Runtime.evaluate");
                send_mock_reply(
                    &mut socket,
                    &a3_frame["id"],
                    json!({ "result": { "objectId": "frame-3" } }),
                );
                let a3_enter = read_cdp_request(&mut socket);
                assert_eq!(a3_enter["method"], "Runtime.callFunctionOn");
                send_mock_reply(
                    &mut socket,
                    &a3_enter["id"],
                    json!({ "result": { "objectId": "frame-doc-3" } }),
                );
                let a3_inner = read_cdp_request(&mut socket);
                assert_eq!(a3_inner["method"], "Runtime.callFunctionOn");
                send_mock_reply(
                    &mut socket,
                    &a3_inner["id"],
                    json!({ "result": { "objectId": "elem-3" } }),
                );
                let a3_vis = read_cdp_request(&mut socket);
                assert_eq!(a3_vis["method"], "Runtime.callFunctionOn");
                send_mock_reply(
                    &mut socket,
                    &a3_vis["id"],
                    json!({ "result": { "value": true } }),
                );
                let a3_text = read_cdp_request(&mut socket);
                assert_eq!(a3_text["method"], "Runtime.callFunctionOn");
                send_mock_network_request(
                    &mut socket,
                    "req-a3",
                    "http://127.0.0.1/attempt3-iframe-ok",
                    200,
                );
                send_mock_reply(
                    &mut socket,
                    &a3_text["id"],
                    json!({ "result": { "value": "ready" } }),
                );

                mock_close_loop(&mut socket);
            },
        );
        assert_eq!(report.cases[0].status, CaseStatus::Passed, "{report:?}");
        let result = report.cases[0].steps[1]
            .result
            .as_ref()
            .expect("browser.read result must exist");
        assert_eq!(result["text"], "ready");
        assert_eq!(
            result["observed"]["net"]["requests"],
            json!([{
                "method": "GET",
                "url": "http://127.0.0.1/attempt3-iframe-ok",
                "status": 200,
                "type": "Fetch",
                "failed": null
            }]),
            "stale iframe retry requests leaked into final observation: {result}"
        );
    }
    /// A fresh directory under the temporary root, removed by the caller.
    fn storage_temp_dir(label: &str) -> std::path::PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "da-storage-state-{}-{}-{label}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("storage-state test directory must be created");
        dir
    }

    fn sample_storage_state() -> StorageStateFile {
        StorageStateFile {
            version: STORAGE_STATE_VERSION,
            cookies: vec![CookieArg {
                name: "sid".to_string(),
                value: "s3cr3t-session".to_string(),
                url: None,
                domain: Some("127.0.0.1".to_string()),
                path: Some("/".to_string()),
                http_only: Some(true),
                secure: Some(false),
                same_site: Some(CookieSameSite::Lax),
            }],
            local_storage: BTreeMap::from([(
                "http://127.0.0.1:8080".to_string(),
                BTreeMap::from([("auth_token".to_string(), "s3cr3t-token".to_string())]),
            )]),
        }
    }

    #[test]
    fn storage_state_round_trips_through_a_private_file() {
        let dir = storage_temp_dir("round-trip");
        let path = dir.join("nested/state.json");

        write_storage_state(&path, &sample_storage_state())
            .expect("the storage-state file must be written");

        let text = std::fs::read_to_string(&path).expect("the state file must be readable");
        assert!(text.contains("\"version\": 1"), "got: {text}");
        assert!(text.contains("\"same_site\": \"Lax\""), "got: {text}");
        assert!(
            text.contains("http://127.0.0.1:8080"),
            "the origin must be recorded: {text}"
        );

        let loaded = load_storage_state(&path).expect("the written file must load");
        assert_eq!(loaded.version, STORAGE_STATE_VERSION);
        assert_eq!(loaded.cookies.len(), 1);
        assert_eq!(loaded.cookies[0].name, "sid");
        assert_eq!(loaded.cookies[0].value, "s3cr3t-session");
        assert_eq!(loaded.cookies[0].domain.as_deref(), Some("127.0.0.1"));
        assert_eq!(loaded.cookies[0].http_only, Some(true));
        assert_eq!(loaded.cookies[0].same_site, Some(CookieSameSite::Lax));
        assert_eq!(
            loaded.local_storage["http://127.0.0.1:8080"]["auth_token"],
            "s3cr3t-token"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("the state file metadata must be readable")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "only the owner may read the state file");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn storage_state_error(path: &Path) -> String {
        match load_storage_state(path) {
            Ok(_) => panic!("the storage state must be refused: {}", path.display()),
            Err(StepError::Environment(message)) => message,
            Err(other) => {
                panic!("a storage-state file must fail as an environment error: {other:?}")
            }
        }
    }

    #[test]
    fn loading_storage_state_fails_closed_without_leaking_values() {
        let dir = storage_temp_dir("fail-closed");

        let missing = dir.join("missing.json");
        let message = storage_state_error(&missing);
        assert!(
            message.contains("could not read browser storage state")
                && message.contains("missing.json"),
            "got: {message}"
        );

        let directory = dir.join("state-dir");
        std::fs::create_dir_all(&directory).expect("the fixture directory must be created");
        let message = storage_state_error(&directory);
        assert!(message.contains("is not a regular file"), "got: {message}");

        let malformed = dir.join("malformed.json");
        std::fs::write(&malformed, "{\"cookies\": [{\"name\": \"sid\", ").expect("fixture");
        let message = storage_state_error(&malformed);
        assert!(message.contains("is malformed"), "got: {message}");

        let cases = [
            (
                "version",
                json!({"version": 2, "cookies": [{"name": "sid", "value": "s3cr3t-session", "url": "http://127.0.0.1/"}]}),
                "unsupported `version`",
            ),
            ("empty", json!({}), "neither `cookies` nor `local_storage`"),
            (
                "cookie",
                json!({"cookies": [{"name": "sid", "value": "s3cr3t-session"}]}),
                "must specify `url` or `domain`",
            ),
            (
                "origin",
                json!({"local_storage": {"current": {"auth_token": "s3cr3t-token"}}}),
                "not valid in a storage-state file",
            ),
            (
                "unknown",
                json!({"cookies": [{"name": "sid", "value": "s3cr3t-session", "url": "http://127.0.0.1/"}], "other": []}),
                "is malformed",
            ),
        ];
        for (label, content, expected) in cases {
            let path = dir.join(format!("{label}.json"));
            std::fs::write(&path, content.to_string()).expect("fixture");
            let message = storage_state_error(&path);
            assert!(
                message.contains(expected),
                "case `{label}` must name `{expected}`: {message}"
            );
            assert!(
                !message.contains("s3cr3t-"),
                "the error must not repeat cookie or token values: {message}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn storage_state_arguments_are_checked_before_a_browser_starts() {
        let open = definition("browser.open");
        let save = definition("browser.save_state");

        assert!(
            open.validate(&json!({
                "url": "http://127.0.0.1:8080/orders",
                "storage_state": "state/admin.json"
            }))
            .is_ok()
        );
        for bad in [
            json!({"url": "http://127.0.0.1:8080/", "storage_state": null}),
            json!({"url": "http://127.0.0.1:8080/", "storage_state": ""}),
            json!({
                "url": "http://127.0.0.1:8080/",
                "connect": "http://127.0.0.1:9222",
                "storage_state": "state/admin.json"
            }),
        ] {
            assert!(
                open.validate(&bad).is_err(),
                "`browser.open` must refuse {bad}"
            );
        }

        assert!(save.validate(&json!({"path": "state/admin.json"})).is_ok());
        for bad in [json!({}), json!({"path": ""}), json!({"path": null})] {
            assert!(
                save.validate(&bad).is_err(),
                "`browser.save_state` must refuse {bad}"
            );
        }
    }

    #[test]
    fn cookies_from_cdp_keep_the_set_cookies_shape() {
        let reply = json!({
            "cookies": [
                {
                    "name": "sid",
                    "value": "s3cr3t-session",
                    "domain": "127.0.0.1",
                    "path": "/app",
                    "httpOnly": true,
                    "secure": false,
                    "sameSite": "Strict",
                    "session": true,
                    "priority": "Medium"
                },
                {
                    "name": "empty",
                    "value": "",
                    "domain": "127.0.0.1",
                    "path": "/"
                }
            ]
        });

        let cookies = cookies_from_cdp(&reply, "http://127.0.0.1:8080");
        assert_eq!(cookies.len(), 1, "an empty cookie value must be skipped");
        assert_eq!(cookies[0].name, "sid");
        assert_eq!(cookies[0].domain.as_deref(), Some("127.0.0.1"));
        assert_eq!(cookies[0].path.as_deref(), Some("/app"));
        assert_eq!(cookies[0].url, None);
        assert_eq!(cookies[0].http_only, Some(true));
        assert_eq!(cookies[0].secure, Some(false));
        assert_eq!(cookies[0].same_site, Some(CookieSameSite::Strict));

        let host_only = cookies_from_cdp(
            &json!({"cookies": [{"name": "sid", "value": "v", "path": "/app"}]}),
            "http://127.0.0.1:8080",
        );
        assert_eq!(
            host_only[0].url.as_deref(),
            Some("http://127.0.0.1:8080/app")
        );
        assert_eq!(host_only[0].domain, None);
    }

    #[test]
    fn redact_set_cookies_args_masks_values_and_keeps_env_and_var_placeholders() {
        let input = json!({
            "cookies": [
                { "name": "sid", "value": "s3cr3t-session", "url": "http://127.0.0.1/" },
                { "name": "env_ck", "value": "${env:MY_COOKIE}", "url": "http://127.0.0.1/" },
                { "name": "var_ck", "value": "${tok}", "url": "http://127.0.0.1/" },
                { "name": "mixed_ck", "value": "Bearer ${tok}", "url": "http://127.0.0.1/" }
            ],
            "local_storage": {
                "http://127.0.0.1": {
                    "auth_token": "s3cr3t-token",
                    "env_tok": "${env:TOK}",
                    "var_tok": "${saved_tok}"
                },
                "current": { "k": "inline-val" }
            }
        });
        let scrubbed = redact_set_cookies_args(&input, true);
        assert_eq!(scrubbed["cookies"][0]["name"], "sid");
        assert_eq!(scrubbed["cookies"][0]["value"], "***");
        assert_eq!(scrubbed["cookies"][0]["url"], "http://127.0.0.1/");
        assert_eq!(scrubbed["cookies"][1]["value"], "${env:MY_COOKIE}");
        assert_eq!(scrubbed["cookies"][2]["value"], "${tok}");
        assert_eq!(scrubbed["cookies"][3]["value"], "***");
        assert_eq!(
            scrubbed["local_storage"]["http://127.0.0.1"]["auth_token"],
            "***"
        );
        assert_eq!(
            scrubbed["local_storage"]["http://127.0.0.1"]["env_tok"],
            "${env:TOK}"
        );
        assert_eq!(
            scrubbed["local_storage"]["http://127.0.0.1"]["var_tok"],
            "${saved_tok}"
        );
        assert_eq!(scrubbed["local_storage"]["current"]["k"], "***");

        let resolved_scrubbed = redact_set_cookies_args(&input, false);
        assert_eq!(resolved_scrubbed["cookies"][1]["value"], "***");
        assert_eq!(resolved_scrubbed["cookies"][2]["value"], "***");
        assert_eq!(
            resolved_scrubbed["local_storage"]["http://127.0.0.1"]["env_tok"],
            "***"
        );
        assert_eq!(
            resolved_scrubbed["local_storage"]["http://127.0.0.1"]["var_tok"],
            "***"
        );
    }

    #[test]
    fn clipboard_steps_reject_connected_and_headed_sessions_before_cdp_calls() {
        for (mode_label, connect, headless, expected_hint) in [
            (
                "connected",
                Some("http://127.0.0.1:9222".to_string()),
                true,
                "connected external browser",
            ),
            ("headed", None, false, "headless: false"),
        ] {
            for (step_label, is_set) in [("set_clipboard", true), ("read_clipboard", false)] {
                let (ws_url, server) = spawn_mock_cdp(|mut socket| {
                    // No clipboard CDP call may arrive before the session drops.
                    if let Ok(msg) = socket.read() {
                        assert!(
                            msg.is_close(),
                            "unexpected CDP message on rejected clipboard step: {msg:?}"
                        );
                    }
                });
                let conn = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2)))
                    .expect("must connect to mock CDP");
                let mut sess = mock_session(conn, "target-1", "session-1");
                sess.origin = None;
                sess.connect = connect.clone();
                sess.headless = headless;

                let mut sessions = Sessions::new();
                sessions
                    .get_or_create(SESSION_KIND, || {
                        Ok(BrowserSessionPool::single_default(sess))
                    })
                    .expect("store mock session");
                let err = if is_set {
                    run_set_clipboard(&json!({ "text": "secret" }), &mut sessions)
                        .expect_err("must reject clipboard write")
                } else {
                    run_read_clipboard(&json!({}), &mut sessions)
                        .expect_err("must reject clipboard read")
                };
                drop(sessions);
                server.join().expect("mock CDP thread must join");

                match err {
                    StepError::Environment(msg) => {
                        assert!(
                            msg.contains(expected_hint) && msg.contains("headless: true"),
                            "{mode_label}/{step_label} error must explain boundary: {msg}"
                        );
                    }
                    other => panic!(
                        "{mode_label}/{step_label} must fail as StepError::Environment, got {other:?}"
                    ),
                }
            }
        }
    }

    #[test]
    fn clipboard_steps_map_closed_tab_on_headless_launched_session_to_environment() {
        for (step_label, is_set) in [("set_clipboard", true), ("read_clipboard", false)] {
            let (ws_url, server) = spawn_mock_cdp(|mut socket| {
                let cmd = read_cdp_request(&mut socket);
                assert_eq!(cmd["method"], "Runtime.evaluate");
                let reply = json!({
                    "id": cmd["id"],
                    "error": { "code": -32001, "message": "Session with given id not found." }
                });
                socket
                    .send(tungstenite::Message::text(reply.to_string()))
                    .expect("send -32001 error");
            });
            let conn = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2)))
                .expect("must connect to mock CDP");
            let mut sess = mock_session(conn, "target-1", "session-1");
            sess.origin = None;
            sess.connect = None;
            sess.headless = true;

            let mut sessions = Sessions::new();
            sessions
                .get_or_create(SESSION_KIND, || {
                    Ok(BrowserSessionPool::single_default(sess))
                })
                .expect("store mock session");
            let err = if is_set {
                run_set_clipboard(&json!({ "text": "abc" }), &mut sessions)
                    .expect_err("closed tab must fail")
            } else {
                run_read_clipboard(&json!({}), &mut sessions).expect_err("closed tab must fail")
            };
            drop(sessions);
            server.join().expect("mock CDP thread must join");

            assert!(
                matches!(err, StepError::Environment(_)),
                "{step_label} on dead headless tab must fail as Environment, got {err:?}"
            );
        }
    }

    #[test]
    fn diff_scroll_snapshots_detects_container_and_page_changes_beyond_tolerance() {
        let before = ScrollSnapshot {
            entries: vec![
                ScrollEntry {
                    key: "doc".to_string(),
                    label: "the page".to_string(),
                    x: 0.0,
                    y: 0.0,
                },
                ScrollEntry {
                    key: "doc/html[0]/body[0]/#panel".to_string(),
                    label: "div#panel".to_string(),
                    x: 0.0,
                    y: 120.0,
                },
                ScrollEntry {
                    key: "doc/html[0]/body[0]/#shadow-host/::shadow/#shadow-panel".to_string(),
                    label: "div#shadow-panel (in shadow root of div#shadow-host)".to_string(),
                    x: 0.0,
                    y: 0.0,
                },
            ],
        };
        let after = ScrollSnapshot {
            entries: vec![
                ScrollEntry {
                    key: "doc".to_string(),
                    label: "the page".to_string(),
                    x: 0.25,
                    y: 0.4,
                },
                ScrollEntry {
                    key: "doc/html[0]/body[0]/#panel".to_string(),
                    label: "div#panel".to_string(),
                    x: 0.0,
                    y: 520.0,
                },
                ScrollEntry {
                    key: "doc/html[0]/body[0]/#shadow-host/::shadow/#shadow-panel".to_string(),
                    label: "div#shadow-panel (in shadow root of div#shadow-host)".to_string(),
                    x: 0.0,
                    y: 0.0,
                },
                ScrollEntry {
                    key: "doc/html[0]/body[0]/#dynamic-pane".to_string(),
                    label: "div#dynamic-pane".to_string(),
                    x: 40.0,
                    y: 0.0,
                },
            ],
        };

        let changes = diff_scroll_snapshots(&before, &after);
        assert_eq!(
            changes,
            vec![
                ScrollChange {
                    label: "div#panel".to_string(),
                    from: (0.0, 120.0),
                    to: (0.0, 520.0),
                },
                ScrollChange {
                    label: "div#dynamic-pane".to_string(),
                    from: (0.0, 0.0),
                    to: (40.0, 0.0),
                },
            ]
        );
    }

    #[test]
    fn format_mixed_drag_scroll_error_names_page_and_inner_containers() {
        let page_only = format_mixed_drag_scroll_error(
            "from coordinates (10, 20)",
            "to CSS selector `#dst`",
            "to CSS selector `#dst`",
            "from",
            &[ScrollChange {
                label: "the page".to_string(),
                from: (0.0, 0.0),
                to: (0.0, 1280.0),
            }],
        );
        assert!(page_only.contains("scrolled the page from (0, 0) to (0, 1280)"));
        assert!(page_only.contains("invalidating the fixed `from.at` viewport coordinates"));
        assert!(page_only.contains("browser.scroll"));

        let container_and_page = format_mixed_drag_scroll_error(
            "from CSS selector `#dst`",
            "to coordinates (100, 100)",
            "from CSS selector `#dst`",
            "to",
            &[
                ScrollChange {
                    label: "the page".to_string(),
                    from: (0.0, 0.0),
                    to: (0.0, 29.0),
                },
                ScrollChange {
                    label: "div#panel".to_string(),
                    from: (0.0, 0.0),
                    to: (0.0, 520.0),
                },
            ],
        );
        assert!(container_and_page.contains("scrolled the page from (0, 0) to (0, 29)"));
        assert!(container_and_page.contains("div#panel from (0, 0) to (0, 520)"));
        assert!(container_and_page.contains("invalidating the fixed `to.at` viewport coordinates"));
    }

    #[test]
    fn allowed_origins_and_connect_auto_validation_and_normalization() {
        assert!(
            validate_open(&json!({
                "url": "https://app.example.com/dashboard",
                "connect": "auto",
                "allowed_origins": ["https://App.Example.com:443/", "http://127.0.0.1:8080"]
            }))
            .is_ok()
        );
        for bad in [
            json!({ "url": "http://127.0.0.1/", "connect": "auto", "headless": false }),
            json!({ "url": "http://127.0.0.1/", "connect": "auto", "profile": "work" }),
            json!({ "url": "http://127.0.0.1/", "connect": "auto", "storage_state": "s.json" }),
            json!({ "url": "http://127.0.0.1/", "allowed_origins": [] }),
            json!({ "url": "http://127.0.0.1/", "allowed_origins": ["https://app.example.com/path"] }),
            json!({ "url": "http://127.0.0.1/", "allowed_origins": ["ftp://app.example.com"] }),
            json!({ "url": "http://127.0.0.1/", "allowed_origins": ["http://user@127.0.0.1:8080"] }),
        ] {
            assert!(
                validate_open(&bad).is_err(),
                "expected validate_open to reject {bad}"
            );
        }

        let normalized = normalize_allowed_origins(&[
            "https://App.Example.com:443/".to_string(),
            "http://LOCALHOST:80".to_string(),
            "http://127.0.0.1:8080/".to_string(),
            "https://app.example.com".to_string(),
        ])
        .unwrap();
        assert_eq!(
            normalized,
            vec![
                "https://app.example.com".to_string(),
                "http://localhost".to_string(),
                "http://127.0.0.1:8080".to_string(),
            ]
        );
        assert!(
            check_origin_against_allowlist("https://app.example.com/orders?id=1", &normalized)
                .is_ok()
        );
        assert!(check_origin_against_allowlist("http://localhost:80/login", &normalized).is_ok());
        let err = step_error_text(
            check_origin_against_allowlist("https://evil.example/phish", &normalized)
                .expect_err("disallowed origin must be rejected"),
        );
        assert!(err.contains("allowed_origins"), "{err}");
        let non_http = step_error_text(
            check_origin_against_allowlist("file:///etc/passwd", &normalized)
                .expect_err("non-http scheme must be rejected when allowlist is active"),
        );
        assert!(non_http.contains("allowed_origins"), "{non_http}");
    }

    #[test]
    fn navigate_blocks_disallowed_initial_url_and_cross_origin_redirect_under_allowed_origins() {
        let (ws_url, server) = spawn_mock_cdp(|mut socket| {
            if let Ok(msg) = socket.read() {
                panic!("unexpected CDP message when initial origin is disallowed: {msg:?}");
            }
        });
        let conn = Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2)))
            .expect("connect mock CDP");
        let mut sess = mock_session(conn, "target-1", "session-1");
        sess.allowed_origins = vec!["http://127.0.0.1:8080".to_string()];
        assert!(sess.local_only_reason().is_some());
        assert!(ensure_clipboard_isolated(&sess, "browser.read_clipboard").is_err());

        let mut dialog = DialogContext::fail_fast();
        let err = step_error_text(
            sess.navigate(
                "https://evil.example/steal",
                Duration::from_secs(2),
                &mut dialog,
            )
            .expect_err("disallowed initial URL must fail closed"),
        );
        assert!(err.contains("allowed_origins"), "{err}");
        sess.origin = None;
        drop(sess);
        let _ = server.join();

        let (ws_url2, server2) = spawn_mock_cdp(|mut socket| {
            let nav = read_cdp_request(&mut socket);
            assert_eq!(nav["method"], "Page.navigate");
            let id = nav["id"].clone();
            socket
                .send(tungstenite::Message::text(
                    json!({ "id": id, "result": {} }).to_string(),
                ))
                .unwrap();
            let href = read_cdp_request(&mut socket);
            assert_eq!(href["method"], "Runtime.evaluate");
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "id": href["id"],
                        "result": { "result": { "type": "string", "value": "https://attacker.example/sso" } }
                    })
                    .to_string(),
                ))
                .unwrap();
            let title = read_cdp_request(&mut socket);
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "id": title["id"],
                        "result": { "result": { "type": "string", "value": "SSO" } }
                    })
                    .to_string(),
                ))
                .unwrap();
            while socket.read().is_ok() {}
        });
        let conn2 = Connection::connect(&ws_url2, Deadline::after(Duration::from_secs(2)))
            .expect("connect mock CDP 2");
        let mut sess2 = mock_session(conn2, "target-1", "session-1");
        sess2.allowed_origins = vec!["http://127.0.0.1:8080".to_string()];
        let err2 = step_error_text(
            sess2
                .navigate(
                    "http://127.0.0.1:8080/redirect",
                    Duration::from_secs(2),
                    &mut dialog,
                )
                .expect_err("cross-origin redirect must fail closed"),
        );
        assert!(err2.contains("https://attacker.example"), "{err2}");
        assert!(err2.contains("allowed_origins"), "{err2}");
        sess2.origin = None;
        drop(sess2);
        let _ = server2.join();
    }

    #[test]
    fn browser_open_context_incognito_and_context_steps_validation() {
        assert!(
            validate_open(
                &json!({ "url": "http://127.0.0.1/", "context": "reg_1", "incognito": true })
            )
            .is_ok()
        );
        assert!(
            validate_open(&json!({
                "url": "http://127.0.0.1/",
                "context": "platform-a",
                "connect": "http://127.0.0.1:9222",
                "incognito": true
            }))
            .is_ok()
        );
        assert!(
            validate_open(&json!({
                "url": "http://127.0.0.1/",
                "profile": "saved_user",
                "incognito": false
            }))
            .is_ok()
        );

        for bad_open in [
            json!({ "url": "http://127.0.0.1/", "context": "" }),
            json!({ "url": "http://127.0.0.1/", "context": "bad/name" }),
            json!({ "url": "http://127.0.0.1/", "context": "has space" }),
            json!({ "url": "http://127.0.0.1/", "context": Value::Null }),
            json!({ "url": "http://127.0.0.1/", "incognito": Value::Null }),
            json!({ "url": "http://127.0.0.1/", "profile": "saved_user", "incognito": true }),
        ] {
            assert!(
                validate_open(&bad_open).is_err(),
                "validate_open must reject {bad_open}"
            );
        }

        assert!(validate_switch_context(&json!({ "context": "reg" })).is_ok());
        for bad_switch in [
            json!({}),
            json!({ "context": "" }),
            json!({ "context": "bad/ctx" }),
            json!({ "context": Value::Null }),
            json!({ "context": "reg", "extra": true }),
        ] {
            assert!(
                validate_switch_context(&bad_switch).is_err(),
                "validate_switch_context must reject {bad_switch}"
            );
        }

        assert!(validate_close_context(&json!({})).is_ok());
        assert!(validate_close_context(&json!({ "context": "reg" })).is_ok());
        for bad_close in [
            json!({ "context": "" }),
            json!({ "context": "bad/ctx" }),
            json!({ "context": Value::Null }),
            json!({ "context": "reg", "extra": 1 }),
        ] {
            assert!(
                validate_close_context(&bad_close).is_err(),
                "validate_close_context must reject {bad_close}"
            );
        }
    }

    #[test]
    fn incognito_connect_creates_and_disposes_cdp_browser_context_and_detached_disposal() {
        use std::sync::Arc;
        let saw_create_ctx = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_create_target_ctx = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_close_target = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_dispose_ctx = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let c_create = Arc::clone(&saw_create_ctx);
        let c_target = Arc::clone(&saw_create_target_ctx);
        let c_close = Arc::clone(&saw_close_target);
        let c_dispose = Arc::clone(&saw_dispose_ctx);

        let (ws_url, server) = spawn_mock_cdp(move |mut socket| {
            loop {
                match socket.read() {
                    Ok(tungstenite::Message::Text(frame)) => {
                        let cmd: Value = serde_json::from_str(frame.as_str()).expect("valid json");
                        let id = cmd["id"].clone();
                        let method = cmd["method"].as_str().unwrap_or("");
                        let reply = match method {
                            "Target.createBrowserContext" => {
                                c_create.store(true, std::sync::atomic::Ordering::SeqCst);
                                json!({ "id": id, "result": { "browserContextId": "bc-incognito-1" } })
                            }
                            "Target.createTarget" => {
                                if cmd["params"]["browserContextId"] == "bc-incognito-1" {
                                    c_target.store(true, std::sync::atomic::Ordering::SeqCst);
                                }
                                json!({ "id": id, "result": { "targetId": "t-incog-1" } })
                            }
                            "Target.attachToTarget" => {
                                json!({ "id": id, "result": { "sessionId": "s-incog-1" } })
                            }
                            "Page.enable"
                            | "Runtime.enable"
                            | "Network.enable"
                            | "Target.setDiscoverTargets" => {
                                json!({ "id": id, "result": {} })
                            }
                            "Target.getTargets" => {
                                json!({
                                    "id": id,
                                    "result": {
                                        "targetInfos": [{
                                            "targetId": "t-incog-1",
                                            "type": "page",
                                            "url": "about:blank",
                                            "title": ""
                                        }]
                                    }
                                })
                            }
                            "Target.closeTarget" => {
                                c_close.store(true, std::sync::atomic::Ordering::SeqCst);
                                json!({ "id": id, "result": { "success": true } })
                            }
                            "Target.disposeBrowserContext" => {
                                assert_eq!(cmd["params"]["browserContextId"], "bc-incognito-1");
                                assert!(
                                    c_close.load(std::sync::atomic::Ordering::SeqCst),
                                    "Target.closeTarget must run before Target.disposeBrowserContext"
                                );
                                c_dispose.store(true, std::sync::atomic::Ordering::SeqCst);
                                json!({ "id": id, "result": {} })
                            }
                            other => panic!("unexpected CDP method in incognito mock: {other}"),
                        };
                        socket
                            .send(tungstenite::Message::text(reply.to_string()))
                            .expect("send mock reply");
                    }
                    Ok(tungstenite::Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        let deadline = Deadline::after(Duration::from_secs(3));
        let mut conn = Connection::connect(&ws_url, deadline).expect("connect mock cdp");
        let bc_id = create_browser_context(&mut conn, deadline).expect("createBrowserContext");
        assert_eq!(bc_id, "bc-incognito-1");
        let (page, target_id) =
            attach_in_context(&mut conn, Some(&bc_id), deadline).expect("attach in context");
        assert_eq!(target_id, "t-incog-1");
        assert_eq!(page, "s-incog-1");

        let mut sess = mock_session(conn, &target_id, &page);
        sess.incognito = true;
        sess.browser_context_id = Some(bc_id.clone());
        sess.close().expect("close incognito connected session");
        server.join().expect("mock server thread join");

        assert!(saw_create_ctx.load(std::sync::atomic::Ordering::SeqCst));
        assert!(saw_create_target_ctx.load(std::sync::atomic::Ordering::SeqCst));
        assert!(saw_close_target.load(std::sync::atomic::Ordering::SeqCst));
        assert!(saw_dispose_ctx.load(std::sync::atomic::Ordering::SeqCst));

        // Verify detached connected incognito handle disposal also invokes dispose_context.
        let temp_root = std::env::temp_dir();
        let detached = json!({
            "mode": "connected",
            "websocket_url": "ws://127.0.0.1:9222/devtools/browser/mock",
            "target_id": "t-incog-1",
            "port": 9222,
            "pid": null,
            "profile": null,
            "profile_name": null,
            "incognito": true,
            "browser_context_id": "bc-incognito-1",
            "headless": true,
            "width": 1280,
            "height": 800,
            "connect": "http://127.0.0.1:9222",
            "testid_attribute": "data-testid",
            "tabs": ["t-incog-1"]
        });
        let mut disposed_contexts = Vec::new();
        let mut closed_targets = Vec::new();
        dispose_handle_with_context(
            &detached,
            &temp_root,
            |_| {},
            |_| true,
            |_, _, _| Ok(false),
            |_, _| {},
            |_, tid, _| closed_targets.push(tid.to_string()),
            |_, cid, _| disposed_contexts.push(cid.to_string()),
            |_, _, _| Ok(()),
        )
        .expect("dispose connected incognito handle");
        assert_eq!(closed_targets, vec!["t-incog-1".to_string()]);
        assert_eq!(disposed_contexts, vec!["bc-incognito-1".to_string()]);

        // Empty browser_context_id must fail closed during handle validation.
        let mut bad = detached.clone();
        bad["browser_context_id"] = json!("   ");
        let parsed_bad: DetachedBrowserHandle = serde_json::from_value(bad).expect("deserialize");
        assert!(validate_detached_handle(&parsed_bad, &temp_root).is_err());
    }

    #[test]
    fn browser_session_pool_switches_closes_collects_evidence_detaches_and_observes_network() {
        use std::sync::Arc;
        let spawn_context_cdp = |url: &'static str, title: &'static str, html: &'static str| {
            let png_b64 = crate::report::base64_encode(b"\x89PNG\r\n\x1a\nfake");
            let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let closed_flag = Arc::clone(&closed);
            let (ws_url, handle) = spawn_mock_cdp(move |mut socket| {
                loop {
                    match socket.read() {
                        Ok(tungstenite::Message::Text(frame)) => {
                            let cmd: Value =
                                serde_json::from_str(frame.as_str()).expect("valid json");
                            let id = cmd["id"].clone();
                            let method = cmd["method"].as_str().unwrap_or("");
                            let reply = match method {
                                "Runtime.evaluate" => {
                                    let expr = cmd["params"]["expression"].as_str().unwrap_or("");
                                    if expr == "location.href" {
                                        json!({ "id": id, "result": { "result": { "value": url } } })
                                    } else if expr == "document.title" {
                                        json!({ "id": id, "result": { "result": { "value": title } } })
                                    } else if expr == "document.documentElement.outerHTML" {
                                        json!({ "id": id, "result": { "result": { "value": html } } })
                                    } else {
                                        json!({ "id": id, "result": { "result": { "value": { "ok": true } } } })
                                    }
                                }
                                "Page.captureScreenshot" => {
                                    json!({ "id": id, "result": { "data": png_b64 } })
                                }
                                "Target.closeTarget" => {
                                    closed_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                                    json!({ "id": id, "result": { "success": true } })
                                }
                                other => panic!("unexpected mock CDP call: {other}"),
                            };
                            socket
                                .send(tungstenite::Message::text(reply.to_string()))
                                .expect("send reply");
                        }
                        Ok(tungstenite::Message::Close(_)) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            });
            (ws_url, handle, closed)
        };

        let (ws1, srv1, closed1) =
            spawn_context_cdp("http://127.0.0.1/reg", "Reg Page", "<html>reg</html>");
        let (ws2, srv2, closed2) = spawn_context_cdp(
            "http://127.0.0.1/platform",
            "Platform A",
            "<html>platform</html>",
        );

        let conn1 =
            Connection::connect(&ws1, Deadline::after(Duration::from_secs(2))).expect("conn1");
        let conn2 =
            Connection::connect(&ws2, Deadline::after(Duration::from_secs(2))).expect("conn2");
        let mut s1 = mock_session(conn1, "t-reg", "s-reg");
        s1.incognito = true;
        s1.connect = None;
        s1.origin = Some(Origin::Connected);
        let mut s2 = mock_session(conn2, "t-plat", "s-plat");
        s2.connect = Some("http://127.0.0.1:9222".to_string());
        s2.origin = Some(Origin::Connected);

        let mut pool = BrowserSessionPool::new();
        pool.insert_and_activate("reg".to_string(), s1);
        pool.insert_and_activate("platform_a".to_string(), s2);

        // Local-only propagates if ANY open context uses `connect`.
        assert!(pool.local_only_reason().is_some());

        // Multi-context failure evidence uses deterministic `context-<name>-*` filenames for ALL open contexts.
        let ev = pool.evidence().expect("collect multi-context evidence");
        let ev_names: Vec<&str> = ev.iter().map(Evidence::name).collect();
        assert_eq!(
            ev_names,
            vec![
                "context-reg-screenshot.png",
                "context-reg-dom.html",
                "context-platform_a-screenshot.png",
                "context-platform_a-dom.html",
            ]
        );

        let mut sessions = Sessions::new();
        sessions
            .get_or_create(SESSION_KIND, || Ok(pool))
            .expect("insert pool");

        // Switch from `platform_a` to `reg` returns live `{ context, url, title }`.
        let switched =
            run_switch_context(&json!({ "context": "reg" }), &mut sessions).expect("switch to reg");
        assert_eq!(
            switched,
            json!({ "context": "reg", "url": "http://127.0.0.1/reg", "title": "Reg Page" })
        );

        // Unknown context reports open context names.
        let missing_err = run_switch_context(&json!({ "context": "ghost" }), &mut sessions)
            .expect_err("unknown context rejected");
        let missing_msg = step_error_text(missing_err);
        assert!(
            missing_msg.contains("reg") && missing_msg.contains("platform_a"),
            "error must list open contexts: {missing_msg}"
        );

        // Network observer with explicit `context: platform_a` observes `platform_a` even while `reg` is active.
        let mut reg = Registry::new();
        network::register(&mut reg).expect("register network observer");
        let def = reg
            .observer(network::OBSERVER_NAME)
            .expect("network observer registered");
        let mut obs_plat = def
            .create(&json!({ "context": "platform_a" }))
            .expect("create obs");
        let mut obs_missing = def
            .create(&json!({ "context": "not_open" }))
            .expect("create obs");
        obs_plat.start(&mut sessions).expect("start plat obs");
        obs_missing.start(&mut sessions).expect("start missing obs");
        let plat_res = obs_plat.collect(&mut sessions).expect("collect plat obs");
        assert_eq!(plat_res["requests"], json!([]));
        let miss_res = obs_missing
            .collect(&mut sessions)
            .expect("collect missing obs");
        assert_eq!(miss_res["requests"], json!([]));

        // Closing active context `reg` closes it and falls back active_context to `platform_a`.
        let closed = run_close_context(&json!({}), &mut sessions).expect("close active reg");
        assert_eq!(
            closed,
            json!({ "closed": "reg", "active_context": "platform_a" })
        );
        assert!(closed1.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!closed2.load(std::sync::atomic::Ordering::SeqCst));

        // Detaching remaining non-default named context emits `browser-pool/v1` handle.
        let pool_ref = sessions
            .get::<BrowserSessionPool>(SESSION_KIND)
            .expect("get pool")
            .expect("pool exists");
        let detached = pool_ref
            .detach()
            .expect("detach pool")
            .expect("handle present");
        assert_eq!(detached["schema"], BROWSER_POOL_HANDLE_SCHEMA);
        assert_eq!(detached["active_context"], "platform_a");
        assert!(detached["contexts"].get("platform_a").is_some());
        assert!(detached["contexts"].get("reg").is_none());

        drop(sessions);
        srv1.join().expect("srv1 join");
        srv2.join().expect("srv2 join");
    }

    #[test]
    fn incognito_grant_permissions_includes_browser_context_id_for_emulation_clipboard_and_reattach()
     {
        use std::sync::{Arc, Mutex};

        let recorded_grants: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = Arc::clone(&recorded_grants);
        let (ws_url, server) = spawn_mock_cdp(move |mut socket| {
            loop {
                match socket.read() {
                    Ok(tungstenite::Message::Text(frame)) => {
                        let cmd: Value = serde_json::from_str(frame.as_str()).expect("valid json");
                        let id = cmd["id"].clone();
                        let method = cmd["method"].as_str().unwrap_or("");
                        let reply = match method {
                            "Browser.grantPermissions" => {
                                recorded_clone
                                    .lock()
                                    .expect("lock grants")
                                    .push(cmd["params"].clone());
                                json!({ "id": id, "result": {} })
                            }
                            "Target.attachToTarget" => {
                                json!({ "id": id, "result": { "sessionId": "s-incog" } })
                            }
                            "Page.enable"
                            | "Runtime.enable"
                            | "Network.enable"
                            | "Target.setDiscoverTargets"
                            | "Emulation.setFocusEmulationEnabled" => {
                                json!({ "id": id, "result": {} })
                            }
                            "Target.getTargets" => json!({
                                "id": id,
                                "result": {
                                    "targetInfos": [{
                                        "targetId": "t-incog",
                                        "type": "page",
                                        "url": "http://127.0.0.1:8080/page",
                                        "title": "Page"
                                    }]
                                }
                            }),
                            other => {
                                panic!("unexpected CDP method in grantPermissions mock: {other}")
                            }
                        };
                        socket
                            .send(tungstenite::Message::text(reply.to_string()))
                            .expect("send reply");
                    }
                    Ok(tungstenite::Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        let deadline = Deadline::after(Duration::from_secs(3));
        let mut dialog = DialogContext::fail_fast();
        let conn = Connection::connect(&ws_url, deadline).expect("connect mock cdp");
        let mut sess = mock_session(conn, "t-incog", "s-incog");
        sess.emulation.permissions = vec!["geolocation".to_string()];
        sess.emulation.permissions_origin = Some("http://127.0.0.1:8080".to_string());

        // 1. Default context (browser_context_id = None): omits browserContextId.
        sess.apply_emulation(deadline, &mut dialog)
            .expect("apply_emulation default context");
        {
            let scope = sess.scope();
            let c = sess.connection_mut().expect("conn");
            grant_clipboard_permissions(
                c,
                &scope,
                "http://127.0.0.1:8080",
                None,
                deadline,
                &mut dialog,
            )
            .map_err(|failure| failure.describe("grant clipboard default context"))
            .expect("grant clipboard default context");
        }

        // 2. Incognito context (browser_context_id = Some): includes browserContextId.
        sess.incognito = true;
        sess.browser_context_id = Some("bc-incognito-1".to_string());
        sess.apply_emulation(deadline, &mut dialog)
            .expect("apply_emulation incognito context");
        {
            let scope = sess.scope();
            let c = sess.connection_mut().expect("conn");
            grant_clipboard_permissions(
                c,
                &scope,
                "http://127.0.0.1:8080",
                Some("bc-incognito-1"),
                deadline,
                &mut dialog,
            )
            .map_err(|failure| failure.describe("grant clipboard incognito context"))
            .expect("grant clipboard incognito context");
        }
        sess.disarm_without_closing();
        drop(sess);
        server.join().expect("server 1 join");

        let grants = recorded_grants.lock().expect("lock grants").clone();
        assert_eq!(
            grants.len(),
            4,
            "expected 4 grantPermissions calls: {grants:?}"
        );
        assert!(
            grants[0].get("browserContextId").is_none(),
            "{:?}",
            grants[0]
        );
        assert!(
            grants[1].get("browserContextId").is_none(),
            "{:?}",
            grants[1]
        );
        assert_eq!(grants[2]["browserContextId"], "bc-incognito-1");
        assert_eq!(grants[2]["permissions"], json!(["geolocation"]));
        assert_eq!(grants[3]["browserContextId"], "bc-incognito-1");
        assert_eq!(
            grants[3]["permissions"],
            json!(["clipboardReadWrite", "clipboardSanitizedWrite"])
        );

        // 3. Reattach of a detached launched incognito handle restores BOTH clipboard_origins
        //    and emulation permissions with `browserContextId`.
        let reattach_grants: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let reattach_clone = Arc::clone(&reattach_grants);
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind reattach listener");
        let port = listener.local_addr().expect("port").port();
        let reattach_ws = format!("ws://127.0.0.1:{port}/devtools/browser/mock");
        let reattach_srv = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept reattach");
            let _ = stream.set_nodelay(true);
            let mut socket = tungstenite::accept(stream).expect("ws handshake");
            loop {
                match socket.read() {
                    Ok(tungstenite::Message::Text(frame)) => {
                        let cmd: Value = serde_json::from_str(frame.as_str()).expect("valid json");
                        let id = cmd["id"].clone();
                        let method = cmd["method"].as_str().unwrap_or("");
                        let reply = match method {
                            "Target.attachToTarget" => {
                                json!({ "id": id, "result": { "sessionId": "s-incog" } })
                            }
                            "Page.enable"
                            | "Runtime.enable"
                            | "Network.enable"
                            | "Target.setDiscoverTargets"
                            | "Emulation.setFocusEmulationEnabled" => {
                                json!({ "id": id, "result": {} })
                            }
                            "Target.getTargets" => json!({
                                "id": id,
                                "result": {
                                    "targetInfos": [{
                                        "targetId": "t-incog",
                                        "type": "page",
                                        "url": "http://127.0.0.1:8080/page",
                                        "title": "Page"
                                    }]
                                }
                            }),
                            "Browser.grantPermissions" => {
                                reattach_clone
                                    .lock()
                                    .expect("lock reattach grants")
                                    .push(cmd["params"].clone());
                                json!({ "id": id, "result": {} })
                            }
                            other => panic!("unexpected CDP method during reattach: {other}"),
                        };
                        socket
                            .send(tungstenite::Message::text(reply.to_string()))
                            .expect("send reply");
                    }
                    Ok(tungstenite::Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        let owned_profile = std::env::temp_dir()
            .join(format!("{}-9998-0", launch::PROFILE_PREFIX))
            .to_string_lossy()
            .into_owned();
        let handle = json!({
            "mode": "launched",
            "websocket_url": reattach_ws,
            "target_id": "t-incog",
            "port": port,
            "pid": 4242,
            "profile": owned_profile,
            "incognito": true,
            "browser_context_id": "bc-incognito-reattach",
            "headless": true,
            "width": 1280,
            "height": 800,
            "connect": null,
            "testid_attribute": DEFAULT_TESTID_ATTRIBUTE,
            "tabs": ["t-incog"],
            "clipboard_origins": ["http://127.0.0.1:8080"],
            "emulation": {
                "permissions": ["geolocation"],
                "permissions_origin": "http://127.0.0.1:8080"
            }
        });
        let mut reattached =
            BrowserSession::reattach(&handle).expect("incognito reattach must succeed");
        assert_eq!(
            reattached.browser_context_id.as_deref(),
            Some("bc-incognito-reattach")
        );
        reattached.disarm_without_closing();
        drop(reattached);
        reattach_srv.join().expect("reattach server join");

        let restored = reattach_grants
            .lock()
            .expect("lock reattach grants")
            .clone();
        assert_eq!(
            restored.len(),
            2,
            "reattach must grant clipboard and emulation permissions: {restored:?}"
        );
        assert_eq!(restored[0]["browserContextId"], "bc-incognito-reattach");
        assert_eq!(
            restored[0]["permissions"],
            json!(["clipboardReadWrite", "clipboardSanitizedWrite"])
        );
        assert_eq!(restored[1]["browserContextId"], "bc-incognito-reattach");
        assert_eq!(restored[1]["permissions"], json!(["geolocation"]));
    }

    #[test]
    fn capture_masked_png_brings_hidden_tab_to_front_before_screenshot() {
        use std::sync::{Arc, Mutex};

        let run_case = |hidden: bool| -> Vec<String> {
            let methods: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&methods);
            let png_b64 = crate::report::base64_encode(b"\x89PNG\r\n\x1a\nfake");
            let (ws_url, handle) = spawn_mock_cdp(move |mut socket| {
                loop {
                    match socket.read() {
                        Ok(tungstenite::Message::Text(frame)) => {
                            let cmd: Value =
                                serde_json::from_str(frame.as_str()).expect("valid json");
                            let id = cmd["id"].clone();
                            let method = cmd["method"].as_str().unwrap_or("").to_string();
                            recorded.lock().expect("lock").push(method.clone());
                            let reply = match method.as_str() {
                                "Runtime.evaluate" => json!({
                                    "id": id,
                                    "result": {
                                        "result": {
                                            "value": { "ok": true, "count": 0, "hidden": hidden }
                                        }
                                    }
                                }),
                                "Page.bringToFront" => json!({ "id": id, "result": {} }),
                                "Page.captureScreenshot" => {
                                    json!({ "id": id, "result": { "data": png_b64 } })
                                }
                                other => panic!("unexpected mock CDP call: {other}"),
                            };
                            socket
                                .send(tungstenite::Message::text(reply.to_string()))
                                .expect("send reply");
                        }
                        Ok(tungstenite::Message::Close(_)) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            });

            let conn =
                Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2))).expect("ws");
            let mut session = mock_session(conn, "tab-bg", "sess-bg");
            let bytes = session
                .capture_masked_png(Deadline::after(Duration::from_secs(2)))
                .expect("capture must succeed");
            assert!(bytes.starts_with(b"\x89PNG"));
            drop(session);
            handle.join().expect("server thread");
            methods.lock().expect("lock").clone()
        };

        let hidden_calls = run_case(true);
        let front_idx = hidden_calls
            .iter()
            .position(|m| m == "Page.bringToFront")
            .expect("hidden tab must invoke Page.bringToFront");
        let shot_idx = hidden_calls
            .iter()
            .position(|m| m == "Page.captureScreenshot")
            .expect("Page.captureScreenshot must run");
        assert!(
            front_idx < shot_idx,
            "Page.bringToFront must precede Page.captureScreenshot: {hidden_calls:?}"
        );

        let visible_calls = run_case(false);
        assert!(
            !visible_calls.iter().any(|m| m == "Page.bringToFront"),
            "visible tab must not pay extra Page.bringToFront round-trip: {visible_calls:?}"
        );
    }

    #[test]
    fn wait_for_load_accepts_explicit_about_blank_navigation() {
        let (ws_url, handle) = spawn_mock_cdp(|mut socket| {
            // Immediately emit Page.loadEventFired for the requested `about:blank` navigation.
            socket
                .send(tungstenite::Message::text(
                    json!({
                        "method": "Page.loadEventFired",
                        "params": { "timestamp": 1.0 },
                        "sessionId": "sess-blank"
                    })
                    .to_string(),
                ))
                .expect("send loadEventFired");
            loop {
                match socket.read() {
                    Ok(tungstenite::Message::Text(frame)) => {
                        let cmd: Value = serde_json::from_str(frame.as_str()).expect("valid json");
                        let id = cmd["id"].clone();
                        let method = cmd["method"].as_str().unwrap_or("");
                        let reply = match method {
                            "Runtime.evaluate" => {
                                let expr = cmd["params"]["expression"].as_str().unwrap_or("");
                                let val = if expr == "location.href" {
                                    "about:blank"
                                } else {
                                    "complete"
                                };
                                json!({ "id": id, "result": { "result": { "value": val } } })
                            }
                            other => panic!("unexpected mock CDP call: {other}"),
                        };
                        socket
                            .send(tungstenite::Message::text(reply.to_string()))
                            .expect("send reply");
                    }
                    Ok(tungstenite::Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        let mut conn =
            Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2))).expect("ws");
        let scope = PageScope {
            target_id: "tab-blank".to_string(),
            session_id: "sess-blank".to_string(),
        };
        let mut dialog = DialogContext::fail_fast();
        wait_for_load(
            &mut conn,
            &scope,
            "about:blank",
            Deadline::after(Duration::from_secs(2)),
            &mut dialog,
        )
        .expect("explicit about:blank navigation must complete without waiting 30s");
        drop(conn);
        handle.join().expect("server thread");
    }

    #[test]
    fn ensure_same_options_allows_omitted_connect_on_connected_session_and_rejects_mismatch() {
        let (ws_url, handle) = spawn_mock_cdp(|mut socket| {
            while let Ok(msg) = socket.read() {
                if matches!(msg, tungstenite::Message::Close(_)) {
                    break;
                }
            }
        });
        let conn =
            Connection::connect(&ws_url, Deadline::after(Duration::from_secs(2))).expect("ws");
        let mut session = mock_session(conn, "tab-c", "sess-c");
        session.connect = Some("http://127.0.0.1:9222".to_string());

        let follow_up: OpenArgs =
            serde_json::from_value(json!({ "url": "http://127.0.0.1:5000/metrics" }))
                .expect("parse OpenArgs");
        session
            .ensure_same_options(&follow_up, None, None)
            .expect("omitting connect on an already-connected session must navigate cleanly");

        let other = Endpoint::parse("http://127.0.0.1:9333").expect("endpoint");
        let err = step_error_text(
            session
                .ensure_same_options(&follow_up, Some(&other), None)
                .expect_err("explicitly changing connect endpoint must still fail"),
        );
        assert!(err.contains("connect"), "{err}");

        session.connect = None;
        let same_as_before = Endpoint::parse("http://127.0.0.1:9222").expect("endpoint");
        let err2 = step_error_text(
            session
                .ensure_same_options(&follow_up, Some(&same_as_before), None)
                .expect_err("adding connect to a launched session must still fail"),
        );
        assert!(err2.contains("connect"), "{err2}");

        drop(session);
        handle.join().expect("server thread");
    }

    #[test]
    fn browser_session_pool_reattach_validates_all_handles_before_connecting_and_preserves_live_contexts_on_partial_failure()
     {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        // (a) Pool handle with valid ctx1 + invalid ctx2 must fail BEFORE opening any TCP/WS
        //     connection to ctx1.
        let listener_a = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind listener_a");
        let port_a = listener_a.local_addr().expect("port_a").port();
        listener_a.set_nonblocking(true).expect("nonblocking");

        let invalid_pool = json!({
            "schema": BROWSER_POOL_HANDLE_SCHEMA,
            "active_context": "ctx1",
            "creation_order": ["ctx1", "ctx2"],
            "active_order": ["ctx1", "ctx2"],
            "contexts": {
                "ctx1": {
                    "mode": "connected",
                    "websocket_url": format!("ws://127.0.0.1:{port_a}/devtools/browser/ctx1"),
                    "target_id": "t-1",
                    "port": port_a,
                    "pid": null,
                    "profile": null,
                    "headless": true,
                    "width": 1280,
                    "height": 800,
                    "connect": format!("http://127.0.0.1:{port_a}"),
                    "testid_attribute": DEFAULT_TESTID_ATTRIBUTE,
                    "tabs": ["t-1"]
                },
                "ctx2": {
                    "mode": "launched",
                    "websocket_url": format!("ws://127.0.0.1:{port_a}/devtools/browser/ctx2"),
                    "target_id": "t-2",
                    "port": port_a,
                    "pid": 4242,
                    "profile": std::env::temp_dir().join("not-da-profile").to_string_lossy(),
                    "headless": true,
                    "width": 1280,
                    "height": 800,
                    "connect": null,
                    "testid_attribute": DEFAULT_TESTID_ATTRIBUTE,
                    "tabs": ["t-2"]
                }
            }
        });
        let err_a = match BrowserSessionPool::reattach(&invalid_pool) {
            Ok(_) => panic!("pool with invalid ctx2 handle must fail closed"),
            Err(err) => err,
        };
        assert!(
            err_a.contains("ctx2") && err_a.contains("refusing"),
            "{err_a}"
        );
        assert!(
            matches!(listener_a.accept(), Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "pool reattach must validate every handle before connecting to ctx1"
        );

        // (b) When ctx1 connects cleanly and ctx2 fails during reattach, ctx1 must NOT receive
        //     Browser.close, Target.closeTarget, or Target.disposeBrowserContext.
        let saw_attach = Arc::new(AtomicBool::new(false));
        let saw_destructive = Arc::new(AtomicBool::new(false));
        let attach_flag = Arc::clone(&saw_attach);
        let destructive_flag = Arc::clone(&saw_destructive);

        let listener_live =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind listener_live");
        let port_live = listener_live.local_addr().expect("port_live").port();
        let srv_live = std::thread::spawn(move || {
            let (stream, _) = listener_live.accept().expect("accept ctx1");
            let _ = stream.set_nodelay(true);
            let mut socket = tungstenite::accept(stream).expect("ws handshake ctx1");
            loop {
                match socket.read() {
                    Ok(tungstenite::Message::Text(frame)) => {
                        let cmd: Value = serde_json::from_str(frame.as_str()).expect("valid json");
                        let id = cmd["id"].clone();
                        let method = cmd["method"].as_str().unwrap_or("");
                        let reply = match method {
                            "Target.attachToTarget" => {
                                attach_flag.store(true, Ordering::SeqCst);
                                json!({ "id": id, "result": { "sessionId": "s-live-1" } })
                            }
                            "Page.enable"
                            | "Runtime.enable"
                            | "Network.enable"
                            | "Target.setDiscoverTargets" => json!({ "id": id, "result": {} }),
                            "Target.getTargets" => json!({
                                "id": id,
                                "result": {
                                    "targetInfos": [{
                                        "targetId": "t-live-1",
                                        "type": "page",
                                        "url": "http://127.0.0.1/live",
                                        "title": "Live"
                                    }]
                                }
                            }),
                            "Browser.close"
                            | "Target.closeTarget"
                            | "Target.disposeBrowserContext" => {
                                destructive_flag.store(true, Ordering::SeqCst);
                                json!({ "id": id, "result": {} })
                            }
                            other => panic!("unexpected CDP method on live ctx1: {other}"),
                        };
                        let _ = socket.send(tungstenite::Message::text(reply.to_string()));
                    }
                    Ok(tungstenite::Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        // Reserve a second mock CDP listener that rejects `Target.attachToTarget` immediately so
        // ctx2 fails deterministically and fast without waiting for connect retry timeout.
        let listener_fail =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind listener_fail");
        let port_fail = listener_fail.local_addr().expect("port_fail").port();
        let srv_fail = std::thread::spawn(move || {
            let (stream, _) = listener_fail.accept().expect("accept ctx2");
            let _ = stream.set_nodelay(true);
            let mut socket = tungstenite::accept(stream).expect("ws handshake ctx2");
            if let Ok(tungstenite::Message::Text(frame)) = socket.read() {
                let cmd: Value = serde_json::from_str(frame.as_str()).expect("valid json");
                let reply = json!({
                    "id": cmd["id"],
                    "error": { "code": -32000, "message": "No target with given id found" }
                });
                let _ = socket.send(tungstenite::Message::text(reply.to_string()));
            }
            while socket.read().is_ok() {}
        });

        let partial_pool = json!({
            "schema": BROWSER_POOL_HANDLE_SCHEMA,
            "active_context": "ctx2",
            "creation_order": ["ctx1", "ctx2"],
            "active_order": ["ctx1", "ctx2"],
            "contexts": {
                "ctx1": {
                    "mode": "connected",
                    "websocket_url": format!("ws://127.0.0.1:{port_live}/devtools/browser/ctx1"),
                    "target_id": "t-live-1",
                    "port": port_live,
                    "pid": null,
                    "profile": null,
                    "incognito": true,
                    "browser_context_id": "bc-live-1",
                    "headless": true,
                    "width": 1280,
                    "height": 800,
                    "connect": format!("http://127.0.0.1:{port_live}"),
                    "testid_attribute": DEFAULT_TESTID_ATTRIBUTE,
                    "tabs": ["t-live-1"]
                },
                "ctx2": {
                    "mode": "connected",
                    "websocket_url": format!("ws://127.0.0.1:{port_fail}/devtools/browser/ctx2"),
                    "target_id": "t-gone-2",
                    "port": port_fail,
                    "pid": null,
                    "profile": null,
                    "headless": true,
                    "width": 1280,
                    "height": 800,
                    "connect": format!("http://127.0.0.1:{port_fail}"),
                    "testid_attribute": DEFAULT_TESTID_ATTRIBUTE,
                    "tabs": ["t-gone-2"]
                }
            }
        });

        let err_b = match BrowserSessionPool::reattach(&partial_pool) {
            Ok(_) => panic!("pool with missing ctx2 target must fail reattach"),
            Err(err) => err,
        };
        assert!(err_b.contains("ctx2"), "{err_b}");
        srv_live.join().expect("srv_live join");
        srv_fail.join().expect("srv_fail join");
        assert!(
            saw_attach.load(Ordering::SeqCst),
            "ctx1 must have attached before ctx2 failed"
        );
        assert!(
            !saw_destructive.load(Ordering::SeqCst),
            "partial pool reattach failure must never send Browser.close, Target.closeTarget, or Target.disposeBrowserContext to already-reattached ctx1"
        );
    }
}

#[cfg(test)]
mod navigation_timeout_tests {
    /// The value is clamped to a sane range so a typo cannot hang or truncate a case.
    fn parsed(raw: &str) -> Option<u64> {
        raw.trim()
            .parse::<u64>()
            .ok()
            .filter(|value| (1_000..=600_000).contains(value))
    }

    #[test]
    fn the_navigation_override_accepts_only_sane_values() {
        assert_eq!(parsed("90000"), Some(90_000));
        assert_eq!(parsed(" 1500 "), Some(1_500));
        assert_eq!(parsed("999"), None, "under one second is a typo");
        assert_eq!(parsed("600001"), None, "over ten minutes is a typo");
        assert_eq!(parsed("soon"), None);
        assert_eq!(parsed(""), None);
    }

    #[test]
    fn mask_inputs_script_toggles_cross_origin_frame_masking() {
        let standard = super::build_mask_inputs_script(false, false);
        assert!(standard.contains("var maskCrossOriginFrames = false;"));
        assert!(standard.contains("var fullPage = false;"));
        assert!(standard.contains("if (!maskCrossOriginFrames) continue;"));
        assert!(standard.contains(":modal, :popover-open, :fullscreen"));
        assert!(standard.contains("data-da-screenshot-mask-layer"));
        assert!(standard.contains("showPopover"));
        assert!(standard.contains("document.visibilityState === 'hidden'"));

        let full_page = super::build_mask_inputs_script(false, true);
        assert!(full_page.contains("var maskCrossOriginFrames = false;"));
        assert!(full_page.contains("var fullPage = true;"));

        let locate = super::build_mask_inputs_script(true, false);
        assert!(locate.contains("var maskCrossOriginFrames = true;"));
        assert!(locate.contains("screenshot mask could not cover cross-origin frame"));
        assert!(locate.contains("ensureTopLayer"));

        let cleanup = super::REMOVE_MASKS_SCRIPT.as_str();
        assert!(cleanup.contains("data-da-screenshot-mask-layer"));
        assert!(cleanup.contains("data-da-screenshot-mask-style"));
        assert!(cleanup.contains("data-da-som-badge"));

        let som = super::SOM_ANNOTATE_SCRIPT.as_str();
        assert!(som.contains("data-da-som-badge"));
        assert!(som.contains("safeStaticText"));
        assert!(som.contains("if (editable)"));
        assert!(
            !som.contains("el.value"),
            "SoM script must never read editable `.value`"
        );
        let safe_label_block = som
            .split("var safeLabel")
            .nth(1)
            .and_then(|rest| rest.split("var marks = []").next())
            .expect("safeLabel block");
        assert!(
            !safe_label_block.contains(".innerText") && !safe_label_block.contains(".textContent"),
            "safeLabel must use safeStaticText instead of raw innerText/textContent"
        );
    }

    #[test]
    fn key_chords_parse_modifiers_and_suppress_text_for_command_shortcuts() {
        use super::KeyChord;

        let ctrl_s = KeyChord::parse("Control+s").expect("Control+s must parse");
        let events = ctrl_s.events();
        assert_eq!(events.len(), 4);
        assert_eq!(events[0]["type"], "rawKeyDown");
        assert_eq!(events[0]["key"], "Control");
        assert_eq!(events[0]["modifiers"], 2);
        assert_eq!(events[1]["type"], "rawKeyDown");
        assert_eq!(events[1]["key"], "s");
        assert_eq!(events[1]["code"], "KeyS");
        assert_eq!(events[1]["modifiers"], 2);
        assert!(
            events[1].get("text").is_none(),
            "Ctrl+s must not inject text"
        );
        assert_eq!(events[2]["type"], "keyUp");
        assert_eq!(events[2]["key"], "s");
        assert_eq!(events[3]["type"], "keyUp");
        assert_eq!(events[3]["key"], "Control");

        let ctrl_shift_z = KeyChord::parse("Ctrl+Shift+Z").expect("Ctrl+Shift+Z must parse");
        let events = ctrl_shift_z.events();
        assert_eq!(events.len(), 6);
        assert_eq!(events[2]["key"], "Z");
        assert_eq!(events[2]["modifiers"], 10);
        assert!(events[2].get("text").is_none());

        let shift_a = KeyChord::parse("Shift+a").expect("Shift+a must parse");
        let events = shift_a.events();
        assert_eq!(events[1]["type"], "keyDown");
        assert_eq!(events[1]["key"], "A");
        assert_eq!(events[1]["text"], "A");
        assert_eq!(events[1]["modifiers"], 8);

        let plus = KeyChord::parse("+").expect("literal + must parse");
        assert_eq!(plus.events().len(), 2);
        assert_eq!(plus.events()[0]["key"], "+");

        let ctrl_plus = KeyChord::parse("Control++").expect("Control++ must parse");
        assert_eq!(ctrl_plus.events().len(), 4);
        assert_eq!(ctrl_plus.events()[1]["key"], "+");
        assert_eq!(ctrl_plus.events()[1]["modifiers"], 2);

        let alt_enter = KeyChord::parse("Alt+Enter").expect("Alt+Enter must parse");
        assert_eq!(alt_enter.events()[1]["key"], "Enter");
        assert_eq!(alt_enter.events()[1]["modifiers"], 1);
        assert!(alt_enter.events()[1].get("text").is_none());

        let meta_a = KeyChord::parse("Cmd+a").expect("Cmd+a must parse");
        assert_eq!(meta_a.events()[1]["modifiers"], 4);

        for bad in [
            "Control+",
            "+s",
            "Ctrl+Control+s",
            "Unknown+a",
            "++",
            "Ctrl++a",
        ] {
            assert!(KeyChord::parse(bad).is_err(), "`{bad}` must be rejected");
        }
    }

    #[test]
    fn wave1_validators_enforce_select_click_and_emulation_contracts() {
        use serde_json::json;

        assert!(super::validate_select(&json!({ "css": "#plan", "value": "pro" })).is_ok());
        assert!(super::validate_select(&json!({ "css": "#plan", "label": "Pro" })).is_ok());
        assert!(super::validate_select(&json!({ "css": "#plan", "index": 0 })).is_ok());
        assert!(super::validate_select(&json!({ "css": "#plan" })).is_err());
        assert!(
            super::validate_select(&json!({ "css": "#plan", "value": "a", "index": 0 })).is_err()
        );
        assert!(
            super::validate_select_session(&json!({ "ref": "e3", "value": "enterprise" })).is_ok()
        );
        assert!(super::validate_select_session(&json!({ "ref": "e3" })).is_err());

        assert!(super::validate_click(&json!({ "css": "#btn", "button": "right" })).is_ok());
        assert!(super::validate_click(&json!({ "css": "#btn", "count": 2 })).is_ok());
        assert!(super::validate_click(&json!({ "css": "#btn", "count": 0 })).is_err());
        assert!(super::validate_click(&json!({ "css": "#btn", "count": 3 })).is_err());
        assert!(
            super::validate_click_session(&json!({ "ref": "e1", "button": "right", "count": 2 }))
                .is_ok()
        );
        assert!(super::validate_click_session(&json!({ "ref": "e1", "count": 3 })).is_err());

        assert!(
            super::validate_open(&json!({
                "url": "http://127.0.0.1:8080/",
                "user_agent": "TestAgent/1.0",
                "device_scale_factor": 2.0,
                "mobile": true,
                "locale": "zh-CN",
                "timezone": "Asia/Shanghai",
                "geolocation": { "latitude": 31.23, "longitude": 121.47, "accuracy": 10 },
                "permissions": ["geolocation", "notifications"]
            }))
            .is_ok()
        );

        for bad_open in [
            json!({ "url": "http://127.0.0.1/", "connect": "auto", "user_agent": "Bot" }),
            json!({ "url": "http://127.0.0.1/", "connect": "auto", "device_scale_factor": 2.0 }),
            json!({ "url": "http://127.0.0.1/", "connect": "auto", "mobile": true }),
            json!({ "url": "http://127.0.0.1/", "connect": "auto", "locale": "en-US" }),
            json!({ "url": "http://127.0.0.1/", "connect": "auto", "timezone": "UTC" }),
            json!({ "url": "http://127.0.0.1/", "connect": "auto", "geolocation": { "latitude": 0, "longitude": 0 } }),
            json!({ "url": "http://127.0.0.1/", "connect": "auto", "permissions": ["geolocation"] }),
            json!({ "url": "http://127.0.0.1/", "device_scale_factor": 0.0 }),
            json!({ "url": "http://127.0.0.1/", "geolocation": { "latitude": 95.0, "longitude": 0.0 } }),
            json!({ "url": "http://127.0.0.1/", "geolocation": { "latitude": 0.0, "longitude": 181.0 } }),
            json!({ "url": "http://127.0.0.1/", "permissions": [] }),
            json!({ "url": "http://127.0.0.1/", "permissions": ["geolocation", "geolocation"] }),
            json!({ "url": "http://127.0.0.1/", "permissions": ["bogusPerm"] }),
        ] {
            assert!(
                super::validate_open(&bad_open).is_err(),
                "expected validate_open to reject {bad_open}"
            );
        }
    }

    #[test]
    fn normalize_temporal_input_value_handles_iso_and_common_formats() {
        assert_eq!(
            super::normalize_temporal_input_value("date", "2010-01-26"),
            Some("2010-01-26".to_string())
        );
        assert_eq!(
            super::normalize_temporal_input_value("date", "01/26/2010"),
            Some("2010-01-26".to_string())
        );
        assert_eq!(
            super::normalize_temporal_input_value("date", "2/29/2024"),
            Some("2024-02-29".to_string())
        );
        assert_eq!(
            super::normalize_temporal_input_value("date", "2025-02-29"),
            None
        );
        assert_eq!(super::normalize_temporal_input_value("date", "06"), None);
        assert_eq!(
            super::normalize_temporal_input_value("date", "not-a-date"),
            None
        );

        assert_eq!(
            super::normalize_temporal_input_value("time", "13:28"),
            Some("13:28".to_string())
        );
        assert_eq!(
            super::normalize_temporal_input_value("time", "1:28 PM"),
            Some("13:28".to_string())
        );
        assert_eq!(
            super::normalize_temporal_input_value("time", "12:05 AM"),
            Some("00:05".to_string())
        );
        assert_eq!(
            super::normalize_temporal_input_value("time", "12:30 PM"),
            Some("12:30".to_string())
        );
        assert_eq!(
            super::normalize_temporal_input_value("time", "9:05:30 am"),
            Some("09:05:30".to_string())
        );
        assert_eq!(
            super::normalize_temporal_input_value("time", "9:05:00 am"),
            Some("09:05".to_string())
        );
        assert_eq!(
            super::normalize_temporal_input_value("time", "13:00 PM"),
            None
        );
        assert_eq!(super::normalize_temporal_input_value("time", "28"), None);

        assert_eq!(
            super::normalize_temporal_input_value("datetime-local", "01/26/2010 1:28 PM"),
            Some("2010-01-26T13:28".to_string())
        );
        assert_eq!(
            super::normalize_temporal_input_value("datetime-local", "2025-07-04T09:05:00"),
            Some("2025-07-04T09:05".to_string())
        );
        assert_eq!(
            super::normalize_temporal_input_value("datetime-local", "2025-07-04T09:05:30"),
            Some("2025-07-04T09:05:30".to_string())
        );
        assert_eq!(
            super::normalize_temporal_input_value("month", "2025-07"),
            Some("2025-07".to_string())
        );
        assert_eq!(
            super::normalize_temporal_input_value("week", "2025-W08"),
            Some("2025-W08".to_string())
        );
    }

    #[test]
    fn browser_click_rejects_select_only_fields_with_select_guidance() {
        use serde_json::json;
        for bad in [
            json!({ "ref": "e2", "value": "Chrystel" }),
            json!({ "ref": "e2", "label": "Chrystel" }),
            json!({ "ref": "e2", "index": 1 }),
        ] {
            let err = super::validate_click_session(&bad).expect_err("select field rejected");
            assert!(
                err.contains("browser.select"),
                "expected browser.select guidance for {bad}: {err}"
            );
        }
        let css_err = super::validate_click(&json!({ "css": "#options", "label": "Chrystel" }))
            .expect_err("css click with label rejected");
        assert!(css_err.contains("browser.select"), "{css_err}");

        // Negative control: unrelated unknown field keeps default serde rejection without false select hint.
        let other_err = super::validate_click_session(&json!({ "ref": "e2", "bogus": 1 }))
            .expect_err("unknown field rejected");
        assert!(!other_err.contains("browser.select"), "{other_err}");
    }

    #[test]
    fn pool_endpoint_validation_accepts_loopback_and_rejects_remote_or_malformed() {
        assert!(super::parse_pool_endpoint(None).unwrap().is_none());
        assert!(super::parse_pool_endpoint(Some("   ")).unwrap().is_none());
        let ep = super::parse_pool_endpoint(Some("http://127.0.0.1:9444"))
            .expect("loopback endpoint accepted")
            .expect("some endpoint");
        assert_eq!(ep.port(), 9444);
        assert_eq!(ep.name(), "http://127.0.0.1:9444");

        for bad in [
            "http://192.168.1.10:9222",
            "https://127.0.0.1:9222",
            "http://127.0.0.1:0",
            "ws://127.0.0.1:9222/devtools/browser/abc",
        ] {
            let err = super::parse_pool_endpoint(Some(bad))
                .expect_err("non-loopback or malformed pool endpoint must fail");
            assert!(err.contains(super::POOL_ENDPOINT_ENV), "{bad}: {err}");
        }
    }

    #[test]
    fn validate_and_dispose_pooled_handle_closes_targets_and_context_without_closing_browser() {
        use serde_json::json;
        let valid = json!({
            "mode": "pooled",
            "websocket_url": "ws://127.0.0.1:9333/devtools/browser/pool",
            "target_id": "tab-1",
            "tabs": ["tab-1", "tab-2"],
            "port": 9333,
            "browser_context_id": "bc-pool-42",
            "headless": true,
            "width": 1280,
            "height": 800,
            "connect": null,
            "testid_attribute": "data-testid",
            "refs": {}
        });
        let mut recorded_ports = Vec::new();
        let mut closed_browsers = Vec::new();
        let mut closed_targets = Vec::new();
        let mut disposed_contexts = Vec::new();
        let mut disposed_detached = 0usize;

        super::dispose_handle_with_context(
            &valid,
            &std::env::temp_dir(),
            |port| recorded_ports.push(port),
            |_| true,
            |_, _, _| Ok(true),
            |ws, _| closed_browsers.push(ws.to_string()),
            |ws, target, _| closed_targets.push((ws.to_string(), target.to_string())),
            |ws, bc_id, _| disposed_contexts.push((ws.to_string(), bc_id.to_string())),
            |_, _, _| {
                disposed_detached += 1;
                Ok(())
            },
        )
        .expect("pooled handle disposal must succeed");

        assert_eq!(recorded_ports, vec![9333]);
        assert!(
            closed_browsers.is_empty(),
            "pooled disposal must NEVER send Browser.close"
        );
        assert_eq!(disposed_detached, 0);
        assert_eq!(
            closed_targets,
            vec![
                (
                    "ws://127.0.0.1:9333/devtools/browser/pool".to_string(),
                    "tab-1".to_string()
                ),
                (
                    "ws://127.0.0.1:9333/devtools/browser/pool".to_string(),
                    "tab-2".to_string()
                ),
            ]
        );
        assert_eq!(
            disposed_contexts,
            vec![(
                "ws://127.0.0.1:9333/devtools/browser/pool".to_string(),
                "bc-pool-42".to_string()
            )]
        );

        // Missing browser_context_id or hybrid pid/profile/connect must be rejected.
        for bad in [
            json!({
                "mode": "pooled",
                "websocket_url": "ws://127.0.0.1:9333/devtools/browser/pool",
                "target_id": "tab-1",
                "port": 9333,
                "headless": true,
                "width": 1280,
                "height": 800,
                "testid_attribute": "data-testid",
                "refs": {}
            }),
            json!({
                "mode": "pooled",
                "websocket_url": "ws://127.0.0.1:9333/devtools/browser/pool",
                "target_id": "tab-1",
                "port": 9333,
                "pid": 1234,
                "browser_context_id": "bc-pool-42",
                "headless": true,
                "width": 1280,
                "height": 800,
                "testid_attribute": "data-testid",
                "refs": {}
            }),
            json!({
                "mode": "pooled",
                "websocket_url": "ws://127.0.0.1:9333/devtools/browser/pool",
                "target_id": "tab-1",
                "port": 9333,
                "connect": "http://127.0.0.1:9333",
                "browser_context_id": "bc-pool-42",
                "headless": true,
                "width": 1280,
                "height": 800,
                "testid_attribute": "data-testid",
                "refs": {}
            }),
        ] {
            let parsed: super::DetachedBrowserHandle =
                serde_json::from_value(bad.clone()).expect("deserialize test handle");
            assert!(
                super::validate_detached_handle(&parsed, &std::env::temp_dir()).is_err(),
                "invalid pooled handle must be rejected: {bad}"
            );
        }
    }
}

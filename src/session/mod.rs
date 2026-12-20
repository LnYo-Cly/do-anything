//! Transport-neutral interactive session engine (`da session`).
//!
//! Commands arrive as [`SessionRequest`] and return [`SessionResponse`], so the
//! CLI, future stdio JSON-lines mode, and future `da mcp` share one handler.
//! Session state, step logs and saved variables live under `.da/sessions/<id>/`
//! without ever persisting resolved environment secrets.

#[cfg(feature = "live-preview")]
pub mod daemon;
pub mod export;
#[cfg(feature = "live-preview")]
pub mod live_preview;
#[cfg(feature = "ai")]
pub(crate) mod model_ai;
pub mod model_hook;
pub mod replay;
pub mod store;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use serde_saphyr::Location;

use crate::core::case::{self, Observation, SavedValue, Step};
use crate::core::observer::ObserverError;
use crate::core::output;
use crate::core::paths;
use crate::core::registry::Registry;
use crate::core::report::{ProblemKind, StepReport, StepStatus};
use crate::core::runner;
use crate::core::secrets::Secrets;
use crate::core::session::{MaskedSomCapture, Sessions};
use crate::exit::ExitCode;

use self::export::ExportOptions;
pub use self::model_hook::{
    ACT_HISTORY_COMPACT_THRESHOLD, ACT_HISTORY_VERBATIM_WINDOW, MAX_ACT_CHUNK_ACTIONS,
};
use self::model_hook::{
    ActStepAction, ActStepExtras, ActStepParams, ActStepStatus, ActVisualHint, BuiltinModelSpec,
    CoordMode, CropAnchor, ExtractParams, HookError, JudgeOutcome, JudgeParams, LocateOutcome,
    LocateParams, LocatedPoint, ModelAudit, ModelHookSpec, STEP_ACTION_ACT, STEP_ACTION_EXTRACT,
    STEP_ACTION_JUDGE, STEP_ACTION_LOCATE, STEP_ACTION_SELECT_REF, STEP_ACTION_WAIT_FOR,
    SelectRefOutcome, SelectRefParams, merge_usage, validate_point_in_viewport,
    validate_reasoning_effort,
};
pub use self::replay::{DEFAULT_REPLAY_HEAL_MAX_STEPS, ReplayOnFailure, ReplayRequest};
use self::store::{
    FrozenContext, LockError, SessionLock, SessionState, StepRecord, StoredExpectation,
    StoredObservation,
};
use crate::core::session::{MaskedSomMark, MaskedViewportCapture, SynthesizedTarget};

/// Default directory relative to the working directory for session storage.
pub const DEFAULT_SESSIONS_DIR: &str = ".da/sessions";

thread_local! {
    static DAEMON_HOSTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks the current thread as executing session operations on behalf of
/// `da session daemon`, where launched browsers are owned directly by the
/// long-lived daemon process instead of being launched detached for another process.
pub fn set_daemon_hosted(hosted: bool) {
    DAEMON_HOSTED.with(|cell| cell.set(hosted));
}

/// Whether the current thread is executing inside `da session daemon`.
pub fn is_daemon_hosted() -> bool {
    DAEMON_HOSTED.with(std::cell::Cell::get)
}

/// Default idle timeout before `start` or `list` reaps a session (30 minutes).
pub const DEFAULT_IDLE_TIMEOUT_MS: u64 = 1_800_000;

/// Default maximum steps executed by one [`SessionRequest::Act`] call.
pub const DEFAULT_ACT_MAX_STEPS: usize = 8;

/// Hard upper bound on `--max-steps` per [`SessionRequest::Act`] invocation.
pub const MAX_ACT_MAX_STEPS: usize = 500;

/// Maximum times `--verify-before-done` may intercept a premature `done` verdict per `act` call.
pub const MAX_VERIFY_BEFORE_DONE_INTERCEPTIONS: usize = 1;

/// Default total wait budget for [`SessionRequest::WaitFor`], in milliseconds.
pub const DEFAULT_WAIT_FOR_TIMEOUT_MS: u64 = 15_000;

/// Hard upper bound on `--timeout-ms` for [`SessionRequest::WaitFor`], in milliseconds.
pub const MAX_WAIT_FOR_TIMEOUT_MS: u64 = 300_000;

/// Default poll interval for [`SessionRequest::WaitFor`], in milliseconds.
pub const DEFAULT_WAIT_FOR_INTERVAL_MS: u64 = 1_000;

/// Minimum poll interval for [`SessionRequest::WaitFor`], in milliseconds.
pub const MIN_WAIT_FOR_INTERVAL_MS: u64 = 100;

/// How a caller supplies one step to [`SessionRequest::Step`].
#[derive(Debug, Clone)]
pub enum StepInput {
    /// Raw YAML or JSON text in either `<action>: {...}` or `{use, with, expect, save}` form.
    Text(String),
    /// Structured action name, optional raw YAML/JSON `with`, `--arg` pairs and `--save` pairs.
    Flags {
        action: String,
        with_raw: Option<String>,
        args: Vec<(String, String)>,
        save: Vec<(String, String)>,
    },
}

/// Optional immediate step executed with the `ref` chosen by `select_ref`.
#[derive(Debug, Clone)]
pub struct SelectRefAction {
    pub action: String,
    pub with_raw: Option<String>,
    pub args: Vec<(String, String)>,
    pub save: Vec<(String, String)>,
}

/// Request arguments for [`SessionRequest::SelectRef`].
#[derive(Debug, Clone)]
pub struct SelectRefRequest {
    pub sessions_dir: PathBuf,
    pub id: String,
    pub base_directory: PathBuf,
    pub query: String,
    pub scope_ref: Option<String>,
    pub max_depth: Option<usize>,
    pub max_nodes: Option<usize>,
    pub hook_override: Option<ModelHookSpec>,
    pub model_override: Option<BuiltinModelSpec>,
    pub reasoning_effort_override: Option<String>,
    pub timeout_ms: u64,
    pub act: Option<SelectRefAction>,
}

/// Request arguments for [`SessionRequest::Locate`].
#[derive(Debug, Clone)]
pub struct LocateRequest {
    pub sessions_dir: PathBuf,
    pub id: String,
    pub base_directory: PathBuf,
    pub query: String,
    pub hook_override: Option<ModelHookSpec>,
    pub model_override: Option<BuiltinModelSpec>,
    pub reasoning_effort_override: Option<String>,
    pub coord_mode: Option<CoordMode>,
    pub deep_think: bool,
    pub som: bool,
    pub timeout_ms: u64,
    pub click: bool,
}

/// Request arguments for [`SessionRequest::Judge`].
#[derive(Debug, Clone)]
pub struct JudgeRequest {
    pub sessions_dir: PathBuf,
    pub id: String,
    pub base_directory: PathBuf,
    pub rubric: String,
    pub evidence: Option<Value>,
    pub screenshot: bool,
    pub hook_override: Option<ModelHookSpec>,
    pub model_override: Option<BuiltinModelSpec>,
    pub reasoning_effort_override: Option<String>,
    pub timeout_ms: u64,
}

/// Request arguments for [`SessionRequest::Extract`].
#[derive(Debug, Clone)]
pub struct ExtractRequest {
    pub sessions_dir: PathBuf,
    pub id: String,
    pub base_directory: PathBuf,
    pub query: String,
    pub schema: Option<Value>,
    pub evidence: Option<Value>,
    pub screenshot: bool,
    pub save: Option<String>,
    pub hook_override: Option<ModelHookSpec>,
    pub model_override: Option<BuiltinModelSpec>,
    pub reasoning_effort_override: Option<String>,
    pub timeout_ms: u64,
}

/// Request arguments for [`SessionRequest::Act`].
#[derive(Debug, Clone)]
pub struct ActRequest {
    pub sessions_dir: PathBuf,
    pub id: String,
    pub base_directory: PathBuf,
    pub goal: String,
    pub max_steps: usize,
    pub evidence: Option<Value>,
    pub screenshot: bool,
    pub som: bool,
    pub coord_mode: Option<CoordMode>,
    pub hook_override: Option<ModelHookSpec>,
    pub model_override: Option<BuiltinModelSpec>,
    pub reasoning_effort_override: Option<String>,
    pub timeout_ms: u64,
}

impl ActRequest {
    /// Wraps this request with extended hybrid, compaction, verification-gate,
    /// unmasked-sandbox, and ROI-zoom options as a [`SessionRequest::ActWithOptions`].
    pub fn with_options(self, options: ActOptions) -> SessionRequest {
        SessionRequest::ActWithOptions {
            request: self,
            options,
        }
    }
}

/// Extended opt-in options for [`SessionRequest::ActWithOptions`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActOptions {
    /// Unlock all registered automation drivers together (`desktop.*`, `browser.*`, `cli.run`, `shell.*`, `proc.*`, `db.query`, `http.request`).
    pub hybrid: bool,
    /// Repeatable pinned constraints included verbatim in every `act_step` payload.
    pub constraints: Vec<String>,
    /// Require a deterministic read-only verification step since the last mutating action before accepting `status: "done"` (bounded to 1 interception).
    pub verify_before_done: bool,
    /// Opt-in sandbox flag allowing unmasked screenshot capture policy (`mask_inputs: false`; defaults to masked).
    pub allow_unmasked: bool,
    /// Enable opt-in two-stage ROI PNG crop refinement for small or zoom-requested visual targets.
    pub roi_zoom: bool,
}

/// Session-layer screenshot masking policy resolved for an `act` invocation.
///
/// Defaults to `mask_inputs: true` everywhere; opt-in sandbox callers pass
/// `--allow-unmasked` / `allow_unmasked: true` to mark the capture policy unmasked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureMaskPolicy {
    /// Whether sensitive text fields must remain solid-black masked in captured screenshots.
    pub mask_inputs: bool,
}

impl Default for CaptureMaskPolicy {
    fn default() -> Self {
        Self { mask_inputs: true }
    }
}

impl CaptureMaskPolicy {
    /// Resolves the screenshot masking policy from the opt-in `allow_unmasked` flag.
    pub fn from_allow_unmasked(allow_unmasked: bool) -> Self {
        Self {
            mask_inputs: !allow_unmasked,
        }
    }
}

/// Captures a viewport frame for `act`, temporarily overriding an already-attached
/// desktop session's input masking when opt-in `--allow-unmasked` is active, and
/// restoring the prior masking state immediately afterward so persisted handles
/// retain their default-masked policy.
#[cfg(all(test, feature = "desktop"))]
fn collect_act_viewport_capture(
    sessions: &mut Sessions,
    policy: CaptureMaskPolicy,
) -> Result<Option<(String, MaskedViewportCapture)>, String> {
    collect_act_viewport_capture_for(sessions, None, policy)
}

/// Captures a viewport frame for `act`, preferring `preferred_kind` when present
/// in hybrid multi-surface sessions and temporarily applying opt-in unmasked
/// desktop capture when `policy.mask_inputs == false`.
fn collect_act_viewport_capture_for(
    sessions: &mut Sessions,
    preferred_kind: Option<&str>,
    policy: CaptureMaskPolicy,
) -> Result<Option<(String, MaskedViewportCapture)>, String> {
    let capture_with_preference =
        |sessions: &mut Sessions| -> Result<Option<(String, MaskedViewportCapture)>, String> {
            if let Some(kind) = preferred_kind
                && let Some(cap) = sessions.collect_masked_viewport_capture_for(kind)?
            {
                return Ok(Some((kind.to_string(), cap)));
            }
            sessions.collect_masked_viewport_capture()
        };
    if policy.mask_inputs {
        return capture_with_preference(sessions);
    }
    #[cfg(feature = "desktop")]
    {
        let mut restore_mask_inputs = None;
        if let Ok(Some(desktop)) =
            sessions.get::<crate::drivers::desktop::DesktopSession>("desktop")
            && desktop.mask_inputs()
        {
            desktop.set_mask_inputs(false);
            restore_mask_inputs = Some(true);
        }
        let result = capture_with_preference(sessions);
        if let Some(prev) = restore_mask_inputs
            && let Ok(Some(desktop)) =
                sessions.get::<crate::drivers::desktop::DesktopSession>("desktop")
        {
            desktop.set_mask_inputs(prev);
        }
        result
    }
    #[cfg(not(feature = "desktop"))]
    {
        capture_with_preference(sessions)
    }
}

/// Captures a Set-of-Mark annotated frame for `act`, preferring `preferred_kind`
/// in hybrid multi-surface sessions and honoring opt-in sandbox `--allow-unmasked`
/// policy on attached desktop sessions.
fn collect_act_som_capture_for(
    sessions: &mut Sessions,
    preferred_kind: Option<&str>,
    policy: CaptureMaskPolicy,
) -> Result<Option<(String, MaskedSomCapture)>, String> {
    let capture_with_preference =
        |sessions: &mut Sessions| -> Result<Option<(String, MaskedSomCapture)>, String> {
            if let Some(kind) = preferred_kind
                && let Some(som) = sessions.collect_masked_som_capture_for(kind)?
            {
                return Ok(Some((kind.to_string(), som)));
            }
            sessions.collect_masked_som_capture()
        };
    if policy.mask_inputs {
        return capture_with_preference(sessions);
    }
    #[cfg(feature = "desktop")]
    {
        let mut restore_mask_inputs = None;
        if let Ok(Some(desktop)) =
            sessions.get::<crate::drivers::desktop::DesktopSession>("desktop")
            && desktop.mask_inputs()
        {
            desktop.set_mask_inputs(false);
            restore_mask_inputs = Some(true);
        }
        let result = capture_with_preference(sessions);
        if let Some(prev) = restore_mask_inputs
            && let Ok(Some(desktop)) =
                sessions.get::<crate::drivers::desktop::DesktopSession>("desktop")
        {
            desktop.set_mask_inputs(prev);
        }
        result
    }
    #[cfg(not(feature = "desktop"))]
    {
        capture_with_preference(sessions)
    }
}

/// Request arguments for [`SessionRequest::WaitFor`].
#[derive(Debug, Clone)]
pub struct WaitForRequest {
    pub sessions_dir: PathBuf,
    pub id: String,
    pub base_directory: PathBuf,
    pub assertion: String,
    pub timeout_ms: u64,
    pub interval_ms: u64,
    pub evidence: Option<Value>,
    pub screenshot: bool,
    pub hook_override: Option<ModelHookSpec>,
    pub model_override: Option<BuiltinModelSpec>,
    pub reasoning_effort_override: Option<String>,
    pub call_timeout_ms: u64,
}

/// A transport-neutral session command request.
#[derive(Debug, Clone)]
pub enum SessionRequest {
    Start {
        sessions_dir: PathBuf,
        idle_timeout_ms: u64,
        observe: Vec<StoredObservation>,
        model_hook: Option<ModelHookSpec>,
        model: Option<BuiltinModelSpec>,
        plugins: Vec<String>,
        preview_frames: bool,
    },
    Step {
        sessions_dir: PathBuf,
        id: String,
        base_directory: PathBuf,
        step: StepInput,
    },
    Snapshot {
        sessions_dir: PathBuf,
        id: String,
        scope_ref: Option<String>,
        max_depth: Option<usize>,
        max_nodes: Option<usize>,
    },
    Pause {
        sessions_dir: PathBuf,
        id: String,
        reason: Option<String>,
    },
    Resume {
        sessions_dir: PathBuf,
        id: String,
    },
    SelectRef(SelectRefRequest),
    Locate(LocateRequest),
    Judge(JudgeRequest),
    Extract(ExtractRequest),
    Act(ActRequest),
    ActWithOptions {
        request: ActRequest,
        options: ActOptions,
    },
    Replay(ReplayRequest),
    WaitFor(WaitForRequest),
    FreezeContext {
        sessions_dir: PathBuf,
        id: String,
        base_directory: PathBuf,
        screenshot: bool,
    },
    UnfreezeContext {
        sessions_dir: PathBuf,
        id: String,
    },
    Export {
        sessions_dir: PathBuf,
        id: String,
        options: ExportOptions,
        out_path: Option<PathBuf>,
    },
    Stop {
        sessions_dir: PathBuf,
        id: String,
    },
    List {
        sessions_dir: PathBuf,
        idle_override_ms: Option<u64>,
    },
}

/// A transport-neutral session command response.
#[derive(Debug, Clone)]
pub struct SessionResponse {
    pub exit_code: ExitCode,
    pub payload: Value,
    /// Optional raw YAML text when exporting with `--yaml` / text mode.
    pub raw_yaml: Option<String>,
    /// Optional human-readable text rendering when `--output text` is requested.
    pub raw_text: Option<String>,
}

/// Executes one [`SessionRequest`] against `registry`.
pub fn handle(request: SessionRequest, registry: &Registry) -> SessionResponse {
    match request {
        SessionRequest::Start {
            sessions_dir,
            idle_timeout_ms,
            observe,
            model_hook,
            model,
            plugins,
            preview_frames,
        } => handle_start(
            &sessions_dir,
            idle_timeout_ms,
            observe,
            model_hook,
            model,
            plugins,
            preview_frames,
            registry,
        ),
        SessionRequest::Step {
            sessions_dir,
            id,
            base_directory,
            step,
        } => handle_step(&sessions_dir, &id, &base_directory, step, registry),
        SessionRequest::Snapshot {
            sessions_dir,
            id,
            scope_ref,
            max_depth,
            max_nodes,
        } => handle_snapshot(
            &sessions_dir,
            &id,
            scope_ref.as_deref(),
            max_depth,
            max_nodes,
            registry,
        ),
        SessionRequest::Pause {
            sessions_dir,
            id,
            reason,
        } => handle_pause(&sessions_dir, &id, reason.as_deref()),
        SessionRequest::Resume { sessions_dir, id } => handle_resume(&sessions_dir, &id),
        SessionRequest::SelectRef(req) => handle_select_ref(req, registry),
        SessionRequest::Locate(req) => handle_locate(req, registry),
        SessionRequest::Judge(req) => handle_judge(req, registry),
        SessionRequest::Extract(req) => handle_extract(req, registry),
        SessionRequest::Act(req) => handle_act(req, registry),
        SessionRequest::ActWithOptions { request, options } => {
            handle_act_with_options(request, options, registry)
        }
        SessionRequest::Replay(req) => replay::handle_replay(req, registry),
        SessionRequest::WaitFor(req) => handle_wait_for(req, registry),
        SessionRequest::FreezeContext {
            sessions_dir,
            id,
            base_directory,
            screenshot,
        } => handle_freeze_context(&sessions_dir, &id, &base_directory, screenshot, registry),
        SessionRequest::UnfreezeContext { sessions_dir, id } => {
            handle_unfreeze_context(&sessions_dir, &id)
        }
        SessionRequest::Export {
            sessions_dir,
            id,
            options,
            out_path,
        } => handle_export(&sessions_dir, &id, &options, out_path.as_deref()),
        SessionRequest::Stop { sessions_dir, id } => handle_stop(&sessions_dir, &id, registry),
        SessionRequest::List {
            sessions_dir,
            idle_override_ms,
        } => handle_list(&sessions_dir, idle_override_ms, registry),
    }
}

fn error_response(code: ExitCode, kind: &str, message: impl Into<String>) -> SessionResponse {
    SessionResponse {
        exit_code: code,
        payload: json!({
            "ok": false,
            "error": {
                "kind": kind,
                "message": message.into(),
            }
        }),
        raw_yaml: None,
        raw_text: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_start(
    sessions_dir: &Path,
    idle_timeout_ms: u64,
    observe: Vec<StoredObservation>,
    model_hook: Option<ModelHookSpec>,
    mut model: Option<BuiltinModelSpec>,
    plugins: Vec<String>,
    preview_frames: bool,
    registry: &Registry,
) -> SessionResponse {
    if model_hook.is_some() && model.is_some() {
        return error_response(
            ExitCode::Usage,
            "usage",
            "pass either `--model` or `--model-hook`, not both",
        );
    }
    if let Some(hook) = &model_hook
        && hook.command.trim().is_empty()
    {
        return error_response(
            ExitCode::Usage,
            "usage",
            "`--model-hook` executable path must not be empty",
        );
    }
    if let Some(spec) = &mut model {
        if let Some(raw_effort) = &spec.reasoning_effort {
            match validate_reasoning_effort(raw_effort) {
                Ok(canonical) => spec.reasoning_effort = Some(canonical),
                Err(msg) => return error_response(ExitCode::Usage, "usage", msg),
            }
        }
        if let Err(msg) = validate_builtin_model(spec) {
            return error_response(ExitCode::Usage, "usage", msg);
        }
    }

    let (observer_names, mut env_names) = match validate_start_observations(&observe, registry) {
        Ok(validated) => validated,
        Err(response) => return *response,
    };

    if let Some(hook) = &model_hook {
        env_names.extend(case::env_references(&json!([&hook.command, &hook.args])));
    }
    if let Some(spec) = &model {
        collect_builtin_model_env_names(spec, &mut env_names);
    }
    let mut secrets = store::secrets_from_env_names(&env_names);
    if let Some(hook) = &model_hook {
        if let Err(msg) = case::expand_env(&hook.command, &mut secrets) {
            return error_response(
                ExitCode::InvalidCase,
                "invalid_input",
                secrets.redact(&format!("`--model-hook`: {msg}")),
            );
        }
        for arg in &hook.args {
            if let Err(msg) = case::expand_env(arg, &mut secrets) {
                return error_response(
                    ExitCode::InvalidCase,
                    "invalid_input",
                    secrets.redact(&format!("`--model-hook-arg`: {msg}")),
                );
            }
        }
    }
    if let Some(spec) = &model
        && let Some(endpoint) = &spec.endpoint
        && let Err(msg) = case::expand_env(endpoint, &mut secrets)
    {
        return error_response(
            ExitCode::InvalidCase,
            "invalid_input",
            secrets.redact(&format!("`--model-endpoint`: {msg}")),
        );
    }

    let list_report = match store::list_and_reap(sessions_dir, None, registry, &secrets) {
        Ok(result) => result,
        Err(message) => {
            return error_response(
                ExitCode::Environment,
                "environment",
                secrets.redact(&message),
            );
        }
    };

    let id = store::generate_session_id();
    let session_dir = sessions_dir.join(&id);
    if let Err(error) = fs::create_dir_all(&session_dir) {
        return error_response(
            ExitCode::Environment,
            "environment",
            secrets.redact(&format!(
                "could not create session directory `{}`: {error}",
                paths::display(&session_dir)
            )),
        );
    }

    let now = store::now_ms();
    let hook_display = model_hook.as_ref().map(|h| secrets.redact(&h.command));
    let model_display = model.clone();
    let state = SessionState {
        schema_version: 1,
        id: id.clone(),
        created_at_ms: now,
        last_active_ms: now,
        idle_timeout_ms,
        handles: BTreeMap::new(),
        vars: BTreeMap::new(),
        env_names,
        observe,
        plugins,
        model_hook,
        model,
        preview_frames,
        paused_for_human: false,
        paused_reason: None,
        paused_at_ms: None,
        privacy_mode: false,
        context_frozen: false,
    };
    if let Err(message) = store::save_state(&session_dir, &state, &secrets) {
        let _ = store::remove_session_dir(&session_dir);
        return error_response(
            ExitCode::Environment,
            "environment",
            secrets.redact(&message),
        );
    }

    let mut payload = json!({
        "ok": true,
        "session_id": id,
        "dir": paths::display(&session_dir),
        "idle_timeout_ms": idle_timeout_ms,
        "observers": observer_names,
        "plugins": state.plugins,
        "preview_frames": preview_frames,
        "paused_for_human": false,
        "reaped": list_report.reaped,
        "reap_errors": list_report.errors,
    });
    if preview_frames {
        payload["preview_path"] =
            Value::String(paths::display(&session_dir.join(store::PREVIEW_IMAGE_FILE)));
        payload["preview_meta_path"] =
            Value::String(paths::display(&session_dir.join(store::PREVIEW_META_FILE)));
    }
    if let Some(cmd) = hook_display {
        payload["model_hook"] = Value::String(cmd);
    }
    if let Some(spec) = model_display {
        payload["model"] = Value::String(secrets.redact(&spec.model));
        if let Some(adapter) = &spec.adapter {
            payload["model_adapter"] = Value::String(secrets.redact(adapter));
        }
        if let Some(endpoint) = &spec.endpoint {
            payload["model_endpoint"] = Value::String(secrets.redact(endpoint));
        }
        if let Some(api_key_env) = &spec.api_key_env {
            payload["model_api_key_env"] = Value::String(secrets.redact(api_key_env));
        }
        if let Some(effort) = &spec.reasoning_effort {
            payload["model_reasoning_effort"] = Value::String(secrets.redact(effort));
        }
    }
    SessionResponse {
        exit_code: ExitCode::Success,
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: None,
    }
}

fn resolve_target_session_registry<'a>(
    plugins: &[String],
    base_registry: &'a Registry,
) -> Result<Cow<'a, Registry>, (ExitCode, &'static str, String)> {
    if plugins.is_empty() {
        return Ok(Cow::Borrowed(base_registry));
    }
    #[cfg(feature = "plugin")]
    {
        let mut reg = base_registry.clone();
        crate::plugin::register_persisted(&mut reg, plugins).map_err(|error| {
            let code = error.exit_code();
            let kind = match code {
                ExitCode::Timeout => "timeout",
                ExitCode::Environment => "environment",
                _ => "usage",
            };
            (code, kind, error.message().to_string())
        })?;
        Ok(Cow::Owned(reg))
    }
    #[cfg(not(feature = "plugin"))]
    {
        let _ = base_registry;
        Err((
            ExitCode::Usage,
            "usage",
            "this build was compiled without the `plugin` feature; rebuild with `--features plugin`".to_string(),
        ))
    }
}

fn acquire_existing(
    sessions_dir: &Path,
    id: &str,
) -> Result<(PathBuf, SessionLock, SessionState), Box<SessionResponse>> {
    if let Err(message) = store::validate_session_id(id) {
        return Err(Box::new(error_response(ExitCode::Usage, "usage", message)));
    }
    let session_dir = sessions_dir.join(id);
    if !session_dir.join(store::STATE_FILE).exists() {
        return Err(Box::new(error_response(
            ExitCode::Environment,
            "environment",
            format!(
                "session `{id}` does not exist or has already stopped; start one with `da session start`"
            ),
        )));
    }
    let lock = match SessionLock::try_acquire(&session_dir, id) {
        Ok(lock) => lock,
        Err(LockError::Busy(message)) | Err(LockError::Io(message)) => {
            return Err(Box::new(error_response(
                ExitCode::Environment,
                "environment",
                message,
            )));
        }
    };
    let state = match store::load_state(&session_dir) {
        Ok(state) => state,
        Err(message) => {
            return Err(Box::new(error_response(
                ExitCode::Environment,
                "environment",
                message,
            )));
        }
    };
    Ok((session_dir, lock, state))
}

fn reattach_sessions(
    state: &SessionState,
    base_directory: &Path,
    registry: &Registry,
) -> Result<Sessions, String> {
    let mut sessions = Sessions::new();
    sessions.set_interactive(true);
    sessions.set_host_owned(is_daemon_hosted());
    sessions.set_base_directory(base_directory);
    for (kind, handle) in &state.handles {
        let Some(def) = registry.session(kind) else {
            return Err(format!(
                "session `{}` requires driver `{kind}`, which is not enabled in this build",
                state.id
            ));
        };
        let session = def.reattach(handle).map_err(|err| {
            format!(
                "session `{}` has expired or could not reconnect to `{kind}`: {err}",
                state.id
            )
        })?;
        sessions.insert_reattached(def.kind, session)?;
    }
    Ok(sessions)
}

fn invalidate_frozen_context(session_dir: &Path, state: &mut SessionState) {
    if state.context_frozen {
        store::clear_frozen_context(session_dir);
        state.context_frozen = false;
    }
}

fn handle_step(
    sessions_dir: &Path,
    id: &str,
    base_directory: &Path,
    step_input: StepInput,
    registry: &Registry,
) -> SessionResponse {
    let (session_dir, _lock, mut state) = match acquire_existing(sessions_dir, id) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };

    let mut secrets = store::secrets_from_env_names(&state.env_names);
    if sync_pause_from_disk(&session_dir, &mut state, &secrets) {
        return paused_rejection_response(&state, &secrets);
    }
    invalidate_frozen_context(&session_dir, &mut state);
    let effective_registry = match resolve_target_session_registry(&state.plugins, registry) {
        Ok(reg) => reg,
        Err((code, kind, message)) => return error_response(code, kind, secrets.redact(&message)),
    };

    let step = match parse_step_input(step_input, effective_registry.as_ref()) {
        Ok(step) => step,
        Err(message) => {
            return error_response(
                ExitCode::InvalidCase,
                "invalid_input",
                secrets.redact(&message),
            );
        }
    };

    state.env_names.extend(case::env_references(&step.args));
    secrets = store::secrets_from_env_names(&state.env_names);

    let mut sessions = match reattach_sessions(&state, base_directory, effective_registry.as_ref())
    {
        Ok(sessions) => sessions,
        Err(message) => {
            return error_response(
                ExitCode::Environment,
                "environment",
                secrets.redact(&message),
            );
        }
    };

    let started_at_ms = store::now_ms();
    let observations: Vec<Observation> = state
        .observe
        .iter()
        .map(|obs| Observation {
            name: obs.name.clone(),
            kind: obs.kind.clone(),
            args: obs.raw_args.clone(),
            location: Location::UNKNOWN,
            args_location: Location::UNKNOWN,
        })
        .collect();
    let mut report = runner::run_single_step_with_observations(
        &step,
        &observations,
        effective_registry.as_ref(),
        &mut state.vars,
        &mut secrets,
        &mut sessions,
    );
    let step_meta = sessions.take_step_metadata();

    let synthesis = extract_synthesis(&step, &step_meta);

    let mut snapshot_error: Option<String> = None;
    let mut snapshot_kind: Option<String> = None;
    let snapshot = if !matches!(
        report.error.as_ref().map(|problem| problem.kind),
        Some(ProblemKind::Environment)
    ) {
        match sessions.collect_step_snapshot() {
            Ok(Some((kind, snap))) => {
                snapshot_kind = Some(kind);
                Some(secrets.redact_json(&snap))
            }
            Ok(None) => None,
            Err(err) => {
                let redacted = secrets.redact(&err);
                if is_allowed_origins_error(&redacted)
                    && matches!(report.status, StepStatus::Passed | StepStatus::Skipped)
                {
                    for key in report.saved.keys() {
                        state.vars.remove(key);
                    }
                    report.saved.clear();
                    report.result = None;
                    report.status = StepStatus::Failed;
                    report.error = Some(crate::core::report::Problem {
                        kind: ProblemKind::Execution,
                        message: redacted.clone(),
                    });
                }
                snapshot_error = Some(redacted);
                None
            }
        }
    } else {
        None
    };

    let existing_steps = store::load_steps(&session_dir).unwrap_or_default();
    let record = build_step_record(
        existing_steps.len() + 1,
        &step,
        &report,
        effective_registry.as_ref(),
        started_at_ms,
        synthesis,
    );

    let preview_outcome = maybe_write_preview_frame(
        &session_dir,
        &state,
        &record,
        &report,
        snapshot_kind.as_deref(),
        snapshot.as_ref(),
        &mut sessions,
        &secrets,
    );

    let local_only_reason = sessions.local_only_reason();
    let detached = sessions.detach_all();
    state.handles = detached.handles;
    state.last_active_ms = store::now_ms();

    if let Err(err) = store::append_step(&session_dir, &record, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }
    if let Err(err) = store::save_state(&session_dir, &state, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }

    let ok = matches!(report.status, StepStatus::Passed | StepStatus::Skipped)
        && detached.errors.is_empty();
    let exit_code = if !detached.errors.is_empty()
        && matches!(report.status, StepStatus::Passed | StepStatus::Skipped)
    {
        ExitCode::Environment
    } else {
        exit_code_for_step(&report)
    };

    let mut payload = json!({
        "ok": ok,
        "session_id": state.id,
        "paused_for_human": state.paused_for_human,
        "step": output::step_json(&report),
    });
    if let Some(snap) = snapshot {
        payload["snapshot"] = snap;
    }
    if let Some(err) = snapshot_error {
        payload["snapshot_error"] = Value::String(err);
    }
    preview_outcome.apply_to_payload(&mut payload);
    if !detached.errors.is_empty() {
        payload["detach_errors"] = json!(detached.errors);
    }
    if let Some(reason) = local_only_reason {
        payload["local_only"] = json!(true);
        payload["local_only_reason"] = json!(reason);
    }

    SessionResponse {
        exit_code,
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: None,
    }
}

fn handle_snapshot(
    sessions_dir: &Path,
    id: &str,
    scope_ref: Option<&str>,
    max_depth: Option<usize>,
    max_nodes: Option<usize>,
    registry: &Registry,
) -> SessionResponse {
    let (session_dir, _lock, mut state) = match acquire_existing(sessions_dir, id) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };

    let secrets = store::secrets_from_env_names(&state.env_names);
    if sync_pause_from_disk(&session_dir, &mut state, &secrets) {
        return paused_rejection_response(&state, &secrets);
    }
    if state.context_frozen
        && scope_ref.is_none()
        && max_depth.is_none()
        && max_nodes.is_none()
        && let Ok(Some((frozen, _))) = store::load_frozen_context(&session_dir)
        && let Some(snapshot) = frozen.snapshot
    {
        state.last_active_ms = store::now_ms();
        let _ = store::save_state(&session_dir, &state, &secrets);
        let payload = json!({
            "ok": true,
            "session_id": state.id,
            "paused_for_human": state.paused_for_human,
            "from_frozen_context": true,
            "snapshot": snapshot,
        });
        return SessionResponse {
            exit_code: ExitCode::Success,
            payload: secrets.redact_json(&payload),
            raw_yaml: None,
            raw_text: None,
        };
    }
    let effective_registry = match resolve_target_session_registry(&state.plugins, registry) {
        Ok(reg) => reg,
        Err((code, kind, message)) => return error_response(code, kind, secrets.redact(&message)),
    };
    let mut sessions = match reattach_sessions(&state, Path::new("."), effective_registry.as_ref())
    {
        Ok(sessions) => sessions,
        Err(message) => {
            return error_response(
                ExitCode::Environment,
                "environment",
                secrets.redact(&message),
            );
        }
    };

    let snapshot = match sessions.collect_snapshot(scope_ref, max_depth, max_nodes) {
        Ok(Some((_kind, snap))) => snap,
        Ok(None) => {
            let _ = sessions.detach_all();
            return error_response(
                ExitCode::Environment,
                "environment",
                "no active snapshot-capable session; run a browser step such as `browser.open` first",
            );
        }
        Err(message) => {
            let _ = sessions.detach_all();
            let code = if message.contains("ref `") || message.contains("stale") {
                ExitCode::TestFailure
            } else {
                ExitCode::Environment
            };
            let kind = if code == ExitCode::TestFailure {
                "execution"
            } else {
                "environment"
            };
            return error_response(code, kind, secrets.redact(&message));
        }
    };

    let detached = sessions.detach_all();
    state.handles = detached.handles;
    state.last_active_ms = store::now_ms();
    if let Err(err) = store::save_state(&session_dir, &state, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }

    let payload = json!({
        "ok": detached.errors.is_empty(),
        "session_id": state.id,
        "paused_for_human": state.paused_for_human,
        "snapshot": snapshot,
    });
    SessionResponse {
        exit_code: if detached.errors.is_empty() {
            ExitCode::Success
        } else {
            ExitCode::Environment
        },
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: None,
    }
}

/// Persists `paused_for_human = true` for an existing session directory.
///
/// Writes `paused.json` atomically without waiting on `SessionLock` so an
/// emergency stop immediately interrupts an in-flight `act` loop, and updates
/// `state.json` + `preview.json` immediately when the lock is free.
pub fn pause_session_dir(
    session_dir: &Path,
    id: &str,
    reason: Option<&str>,
) -> Result<Value, (ExitCode, &'static str, String)> {
    pause_session_dir_with_privacy(session_dir, id, reason, false)
}

/// Persists `paused_for_human = true` and optionally enters privacy mode
/// (`suppress_recording = true`), which suppresses all writes to
/// `steps.jsonl`, `preview.png` and `preview.json` until resumed.
pub fn pause_session_dir_with_privacy(
    session_dir: &Path,
    id: &str,
    reason: Option<&str>,
    suppress_recording: bool,
) -> Result<Value, (ExitCode, &'static str, String)> {
    if let Err(message) = store::validate_session_id(id) {
        return Err((ExitCode::Usage, "usage", message));
    }
    if !session_dir.is_dir() || !session_dir.join(store::STATE_FILE).is_file() {
        return Err((
            ExitCode::Environment,
            "not_found",
            format!("session `{id}` does not exist; run `da session start` first"),
        ));
    }
    let state = store::load_state(session_dir)
        .map_err(|msg| (ExitCode::Environment, "environment", msg))?;
    let mut env_names = state.env_names.clone();
    if let Some(reason_text) = reason {
        env_names.extend(case::env_references(&Value::String(
            reason_text.to_string(),
        )));
    }
    let secrets = store::secrets_from_env_names(&env_names);
    let now = store::now_ms();
    // Pausing while privacy mode is already active must not silently disable it.
    let privacy_mode = suppress_recording || store::privacy_active(session_dir);
    let flag =
        store::write_pause_flag_with_privacy(session_dir, reason, now, privacy_mode, &secrets)
            .map_err(|msg| (ExitCode::Environment, "environment", secrets.redact(&msg)))?;

    if let Ok(_lock) = SessionLock::try_acquire(session_dir, id)
        && let Ok(mut locked_state) = store::load_state(session_dir)
    {
        locked_state.paused_for_human = true;
        locked_state.paused_reason = flag.reason.clone();
        locked_state.paused_at_ms = Some(flag.paused_at_ms);
        locked_state.privacy_mode = flag.privacy_mode;
        locked_state.last_active_ms = now;
        let _ = store::save_state(session_dir, &locked_state, &secrets);
        // `update_preview_paused` itself refuses to touch `preview.json` while
        // privacy mode is active, so `suppress_recording: true` performs zero
        // preview writes during the pause call.
        let _ =
            store::update_preview_paused(session_dir, true, flag.reason.as_deref(), now, &secrets);
    }

    let mut payload = json!({
        "ok": true,
        "session_id": id,
        "paused_for_human": true,
        "privacy_mode": flag.privacy_mode,
        "paused_at_ms": flag.paused_at_ms,
    });
    if let Some(reason_text) = &flag.reason {
        payload["paused_reason"] = Value::String(reason_text.clone());
    }
    let meta_path = session_dir.join(store::PREVIEW_META_FILE);
    if meta_path.is_file() && !flag.privacy_mode {
        payload["preview_path"] =
            Value::String(paths::display(&session_dir.join(store::PREVIEW_IMAGE_FILE)));
        payload["preview_meta_path"] = Value::String(paths::display(&meta_path));
    }
    Ok(secrets.redact_json(&payload))
}

/// Toggles privacy mode for an existing session without changing the human
/// pause state. While privacy mode is active, `steps.jsonl`, `preview.png` and
/// `preview.json` are never written.
pub fn set_privacy_session_dir(
    session_dir: &Path,
    id: &str,
    enabled: bool,
) -> Result<Value, (ExitCode, &'static str, String)> {
    if let Err(message) = store::validate_session_id(id) {
        return Err((ExitCode::Usage, "usage", message));
    }
    if !session_dir.is_dir() || !session_dir.join(store::STATE_FILE).is_file() {
        return Err((
            ExitCode::Environment,
            "not_found",
            format!("session `{id}` does not exist; run `da session start` first"),
        ));
    }
    let state = store::load_state(session_dir)
        .map_err(|msg| (ExitCode::Environment, "environment", msg))?;
    let secrets = store::secrets_from_env_names(&state.env_names);
    let flag = store::set_privacy_flag(session_dir, enabled)
        .map_err(|msg| (ExitCode::Environment, "environment", secrets.redact(&msg)))?;
    let paused_for_human = flag.paused_for_human || state.paused_for_human;
    if let Ok(_lock) = SessionLock::try_acquire(session_dir, id)
        && let Ok(mut locked_state) = store::load_state(session_dir)
    {
        locked_state.privacy_mode = enabled;
        locked_state.last_active_ms = store::now_ms();
        let _ = store::save_state(session_dir, &locked_state, &secrets);
    }
    let mut payload = json!({
        "ok": true,
        "session_id": id,
        "privacy_mode": flag.privacy_mode,
        "paused_for_human": paused_for_human,
    });
    if let Some(reason_text) = &flag.reason
        && flag.paused_for_human
    {
        payload["paused_reason"] = Value::String(reason_text.clone());
    }
    Ok(secrets.redact_json(&payload))
}

/// Clears `paused_for_human` for an existing session directory so agent steps
/// can proceed again. Privacy mode automatically clears on resume.
pub fn resume_session_dir(
    session_dir: &Path,
    id: &str,
) -> Result<Value, (ExitCode, &'static str, String)> {
    resume_session_dir_with_privacy(session_dir, id, false)
}

/// Clears `paused_for_human` and either clears privacy mode (the default) or
/// keeps it active when `keep_privacy` is true.
pub fn resume_session_dir_with_privacy(
    session_dir: &Path,
    id: &str,
    keep_privacy: bool,
) -> Result<Value, (ExitCode, &'static str, String)> {
    if let Err(message) = store::validate_session_id(id) {
        return Err((ExitCode::Usage, "usage", message));
    }
    if !session_dir.is_dir() || !session_dir.join(store::STATE_FILE).is_file() {
        return Err((
            ExitCode::Environment,
            "not_found",
            format!("session `{id}` does not exist; run `da session start` first"),
        ));
    }
    let _lock = SessionLock::try_acquire(session_dir, id).map_err(|err| match err {
        LockError::Busy(msg) => (ExitCode::Environment, "busy", msg),
        LockError::Io(msg) => (ExitCode::Environment, "environment", msg),
    })?;
    let mut state = store::load_state(session_dir)
        .map_err(|msg| (ExitCode::Environment, "environment", msg))?;
    let secrets = store::secrets_from_env_names(&state.env_names);
    let now = store::now_ms();
    state.paused_for_human = false;
    state.paused_reason = None;
    state.paused_at_ms = None;
    state.privacy_mode = keep_privacy;
    state.last_active_ms = now;
    invalidate_frozen_context(session_dir, &mut state);
    // Persist `state.json` before clearing `paused.json` so the fail-closed
    // `privacy_active` check never sees a half-transitioned session.
    store::save_state(session_dir, &state, &secrets)
        .map_err(|msg| (ExitCode::Environment, "environment", secrets.redact(&msg)))?;
    if keep_privacy {
        let _ = store::write_pause_state_flag(session_dir, false, None, now, true)
            .map_err(|msg| (ExitCode::Environment, "environment", secrets.redact(&msg)))?;
    } else {
        store::clear_pause_flag(session_dir)
            .map_err(|msg| (ExitCode::Environment, "environment", secrets.redact(&msg)))?;
        let _ = store::update_preview_paused(session_dir, false, None, now, &secrets);
    }

    let mut payload = json!({
        "ok": true,
        "session_id": state.id,
        "paused_for_human": false,
        "privacy_mode": state.privacy_mode,
    });
    let meta_path = session_dir.join(store::PREVIEW_META_FILE);
    if meta_path.is_file() && !state.privacy_mode {
        payload["preview_path"] =
            Value::String(paths::display(&session_dir.join(store::PREVIEW_IMAGE_FILE)));
        payload["preview_meta_path"] = Value::String(paths::display(&meta_path));
    }
    Ok(secrets.redact_json(&payload))
}

fn handle_pause(sessions_dir: &Path, id: &str, reason: Option<&str>) -> SessionResponse {
    if let Err(message) = store::validate_session_id(id) {
        return error_response(ExitCode::Usage, "usage", message);
    }
    let session_dir = sessions_dir.join(id);
    match pause_session_dir(&session_dir, id, reason) {
        Ok(payload) => SessionResponse {
            exit_code: ExitCode::Success,
            payload,
            raw_yaml: None,
            raw_text: None,
        },
        Err((code, kind, message)) => error_response(code, kind, message),
    }
}

fn handle_resume(sessions_dir: &Path, id: &str) -> SessionResponse {
    if let Err(message) = store::validate_session_id(id) {
        return error_response(ExitCode::Usage, "usage", message);
    }
    let session_dir = sessions_dir.join(id);
    match resume_session_dir(&session_dir, id) {
        Ok(payload) => SessionResponse {
            exit_code: ExitCode::Success,
            payload,
            raw_yaml: None,
            raw_text: None,
        },
        Err((code, kind, message)) => error_response(code, kind, message),
    }
}

fn sync_pause_from_disk(session_dir: &Path, state: &mut SessionState, secrets: &Secrets) -> bool {
    if let Some(flag) = store::read_pause_flag(session_dir) {
        if !state.paused_for_human {
            state.paused_for_human = true;
            state.paused_reason = flag.reason.clone();
            state.paused_at_ms = Some(flag.paused_at_ms);
            state.last_active_ms = store::now_ms();
            let _ = store::save_state(session_dir, state, secrets);
            let _ = store::update_preview_paused(
                session_dir,
                true,
                flag.reason.as_deref(),
                state.last_active_ms,
                secrets,
            );
        }
        return true;
    }
    if state.paused_for_human {
        return true;
    }
    // Privacy mode can be toggled independently of the human pause. Any agent
    // operation that reaches here is refused while privacy mode is active so
    // no input or frame is written during human credential entry.
    if store::privacy_active(session_dir) {
        if !state.privacy_mode {
            state.privacy_mode = true;
            let _ = store::save_state(session_dir, state, secrets);
        }
        return true;
    }
    false
}

fn paused_rejection_response(state: &SessionState, secrets: &Secrets) -> SessionResponse {
    if !state.paused_for_human && state.privacy_mode {
        let message = format!(
            "session `{}` is in privacy mode; disable it with `da session resume {}` or `POST /privacy` {{\"enabled\": false}} to continue",
            state.id, state.id
        );
        return SessionResponse {
            exit_code: ExitCode::TestFailure,
            payload: secrets.redact_json(&json!({
                "ok": false,
                "session_id": state.id,
                "paused_for_human": false,
                "privacy_mode": true,
                "error": {
                    "kind": "privacy_mode",
                    "message": message,
                }
            })),
            raw_yaml: None,
            raw_text: None,
        };
    }
    let message = match &state.paused_reason {
        Some(reason) if !reason.is_empty() => format!(
            "session `{}` is paused for human takeover ({reason}); call `da session resume {}` or MCP `resume` to continue",
            state.id, state.id
        ),
        _ => format!(
            "session `{}` is paused for human takeover; call `da session resume {}` or MCP `resume` to continue",
            state.id, state.id
        ),
    };
    let mut payload = json!({
        "ok": false,
        "session_id": state.id,
        "paused_for_human": true,
        "privacy_mode": state.privacy_mode,
        "error": {
            "kind": "paused_for_human",
            "message": message,
        }
    });
    if let Some(reason) = &state.paused_reason {
        payload["paused_reason"] = Value::String(reason.clone());
    }
    SessionResponse {
        exit_code: ExitCode::TestFailure,
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: None,
    }
}

#[derive(Debug, Default)]
struct PreviewOutcome {
    preview_path: Option<String>,
    preview_meta_path: Option<String>,
    preview_error: Option<String>,
}

impl PreviewOutcome {
    fn apply_to_payload(&self, payload: &mut Value) {
        if let Some(path) = &self.preview_path {
            payload["preview_path"] = Value::String(path.clone());
        }
        if let Some(meta_path) = &self.preview_meta_path {
            payload["preview_meta_path"] = Value::String(meta_path.clone());
        }
        if let Some(err) = &self.preview_error {
            payload["preview_error"] = Value::String(err.clone());
        }
    }
}

/// Maps a mutating UI step name to the persistent session kind that owns its
/// masked visual surface.
///
/// Read-only actions (`browser.read`, `desktop.read`, `android.read`,
/// `android.dump`, `*.screenshot`, `*.save_state`, clipboard steps) and
/// teardown actions (`*.close`) do not rewrite `preview.png`/`preview.json`.
fn preview_driver_kind(action: &str) -> Option<&'static str> {
    match action {
        "browser.open"
        | "browser.click"
        | "browser.type"
        | "browser.select"
        | "browser.upload"
        | "browser.press"
        | "browser.wait"
        | "browser.set_cookies"
        | "browser.switch_tab"
        | "browser.switch_context"
        | "browser.close_context"
        | "browser.scroll"
        | "browser.hover"
        | "browser.drag" => Some("browser"),
        "desktop.launch" | "desktop.attach" | "desktop.click" | "desktop.type"
        | "desktop.press" | "desktop.wait" | "desktop.scroll" | "desktop.hover"
        | "desktop.drag" => Some("desktop"),
        "android.launch" | "android.tap" | "android.tap_on" | "android.swipe" | "android.press"
        | "android.input_text" | "android.wait" => Some("android"),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn maybe_write_preview_frame(
    session_dir: &Path,
    state: &SessionState,
    record: &StepRecord,
    report: &StepReport,
    snapshot_kind: Option<&str>,
    snapshot: Option<&Value>,
    sessions: &mut Sessions,
    secrets: &Secrets,
) -> PreviewOutcome {
    if !state.preview_frames || state.privacy_mode || store::privacy_active(session_dir) {
        return PreviewOutcome::default();
    }
    let Some(driver_kind) = preview_driver_kind(&record.action) else {
        return PreviewOutcome::default();
    };
    if matches!(
        report.error.as_ref().map(|p| p.kind),
        Some(ProblemKind::Environment)
    ) {
        return PreviewOutcome::default();
    }
    let capture = match sessions.collect_masked_viewport_capture_for(driver_kind) {
        Ok(Some(cap)) => cap,
        Ok(None) => return PreviewOutcome::default(),
        Err(err) => {
            return PreviewOutcome {
                preview_error: Some(secrets.redact(&err)),
                ..Default::default()
            };
        }
    };
    let matching_snapshot = snapshot.filter(|_| snapshot_kind == Some(driver_kind));
    let url = matching_snapshot
        .and_then(|s| s.get("url").and_then(Value::as_str))
        .or_else(|| {
            report
                .result
                .as_ref()
                .and_then(|r| r.get("url").and_then(Value::as_str))
        })
        .map(|s| secrets.redact(s));
    let title = matching_snapshot
        .and_then(|s| s.get("title").and_then(Value::as_str))
        .or_else(|| {
            report
                .result
                .as_ref()
                .and_then(|r| r.get("title").and_then(Value::as_str))
        })
        .map(|s| secrets.redact(s));
    let updated_at_ms = store::now_ms();
    let mut meta = json!({
        "schema_version": 1,
        "session_id": state.id,
        "driver": driver_kind,
        "url": url,
        "title": title,
        "viewport": {
            "width": capture.width,
            "height": capture.height,
        },
        "step_seq": record.index,
        "action": record.action,
        "target_bounds": record.target_bounds,
        "status": record.status,
        "paused_for_human": state.paused_for_human,
        "updated_at_ms": updated_at_ms,
    });
    if let Some(reason) = &state.paused_reason
        && state.paused_for_human
    {
        meta["paused_reason"] = Value::String(secrets.redact(reason));
    }
    match store::write_preview_frame(session_dir, &capture.png, &meta, secrets) {
        Ok((img_path, meta_path)) => PreviewOutcome {
            preview_path: Some(paths::display(&img_path)),
            preview_meta_path: Some(paths::display(&meta_path)),
            preview_error: None,
        },
        Err(err) => PreviewOutcome {
            preview_error: Some(secrets.redact(&err)),
            ..Default::default()
        },
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ModelBackend {
    Builtin(BuiltinModelSpec),
    Hook(ModelHookSpec),
}

/// Resolves a standalone model backend (used by `da repair`) without a persisted
/// `SessionState`, applying CLI overrides and `DA_MODEL*` environment fallbacks
/// while registering referenced env secrets for redaction.
pub(crate) fn resolve_standalone_model_backend(
    hook_override: Option<&ModelHookSpec>,
    model_override: Option<&BuiltinModelSpec>,
    secrets: &mut Secrets,
) -> Result<ModelBackend, (ExitCode, &'static str, String)> {
    if hook_override.is_some() && model_override.is_some() {
        return Err((
            ExitCode::Usage,
            "usage",
            "pass either `--model-hook` or `--model`, not both".to_string(),
        ));
    }

    if let Some(hook) = hook_override {
        if hook.command.trim().is_empty() {
            return Err((
                ExitCode::Usage,
                "usage",
                "model hook executable path must not be empty".to_string(),
            ));
        }
        let command = case::expand_env(&hook.command, secrets).map_err(|msg| {
            (
                ExitCode::InvalidCase,
                "invalid_input",
                secrets.redact(&format!("model hook command: {msg}")),
            )
        })?;
        let mut args = Vec::with_capacity(hook.args.len());
        for arg in &hook.args {
            let expanded = case::expand_env(arg, secrets).map_err(|msg| {
                (
                    ExitCode::InvalidCase,
                    "invalid_input",
                    secrets.redact(&format!("model hook argument: {msg}")),
                )
            })?;
            args.push(expanded);
        }
        return Ok(ModelBackend::Hook(ModelHookSpec { command, args }));
    }

    let spec = if let Some(model) = model_override {
        let mut merged = model.clone();
        if let Some(raw_effort) = &merged.reasoning_effort {
            merged.reasoning_effort = Some(
                validate_reasoning_effort(raw_effort)
                    .map_err(|msg| (ExitCode::Usage, "usage", msg))?,
            );
        }
        merged
    } else if let Some(mut env_model) = builtin_model_from_env() {
        if let Some(raw_effort) = &env_model.reasoning_effort {
            env_model.reasoning_effort = Some(
                validate_reasoning_effort(raw_effort)
                    .map_err(|msg| (ExitCode::Usage, "usage", msg))?,
            );
        }
        env_model
    } else {
        return Err((
            ExitCode::Usage,
            "usage",
            "no model configured for `da repair`; pass `--model <MODEL>` or `--model-hook <EXECUTABLE>`, or set `DA_MODEL`"
                .to_string(),
        ));
    };

    validate_builtin_model(&spec).map_err(|msg| (ExitCode::Usage, "usage", msg))?;
    let mut env_names = BTreeSet::new();
    collect_builtin_model_env_names(&spec, &mut env_names);
    for name in &env_names {
        if let Ok(value) = std::env::var(name) {
            secrets.record(&value);
        }
    }
    Ok(ModelBackend::Builtin(spec))
}

/// Validates a built-in `genai` model specification without making network requests.
pub fn validate_builtin_model(spec: &BuiltinModelSpec) -> Result<(), String> {
    #[cfg(feature = "ai")]
    {
        model_ai::validate_spec(spec)
    }
    #[cfg(not(feature = "ai"))]
    {
        let _ = spec;
        Err(
            "this build was compiled without the `ai` feature; rebuild with `--features ai` or use `--model-hook` / `--hook`"
                .to_string(),
        )
    }
}

/// Collects environment variable names referenced by a [`BuiltinModelSpec`] for secret redaction.
pub fn collect_builtin_model_env_names(spec: &BuiltinModelSpec, env_names: &mut BTreeSet<String>) {
    #[cfg(feature = "ai")]
    {
        model_ai::collect_env_names(spec, env_names);
    }
    #[cfg(not(feature = "ai"))]
    {
        if let Some(endpoint) = &spec.endpoint {
            env_names.extend(case::env_references(&Value::String(endpoint.clone())));
        }
        if let Some(key_env) = &spec.api_key_env {
            let trimmed = key_env.trim();
            if !trimmed.is_empty() {
                env_names.insert(trimmed.to_string());
            }
        }
    }
}

/// Reads the `DA_MODEL` environment fallback configuration when present and non-empty.
pub fn builtin_model_from_env() -> Option<BuiltinModelSpec> {
    let model = std::env::var("DA_MODEL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    let read_opt = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let coord_mode = read_opt("DA_MODEL_COORD_MODE").and_then(|raw| CoordMode::parse(&raw).ok());
    Some(BuiltinModelSpec {
        model,
        adapter: read_opt("DA_MODEL_ADAPTER"),
        endpoint: read_opt("DA_MODEL_ENDPOINT"),
        api_key_env: read_opt("DA_MODEL_API_KEY_ENV"),
        reasoning_effort: read_opt("DA_MODEL_REASONING_EFFORT"),
        coord_mode,
    })
}

fn resolve_model_backend(
    hook_override: Option<&ModelHookSpec>,
    model_override: Option<&BuiltinModelSpec>,
    reasoning_effort_override: Option<&str>,
    state: &mut SessionState,
    secrets: &mut Secrets,
) -> Result<ModelBackend, Box<SessionResponse>> {
    let normalized_effort = match reasoning_effort_override {
        Some(raw) => Some(
            validate_reasoning_effort(raw)
                .map_err(|msg| Box::new(error_response(ExitCode::Usage, "usage", msg)))?,
        ),
        None => None,
    };
    if hook_override.is_some() && model_override.is_some() {
        return Err(Box::new(error_response(
            ExitCode::Usage,
            "usage",
            "pass either `--hook` or `--model`, not both",
        )));
    }
    if hook_override.is_some() && normalized_effort.is_some() {
        return Err(Box::new(error_response(
            ExitCode::Usage,
            "usage",
            "`--reasoning-effort` applies only to the built-in `--model`, not `--hook`",
        )));
    }

    if let Some(hook) = hook_override {
        return expand_hook_spec(hook, state, secrets).map(ModelBackend::Hook);
    }
    if let Some(model) = model_override {
        let mut merged = model.clone();
        if let Some(effort) = normalized_effort {
            merged.reasoning_effort = Some(effort);
        } else if let Some(raw_effort) = &merged.reasoning_effort {
            merged.reasoning_effort = Some(
                validate_reasoning_effort(raw_effort)
                    .map_err(|msg| Box::new(error_response(ExitCode::Usage, "usage", msg)))?,
            );
        }
        return prepare_builtin_model(&merged, state, secrets).map(ModelBackend::Builtin);
    }
    if let Some(hook) = state.model_hook.clone() {
        if normalized_effort.is_some() {
            return Err(Box::new(error_response(
                ExitCode::Usage,
                "usage",
                "`--reasoning-effort` applies only to built-in `--model` backends, not sessions configured with `--model-hook`",
            )));
        }
        return expand_hook_spec(&hook, state, secrets).map(ModelBackend::Hook);
    }
    if let Some(mut model) = state.model.clone() {
        if let Some(effort) = normalized_effort {
            model.reasoning_effort = Some(effort);
        }
        return prepare_builtin_model(&model, state, secrets).map(ModelBackend::Builtin);
    }
    if let Some(mut env_model) = builtin_model_from_env() {
        if let Some(effort) = normalized_effort {
            env_model.reasoning_effort = Some(effort);
        } else if let Some(raw_effort) = &env_model.reasoning_effort {
            env_model.reasoning_effort = Some(
                validate_reasoning_effort(raw_effort)
                    .map_err(|msg| Box::new(error_response(ExitCode::Usage, "usage", msg)))?,
            );
        }
        return prepare_builtin_model(&env_model, state, secrets).map(ModelBackend::Builtin);
    }

    Err(Box::new(error_response(
        ExitCode::Usage,
        "usage",
        format!(
            "no model configured for session `{}`; pass `--model <MODEL>` or `--hook <EXECUTABLE>`, set `DA_MODEL`, or configure `--model` / `--model-hook` on `da session start`",
            state.id
        ),
    )))
}

fn expand_hook_spec(
    raw: &ModelHookSpec,
    state: &mut SessionState,
    secrets: &mut Secrets,
) -> Result<ModelHookSpec, Box<SessionResponse>> {
    if raw.command.trim().is_empty() {
        return Err(Box::new(error_response(
            ExitCode::Usage,
            "usage",
            "model hook executable path must not be empty",
        )));
    }
    state
        .env_names
        .extend(case::env_references(&json!([&raw.command, &raw.args])));
    *secrets = store::secrets_from_env_names(&state.env_names);

    let command = case::expand_env(&raw.command, secrets).map_err(|msg| {
        Box::new(error_response(
            ExitCode::InvalidCase,
            "invalid_input",
            secrets.redact(&format!("model hook command: {msg}")),
        ))
    })?;
    let mut args = Vec::with_capacity(raw.args.len());
    for arg in &raw.args {
        let expanded = case::expand_env(arg, secrets).map_err(|msg| {
            Box::new(error_response(
                ExitCode::InvalidCase,
                "invalid_input",
                secrets.redact(&format!("model hook argument: {msg}")),
            ))
        })?;
        args.push(expanded);
    }
    Ok(ModelHookSpec { command, args })
}

fn prepare_builtin_model(
    spec: &BuiltinModelSpec,
    state: &mut SessionState,
    secrets: &mut Secrets,
) -> Result<BuiltinModelSpec, Box<SessionResponse>> {
    if let Err(msg) = validate_builtin_model(spec) {
        return Err(Box::new(error_response(ExitCode::Usage, "usage", msg)));
    }
    collect_builtin_model_env_names(spec, &mut state.env_names);
    *secrets = store::secrets_from_env_names(&state.env_names);
    Ok(spec.clone())
}

#[cfg(not(feature = "ai"))]
fn ai_feature_disabled_error(spec: &BuiltinModelSpec) -> HookError {
    HookError::Usage(format!(
        "model `{}` requires a build with the `ai` feature; rebuild with `--features ai` or use `--hook`",
        spec.model
    ))
}

pub(crate) fn invoke_select_ref(
    backend: &ModelBackend,
    timeout_ms: u64,
    params: SelectRefParams<'_>,
    secrets: &mut Secrets,
) -> Result<SelectRefOutcome, HookError> {
    match backend {
        ModelBackend::Hook(hook) => model_hook::call_select_ref(hook, timeout_ms, params, secrets),
        #[cfg(feature = "ai")]
        ModelBackend::Builtin(spec) => model_ai::call_select_ref(spec, timeout_ms, params, secrets),
        #[cfg(not(feature = "ai"))]
        ModelBackend::Builtin(spec) => Err(ai_feature_disabled_error(spec)),
    }
}

pub(crate) fn invoke_locate(
    backend: &ModelBackend,
    timeout_ms: u64,
    params: LocateParams<'_>,
    secrets: &mut Secrets,
) -> Result<LocateOutcome, HookError> {
    match backend {
        ModelBackend::Hook(hook) => model_hook::call_locate(hook, timeout_ms, params, secrets),
        #[cfg(feature = "ai")]
        ModelBackend::Builtin(spec) => model_ai::call_locate(spec, timeout_ms, params, secrets),
        #[cfg(not(feature = "ai"))]
        ModelBackend::Builtin(spec) => Err(ai_feature_disabled_error(spec)),
    }
}

fn invoke_judge(
    backend: &ModelBackend,
    timeout_ms: u64,
    params: JudgeParams<'_>,
    secrets: &mut Secrets,
) -> Result<JudgeOutcome, HookError> {
    match backend {
        ModelBackend::Hook(hook) => model_hook::call_judge(hook, timeout_ms, params, secrets),
        #[cfg(feature = "ai")]
        ModelBackend::Builtin(spec) => model_ai::call_judge(spec, timeout_ms, params, secrets),
        #[cfg(not(feature = "ai"))]
        ModelBackend::Builtin(spec) => Err(ai_feature_disabled_error(spec)),
    }
}

fn invoke_extract(
    backend: &ModelBackend,
    timeout_ms: u64,
    params: ExtractParams<'_>,
    secrets: &mut Secrets,
) -> Result<model_hook::ExtractOutcome, HookError> {
    match backend {
        ModelBackend::Hook(hook) => model_hook::call_extract(hook, timeout_ms, params, secrets),
        #[cfg(feature = "ai")]
        ModelBackend::Builtin(spec) => model_ai::call_extract(spec, timeout_ms, params, secrets),
        #[cfg(not(feature = "ai"))]
        ModelBackend::Builtin(spec) => Err(ai_feature_disabled_error(spec)),
    }
}

fn invoke_act_step_with_extras(
    backend: &ModelBackend,
    timeout_ms: u64,
    params: ActStepParams<'_>,
    extras: &ActStepExtras<'_>,
    secrets: &mut Secrets,
) -> Result<model_hook::ActStepOutcome, HookError> {
    match backend {
        ModelBackend::Hook(hook) => {
            model_hook::call_act_step_with_extras(hook, timeout_ms, params, extras, secrets)
        }
        #[cfg(feature = "ai")]
        ModelBackend::Builtin(spec) => {
            model_ai::call_act_step_with_extras(spec, timeout_ms, params, extras, secrets)
        }
        #[cfg(not(feature = "ai"))]
        ModelBackend::Builtin(spec) => Err(ai_feature_disabled_error(spec)),
    }
}

pub(crate) fn invoke_optimize(
    backend: &ModelBackend,
    timeout_ms: u64,
    params: model_hook::OptimizeParams<'_>,
    secrets: &mut Secrets,
) -> Result<model_hook::OptimizeModelOutcome, HookError> {
    match backend {
        ModelBackend::Hook(hook) => model_hook::call_optimize(hook, timeout_ms, params, secrets),
        #[cfg(feature = "ai")]
        ModelBackend::Builtin(spec) => model_ai::call_optimize(spec, timeout_ms, params, secrets),
        #[cfg(not(feature = "ai"))]
        ModelBackend::Builtin(spec) => Err(ai_feature_disabled_error(spec)),
    }
}

pub(crate) fn build_at_value(
    session_kind: &str,
    x: f64,
    y: f64,
    width: u32,
    height: u32,
) -> (Value, Value, Value, Value) {
    let viewport = json!({
        "width": width,
        "height": height,
    });
    let bounds_field = if session_kind == "desktop" {
        "window"
    } else {
        "viewport"
    };
    let x_val = if session_kind == "desktop" {
        json!(x.round() as i64)
    } else {
        coordinate_json_number(x)
    };
    let y_val = if session_kind == "desktop" {
        json!(y.round() as i64)
    } else {
        coordinate_json_number(y)
    };
    let mut at_map = Map::new();
    at_map.insert("x".to_string(), x_val.clone());
    at_map.insert("y".to_string(), y_val.clone());
    at_map.insert(bounds_field.to_string(), viewport.clone());
    (viewport, Value::Object(at_map), x_val, y_val)
}

fn detach_and_persist_handles(
    session_dir: &Path,
    state: &mut SessionState,
    mut sessions: Sessions,
    secrets: &Secrets,
) -> Vec<String> {
    let detached = sessions.detach_all();
    state.handles = detached.handles;
    state.last_active_ms = store::now_ms();
    let _ = store::save_state(session_dir, state, secrets);
    detached.errors
}

fn coordinate_json_number(value: f64) -> Value {
    let whole = value as i64;
    if value == whole as f64 {
        json!(whole)
    } else {
        serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number)
    }
}

struct ModelDiagnosticSpec<'a> {
    index: usize,
    action: &'a str,
    raw_args: Value,
    status: &'a str,
    error: Option<String>,
    used_ref: Option<String>,
    synthesized_locator: Option<Value>,
    fragile: bool,
    observed_viewport: Option<Value>,
    started_at_ms: u64,
    duration_ms: u64,
    result: Value,
}

fn build_model_diagnostic_record(spec: ModelDiagnosticSpec<'_>, audit: &ModelAudit) -> StepRecord {
    StepRecord {
        index: spec.index,
        action: spec.action.to_string(),
        raw_args: spec.raw_args,
        redacted_args: false,
        expect: Vec::new(),
        save: BTreeMap::new(),
        optional: false,
        status: spec.status.to_string(),
        error: spec.error,
        used_ref: spec.used_ref,
        synthesized_locator: spec.synthesized_locator,
        fragile: spec.fragile,
        observed_viewport: spec.observed_viewport,
        started_at_ms: spec.started_at_ms,
        duration_ms: spec.duration_ms,
        result: Some(spec.result),
        target_bounds: None,
        model: Some(audit.model.clone()),
        latency_ms: Some(audit.latency_ms),
        usage: audit.usage.clone(),
        trace_id: audit.trace_id.clone(),
        confidence: audit.confidence,
        origin: None,
    }
}

fn state_observations(state: &SessionState) -> Vec<Observation> {
    state
        .observe
        .iter()
        .map(|obs| Observation {
            name: obs.name.clone(),
            kind: obs.kind.clone(),
            args: obs.raw_args.clone(),
            location: Location::UNKNOWN,
            args_location: Location::UNKNOWN,
        })
        .collect()
}

fn handle_select_ref(req: SelectRefRequest, registry: &Registry) -> SessionResponse {
    if req.query.trim().is_empty() {
        return error_response(ExitCode::Usage, "usage", "`--query` must not be empty");
    }
    if req.timeout_ms == 0 {
        return error_response(
            ExitCode::Usage,
            "usage",
            "`--timeout-ms` must be at least 1",
        );
    }

    let (session_dir, _lock, mut state) = match acquire_existing(&req.sessions_dir, &req.id) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };

    state
        .env_names
        .extend(case::env_references(&Value::String(req.query.clone())));
    if let Some(act) = &req.act {
        if let Some(with_raw) = &act.with_raw
            && let Ok(parsed) = case::parse_json_value(with_raw)
        {
            state.env_names.extend(case::env_references(&parsed));
        }
        for (_, v) in &act.args {
            state
                .env_names
                .extend(case::env_references(&Value::String(v.clone())));
        }
    }

    let mut secrets = store::secrets_from_env_names(&state.env_names);
    if sync_pause_from_disk(&session_dir, &mut state, &secrets) {
        return paused_rejection_response(&state, &secrets);
    }
    if req.act.is_some() {
        invalidate_frozen_context(&session_dir, &mut state);
    }
    let backend = match resolve_model_backend(
        req.hook_override.as_ref(),
        req.model_override.as_ref(),
        req.reasoning_effort_override.as_deref(),
        &mut state,
        &mut secrets,
    ) {
        Ok(backend) => backend,
        Err(resp) => return *resp,
    };
    let expanded_query = match case::expand_env(&req.query, &mut secrets) {
        Ok(q) => q,
        Err(msg) => {
            return error_response(
                ExitCode::InvalidCase,
                "invalid_input",
                secrets.redact(&format!("`--query`: {msg}")),
            );
        }
    };

    // Fast path: reuse frozen snapshot candidates when read-only and unscoped.
    if req.act.is_none()
        && state.context_frozen
        && req.scope_ref.is_none()
        && req.max_depth.is_none()
        && req.max_nodes.is_none()
        && let Ok(Some((frozen, _))) = store::load_frozen_context(&session_dir)
        && let Some(snapshot) = frozen.snapshot
    {
        let started_at_ms = store::now_ms();
        let session_kind = frozen.session_kind;
        let candidates = model_hook::extract_snapshot_candidates(&snapshot);
        if candidates.is_empty() {
            return error_response(
                ExitCode::TestFailure,
                "execution",
                "frozen snapshot contains no addressable element refs; use `da session locate` for surfaces without accessibility nodes",
            );
        }
        let outcome = match invoke_select_ref(
            &backend,
            req.timeout_ms,
            SelectRefParams {
                session_id: &state.id,
                session_kind: &session_kind,
                query: &expanded_query,
                candidates: &candidates,
            },
            &mut secrets,
        ) {
            Ok(outcome) => outcome,
            Err(hook_err) => {
                let (code, kind, msg) = hook_err.into_code_and_kind();
                return error_response(code, kind, secrets.redact(&msg));
            }
        };
        let chosen_candidate = candidates
            .iter()
            .find(|c| c.get("ref").and_then(Value::as_str) == Some(outcome.selected_ref.as_str()))
            .cloned();
        let diag_duration_ms = store::now_ms().saturating_sub(started_at_ms);
        let diag_result = json!({
            "ref": outcome.selected_ref,
            "candidate": chosen_candidate,
            "from_frozen_context": true,
            "confidence": outcome.audit.confidence,
            "model": outcome.audit.model,
            "latency_ms": outcome.audit.latency_ms,
            "usage": outcome.audit.usage,
            "trace_id": outcome.audit.trace_id,
        });
        let existing_steps = store::load_steps(&session_dir).unwrap_or_default();
        let diag_record = build_model_diagnostic_record(
            ModelDiagnosticSpec {
                index: existing_steps.len() + 1,
                action: STEP_ACTION_SELECT_REF,
                raw_args: json!({ "query": secrets.redact(&req.query) }),
                status: "passed",
                error: None,
                used_ref: Some(outcome.selected_ref.clone()),
                synthesized_locator: None,
                fragile: false,
                observed_viewport: None,
                started_at_ms,
                duration_ms: diag_duration_ms,
                result: diag_result,
            },
            &outcome.audit,
        );
        state.last_active_ms = store::now_ms();
        if let Err(err) = store::append_step(&session_dir, &diag_record, &secrets) {
            return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
        }
        if let Err(err) = store::save_state(&session_dir, &state, &secrets) {
            return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
        }
        let mut payload = json!({
            "ok": true,
            "session_id": state.id,
            "session_kind": session_kind,
            "paused_for_human": state.paused_for_human,
            "from_frozen_context": true,
            "ref": outcome.selected_ref,
            "candidate": chosen_candidate,
            "confidence": outcome.audit.confidence,
            "model": outcome.audit.model,
            "latency_ms": outcome.audit.latency_ms,
            "usage": outcome.audit.usage,
            "trace_id": outcome.audit.trace_id,
        });
        if let Some(reason) = frozen.local_only_reason {
            payload["local_only"] = json!(true);
            payload["local_only_reason"] = json!(reason);
        }
        return SessionResponse {
            exit_code: ExitCode::Success,
            payload: secrets.redact_json(&payload),
            raw_yaml: None,
            raw_text: None,
        };
    }

    let effective_registry = match resolve_target_session_registry(&state.plugins, registry) {
        Ok(reg) => reg,
        Err((code, kind, message)) => return error_response(code, kind, secrets.redact(&message)),
    };

    let mut sessions =
        match reattach_sessions(&state, &req.base_directory, effective_registry.as_ref()) {
            Ok(sessions) => sessions,
            Err(message) => {
                return error_response(
                    ExitCode::Environment,
                    "environment",
                    secrets.redact(&message),
                );
            }
        };

    let started_at_ms = store::now_ms();
    let (session_kind, snapshot) = match sessions.collect_snapshot(
        req.scope_ref.as_deref(),
        req.max_depth,
        req.max_nodes,
    ) {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
            return error_response(
                ExitCode::Environment,
                "environment",
                "no active snapshot-capable session; run a browser or desktop step such as `browser.open` first",
            );
        }
        Err(message) => {
            let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
            let code = if message.contains("ref `") || message.contains("stale") {
                ExitCode::TestFailure
            } else {
                ExitCode::Environment
            };
            let kind = if code == ExitCode::TestFailure {
                "execution"
            } else {
                "environment"
            };
            return error_response(code, kind, secrets.redact(&message));
        }
    };

    let candidates = model_hook::extract_snapshot_candidates(&snapshot);
    if candidates.is_empty() {
        let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
        return error_response(
            ExitCode::TestFailure,
            "execution",
            "active snapshot contains no addressable element refs; use `da session locate` for surfaces without accessibility nodes",
        );
    }

    let outcome = match invoke_select_ref(
        &backend,
        req.timeout_ms,
        SelectRefParams {
            session_id: &state.id,
            session_kind: &session_kind,
            query: &expanded_query,
            candidates: &candidates,
        },
        &mut secrets,
    ) {
        Ok(outcome) => outcome,
        Err(hook_err) => {
            let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
            let (code, kind, msg) = hook_err.into_code_and_kind();
            return error_response(code, kind, secrets.redact(&msg));
        }
    };

    let synth_target = match sessions.synthesize_ref(Some(&session_kind), &outcome.selected_ref) {
        Ok(Some((_, target))) => Some(target),
        Ok(None) => None,
        Err(message) => {
            let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
            return error_response(
                ExitCode::Environment,
                "environment",
                secrets.redact(&message),
            );
        }
    };

    let chosen_candidate = candidates
        .iter()
        .find(|c| c.get("ref").and_then(Value::as_str) == Some(&outcome.selected_ref))
        .cloned()
        .unwrap_or(Value::Null);

    let synth_locator = synth_target.as_ref().map(|t| t.locator.clone());
    let synth_fragile = synth_target.as_ref().is_some_and(|t| t.fragile);
    let diag_duration_ms = store::now_ms().saturating_sub(started_at_ms);

    let diag_result = json!({
        "ref": outcome.selected_ref,
        "candidate": chosen_candidate,
        "synthesized_locator": synth_locator,
        "fragile": synth_fragile,
        "confidence": outcome.audit.confidence,
        "model": outcome.audit.model,
        "latency_ms": outcome.audit.latency_ms,
        "usage": outcome.audit.usage,
        "trace_id": outcome.audit.trace_id,
    });

    let mut existing_steps = store::load_steps(&session_dir).unwrap_or_default();
    let diag_record = build_model_diagnostic_record(
        ModelDiagnosticSpec {
            index: existing_steps.len() + 1,
            action: STEP_ACTION_SELECT_REF,
            raw_args: json!({ "query": secrets.redact(&req.query) }),
            status: "passed",
            error: None,
            used_ref: Some(outcome.selected_ref.clone()),
            synthesized_locator: synth_locator.clone(),
            fragile: synth_fragile,
            observed_viewport: None,
            started_at_ms,
            duration_ms: diag_duration_ms,
            result: diag_result,
        },
        &outcome.audit,
    );

    let mut act_report_opt: Option<(StepReport, Option<Value>, StepRecord)> = None;
    let mut act_preview = PreviewOutcome::default();
    if let Some(act_spec) = req.act {
        let mut pairs = act_spec.args;
        if !pairs.iter().any(|(k, _)| k == "ref") {
            pairs.insert(0, ("ref".to_string(), outcome.selected_ref.clone()));
        }
        let step = match build_step_from_flags(
            effective_registry.as_ref(),
            &act_spec.action,
            act_spec.with_raw.as_deref(),
            &pairs,
            &act_spec.save,
        ) {
            Ok(step) => step,
            Err(message) => {
                let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                return error_response(
                    ExitCode::InvalidCase,
                    "invalid_input",
                    secrets.redact(&message),
                );
            }
        };
        state.env_names.extend(case::env_references(&step.args));
        let act_started_ms = store::now_ms();
        let observations = state_observations(&state);
        let report = runner::run_single_step_with_observations(
            &step,
            &observations,
            effective_registry.as_ref(),
            &mut state.vars,
            &mut secrets,
            &mut sessions,
        );
        let step_meta = sessions.take_step_metadata();
        let mut synthesis = extract_synthesis(&step, &step_meta);
        if synthesis.synthesized_locator.is_none() {
            synthesis.synthesized_locator = synth_locator.clone();
            synthesis.fragile = synth_fragile;
        }
        let (post_snap_kind, post_snap) = if !matches!(
            report.error.as_ref().map(|p| p.kind),
            Some(ProblemKind::Environment)
        ) {
            match sessions.collect_step_snapshot().ok().flatten() {
                Some((k, s)) => (Some(k), Some(s)),
                None => (None, None),
            }
        } else {
            (None, None)
        };
        let mut step_rec = build_step_record(
            existing_steps.len() + 2,
            &step,
            &report,
            effective_registry.as_ref(),
            act_started_ms,
            synthesis,
        );
        step_rec.model = Some(outcome.audit.model.clone());
        step_rec.latency_ms = Some(outcome.audit.latency_ms);
        step_rec.usage = outcome.audit.usage.clone();
        step_rec.trace_id = outcome.audit.trace_id.clone();
        step_rec.confidence = outcome.audit.confidence;
        act_preview = maybe_write_preview_frame(
            &session_dir,
            &state,
            &step_rec,
            &report,
            post_snap_kind.as_deref(),
            post_snap.as_ref(),
            &mut sessions,
            &secrets,
        );
        act_report_opt = Some((report, post_snap, step_rec));
    }

    let local_only_reason = sessions.local_only_reason();
    let detached = sessions.detach_all();
    state.handles = detached.handles;
    state.last_active_ms = store::now_ms();

    if let Err(err) = store::append_step(&session_dir, &diag_record, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }
    existing_steps.push(diag_record);

    let mut exit_code = if detached.errors.is_empty() {
        ExitCode::Success
    } else {
        ExitCode::Environment
    };
    let mut ok = detached.errors.is_empty();

    let mut payload = json!({
        "ok": ok,
        "session_id": state.id,
        "session_kind": session_kind,
        "paused_for_human": state.paused_for_human,
        "ref": outcome.selected_ref,
        "candidate": chosen_candidate,
        "synthesized_locator": synth_locator,
        "fragile": synth_fragile,
        "confidence": outcome.audit.confidence,
        "model": outcome.audit.model,
        "latency_ms": outcome.audit.latency_ms,
        "usage": outcome.audit.usage,
        "trace_id": outcome.audit.trace_id,
    });
    act_preview.apply_to_payload(&mut payload);

    if let Some((report, post_snap, step_rec)) = act_report_opt {
        if let Err(err) = store::append_step(&session_dir, &step_rec, &secrets) {
            return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
        }
        let step_ok = matches!(report.status, StepStatus::Passed | StepStatus::Skipped);
        ok = ok && step_ok;
        if !step_ok {
            exit_code = exit_code_for_step(&report);
        }
        payload["ok"] = json!(ok);
        payload["step"] = output::step_json(&report);
        if let Some(snap) = post_snap {
            payload["snapshot"] = snap;
        }
    }

    if let Err(err) = store::save_state(&session_dir, &state, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }

    if !detached.errors.is_empty() {
        payload["detach_errors"] = json!(detached.errors);
    }
    if let Some(reason) = local_only_reason {
        payload["local_only"] = json!(true);
        payload["local_only_reason"] = json!(reason);
    }

    SessionResponse {
        exit_code,
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DeepThinkCrop {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) scale: f64,
    /// Stage-1 candidate center inside this crop, normalized to `0..=1000`.
    pub(crate) stage1_rel_x: f64,
    pub(crate) stage1_rel_y: f64,
    /// True when viewport boundary clamping shifted the Stage-1 target away from the crop center.
    pub(crate) edge_clamped: bool,
}

impl DeepThinkCrop {
    /// Builds the compact [`CropAnchor`] forwarded to Stage-2 prompting.
    pub(crate) fn crop_anchor(&self) -> CropAnchor {
        CropAnchor {
            rel_x_1000: self.stage1_rel_x.round().clamp(0.0, 1000.0) as u16,
            rel_y_1000: self.stage1_rel_y.round().clamp(0.0, 1000.0) as u16,
            edge_clamped: self.edge_clamped,
        }
    }
}

/// Returns `true` when Stage-2 zoomed refinement is worthwhile for a Stage-1 target.
///
/// Large panels or cards that already span a substantial fraction of the viewport in both
/// dimensions lose surrounding context when cropped without gaining meaningful detail,
/// whereas narrow icons, text cursors, and thin full-width list rows remain eligible.
pub(crate) fn should_run_deep_think_stage2(
    vp_w: u32,
    vp_h: u32,
    stage1_bbox: Option<[f64; 4]>,
) -> bool {
    let Some([x1, y1, x2, y2]) = stage1_bbox else {
        return true;
    };
    let w = f64::from(vp_w.max(1));
    let h = f64::from(vp_h.max(1));
    let frac_w = (x2 - x1).abs() / w;
    let frac_h = (y2 - y1).abs() / h;
    !(frac_w >= 0.30 && frac_h >= 0.25) && (frac_w * frac_h) < 0.15
}

/// Computes the Stage-2 zoomed CDP crop rectangle centered on Stage-1 `(cx, cy)`
/// (expanded from Stage-1 `bbox` when available) and clamped strictly inside
/// the logical viewport `[0, vp_w] x [0, vp_h]`.
pub(crate) fn compute_deep_think_crop(
    vp_w: u32,
    vp_h: u32,
    cx: f64,
    cy: f64,
    stage1_bbox: Option<[f64; 4]>,
) -> DeepThinkCrop {
    let w = f64::from(vp_w.max(1));
    let h = f64::from(vp_h.max(1));
    let (crop_w_f, crop_h_f) = match stage1_bbox {
        Some([x1, y1, x2, y2]) => {
            let bw = (x2 - x1).abs().max(16.0);
            let bh = (y2 - y1).abs().max(16.0);
            let min_w = (w * 0.45).clamp(320.0_f64.min(w), 640.0_f64.min(w));
            let min_h = (h * 0.38).clamp(280.0_f64.min(h), 420.0_f64.min(h));
            let max_w = (w * 0.65).max(min_w).min(w);
            let max_h = (h * 0.55).max(min_h).min(h);
            (
                (bw * 6.0).clamp(min_w, max_w),
                (bh * 6.0).clamp(min_h, max_h),
            )
        }
        None => (
            (w * 0.45).clamp(320.0_f64.min(w), 640.0_f64.min(w)),
            (h * 0.40).clamp(280.0_f64.min(h), 420.0_f64.min(h)),
        ),
    };
    let crop_w = (crop_w_f.round() as u32).clamp(1, vp_w.max(1));
    let crop_h = (crop_h_f.round() as u32).clamp(1, vp_h.max(1));
    let max_x = (w - f64::from(crop_w)).max(0.0);
    let max_y = (h - f64::from(crop_h)).max(0.0);
    let raw_crop_x = cx - f64::from(crop_w) / 2.0;
    let raw_crop_y = cy - f64::from(crop_h) / 2.0;
    let edge_clamped =
        raw_crop_x < 0.0 || raw_crop_x > max_x || raw_crop_y < 0.0 || raw_crop_y > max_y;
    let crop_x = raw_crop_x.clamp(0.0, max_x).floor();
    let crop_y = raw_crop_y.clamp(0.0, max_y).floor();
    let stage1_rel_x = ((cx - crop_x) / f64::from(crop_w) * 1000.0).clamp(0.0, 1000.0);
    let stage1_rel_y = ((cy - crop_y) / f64::from(crop_h) * 1000.0).clamp(0.0, 1000.0);
    DeepThinkCrop {
        x: crop_x,
        y: crop_y,
        width: crop_w,
        height: crop_h,
        scale: 2.0,
        stage1_rel_x,
        stage1_rel_y,
        edge_clamped,
    }
}

/// Maps Stage-2 coordinates decoded in `region`'s raster pixel space (`region_w x region_h`)
/// back into logical viewport coordinates inside `[0, vp_w] x [0, vp_h]`.
pub(crate) fn map_deep_think_stage2(
    viewport: (u32, u32),
    crop: DeepThinkCrop,
    region_size: (u32, u32),
    stage2_point: (f64, f64),
    stage2_bbox: Option<[f64; 4]>,
) -> (f64, f64, Option<[f64; 4]>) {
    let (vp_w, vp_h) = viewport;
    let (region_w, region_h) = region_size;
    let (stage2_x, stage2_y) = stage2_point;
    let inv_x = f64::from(crop.width) / f64::from(region_w.max(1));
    let inv_y = f64::from(crop.height) / f64::from(region_h.max(1));
    let max_x = (f64::from(vp_w) - 0.001).max(0.0);
    let max_y = (f64::from(vp_h) - 0.001).max(0.0);
    let final_x = (crop.x + stage2_x * inv_x).clamp(0.0, max_x);
    let final_y = (crop.y + stage2_y * inv_y).clamp(0.0, max_y);
    let final_bbox = stage2_bbox.map(|[bx1, by1, bx2, by2]| {
        [
            (crop.x + bx1 * inv_x).clamp(0.0, f64::from(vp_w)),
            (crop.y + by1 * inv_y).clamp(0.0, f64::from(vp_h)),
            (crop.x + bx2 * inv_x).clamp(0.0, f64::from(vp_w)),
            (crop.y + by2 * inv_y).clamp(0.0, f64::from(vp_h)),
        ]
    });
    (final_x, final_y, final_bbox)
}

#[allow(clippy::too_many_lines)]
fn handle_locate(req: LocateRequest, registry: &Registry) -> SessionResponse {
    if req.query.trim().is_empty() {
        return error_response(ExitCode::Usage, "usage", "`--query` must not be empty");
    }
    if req.timeout_ms == 0 {
        return error_response(
            ExitCode::Usage,
            "usage",
            "`--timeout-ms` must be at least 1",
        );
    }

    let (session_dir, _lock, mut state) = match acquire_existing(&req.sessions_dir, &req.id) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };

    state
        .env_names
        .extend(case::env_references(&Value::String(req.query.clone())));
    let mut secrets = store::secrets_from_env_names(&state.env_names);
    if sync_pause_from_disk(&session_dir, &mut state, &secrets) {
        return paused_rejection_response(&state, &secrets);
    }
    if req.click {
        invalidate_frozen_context(&session_dir, &mut state);
    }
    let backend = match resolve_model_backend(
        req.hook_override.as_ref(),
        req.model_override.as_ref(),
        req.reasoning_effort_override.as_deref(),
        &mut state,
        &mut secrets,
    ) {
        Ok(backend) => backend,
        Err(resp) => return *resp,
    };
    let expanded_query = match case::expand_env(&req.query, &mut secrets) {
        Ok(q) => q,
        Err(msg) => {
            return error_response(
                ExitCode::InvalidCase,
                "invalid_input",
                secrets.redact(&format!("`--query`: {msg}")),
            );
        }
    };

    let coord_mode = req.coord_mode.unwrap_or_default();
    let started_at_ms = store::now_ms();

    // Fast path: reuse frozen masked screenshot for read-only, single-stage, non-SoM locate.
    if !req.click
        && !req.deep_think
        && !req.som
        && state.context_frozen
        && let Ok(Some((frozen, Some(capture)))) = store::load_frozen_context(&session_dir)
    {
        let session_kind = frozen.session_kind;
        let outcome = match invoke_locate(
            &backend,
            req.timeout_ms,
            LocateParams {
                session_id: &state.id,
                session_kind: &session_kind,
                query: &expanded_query,
                masked_png: &capture.png,
                width: capture.width,
                height: capture.height,
                coord_mode,
                som_marks: None,
                crop_hint: None,
                crop_anchor: None,
            },
            &mut secrets,
        ) {
            Ok(outcome) => outcome,
            Err(hook_err) => {
                let (code, kind, msg) = hook_err.into_code_and_kind();
                return error_response(code, kind, secrets.redact(&msg));
            }
        };
        let diag_duration_ms = store::now_ms().saturating_sub(started_at_ms);
        let existing_steps = store::load_steps(&session_dir).unwrap_or_default();
        let Some(target) = outcome.target else {
            let reason = outcome
                .refusal_reason
                .unwrap_or_else(|| "target not found on screen".to_string());
            let viewport = json!({ "width": capture.width, "height": capture.height });
            let diag_result = json!({
                "found": false,
                "reason": reason,
                "viewport": viewport,
                "coord_mode": outcome.effective_coord_mode.as_str(),
                "from_frozen_context": true,
                "confidence": outcome.audit.confidence,
                "model": outcome.audit.model,
                "latency_ms": outcome.audit.latency_ms,
                "usage": outcome.audit.usage,
                "trace_id": outcome.audit.trace_id,
            });
            let diag_record = build_model_diagnostic_record(
                ModelDiagnosticSpec {
                    index: existing_steps.len() + 1,
                    action: STEP_ACTION_LOCATE,
                    raw_args: json!({ "query": secrets.redact(&req.query) }),
                    status: "failed",
                    error: Some(reason.clone()),
                    used_ref: None,
                    synthesized_locator: None,
                    fragile: false,
                    observed_viewport: Some(viewport.clone()),
                    started_at_ms,
                    duration_ms: diag_duration_ms,
                    result: diag_result,
                },
                &outcome.audit,
            );
            state.last_active_ms = store::now_ms();
            if let Err(err) = store::append_step(&session_dir, &diag_record, &secrets) {
                return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
            }
            if let Err(err) = store::save_state(&session_dir, &state, &secrets) {
                return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
            }
            let mut payload = json!({
                "ok": false,
                "found": false,
                "reason": reason,
                "session_id": state.id,
                "session_kind": session_kind,
                "paused_for_human": state.paused_for_human,
                "from_frozen_context": true,
                "viewport": viewport,
                "coord_mode": outcome.effective_coord_mode.as_str(),
                "confidence": outcome.audit.confidence,
                "model": outcome.audit.model,
                "latency_ms": outcome.audit.latency_ms,
                "usage": outcome.audit.usage,
                "trace_id": outcome.audit.trace_id,
            });
            if let Some(reason) = frozen.local_only_reason {
                payload["local_only"] = json!(true);
                payload["local_only_reason"] = json!(reason);
            }
            return SessionResponse {
                exit_code: ExitCode::TestFailure,
                payload: secrets.redact_json(&payload),
                raw_yaml: None,
                raw_text: None,
            };
        };
        let (viewport, at_value, x_val, y_val) = build_at_value(
            &session_kind,
            target.x,
            target.y,
            capture.width,
            capture.height,
        );
        let diag_result = json!({
            "found": true,
            "x": x_val,
            "y": y_val,
            "viewport": viewport,
            "at": at_value,
            "synthesized_locator": Value::Null,
            "fragile": true,
            "coord_mode": outcome.effective_coord_mode.as_str(),
            "bbox": target.bbox,
            "from_frozen_context": true,
            "confidence": outcome.audit.confidence,
            "model": outcome.audit.model,
            "latency_ms": outcome.audit.latency_ms,
            "usage": outcome.audit.usage,
            "trace_id": outcome.audit.trace_id,
        });
        let diag_record = build_model_diagnostic_record(
            ModelDiagnosticSpec {
                index: existing_steps.len() + 1,
                action: STEP_ACTION_LOCATE,
                raw_args: json!({ "query": secrets.redact(&req.query) }),
                status: "passed",
                error: None,
                used_ref: None,
                synthesized_locator: None,
                fragile: true,
                observed_viewport: Some(viewport.clone()),
                started_at_ms,
                duration_ms: diag_duration_ms,
                result: diag_result,
            },
            &outcome.audit,
        );
        state.last_active_ms = store::now_ms();
        if let Err(err) = store::append_step(&session_dir, &diag_record, &secrets) {
            return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
        }
        if let Err(err) = store::save_state(&session_dir, &state, &secrets) {
            return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
        }
        let mut payload = json!({
            "ok": true,
            "found": true,
            "session_id": state.id,
            "session_kind": session_kind,
            "paused_for_human": state.paused_for_human,
            "from_frozen_context": true,
            "x": x_val,
            "y": y_val,
            "viewport": viewport,
            "at": at_value,
            "synthesized_locator": Value::Null,
            "fragile": true,
            "coord_mode": outcome.effective_coord_mode.as_str(),
            "confidence": outcome.audit.confidence,
            "model": outcome.audit.model,
            "latency_ms": outcome.audit.latency_ms,
            "usage": outcome.audit.usage,
            "trace_id": outcome.audit.trace_id,
        });
        if let Some(bbox) = target.bbox {
            payload["bbox"] = json!(bbox);
        }
        if let Some(reason) = frozen.local_only_reason {
            payload["local_only"] = json!(true);
            payload["local_only_reason"] = json!(reason);
        }
        return SessionResponse {
            exit_code: ExitCode::Success,
            payload: secrets.redact_json(&payload),
            raw_yaml: None,
            raw_text: None,
        };
    }

    let effective_registry = match resolve_target_session_registry(&state.plugins, registry) {
        Ok(reg) => reg,
        Err((code, kind, message)) => return error_response(code, kind, secrets.redact(&message)),
    };

    let mut sessions =
        match reattach_sessions(&state, &req.base_directory, effective_registry.as_ref()) {
            Ok(sessions) => sessions,
            Err(message) => {
                return error_response(
                    ExitCode::Environment,
                    "environment",
                    secrets.redact(&message),
                );
            }
        };

    let (session_kind, capture, som_marks): (
        String,
        MaskedViewportCapture,
        Option<Vec<MaskedSomMark>>,
    ) = if req.som {
        match sessions.collect_masked_som_capture() {
            Ok(Some((kind, som))) => (kind, som.capture, Some(som.marks)),
            Ok(None) => match sessions.collect_masked_viewport_capture() {
                Ok(Some((kind, cap))) => (kind, cap, None),
                Ok(None) => {
                    let _ =
                        detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                    return error_response(
                        ExitCode::Environment,
                        "environment",
                        "no active visual session; run `browser.open`, `desktop.launch`, or `android.launch` before `da session locate`",
                    );
                }
                Err(message) => {
                    let _ =
                        detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                    return error_response(
                        ExitCode::Environment,
                        "environment",
                        secrets.redact(&message),
                    );
                }
            },
            Err(message) => {
                let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                return error_response(
                    ExitCode::Environment,
                    "environment",
                    secrets.redact(&message),
                );
            }
        }
    } else {
        match sessions.collect_masked_viewport_capture() {
            Ok(Some((kind, cap))) => (kind, cap, None),
            Ok(None) => {
                let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                return error_response(
                    ExitCode::Environment,
                    "environment",
                    "no active visual session; run `browser.open`, `desktop.launch`, or `android.launch` before `da session locate`",
                );
            }
            Err(message) => {
                let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                return error_response(
                    ExitCode::Environment,
                    "environment",
                    secrets.redact(&message),
                );
            }
        }
    };

    let stage1 = match invoke_locate(
        &backend,
        req.timeout_ms,
        LocateParams {
            session_id: &state.id,
            session_kind: &session_kind,
            query: &expanded_query,
            masked_png: &capture.png,
            width: capture.width,
            height: capture.height,
            coord_mode,
            som_marks: som_marks.as_deref(),
            crop_hint: None,
            crop_anchor: None,
        },
        &mut secrets,
    ) {
        Ok(outcome) => outcome,
        Err(hook_err) => {
            let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
            let (code, kind, msg) = hook_err.into_code_and_kind();
            return error_response(code, kind, secrets.redact(&msg));
        }
    };

    let mut deep_think_meta: Option<Value> = None;
    let outcome = match stage1.target {
        None => {
            if req.deep_think {
                deep_think_meta = Some(json!({
                    "stages": 1,
                    "reason": "not_found",
                }));
            }
            stage1
        }
        Some(pt1)
            if req.deep_think
                && pt1.som_id.is_none()
                && should_run_deep_think_stage2(capture.width, capture.height, pt1.bbox) =>
        {
            let crop =
                compute_deep_think_crop(capture.width, capture.height, pt1.x, pt1.y, pt1.bbox);
            let anchor = crop.crop_anchor();
            match sessions.collect_masked_region_capture_for(
                &session_kind,
                crop.x,
                crop.y,
                crop.width,
                crop.height,
                crop.scale,
            ) {
                Ok(Some(region)) => {
                    let stage2 = match invoke_locate(
                        &backend,
                        req.timeout_ms,
                        LocateParams {
                            session_id: &state.id,
                            session_kind: &session_kind,
                            query: &expanded_query,
                            masked_png: &region.png,
                            width: region.width,
                            height: region.height,
                            coord_mode,
                            som_marks: None,
                            crop_hint: Some("zoomed_region"),
                            crop_anchor: Some(anchor),
                        },
                        &mut secrets,
                    ) {
                        Ok(outcome) => outcome,
                        Err(hook_err) => {
                            let _ = detach_and_persist_handles(
                                &session_dir,
                                &mut state,
                                sessions,
                                &secrets,
                            );
                            let (code, kind, msg) = hook_err.into_code_and_kind();
                            return error_response(code, kind, secrets.redact(&msg));
                        }
                    };
                    let merged_audit = ModelAudit {
                        model: stage2.audit.model,
                        confidence: stage2.audit.confidence.or(stage1.audit.confidence),
                        latency_ms: stage1
                            .audit
                            .latency_ms
                            .saturating_add(stage2.audit.latency_ms),
                        usage: merge_usage(stage1.audit.usage, stage2.audit.usage.as_ref()),
                        trace_id: stage2.audit.trace_id.or(stage1.audit.trace_id),
                    };
                    let mut dt_obj = json!({
                        "stages": 2,
                        "scale": crop.scale,
                        "edge_clamped": crop.edge_clamped,
                        "stage1": { "x": pt1.x, "y": pt1.y },
                        "stage1_in_crop": {
                            "x_1000": anchor.rel_x_1000,
                            "y_1000": anchor.rel_y_1000,
                        },
                        "crop": {
                            "x": crop.x,
                            "y": crop.y,
                            "width": crop.width,
                            "height": crop.height,
                            "image_width": region.width,
                            "image_height": region.height,
                        },
                    });
                    match stage2.target {
                        Some(pt2) => {
                            let (final_x, final_y, final_bbox) = map_deep_think_stage2(
                                (capture.width, capture.height),
                                crop,
                                (region.width, region.height),
                                (pt2.x, pt2.y),
                                pt2.bbox,
                            );
                            deep_think_meta = Some(dt_obj);
                            LocateOutcome {
                                target: Some(LocatedPoint {
                                    x: final_x,
                                    y: final_y,
                                    bbox: final_bbox,
                                    som_id: None,
                                }),
                                refusal_reason: None,
                                effective_coord_mode: stage2.effective_coord_mode,
                                audit: merged_audit,
                            }
                        }
                        None => {
                            dt_obj["stage2_refused"] = json!(true);
                            deep_think_meta = Some(dt_obj);
                            LocateOutcome {
                                target: None,
                                refusal_reason: stage2.refusal_reason,
                                effective_coord_mode: stage2.effective_coord_mode,
                                audit: merged_audit,
                            }
                        }
                    }
                }
                Ok(None) => {
                    deep_think_meta = Some(json!({
                        "stages": 1,
                        "fallback": "region_capture_unsupported",
                    }));
                    stage1
                }
                Err(message) => {
                    let _ =
                        detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                    return error_response(
                        ExitCode::Environment,
                        "environment",
                        secrets.redact(&message),
                    );
                }
            }
        }
        Some(pt1) => {
            if req.deep_think {
                let reason = if pt1.som_id.is_some() {
                    "som_matched"
                } else {
                    "target_already_large"
                };
                deep_think_meta = Some(json!({
                    "stages": 1,
                    "reason": reason,
                }));
            }
            stage1
        }
    };

    let existing_steps = store::load_steps(&session_dir).unwrap_or_default();
    let mut raw_args = Map::new();
    raw_args.insert(
        "query".to_string(),
        Value::String(secrets.redact(&req.query)),
    );
    if req.deep_think {
        raw_args.insert("deep_think".to_string(), Value::Bool(true));
    }
    if req.som {
        raw_args.insert("som".to_string(), Value::Bool(true));
    }
    if let Some(mode) = req.coord_mode {
        raw_args.insert(
            "coord_mode".to_string(),
            Value::String(mode.as_str().to_string()),
        );
    }

    let Some(target) = outcome.target else {
        let reason = outcome
            .refusal_reason
            .unwrap_or_else(|| "target not found on screen".to_string());
        let viewport = json!({ "width": capture.width, "height": capture.height });
        let diag_duration_ms = store::now_ms().saturating_sub(started_at_ms);
        let mut diag_result = json!({
            "found": false,
            "reason": reason,
            "viewport": viewport,
            "coord_mode": outcome.effective_coord_mode.as_str(),
            "confidence": outcome.audit.confidence,
            "model": outcome.audit.model,
            "latency_ms": outcome.audit.latency_ms,
            "usage": outcome.audit.usage,
            "trace_id": outcome.audit.trace_id,
        });
        if let Some(marks) = &som_marks {
            diag_result["som_marks_count"] = json!(marks.len());
        }
        if let Some(dt) = &deep_think_meta {
            diag_result["deep_think"] = dt.clone();
        }
        let diag_record = build_model_diagnostic_record(
            ModelDiagnosticSpec {
                index: existing_steps.len() + 1,
                action: STEP_ACTION_LOCATE,
                raw_args: Value::Object(raw_args),
                status: "failed",
                error: Some(reason.clone()),
                used_ref: None,
                synthesized_locator: None,
                fragile: false,
                observed_viewport: Some(viewport.clone()),
                started_at_ms,
                duration_ms: diag_duration_ms,
                result: diag_result,
            },
            &outcome.audit,
        );
        let local_only_reason = sessions.local_only_reason();
        let detached = sessions.detach_all();
        state.handles = detached.handles;
        state.last_active_ms = store::now_ms();
        if let Err(err) = store::append_step(&session_dir, &diag_record, &secrets) {
            return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
        }
        if let Err(err) = store::save_state(&session_dir, &state, &secrets) {
            return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
        }
        let mut payload = json!({
            "ok": false,
            "found": false,
            "reason": reason,
            "session_id": state.id,
            "session_kind": session_kind,
            "paused_for_human": state.paused_for_human,
            "viewport": viewport,
            "coord_mode": outcome.effective_coord_mode.as_str(),
            "confidence": outcome.audit.confidence,
            "model": outcome.audit.model,
            "latency_ms": outcome.audit.latency_ms,
            "usage": outcome.audit.usage,
            "trace_id": outcome.audit.trace_id,
        });
        if let Some(marks) = &som_marks {
            payload["som_marks_count"] = json!(marks.len());
        }
        if let Some(dt) = deep_think_meta {
            payload["deep_think"] = dt;
        }
        if !detached.errors.is_empty() {
            payload["detach_errors"] = json!(detached.errors);
        }
        if let Some(reason) = local_only_reason {
            payload["local_only"] = json!(true);
            payload["local_only_reason"] = json!(reason);
        }
        return SessionResponse {
            exit_code: ExitCode::TestFailure,
            payload: secrets.redact_json(&payload),
            raw_yaml: None,
            raw_text: None,
        };
    };

    let synth_target = match sessions.synthesize_at_point(Some(&session_kind), target.x, target.y) {
        Ok(Some((_, target))) => Some(target),
        Ok(None) => None,
        Err(message) => {
            let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
            return error_response(
                ExitCode::Environment,
                "environment",
                secrets.redact(&message),
            );
        }
    };

    let (viewport, at_value, x_val, y_val) = build_at_value(
        &session_kind,
        target.x,
        target.y,
        capture.width,
        capture.height,
    );

    let synth_locator = synth_target.as_ref().map(|t| t.locator.clone());
    let fragile = match &synth_target {
        Some(t) => t.fragile,
        None => true,
    };
    let diag_duration_ms = store::now_ms().saturating_sub(started_at_ms);

    let mut diag_result = json!({
        "found": true,
        "x": x_val,
        "y": y_val,
        "viewport": viewport,
        "at": at_value,
        "synthesized_locator": synth_locator,
        "fragile": fragile,
        "coord_mode": outcome.effective_coord_mode.as_str(),
        "confidence": outcome.audit.confidence,
        "model": outcome.audit.model,
        "latency_ms": outcome.audit.latency_ms,
        "usage": outcome.audit.usage,
        "trace_id": outcome.audit.trace_id,
    });
    if let Some(bbox) = target.bbox {
        diag_result["bbox"] = json!(bbox);
    }
    if let Some(som_id) = target.som_id {
        diag_result["som_id"] = json!(som_id);
    }
    if let Some(marks) = &som_marks {
        diag_result["som_marks_count"] = json!(marks.len());
    }
    if let Some(dt) = &deep_think_meta {
        diag_result["deep_think"] = dt.clone();
    }

    let mut diag_record = build_model_diagnostic_record(
        ModelDiagnosticSpec {
            index: existing_steps.len() + 1,
            action: STEP_ACTION_LOCATE,
            raw_args: Value::Object(raw_args),
            status: "passed",
            error: None,
            used_ref: None,
            synthesized_locator: synth_locator.clone(),
            fragile,
            observed_viewport: Some(viewport.clone()),
            started_at_ms,
            duration_ms: diag_duration_ms,
            result: diag_result,
        },
        &outcome.audit,
    );
    let locate_bounds = json!({
        "x": x_val,
        "y": y_val,
        "width": 0,
        "height": 0,
        "point": { "x": x_val, "y": y_val },
        "viewport": viewport,
    });
    if crate::core::report::validate_target_bounds(&locate_bounds).is_ok() {
        diag_record.target_bounds = Some(locate_bounds);
    }

    let mut click_outcome_opt: Option<(StepReport, Option<Value>, StepRecord)> = None;
    let mut click_preview = PreviewOutcome::default();
    if req.click {
        let (step_json, fallback_synth) =
            if uses_mobile_tap_contract(effective_registry.as_ref(), &session_kind) {
                (
                    mobile_visual_tap_step_json(
                        effective_registry.as_ref(),
                        &session_kind,
                        target.x,
                        target.y,
                        synth_target.as_ref(),
                    ),
                    None,
                )
            } else {
                let click_action = if session_kind == "desktop" {
                    "desktop.click"
                } else {
                    "browser.click"
                };
                (
                    json!({
                        click_action: {
                            "at": at_value,
                        }
                    }),
                    synth_target.as_ref(),
                )
            };
        let step_text = step_json.to_string();
        let step = match case::parse_single_step(&step_text) {
            Ok(step) => step,
            Err(message) => {
                let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                return error_response(
                    ExitCode::InvalidCase,
                    "invalid_input",
                    secrets.redact(&message),
                );
            }
        };
        let (report, post_snap_kind, post_snap, step_rec) = execute_synthesized_step(
            &step,
            existing_steps.len() + 2,
            Some(&viewport),
            fallback_synth,
            Some(&outcome.audit),
            effective_registry.as_ref(),
            &mut state,
            &mut secrets,
            &mut sessions,
        );
        click_preview = maybe_write_preview_frame(
            &session_dir,
            &state,
            &step_rec,
            &report,
            post_snap_kind.as_deref(),
            post_snap.as_ref(),
            &mut sessions,
            &secrets,
        );
        click_outcome_opt = Some((report, post_snap, step_rec));
    }

    let local_only_reason = sessions.local_only_reason();
    let detached = sessions.detach_all();
    state.handles = detached.handles;
    state.last_active_ms = store::now_ms();

    if let Err(err) = store::append_step(&session_dir, &diag_record, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }

    let mut exit_code = if detached.errors.is_empty() {
        ExitCode::Success
    } else {
        ExitCode::Environment
    };
    let mut ok = detached.errors.is_empty();

    let mut payload = json!({
        "ok": ok,
        "found": true,
        "session_id": state.id,
        "session_kind": session_kind,
        "paused_for_human": state.paused_for_human,
        "x": x_val,
        "y": y_val,
        "viewport": viewport,
        "at": at_value,
        "synthesized_locator": synth_locator,
        "fragile": fragile,
        "coord_mode": outcome.effective_coord_mode.as_str(),
        "confidence": outcome.audit.confidence,
        "model": outcome.audit.model,
        "latency_ms": outcome.audit.latency_ms,
        "usage": outcome.audit.usage,
        "trace_id": outcome.audit.trace_id,
    });
    if let Some(bbox) = target.bbox {
        payload["bbox"] = json!(bbox);
    }
    if let Some(som_id) = target.som_id {
        payload["som_id"] = json!(som_id);
    }
    if let Some(marks) = &som_marks {
        payload["som_marks_count"] = json!(marks.len());
    }
    if let Some(dt) = deep_think_meta {
        payload["deep_think"] = dt;
    }
    click_preview.apply_to_payload(&mut payload);

    if let Some((report, post_snap, step_rec)) = click_outcome_opt {
        if let Err(err) = store::append_step(&session_dir, &step_rec, &secrets) {
            return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
        }
        let step_ok = matches!(report.status, StepStatus::Passed | StepStatus::Skipped);
        ok = ok && step_ok;
        if !step_ok {
            exit_code = exit_code_for_step(&report);
        }
        payload["ok"] = json!(ok);
        payload["step"] = output::step_json(&report);
        if let Some(snap) = post_snap {
            payload["snapshot"] = snap;
        }
    }

    if let Err(err) = store::save_state(&session_dir, &state, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }

    if !detached.errors.is_empty() {
        payload["detach_errors"] = json!(detached.errors);
    }
    if let Some(reason) = local_only_reason {
        payload["local_only"] = json!(true);
        payload["local_only_reason"] = json!(reason);
    }

    SessionResponse {
        exit_code,
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_synthesized_step(
    step: &Step,
    step_index: usize,
    viewport_opt: Option<&Value>,
    fallback_synth: Option<&SynthesizedTarget>,
    audit: Option<&ModelAudit>,
    effective_registry: &Registry,
    state: &mut SessionState,
    secrets: &mut Secrets,
    sessions: &mut Sessions,
) -> (StepReport, Option<String>, Option<Value>, StepRecord) {
    let started_ms = store::now_ms();
    let observations = state_observations(state);
    let mut report = runner::run_single_step_with_observations(
        step,
        &observations,
        effective_registry,
        &mut state.vars,
        secrets,
        sessions,
    );
    let step_meta = sessions.take_step_metadata();
    let mut synthesis = extract_synthesis(step, &step_meta);
    if synthesis.synthesized_locator.is_none()
        && let Some(target) = fallback_synth
    {
        synthesis.synthesized_locator = Some(target.locator.clone());
        synthesis.fragile = target.fragile;
    }
    let (post_snap_kind, post_snap) = if !matches!(
        report.error.as_ref().map(|p| p.kind),
        Some(ProblemKind::Environment)
    ) {
        let step_driver_kind = step.action.split('.').next();
        let targeted_snap = match step_driver_kind {
            Some(driver_kind) if sessions.open_kinds().iter().any(|open| open == driver_kind) => {
                sessions
                    .collect_step_snapshot_for(driver_kind)
                    .map(|opt| opt.map(|snap| (driver_kind.to_string(), snap)))
            }
            _ => Ok(None),
        };
        let resolved_snap = match targeted_snap {
            Ok(Some(found)) => Ok(Some(found)),
            Ok(None) => sessions.collect_step_snapshot(),
            Err(err) => Err(err),
        };
        match resolved_snap {
            Ok(Some((k, s))) => (Some(k), Some(secrets.redact_json(&s))),
            Ok(None) => (None, None),
            Err(err) => {
                let redacted = secrets.redact(&err);
                if is_allowed_origins_error(&redacted)
                    && matches!(report.status, StepStatus::Passed | StepStatus::Skipped)
                {
                    for key in report.saved.keys() {
                        state.vars.remove(key);
                    }
                    report.saved.clear();
                    report.result = None;
                    report.status = StepStatus::Failed;
                    report.error = Some(crate::core::report::Problem {
                        kind: ProblemKind::Execution,
                        message: redacted,
                    });
                }
                (None, None)
            }
        }
    } else {
        (None, None)
    };
    let mut step_rec = build_step_record(
        step_index,
        step,
        &report,
        effective_registry,
        started_ms,
        synthesis,
    );
    if step_rec.observed_viewport.is_none()
        && let Some(vp) = viewport_opt
    {
        step_rec.observed_viewport = Some(vp.clone());
    }
    if let Some(audit) = audit {
        step_rec.model = Some(audit.model.clone());
        step_rec.latency_ms = Some(audit.latency_ms);
        step_rec.usage = audit.usage.clone();
        step_rec.trace_id = audit.trace_id.clone();
        step_rec.confidence = audit.confidence;
    }
    (report, post_snap_kind, post_snap, step_rec)
}

struct VisualContext {
    session_kind: String,
    snapshot: Option<Value>,
    masked_capture: Option<MaskedViewportCapture>,
    detach_errors: Vec<String>,
    local_only_reason: Option<String>,
    from_frozen_context: bool,
}

fn resolve_session_evidence(
    explicit: Option<&Value>,
    flag_name: &str,
    existing_steps: &[StepRecord],
    state: &SessionState,
    secrets: &mut Secrets,
) -> Result<Option<Value>, Box<SessionResponse>> {
    match explicit {
        Some(raw_ev) => match case::interpolate(raw_ev, &state.vars, secrets) {
            Ok(interpolated) => Ok(Some(secrets.redact_json(&interpolated))),
            Err(err) => Err(Box::new(error_response(
                ExitCode::InvalidCase,
                "invalid_input",
                secrets.redact(&format!("`{flag_name}`: {}", err.message)),
            ))),
        },
        None => {
            if existing_steps.is_empty() && state.vars.is_empty() {
                Ok(None)
            } else {
                let summarized: Vec<Value> = existing_steps
                    .iter()
                    .map(|rec| {
                        json!({
                            "index": rec.index,
                            "action": rec.action,
                            "status": rec.status,
                            "error": rec.error,
                            "result": rec.result,
                        })
                    })
                    .collect();
                Ok(Some(secrets.redact_json(&json!({
                    "steps": summarized,
                    "vars": state.vars,
                }))))
            }
        }
    }
}

fn capture_snapshot_and_screenshot(
    session_dir: &Path,
    state: &mut SessionState,
    base_directory: &Path,
    registry: &Registry,
    screenshot: bool,
    op_name: &str,
    secrets: &Secrets,
) -> Result<VisualContext, Box<SessionResponse>> {
    if state.context_frozen
        && let Ok(Some((frozen, frozen_capture))) = store::load_frozen_context(session_dir)
        && (!screenshot || frozen_capture.is_some())
    {
        return Ok(VisualContext {
            session_kind: frozen.session_kind,
            snapshot: frozen.snapshot,
            masked_capture: if screenshot { frozen_capture } else { None },
            detach_errors: Vec::new(),
            local_only_reason: frozen.local_only_reason,
            from_frozen_context: true,
        });
    }
    if screenshot && state.handles.is_empty() {
        return Err(Box::new(error_response(
            ExitCode::Environment,
            "environment",
            format!(
                "no active visual session; run `browser.open`, `desktop.launch`, or `android.launch` before calling `{op_name}` with `--screenshot`"
            ),
        )));
    }
    if state.handles.is_empty() {
        return Ok(VisualContext {
            session_kind: "session".to_string(),
            snapshot: None,
            masked_capture: None,
            detach_errors: Vec::new(),
            local_only_reason: None,
            from_frozen_context: false,
        });
    }

    let fallback_kind = state
        .handles
        .keys()
        .next()
        .cloned()
        .unwrap_or_else(|| "session".to_string());
    let effective_registry = resolve_target_session_registry(&state.plugins, registry).map_err(
        |(code, kind, message)| Box::new(error_response(code, kind, secrets.redact(&message))),
    )?;
    let mut sessions = reattach_sessions(state, base_directory, effective_registry.as_ref())
        .map_err(|message| {
            Box::new(error_response(
                ExitCode::Environment,
                "environment",
                secrets.redact(&message),
            ))
        })?;

    let snap_res = sessions.collect_snapshot(None, None, None);
    let cap_res = if screenshot {
        Some(sessions.collect_masked_viewport_capture())
    } else {
        None
    };
    let local_only_reason = sessions.local_only_reason();
    let detached = sessions.detach_all();
    state.handles = detached.handles;

    let (session_kind, snapshot, masked_capture) = if let Some(cap_result) = cap_res {
        match cap_result {
            Ok(Some((cap_kind, cap))) => {
                let (kind, snap) = match snap_res {
                    Ok(Some((kind, snap))) => (kind, Some(snap)),
                    Ok(None) | Err(_) => (cap_kind, None),
                };
                (kind, snap, Some(cap))
            }
            Ok(None) => {
                state.last_active_ms = store::now_ms();
                let _ = store::save_state(session_dir, state, secrets);
                return Err(Box::new(error_response(
                    ExitCode::Environment,
                    "environment",
                    "active session has no visual surface for `--screenshot`",
                )));
            }
            Err(message) => {
                state.last_active_ms = store::now_ms();
                let _ = store::save_state(session_dir, state, secrets);
                return Err(Box::new(error_response(
                    ExitCode::Environment,
                    "environment",
                    secrets.redact(&message),
                )));
            }
        }
    } else {
        let (kind, snap) = match snap_res {
            Ok(Some((kind, snap))) => (kind, Some(snap)),
            Err(message) if is_allowed_origins_error(&message) => {
                state.last_active_ms = store::now_ms();
                let _ = store::save_state(session_dir, state, secrets);
                return Err(Box::new(error_response(
                    ExitCode::Environment,
                    "environment",
                    secrets.redact(&message),
                )));
            }
            Ok(None) | Err(_) => (fallback_kind, None),
        };
        (kind, snap, None)
    };

    Ok(VisualContext {
        session_kind,
        snapshot,
        masked_capture,
        detach_errors: detached.errors,
        local_only_reason,
        from_frozen_context: false,
    })
}

fn is_allowed_origins_error(message: &str) -> bool {
    message.contains("allowed_origins")
}

fn validate_var_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.contains('=')
        || trimmed.contains('$')
        || trimmed.contains('{')
        || trimmed.contains('}')
    {
        return Err(format!("invalid `--save` variable name `{name}`"));
    }
    Ok(trimmed.to_string())
}

fn value_to_var_string(value: &Value, secrets: &Secrets) -> String {
    match value {
        Value::String(text) => secrets.redact(text),
        other => secrets.redact(&other.to_string()),
    }
}

fn handle_judge(req: JudgeRequest, registry: &Registry) -> SessionResponse {
    if req.rubric.trim().is_empty() {
        return error_response(ExitCode::Usage, "usage", "`--rubric` must not be empty");
    }
    if req.timeout_ms == 0 {
        return error_response(
            ExitCode::Usage,
            "usage",
            "`--timeout-ms` must be at least 1",
        );
    }

    let (session_dir, _lock, mut state) = match acquire_existing(&req.sessions_dir, &req.id) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };

    state
        .env_names
        .extend(case::env_references(&Value::String(req.rubric.clone())));
    if let Some(ev) = &req.evidence {
        state.env_names.extend(case::env_references(ev));
    }

    let mut secrets = store::secrets_from_env_names(&state.env_names);
    if sync_pause_from_disk(&session_dir, &mut state, &secrets) {
        return paused_rejection_response(&state, &secrets);
    }
    let backend = match resolve_model_backend(
        req.hook_override.as_ref(),
        req.model_override.as_ref(),
        req.reasoning_effort_override.as_deref(),
        &mut state,
        &mut secrets,
    ) {
        Ok(backend) => backend,
        Err(resp) => return *resp,
    };
    let expanded_rubric = match case::expand_env(&req.rubric, &mut secrets) {
        Ok(r) => r,
        Err(msg) => {
            return error_response(
                ExitCode::InvalidCase,
                "invalid_input",
                secrets.redact(&format!("`--rubric`: {msg}")),
            );
        }
    };

    let existing_steps = match store::load_steps(&session_dir) {
        Ok(steps) => steps,
        Err(message) => {
            return error_response(
                ExitCode::Environment,
                "environment",
                secrets.redact(&message),
            );
        }
    };

    let resolved_evidence = match resolve_session_evidence(
        req.evidence.as_ref(),
        "--evidence",
        &existing_steps,
        &state,
        &mut secrets,
    ) {
        Ok(ev) => ev,
        Err(resp) => return *resp,
    };

    let started_at_ms = store::now_ms();
    let visual = match capture_snapshot_and_screenshot(
        &session_dir,
        &mut state,
        &req.base_directory,
        registry,
        req.screenshot,
        "judge",
        &secrets,
    ) {
        Ok(v) => v,
        Err(resp) => return *resp,
    };

    let outcome = match invoke_judge(
        &backend,
        req.timeout_ms,
        JudgeParams {
            session_id: &state.id,
            session_kind: &visual.session_kind,
            rubric: &expanded_rubric,
            snapshot: visual.snapshot.as_ref(),
            evidence: resolved_evidence.as_ref(),
            masked_capture: visual.masked_capture.as_ref(),
        },
        &mut secrets,
    ) {
        Ok(outcome) => outcome,
        Err(hook_err) => {
            state.last_active_ms = store::now_ms();
            let _ = store::save_state(&session_dir, &state, &secrets);
            let (code, kind, msg) = hook_err.into_code_and_kind();
            return error_response(code, kind, secrets.redact(&msg));
        }
    };

    let duration_ms = store::now_ms().saturating_sub(started_at_ms);
    let diag_result = json!({
        "passed": outcome.passed,
        "rationale": outcome.rationale,
        "confidence": outcome.audit.confidence,
        "model": outcome.audit.model,
        "latency_ms": outcome.audit.latency_ms,
        "usage": outcome.audit.usage,
        "trace_id": outcome.audit.trace_id,
    });
    let raw_args = if req.screenshot {
        json!({ "rubric": secrets.redact(&req.rubric), "screenshot": true })
    } else {
        json!({ "rubric": secrets.redact(&req.rubric) })
    };
    let diag_record = build_model_diagnostic_record(
        ModelDiagnosticSpec {
            index: existing_steps.len() + 1,
            action: STEP_ACTION_JUDGE,
            raw_args,
            status: if outcome.passed { "passed" } else { "failed" },
            error: if outcome.passed {
                None
            } else {
                Some(outcome.rationale.clone())
            },
            used_ref: None,
            synthesized_locator: None,
            fragile: false,
            observed_viewport: visual.masked_capture.as_ref().map(|cap| {
                json!({
                    "width": cap.width,
                    "height": cap.height,
                })
            }),
            started_at_ms,
            duration_ms,
            result: diag_result,
        },
        &outcome.audit,
    );

    state.last_active_ms = store::now_ms();
    if let Err(err) = store::append_step(&session_dir, &diag_record, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }
    if let Err(err) = store::save_state(&session_dir, &state, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }

    let ok = outcome.passed && visual.detach_errors.is_empty();
    let exit_code = if !visual.detach_errors.is_empty() && outcome.passed {
        ExitCode::Environment
    } else if outcome.passed {
        ExitCode::Success
    } else {
        ExitCode::TestFailure
    };

    let mut payload = json!({
        "ok": ok,
        "session_id": state.id,
        "session_kind": visual.session_kind,
        "passed": outcome.passed,
        "rationale": outcome.rationale,
        "confidence": outcome.audit.confidence,
        "model": outcome.audit.model,
        "latency_ms": outcome.audit.latency_ms,
        "usage": outcome.audit.usage,
        "trace_id": outcome.audit.trace_id,
    });
    if visual.from_frozen_context {
        payload["from_frozen_context"] = json!(true);
    }
    if let Some(cap) = &visual.masked_capture {
        payload["screenshot"] = json!(true);
        payload["viewport"] = json!({ "width": cap.width, "height": cap.height });
    }
    if !visual.detach_errors.is_empty() {
        payload["detach_errors"] = json!(visual.detach_errors);
    }
    if let Some(reason) = visual.local_only_reason {
        payload["local_only"] = json!(true);
        payload["local_only_reason"] = json!(reason);
    }

    let verdict_label = if outcome.passed { "passed" } else { "failed" };
    let mut text = format!(
        "verdict: {verdict_label} (model: {}, latency_ms: {})\nrationale: {}\n",
        outcome.audit.model, outcome.audit.latency_ms, outcome.rationale
    );
    if let Some(conf) = outcome.audit.confidence {
        text.push_str(&format!("confidence: {conf}\n"));
    }
    if let Some(tid) = &outcome.audit.trace_id {
        text.push_str(&format!("trace_id: {tid}\n"));
    }

    SessionResponse {
        exit_code,
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: Some(secrets.redact(&text)),
    }
}

fn handle_extract(req: ExtractRequest, registry: &Registry) -> SessionResponse {
    if req.query.trim().is_empty() {
        return error_response(ExitCode::Usage, "usage", "`--query` must not be empty");
    }
    if req.timeout_ms == 0 {
        return error_response(
            ExitCode::Usage,
            "usage",
            "`--timeout-ms` must be at least 1",
        );
    }
    if let Some(schema) = &req.schema
        && !schema.is_object()
    {
        return error_response(
            ExitCode::Usage,
            "usage",
            "`--schema` must be a JSON Schema object",
        );
    }
    let save_var = match req.save.as_deref() {
        Some(raw) => match validate_var_name(raw) {
            Ok(name) => Some(name),
            Err(msg) => return error_response(ExitCode::Usage, "usage", msg),
        },
        None => None,
    };

    let (session_dir, _lock, mut state) = match acquire_existing(&req.sessions_dir, &req.id) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };

    state
        .env_names
        .extend(case::env_references(&Value::String(req.query.clone())));
    if let Some(ev) = &req.evidence {
        state.env_names.extend(case::env_references(ev));
    }
    if let Some(schema) = &req.schema {
        state.env_names.extend(case::env_references(schema));
    }

    let mut secrets = store::secrets_from_env_names(&state.env_names);
    if sync_pause_from_disk(&session_dir, &mut state, &secrets) {
        return paused_rejection_response(&state, &secrets);
    }
    let backend = match resolve_model_backend(
        req.hook_override.as_ref(),
        req.model_override.as_ref(),
        req.reasoning_effort_override.as_deref(),
        &mut state,
        &mut secrets,
    ) {
        Ok(backend) => backend,
        Err(resp) => return *resp,
    };
    let expanded_query = match case::expand_env(&req.query, &mut secrets) {
        Ok(q) => q,
        Err(msg) => {
            return error_response(
                ExitCode::InvalidCase,
                "invalid_input",
                secrets.redact(&format!("`--query`: {msg}")),
            );
        }
    };

    let existing_steps = match store::load_steps(&session_dir) {
        Ok(steps) => steps,
        Err(message) => {
            return error_response(
                ExitCode::Environment,
                "environment",
                secrets.redact(&message),
            );
        }
    };

    let resolved_evidence = match resolve_session_evidence(
        req.evidence.as_ref(),
        "--evidence",
        &existing_steps,
        &state,
        &mut secrets,
    ) {
        Ok(ev) => ev,
        Err(resp) => return *resp,
    };
    let redacted_schema = req.schema.as_ref().map(|s| secrets.redact_json(s));

    let started_at_ms = store::now_ms();
    let visual = match capture_snapshot_and_screenshot(
        &session_dir,
        &mut state,
        &req.base_directory,
        registry,
        req.screenshot,
        "extract",
        &secrets,
    ) {
        Ok(v) => v,
        Err(resp) => return *resp,
    };

    let outcome = match invoke_extract(
        &backend,
        req.timeout_ms,
        ExtractParams {
            session_id: &state.id,
            session_kind: &visual.session_kind,
            query: &expanded_query,
            schema: redacted_schema.as_ref(),
            snapshot: visual.snapshot.as_ref(),
            evidence: resolved_evidence.as_ref(),
            masked_capture: visual.masked_capture.as_ref(),
        },
        &mut secrets,
    ) {
        Ok(outcome) => outcome,
        Err(hook_err) => {
            state.last_active_ms = store::now_ms();
            let _ = store::save_state(&session_dir, &state, &secrets);
            let (code, kind, msg) = hook_err.into_code_and_kind();
            return error_response(code, kind, secrets.redact(&msg));
        }
    };

    let mut saved_map = BTreeMap::new();
    if let Some(var_name) = save_var {
        let safe_var = secrets.redact(&var_name);
        let stored_val = value_to_var_string(&outcome.data, &secrets);
        state.vars.insert(safe_var.clone(), stored_val.clone());
        saved_map.insert(safe_var, stored_val);
    }

    let duration_ms = store::now_ms().saturating_sub(started_at_ms);
    let mut raw_args = Map::new();
    raw_args.insert(
        "query".to_string(),
        Value::String(secrets.redact(&req.query)),
    );
    if let Some(schema) = &redacted_schema {
        raw_args.insert("schema".to_string(), schema.clone());
    }
    if req.screenshot {
        raw_args.insert("screenshot".to_string(), Value::Bool(true));
    }

    let diag_result = json!({
        "data": outcome.data,
        "saved": saved_map,
        "confidence": outcome.audit.confidence,
        "model": outcome.audit.model,
        "latency_ms": outcome.audit.latency_ms,
        "usage": outcome.audit.usage,
        "trace_id": outcome.audit.trace_id,
    });
    let diag_record = build_model_diagnostic_record(
        ModelDiagnosticSpec {
            index: existing_steps.len() + 1,
            action: STEP_ACTION_EXTRACT,
            raw_args: Value::Object(raw_args),
            status: "passed",
            error: None,
            used_ref: None,
            synthesized_locator: None,
            fragile: false,
            observed_viewport: visual.masked_capture.as_ref().map(|cap| {
                json!({
                    "width": cap.width,
                    "height": cap.height,
                })
            }),
            started_at_ms,
            duration_ms,
            result: diag_result,
        },
        &outcome.audit,
    );

    state.last_active_ms = store::now_ms();
    if let Err(err) = store::append_step(&session_dir, &diag_record, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }
    if let Err(err) = store::save_state(&session_dir, &state, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }

    let ok = visual.detach_errors.is_empty();
    let exit_code = if ok {
        ExitCode::Success
    } else {
        ExitCode::Environment
    };

    let mut payload = json!({
        "ok": ok,
        "session_id": state.id,
        "session_kind": visual.session_kind,
        "data": outcome.data,
        "saved": saved_map,
        "confidence": outcome.audit.confidence,
        "model": outcome.audit.model,
        "latency_ms": outcome.audit.latency_ms,
        "usage": outcome.audit.usage,
        "trace_id": outcome.audit.trace_id,
    });
    if visual.from_frozen_context {
        payload["from_frozen_context"] = json!(true);
    }
    if let Some(cap) = &visual.masked_capture {
        payload["screenshot"] = json!(true);
        payload["viewport"] = json!({ "width": cap.width, "height": cap.height });
    }
    if !visual.detach_errors.is_empty() {
        payload["detach_errors"] = json!(visual.detach_errors);
    }
    if let Some(reason) = visual.local_only_reason {
        payload["local_only"] = json!(true);
        payload["local_only_reason"] = json!(reason);
    }

    let rendered_data =
        serde_json::to_string_pretty(&outcome.data).unwrap_or_else(|_| outcome.data.to_string());
    let mut text = format!(
        "extract (model: {}, latency_ms: {})\ndata: {}\n",
        outcome.audit.model, outcome.audit.latency_ms, rendered_data
    );
    if !saved_map.is_empty() {
        for (k, v) in &saved_map {
            text.push_str(&format!("saved: {k} = {v}\n"));
        }
    }

    SessionResponse {
        exit_code,
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: Some(secrets.redact(&text)),
    }
}

fn uses_mobile_tap_contract(registry: &Registry, session_kind: &str) -> bool {
    !matches!(session_kind, "browser" | "desktop" | "session")
        && registry.get(&format!("{session_kind}.tap")).is_some()
}

fn mobile_visual_tap_step_json(
    registry: &Registry,
    session_kind: &str,
    x: f64,
    y: f64,
    synth: Option<&SynthesizedTarget>,
) -> Value {
    let mut outer = Map::new();
    if let Some(target) = synth
        && target.locator.is_object()
        && registry.get(&format!("{session_kind}.tap_on")).is_some()
    {
        outer.insert(format!("{session_kind}.tap_on"), target.locator.clone());
        return Value::Object(outer);
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Coordinates are validated non-negative and within screen bounds before rounding.
    let px = x.round().max(0.0) as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Coordinates are validated non-negative and within screen bounds before rounding.
    let py = y.round().max(0.0) as u32;
    outer.insert(
        format!("{session_kind}.tap"),
        json!({
            "x": px,
            "y": py,
        }),
    );
    Value::Object(outer)
}

fn act_available_actions(registry: &Registry, session_kind: &str, hybrid: bool) -> Vec<String> {
    if hybrid || session_kind == "hybrid" {
        return registry
            .names()
            .into_iter()
            .filter(|name| !name.starts_with("model."))
            .map(str::to_string)
            .collect();
    }
    let mobile_plugin =
        uses_mobile_tap_contract(registry, session_kind) && session_kind != "android";
    registry
        .names()
        .into_iter()
        .filter(|name| !name.starts_with("model."))
        .filter(|name| match session_kind {
            "browser" => !name.starts_with("desktop.") && !name.starts_with("android."),
            "desktop" => !name.starts_with("browser.") && !name.starts_with("android."),
            "android" => !name.starts_with("browser.") && !name.starts_with("desktop."),
            _ if mobile_plugin => {
                !name.starts_with("browser.")
                    && !name.starts_with("desktop.")
                    && !name.starts_with("android.")
            }
            _ => true,
        })
        .map(str::to_string)
        .collect()
}

/// Sliding-window view over `act` loop history for long-horizon prompts.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactedHistoryView<'a> {
    /// Recent turns kept verbatim (the full history when under the compaction threshold).
    pub recent: &'a [Value],
    /// Structured summary of folded older turns when compaction occurred.
    pub compacted_summary: Option<String>,
    /// Count of older turns folded into `compacted_summary`.
    pub compacted_steps_count: usize,
}

const MAX_COMPACTED_SUMMARY_CHARS: usize = 3_600;
const COMPACTED_LEAD_ENTRIES: usize = 3;

/// Folds older `act` history entries into a bounded structured summary once
/// `history.len()` exceeds [`ACT_HISTORY_COMPACT_THRESHOLD`], preserving the
/// most recent [`ACT_HISTORY_VERBATIM_WINDOW`] turns verbatim.
pub fn compact_act_history<'a>(
    history: &'a [Value],
    secrets: &Secrets,
) -> CompactedHistoryView<'a> {
    if history.len() <= ACT_HISTORY_COMPACT_THRESHOLD {
        return CompactedHistoryView {
            recent: history,
            compacted_summary: None,
            compacted_steps_count: 0,
        };
    }
    let cut = history.len().saturating_sub(ACT_HISTORY_VERBATIM_WINDOW);
    let older = &history[..cut];
    let recent = &history[cut..];

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut other = 0usize;
    let mut first_iter: Option<u64> = None;
    let mut last_iter: Option<u64> = None;
    let mut lines: Vec<String> = Vec::with_capacity(older.len());

    for (idx, entry) in older.iter().enumerate() {
        let iter_num = entry
            .get("iteration")
            .and_then(Value::as_u64)
            .unwrap_or((idx + 1) as u64);
        if first_iter.is_none() {
            first_iter = Some(iter_num);
        }
        last_iter = Some(iter_num);

        let status = entry
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        match status {
            "passed" => passed += 1,
            "failed" => failed += 1,
            _ => other += 1,
        }

        let action_label = entry
            .get("use")
            .and_then(Value::as_str)
            .or_else(|| entry.get("action_kind").and_then(Value::as_str))
            .unwrap_or("step");
        let summary = entry
            .get("summary")
            .and_then(Value::as_str)
            .map(|s| truncate_chars(s.trim(), 96))
            .unwrap_or_default();
        let mut line = format!("- #{iter_num} {action_label} [{status}]");
        if !summary.is_empty() {
            line.push_str(&format!(": {summary}"));
        }
        if let Some(err) = entry.get("error").and_then(Value::as_str)
            && !err.trim().is_empty()
        {
            line.push_str(&format!(" (err: {})", truncate_chars(err.trim(), 72)));
        } else if let Some(res) = entry.get("result")
            && !res.is_null()
        {
            let res_str = serde_json::to_string(res).unwrap_or_default();
            if !res_str.is_empty() {
                line.push_str(&format!(" -> {}", truncate_chars(&res_str, 72)));
            }
        }
        lines.push(line);
    }

    let first_label = first_iter.unwrap_or(1);
    let last_label = last_iter.unwrap_or(cut as u64);
    let other_suffix = if other > 0 {
        format!(", {other} other")
    } else {
        String::new()
    };
    let header = format!(
        "Compacted {cut} earlier turn(s) (iterations {first_label}..={last_label}; {passed} passed, {failed} failed{other_suffix}):"
    );

    let full_body = format!("{header}\n{}", lines.join("\n"));
    let bounded = if full_body.chars().count() <= MAX_COMPACTED_SUMMARY_CHARS {
        full_body
    } else {
        const MAX_MILESTONE_CHARS: usize = 900;
        const MAX_MILESTONE_LINES: usize = 8;

        let lead_count = COMPACTED_LEAD_ENTRIES.min(lines.len());
        let mut head = header;
        for line in &lines[..lead_count] {
            head.push('\n');
            head.push_str(line);
        }
        let mut tail_rev: Vec<usize> = Vec::new();
        let reserve_for_marker_and_milestones = 64usize + MAX_MILESTONE_CHARS;
        let mut used = head.chars().count() + reserve_for_marker_and_milestones;
        for (offset, line) in lines[lead_count..].iter().enumerate().rev() {
            let cost = line.chars().count() + 1;
            if used + cost > MAX_COMPACTED_SUMMARY_CHARS {
                break;
            }
            used += cost;
            tail_rev.push(lead_count + offset);
        }
        tail_rev.reverse();
        let tail_start = tail_rev.first().copied().unwrap_or(lines.len());
        let omitted_slice = &older[lead_count..tail_start];
        let omitted_lines = &lines[lead_count..tail_start];

        let mut milestones: Vec<&str> = Vec::new();
        let mut milestone_chars = 0usize;
        let mut seen_milestone_keys: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        for (entry, line) in omitted_slice.iter().zip(omitted_lines.iter()) {
            if milestones.len() >= MAX_MILESTONE_LINES {
                break;
            }
            let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
            let action_kind = entry
                .get("action_kind")
                .and_then(Value::as_str)
                .unwrap_or("");
            let use_label = entry.get("use").and_then(Value::as_str).unwrap_or("");
            let is_signal = status == "failed"
                || status == "rejected"
                || action_kind == "verify_before_done_gate"
                || entry.get("loop_detected").and_then(Value::as_bool) == Some(true)
                || matches!(
                    use_label,
                    "browser.open" | "desktop.focus_window" | "desktop.launch"
                );
            if !is_signal {
                continue;
            }
            let dedup_key = format!(
                "{use_label}|{status}|{}",
                entry.get("error").and_then(Value::as_str).unwrap_or("")
            );
            if !seen_milestone_keys.insert(dedup_key) {
                continue;
            }
            let cost = line.chars().count() + 1;
            if milestone_chars + cost > MAX_MILESTONE_CHARS {
                break;
            }
            milestone_chars += cost;
            milestones.push(line.as_str());
        }

        let omitted = omitted_lines.len().saturating_sub(milestones.len());
        if !milestones.is_empty() {
            head.push_str("\nKey earlier milestones/lessons:");
            for line in &milestones {
                head.push('\n');
                head.push_str(line);
            }
        }
        if omitted > 0 {
            head.push_str(&format!("\n- ... ({omitted} intermediate turn(s) omitted)"));
        }
        for idx in tail_rev {
            head.push('\n');
            head.push_str(&lines[idx]);
        }
        head
    };

    CompactedHistoryView {
        recent,
        compacted_summary: Some(secrets.redact(&bounded)),
        compacted_steps_count: cut,
    }
}

/// Logical viewport crop window computed for two-stage ROI zoom-in grounding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RoiZoomCrop {
    /// Left edge of the crop in logical viewport coordinates.
    pub x: f64,
    /// Top edge of the crop in logical viewport coordinates.
    pub y: f64,
    /// Width of the crop in logical viewport pixels.
    pub width: u32,
    /// Height of the crop in logical viewport pixels.
    pub height: u32,
    /// Stage-1 candidate horizontal center inside the crop (`0..=1000`).
    pub stage1_rel_x: f64,
    /// Stage-1 candidate vertical center inside the crop (`0..=1000`).
    pub stage1_rel_y: f64,
    /// True when viewport boundary clamping shifted the Stage-1 target away from center.
    pub edge_clamped: bool,
}

impl RoiZoomCrop {
    /// Builds the compact [`CropAnchor`] forwarded to Stage-2 prompting.
    pub fn crop_anchor(&self) -> CropAnchor {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Clamped strictly to 0.0..=1000.0 before integer cast.
        let rel_x_1000 = self.stage1_rel_x.round().clamp(0.0, 1000.0) as u16;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Clamped strictly to 0.0..=1000.0 before integer cast.
        let rel_y_1000 = self.stage1_rel_y.round().clamp(0.0, 1000.0) as u16;
        CropAnchor {
            rel_x_1000,
            rel_y_1000,
            edge_clamped: self.edge_clamped,
        }
    }
}

/// Cropped full-resolution PNG slice produced by [`crop_png_roi`].
#[derive(Debug, Clone, PartialEq)]
pub struct CroppedRoiPng {
    /// Encoded PNG bytes of the cropped ROI.
    pub png: Vec<u8>,
    /// Raster width of `png` in pixels.
    pub width: u32,
    /// Raster height of `png` in pixels.
    pub height: u32,
    /// Logical viewport crop geometry corresponding to `png`.
    pub crop: RoiZoomCrop,
}

/// Returns `true` when two-stage ROI zoom refinement should run for a Stage-1
/// visual prediction (explicit `zoom: true`, point-only visual prediction without
/// known bounds, or a small/fine bounding box below the refinement threshold,
/// excluding exact SoM badge hits).
pub fn should_run_roi_zoom(
    vp_w: u32,
    vp_h: u32,
    bbox: Option<[f64; 4]>,
    som_id: Option<usize>,
    zoom_requested: bool,
) -> bool {
    if som_id.is_some() {
        return false;
    }
    if zoom_requested {
        return true;
    }
    let Some([x1, y1, x2, y2]) = bbox else {
        return true;
    };
    let bw = (x2 - x1).abs();
    let bh = (y2 - y1).abs();
    let w = f64::from(vp_w.max(1));
    let h = f64::from(vp_h.max(1));
    bw <= 64.0 || bh <= 64.0 || (bw / w < 0.12 && bh / h < 0.12)
}

/// Computes a padded ROI crop rectangle around Stage-1 `(cx, cy)` / `bbox`,
/// clamped strictly within `[0, vp_w] x [0, vp_h]`.
pub fn compute_roi_zoom_crop(
    vp_w: u32,
    vp_h: u32,
    cx: f64,
    cy: f64,
    bbox: Option<[f64; 4]>,
) -> RoiZoomCrop {
    let w = f64::from(vp_w.max(1));
    let h = f64::from(vp_h.max(1));
    let (crop_w_f, crop_h_f) = match bbox {
        Some([x1, y1, x2, y2]) => {
            let bw = (x2 - x1).abs().max(16.0);
            let bh = (y2 - y1).abs().max(16.0);
            let min_w = (w * 0.25).clamp(160.0_f64.min(w), 320.0_f64.min(w));
            let min_h = (h * 0.25).clamp(160.0_f64.min(h), 240.0_f64.min(h));
            let max_w = (w * 0.50).max(min_w).min(w);
            let max_h = (h * 0.50).max(min_h).min(h);
            (
                (bw * 4.0).clamp(min_w, max_w),
                (bh * 4.0).clamp(min_h, max_h),
            )
        }
        None => (
            (w * 0.25).clamp(200.0_f64.min(w), 360.0_f64.min(w)),
            (h * 0.25).clamp(180.0_f64.min(h), 260.0_f64.min(h)),
        ),
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Clamped to 1..=vp_w.max(1) before integer cast.
    let crop_w = (crop_w_f.round() as u32).clamp(1, vp_w.max(1));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Clamped to 1..=vp_h.max(1) before integer cast.
    let crop_h = (crop_h_f.round() as u32).clamp(1, vp_h.max(1));
    let max_x = (w - f64::from(crop_w)).max(0.0);
    let max_y = (h - f64::from(crop_h)).max(0.0);
    let raw_crop_x = cx - f64::from(crop_w) / 2.0;
    let raw_crop_y = cy - f64::from(crop_h) / 2.0;
    let edge_clamped =
        raw_crop_x < 0.0 || raw_crop_x > max_x || raw_crop_y < 0.0 || raw_crop_y > max_y;
    let crop_x = raw_crop_x.clamp(0.0, max_x).floor();
    let crop_y = raw_crop_y.clamp(0.0, max_y).floor();
    let stage1_rel_x = ((cx - crop_x) / f64::from(crop_w) * 1000.0).clamp(0.0, 1000.0);
    let stage1_rel_y = ((cy - crop_y) / f64::from(crop_h) * 1000.0).clamp(0.0, 1000.0);
    RoiZoomCrop {
        x: crop_x,
        y: crop_y,
        width: crop_w,
        height: crop_h,
        stage1_rel_x,
        stage1_rel_y,
        edge_clamped,
    }
}

/// Maps refined Stage-2 coordinates from cropped ROI raster space (`cropped_size`)
/// back into logical viewport space (`viewport`).
pub fn map_roi_zoom_point(
    viewport: (u32, u32),
    crop: RoiZoomCrop,
    cropped_size: (u32, u32),
    local_point: (f64, f64),
    local_bbox: Option<[f64; 4]>,
) -> (f64, f64, Option<[f64; 4]>) {
    let (vp_w, vp_h) = viewport;
    let (cropped_w, cropped_h) = cropped_size;
    let (local_x, local_y) = local_point;
    let inv_x = f64::from(crop.width) / f64::from(cropped_w.max(1));
    let inv_y = f64::from(crop.height) / f64::from(cropped_h.max(1));
    let max_x = (f64::from(vp_w) - 0.001).max(0.0);
    let max_y = (f64::from(vp_h) - 0.001).max(0.0);
    let final_x = (crop.x + local_x * inv_x).clamp(0.0, max_x);
    let final_y = (crop.y + local_y * inv_y).clamp(0.0, max_y);
    let final_bbox = local_bbox.map(|[bx1, by1, bx2, by2]| {
        [
            (crop.x + bx1 * inv_x).clamp(0.0, f64::from(vp_w)),
            (crop.y + by1 * inv_y).clamp(0.0, f64::from(vp_h)),
            (crop.x + bx2 * inv_x).clamp(0.0, f64::from(vp_w)),
            (crop.y + by2 * inv_y).clamp(0.0, f64::from(vp_h)),
        ]
    });
    (final_x, final_y, final_bbox)
}

/// Crops `png_bytes` around `crop` (accounting for HiDPI scaling between logical
/// `(vp_w, vp_h)` and raster PNG dimensions) and re-encodes the ROI slice as PNG.
#[cfg(any(feature = "browser", feature = "android", feature = "desktop"))]
pub fn crop_png_roi(
    png_bytes: &[u8],
    vp_w: u32,
    vp_h: u32,
    crop: RoiZoomCrop,
) -> Result<CroppedRoiPng, String> {
    use crate::drivers::vision::{VisionRegion, crop_rgba, decode_png, encode_png};

    let img = decode_png(png_bytes)?;
    let scale_x = f64::from(img.width) / f64::from(vp_w.max(1));
    let scale_y = f64::from(img.height) / f64::from(vp_h.max(1));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Clamped inside [0, img.width - 1].
    let px = (crop.x * scale_x)
        .floor()
        .clamp(0.0, f64::from(img.width.saturating_sub(1))) as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Clamped inside [0, img.height - 1].
    let py = (crop.y * scale_y)
        .floor()
        .clamp(0.0, f64::from(img.height.saturating_sub(1))) as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Clamped to at least 1 and at most remaining width.
    let pw = (f64::from(crop.width) * scale_x)
        .round()
        .clamp(1.0, f64::from(img.width.saturating_sub(px).max(1))) as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Clamped to at least 1 and at most remaining height.
    let ph = (f64::from(crop.height) * scale_y)
        .round()
        .clamp(1.0, f64::from(img.height.saturating_sub(py).max(1))) as u32;

    let (cropped, _, _) = crop_rgba(
        &img,
        VisionRegion {
            x: px,
            y: py,
            width: pw,
            height: ph,
        },
    )?;
    let encoded = encode_png(&cropped)?;
    Ok(CroppedRoiPng {
        png: encoded,
        width: cropped.width,
        height: cropped.height,
        crop,
    })
}

/// Fallback stub when no image-bearing driver feature (`browser`, `desktop`, `android`) is compiled in.
#[cfg(not(any(feature = "browser", feature = "android", feature = "desktop")))]
pub fn crop_png_roi(
    _png_bytes: &[u8],
    _vp_w: u32,
    _vp_h: u32,
    _crop: RoiZoomCrop,
) -> Result<CroppedRoiPng, String> {
    Err(
        "ROI PNG cropping requires a build with `browser`, `desktop`, or `android` feature"
            .to_string(),
    )
}

struct RoiRefineResult {
    x: f64,
    y: f64,
    refined: bool,
    meta: Value,
}

#[allow(clippy::too_many_arguments)]
fn refine_act_visual_with_roi_zoom(
    backend: &ModelBackend,
    timeout_ms: u64,
    session_id: &str,
    visual_session_kind: &str,
    query: &str,
    capture: &MaskedViewportCapture,
    coord_mode: CoordMode,
    stage1_point: (f64, f64),
    hint: &ActVisualHint,
    secrets: &mut Secrets,
    model_calls: &mut usize,
    total_model_latency_ms: &mut u64,
    max_model_latency_ms: &mut u64,
    usage_totals: &mut ActUsageAccumulator,
) -> Result<RoiRefineResult, HookError> {
    let (x1, y1) = stage1_point;
    let crop = compute_roi_zoom_crop(capture.width, capture.height, x1, y1, hint.bbox);
    let cropped = match crop_png_roi(&capture.png, capture.width, capture.height, crop) {
        Ok(c) => c,
        Err(reason) => {
            return Ok(RoiRefineResult {
                x: x1,
                y: y1,
                refined: false,
                meta: json!({
                    "refined": false,
                    "reason": secrets.redact(&reason),
                }),
            });
        }
    };
    let anchor = crop.crop_anchor();
    let stage2 = invoke_locate(
        backend,
        timeout_ms,
        LocateParams {
            session_id,
            session_kind: visual_session_kind,
            query,
            masked_png: &cropped.png,
            width: cropped.width,
            height: cropped.height,
            coord_mode,
            som_marks: None,
            crop_hint: Some("roi_zoom"),
            crop_anchor: Some(anchor),
        },
        secrets,
    )?;
    *model_calls += 1;
    *total_model_latency_ms = total_model_latency_ms.saturating_add(stage2.audit.latency_ms);
    *max_model_latency_ms = (*max_model_latency_ms).max(stage2.audit.latency_ms);
    if let Some(usage) = stage2.audit.usage.as_ref() {
        usage_totals.add(usage);
    }

    match stage2.target {
        Some(pt2) => {
            let (rx, ry, rbbox) = map_roi_zoom_point(
                (capture.width, capture.height),
                crop,
                (cropped.width, cropped.height),
                (pt2.x, pt2.y),
                pt2.bbox,
            );
            Ok(RoiRefineResult {
                x: rx,
                y: ry,
                refined: true,
                meta: json!({
                    "refined": true,
                    "stage1": { "x": x1, "y": y1 },
                    "stage2": { "x": rx, "y": ry, "bbox": rbbox },
                    "crop": {
                        "x": crop.x,
                        "y": crop.y,
                        "width": crop.width,
                        "height": crop.height,
                        "image_width": cropped.width,
                        "image_height": cropped.height,
                        "edge_clamped": crop.edge_clamped,
                    },
                }),
            })
        }
        None => Ok(RoiRefineResult {
            x: x1,
            y: y1,
            refined: false,
            meta: json!({
                "refined": false,
                "reason": stage2
                    .refusal_reason
                    .unwrap_or_else(|| "stage2_not_found".to_string()),
                "stage1": { "x": x1, "y": y1 },
            }),
        }),
    }
}

/// Returns `true` if `cmd` contains an unquoted shell output redirection
/// (`>` or `>>`) targeting a real file (ignoring harmless fd redirects such as
/// `2>/dev/null`, `1>/dev/null`, `>/dev/null`, `2>&1`, and `1>&2`).
fn has_unquoted_shell_output_redirect(cmd: &str) -> bool {
    let bytes = cmd.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < len {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\\' if i + 1 < len => {
                i += 2;
                continue;
            }
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'>' => {
                let prev = if i > 0 { Some(bytes[i - 1]) } else { None };
                if matches!(prev, Some(b'-' | b'=' | b'<')) {
                    i += 1;
                    continue;
                }
                let mut end = i + 1;
                if end < len && bytes[end] == b'>' {
                    end += 1;
                }
                if end < len && bytes[end] == b'=' {
                    i = end + 1;
                    continue;
                }
                let rest = cmd[end..].trim_start();
                let is_benign = rest.starts_with("/dev/null")
                    || rest.starts_with("&1")
                    || rest.starts_with("&2");
                if !is_benign {
                    return true;
                }
                i = end;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Returns `true` when `token` appears as a standalone shell command word
/// (bounded by start-of-string or shell command delimiters).
fn contains_command_word(lowered: &str, token: &str) -> bool {
    let bytes = lowered.as_bytes();
    let tok_len = token.len();
    let mut start = 0usize;
    while let Some(rel) = lowered[start..].find(token) {
        let pos = start + rel;
        let end = pos + tok_len;
        let left_ok = pos == 0
            || matches!(
                bytes[pos - 1],
                b' ' | b'\t' | b'\n' | b';' | b'|' | b'&' | b'(' | b'`'
            );
        let right_ok = end == bytes.len()
            || matches!(bytes[end], b' ' | b'\t' | b'\n' | b';' | b'|' | b'&' | b')');
        if left_ok && right_ok {
            return true;
        }
        start = pos + 1;
    }
    false
}

/// Returns `true` when an inline Python `open(...)` or `ZipFile(...)` call
/// opens a file in a mutating mode (`w`, `wb`, `a`, `ab`, `x`, `r+`, `w+`).
fn has_mutating_python_open(lowered: &str) -> bool {
    const WRITE_MODES: &[&str] = &[
        "'w'", "\"w\"", "'wb'", "\"wb\"", "'wt'", "\"wt\"", "'w+'", "\"w+\"", "'wb+'", "\"wb+\"",
        "'a'", "\"a\"", "'ab'", "\"ab\"", "'a+'", "\"a+\"", "'x'", "\"x\"", "'xb'", "\"xb\"",
        "'r+'", "\"r+\"", "'rb+'", "\"rb+\"", "mode='w", "mode=\"w", "mode='a", "mode=\"a",
        "mode='x", "mode=\"x",
    ];
    for needle in ["open(", "zipfile("] {
        let mut start = 0usize;
        while let Some(rel) = lowered[start..].find(needle) {
            let call_start = start + rel + needle.len();
            let window_end = lowered[call_start..]
                .find(')')
                .map_or((call_start + 120).min(lowered.len()), |off| {
                    (call_start + off).min(lowered.len())
                });
            let slice = &lowered[call_start..window_end];
            if WRITE_MODES.iter().any(|mode| slice.contains(mode)) {
                return true;
            }
            start = call_start;
        }
    }
    false
}

/// Classifies whether a `shell.exec` or `cli.run` command mutates disk,
/// configuration, or package state so `--verify-before-done` only accepts
/// genuinely read-only verification checks after a mutation.
pub(crate) fn is_mutating_shell_command(raw_command: &str) -> bool {
    let trimmed = raw_command.trim();
    if trimmed.is_empty() {
        return false;
    }
    if has_unquoted_shell_output_redirect(trimmed) {
        return true;
    }
    let lowered = trimmed.to_ascii_lowercase();

    for cmd in [
        "mv",
        "cp",
        "rm",
        "mkdir",
        "rmdir",
        "touch",
        "ln",
        "chmod",
        "chown",
        "dd",
        "truncate",
        "tee",
        "unzip",
        "crontab",
        "convert",
        "magick",
        "ffmpeg",
        "xdg-mime",
        "xdg-settings",
    ] {
        if contains_command_word(&lowered, cmd) {
            return true;
        }
    }

    if contains_command_word(&lowered, "sed")
        && (lowered.contains(" -i") || lowered.contains("--in-place"))
    {
        return true;
    }
    if contains_command_word(&lowered, "tar")
        && (lowered.contains(" -x")
            || lowered.contains(" -c")
            || lowered.contains(" xf")
            || lowered.contains(" cf")
            || lowered.contains("--extract")
            || lowered.contains("--create"))
    {
        return true;
    }
    if (contains_command_word(&lowered, "libreoffice")
        || contains_command_word(&lowered, "soffice"))
        && lowered.contains("--convert-to")
    {
        return true;
    }
    if contains_command_word(&lowered, "git")
        && [
            " commit",
            " checkout",
            " reset",
            " apply",
            " rm ",
            " mv ",
            " add ",
            " clean",
            " stash",
            " merge",
            " rebase",
        ]
        .iter()
        .any(|sub| lowered.contains(sub))
    {
        return true;
    }
    if (contains_command_word(&lowered, "pip") || contains_command_word(&lowered, "pip3"))
        && (lowered.contains(" install") || lowered.contains(" uninstall"))
    {
        return true;
    }
    if (contains_command_word(&lowered, "apt") || contains_command_word(&lowered, "apt-get"))
        && [" install", " remove", " purge", " upgrade"]
            .iter()
            .any(|sub| lowered.contains(sub))
    {
        return true;
    }
    if contains_command_word(&lowered, "code")
        && (lowered.contains("--install-extension") || lowered.contains("--uninstall-extension"))
    {
        return true;
    }
    if contains_command_word(&lowered, "gsettings")
        && (lowered.contains(" set ") || lowered.contains(" reset"))
    {
        return true;
    }
    if contains_command_word(&lowered, "dconf")
        && (lowered.contains(" write ") || lowered.contains(" reset") || lowered.contains(" load "))
    {
        return true;
    }
    if contains_command_word(&lowered, "sqlite3")
        && [
            "insert into",
            "update ",
            "delete from",
            "create table",
            "drop table",
            "alter table",
        ]
        .iter()
        .any(|sql| lowered.contains(sql))
    {
        return true;
    }

    if has_mutating_python_open(&lowered) {
        return true;
    }
    if [
        ".save(",
        ".write(",
        ".write_text(",
        ".write_bytes(",
        ".writelines(",
        "os.replace(",
        "os.rename(",
        "os.remove(",
        "os.unlink(",
        "os.makedirs(",
        "os.mkdir(",
        "os.chmod(",
        "fs.writefile",
        "writefilesync",
    ]
    .iter()
    .any(|tok| lowered.contains(tok))
    {
        return true;
    }
    let is_temp_readonly_copy = lowered.contains("tempfile.mkdtemp")
        && lowered.contains("sqlite3.connect")
        && lowered.contains("select ");
    !is_temp_readonly_copy
        && ["shutil.copy", "shutil.move", "shutil.rmtree"]
            .iter()
            .any(|tok| lowered.contains(tok))
}

/// Returns `true` when `action` (with optional step arguments) is a deterministic
/// read-only verification step satisfying `--verify-before-done`.
fn is_verification_act_step(action: &str, args: Option<&Value>) -> bool {
    let trimmed = action.trim();
    if trimmed.is_empty() {
        return false;
    }
    match trimmed {
        "shell.exec" => {
            let cmd = args.and_then(|a| a.get("command")).and_then(Value::as_str);
            !cmd.is_some_and(is_mutating_shell_command)
        }
        "cli.run" => {
            let Some(obj) = args.and_then(Value::as_object) else {
                return true;
            };
            let mut parts: Vec<String> = Vec::new();
            if let Some(cmd) = obj.get("cmd").and_then(Value::as_str) {
                parts.push(cmd.to_string());
            }
            if let Some(arg_list) = obj.get("args").and_then(Value::as_array) {
                for item in arg_list {
                    if let Some(s) = item.as_str() {
                        parts.push(s.to_string());
                    }
                }
            }
            if parts.is_empty() {
                return true;
            }
            !is_mutating_shell_command(&parts.join(" "))
        }
        "db.query"
        | "desktop.read"
        | "browser.read"
        | "desktop.read_clipboard"
        | "browser.read_clipboard"
        | "desktop.list_windows"
        | "android.read" => true,
        "http.request" => {
            let method = args
                .and_then(|a| a.get("method"))
                .and_then(Value::as_str)
                .map(str::trim);
            match method {
                None | Some("") => true,
                Some(m) => {
                    m.eq_ignore_ascii_case("GET")
                        || m.eq_ignore_ascii_case("HEAD")
                        || m.eq_ignore_ascii_case("OPTIONS")
                }
            }
        }
        _ => trimmed.ends_with(".read") || trimmed.ends_with(".read_clipboard"),
    }
}

fn url_origin(raw: &str) -> Option<String> {
    let (scheme, rest) = raw.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if scheme.is_empty() || authority.is_empty() {
        return None;
    }
    Some(format!(
        "{}://{}",
        scheme.to_ascii_lowercase(),
        authority.to_ascii_lowercase()
    ))
}

fn snapshot_has_modal_role(val: &Value) -> bool {
    fn scan_nodes(nodes: &[Value]) -> bool {
        for node in nodes {
            if let Some(role) = node.get("role").and_then(Value::as_str)
                && (role.eq_ignore_ascii_case("dialog")
                    || role.eq_ignore_ascii_case("alertdialog")
                    || role.eq_ignore_ascii_case("modal"))
            {
                return true;
            }
            if let Some(children) = node.get("children").and_then(Value::as_array)
                && scan_nodes(children)
            {
                return true;
            }
        }
        false
    }
    if val.get("modal").and_then(Value::as_bool) == Some(true)
        || val.get("alert").is_some_and(|v| !v.is_null())
        || val.get("dialog").is_some_and(|v| !v.is_null())
    {
        return true;
    }
    if let Some(elements) = val.get("elements").and_then(Value::as_array)
        && scan_nodes(elements)
    {
        return true;
    }
    if let Some(tree) = val.get("tree").and_then(Value::as_array)
        && scan_nodes(tree)
    {
        return true;
    }
    false
}

fn desktop_window_identity(snap: &Value) -> Option<String> {
    if let Some(hwnd) = snap.get("hwnd").filter(|v| !v.is_null()) {
        return Some(format!("hwnd:{hwnd}"));
    }
    if let Some(title) = snap.get("window_title").and_then(Value::as_str) {
        return Some(format!("window_title:{title}"));
    }
    None
}

fn detect_chunk_early_stop(
    step_action: &str,
    prev_snap: Option<&Value>,
    post_snap: Option<&Value>,
) -> Option<&'static str> {
    let post = post_snap?;
    let prev_had_modal = prev_snap.is_some_and(snapshot_has_modal_role);
    if !prev_had_modal && snapshot_has_modal_role(post) {
        return Some("unexpected_modal");
    }
    let allows_origin_change = matches!(
        step_action,
        "browser.open"
            | "browser.navigate"
            | "browser.goto"
            | "browser.back"
            | "browser.forward"
            | "browser.switch_tab"
            | "browser.switch_context"
    );
    if !allows_origin_change
        && let Some(prev_url) = prev_snap.and_then(|s| s.get("url")).and_then(Value::as_str)
        && let Some(post_url) = post.get("url").and_then(Value::as_str)
        && let (Some(o1), Some(o2)) = (url_origin(prev_url), url_origin(post_url))
        && o1 != o2
    {
        return Some("unexpected_origin_change");
    }
    let allows_window_change = matches!(
        step_action,
        "desktop.launch" | "desktop.attach" | "desktop.focus_window" | "desktop.close"
    );
    if !allows_window_change
        && let Some(prev_win) = prev_snap.and_then(desktop_window_identity)
        && let Some(post_win) = desktop_window_identity(post)
        && prev_win != post_win
    {
        return Some("unexpected_window_change");
    }
    None
}

fn preferred_visual_handle_kind(handles: &BTreeMap<String, Value>) -> Option<String> {
    for preferred in ["desktop", "browser", "android"] {
        if handles.contains_key(preferred) {
            return Some(preferred.to_string());
        }
    }
    handles
        .keys()
        .find(|k| k.as_str() != "shell" && k.as_str() != "proc")
        .cloned()
}

/// Returns `true` when a shell command likely spawns or manipulates a visible
/// GUI window so the Skydive adaptive visual fast-path immediately refreshes
/// screenshots on the next turn.
pub(crate) fn is_gui_launching_shell_command(raw_command: &str) -> bool {
    let lowered = raw_command.to_ascii_lowercase();
    if lowered.contains("--headless") {
        return false;
    }
    [
        "libreoffice",
        "soffice",
        "gimp",
        "google-chrome",
        "chromium",
        "firefox",
        "vlc",
        "thunderbird",
        "nautilus",
        "xdg-open",
        "xdotool",
        "wmctrl",
        "zenity",
        "gtk",
        "display=",
    ]
    .iter()
    .any(|tok| lowered.contains(tok))
}

/// Returns `true` when an executed step operates strictly on non-visual layers
/// (non-GUI `shell.exec`, `cli.run`, `db.query`, `http.request`) so sustained
/// shell streaks can skip redundant screenshot prefill.
fn is_non_visual_fast_path_step(action: &str, args: Option<&Value>) -> bool {
    match action.trim() {
        "shell.exec" => {
            let cmd = args
                .and_then(|a| a.get("command"))
                .and_then(Value::as_str)
                .unwrap_or("");
            !is_gui_launching_shell_command(cmd)
        }
        "cli.run" => {
            let cmd = args
                .and_then(|a| a.get("cmd"))
                .and_then(Value::as_str)
                .unwrap_or("");
            !is_gui_launching_shell_command(cmd)
        }
        "db.query" | "http.request" => true,
        _ => false,
    }
}

/// Maps a step action name to the visual surface kind it interacts with, if any.
fn step_visual_surface_kind(action: &str) -> Option<&'static str> {
    match action.split('.').next()? {
        "browser" => Some("browser"),
        "desktop" => Some("desktop"),
        "android" => Some("android"),
        "ios" => Some("ios"),
        "harmony" => Some("harmony"),
        _ => None,
    }
}

/// Builds a compact bounded summary of a secondary open surface so hybrid
/// agents remain aware of background Chrome tabs or desktop windows while
/// interacting with the active surface.
fn summarize_background_surface(kind: &str, snap: &Value) -> Value {
    let mut summary = Map::new();
    for key in [
        "url",
        "title",
        "tab_count",
        "window_title",
        "hwnd",
        "pid",
        "screen",
        "modal",
        "dialog",
    ] {
        if let Some(val) = snap.get(key)
            && !val.is_null()
        {
            summary.insert(key.to_string(), val.clone());
        }
    }
    if let Some(elements) = snap.get("elements").and_then(Value::as_array) {
        summary.insert("element_count".to_string(), json!(elements.len()));
        if kind == "desktop" {
            let mut windows: Vec<String> = Vec::new();
            for el in elements {
                if windows.len() >= 8 {
                    break;
                }
                let is_window = el
                    .get("role")
                    .and_then(Value::as_str)
                    .is_some_and(|r| r.eq_ignore_ascii_case("window"));
                if is_window
                    && let Some(name) = el.get("name").and_then(Value::as_str)
                    && !name.trim().is_empty()
                    && name != "Desktop Screen"
                {
                    windows.push(truncate_chars(name.trim(), 80));
                }
            }
            if !windows.is_empty() {
                summary.insert("windows".to_string(), json!(windows));
            }
        }
    }
    Value::Object(summary)
}

/// Collects the turn snapshot for `act`. In hybrid multi-surface sessions with
/// two or more open visual surfaces (e.g. Chrome CDP + Desktop screen), returns
/// the active surface's full snapshot alongside compact `other_surfaces` metadata.
fn collect_act_snapshots(
    sessions: &mut Sessions,
    effective_hybrid: bool,
    active_visual_surface: &mut Option<String>,
    fallback_kind: &str,
    secrets: &Secrets,
) -> Result<(String, Option<Value>), String> {
    if !effective_hybrid {
        return match sessions.collect_snapshot(None, None, None) {
            Ok(Some((kind, snap))) => {
                *active_visual_surface = Some(kind.clone());
                Ok((kind, Some(secrets.redact_json(&snap))))
            }
            Ok(None) => Ok((fallback_kind.to_string(), None)),
            Err(err) if is_allowed_origins_error(&err) => Err(err),
            Err(_) => Ok((fallback_kind.to_string(), None)),
        };
    }

    let open_kinds = sessions.open_kinds();
    let mut collected: Vec<(String, Value)> = Vec::with_capacity(open_kinds.len());
    for kind in open_kinds {
        match sessions.collect_snapshot_for(&kind, None, None, None) {
            Ok(Some(snap)) => collected.push((kind, secrets.redact_json(&snap))),
            Ok(None) => {}
            Err(err) if is_allowed_origins_error(&err) => return Err(err),
            Err(_) => {}
        }
    }

    if collected.is_empty() {
        return Ok((fallback_kind.to_string(), None));
    }
    if collected.len() == 1 {
        let (kind, snap) = collected.remove(0);
        *active_visual_surface = Some(kind.clone());
        return Ok((kind, Some(snap)));
    }

    let chosen_idx = if let Some(prev) = active_visual_surface.as_deref()
        && let Some(idx) = collected.iter().position(|(k, _)| k == prev)
    {
        idx
    } else {
        // Turn-1 heuristic when both desktop and browser are attached: if Chrome
        // is still parked on `about:blank` (bootstrap state), surface desktop first;
        // if Chrome is already on a real page, surface browser first.
        let browser_idx = collected.iter().position(|(k, _)| k == "browser");
        let desktop_idx = collected.iter().position(|(k, _)| k == "desktop");
        match (browser_idx, desktop_idx) {
            (Some(b_idx), Some(d_idx)) => {
                let url = collected[b_idx]
                    .1
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if url.is_empty() || url.eq_ignore_ascii_case("about:blank") {
                    d_idx
                } else {
                    b_idx
                }
            }
            _ => 0,
        }
    };

    let (chosen_kind, mut primary_snap) = collected.remove(chosen_idx);
    *active_visual_surface = Some(chosen_kind.clone());
    let mut other_surfaces = Map::new();
    for (other_kind, other_snap) in collected {
        other_surfaces.insert(
            other_kind.clone(),
            summarize_background_surface(&other_kind, &other_snap),
        );
    }
    if let Some(obj) = primary_snap.as_object_mut() {
        obj.insert("active_surface".to_string(), json!(chosen_kind));
        obj.insert("other_surfaces".to_string(), Value::Object(other_surfaces));
    }
    Ok((chosen_kind, Some(primary_snap)))
}

/// Computes a deterministic 64-bit FNV-1a hash of a step's redacted arguments
/// for cursor/clock-immune action loop detection.
fn action_signature_hash(raw_args: &Value) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut hash = FNV_OFFSET;
    if let Ok(bytes) = serde_json::to_vec(raw_args) {
        for &b in &bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    }
    hash
}

/// Detects repeated identical action runs (period 1) or cyclic action sequences
/// of period `2..=5` repeated 3 full cycles in a row, independent of pixel
/// hashes (which shift on blinking cursors / top-bar clocks).
fn detect_act_loop_warning(recent_sigs: &[(String, u64)]) -> Option<String> {
    let n = recent_sigs.len();
    if n < 3 {
        return None;
    }
    let last = &recent_sigs[n - 1];
    let repeat_threshold = if matches!(
        last.0.as_str(),
        "desktop.scroll" | "browser.scroll" | "locate_scroll"
    ) {
        4
    } else {
        3
    };
    let mut consecutive = 1usize;
    for item in recent_sigs[..n - 1].iter().rev() {
        if item == last {
            consecutive += 1;
        } else {
            break;
        }
    }
    if consecutive >= repeat_threshold {
        return Some(format!(
            "Loop detected: repeated identical `{}` {consecutive} times in a row. Stop repeating the same action—inspect state with `shell.exec` or `desktop.list_windows`, switch execution tier, or return `failed` if blocked.",
            last.0
        ));
    }
    for period in 2..=5 {
        let window_len = period * 3;
        if n < window_len {
            continue;
        }
        let w = &recent_sigs[n - window_len..n];
        let cycle = &w[..period];
        if cycle.iter().all(|item| item == &cycle[0]) {
            continue;
        }
        if cycle == &w[period..period * 2] && cycle == &w[period * 2..window_len] {
            if period == 2 {
                return Some(format!(
                    "Oscillation loop detected: alternating between `{}` and `{}` for 3 cycles without net progress. Break the cycle by inspecting current state (`shell.exec` / `desktop.list_windows`) or changing strategy.",
                    cycle[0].0, cycle[1].0
                ));
            }
            let seq = cycle
                .iter()
                .map(|(action, _)| action.as_str())
                .collect::<Vec<_>>()
                .join(" -> ");
            return Some(format!(
                "Cyclic loop detected: repeated {period}-step sequence (`{seq}`) 3 times in a row without net progress. Break the cycle by inspecting current state (`snapshot.tabs`, `browser.read`, `shell.exec`, or `desktop.list_windows`) or changing strategy."
            ));
        }
    }
    None
}

fn resolve_visual_viewport(
    kind: &str,
    session_kind: &str,
    cached_capture: Option<&MaskedViewportCapture>,
    sessions: &mut Sessions,
) -> Result<(u32, u32), HookError> {
    if let Some(cap) = cached_capture {
        return Ok((cap.width, cap.height));
    }
    if let Some(cap) = sessions
        .collect_masked_viewport_capture_for(session_kind)
        .map_err(HookError::Environment)?
    {
        return Ok((cap.width, cap.height));
    }
    let Some((_cap_kind, cap)) = sessions
        .collect_masked_viewport_capture()
        .map_err(HookError::Environment)?
    else {
        return Err(HookError::Environment(format!(
            "active `{session_kind}` session has no visual viewport for `{kind}`"
        )));
    };
    Ok((cap.width, cap.height))
}

#[allow(clippy::too_many_arguments)]
fn act_probe_visual_point_step(
    kind: &str,
    point: (f64, f64),
    text: Option<&str>,
    button: Option<&str>,
    modifiers: &[String],
    session_kind: &str,
    registry: &Registry,
    cached_capture: Option<&MaskedViewportCapture>,
    sessions: &mut Sessions,
) -> Result<(Step, Option<Step>, Value, Option<SynthesizedTarget>), HookError> {
    let (x, y) = point;
    let is_mobile = uses_mobile_tap_contract(registry, session_kind);
    if !matches!(session_kind, "browser" | "desktop") && !is_mobile {
        return Err(HookError::Environment(format!(
            "visual coordinate action `{kind}` requires an active browser, desktop, or mobile session"
        )));
    }
    let (width, height) = resolve_visual_viewport(kind, session_kind, cached_capture, sessions)?;
    validate_point_in_viewport(x, y, width, height, model_hook::METHOD_ACT_STEP)?;
    let synth_target = sessions
        .synthesize_at_point(Some(session_kind), x, y)
        .map_err(HookError::Environment)?
        .map(|(_, target)| target);
    let (viewport, at_value, _, _) = build_at_value(session_kind, x, y, width, height);

    if is_mobile {
        let tap_json =
            mobile_visual_tap_step_json(registry, session_kind, x, y, synth_target.as_ref());
        let tap_step =
            case::parse_single_step(&tap_json.to_string()).map_err(HookError::Environment)?;
        let followup = match text {
            Some(txt) => {
                let mut outer = Map::new();
                outer.insert(format!("{session_kind}.input_text"), json!({ "text": txt }));
                Some(
                    case::parse_single_step(&Value::Object(outer).to_string())
                        .map_err(HookError::Environment)?,
                )
            }
            None => None,
        };
        return Ok((tap_step, followup, viewport, None));
    }

    let step_name = match (session_kind, text.is_some()) {
        ("desktop", false) => "desktop.click",
        ("desktop", true) => "desktop.type",
        (_, false) => "browser.click",
        (_, true) => "browser.type",
    };
    let mut step_args = Map::new();
    step_args.insert("at".to_string(), at_value);
    if let Some(txt) = text {
        step_args.insert("text".to_string(), Value::String(txt.to_string()));
    } else {
        if let Some(btn) = button {
            if session_kind == "desktop" {
                match btn {
                    "left" | "right" | "double" | "triple" => {
                        step_args.insert("button".to_string(), json!(btn));
                    }
                    other => {
                        return Err(HookError::invalid_output(format!(
                            "`locate_click` button `{other}` is not supported on `desktop.click`; use `left`, `right`, `double`, or `triple`"
                        )));
                    }
                }
            } else {
                match btn {
                    "left" | "right" | "middle" => {
                        step_args.insert("button".to_string(), json!(btn));
                    }
                    "double" => {
                        step_args.insert("count".to_string(), json!(2));
                    }
                    other => {
                        return Err(HookError::invalid_output(format!(
                            "`locate_click` button `{other}` is not supported on `browser.click`; use `left`, `right`, `middle`, or `double`"
                        )));
                    }
                }
            }
        }
        if !modifiers.is_empty() {
            if session_kind == "desktop" {
                step_args.insert("modifiers".to_string(), json!(modifiers));
            } else {
                return Err(HookError::invalid_output(
                    "`locate_click` `modifiers` is supported on `desktop` surfaces only; use `browser.press` or `desktop.click` instead".to_string(),
                ));
            }
        }
    }
    let mut outer = Map::new();
    outer.insert(step_name.to_string(), Value::Object(step_args));
    let step = case::parse_single_step(&Value::Object(outer).to_string())
        .map_err(HookError::Environment)?;
    Ok((step, None, viewport, synth_target))
}

#[allow(clippy::too_many_arguments)]
fn act_probe_visual_drag_step(
    from: (f64, f64),
    to: (f64, f64),
    button: Option<&str>,
    steps: Option<u32>,
    duration_ms: Option<u64>,
    session_kind: &str,
    cached_capture: Option<&MaskedViewportCapture>,
    sessions: &mut Sessions,
) -> Result<(Step, Value), HookError> {
    if !matches!(session_kind, "browser" | "desktop") {
        return Err(HookError::Environment(format!(
            "visual coordinate action `locate_drag` requires an active browser or desktop session (got `{session_kind}`)"
        )));
    }
    let (width, height) =
        resolve_visual_viewport("locate_drag", session_kind, cached_capture, sessions)?;
    validate_point_in_viewport(from.0, from.1, width, height, model_hook::METHOD_ACT_STEP)?;
    validate_point_in_viewport(to.0, to.1, width, height, model_hook::METHOD_ACT_STEP)?;
    let (viewport, from_at, _, _) = build_at_value(session_kind, from.0, from.1, width, height);
    let (_, to_at, _, _) = build_at_value(session_kind, to.0, to.1, width, height);

    let step_name = if session_kind == "desktop" {
        "desktop.drag"
    } else {
        "browser.drag"
    };
    let mut step_args = Map::new();
    step_args.insert("from".to_string(), json!({ "at": from_at }));
    step_args.insert("to".to_string(), json!({ "at": to_at }));
    if session_kind == "desktop" {
        if let Some(btn) = button {
            step_args.insert("button".to_string(), json!(btn));
        }
        if let Some(st) = steps {
            step_args.insert("steps".to_string(), json!(st));
        }
        if let Some(ms) = duration_ms {
            step_args.insert("duration_ms".to_string(), json!(ms));
        }
    }
    let mut outer = Map::new();
    outer.insert(step_name.to_string(), Value::Object(step_args));
    let step = case::parse_single_step(&Value::Object(outer).to_string())
        .map_err(HookError::Environment)?;
    Ok((step, viewport))
}

fn act_probe_visual_hover_step(
    point: (f64, f64),
    session_kind: &str,
    cached_capture: Option<&MaskedViewportCapture>,
    sessions: &mut Sessions,
) -> Result<(Step, Value), HookError> {
    if !matches!(session_kind, "browser" | "desktop") {
        return Err(HookError::Environment(format!(
            "visual coordinate action `locate_hover` requires an active browser or desktop session (got `{session_kind}`)"
        )));
    }
    let (width, height) =
        resolve_visual_viewport("locate_hover", session_kind, cached_capture, sessions)?;
    validate_point_in_viewport(point.0, point.1, width, height, model_hook::METHOD_ACT_STEP)?;
    let (viewport, at_value, _, _) = build_at_value(session_kind, point.0, point.1, width, height);
    let step_name = if session_kind == "desktop" {
        "desktop.hover"
    } else {
        "browser.hover"
    };
    let mut outer = Map::new();
    outer.insert(step_name.to_string(), json!({ "at": at_value }));
    let step = case::parse_single_step(&Value::Object(outer).to_string())
        .map_err(HookError::Environment)?;
    Ok((step, viewport))
}

fn act_probe_visual_scroll_step(
    point: (f64, f64),
    delta_x: f64,
    delta_y: f64,
    session_kind: &str,
    cached_capture: Option<&MaskedViewportCapture>,
    sessions: &mut Sessions,
) -> Result<(Step, Value), HookError> {
    if !matches!(session_kind, "browser" | "desktop") {
        return Err(HookError::Environment(format!(
            "visual coordinate action `locate_scroll` requires an active browser or desktop session (got `{session_kind}`)"
        )));
    }
    let (width, height) =
        resolve_visual_viewport("locate_scroll", session_kind, cached_capture, sessions)?;
    validate_point_in_viewport(point.0, point.1, width, height, model_hook::METHOD_ACT_STEP)?;
    let (viewport, at_value, _, _) = build_at_value(session_kind, point.0, point.1, width, height);
    let step_name = if session_kind == "desktop" {
        "desktop.scroll"
    } else {
        "browser.scroll"
    };
    let mut step_args = Map::new();
    step_args.insert("at".to_string(), at_value);
    if delta_x != 0.0 {
        step_args.insert("delta_x".to_string(), json!(delta_x));
    }
    if delta_y != 0.0 {
        step_args.insert("delta_y".to_string(), json!(delta_y));
    }
    let mut outer = Map::new();
    outer.insert(step_name.to_string(), Value::Object(step_args));
    let step = case::parse_single_step(&Value::Object(outer).to_string())
        .map_err(HookError::Environment)?;
    Ok((step, viewport))
}

fn handle_act(req: ActRequest, registry: &Registry) -> SessionResponse {
    handle_act_with_options(req, ActOptions::default(), registry)
}

#[allow(clippy::too_many_lines)]
fn handle_act_with_options(
    req: ActRequest,
    options: ActOptions,
    registry: &Registry,
) -> SessionResponse {
    if req.goal.trim().is_empty() {
        return error_response(ExitCode::Usage, "usage", "`--goal` must not be empty");
    }
    if req.max_steps == 0 || req.max_steps > MAX_ACT_MAX_STEPS {
        return error_response(
            ExitCode::Usage,
            "usage",
            format!("`--max-steps` must be between 1 and {MAX_ACT_MAX_STEPS}"),
        );
    }
    if req.timeout_ms == 0 {
        return error_response(
            ExitCode::Usage,
            "usage",
            "`--timeout-ms` must be at least 1",
        );
    }
    for constraint in &options.constraints {
        if constraint.trim().is_empty() {
            return error_response(ExitCode::Usage, "usage", "`--constraint` must not be empty");
        }
    }

    let (session_dir, _lock, mut state) = match acquire_existing(&req.sessions_dir, &req.id) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };

    state
        .env_names
        .extend(case::env_references(&Value::String(req.goal.clone())));
    if let Some(ev) = &req.evidence {
        state.env_names.extend(case::env_references(ev));
    }
    for constraint in &options.constraints {
        state
            .env_names
            .extend(case::env_references(&Value::String(constraint.clone())));
    }

    let mut secrets = store::secrets_from_env_names(&state.env_names);
    if sync_pause_from_disk(&session_dir, &mut state, &secrets) {
        return paused_rejection_response(&state, &secrets);
    }
    invalidate_frozen_context(&session_dir, &mut state);
    let backend = match resolve_model_backend(
        req.hook_override.as_ref(),
        req.model_override.as_ref(),
        req.reasoning_effort_override.as_deref(),
        &mut state,
        &mut secrets,
    ) {
        Ok(backend) => backend,
        Err(resp) => return *resp,
    };
    let expanded_goal = match case::expand_env(&req.goal, &mut secrets) {
        Ok(g) => g,
        Err(msg) => {
            return error_response(
                ExitCode::InvalidCase,
                "invalid_input",
                secrets.redact(&format!("`--goal`: {msg}")),
            );
        }
    };
    let mut expanded_constraints = Vec::with_capacity(options.constraints.len());
    for constraint in &options.constraints {
        match case::expand_env(constraint, &mut secrets) {
            Ok(expanded) => expanded_constraints.push(secrets.redact(expanded.trim())),
            Err(msg) => {
                return error_response(
                    ExitCode::InvalidCase,
                    "invalid_input",
                    secrets.redact(&format!("`--constraint`: {msg}")),
                );
            }
        }
    }

    let capture_mask_policy = CaptureMaskPolicy::from_allow_unmasked(options.allow_unmasked);
    let effective_hybrid = options.hybrid || state.handles.len() > 1;

    if !effective_hybrid && (req.screenshot || req.som) && state.handles.is_empty() {
        return error_response(
            ExitCode::Environment,
            "environment",
            "no active visual session; run `browser.open`, `desktop.launch`, or `android.launch` before calling `act` with `--screenshot` or `--som`",
        );
    }

    let effective_registry = match resolve_target_session_registry(&state.plugins, registry) {
        Ok(reg) => reg,
        Err((code, kind, message)) => return error_response(code, kind, secrets.redact(&message)),
    };

    let explicit_evidence = match &req.evidence {
        Some(raw_ev) => match case::interpolate(raw_ev, &state.vars, &mut secrets) {
            Ok(interpolated) => Some(secrets.redact_json(&interpolated)),
            Err(err) => {
                return error_response(
                    ExitCode::InvalidCase,
                    "invalid_input",
                    secrets.redact(&format!("`--evidence`: {}", err.message)),
                );
            }
        },
        None => None,
    };

    let existing_steps = match store::load_steps(&session_dir) {
        Ok(steps) => steps,
        Err(message) => {
            return error_response(
                ExitCode::Environment,
                "environment",
                secrets.redact(&message),
            );
        }
    };
    let mut next_step_index = existing_steps.len() + 1;

    let mut sessions =
        match reattach_sessions(&state, &req.base_directory, effective_registry.as_ref()) {
            Ok(s) => s,
            Err(message) => {
                return error_response(
                    ExitCode::Environment,
                    "environment",
                    secrets.redact(&message),
                );
            }
        };

    let act_started_ms = store::now_ms();
    let mut history: Vec<Value> = Vec::new();
    let mut executed_steps: Vec<Value> = Vec::new();
    let mut final_status = "max_steps_exceeded";
    let mut final_summary = String::new();
    let mut final_reason: Option<String> = None;
    let mut visual_session_kind = preferred_visual_handle_kind(&state.handles)
        .or_else(|| state.handles.keys().next().cloned())
        .unwrap_or_else(|| "session".to_string());
    let mut final_session_kind = if effective_hybrid {
        "hybrid".to_string()
    } else {
        visual_session_kind.clone()
    };
    let mut last_viewport: Option<Value> = None;
    let mut last_audit: Option<ModelAudit> = None;
    let mut model_calls: usize = 0;
    let mut total_model_latency_ms: u64 = 0;
    let mut max_model_latency_ms: u64 = 0;
    let mut usage_totals = ActUsageAccumulator::default();
    const MAX_CONSECUTIVE_INVALID_OUTPUTS: usize = 2;
    let mut consecutive_invalid_outputs: usize = 0;
    let mut prev_obs_fp: Option<u64> = None;
    let mut prev_step_expects_change = false;
    let mut consecutive_unchanged: usize = 0;
    let mut last_failed_sig: Option<(String, String)> = None;
    let mut verified_since_last_mutation = false;
    let mut verification_gate_interceptions: usize = 0;
    let mut verification_gate_triggered = false;
    let mut max_compacted_steps_count: usize = 0;
    let mut roi_zoom_refinements: usize = 0;
    let mut active_visual_surface: Option<String> = None;
    let mut recent_action_sigs: Vec<(String, u64)> = Vec::new();
    let mut loop_warnings: usize = 0;
    let mut consecutive_non_visual_turns: usize = 0;
    let mut consecutive_visual_skips: usize = 0;
    let mut visual_fast_path_skips: usize = 0;
    let mut force_capture_next_turn = false;

    let mut last_preview = PreviewOutcome::default();
    for step_num in 1..=req.max_steps {
        if sync_pause_from_disk(&session_dir, &mut state, &secrets) {
            let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
            return paused_rejection_response(&state, &secrets);
        }
        let (mut turn_visual_kind, snapshot) = match collect_act_snapshots(
            &mut sessions,
            effective_hybrid,
            &mut active_visual_surface,
            &visual_session_kind,
            &secrets,
        ) {
            Ok(pair) => pair,
            Err(message) => {
                let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                return error_response(
                    ExitCode::Environment,
                    "environment",
                    secrets.redact(&message),
                );
            }
        };
        let preferred_capture_kind = active_visual_surface.as_deref();
        let mut capture_kind: Option<String> = None;
        let defer_visual_capture = effective_hybrid
            && req.screenshot
            && !req.som
            && step_num > 1
            && !force_capture_next_turn
            && consecutive_non_visual_turns >= 2
            && consecutive_visual_skips < 4;
        force_capture_next_turn = false;
        let (masked_capture, som_marks): (
            Option<MaskedViewportCapture>,
            Option<Vec<MaskedSomMark>>,
        ) = if req.som {
            consecutive_visual_skips = 0;
            match collect_act_som_capture_for(
                &mut sessions,
                preferred_capture_kind,
                capture_mask_policy,
            ) {
                Ok(Some((cap_kind, som))) => {
                    capture_kind = Some(cap_kind.clone());
                    if turn_visual_kind == "session" {
                        turn_visual_kind = cap_kind;
                    }
                    last_viewport = Some(json!({
                        "width": som.capture.width,
                        "height": som.capture.height,
                    }));
                    (Some(som.capture), Some(som.marks))
                }
                Ok(None) => {
                    match collect_act_viewport_capture_for(
                        &mut sessions,
                        preferred_capture_kind,
                        capture_mask_policy,
                    ) {
                        Ok(Some((cap_kind, cap))) => {
                            capture_kind = Some(cap_kind.clone());
                            if turn_visual_kind == "session" {
                                turn_visual_kind = cap_kind;
                            }
                            last_viewport =
                                Some(json!({ "width": cap.width, "height": cap.height }));
                            (Some(cap), None)
                        }
                        Ok(None) if effective_hybrid => (None, None),
                        Ok(None) => {
                            let _ = detach_and_persist_handles(
                                &session_dir,
                                &mut state,
                                sessions,
                                &secrets,
                            );
                            return error_response(
                                ExitCode::Environment,
                                "environment",
                                "active session has no visual surface for `--som`",
                            );
                        }
                        Err(message) => {
                            let _ = detach_and_persist_handles(
                                &session_dir,
                                &mut state,
                                sessions,
                                &secrets,
                            );
                            return error_response(
                                ExitCode::Environment,
                                "environment",
                                secrets.redact(&message),
                            );
                        }
                    }
                }
                Err(message) => {
                    let _ =
                        detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                    return error_response(
                        ExitCode::Environment,
                        "environment",
                        secrets.redact(&message),
                    );
                }
            }
        } else if defer_visual_capture {
            consecutive_visual_skips += 1;
            visual_fast_path_skips += 1;
            (None, None)
        } else if req.screenshot {
            consecutive_visual_skips = 0;
            match collect_act_viewport_capture_for(
                &mut sessions,
                preferred_capture_kind,
                capture_mask_policy,
            ) {
                Ok(Some((cap_kind, cap))) => {
                    capture_kind = Some(cap_kind.clone());
                    if turn_visual_kind == "session" {
                        turn_visual_kind = cap_kind;
                    }
                    last_viewport = Some(json!({ "width": cap.width, "height": cap.height }));
                    (Some(cap), None)
                }
                Ok(None) if effective_hybrid => (None, None),
                Ok(None) => {
                    let _ =
                        detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                    return error_response(
                        ExitCode::Environment,
                        "environment",
                        "active session has no visual surface for `--screenshot`",
                    );
                }
                Err(message) => {
                    let _ =
                        detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                    return error_response(
                        ExitCode::Environment,
                        "environment",
                        secrets.redact(&message),
                    );
                }
            }
        } else {
            (None, None)
        };
        visual_session_kind = turn_visual_kind;
        let prompt_session_kind = if effective_hybrid {
            "hybrid"
        } else {
            visual_session_kind.as_str()
        };
        final_session_kind = prompt_session_kind.to_string();

        let curr_obs_fp = if snapshot.is_some() || masked_capture.is_some() {
            Some(state_fingerprint(
                snapshot.as_ref(),
                masked_capture.as_ref(),
            ))
        } else {
            None
        };
        let expected_change = std::mem::take(&mut prev_step_expects_change);
        if let (Some(prev_fp), Some(curr_fp)) = (prev_obs_fp, curr_obs_fp) {
            if curr_fp != prev_fp {
                consecutive_unchanged = 0;
            } else if expected_change {
                consecutive_unchanged += 1;
                if let Some(last_obj) = history.last_mut().and_then(Value::as_object_mut) {
                    last_obj.insert("page_changed".to_string(), Value::Bool(false));
                    let note = if consecutive_unchanged >= 2 {
                        "Page state has not changed across consecutive actions. Stop repeating the same target—inspect `snapshot`/screenshot carefully and try a different control or action."
                    } else {
                        "Page state did not change after this action; verify you targeted an interactive control before repeating."
                    };
                    last_obj
                        .entry("note".to_string())
                        .or_insert_with(|| Value::String(note.to_string()));
                }
            }
        }

        let available_actions = act_available_actions(
            effective_registry.as_ref(),
            prompt_session_kind,
            effective_hybrid,
        );
        let dyn_evidence = explicit_evidence.clone().or_else(|| {
            if state.vars.is_empty() {
                None
            } else {
                Some(secrets.redact_json(&json!({ "vars": state.vars })))
            }
        });
        let compacted = compact_act_history(&history, &secrets);
        max_compacted_steps_count = max_compacted_steps_count.max(compacted.compacted_steps_count);
        let extras = ActStepExtras {
            hybrid: effective_hybrid,
            constraints: &expanded_constraints,
            compacted_summary: compacted.compacted_summary.as_deref(),
            compacted_steps_count: compacted.compacted_steps_count,
            verify_before_done: options.verify_before_done,
            allow_unmasked: !capture_mask_policy.mask_inputs,
            roi_zoom: options.roi_zoom,
        };

        let outcome = match invoke_act_step_with_extras(
            &backend,
            req.timeout_ms,
            ActStepParams {
                session_id: &state.id,
                session_kind: prompt_session_kind,
                goal: &expanded_goal,
                step_index: step_num,
                max_steps: req.max_steps,
                available_actions: &available_actions,
                history: compacted.recent,
                snapshot: snapshot.as_ref(),
                evidence: dyn_evidence.as_ref(),
                masked_capture: masked_capture.as_ref(),
                coord_mode: req.coord_mode.unwrap_or_default(),
                som_marks: som_marks.as_deref(),
            },
            &extras,
            &mut secrets,
        ) {
            Ok(outcome) => outcome,
            Err(HookError::InvalidOutput { message, audit }) => {
                model_calls += 1;
                if let Some(audit) = audit {
                    total_model_latency_ms =
                        total_model_latency_ms.saturating_add(audit.latency_ms);
                    max_model_latency_ms = max_model_latency_ms.max(audit.latency_ms);
                    if let Some(usage) = audit.usage.as_ref() {
                        usage_totals.add(usage);
                    }
                    last_audit = Some(*audit);
                }
                consecutive_invalid_outputs += 1;
                consecutive_non_visual_turns = 0;
                consecutive_visual_skips = 0;
                force_capture_next_turn = true;
                let redacted_msg = secrets.redact(&message);
                if step_num < req.max_steps
                    && consecutive_invalid_outputs <= MAX_CONSECUTIVE_INVALID_OUTPUTS
                {
                    history.push(json!({
                        "iteration": step_num,
                        "action_kind": "invalid_output",
                        "use": Value::Null,
                        "status": "failed",
                        "summary": "model response failed schema validation",
                        "error": format!("{redacted_msg}. Reply ONLY with a valid JSON object matching the required `act_step` schema."),
                    }));
                    continue;
                }
                let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                return error_response(ExitCode::Environment, "environment", redacted_msg);
            }
            Err(hook_err) => {
                let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                let (code, kind, msg) = hook_err.into_code_and_kind();
                return error_response(code, kind, secrets.redact(&msg));
            }
        };

        model_calls += 1;
        total_model_latency_ms = total_model_latency_ms.saturating_add(outcome.audit.latency_ms);
        max_model_latency_ms = max_model_latency_ms.max(outcome.audit.latency_ms);
        if let Some(usage) = outcome.audit.usage.as_ref() {
            usage_totals.add(usage);
        }
        final_summary = outcome.summary.clone();
        last_audit = Some(outcome.audit.clone());

        match outcome.status {
            ActStepStatus::Done => {
                if options.verify_before_done
                    && !verified_since_last_mutation
                    && verification_gate_interceptions < MAX_VERIFY_BEFORE_DONE_INTERCEPTIONS
                {
                    verification_gate_triggered = true;
                    verification_gate_interceptions += 1;
                    consecutive_non_visual_turns = 0;
                    consecutive_visual_skips = 0;
                    force_capture_next_turn = true;
                    history.push(json!({
                        "iteration": step_num,
                        "action_kind": "verify_before_done_gate",
                        "use": Value::Null,
                        "status": "rejected",
                        "summary": "Premature `done` intercepted by verify-before-done gate",
                        "note": "No deterministic read-only verification step (`cli.run`, `shell.exec`, `db.query`, `desktop.read`, `browser.read`, `http.request`, `desktop.read_clipboard`, `browser.read_clipboard`) has succeeded since the last mutating action. Verify persisted files or final UI state with a read-only check before returning `status: \"done\"`.",
                    }));
                    if step_num == req.max_steps {
                        final_reason = Some(
                            "verify-before-done gate intercepted premature `done` on the final step before deterministic verification could run"
                                .to_string(),
                        );
                    }
                    continue;
                }
                final_status = "done";
                final_reason = outcome.reason;
                break;
            }
            ActStepStatus::Failed => {
                final_status = "failed";
                final_reason = outcome.reason.or(Some(outcome.summary));
                break;
            }
            ActStepStatus::Continue => {
                let chunk_actions: Vec<ActStepAction> = if !outcome.actions.is_empty() {
                    outcome.actions
                } else {
                    outcome.action.into_iter().collect()
                };
                if chunk_actions.is_empty() {
                    consecutive_invalid_outputs += 1;
                    let msg = "model `model/act_step` returned `continue` without an `action`";
                    if step_num < req.max_steps
                        && consecutive_invalid_outputs <= MAX_CONSECUTIVE_INVALID_OUTPUTS
                    {
                        history.push(json!({
                            "iteration": step_num,
                            "action_kind": "invalid_output",
                            "use": Value::Null,
                            "status": "failed",
                            "summary": outcome.summary,
                            "error": format!("{msg}. Include an `action` object or non-empty `actions` array when `status` is `continue`."),
                        }));
                        continue;
                    }
                    let _ =
                        detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                    return error_response(ExitCode::Environment, "environment", msg);
                }

                // Pre-validate all declarative `Step` entries before executing any action in the chunk
                // so a malformed chunk fails cleanly as a recoverable invalid-action turn.
                let mut pre_parsed_steps: Vec<Option<Step>> =
                    Vec::with_capacity(chunk_actions.len());
                let mut pre_validation_err: Option<(Option<String>, String)> = None;
                for act_action in &chunk_actions {
                    match act_action {
                        ActStepAction::Step { use_action, with } => {
                            if use_action.starts_with("model.")
                                || effective_registry.get(use_action).is_none()
                            {
                                pre_validation_err = Some((
                                    Some(use_action.clone()),
                                    secrets.redact(&format!(
                                        "model `model/act_step` requested unavailable or disallowed step action `{use_action}`"
                                    )),
                                ));
                                break;
                            }
                            state.env_names.extend(case::env_references(with));
                            secrets = store::secrets_from_env_names(&state.env_names);
                            let step_json = json!({ use_action: with });
                            match case::parse_single_step(&step_json.to_string()) {
                                Ok(step) => pre_parsed_steps.push(Some(step)),
                                Err(msg) => {
                                    pre_validation_err =
                                        Some((Some(use_action.clone()), secrets.redact(&msg)));
                                    break;
                                }
                            }
                        }
                        ActStepAction::LocateClick { .. }
                        | ActStepAction::LocateType { .. }
                        | ActStepAction::LocateDrag { .. }
                        | ActStepAction::LocateHover { .. }
                        | ActStepAction::LocateScroll { .. } => {
                            pre_parsed_steps.push(None);
                        }
                    }
                }
                if let Some((bad_label, redacted_msg)) = pre_validation_err {
                    consecutive_invalid_outputs += 1;
                    if step_num < req.max_steps
                        && consecutive_invalid_outputs <= MAX_CONSECUTIVE_INVALID_OUTPUTS
                    {
                        history.push(json!({
                            "iteration": step_num,
                            "action_kind": "invalid_action",
                            "use": bad_label,
                            "status": "failed",
                            "summary": outcome.summary,
                            "error": format!("{redacted_msg}. Choose actions from `available_actions` with valid arguments."),
                        }));
                        continue;
                    }
                    let _ =
                        detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                    return error_response(ExitCode::Environment, "environment", redacted_msg);
                }

                struct ActStepSetup {
                    step: Step,
                    followup_step: Option<Step>,
                    viewport: Option<Value>,
                    synth: Option<SynthesizedTarget>,
                    kind_label: &'static str,
                    roi_meta: Option<Value>,
                }

                let chunk_len = chunk_actions.len();
                let visual_hints = outcome.visual_hints;
                let mut chunk_prev_snap = snapshot.clone();
                let mut chunk_executed_records: Vec<Value> = Vec::with_capacity(chunk_len);
                let mut chunk_action_names: Vec<String> = Vec::with_capacity(chunk_len);
                let mut chunk_all_ok = true;
                let mut chunk_any_mutated = false;
                let mut chunk_all_non_visual = true;
                let mut chunk_last_err: Option<String> = None;
                let mut chunk_last_action_label = String::new();
                let mut chunk_last_kind_label: &'static str = "step";
                let mut chunk_last_result: Option<Value> = None;
                let mut chunk_last_roi_meta: Option<Value> = None;
                let mut chunk_stopped_at: Option<usize> = None;
                let mut chunk_remaining_skipped: usize = 0;
                let mut chunk_stop_reason: Option<&'static str> = None;
                let mut chunk_env_err: Option<String> = None;
                let mut chunk_recoverable_invalid: Option<(Option<String>, String)> = None;

                for (chunk_idx, (act_action, parsed_step_opt)) in
                    chunk_actions.into_iter().zip(pre_parsed_steps).enumerate()
                {
                    if sync_pause_from_disk(&session_dir, &mut state, &secrets) {
                        let _ = detach_and_persist_handles(
                            &session_dir,
                            &mut state,
                            sessions,
                            &secrets,
                        );
                        return paused_rejection_response(&state, &secrets);
                    }

                    let action_hint = visual_hints.get(chunk_idx).and_then(Option::as_ref);
                    let active_visual_kind = capture_kind
                        .as_deref()
                        .unwrap_or(visual_session_kind.as_str());
                    let requested_action_label = match &act_action {
                        ActStepAction::Step { use_action, .. } => Some(use_action.clone()),
                        ActStepAction::LocateClick { .. } => Some("locate_click".to_string()),
                        ActStepAction::LocateType { .. } => Some("locate_type".to_string()),
                        ActStepAction::LocateDrag { .. } => Some("locate_drag".to_string()),
                        ActStepAction::LocateHover { .. } => Some("locate_hover".to_string()),
                        ActStepAction::LocateScroll { .. } => Some("locate_scroll".to_string()),
                    };

                    let step_setup: Result<ActStepSetup, HookError> = match act_action {
                        ActStepAction::Step { .. } => match parsed_step_opt {
                            Some(step) => Ok(ActStepSetup {
                                step,
                                followup_step: None,
                                viewport: None,
                                synth: None,
                                kind_label: "step",
                                roi_meta: None,
                            }),
                            None => Err(HookError::invalid_output(
                                "internal step setup missing parsed step".to_string(),
                            )),
                        },
                        ActStepAction::LocateClick {
                            x,
                            y,
                            button,
                            modifiers,
                        } => {
                            let mut target_pt = (x, y);
                            let mut roi_meta = None;
                            let default_hint = model_hook::ActVisualHint::default();
                            let hint = action_hint.unwrap_or(&default_hint);
                            if options.roi_zoom
                                && let Some(cap) = masked_capture.as_ref()
                                && should_run_roi_zoom(
                                    cap.width,
                                    cap.height,
                                    hint.bbox,
                                    hint.som_id,
                                    hint.zoom,
                                )
                            {
                                let refine_query =
                                    hint.target_description.as_deref().unwrap_or_else(|| {
                                        if !outcome.summary.is_empty() {
                                            &outcome.summary
                                        } else {
                                            &expanded_goal
                                        }
                                    });
                                match refine_act_visual_with_roi_zoom(
                                    &backend,
                                    req.timeout_ms,
                                    &state.id,
                                    active_visual_kind,
                                    refine_query,
                                    cap,
                                    req.coord_mode.unwrap_or_default(),
                                    (x, y),
                                    hint,
                                    &mut secrets,
                                    &mut model_calls,
                                    &mut total_model_latency_ms,
                                    &mut max_model_latency_ms,
                                    &mut usage_totals,
                                ) {
                                    Ok(refined) => {
                                        target_pt = (refined.x, refined.y);
                                        if refined.refined {
                                            roi_zoom_refinements += 1;
                                        }
                                        roi_meta = Some(refined.meta);
                                    }
                                    Err(HookError::InvalidOutput {
                                        message: reason, ..
                                    }) => {
                                        roi_meta = Some(json!({
                                            "refined": false,
                                            "reason": secrets.redact(&reason),
                                            "stage1": { "x": x, "y": y },
                                        }));
                                    }
                                    Err(err) => {
                                        let _ = detach_and_persist_handles(
                                            &session_dir,
                                            &mut state,
                                            sessions,
                                            &secrets,
                                        );
                                        let (code, kind, msg) = err.into_code_and_kind();
                                        return error_response(code, kind, secrets.redact(&msg));
                                    }
                                }
                            }
                            let cached_cap = if chunk_idx == 0 {
                                masked_capture.as_ref()
                            } else {
                                None
                            };
                            act_probe_visual_point_step(
                                "locate_click",
                                target_pt,
                                None,
                                button.as_deref(),
                                &modifiers,
                                active_visual_kind,
                                effective_registry.as_ref(),
                                cached_cap,
                                &mut sessions,
                            )
                            .map(|(step, followup_step, vp, synth)| {
                                ActStepSetup {
                                    step,
                                    followup_step,
                                    viewport: Some(vp),
                                    synth,
                                    kind_label: "locate_click",
                                    roi_meta,
                                }
                            })
                        }
                        ActStepAction::LocateType { x, y, text } => {
                            state
                                .env_names
                                .extend(case::env_references(&Value::String(text.clone())));
                            secrets = store::secrets_from_env_names(&state.env_names);
                            let mut target_pt = (x, y);
                            let mut roi_meta = None;
                            let default_hint = model_hook::ActVisualHint::default();
                            let hint = action_hint.unwrap_or(&default_hint);
                            if options.roi_zoom
                                && let Some(cap) = masked_capture.as_ref()
                                && should_run_roi_zoom(
                                    cap.width,
                                    cap.height,
                                    hint.bbox,
                                    hint.som_id,
                                    hint.zoom,
                                )
                            {
                                let refine_query =
                                    hint.target_description.as_deref().unwrap_or_else(|| {
                                        if !outcome.summary.is_empty() {
                                            &outcome.summary
                                        } else {
                                            &expanded_goal
                                        }
                                    });
                                match refine_act_visual_with_roi_zoom(
                                    &backend,
                                    req.timeout_ms,
                                    &state.id,
                                    active_visual_kind,
                                    refine_query,
                                    cap,
                                    req.coord_mode.unwrap_or_default(),
                                    (x, y),
                                    hint,
                                    &mut secrets,
                                    &mut model_calls,
                                    &mut total_model_latency_ms,
                                    &mut max_model_latency_ms,
                                    &mut usage_totals,
                                ) {
                                    Ok(refined) => {
                                        target_pt = (refined.x, refined.y);
                                        if refined.refined {
                                            roi_zoom_refinements += 1;
                                        }
                                        roi_meta = Some(refined.meta);
                                    }
                                    Err(HookError::InvalidOutput {
                                        message: reason, ..
                                    }) => {
                                        roi_meta = Some(json!({
                                            "refined": false,
                                            "reason": secrets.redact(&reason),
                                            "stage1": { "x": x, "y": y },
                                        }));
                                    }
                                    Err(err) => {
                                        let _ = detach_and_persist_handles(
                                            &session_dir,
                                            &mut state,
                                            sessions,
                                            &secrets,
                                        );
                                        let (code, kind, msg) = err.into_code_and_kind();
                                        return error_response(code, kind, secrets.redact(&msg));
                                    }
                                }
                            }
                            let cached_cap = if chunk_idx == 0 {
                                masked_capture.as_ref()
                            } else {
                                None
                            };
                            act_probe_visual_point_step(
                                "locate_type",
                                target_pt,
                                Some(&text),
                                None,
                                &[],
                                active_visual_kind,
                                effective_registry.as_ref(),
                                cached_cap,
                                &mut sessions,
                            )
                            .map(|(step, followup_step, vp, synth)| {
                                ActStepSetup {
                                    step,
                                    followup_step,
                                    viewport: Some(vp),
                                    synth,
                                    kind_label: "locate_type",
                                    roi_meta,
                                }
                            })
                        }
                        ActStepAction::LocateDrag {
                            from_x,
                            from_y,
                            to_x,
                            to_y,
                            button,
                            steps,
                            duration_ms,
                        } => {
                            let mut from_pt = (from_x, from_y);
                            let mut to_pt = (to_x, to_y);
                            let mut roi_meta = None;
                            if options.roi_zoom
                                && let Some(hint) = action_hint
                                && let Some(cap) = masked_capture.as_ref()
                            {
                                let mut drag_roi = Map::new();
                                if hint.zoom || hint.bbox.is_some() {
                                    let from_query =
                                        hint.target_description.as_deref().unwrap_or_else(|| {
                                            if !outcome.summary.is_empty() {
                                                &outcome.summary
                                            } else {
                                                &expanded_goal
                                            }
                                        });
                                    match refine_act_visual_with_roi_zoom(
                                        &backend,
                                        req.timeout_ms,
                                        &state.id,
                                        active_visual_kind,
                                        from_query,
                                        cap,
                                        req.coord_mode.unwrap_or_default(),
                                        from_pt,
                                        hint,
                                        &mut secrets,
                                        &mut model_calls,
                                        &mut total_model_latency_ms,
                                        &mut max_model_latency_ms,
                                        &mut usage_totals,
                                    ) {
                                        Ok(refined) => {
                                            from_pt = (refined.x, refined.y);
                                            if refined.refined {
                                                roi_zoom_refinements += 1;
                                            }
                                            drag_roi.insert("from".to_string(), refined.meta);
                                        }
                                        Err(HookError::InvalidOutput {
                                            message: reason, ..
                                        }) => {
                                            drag_roi.insert(
                                                "from".to_string(),
                                                json!({
                                                    "refined": false,
                                                    "reason": secrets.redact(&reason),
                                                    "stage1": { "x": from_x, "y": from_y },
                                                }),
                                            );
                                        }
                                        Err(err) => {
                                            let _ = detach_and_persist_handles(
                                                &session_dir,
                                                &mut state,
                                                sessions,
                                                &secrets,
                                            );
                                            let (code, kind, msg) = err.into_code_and_kind();
                                            return error_response(
                                                code,
                                                kind,
                                                secrets.redact(&msg),
                                            );
                                        }
                                    }
                                }
                                if (hint.zoom && hint.to_target_description.is_some())
                                    || hint.to_bbox.is_some()
                                {
                                    let to_hint = model_hook::ActVisualHint {
                                        bbox: hint.to_bbox,
                                        som_id: None,
                                        zoom: hint.zoom,
                                        target_description: hint.to_target_description.clone(),
                                        to_bbox: None,
                                        to_target_description: None,
                                    };
                                    let to_query = to_hint
                                        .target_description
                                        .as_deref()
                                        .unwrap_or(&expanded_goal);
                                    match refine_act_visual_with_roi_zoom(
                                        &backend,
                                        req.timeout_ms,
                                        &state.id,
                                        active_visual_kind,
                                        to_query,
                                        cap,
                                        req.coord_mode.unwrap_or_default(),
                                        to_pt,
                                        &to_hint,
                                        &mut secrets,
                                        &mut model_calls,
                                        &mut total_model_latency_ms,
                                        &mut max_model_latency_ms,
                                        &mut usage_totals,
                                    ) {
                                        Ok(refined) => {
                                            to_pt = (refined.x, refined.y);
                                            if refined.refined {
                                                roi_zoom_refinements += 1;
                                            }
                                            drag_roi.insert("to".to_string(), refined.meta);
                                        }
                                        Err(HookError::InvalidOutput {
                                            message: reason, ..
                                        }) => {
                                            drag_roi.insert(
                                                "to".to_string(),
                                                json!({
                                                    "refined": false,
                                                    "reason": secrets.redact(&reason),
                                                    "stage1": { "x": to_x, "y": to_y },
                                                }),
                                            );
                                        }
                                        Err(err) => {
                                            let _ = detach_and_persist_handles(
                                                &session_dir,
                                                &mut state,
                                                sessions,
                                                &secrets,
                                            );
                                            let (code, kind, msg) = err.into_code_and_kind();
                                            return error_response(
                                                code,
                                                kind,
                                                secrets.redact(&msg),
                                            );
                                        }
                                    }
                                }
                                if !drag_roi.is_empty() {
                                    roi_meta = Some(Value::Object(drag_roi));
                                }
                            }
                            let cached_cap = if chunk_idx == 0 {
                                masked_capture.as_ref()
                            } else {
                                None
                            };
                            act_probe_visual_drag_step(
                                from_pt,
                                to_pt,
                                button.as_deref(),
                                steps,
                                duration_ms,
                                active_visual_kind,
                                cached_cap,
                                &mut sessions,
                            )
                            .map(|(step, vp)| ActStepSetup {
                                step,
                                followup_step: None,
                                viewport: Some(vp),
                                synth: None,
                                kind_label: "locate_drag",
                                roi_meta,
                            })
                        }
                        ActStepAction::LocateHover { x, y } => {
                            let mut target_pt = (x, y);
                            let mut roi_meta = None;
                            let default_hint = model_hook::ActVisualHint::default();
                            let hint = action_hint.unwrap_or(&default_hint);
                            if options.roi_zoom
                                && let Some(cap) = masked_capture.as_ref()
                                && should_run_roi_zoom(
                                    cap.width,
                                    cap.height,
                                    hint.bbox,
                                    hint.som_id,
                                    hint.zoom,
                                )
                            {
                                let refine_query =
                                    hint.target_description.as_deref().unwrap_or_else(|| {
                                        if !outcome.summary.is_empty() {
                                            &outcome.summary
                                        } else {
                                            &expanded_goal
                                        }
                                    });
                                match refine_act_visual_with_roi_zoom(
                                    &backend,
                                    req.timeout_ms,
                                    &state.id,
                                    active_visual_kind,
                                    refine_query,
                                    cap,
                                    req.coord_mode.unwrap_or_default(),
                                    (x, y),
                                    hint,
                                    &mut secrets,
                                    &mut model_calls,
                                    &mut total_model_latency_ms,
                                    &mut max_model_latency_ms,
                                    &mut usage_totals,
                                ) {
                                    Ok(refined) => {
                                        target_pt = (refined.x, refined.y);
                                        if refined.refined {
                                            roi_zoom_refinements += 1;
                                        }
                                        roi_meta = Some(refined.meta);
                                    }
                                    Err(HookError::InvalidOutput {
                                        message: reason, ..
                                    }) => {
                                        roi_meta = Some(json!({
                                            "refined": false,
                                            "reason": secrets.redact(&reason),
                                            "stage1": { "x": x, "y": y },
                                        }));
                                    }
                                    Err(err) => {
                                        let _ = detach_and_persist_handles(
                                            &session_dir,
                                            &mut state,
                                            sessions,
                                            &secrets,
                                        );
                                        let (code, kind, msg) = err.into_code_and_kind();
                                        return error_response(code, kind, secrets.redact(&msg));
                                    }
                                }
                            }
                            let cached_cap = if chunk_idx == 0 {
                                masked_capture.as_ref()
                            } else {
                                None
                            };
                            act_probe_visual_hover_step(
                                target_pt,
                                active_visual_kind,
                                cached_cap,
                                &mut sessions,
                            )
                            .map(|(step, vp)| ActStepSetup {
                                step,
                                followup_step: None,
                                viewport: Some(vp),
                                synth: None,
                                kind_label: "locate_hover",
                                roi_meta,
                            })
                        }
                        ActStepAction::LocateScroll {
                            x,
                            y,
                            delta_x,
                            delta_y,
                        } => {
                            let cached_cap = if chunk_idx == 0 {
                                masked_capture.as_ref()
                            } else {
                                None
                            };
                            act_probe_visual_scroll_step(
                                (x, y),
                                delta_x,
                                delta_y,
                                active_visual_kind,
                                cached_cap,
                                &mut sessions,
                            )
                            .map(|(step, vp)| ActStepSetup {
                                step,
                                followup_step: None,
                                viewport: Some(vp),
                                synth: None,
                                kind_label: "locate_scroll",
                                roi_meta: None,
                            })
                        }
                    };

                    let ActStepSetup {
                        step,
                        followup_step,
                        viewport: step_vp,
                        synth: synth_target,
                        kind_label: action_kind_label,
                        roi_meta,
                    } = match step_setup {
                        Ok(setup) => {
                            consecutive_invalid_outputs = 0;
                            setup
                        }
                        Err(HookError::InvalidOutput { message, .. }) => {
                            if chunk_idx == 0 {
                                chunk_recoverable_invalid =
                                    Some((requested_action_label, secrets.redact(&message)));
                                break;
                            }
                            let redacted_msg = secrets.redact(&message);
                            chunk_all_ok = false;
                            chunk_last_err = Some(redacted_msg.clone());
                            chunk_executed_records.push(json!({
                                "index": chunk_idx,
                                "use": requested_action_label,
                                "status": "failed",
                                "error": redacted_msg,
                            }));
                            chunk_stopped_at = Some(chunk_idx);
                            chunk_remaining_skipped = chunk_len.saturating_sub(chunk_idx + 1);
                            chunk_stop_reason = Some("invalid_action");
                            break;
                        }
                        Err(hook_err) => {
                            let _ = detach_and_persist_handles(
                                &session_dir,
                                &mut state,
                                sessions,
                                &secrets,
                            );
                            let (code, kind, msg) = hook_err.into_code_and_kind();
                            return error_response(code, kind, secrets.redact(&msg));
                        }
                    };

                    if let Some(vp) = &step_vp {
                        last_viewport = Some(vp.clone());
                    }

                    let (report, post_snap_kind, post_snap, step_rec) = execute_synthesized_step(
                        &step,
                        next_step_index,
                        step_vp.as_ref(),
                        synth_target.as_ref(),
                        Some(&outcome.audit),
                        effective_registry.as_ref(),
                        &mut state,
                        &mut secrets,
                        &mut sessions,
                    );
                    if let Some(ref kind) = post_snap_kind
                        && visual_session_kind == "session"
                    {
                        visual_session_kind = kind.clone();
                    }
                    let step_preview = maybe_write_preview_frame(
                        &session_dir,
                        &state,
                        &step_rec,
                        &report,
                        post_snap_kind.as_deref(),
                        post_snap.as_ref(),
                        &mut sessions,
                        &secrets,
                    );
                    if step_preview.preview_path.is_some() || step_preview.preview_error.is_some() {
                        last_preview = step_preview;
                    }
                    if let Err(err) = store::append_step(&session_dir, &step_rec, &secrets) {
                        let _ = detach_and_persist_handles(
                            &session_dir,
                            &mut state,
                            sessions,
                            &secrets,
                        );
                        return error_response(
                            ExitCode::Environment,
                            "environment",
                            secrets.redact(&err),
                        );
                    }
                    next_step_index += 1;

                    let mut step_ok = report.status == StepStatus::Passed;
                    let mut step_err = report.error.as_ref().map(|p| secrets.redact(&p.message));
                    let mut step_result = if step_ok {
                        summarize_act_history_result(report.result.as_ref(), &secrets)
                    } else {
                        None
                    };
                    let mut last_step_action = step.action.clone();
                    let mut last_step_env_err = matches!(
                        report.error.as_ref().map(|p| p.kind),
                        Some(ProblemKind::Environment)
                    );
                    let mut latest_post_snap = post_snap;

                    if step_ok && is_verification_act_step(&step.action, Some(&step.args)) {
                        verified_since_last_mutation = true;
                    } else if is_mutating_act_step(&step.action)
                        && !is_verification_act_step(&step.action, Some(&step.args))
                    {
                        verified_since_last_mutation = false;
                        if step_ok {
                            chunk_any_mutated = true;
                        }
                    }

                    if step_ok && let Some(surface_kind) = step_visual_surface_kind(&step.action) {
                        active_visual_surface = Some(surface_kind.to_string());
                    }
                    if !is_non_visual_fast_path_step(&step.action, Some(&step.args)) {
                        chunk_all_non_visual = false;
                    }
                    let redacted_step_raw_args = secrets.redact_json(&step_rec.raw_args);
                    recent_action_sigs.push((
                        step.action.clone(),
                        action_signature_hash(&redacted_step_raw_args),
                    ));
                    if recent_action_sigs.len() > 24 {
                        let excess = recent_action_sigs.len() - 24;
                        recent_action_sigs.drain(..excess);
                    }

                    let mut exec_entry = json!({
                        "iteration": step_num,
                        "step_index": step_rec.index,
                        "action_kind": action_kind_label,
                        "use": step.action,
                        "raw_args": redacted_step_raw_args,
                        "status": step_rec.status,
                        "duration_ms": step_rec.duration_ms,
                        "used_ref": step_rec.used_ref,
                        "synthesized_locator": step_rec.synthesized_locator,
                        "fragile": step_rec.fragile,
                        "summary": outcome.summary,
                        "error": step_err,
                    });
                    if chunk_len > 1 {
                        exec_entry["chunk_index"] = json!(chunk_idx);
                    }
                    if let Some(ref meta) = roi_meta {
                        exec_entry["roi_zoom"] = meta.clone();
                    }
                    executed_steps.push(exec_entry);

                    if step_ok && let Some(next_step) = followup_step {
                        let (f_report, f_snap_kind, f_snap, f_rec) = execute_synthesized_step(
                            &next_step,
                            next_step_index,
                            step_vp.as_ref(),
                            None,
                            None,
                            effective_registry.as_ref(),
                            &mut state,
                            &mut secrets,
                            &mut sessions,
                        );
                        let f_preview = maybe_write_preview_frame(
                            &session_dir,
                            &state,
                            &f_rec,
                            &f_report,
                            f_snap_kind.as_deref(),
                            f_snap.as_ref(),
                            &mut sessions,
                            &secrets,
                        );
                        if f_preview.preview_path.is_some() || f_preview.preview_error.is_some() {
                            last_preview = f_preview;
                        }
                        if let Err(err) = store::append_step(&session_dir, &f_rec, &secrets) {
                            let _ = detach_and_persist_handles(
                                &session_dir,
                                &mut state,
                                sessions,
                                &secrets,
                            );
                            return error_response(
                                ExitCode::Environment,
                                "environment",
                                secrets.redact(&err),
                            );
                        }
                        next_step_index += 1;
                        step_ok = f_report.status == StepStatus::Passed;
                        step_err = f_report.error.as_ref().map(|p| secrets.redact(&p.message));
                        step_result = if step_ok {
                            summarize_act_history_result(f_report.result.as_ref(), &secrets)
                        } else {
                            None
                        };
                        last_step_env_err = matches!(
                            f_report.error.as_ref().map(|p| p.kind),
                            Some(ProblemKind::Environment)
                        );
                        latest_post_snap = f_snap.or(latest_post_snap);
                        if step_ok
                            && is_verification_act_step(&next_step.action, Some(&next_step.args))
                        {
                            verified_since_last_mutation = true;
                        } else if is_mutating_act_step(&next_step.action)
                            && !is_verification_act_step(&next_step.action, Some(&next_step.args))
                        {
                            verified_since_last_mutation = false;
                            if step_ok {
                                chunk_any_mutated = true;
                            }
                        }
                        last_step_action = format!("{} + {}", step.action, next_step.action);
                        let mut f_exec = json!({
                            "iteration": step_num,
                            "step_index": f_rec.index,
                            "action_kind": action_kind_label,
                            "use": next_step.action,
                            "raw_args": secrets.redact_json(&f_rec.raw_args),
                            "status": f_rec.status,
                            "duration_ms": f_rec.duration_ms,
                            "used_ref": f_rec.used_ref,
                            "synthesized_locator": f_rec.synthesized_locator,
                            "fragile": f_rec.fragile,
                            "summary": outcome.summary,
                            "error": step_err,
                        });
                        if chunk_len > 1 {
                            f_exec["chunk_index"] = json!(chunk_idx);
                        }
                        executed_steps.push(f_exec);
                    }

                    chunk_action_names.push(last_step_action.clone());
                    chunk_last_action_label = last_step_action.clone();
                    chunk_last_kind_label = action_kind_label;
                    chunk_last_result = step_result.clone();
                    chunk_last_roi_meta = roi_meta;

                    let mut sub_rec = json!({
                        "index": chunk_idx,
                        "use": last_step_action,
                        "status": if step_ok { "passed" } else { "failed" },
                        "error": step_err,
                    });
                    if let Some(ref res) = step_result {
                        sub_rec["result"] = res.clone();
                    }
                    chunk_executed_records.push(sub_rec);

                    if last_step_env_err {
                        chunk_all_ok = false;
                        chunk_last_err = step_err.clone();
                        if chunk_len > 1 {
                            chunk_stopped_at = Some(chunk_idx);
                            chunk_remaining_skipped = chunk_len.saturating_sub(chunk_idx + 1);
                            chunk_stop_reason = Some("environment_error");
                        }
                        chunk_env_err = Some(step_err.unwrap_or_else(|| {
                            "session step failed with environment error".to_string()
                        }));
                        break;
                    }

                    if !step_ok {
                        chunk_all_ok = false;
                        chunk_last_err = step_err;
                        if chunk_len > 1 {
                            chunk_stopped_at = Some(chunk_idx);
                            chunk_remaining_skipped = chunk_len.saturating_sub(chunk_idx + 1);
                            chunk_stop_reason = Some(
                                if chunk_last_err
                                    .as_deref()
                                    .is_some_and(is_allowed_origins_error)
                                {
                                    "allowed_origins_error"
                                } else {
                                    "step_failed"
                                },
                            );
                        }
                        break;
                    }

                    if chunk_idx + 1 < chunk_len
                        && let Some(stop_reason) = detect_chunk_early_stop(
                            &step.action,
                            chunk_prev_snap.as_ref(),
                            latest_post_snap.as_ref(),
                        )
                    {
                        chunk_stopped_at = Some(chunk_idx);
                        chunk_remaining_skipped = chunk_len.saturating_sub(chunk_idx + 1);
                        chunk_stop_reason = Some(stop_reason);
                        break;
                    }
                    if latest_post_snap.is_some() {
                        chunk_prev_snap = latest_post_snap;
                    }
                }

                if let Some((bad_label, redacted_msg)) = chunk_recoverable_invalid {
                    consecutive_invalid_outputs += 1;
                    if step_num < req.max_steps
                        && consecutive_invalid_outputs <= MAX_CONSECUTIVE_INVALID_OUTPUTS
                    {
                        history.push(json!({
                            "iteration": step_num,
                            "action_kind": "invalid_action",
                            "use": bad_label,
                            "status": "failed",
                            "summary": outcome.summary,
                            "error": format!("{redacted_msg}. Choose one action from `available_actions` with valid arguments."),
                        }));
                        continue;
                    }
                    let _ =
                        detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                    return error_response(ExitCode::Environment, "environment", redacted_msg);
                }

                if chunk_len == 1 {
                    let mut history_entry = json!({
                        "iteration": step_num,
                        "action_kind": chunk_last_kind_label,
                        "use": chunk_last_action_label,
                        "status": if chunk_all_ok { "passed" } else { "failed" },
                        "summary": outcome.summary,
                        "error": chunk_last_err,
                    });
                    if let Some(res) = chunk_last_result
                        && let Some(obj) = history_entry.as_object_mut()
                    {
                        obj.insert("result".to_string(), res);
                    }
                    if let Some(meta) = chunk_last_roi_meta
                        && let Some(obj) = history_entry.as_object_mut()
                    {
                        obj.insert("roi_zoom".to_string(), meta);
                    }
                    if chunk_all_ok {
                        last_failed_sig = None;
                        prev_obs_fp = curr_obs_fp;
                        prev_step_expects_change = chunk_any_mutated;
                    } else {
                        consecutive_unchanged = 0;
                        if let Some(err_msg) = &chunk_last_err {
                            let sig = (chunk_last_action_label.clone(), err_msg.clone());
                            if last_failed_sig.as_ref() == Some(&sig)
                                && let Some(obj) = history_entry.as_object_mut()
                            {
                                obj.insert(
                                    "note".to_string(),
                                    Value::String(
                                        "This action failed again with the same error. Switch strategy (e.g. dismiss an occluding overlay with `Escape` or use `locate_click` on a canvas/grid) instead of repeating it."
                                            .to_string(),
                                    ),
                                );
                            }
                            last_failed_sig = Some(sig);
                        }
                    }
                    if let Some(warning) = detect_act_loop_warning(&recent_action_sigs)
                        && let Some(obj) = history_entry.as_object_mut()
                    {
                        loop_warnings += 1;
                        force_capture_next_turn = true;
                        obj.insert("loop_detected".to_string(), Value::Bool(true));
                        obj.insert("note".to_string(), Value::String(warning));
                    }
                    history.push(history_entry);
                } else {
                    let joined_actions = chunk_action_names.join(" + ");
                    let mut history_entry = json!({
                        "iteration": step_num,
                        "action_kind": "chunk",
                        "use": joined_actions,
                        "status": if chunk_all_ok { "passed" } else { "failed" },
                        "summary": outcome.summary,
                        "chunk_size": chunk_len,
                        "chunk_executed": chunk_executed_records,
                        "error": chunk_last_err,
                    });
                    if let Some(stop_idx) = chunk_stopped_at
                        && let Some(obj) = history_entry.as_object_mut()
                    {
                        obj.insert("chunk_stopped_at".to_string(), json!(stop_idx));
                        obj.insert(
                            "chunk_remaining_skipped".to_string(),
                            json!(chunk_remaining_skipped),
                        );
                        if let Some(stop_reason) = chunk_stop_reason {
                            obj.insert("chunk_stop_reason".to_string(), json!(stop_reason));
                            obj.insert(
                                "note".to_string(),
                                Value::String(format!(
                                    "Action chunk early-stopped at index {stop_idx} ({stop_reason}); {chunk_remaining_skipped} remaining action(s) were skipped. Inspect the current state and re-plan."
                                )),
                            );
                        }
                    }
                    if chunk_all_ok {
                        last_failed_sig = None;
                        prev_obs_fp = curr_obs_fp;
                        prev_step_expects_change = chunk_any_mutated;
                    } else {
                        consecutive_unchanged = 0;
                    }
                    if let Some(warning) = detect_act_loop_warning(&recent_action_sigs)
                        && let Some(obj) = history_entry.as_object_mut()
                    {
                        loop_warnings += 1;
                        force_capture_next_turn = true;
                        obj.insert("loop_detected".to_string(), Value::Bool(true));
                        obj.entry("note".to_string())
                            .or_insert_with(|| Value::String(warning));
                    }
                    history.push(history_entry);
                }

                if chunk_all_ok && chunk_all_non_visual && !force_capture_next_turn {
                    consecutive_non_visual_turns = consecutive_non_visual_turns.saturating_add(1);
                } else {
                    consecutive_non_visual_turns = 0;
                    consecutive_visual_skips = 0;
                    force_capture_next_turn = true;
                }

                if let Some(env_msg) = chunk_env_err {
                    let _ =
                        detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                    return error_response(ExitCode::Environment, "environment", env_msg);
                }
            }
        }
    }

    if final_status == "max_steps_exceeded" && final_reason.is_none() {
        final_reason = Some(format!(
            "reached `--max-steps` limit ({}) without completing goal",
            req.max_steps
        ));
    }

    let mut local_only_reasons: Vec<String> = Vec::new();
    if let Some(reason) = sessions.local_only_reason() {
        local_only_reasons.push(reason);
    }
    if !capture_mask_policy.mask_inputs {
        local_only_reasons.push("unmasked sandbox capture enabled (--allow-unmasked)".to_string());
    }
    let local_only_reason = if local_only_reasons.is_empty() {
        None
    } else {
        Some(local_only_reasons.join("; "))
    };
    let detached = sessions.detach_all();
    state.handles = detached.handles;
    state.last_active_ms = store::now_ms();

    let Some(mut diag_audit) = last_audit else {
        let _ = store::save_state(&session_dir, &state, &secrets);
        return error_response(
            ExitCode::Environment,
            "environment",
            "model `model/act_step` did not produce an outcome",
        );
    };
    diag_audit.latency_ms = total_model_latency_ms;
    if let Some(summed_usage) = usage_totals.to_value() {
        diag_audit.usage = Some(summed_usage);
    }

    let act_passed = final_status == "done";
    let act_duration_ms = store::now_ms().saturating_sub(act_started_ms);
    let mut raw_args = json!({
        "goal": secrets.redact(&req.goal),
        "max_steps": req.max_steps,
    });
    if req.screenshot {
        raw_args["screenshot"] = json!(true);
    }
    if effective_hybrid {
        raw_args["hybrid"] = json!(true);
    }
    if !expanded_constraints.is_empty() {
        raw_args["constraints"] = json!(expanded_constraints);
    }
    if options.verify_before_done {
        raw_args["verify_before_done"] = json!(true);
    }
    if !capture_mask_policy.mask_inputs {
        raw_args["allow_unmasked"] = json!(true);
    }
    if options.roi_zoom {
        raw_args["roi_zoom"] = json!(true);
    }

    let mut diag_result = json!({
        "status": final_status,
        "summary": final_summary,
        "reason": final_reason,
        "steps_taken": executed_steps.len(),
        "max_steps": req.max_steps,
        "executed_steps": executed_steps,
        "verification_gate_triggered": verification_gate_triggered,
        "model": diag_audit.model,
        "model_calls": model_calls,
        "latency_ms": total_model_latency_ms,
        "max_model_latency_ms": max_model_latency_ms,
        "confidence": diag_audit.confidence,
        "trace_id": diag_audit.trace_id,
    });
    if effective_hybrid {
        diag_result["hybrid"] = json!(true);
    }
    if max_compacted_steps_count > 0 {
        diag_result["compacted_steps_count"] = json!(max_compacted_steps_count);
    }
    if !capture_mask_policy.mask_inputs {
        diag_result["capture_policy"] = json!({
            "mask_inputs": false,
            "allow_unmasked": true,
        });
    }
    if options.roi_zoom {
        diag_result["roi_zoom_refinements"] = json!(roi_zoom_refinements);
    }
    if loop_warnings > 0 {
        diag_result["loop_warnings"] = json!(loop_warnings);
    }
    if visual_fast_path_skips > 0 {
        diag_result["visual_fast_path_skips"] = json!(visual_fast_path_skips);
    }
    let diag_record = build_model_diagnostic_record(
        ModelDiagnosticSpec {
            index: next_step_index,
            action: STEP_ACTION_ACT,
            raw_args,
            status: if act_passed { "passed" } else { "failed" },
            error: if act_passed {
                None
            } else {
                final_reason.clone()
            },
            used_ref: None,
            synthesized_locator: None,
            fragile: false,
            observed_viewport: last_viewport.clone(),
            started_at_ms: act_started_ms,
            duration_ms: act_duration_ms,
            result: diag_result,
        },
        &diag_audit,
    );

    if let Err(err) = store::append_step(&session_dir, &diag_record, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }
    if let Err(err) = store::save_state(&session_dir, &state, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }

    let ok = act_passed && detached.errors.is_empty();
    let exit_code = if !detached.errors.is_empty() && act_passed {
        ExitCode::Environment
    } else if act_passed {
        ExitCode::Success
    } else {
        ExitCode::TestFailure
    };

    let mut payload = json!({
        "ok": ok,
        "session_id": state.id,
        "session_kind": final_session_kind,
        "status": final_status,
        "summary": final_summary,
        "reason": final_reason,
        "steps_taken": executed_steps.len(),
        "max_steps": req.max_steps,
        "executed_steps": executed_steps,
        "verification_gate_triggered": verification_gate_triggered,
        "model": diag_audit.model,
        "model_calls": model_calls,
        "latency_ms": total_model_latency_ms,
        "max_model_latency_ms": max_model_latency_ms,
        "usage": diag_audit.usage,
        "confidence": diag_audit.confidence,
        "trace_id": diag_audit.trace_id,
    });
    if effective_hybrid {
        payload["hybrid"] = json!(true);
    }
    if !expanded_constraints.is_empty() {
        payload["constraints"] = json!(expanded_constraints);
    }
    if max_compacted_steps_count > 0 {
        payload["compacted_steps_count"] = json!(max_compacted_steps_count);
    }
    if !capture_mask_policy.mask_inputs {
        payload["allow_unmasked"] = json!(true);
        payload["capture_policy"] = json!({
            "mask_inputs": false,
            "allow_unmasked": true,
        });
    }
    if options.roi_zoom {
        payload["roi_zoom"] = json!(true);
        payload["roi_zoom_refinements"] = json!(roi_zoom_refinements);
    }
    if loop_warnings > 0 {
        payload["loop_warnings"] = json!(loop_warnings);
    }
    if visual_fast_path_skips > 0 {
        payload["visual_fast_path_skips"] = json!(visual_fast_path_skips);
    }
    if req.screenshot {
        payload["screenshot"] = json!(true);
        if let Some(vp) = &last_viewport {
            payload["viewport"] = vp.clone();
        }
    }
    if !detached.errors.is_empty() {
        payload["detach_errors"] = json!(detached.errors);
    }
    if let Some(reason) = local_only_reason {
        payload["local_only"] = json!(true);
        payload["local_only_reason"] = json!(reason);
    }
    last_preview.apply_to_payload(&mut payload);
    payload["paused_for_human"] = json!(state.paused_for_human);

    let mut text = format!(
        "act: {final_status} (steps: {}/{}, model: {}, latency_ms: {total_model_latency_ms})\n",
        executed_steps.len(),
        req.max_steps,
        diag_audit.model
    );
    if !final_summary.is_empty() {
        text.push_str(&format!("summary: {final_summary}\n"));
    }
    if let Some(reason) = &final_reason {
        text.push_str(&format!("reason: {reason}\n"));
    }

    SessionResponse {
        exit_code,
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: Some(secrets.redact(&text)),
    }
}

/// Returns `true` when an `act` step action is expected to mutate UI state
/// (as opposed to read-only inspection, waiting, or screenshot capture).
fn is_mutating_act_step(action: &str) -> bool {
    let trimmed = action.trim();
    if trimmed.is_empty() {
        return false;
    }
    !trimmed.ends_with(".read")
        && !trimmed.ends_with(".read_clipboard")
        && !trimmed.ends_with(".wait")
        && !trimmed.ends_with(".screenshot")
        && !trimmed.ends_with(".save_state")
        && !trimmed.ends_with(".get")
}

const MAX_ACT_HISTORY_RESULT_DEPTH: usize = 3;
const MAX_ACT_HISTORY_RESULT_ITEMS: usize = 12;
const MAX_ACT_HISTORY_RESULT_STR_CHARS: usize = 512;
const MAX_ACT_HISTORY_RESULT_TOTAL_CHARS: usize = 1024;

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn bound_act_history_value(val: &Value, depth: usize) -> Value {
    match val {
        Value::String(s) => Value::String(truncate_chars(s, MAX_ACT_HISTORY_RESULT_STR_CHARS)),
        Value::Array(items) => {
            if depth >= MAX_ACT_HISTORY_RESULT_DEPTH {
                return json!({ "truncated": true, "length": items.len() });
            }
            let mut out: Vec<Value> = items
                .iter()
                .take(MAX_ACT_HISTORY_RESULT_ITEMS)
                .map(|item| bound_act_history_value(item, depth + 1))
                .collect();
            if items.len() > MAX_ACT_HISTORY_RESULT_ITEMS {
                out.push(Value::String(format!(
                    "... (+{} more)",
                    items.len() - MAX_ACT_HISTORY_RESULT_ITEMS
                )));
            }
            Value::Array(out)
        }
        Value::Object(map) => {
            if depth >= MAX_ACT_HISTORY_RESULT_DEPTH {
                return json!({ "truncated": true, "keys": map.len() });
            }
            let mut out = Map::new();
            for (k, v) in map.iter().take(MAX_ACT_HISTORY_RESULT_ITEMS) {
                out.insert(k.clone(), bound_act_history_value(v, depth + 1));
            }
            if map.len() > MAX_ACT_HISTORY_RESULT_ITEMS {
                out.insert(
                    "_truncated_keys".to_string(),
                    Value::from(map.len() - MAX_ACT_HISTORY_RESULT_ITEMS),
                );
            }
            Value::Object(out)
        }
        _ => val.clone(),
    }
}

/// Redacts and bounds a passed step's JSON `result` for `da session act` `history`.
///
/// Omits `None`, `null`, and empty `{}` results so mutating actions that produce no
/// payload do not bloat prompt history, and always redacts registered secrets before
/// applying character or structural truncation.
fn summarize_act_history_result(result: Option<&Value>, secrets: &Secrets) -> Option<Value> {
    let raw = result?;
    if raw.is_null() || raw.as_object().is_some_and(Map::is_empty) {
        return None;
    }
    let redacted = secrets.redact_json(raw);
    let bounded = bound_act_history_value(&redacted, 0);
    let serialized = serde_json::to_string(&bounded).unwrap_or_default();
    if serialized.chars().count() <= MAX_ACT_HISTORY_RESULT_TOTAL_CHARS {
        Some(bounded)
    } else {
        Some(json!({
            "truncated": true,
            "preview": truncate_chars(&serialized, MAX_ACT_HISTORY_RESULT_TOTAL_CHARS),
        }))
    }
}

#[derive(Debug, Default)]
struct ActUsageAccumulator {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    cached_tokens: u64,
    cache_creation_tokens: u64,
    reasoning_tokens: u64,
    has_prompt: bool,
    has_completion: bool,
    has_total: bool,
    has_cached: bool,
    has_cache_creation: bool,
    has_reasoning: bool,
    any_present: bool,
}

impl ActUsageAccumulator {
    fn add(&mut self, usage: &Value) {
        let Some(obj) = usage.as_object() else {
            return;
        };
        let read_u64 = |keys: &[&str]| -> Option<u64> {
            for key in keys {
                if let Some(v) = obj.get(*key).and_then(Value::as_u64) {
                    return Some(v);
                }
            }
            None
        };
        let prompt = read_u64(&["prompt_tokens", "input_tokens"]);
        let completion = read_u64(&["completion_tokens", "output_tokens"]);
        let total = read_u64(&["total_tokens"]).or_else(|| {
            if prompt.is_some() || completion.is_some() {
                Some(prompt.unwrap_or(0).saturating_add(completion.unwrap_or(0)))
            } else {
                None
            }
        });
        let cached = read_u64(&["cached_tokens", "cache_read_tokens"]).or_else(|| {
            obj.get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
        });
        let cache_creation = read_u64(&["cache_creation_tokens", "cache_creation_input_tokens"])
            .or_else(|| {
                obj.get("prompt_tokens_details")
                    .and_then(|d| d.get("cache_creation_tokens"))
                    .and_then(Value::as_u64)
            });
        let reasoning = read_u64(&["reasoning_tokens"]).or_else(|| {
            obj.get("completion_tokens_details")
                .and_then(|d| d.get("reasoning_tokens"))
                .and_then(Value::as_u64)
        });
        if let Some(v) = prompt {
            self.prompt_tokens = self.prompt_tokens.saturating_add(v);
            self.has_prompt = true;
            self.any_present = true;
        }
        if let Some(v) = completion {
            self.completion_tokens = self.completion_tokens.saturating_add(v);
            self.has_completion = true;
            self.any_present = true;
        }
        if let Some(v) = total {
            self.total_tokens = self.total_tokens.saturating_add(v);
            self.has_total = true;
            self.any_present = true;
        }
        if let Some(v) = cached {
            self.cached_tokens = self.cached_tokens.saturating_add(v);
            self.has_cached = true;
            self.any_present = true;
        }
        if let Some(v) = cache_creation {
            self.cache_creation_tokens = self.cache_creation_tokens.saturating_add(v);
            self.has_cache_creation = true;
            self.any_present = true;
        }
        if let Some(v) = reasoning {
            self.reasoning_tokens = self.reasoning_tokens.saturating_add(v);
            self.has_reasoning = true;
            self.any_present = true;
        }
    }

    fn to_value(&self) -> Option<Value> {
        if !self.any_present {
            return None;
        }
        let mut map = Map::new();
        if self.has_prompt {
            map.insert("prompt_tokens".to_string(), json!(self.prompt_tokens));
        }
        if self.has_completion {
            map.insert(
                "completion_tokens".to_string(),
                json!(self.completion_tokens),
            );
        }
        if self.has_total {
            map.insert("total_tokens".to_string(), json!(self.total_tokens));
        }
        if self.has_cached {
            map.insert("cached_tokens".to_string(), json!(self.cached_tokens));
        }
        if self.has_cache_creation {
            map.insert(
                "cache_creation_tokens".to_string(),
                json!(self.cache_creation_tokens),
            );
        }
        if self.has_reasoning {
            map.insert("reasoning_tokens".to_string(), json!(self.reasoning_tokens));
        }
        Some(Value::Object(map))
    }
}

/// Computes a deterministic 64-bit FNV-1a fingerprint over redacted snapshot
/// JSON and optional masked PNG bytes so `wait-for` skips redundant VLM calls
/// while the page state is unchanged.
fn state_fingerprint(snapshot: Option<&Value>, capture: Option<&MaskedViewportCapture>) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut hash = FNV_OFFSET;
    let mut absorb = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    };
    if let Some(snap) = snapshot {
        absorb(b"S:");
        if let Ok(bytes) = serde_json::to_vec(snap) {
            absorb(&bytes);
        }
    }
    if let Some(cap) = capture {
        absorb(b"I:");
        absorb(&cap.width.to_le_bytes());
        absorb(&cap.height.to_le_bytes());
        absorb(&cap.png);
    }
    hash
}

#[allow(clippy::too_many_lines)]
fn handle_wait_for(req: WaitForRequest, registry: &Registry) -> SessionResponse {
    if req.assertion.trim().is_empty() {
        return error_response(ExitCode::Usage, "usage", "`--assertion` must not be empty");
    }
    if req.timeout_ms == 0 || req.timeout_ms > MAX_WAIT_FOR_TIMEOUT_MS {
        return error_response(
            ExitCode::Usage,
            "usage",
            format!("`--timeout-ms` must be between 1 and {MAX_WAIT_FOR_TIMEOUT_MS}"),
        );
    }
    if req.interval_ms < MIN_WAIT_FOR_INTERVAL_MS {
        return error_response(
            ExitCode::Usage,
            "usage",
            format!("`--interval-ms` must be at least {MIN_WAIT_FOR_INTERVAL_MS}"),
        );
    }
    if req.call_timeout_ms == 0 {
        return error_response(
            ExitCode::Usage,
            "usage",
            "`--call-timeout-ms` must be at least 1",
        );
    }

    let (session_dir, _lock, mut state) = match acquire_existing(&req.sessions_dir, &req.id) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };

    state
        .env_names
        .extend(case::env_references(&Value::String(req.assertion.clone())));
    if let Some(ev) = &req.evidence {
        state.env_names.extend(case::env_references(ev));
    }

    let mut secrets = store::secrets_from_env_names(&state.env_names);
    if sync_pause_from_disk(&session_dir, &mut state, &secrets) {
        return paused_rejection_response(&state, &secrets);
    }
    let backend = match resolve_model_backend(
        req.hook_override.as_ref(),
        req.model_override.as_ref(),
        req.reasoning_effort_override.as_deref(),
        &mut state,
        &mut secrets,
    ) {
        Ok(backend) => backend,
        Err(resp) => return *resp,
    };
    let expanded_assertion = match case::expand_env(&req.assertion, &mut secrets) {
        Ok(a) => a,
        Err(msg) => {
            return error_response(
                ExitCode::InvalidCase,
                "invalid_input",
                secrets.redact(&format!("`--assertion`: {msg}")),
            );
        }
    };
    if req.screenshot && state.handles.is_empty() {
        return error_response(
            ExitCode::Environment,
            "environment",
            "no active visual session; run `browser.open`, `desktop.launch`, or `android.launch` before calling `wait-for` with `--screenshot`",
        );
    }

    let existing_steps = match store::load_steps(&session_dir) {
        Ok(steps) => steps,
        Err(message) => {
            return error_response(
                ExitCode::Environment,
                "environment",
                secrets.redact(&message),
            );
        }
    };
    let resolved_evidence = match resolve_session_evidence(
        req.evidence.as_ref(),
        "--evidence",
        &existing_steps,
        &state,
        &mut secrets,
    ) {
        Ok(ev) => ev,
        Err(resp) => return *resp,
    };

    let effective_registry = match resolve_target_session_registry(&state.plugins, registry) {
        Ok(reg) => reg,
        Err((code, kind, message)) => return error_response(code, kind, secrets.redact(&message)),
    };
    let mut sessions =
        match reattach_sessions(&state, &req.base_directory, effective_registry.as_ref()) {
            Ok(s) => s,
            Err(message) => {
                return error_response(
                    ExitCode::Environment,
                    "environment",
                    secrets.redact(&message),
                );
            }
        };

    let started_at_ms = store::now_ms();
    let started_instant = std::time::Instant::now();
    let deadline = started_instant + std::time::Duration::from_millis(req.timeout_ms);
    let mut session_kind = state
        .handles
        .keys()
        .next()
        .cloned()
        .unwrap_or_else(|| "session".to_string());
    let mut last_fingerprint: Option<u64> = None;
    let mut checks: usize = 0;
    let mut skipped_unchanged: usize = 0;
    let mut passed = false;
    let mut rationale = format!("assertion did not become true within {} ms", req.timeout_ms);
    let mut total_latency_ms: u64 = 0;
    let mut last_audit: Option<ModelAudit> = None;
    let mut merged_usage: Option<Value> = None;
    let mut last_viewport: Option<Value> = None;

    loop {
        if sync_pause_from_disk(&session_dir, &mut state, &secrets) {
            let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
            return paused_rejection_response(&state, &secrets);
        }
        let snapshot = match sessions.collect_snapshot(None, None, None) {
            Ok(Some((kind, snap))) => {
                session_kind = kind;
                Some(secrets.redact_json(&snap))
            }
            Err(message) if is_allowed_origins_error(&message) => {
                let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                return error_response(
                    ExitCode::Environment,
                    "environment",
                    secrets.redact(&message),
                );
            }
            Ok(None) | Err(_) => None,
        };
        let masked_capture = if req.screenshot {
            match sessions.collect_masked_viewport_capture() {
                Ok(Some((cap_kind, cap))) => {
                    if session_kind == "session" {
                        session_kind = cap_kind;
                    }
                    last_viewport = Some(json!({ "width": cap.width, "height": cap.height }));
                    Some(cap)
                }
                Ok(None) => {
                    let _ =
                        detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                    return error_response(
                        ExitCode::Environment,
                        "environment",
                        "active session has no visual surface for `--screenshot`",
                    );
                }
                Err(message) => {
                    let _ =
                        detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                    return error_response(
                        ExitCode::Environment,
                        "environment",
                        secrets.redact(&message),
                    );
                }
            }
        } else {
            None
        };

        let fp = state_fingerprint(snapshot.as_ref(), masked_capture.as_ref());
        let state_changed = last_fingerprint != Some(fp);
        if state_changed {
            last_fingerprint = Some(fp);
            checks += 1;
            if checks > 1 {
                invalidate_frozen_context(&session_dir, &mut state);
            }
            let remaining_ms = deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_millis() as u64;
            let call_budget = req.call_timeout_ms.min(remaining_ms.max(1_000));
            let outcome = match invoke_judge(
                &backend,
                call_budget,
                JudgeParams {
                    session_id: &state.id,
                    session_kind: &session_kind,
                    rubric: &expanded_assertion,
                    snapshot: snapshot.as_ref(),
                    evidence: resolved_evidence.as_ref(),
                    masked_capture: masked_capture.as_ref(),
                },
                &mut secrets,
            ) {
                Ok(outcome) => outcome,
                Err(hook_err) => {
                    let _ =
                        detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                    let (code, kind, msg) = hook_err.into_code_and_kind();
                    return error_response(code, kind, secrets.redact(&msg));
                }
            };
            total_latency_ms = total_latency_ms.saturating_add(outcome.audit.latency_ms);
            merged_usage = merge_usage(merged_usage, outcome.audit.usage.as_ref());
            rationale = outcome.rationale;
            passed = outcome.passed;
            last_audit = Some(outcome.audit);
            if passed {
                break;
            }
        } else {
            skipped_unchanged += 1;
        }

        let now = std::time::Instant::now();
        if now >= deadline {
            break;
        }
        let sleep_ms = req
            .interval_ms
            .min(deadline.saturating_duration_since(now).as_millis() as u64);
        let mut slept = 0_u64;
        while slept < sleep_ms {
            let chunk = (sleep_ms - slept).min(100);
            std::thread::sleep(std::time::Duration::from_millis(chunk));
            slept += chunk;
            if sync_pause_from_disk(&session_dir, &mut state, &secrets) {
                let _ = detach_and_persist_handles(&session_dir, &mut state, sessions, &secrets);
                return paused_rejection_response(&state, &secrets);
            }
        }
    }

    let local_only_reason = sessions.local_only_reason();
    let detached = sessions.detach_all();
    state.handles = detached.handles;
    state.last_active_ms = store::now_ms();

    let elapsed_ms = store::now_ms().saturating_sub(started_at_ms);
    let summary_audit = ModelAudit {
        model: last_audit
            .as_ref()
            .map(|a| a.model.clone())
            .unwrap_or_else(|| "unknown".to_string()),
        confidence: last_audit.as_ref().and_then(|a| a.confidence),
        latency_ms: total_latency_ms,
        usage: merged_usage.clone(),
        trace_id: last_audit.and_then(|a| a.trace_id),
    };
    let diag_result = json!({
        "passed": passed,
        "rationale": rationale,
        "checks": checks,
        "skipped_unchanged": skipped_unchanged,
        "elapsed_ms": elapsed_ms,
        "confidence": summary_audit.confidence,
        "model": summary_audit.model,
        "latency_ms": summary_audit.latency_ms,
        "usage": summary_audit.usage,
        "trace_id": summary_audit.trace_id,
    });
    let mut raw_args = Map::new();
    raw_args.insert(
        "assertion".to_string(),
        Value::String(secrets.redact(&req.assertion)),
    );
    raw_args.insert("timeout_ms".to_string(), json!(req.timeout_ms));
    raw_args.insert("interval_ms".to_string(), json!(req.interval_ms));
    if req.screenshot {
        raw_args.insert("screenshot".to_string(), Value::Bool(true));
    }
    let diag_record = build_model_diagnostic_record(
        ModelDiagnosticSpec {
            index: existing_steps.len() + 1,
            action: STEP_ACTION_WAIT_FOR,
            raw_args: Value::Object(raw_args),
            status: if passed { "passed" } else { "failed" },
            error: if passed {
                None
            } else {
                Some(rationale.clone())
            },
            used_ref: None,
            synthesized_locator: None,
            fragile: false,
            observed_viewport: last_viewport.clone(),
            started_at_ms,
            duration_ms: elapsed_ms,
            result: diag_result,
        },
        &summary_audit,
    );

    if let Err(err) = store::append_step(&session_dir, &diag_record, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }
    if let Err(err) = store::save_state(&session_dir, &state, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }

    let ok = passed && detached.errors.is_empty();
    let exit_code = if !detached.errors.is_empty() && passed {
        ExitCode::Environment
    } else if passed {
        ExitCode::Success
    } else {
        ExitCode::Timeout
    };
    let mut payload = json!({
        "ok": ok,
        "session_id": state.id,
        "session_kind": session_kind,
        "passed": passed,
        "rationale": rationale,
        "checks": checks,
        "skipped_unchanged": skipped_unchanged,
        "elapsed_ms": elapsed_ms,
        "confidence": summary_audit.confidence,
        "model": summary_audit.model,
        "latency_ms": summary_audit.latency_ms,
        "usage": summary_audit.usage,
        "trace_id": summary_audit.trace_id,
    });
    if let Some(vp) = last_viewport {
        payload["screenshot"] = json!(true);
        payload["viewport"] = vp;
    }
    if !detached.errors.is_empty() {
        payload["detach_errors"] = json!(detached.errors);
    }
    if let Some(reason) = local_only_reason {
        payload["local_only"] = json!(true);
        payload["local_only_reason"] = json!(reason);
    }
    let text = format!(
        "wait-for: {} (checks: {}, skipped_unchanged: {}, elapsed_ms: {})\nrationale: {}\n",
        if passed { "passed" } else { "timed_out" },
        checks,
        skipped_unchanged,
        elapsed_ms,
        rationale
    );
    SessionResponse {
        exit_code,
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: Some(secrets.redact(&text)),
    }
}

fn handle_freeze_context(
    sessions_dir: &Path,
    id: &str,
    base_directory: &Path,
    screenshot: bool,
    registry: &Registry,
) -> SessionResponse {
    let (session_dir, _lock, mut state) = match acquire_existing(sessions_dir, id) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    let secrets = store::secrets_from_env_names(&state.env_names);
    if sync_pause_from_disk(&session_dir, &mut state, &secrets) {
        return paused_rejection_response(&state, &secrets);
    }
    if state.handles.is_empty() {
        return error_response(
            ExitCode::Environment,
            "environment",
            "no active session resource to freeze; run a step such as `browser.open` first",
        );
    }
    // Always capture fresh live state when freezing.
    invalidate_frozen_context(&session_dir, &mut state);

    let visual = match capture_snapshot_and_screenshot(
        &session_dir,
        &mut state,
        base_directory,
        registry,
        screenshot,
        "freeze-context",
        &secrets,
    ) {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let frozen_at_ms = store::now_ms();
    let frozen = FrozenContext {
        session_kind: visual.session_kind.clone(),
        frozen_at_ms,
        snapshot: visual.snapshot.clone(),
        screenshot_width: visual.masked_capture.as_ref().map(|c| c.width),
        screenshot_height: visual.masked_capture.as_ref().map(|c| c.height),
        local_only_reason: visual.local_only_reason.clone(),
    };
    if let Err(err) = store::save_frozen_context(
        &session_dir,
        &frozen,
        visual.masked_capture.as_ref(),
        &secrets,
    ) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }
    state.context_frozen = true;
    state.last_active_ms = frozen_at_ms;
    if let Err(err) = store::save_state(&session_dir, &state, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }

    let ok = visual.detach_errors.is_empty();
    let mut payload = json!({
        "ok": ok,
        "session_id": state.id,
        "session_kind": visual.session_kind,
        "frozen": true,
        "frozen_at_ms": frozen_at_ms,
        "has_snapshot": visual.snapshot.is_some(),
        "has_screenshot": visual.masked_capture.is_some(),
    });
    if let Some(cap) = &visual.masked_capture {
        payload["viewport"] = json!({ "width": cap.width, "height": cap.height });
    }
    if !visual.detach_errors.is_empty() {
        payload["detach_errors"] = json!(visual.detach_errors);
    }
    if let Some(reason) = visual.local_only_reason {
        payload["local_only"] = json!(true);
        payload["local_only_reason"] = json!(reason);
    }
    SessionResponse {
        exit_code: if ok {
            ExitCode::Success
        } else {
            ExitCode::Environment
        },
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: None,
    }
}

fn handle_unfreeze_context(sessions_dir: &Path, id: &str) -> SessionResponse {
    let (session_dir, _lock, mut state) = match acquire_existing(sessions_dir, id) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    let secrets = store::secrets_from_env_names(&state.env_names);
    let was_frozen = state.context_frozen;
    store::clear_frozen_context(&session_dir);
    state.context_frozen = false;
    state.last_active_ms = store::now_ms();
    if let Err(err) = store::save_state(&session_dir, &state, &secrets) {
        return error_response(ExitCode::Environment, "environment", secrets.redact(&err));
    }
    let payload = json!({
        "ok": true,
        "session_id": state.id,
        "frozen": false,
        "was_frozen": was_frozen,
    });
    SessionResponse {
        exit_code: ExitCode::Success,
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: None,
    }
}

fn handle_export(
    sessions_dir: &Path,
    id: &str,
    options: &ExportOptions,
    out_path: Option<&Path>,
) -> SessionResponse {
    let (session_dir, _lock, state) = match acquire_existing(sessions_dir, id) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    let records = match store::load_steps(&session_dir) {
        Ok(records) => records,
        Err(message) => return error_response(ExitCode::Environment, "environment", message),
    };
    let result = match export::export_session_with_vars(
        &state.id,
        &state.observe,
        &state.vars,
        &records,
        options,
    ) {
        Ok(result) => result,
        Err(message) => return error_response(ExitCode::InvalidCase, "invalid_input", message),
    };

    if let Some(path) = out_path {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(error) = fs::create_dir_all(parent)
        {
            return error_response(
                ExitCode::Environment,
                "environment",
                format!(
                    "could not create output directory `{}`: {error}",
                    paths::display(parent)
                ),
            );
        }
        if let Err(error) = fs::write(path, &result.yaml) {
            return error_response(
                ExitCode::Environment,
                "environment",
                format!(
                    "could not write exported case `{}`: {error}",
                    paths::display(path)
                ),
            );
        }
    }

    let mut payload = json!({
        "ok": true,
        "session_id": state.id,
        "case_name": result.case_name,
        "exported_steps": result.exported_steps,
        "skipped_steps": result.skipped_steps,
        "fragile": result.fragile,
        "yaml": result.yaml,
    });
    if let Some(path) = out_path {
        payload["path"] = Value::String(paths::display(path));
    }

    SessionResponse {
        exit_code: ExitCode::Success,
        payload,
        raw_yaml: Some(result.yaml),
        raw_text: None,
    }
}

fn handle_stop(sessions_dir: &Path, id: &str, registry: &Registry) -> SessionResponse {
    if let Err(message) = store::validate_session_id(id) {
        return error_response(ExitCode::Usage, "usage", message);
    }
    let session_dir = sessions_dir.join(id);
    if !session_dir.exists() {
        return error_response(
            ExitCode::Environment,
            "environment",
            format!("session `{id}` does not exist or has already stopped"),
        );
    }
    let lock = match SessionLock::try_acquire(&session_dir, id) {
        Ok(lock) => lock,
        Err(LockError::Busy(message)) | Err(LockError::Io(message)) => {
            return error_response(ExitCode::Environment, "environment", message);
        }
    };
    let (state, load_error) = if session_dir.join(store::STATE_FILE).exists() {
        match store::load_state(&session_dir) {
            Ok(state) => (Some(state), None),
            Err(err) => (None, Some(err)),
        }
    } else {
        (None, None)
    };
    let secrets = state
        .as_ref()
        .map(|s| store::secrets_from_env_names(&s.env_names))
        .unwrap_or_default();
    let mut errors =
        store::close_and_remove_session(&session_dir, state.as_ref(), lock, registry, &secrets);
    if let Some(err) = load_error {
        errors.insert(0, secrets.redact(&err));
    }

    let ok = errors.is_empty();
    let payload = json!({
        "ok": ok,
        "session_id": id,
        "errors": errors,
    });
    SessionResponse {
        exit_code: if ok {
            ExitCode::Success
        } else {
            ExitCode::Environment
        },
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: None,
    }
}

fn handle_list(
    sessions_dir: &Path,
    idle_override_ms: Option<u64>,
    registry: &Registry,
) -> SessionResponse {
    let empty_secrets = Secrets::new();
    match store::list_and_reap(sessions_dir, idle_override_ms, registry, &empty_secrets) {
        Ok(report) => SessionResponse {
            exit_code: if report.errors.is_empty() {
                ExitCode::Success
            } else {
                ExitCode::Environment
            },
            payload: json!({
                "ok": report.errors.is_empty(),
                "sessions": report.sessions,
                "reaped": report.reaped,
                "errors": report.errors,
            }),
            raw_yaml: None,
            raw_text: None,
        },
        Err(message) => error_response(ExitCode::Environment, "environment", message),
    }
}

pub(crate) fn parse_step_input(input: StepInput, registry: &Registry) -> Result<Step, String> {
    match input {
        StepInput::Text(text) => case::parse_single_step(&text),
        StepInput::Flags {
            action,
            with_raw,
            args,
            save,
        } => build_step_from_flags(registry, &action, with_raw.as_deref(), &args, &save),
    }
}

fn build_step_from_flags(
    registry: &Registry,
    action: &str,
    with_raw: Option<&str>,
    pairs: &[(String, String)],
    saves: &[(String, String)],
) -> Result<Step, String> {
    let mut map = match with_raw {
        Some(text) => {
            let parsed = case::parse_json_value(text)
                .map_err(|error| format!("could not parse `--with`: {error}"))?;
            match parsed {
                Value::Object(entries) => entries,
                _ => return Err("`--with` must be a mapping of step arguments".to_string()),
            }
        }
        None => Map::new(),
    };

    let properties = registry
        .get(action)
        .and_then(|def| def.args_schema.get("properties"))
        .and_then(Value::as_object);

    for (key, raw_value) in pairs {
        let segments: Vec<&str> = key.split('.').collect();
        if segments.iter().any(|s| s.is_empty()) {
            return Err(format!("invalid argument path `{key}`"));
        }
        let coerced = if segments.len() == 1 {
            coerce_arg_value(properties.and_then(|p| p.get(segments[0])), raw_value)?
        } else {
            coerce_arg_value(None, raw_value)?
        };
        insert_nested(&mut map, &segments, coerced)?;
    }

    let mut save_items = Vec::with_capacity(saves.len());
    for (name, path) in saves {
        if name.trim().is_empty() {
            return Err("`--save` variable name must not be empty".to_string());
        }
        // Validate JSONPath syntax with jsonpath-rust via case::parse_single_step?
        // Construct minimal YAML or validate directly by letting parse_single_step check save:
        save_items.push(SavedValue {
            name: name.clone(),
            path: path.clone(),
        });
    }

    let step_obj = {
        let mut outer = Map::new();
        outer.insert(action.to_string(), Value::Object(map));
        if !save_items.is_empty() {
            let mut save_map = Map::new();
            for item in &save_items {
                save_map.insert(item.name.clone(), Value::String(item.path.clone()));
            }
            outer.insert("save".to_string(), Value::Object(save_map));
        }
        Value::Object(outer)
    };
    let text = serde_json::to_string(&step_obj)
        .map_err(|error| format!("could not serialize step arguments: {error}"))?;
    case::parse_single_step(&text)
}

fn coerce_arg_value(schema: Option<&Value>, raw: &str) -> Result<Value, String> {
    let kind = schema.and_then(|s| s.get("type"));
    let expected = match kind {
        Some(Value::String(s)) => Some(s.as_str()),
        Some(Value::Array(arr)) => arr.iter().find_map(Value::as_str),
        _ => None,
    };
    match expected {
        Some("integer") => raw
            .parse::<i64>()
            .map(Value::from)
            .map_err(|_| format!("expected an integer, got `{raw}`")),
        Some("number") => raw
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .ok_or_else(|| format!("expected a number, got `{raw}`")),
        Some("boolean") => match raw {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => Err(format!("expected `true` or `false`, got `{raw}`")),
        },
        Some("array") | Some("object") => case::parse_json_value(raw)
            .map_err(|error| format!("expected YAML/JSON value, got `{raw}`: {error}")),
        _ => Ok(Value::String(raw.to_string())),
    }
}

fn insert_nested(root: &mut Map<String, Value>, path: &[&str], value: Value) -> Result<(), String> {
    let Some((head, tail)) = path.split_first() else {
        return Ok(());
    };
    if tail.is_empty() {
        root.insert((*head).to_string(), value);
        return Ok(());
    }
    let entry = root
        .entry((*head).to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let Value::Object(child) = entry else {
        return Err(format!("argument `{head}` is not a mapping"));
    };
    insert_nested(child, tail, value)
}

struct StepSynthesis {
    used_ref: Option<String>,
    synthesized_locator: Option<Value>,
    fragile: bool,
}

fn extract_synthesis(step: &Step, metadata: &BTreeMap<String, Value>) -> StepSynthesis {
    let used_ref = step
        .args
        .get("ref")
        .and_then(Value::as_str)
        .map(str::to_string);
    for meta in metadata.values() {
        if let Some(locator) = meta.get("synthesized_locator").cloned() {
            let fragile = meta
                .get("fragile")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let meta_ref = meta
                .get("ref")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or(used_ref);
            return StepSynthesis {
                used_ref: meta_ref,
                synthesized_locator: Some(locator),
                fragile,
            };
        }
    }
    StepSynthesis {
        used_ref,
        synthesized_locator: None,
        fragile: false,
    }
}

fn build_step_record(
    index: usize,
    step: &Step,
    report: &StepReport,
    registry: &Registry,
    started_at_ms: u64,
    synthesis: StepSynthesis,
) -> StepRecord {
    let expect = step
        .expect
        .iter()
        .map(|item| StoredExpectation {
            path: item.path.clone(),
            comparison: item.matcher.comparison().to_string(),
            expected: item.matcher.expected(),
        })
        .collect();
    let save = step
        .save
        .iter()
        .map(|s| (s.name.clone(), s.path.clone()))
        .collect();
    // A step that clicked explicit coordinates reports the viewport it ran at,
    // so export can pin the replayed step to the same size.
    let observed_viewport = step
        .args
        .get("at")
        .and(report.result.as_ref())
        .and_then(|result| result.get("viewport"))
        .cloned();
    let raw_args = registry.redact_template_args(&step.action, &step.args);
    let redacted_args = raw_args != step.args;
    StepRecord {
        index,
        action: step.action.clone(),
        raw_args,
        redacted_args,
        expect,
        save,
        optional: step.optional,
        status: report.status.as_str().to_string(),
        error: report.error.as_ref().map(|problem| problem.message.clone()),
        used_ref: synthesis.used_ref,
        synthesized_locator: synthesis.synthesized_locator,
        fragile: synthesis.fragile,
        observed_viewport,
        started_at_ms,
        duration_ms: u64::try_from(report.duration.as_millis()).unwrap_or(u64::MAX),
        result: report.result.clone(),
        target_bounds: report.target_bounds.clone(),
        model: None,
        latency_ms: None,
        usage: None,
        trace_id: None,
        confidence: None,
        origin: None,
    }
}

/// Parses repeatable CLI `--observe` flags (`NAME=KIND`, `NAME=KIND:key=val`,
/// `NAME=KIND:{...}`, or YAML/JSON `NAME: { KIND: {...} }`).
///
/// Syntax errors return `Err` for CLI `Usage` reporting; semantic checks
/// (unknown observer, invalid arguments, unset secrets) happen in
/// `handle_start` so they report `ExitCode::InvalidCase`.
pub fn parse_observe_specs(
    specs: &[String],
    registry: &Registry,
) -> Result<Vec<StoredObservation>, String> {
    let mut out = Vec::with_capacity(specs.len());
    for raw in specs {
        parse_one_observe_spec(raw, registry, &mut out)?;
    }
    Ok(out)
}

fn parse_one_observe_spec(
    raw: &str,
    registry: &Registry,
    out: &mut Vec<StoredObservation>,
) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("`--observe` specification must not be empty".to_string());
    }

    let colon_before_eq = trimmed
        .find(':')
        .is_some_and(|colon| trimmed.find('=').is_none_or(|eq| colon < eq));
    if trimmed.starts_with('{') || colon_before_eq {
        return parse_observe_mapping(trimmed, out);
    }

    let Some((raw_name, rest)) = trimmed.split_once('=') else {
        return Err(format!(
            "invalid `--observe` specification `{raw}`; expected `NAME=KIND` or `NAME=KIND:ARGS`"
        ));
    };
    let name = raw_name.trim();
    let rest = rest.trim();
    if name.is_empty() || rest.is_empty() {
        return Err(format!(
            "invalid `--observe` specification `{raw}`; expected `NAME=KIND` or `NAME=KIND:ARGS`"
        ));
    }

    let (kind, raw_args) = match rest.split_once(':') {
        None => (rest.to_string(), Value::Object(Map::new())),
        Some((raw_kind, raw_arg_spec)) => {
            let kind = raw_kind.trim();
            let arg_spec = raw_arg_spec.trim();
            if kind.is_empty() || arg_spec.is_empty() {
                return Err(format!(
                    "invalid `--observe` specification `{raw}`; expected `NAME=KIND:ARGS`"
                ));
            }
            let parsed_args = if arg_spec.starts_with('{') {
                let parsed = case::parse_json_value(arg_spec)
                    .map_err(|error| format!("invalid `--observe` JSON/YAML arguments: {error}"))?;
                if !parsed.is_object() {
                    return Err("`--observe` arguments must be an object".to_string());
                }
                parsed
            } else if arg_spec.contains('=') {
                parse_observe_kv_args(arg_spec, kind, registry)?
            } else {
                return Err(format!(
                    "invalid `--observe` argument `{arg_spec}`; expected `key=value` or `{{...}}`"
                ));
            };
            (kind.to_string(), parsed_args)
        }
    };

    out.push(StoredObservation {
        name: name.to_string(),
        kind,
        raw_args,
    });
    Ok(())
}

fn parse_observe_mapping(raw: &str, out: &mut Vec<StoredObservation>) -> Result<(), String> {
    let parsed = case::parse_json_value(raw)
        .map_err(|error| format!("invalid `--observe` mapping: {error}"))?;
    let Value::Object(entries) = parsed else {
        return Err("`--observe` mapping must be `{ NAME: { KIND: ARGS } }`".to_string());
    };
    if entries.is_empty() {
        return Err("`--observe` mapping must declare at least one observer".to_string());
    }
    for (name, spec) in entries {
        let Value::Object(kinds) = spec else {
            return Err(format!(
                "observation `{name}` must map to `{{ KIND: ARGS }}`"
            ));
        };
        if kinds.len() != 1 {
            return Err(format!(
                "observation `{name}` must declare exactly one observer kind"
            ));
        }
        let (kind, args) = kinds.into_iter().next().expect("checked len == 1");
        let args = match args {
            Value::Object(_) => args,
            Value::Null => Value::Object(Map::new()),
            _ => {
                return Err(format!(
                    "observation `{name}` (`{kind}`) arguments must be an object"
                ));
            }
        };
        out.push(StoredObservation {
            name,
            kind,
            raw_args: args,
        });
    }
    Ok(())
}

fn parse_observe_kv_args(arg_spec: &str, kind: &str, registry: &Registry) -> Result<Value, String> {
    let pairs: Vec<&str> = if arg_spec.contains(',') && arg_spec.split(',').all(|p| p.contains('='))
    {
        arg_spec.split(',').collect()
    } else {
        vec![arg_spec]
    };

    let properties = registry
        .observer(kind)
        .and_then(|def| def.args_schema.get("properties"))
        .and_then(Value::as_object);

    let mut map = Map::new();
    for pair in pairs {
        let Some((raw_key, raw_value)) = pair.split_once('=') else {
            return Err(format!(
                "invalid `--observe` argument `{pair}`; expected `key=value`"
            ));
        };
        let key = raw_key.trim();
        let segments: Vec<&str> = key.split('.').collect();
        if key.is_empty() || segments.iter().any(|s| s.is_empty()) {
            return Err(format!("invalid `--observe` argument path `{key}`"));
        }
        let coerced = if segments.len() == 1 {
            coerce_arg_value(properties.and_then(|p| p.get(segments[0])), raw_value)?
        } else {
            coerce_arg_value(None, raw_value)?
        };
        insert_nested(&mut map, &segments, coerced)?;
    }
    Ok(Value::Object(map))
}

fn validate_start_observations(
    observations: &[StoredObservation],
    registry: &Registry,
) -> Result<(Vec<String>, BTreeSet<String>), Box<SessionResponse>> {
    let mut seen = BTreeSet::new();
    let mut env_names = BTreeSet::new();
    for obs in observations {
        case::validate_observation_name(&obs.name)
            .map_err(|msg| Box::new(error_response(ExitCode::InvalidCase, "invalid_input", msg)))?;
        if !seen.insert(obs.name.as_str()) {
            return Err(Box::new(error_response(
                ExitCode::InvalidCase,
                "invalid_input",
                format!("duplicate observation name `{}`", obs.name),
            )));
        }
        env_names.extend(case::env_references(&obs.raw_args));
    }

    let mut secrets = store::secrets_from_env_names(&env_names);
    let empty_vars = BTreeMap::new();
    let mut names = Vec::with_capacity(observations.len());
    for obs in observations {
        let args = case::interpolate(&obs.raw_args, &empty_vars, &mut secrets).map_err(|err| {
            Box::new(error_response(
                ExitCode::InvalidCase,
                "invalid_input",
                secrets.redact(&format!("observation `{}`: {}", obs.name, err.message)),
            ))
        })?;
        let Some(def) = registry.observer(&obs.kind) else {
            return Err(Box::new(error_response(
                ExitCode::InvalidCase,
                "invalid_input",
                format!(
                    "observation `{}`: `{}` is not a registered observer",
                    obs.name, obs.kind
                ),
            )));
        };
        def.create(&args).map_err(|error| {
            let (exit_code, kind) = match &error {
                ObserverError::InvalidArguments(_) => (ExitCode::InvalidCase, "invalid_input"),
                ObserverError::Environment(_) => (ExitCode::Environment, "environment"),
            };
            Box::new(error_response(
                exit_code,
                kind,
                secrets.redact(&format!(
                    "observation `{}` (`{}`): {}",
                    obs.name,
                    def.name,
                    error.message()
                )),
            ))
        })?;
        names.push(obs.name.clone());
    }
    Ok((names, env_names))
}

fn exit_code_for_step(report: &StepReport) -> ExitCode {
    if report.status == StepStatus::Skipped {
        return ExitCode::Success;
    }
    match report.error.as_ref().map(|problem| problem.kind) {
        None => ExitCode::Success,
        Some(ProblemKind::InvalidInput) => ExitCode::InvalidCase,
        Some(ProblemKind::Environment) => ExitCode::Environment,
        Some(ProblemKind::Timeout) => ExitCode::Timeout,
        Some(ProblemKind::Assertion | ProblemKind::Execution) => ExitCode::TestFailure,
    }
}

/// Helper used by `da session step` to build a dummy `Location` when needed.
#[allow(dead_code, reason = "kept for future transport adapters")]
fn _unused_location() -> Location {
    Location::UNKNOWN
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::observer::{ObserverDefinition, ObserverError};
    use crate::core::session::Sessions;

    fn test_registry() -> Registry {
        struct NullObserver;
        impl crate::core::observer::Observer for NullObserver {
            fn start(&mut self, _sessions: &mut Sessions) -> Result<(), ObserverError> {
                Ok(())
            }

            fn collect(&mut self, _sessions: &mut Sessions) -> Result<Value, ObserverError> {
                Ok(json!({}))
            }
        }

        let mut registry = Registry::new();
        registry
            .register_observer(ObserverDefinition {
                name: "test.obs",
                description: "stub observer",
                args_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "max_entries": { "type": "integer" }
                    }
                }),
                validate: |_| Ok(()),
                create: |args| {
                    if let Some(p) = args.get("path").and_then(Value::as_str)
                        && p.is_empty()
                    {
                        return Err(ObserverError::InvalidArguments("empty path".to_string()));
                    }
                    Ok(Box::new(NullObserver))
                },
            })
            .expect("register test.obs");
        registry
    }

    #[test]
    fn parse_observe_specs_supports_shorthand_kv_windows_paths_json_and_yaml_mapping() {
        let registry = test_registry();
        let specs = vec![
            "net=test.obs".to_string(),
            r"app=test.obs:path=C:\logs\app.log,max_entries=10".to_string(),
            r#"json_obs=test.obs:{"path":"/tmp/x.log"}"#.to_string(),
            r#"{"yml_obs":{"test.obs":{"path":"/var/log/a.log"}}}"#.to_string(),
        ];

        let parsed = parse_observe_specs(&specs, &registry).expect("valid observe specs");
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].name, "net");
        assert_eq!(parsed[0].kind, "test.obs");
        assert_eq!(parsed[0].raw_args, json!({}));

        assert_eq!(parsed[1].name, "app");
        assert_eq!(
            parsed[1].raw_args,
            json!({ "path": r"C:\logs\app.log", "max_entries": 10 })
        );

        assert_eq!(parsed[2].name, "json_obs");
        assert_eq!(parsed[2].raw_args, json!({ "path": "/tmp/x.log" }));

        assert_eq!(parsed[3].name, "yml_obs");
        assert_eq!(parsed[3].raw_args, json!({ "path": "/var/log/a.log" }));
    }

    #[test]
    fn parse_observe_specs_rejects_malformed_inputs() {
        let registry = test_registry();
        for bad in [
            "bad-spec",
            "=test.obs",
            "a=",
            "a=test.obs:",
            "a=test.obs:no_eq",
        ] {
            assert!(
                parse_observe_specs(&[bad.to_string()], &registry).is_err(),
                "expected syntax error for `{bad}`"
            );
        }
    }

    #[test]
    fn handle_start_rejects_bad_observers_without_leaving_session_dir() {
        let registry = test_registry();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("da-sess-bad-obs-{nanos}"));

        // Invalid args
        let resp = handle(
            SessionRequest::Start {
                sessions_dir: dir.clone(),
                idle_timeout_ms: 60_000,
                observe: vec![StoredObservation {
                    name: "app".to_string(),
                    kind: "test.obs".to_string(),
                    raw_args: json!({ "path": "" }),
                }],
                model_hook: None,
                model: None,
                plugins: Vec::new(),
                preview_frames: false,
            },
            &registry,
        );
        assert_eq!(resp.exit_code, ExitCode::InvalidCase);
        assert!(!dir.exists(), "failed start must not create sessions dir");

        // Duplicate name
        let dup = handle(
            SessionRequest::Start {
                sessions_dir: dir.clone(),
                idle_timeout_ms: 60_000,
                observe: vec![
                    StoredObservation {
                        name: "app".to_string(),
                        kind: "test.obs".to_string(),
                        raw_args: json!({}),
                    },
                    StoredObservation {
                        name: "app".to_string(),
                        kind: "test.obs".to_string(),
                        raw_args: json!({}),
                    },
                ],
                model_hook: None,
                model: None,
                plugins: Vec::new(),
                preview_frames: false,
            },
            &registry,
        );
        assert_eq!(dup.exit_code, ExitCode::InvalidCase);
        assert!(
            !dir.exists(),
            "duplicate start must not create sessions dir"
        );
    }

    #[test]
    fn preview_frame_selects_capture_by_step_driver_and_skips_read_only_and_android() {
        use crate::core::session::{MaskedViewportCapture, Session};
        use std::collections::{BTreeMap, BTreeSet};

        struct FakeVisualSession {
            png: Vec<u8>,
            width: u32,
            height: u32,
        }
        impl Session for FakeVisualSession {
            fn close(&mut self) -> Result<(), String> {
                Ok(())
            }
            fn masked_viewport_capture(&mut self) -> Result<Option<MaskedViewportCapture>, String> {
                Ok(Some(MaskedViewportCapture {
                    png: self.png.clone(),
                    width: self.width,
                    height: self.height,
                }))
            }
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("da-preview-driver-sel-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        let state = SessionState {
            schema_version: 1,
            id: "s-mixed".to_string(),
            created_at_ms: 1,
            last_active_ms: 1,
            idle_timeout_ms: 60_000,
            handles: BTreeMap::new(),
            vars: BTreeMap::new(),
            env_names: BTreeSet::new(),
            observe: Vec::new(),
            plugins: Vec::new(),
            model_hook: None,
            model: None,
            preview_frames: true,
            paused_for_human: false,
            paused_reason: None,
            paused_at_ms: None,
            privacy_mode: false,
            context_frozen: false,
        };
        let secrets = Secrets::new();

        // Register browser BEFORE desktop (matching BTreeMap handle reattach order).
        let mut sessions = Sessions::new();
        sessions
            .insert_reattached(
                "browser",
                Box::new(FakeVisualSession {
                    png: b"BROWSER_PNG_BYTES".to_vec(),
                    width: 1280,
                    height: 720,
                }),
            )
            .unwrap();
        sessions
            .insert_reattached(
                "desktop",
                Box::new(FakeVisualSession {
                    png: b"DESKTOP_PNG_BYTES".to_vec(),
                    width: 1920,
                    height: 1080,
                }),
            )
            .unwrap();

        let mk_step = |index: usize, action: &str| -> (StepRecord, StepReport) {
            let record = StepRecord {
                index,
                action: action.to_string(),
                raw_args: json!({}),
                redacted_args: false,
                status: "passed".to_string(),
                duration_ms: 5,
                result: Some(json!({})),
                expect: Vec::new(),
                save: BTreeMap::new(),
                optional: false,
                error: None,
                started_at_ms: 10,
                used_ref: None,
                synthesized_locator: None,
                fragile: false,
                observed_viewport: None,
                target_bounds: None,
                model: None,
                latency_ms: None,
                usage: None,
                trace_id: None,
                confidence: None,
                origin: None,
            };
            let report = StepReport {
                name: action.to_string(),
                status: StepStatus::Passed,
                duration: std::time::Duration::from_millis(5),
                args: Some(json!({})),
                result: Some(json!({})),
                saved: BTreeMap::new(),
                assertions: Vec::new(),
                healed: false,
                overlays_dismissed: Vec::new(),
                error: None,
                target_bounds: None,
            };
            (record, report)
        };

        // 1. Desktop step in mixed session must capture desktop PNG (1920x1080), not browser PNG,
        //    and must not copy browser snapshot URL into desktop preview metadata.
        let browser_snap = json!({ "url": "https://browser.example", "title": "Browser Tab" });
        let (desk_rec, desk_rep) = mk_step(1, "desktop.click");
        let desk_out = maybe_write_preview_frame(
            &dir,
            &state,
            &desk_rec,
            &desk_rep,
            Some("browser"),
            Some(&browser_snap),
            &mut sessions,
            &secrets,
        );
        assert!(desk_out.preview_path.is_some());
        assert_eq!(
            std::fs::read(dir.join(store::PREVIEW_IMAGE_FILE)).unwrap(),
            b"DESKTOP_PNG_BYTES"
        );
        let desk_meta: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(store::PREVIEW_META_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(desk_meta["driver"], json!("desktop"));
        assert_eq!(desk_meta["action"], json!("desktop.click"));
        assert_eq!(
            desk_meta["viewport"],
            json!({ "width": 1920, "height": 1080 })
        );
        assert!(desk_meta["url"].is_null());

        // 2. Browser step captures browser PNG (1280x720) and matching browser snapshot URL/title.
        let (br_rec, br_rep) = mk_step(2, "browser.click");
        let br_out = maybe_write_preview_frame(
            &dir,
            &state,
            &br_rec,
            &br_rep,
            Some("browser"),
            Some(&browser_snap),
            &mut sessions,
            &secrets,
        );
        assert!(br_out.preview_path.is_some());
        assert_eq!(
            std::fs::read(dir.join(store::PREVIEW_IMAGE_FILE)).unwrap(),
            b"BROWSER_PNG_BYTES"
        );
        let br_meta: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(store::PREVIEW_META_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(br_meta["driver"], json!("browser"));
        assert_eq!(br_meta["action"], json!("browser.click"));
        assert_eq!(br_meta["viewport"], json!({ "width": 1280, "height": 720 }));
        assert_eq!(br_meta["url"], json!("https://browser.example"));
        assert_eq!(br_meta["title"], json!("Browser Tab"));

        // 3. Read-only steps (`browser.read`, `desktop.read`, `android.read`, `android.dump`)
        //    and actions targeting a driver with no open session (`android.tap`) must NOT
        //    capture or overwrite another driver's preview files.
        for skipped_action in [
            "browser.read",
            "desktop.read",
            "android.read",
            "android.dump",
            "browser.close",
            "android.tap",
        ] {
            let (rec, rep) = mk_step(3, skipped_action);
            let out = maybe_write_preview_frame(
                &dir,
                &state,
                &rec,
                &rep,
                Some("browser"),
                Some(&browser_snap),
                &mut sessions,
                &secrets,
            );
            assert!(
                out.preview_path.is_none() && out.preview_error.is_none(),
                "{skipped_action} must not emit preview"
            );
        }
        // Latest preview remains step_seq 2 (`browser.click`).
        let final_meta: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(store::PREVIEW_META_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(final_meta["step_seq"], json!(2));

        // Multi-context switch and close actions map to the browser visual surface so
        // closing the active context refreshes preview to any remaining fallback context.
        assert_eq!(
            preview_driver_kind("browser.switch_context"),
            Some("browser")
        );
        assert_eq!(
            preview_driver_kind("browser.close_context"),
            Some("browser")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deep_think_crop_and_state_fingerprint_behave_deterministically() {
        let crop = compute_deep_think_crop(1280, 800, 12.0, 10.0, Some([6.0, 4.0, 18.0, 16.0]));
        assert_eq!(crop.x, 0.0);
        assert_eq!(crop.y, 0.0);
        assert!(crop.width >= 240 && crop.width <= 1280);
        assert!(crop.height >= 280 && crop.height <= 800);
        assert_eq!(crop.scale, 2.0);
        assert!(
            crop.edge_clamped,
            "top-left corner crop must mark edge_clamped"
        );
        assert!(crop.stage1_rel_x < 100.0 && crop.stage1_rel_y < 100.0);
        let anchor = crop.crop_anchor();
        assert!(anchor.edge_clamped);
        assert!(anchor.rel_x_1000 < 100 && anchor.rel_y_1000 < 100);

        let interior =
            compute_deep_think_crop(1280, 800, 640.0, 400.0, Some([630.0, 390.0, 650.0, 410.0]));
        assert!(!interior.edge_clamped);
        assert!((interior.stage1_rel_x - 500.0).abs() < 10.0);
        assert!((interior.stage1_rel_y - 500.0).abs() < 10.0);

        // Large panels in both axes skip redundant Stage-2 zoom; thin wide rows and small targets keep it.
        assert!(!should_run_deep_think_stage2(
            1280,
            800,
            Some([100.0, 100.0, 700.0, 500.0])
        ));
        assert!(should_run_deep_think_stage2(
            1080,
            2400,
            Some([168.0, 1525.0, 1038.0, 1662.0])
        ));
        assert!(should_run_deep_think_stage2(
            1280,
            800,
            Some([480.0, 380.0, 520.0, 420.0])
        ));
        assert!(should_run_deep_think_stage2(1280, 800, None));

        let edge = compute_deep_think_crop(1280, 800, 1275.0, 795.0, None);
        assert!(edge.x + f64::from(edge.width) <= 1280.0);
        assert!(edge.y + f64::from(edge.height) <= 800.0);
        assert!(edge.edge_clamped);

        // Stage-2 2x raster back-mapping (`Pixels`, `BboxPixels`, `Bbox1000`) maps identically into logical viewport space.
        let stage_crop = DeepThinkCrop {
            x: 200.0,
            y: 100.0,
            width: 500,
            height: 240,
            scale: 2.0,
            stage1_rel_x: 500.0,
            stage1_rel_y: 500.0,
            edge_clamped: false,
        };
        let raster_w = 1000_u32;
        let raster_h = 480_u32;
        // 2x PNG pixel (750, 360) is 75% across the 1000x480 raster (> 1x logical crop 500x240)
        // and must back-map to logical (200 + 375, 100 + 180) = (575, 280).
        let (px_x, px_y, px_bbox) = map_deep_think_stage2(
            (1280, 800),
            stage_crop,
            (raster_w, raster_h),
            (750.0, 360.0),
            Some([740.0, 350.0, 760.0, 370.0]),
        );
        assert!((px_x - 575.0).abs() < 1e-6, "px_x={px_x}");
        assert!((px_y - 280.0).abs() < 1e-6, "px_y={px_y}");
        assert_eq!(px_bbox, Some([570.0, 275.0, 580.0, 285.0]));

        let s1 = json!({ "tree": [{ "role": "button", "name": "Loading" }] });
        let s2 = json!({ "tree": [{ "role": "button", "name": "Ready" }] });
        let fp1 = state_fingerprint(Some(&s1), None);
        let fp1_again = state_fingerprint(Some(&s1), None);
        let fp2 = state_fingerprint(Some(&s2), None);
        assert_eq!(fp1, fp1_again);
        assert_ne!(fp1, fp2);

        let cap_a = MaskedViewportCapture {
            png: vec![1, 2, 3],
            width: 100,
            height: 100,
        };
        let cap_b = MaskedViewportCapture {
            png: vec![1, 2, 4],
            width: 100,
            height: 100,
        };
        assert_ne!(
            state_fingerprint(Some(&s1), Some(&cap_a)),
            state_fingerprint(Some(&s1), Some(&cap_b))
        );
    }

    #[test]
    fn summarize_act_history_result_omits_empty_redacts_secrets_and_bounds_size() {
        let mut secrets = Secrets::new();
        secrets.record("top-secret-token-999");

        // Empty / null / missing results are omitted so history stays compact.
        assert_eq!(summarize_act_history_result(None, &secrets), None);
        assert_eq!(
            summarize_act_history_result(Some(&Value::Null), &secrets),
            None
        );
        assert_eq!(
            summarize_act_history_result(Some(&json!({})), &secrets),
            None
        );

        // Normal read result passes through cleanly and redacts secrets BEFORE truncation.
        let secret_tail = format!("{}top-secret-token-999", "a".repeat(505));
        let summarized = summarize_act_history_result(
            Some(&json!({ "text": secret_tail, "extra": "ok" })),
            &secrets,
        )
        .expect("non-empty result");
        let serialized = summarized.to_string();
        assert!(
            !serialized.contains("top-secret-token"),
            "secret must be redacted before truncation: {serialized}"
        );
        assert!(
            serialized.contains("***"),
            "redaction marker must be preserved: {serialized}"
        );
        assert_eq!(summarized["extra"], "ok");

        // Large arrays, deep nesting, and oversized objects stay bounded within budget.
        let big_arr: Vec<Value> = (0..30).map(|i| json!(format!("item-{i}"))).collect();
        let deep = json!({
            "a": { "b": { "c": { "d": "too-deep" } } },
            "arr": big_arr,
        });
        let bounded =
            summarize_act_history_result(Some(&deep), &secrets).expect("bounded deep result");
        assert_eq!(bounded["a"]["b"]["c"]["truncated"], true);
        let bounded_arr = bounded["arr"].as_array().expect("bounded array");
        assert_eq!(bounded_arr.len(), MAX_ACT_HISTORY_RESULT_ITEMS + 1);
        assert!(
            bounded_arr[MAX_ACT_HISTORY_RESULT_ITEMS]
                .as_str()
                .unwrap_or("")
                .contains("+18 more")
        );

        let huge_obj: Map<String, Value> = (0..12)
            .map(|i| (format!("k{i}"), Value::String("x".repeat(300))))
            .collect();
        let capped = summarize_act_history_result(Some(&Value::Object(huge_obj)), &secrets)
            .expect("capped oversized result");
        assert_eq!(capped["truncated"], true);
        assert!(
            capped["preview"].as_str().unwrap_or("").chars().count()
                <= MAX_ACT_HISTORY_RESULT_TOTAL_CHARS + 3
        );
    }

    #[test]
    fn is_mutating_act_step_distinguishes_mutating_and_read_only_actions() {
        assert!(is_mutating_act_step("browser.click"));
        assert!(is_mutating_act_step("browser.type"));
        assert!(is_mutating_act_step("browser.press"));
        assert!(is_mutating_act_step("browser.select"));
        assert!(is_mutating_act_step("browser.hover"));
        assert!(is_mutating_act_step("browser.click + browser.type"));
        assert!(is_mutating_act_step("desktop.click"));
        assert!(is_mutating_act_step("android.tap_on"));

        assert!(!is_mutating_act_step(""));
        assert!(!is_mutating_act_step("browser.read"));
        assert!(!is_mutating_act_step("browser.read_clipboard"));
        assert!(!is_mutating_act_step("browser.wait"));
        assert!(!is_mutating_act_step("browser.screenshot"));
        assert!(!is_mutating_act_step("browser.save_state"));
        assert!(!is_mutating_act_step("desktop.read"));
        assert!(!is_mutating_act_step("http.get"));
    }

    #[test]
    fn act_available_actions_unlocks_all_drivers_in_hybrid_mode_and_preserves_legacy_isolation() {
        use crate::core::registry::{StepDefinition, disallow_retry, no_lint_warnings};

        let mut registry = Registry::new();
        for name in [
            "browser.click",
            "browser.read",
            "desktop.click",
            "desktop.read",
            "android.tap",
            "cli.run",
            "shell.exec",
            "proc.start",
            "db.query",
            "http.request",
            "model.act",
        ] {
            registry
                .register(StepDefinition {
                    name,
                    description: "test stub",
                    args_schema: json!({ "type": "object" }),
                    validate: |_| Ok(()),
                    check_retry: disallow_retry,
                    lint_warnings: no_lint_warnings,
                    run: |_, _| Ok(json!({})),
                })
                .expect("register step");
        }

        // Legacy single-driver browser session excludes desktop.* and android.* (and model.*).
        let browser_only = act_available_actions(&registry, "browser", false);
        assert!(browser_only.iter().any(|s| s == "browser.click"));
        assert!(browser_only.iter().any(|s| s == "cli.run"));
        assert!(browser_only.iter().any(|s| s == "shell.exec"));
        assert!(!browser_only.iter().any(|s| s.starts_with("desktop.")));
        assert!(!browser_only.iter().any(|s| s.starts_with("android.")));
        assert!(!browser_only.iter().any(|s| s.starts_with("model.")));

        // Legacy single-driver desktop session excludes browser.* and android.*.
        let desktop_only = act_available_actions(&registry, "desktop", false);
        assert!(desktop_only.iter().any(|s| s == "desktop.click"));
        assert!(desktop_only.iter().any(|s| s == "shell.exec"));
        assert!(!desktop_only.iter().any(|s| s.starts_with("browser.")));
        assert!(!desktop_only.iter().any(|s| s.starts_with("android.")));

        // Hybrid flag or session_kind == "hybrid" unlocks every non-model driver together.
        for (kind, hybrid) in [("browser", true), ("desktop", true), ("hybrid", false)] {
            let unlocked = act_available_actions(&registry, kind, hybrid);
            for expected in [
                "browser.click",
                "desktop.click",
                "android.tap",
                "cli.run",
                "shell.exec",
                "proc.start",
                "db.query",
                "http.request",
            ] {
                assert!(
                    unlocked.iter().any(|s| s == expected),
                    "expected `{expected}` in hybrid actions for ({kind}, {hybrid}): {unlocked:?}"
                );
            }
            assert!(!unlocked.iter().any(|s| s.starts_with("model.")));
        }
    }

    #[test]
    fn compact_act_history_keeps_short_verbatim_and_folds_long_runs_within_budget() {
        let mut secrets = Secrets::new();
        secrets.record("top-secret-xyz");

        let short: Vec<Value> = (1..=ACT_HISTORY_COMPACT_THRESHOLD)
            .map(|i| {
                json!({
                    "iteration": i,
                    "use": "cli.run",
                    "status": "passed",
                    "summary": format!("Step {i}"),
                })
            })
            .collect();
        let short_view = compact_act_history(&short, &secrets);
        assert_eq!(short_view.compacted_steps_count, 0);
        assert_eq!(short_view.compacted_summary, None);
        assert_eq!(short_view.recent.len(), ACT_HISTORY_COMPACT_THRESHOLD);

        let medium: Vec<Value> = (1..=25)
            .map(|i| {
                json!({
                    "iteration": i,
                    "use": if i % 5 == 0 { "desktop.click" } else { "shell.exec" },
                    "status": if i == 3 { "failed" } else { "passed" },
                    "summary": format!("Step {i} with top-secret-xyz"),
                    "error": if i == 3 { json!("boom top-secret-xyz") } else { Value::Null },
                })
            })
            .collect();
        let med_view = compact_act_history(&medium, &secrets);
        assert_eq!(med_view.compacted_steps_count, 13);
        assert_eq!(med_view.recent.len(), ACT_HISTORY_VERBATIM_WINDOW);
        assert_eq!(med_view.recent[0]["iteration"], 14);
        assert_eq!(med_view.recent[11]["iteration"], 25);
        let summary = med_view.compacted_summary.expect("compacted summary");
        assert!(
            summary
                .contains("Compacted 13 earlier turn(s) (iterations 1..=13; 12 passed, 1 failed)")
        );
        assert!(!summary.contains("top-secret-xyz"));
        assert!(summary.contains("***"));

        let long_run: Vec<Value> = (1..=250)
            .map(|i| {
                json!({
                    "iteration": i,
                    "use": "shell.exec",
                    "status": "passed",
                    "summary": format!("Long horizon turn {i} doing detailed filesystem update"),
                })
            })
            .collect();
        let long_view = compact_act_history(&long_run, &secrets);
        assert_eq!(long_view.compacted_steps_count, 238);
        assert_eq!(long_view.recent.len(), ACT_HISTORY_VERBATIM_WINDOW);
        let long_summary = long_view.compacted_summary.expect("long compacted summary");
        assert!(
            long_summary.chars().count() <= MAX_COMPACTED_SUMMARY_CHARS + 64,
            "summary exceeded budget: {}",
            long_summary.chars().count()
        );
        assert!(long_summary.contains("intermediate turn(s) omitted"));
    }

    #[test]
    fn verify_gate_classification_and_chunk_early_stop_rules_are_precise() {
        for action in [
            "cli.run",
            "shell.exec",
            "db.query",
            "desktop.read",
            "browser.read",
            "desktop.read_clipboard",
            "browser.read_clipboard",
            "desktop.list_windows",
        ] {
            assert!(
                is_verification_act_step(action, None),
                "{action} must count as verification"
            );
        }
        assert!(is_verification_act_step(
            "http.request",
            Some(&json!({ "method": "GET", "url": "http://127.0.0.1/status" }))
        ));
        assert!(is_verification_act_step(
            "http.request",
            Some(&json!({ "url": "http://127.0.0.1/status" }))
        ));
        assert!(!is_verification_act_step(
            "http.request",
            Some(&json!({ "method": "POST", "url": "http://127.0.0.1/items" }))
        ));
        assert!(!is_verification_act_step("desktop.click", None));
        assert!(!is_verification_act_step("browser.type", None));

        // Modal appearance trips early-stop; pre-existing modal does not.
        let plain = json!({ "url": "http://127.0.0.1:8080/a", "elements": [{ "role": "button", "name": "OK" }] });
        let with_modal = json!({ "url": "http://127.0.0.1:8080/a", "elements": [{ "role": "alertdialog", "name": "Confirm" }] });
        assert_eq!(
            detect_chunk_early_stop("browser.click", Some(&plain), Some(&with_modal)),
            Some("unexpected_modal")
        );
        assert_eq!(
            detect_chunk_early_stop("browser.click", Some(&with_modal), Some(&with_modal)),
            None
        );

        // Cross-origin navigation mid-chunk trips early-stop unless step is a navigation action.
        let other_origin = json!({ "url": "https://other.example/login", "elements": [] });
        let same_origin = json!({ "url": "http://127.0.0.1:8080/b", "elements": [] });
        assert_eq!(
            detect_chunk_early_stop("browser.click", Some(&plain), Some(&other_origin)),
            Some("unexpected_origin_change")
        );
        assert_eq!(
            detect_chunk_early_stop("browser.open", Some(&plain), Some(&other_origin)),
            None
        );
        assert_eq!(
            detect_chunk_early_stop("browser.click", Some(&plain), Some(&same_origin)),
            None
        );

        // Unexpected desktop window change trips early-stop unless step switches windows.
        let win1 = json!({ "hwnd": 1001, "window_title": "Calc" });
        let win2 = json!({ "hwnd": 2002, "window_title": "Save As" });
        assert_eq!(
            detect_chunk_early_stop("desktop.press", Some(&win1), Some(&win2)),
            Some("unexpected_window_change")
        );
        assert_eq!(
            detect_chunk_early_stop("desktop.focus_window", Some(&win1), Some(&win2)),
            None
        );
    }

    #[test]
    fn roi_zoom_trigger_crop_math_and_png_crop_round_trip() {
        assert!(should_run_roi_zoom(
            1920,
            1080,
            Some([100.0, 100.0, 120.0, 120.0]),
            None,
            false
        ));
        assert!(should_run_roi_zoom(1920, 1080, None, None, true));
        assert!(should_run_roi_zoom(1920, 1080, None, None, false));
        assert!(!should_run_roi_zoom(
            1920,
            1080,
            Some([100.0, 100.0, 700.0, 500.0]),
            None,
            false
        ));
        assert!(!should_run_roi_zoom(
            1920,
            1080,
            Some([100.0, 100.0, 120.0, 120.0]),
            Some(5),
            true
        ));

        let edge_crop = compute_roi_zoom_crop(1920, 1080, 10.0, 8.0, Some([4.0, 2.0, 16.0, 14.0]));
        assert_eq!(edge_crop.x, 0.0);
        assert_eq!(edge_crop.y, 0.0);
        assert!(edge_crop.edge_clamped);
        assert!(edge_crop.width <= 1920 && edge_crop.height <= 1080);

        let crop = RoiZoomCrop {
            x: 300.0,
            y: 200.0,
            width: 400,
            height: 200,
            stage1_rel_x: 500.0,
            stage1_rel_y: 500.0,
            edge_clamped: false,
        };
        // 2x HiDPI cropped raster (800x400) maps local pixel (200, 100) -> logical (300 + 100, 200 + 50) = (400, 250).
        let (vx, vy, vbbox) = map_roi_zoom_point(
            (1920, 1080),
            crop,
            (800, 400),
            (200.0, 100.0),
            Some([180.0, 80.0, 220.0, 120.0]),
        );
        assert!((vx - 400.0).abs() < 1e-6);
        assert!((vy - 250.0).abs() < 1e-6);
        assert_eq!(vbbox, Some([390.0, 240.0, 410.0, 260.0]));

        assert!(CaptureMaskPolicy::default().mask_inputs);
        assert!(CaptureMaskPolicy::from_allow_unmasked(false).mask_inputs);
        assert!(!CaptureMaskPolicy::from_allow_unmasked(true).mask_inputs);

        #[cfg(feature = "desktop")]
        {
            use crate::drivers::desktop::DesktopSession;

            let mut sessions = Sessions::new();
            let desktop = sessions
                .get_or_create("desktop", || Ok(DesktopSession::empty()))
                .expect("insert desktop session");
            assert!(desktop.mask_inputs());

            // Unmasked capture on an unattached DesktopSession errors cleanly and restores
            // the default `mask_inputs = true` policy so future calls do not leak unmasked mode.
            assert!(
                collect_act_viewport_capture(
                    &mut sessions,
                    CaptureMaskPolicy::from_allow_unmasked(true),
                )
                .is_err()
            );
            let desktop = sessions
                .get::<DesktopSession>("desktop")
                .expect("get desktop")
                .expect("desktop present");
            assert!(
                desktop.mask_inputs(),
                "default-masked desktop session must be restored after scoped unmasked capture"
            );

            // An explicitly unmasked desktop session retains `mask_inputs = false`.
            desktop.set_mask_inputs(false);
            assert!(
                collect_act_viewport_capture(
                    &mut sessions,
                    CaptureMaskPolicy::from_allow_unmasked(true),
                )
                .is_err()
            );
            let desktop = sessions
                .get::<DesktopSession>("desktop")
                .expect("get desktop")
                .expect("desktop present");
            assert!(
                !desktop.mask_inputs(),
                "explicitly unmasked desktop session must remain unmasked"
            );
        }

        #[cfg(any(feature = "browser", feature = "android", feature = "desktop"))]
        {
            use crate::drivers::vision::{RgbaImage, decode_png, encode_png};

            let w = 240u32;
            let h = 160u32;
            let mut rgba = vec![10u8; (w * h * 4) as usize];
            // Paint a distinctive bright green marker pixel at logical (150, 90).
            let idx = ((90 * w + 150) * 4) as usize;
            rgba[idx] = 0;
            rgba[idx + 1] = 255;
            rgba[idx + 2] = 0;
            rgba[idx + 3] = 255;
            let full_png = encode_png(&RgbaImage {
                width: w,
                height: h,
                rgba,
            })
            .expect("encode full png");

            let roi = compute_roi_zoom_crop(w, h, 150.0, 90.0, Some([145.0, 85.0, 155.0, 95.0]));
            let cropped = crop_png_roi(&full_png, w, h, roi).expect("crop png roi");
            assert_eq!(cropped.width, roi.width);
            assert_eq!(cropped.height, roi.height);
            let decoded = decode_png(&cropped.png).expect("decode cropped png");
            let local_x = (150.0 - roi.x) as u32;
            let local_y = (90.0 - roi.y) as u32;
            let c_idx = ((local_y * decoded.width + local_x) * 4) as usize;
            assert_eq!(&decoded.rgba[c_idx..c_idx + 4], &[0, 255, 0, 255]);
            let (mapped_x, mapped_y, _) = map_roi_zoom_point(
                (w, h),
                roi,
                (cropped.width, cropped.height),
                (f64::from(local_x), f64::from(local_y)),
                None,
            );
            assert!((mapped_x - 150.0).abs() < 1e-6);
            assert!((mapped_y - 90.0).abs() < 1e-6);
        }
    }

    #[test]
    fn is_mutating_shell_command_separates_mutations_from_readonly_verification() {
        // Mutating shell commands must NOT satisfy verify-before-done.
        for mutating in [
            "echo hello > /tmp/out.txt",
            "printf 'line\\n' >> /tmp/log.txt",
            "mv /tmp/a.pdf /tmp/b.pdf",
            "cp /tmp/a.txt /tmp/b.txt",
            "rm -f /tmp/old.tmp",
            "mkdir -p /tmp/newdir",
            "chmod +x /tmp/run.sh",
            "sed -i 's/foo/bar/g' /tmp/doc.txt",
            "tar -xf archive.tar.gz -C /tmp/out",
            "libreoffice --headless --convert-to pdf --outdir /tmp /tmp/doc.odt",
            "python3 -c \"open('/tmp/doc.odt', 'wb').write(b'raw')\"",
            "python3 -c \"import zipfile; z = zipfile.ZipFile('/tmp/doc.odt', 'w')\"",
            "python3 -c \"from pathlib import Path; Path('/tmp/a').write_text('ok')\"",
            "python3 -c \"import openpyxl; wb=openpyxl.load_workbook('a.xlsx'); wb.save('a.xlsx')\"",
            "sqlite3 /tmp/app.db \"UPDATE items SET v = 1\"",
            "gsettings set org.gnome.desktop.interface color-scheme 'prefer-dark'",
            "code --install-extension ms-python.python",
        ] {
            assert!(
                is_mutating_shell_command(mutating),
                "expected mutating classification for `{mutating}`"
            );
            assert!(
                !is_verification_act_step("shell.exec", Some(&json!({ "command": mutating }))),
                "`shell.exec` with `{mutating}` must not count as read-only verification"
            );
        }

        // Read-only verification commands (including 2>/dev/null and quoted `>` comparisons) MUST satisfy verify-before-done.
        for readonly in [
            "test -f /tmp/out.txt",
            "ls -la /tmp/out.pdf 2>/dev/null",
            "cat /tmp/out.txt | grep -i ok 2>&1",
            "stat /tmp/out.odt",
            "python3 -c \"import os, zipfile; p='/tmp/a.xlsx'; assert os.path.isfile(p) and os.path.getsize(p)>0; z=zipfile.ZipFile(p); print(z.namelist())\"",
            "python3 -c \"raw=open('/tmp/a.pdf','rb').read(5); print(raw==b'%PDF-')\"",
            "python3 -c \"import json; d=json.load(open('/tmp/s.json', encoding='utf-8')); print(len(d)>0)\"",
            "python3 -c \"import os, shutil, sqlite3, tempfile; tmp=tempfile.mkdtemp(); shutil.copy2('/tmp/H', tmp+'/H'); print(sqlite3.connect(tmp+'/H').execute('SELECT count(*) FROM urls').fetchone()); shutil.rmtree(tmp, ignore_errors=True)\"",
            "sqlite3 /tmp/app.db \"SELECT count(*) FROM items\"",
            "gsettings get org.gnome.desktop.interface color-scheme",
            "code --list-extensions",
            "git status --short",
            "sed -n '1,10p' /tmp/out.txt",
            "tar -tf archive.tar.gz",
        ] {
            assert!(
                !is_mutating_shell_command(readonly),
                "expected read-only classification for `{readonly}`"
            );
            assert!(
                is_verification_act_step("shell.exec", Some(&json!({ "command": readonly }))),
                "`shell.exec` with `{readonly}` must count as read-only verification"
            );
        }

        // `cli.run` inspects `cmd` + `args` as well.
        assert!(!is_verification_act_step(
            "cli.run",
            Some(&json!({ "cmd": "rm", "args": ["-f", "/tmp/a"] }))
        ));
        assert!(is_verification_act_step(
            "cli.run",
            Some(&json!({ "cmd": "ls", "args": ["-la", "/tmp/a"] }))
        ));
    }

    #[test]
    fn detect_act_loop_warning_catches_repeats_and_two_step_oscillations() {
        assert!(detect_act_loop_warning(&[]).is_none());
        assert!(
            detect_act_loop_warning(&[
                ("desktop.click".to_string(), 1),
                ("desktop.click".to_string(), 1)
            ])
            .is_none()
        );

        let three_clicks = vec![
            ("desktop.click".to_string(), 42),
            ("desktop.click".to_string(), 42),
            ("desktop.click".to_string(), 42),
        ];
        let repeat_msg = detect_act_loop_warning(&three_clicks).expect("3 identical clicks warn");
        assert!(repeat_msg.contains("desktop.click"));

        // Scroll actions tolerate 3 repeats and warn on the 4th.
        let three_scrolls = vec![
            ("desktop.scroll".to_string(), 7),
            ("desktop.scroll".to_string(), 7),
            ("desktop.scroll".to_string(), 7),
        ];
        assert!(detect_act_loop_warning(&three_scrolls).is_none());
        let mut four_scrolls = three_scrolls;
        four_scrolls.push(("desktop.scroll".to_string(), 7));
        assert!(detect_act_loop_warning(&four_scrolls).is_some());

        // 2-step oscillation A -> B -> A -> B -> A -> B.
        let osc = vec![
            ("desktop.click".to_string(), 1),
            ("browser.click".to_string(), 2),
            ("desktop.click".to_string(), 1),
            ("browser.click".to_string(), 2),
            ("desktop.click".to_string(), 1),
            ("browser.click".to_string(), 2),
        ];
        let osc_msg = detect_act_loop_warning(&osc).expect("oscillation warn");
        assert!(osc_msg.contains("Oscillation"));

        // 3-step form-fill-submit chunk repeated 2 times is tolerated; 3rd repetition triggers warning.
        let three_step = [
            ("browser.type".to_string(), 10),
            ("browser.type".to_string(), 20),
            ("browser.click".to_string(), 30),
        ];
        let mut two_cycles = Vec::new();
        two_cycles.extend(three_step.iter().cloned());
        two_cycles.extend(three_step.iter().cloned());
        assert!(detect_act_loop_warning(&two_cycles).is_none());

        let mut three_cycles = two_cycles;
        three_cycles.extend(three_step.iter().cloned());
        let cycle_msg = detect_act_loop_warning(&three_cycles).expect("3-step cycle warn");
        assert!(
            cycle_msg.contains("Cyclic loop detected")
                && cycle_msg.contains("3-step")
                && cycle_msg.contains("browser.type -> browser.type -> browser.click"),
            "unexpected cycle warning: {cycle_msg}"
        );

        // 5-step sequence repeated 3 times (15 entries) is also detected.
        let five_step = [
            ("browser.click".to_string(), 1),
            ("browser.type".to_string(), 2),
            ("browser.click".to_string(), 3),
            ("browser.read".to_string(), 4),
            ("shell.exec".to_string(), 5),
        ];
        let mut five_cycles = Vec::new();
        for _ in 0..3 {
            five_cycles.extend(five_step.iter().cloned());
        }
        let five_msg = detect_act_loop_warning(&five_cycles).expect("5-step cycle warn");
        assert!(five_msg.contains("5-step"), "{five_msg}");
    }

    #[test]
    fn compact_act_history_preserves_earlier_failure_milestones_in_long_runs() {
        let secrets = Secrets::new();
        let mut history: Vec<Value> = (1..=120)
            .map(|i| {
                json!({
                    "iteration": i,
                    "use": "shell.exec",
                    "status": "passed",
                    "summary": format!("Routine step {i} scanning workspace directory contents"),
                })
            })
            .collect();
        history[29] = json!({
            "iteration": 30,
            "use": "desktop.focus_window",
            "status": "passed",
            "summary": "Switched focus to LibreOffice Writer",
        });
        history[44] = json!({
            "iteration": 45,
            "use": "desktop.click",
            "status": "failed",
            "summary": "Clicked missing Export button",
            "error": "locator not found",
        });

        let view = compact_act_history(&history, &secrets);
        let summary = view.compacted_summary.expect("compacted summary");
        assert!(summary.contains("Key earlier milestones/lessons:"));
        assert!(summary.contains("#30 desktop.focus_window"));
        assert!(summary.contains("#45 desktop.click [failed]"));
        assert!(
            summary.chars().count() <= MAX_COMPACTED_SUMMARY_CHARS + 64,
            "summary exceeded budget: {}",
            summary.chars().count()
        );
    }

    #[test]
    fn gui_launching_shell_classifier_gates_skydive_visual_fast_path() {
        assert!(!is_gui_launching_shell_command("ls -la /tmp"));
        assert!(!is_gui_launching_shell_command(
            "libreoffice --headless --convert-to pdf /tmp/a.odt"
        ));
        assert!(is_gui_launching_shell_command("gimp /tmp/logo.png &"));
        assert!(is_gui_launching_shell_command(
            "libreoffice --writer /tmp/a.odt &"
        ));
        assert!(is_gui_launching_shell_command("xdg-open /tmp/doc.pdf"));
    }
}

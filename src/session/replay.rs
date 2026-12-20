//! Parameterized YAML skeleton replay with optional bounded local AI healing
//! inside a live `da session` (`da session replay` / MCP `replay`).
//!
//! Keeps `da run` strictly deterministic and zero-model while enabling hybrid
//! workflows: replay stable steps at 0 tokens inside an open session, pause or
//! stop at dynamic boundaries (`--until-step` / `--from-step`) for local
//! `da session act` takeover, optionally recover from unexpected popups or
//! drifted controls via `--on-failure ai-heal`, and export updated YAML via
//! `da session export`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::core::case::{self, Step};
use crate::core::paths;
use crate::core::registry::Registry;
use crate::core::report::{Problem, ProblemKind, StepReport, StepStatus};
use crate::core::runner;
use crate::core::secrets::Secrets;
use crate::exit::ExitCode;

use super::model_hook::{BuiltinModelSpec, CoordMode, ModelHookSpec};
use super::store::{self, LockError, SessionLock, SessionState, StoredObservation};
use super::{
    ActRequest, ActUsageAccumulator, MAX_ACT_MAX_STEPS, PreviewOutcome, SessionResponse,
    acquire_existing, build_step_record, error_response, extract_synthesis, handle_act,
    invalidate_frozen_context, is_allowed_origins_error, maybe_write_preview_frame,
    paused_rejection_response, reattach_sessions, resolve_model_backend,
    resolve_target_session_registry, state_observations, sync_pause_from_disk,
};

/// Default maximum AI steps spent healing a single failed replay step.
pub const DEFAULT_REPLAY_HEAL_MAX_STEPS: usize = 4;

/// Failure handling policy during [`SessionRequest::Replay`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReplayOnFailure {
    /// Stop immediately on the first failed step and leave the live session open.
    #[default]
    Stop,
    /// Attempt bounded local AI recovery (`handle_act`) for healable execution,
    /// assertion, or timeout failures and continue replaying subsequent steps.
    AiHeal,
}

impl ReplayOnFailure {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "stop" => Ok(Self::Stop),
            "ai-heal" | "ai_heal" => Ok(Self::AiHeal),
            other => Err(format!(
                "invalid `--on-failure` value `{other}`; expected `stop` or `ai-heal`"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::AiHeal => "ai-heal",
        }
    }
}

/// Request arguments for [`super::SessionRequest::Replay`].
#[derive(Debug, Clone)]
pub struct ReplayRequest {
    pub sessions_dir: PathBuf,
    pub id: String,
    pub base_directory: PathBuf,
    pub case_path: PathBuf,
    pub vars: Vec<(String, String)>,
    pub vars_files: Vec<PathBuf>,
    pub from_step: Option<usize>,
    pub until_step: Option<usize>,
    pub on_failure: ReplayOnFailure,
    pub heal_max_steps: usize,
    pub screenshot: bool,
    pub som: bool,
    pub coord_mode: Option<CoordMode>,
    pub hook_override: Option<ModelHookSpec>,
    pub model_override: Option<BuiltinModelSpec>,
    pub reasoning_effort_override: Option<String>,
    pub timeout_ms: u64,
}

pub(super) fn handle_replay(req: ReplayRequest, registry: &Registry) -> SessionResponse {
    if let Err(resp) = validate_replay_request(&req) {
        return *resp;
    }

    let loaded = match case::load_file(&req.case_path) {
        Ok(loaded) => loaded,
        Err(error) => {
            let (code, kind) = match error.kind {
                case::CaseErrorKind::Environment => (ExitCode::Environment, "environment"),
                case::CaseErrorKind::Timeout => (ExitCode::Timeout, "timeout"),
                case::CaseErrorKind::InvalidInput => (ExitCode::InvalidCase, "invalid_case"),
            };
            return error_response(
                code,
                kind,
                format!(
                    "could not load case `{}`: {}",
                    paths::display(&req.case_path),
                    error.message
                ),
            );
        }
    };

    let mut file_vars = Vec::new();
    for path in &req.vars_files {
        match case::load_vars_file(path) {
            Ok(pairs) => file_vars.extend(pairs),
            Err(message) => {
                return error_response(ExitCode::InvalidCase, "invalid_input", message);
            }
        }
    }

    let total_steps = loaded.case.steps.len();
    let start_step = req.from_step.unwrap_or(1);
    let end_step = req.until_step.unwrap_or(total_steps);
    if start_step > total_steps || end_step > total_steps {
        return error_response(
            ExitCode::Usage,
            "usage",
            format!(
                "case `{}` has {} step{}; requested range {}..={}",
                loaded.case.name,
                total_steps,
                if total_steps == 1 { "" } else { "s" },
                start_step,
                end_step
            ),
        );
    }

    let (session_dir, lock, mut state) = match acquire_existing(&req.sessions_dir, &req.id) {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    let mut lock_opt = Some(lock);

    collect_case_env_names(
        &loaded.case,
        &file_vars,
        &req.vars,
        start_step,
        end_step,
        &mut state,
    );
    let mut secrets = store::secrets_from_env_names(&state.env_names);

    if sync_pause_from_disk(&session_dir, &mut state, &secrets) {
        return paused_rejection_response(&state, &secrets);
    }
    invalidate_frozen_context(&session_dir, &mut state);

    let effective_registry = match resolve_target_session_registry(&state.plugins, registry) {
        Ok(reg) => reg,
        Err((code, kind, message)) => return error_response(code, kind, secrets.redact(&message)),
    };

    // Fail fast if `--on-failure ai-heal` was requested without any configured model/hook.
    if req.on_failure == ReplayOnFailure::AiHeal
        && let Err(resp) = resolve_model_backend(
            req.hook_override.as_ref(),
            req.model_override.as_ref(),
            req.reasoning_effort_override.as_deref(),
            &mut state,
            &mut secrets,
        )
    {
        return *resp;
    }

    let env_placeholder_keys =
        merge_replay_vars(&mut state, &loaded.case.vars, &file_vars, &req.vars);
    let mut runtime_vars = state.vars.clone();
    if let Err(message) = case::expand_vars(&mut runtime_vars, &mut secrets) {
        return error_response(
            ExitCode::InvalidCase,
            "invalid_input",
            secrets.redact(&message),
        );
    }

    merge_case_observations(&mut state, &loaded.case.observe);
    let observations = state_observations(&state);

    let replay_base_dir = loaded
        .path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| req.base_directory.clone());

    let mut sessions =
        match reattach_sessions(&state, &replay_base_dir, effective_registry.as_ref()) {
            Ok(sessions) => sessions,
            Err(message) => {
                return error_response(
                    ExitCode::Environment,
                    "environment",
                    secrets.redact(&message),
                );
            }
        };

    let mut existing_step_count = match store::load_steps(&session_dir) {
        Ok(steps) => steps.len(),
        Err(message) => {
            let _ = sessions.detach_all();
            return error_response(
                ExitCode::Environment,
                "environment",
                secrets.redact(&message),
            );
        }
    };

    let mut replayed_steps = 0usize;
    let mut healed_steps = 0usize;
    let mut heals: Vec<Value> = Vec::new();
    let mut step_entries: Vec<Value> = Vec::new();
    let mut usage_acc = ActUsageAccumulator::default();
    let mut last_preview = PreviewOutcome::default();
    let mut last_snapshot: Option<Value> = None;

    for step_num in start_step..=end_step {
        if sync_pause_from_disk(&session_dir, &mut state, &secrets) {
            let detached = sessions.detach_all();
            state.handles = detached.handles;
            state.last_active_ms = store::now_ms();
            let _ = store::save_state(&session_dir, &state, &secrets);
            if !state.paused_for_human && state.privacy_mode {
                return paused_rejection_response(&state, &secrets);
            }
            return build_paused_replay_response(
                &state,
                &loaded.case.name,
                &req.case_path,
                replayed_steps,
                healed_steps,
                step_num,
                &step_entries,
                &heals,
                &usage_acc,
                &secrets,
            );
        }

        let step = &loaded.case.steps[step_num - 1];
        let started_at_ms = store::now_ms();
        let mut report = runner::run_replay_step_with_observations(
            step,
            &observations,
            effective_registry.as_ref(),
            &mut runtime_vars,
            &mut secrets,
            &mut sessions,
        );
        let step_meta = sessions.take_step_metadata();
        let synthesis = extract_synthesis(step, &step_meta);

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
                            runtime_vars.remove(key);
                        }
                        report.saved.clear();
                        report.result = None;
                        report.status = StepStatus::Failed;
                        report.error = Some(Problem {
                            kind: ProblemKind::Environment,
                            message: redacted,
                        });
                    }
                    None
                }
            }
        } else {
            None
        };
        if snapshot.is_some() {
            last_snapshot = snapshot.clone();
        }

        // Persist non-secret saved variables back into `state.vars` so subsequent
        // steps, `act`, and `export` see them without ever persisting secrets.
        for saved_key in report.saved.keys() {
            if !env_placeholder_keys.contains(saved_key)
                && let Some(val) = runtime_vars.get(saved_key)
            {
                state.vars.insert(saved_key.clone(), secrets.redact(val));
            }
        }

        existing_step_count += 1;
        let mut record = build_step_record(
            existing_step_count,
            step,
            &report,
            effective_registry.as_ref(),
            started_at_ms,
            synthesis,
        );
        record.origin = Some("replayed".to_string());

        last_preview = maybe_write_preview_frame(
            &session_dir,
            &state,
            &record,
            &report,
            snapshot_kind.as_deref(),
            snapshot.as_ref(),
            &mut sessions,
            &secrets,
        );

        if let Err(message) = store::append_step(&session_dir, &record, &secrets) {
            let detached = sessions.detach_all();
            state.handles = detached.handles;
            state.last_active_ms = store::now_ms();
            let _ = store::save_state(&session_dir, &state, &secrets);
            return error_response(
                ExitCode::Environment,
                "environment",
                secrets.redact(&message),
            );
        }

        if matches!(report.status, StepStatus::Passed | StepStatus::Skipped) {
            replayed_steps += 1;
            step_entries.push(json!({
                "case_step": step_num,
                "session_step": record.index,
                "action": step.action,
                "status": report.status.as_str(),
                "duration_ms": record.duration_ms,
                "origin": "replayed",
                "saved": report.saved,
            }));
            continue;
        }

        let failure_message = report
            .error
            .as_ref()
            .map(|problem| secrets.redact(&problem.message))
            .unwrap_or_else(|| "step failed".to_string());
        step_entries.push(json!({
            "case_step": step_num,
            "session_step": record.index,
            "action": step.action,
            "status": report.status.as_str(),
            "duration_ms": record.duration_ms,
            "origin": "replayed",
            "error": failure_message,
        }));

        let can_heal =
            req.on_failure == ReplayOnFailure::AiHeal && is_healable_problem(report.error.as_ref());

        if !can_heal {
            let local_only_reason = sessions.local_only_reason();
            let detached = sessions.detach_all();
            state.handles = detached.handles;
            state.last_active_ms = store::now_ms();
            let _ = store::save_state(&session_dir, &state, &secrets);
            return build_failed_replay_response(
                FailedReplaySummary {
                    state: &state,
                    case_name: &loaded.case.name,
                    case_path: &req.case_path,
                    exit_code: replay_failure_exit_code(report.error.as_ref()),
                    replayed_steps,
                    healed_steps,
                    failed_step_index: step_num,
                    total_steps,
                    step_entries: &step_entries,
                    heals: &heals,
                    error_message: &failure_message,
                    heal_response: None,
                    snapshot: last_snapshot.as_ref(),
                    preview: &last_preview,
                    usage_acc: &usage_acc,
                    detach_errors: &detached.errors,
                    local_only_reason: local_only_reason.as_deref(),
                },
                &secrets,
            );
        }

        // Detach live sessions, persist state, and release `SessionLock` so
        // `handle_act` runs through the exact standard observe → decide → execute loop.
        let detached_before_heal = sessions.detach_all();
        state.handles = detached_before_heal.handles;
        state.last_active_ms = store::now_ms();
        if let Err(message) = store::save_state(&session_dir, &state, &secrets) {
            return error_response(
                ExitCode::Environment,
                "environment",
                secrets.redact(&message),
            );
        }
        let has_visual = !state.handles.is_empty();
        drop(lock_opt.take());

        let steps_before_heal = existing_step_count;
        let heal_goal = build_heal_goal(
            &loaded.case.name,
            step_num,
            total_steps,
            step,
            &report,
            &secrets,
        );
        let act_resp = handle_act(
            ActRequest {
                sessions_dir: req.sessions_dir.clone(),
                id: req.id.clone(),
                base_directory: replay_base_dir.clone(),
                goal: heal_goal,
                max_steps: req.heal_max_steps,
                evidence: None,
                screenshot: (req.screenshot || req.som) && has_visual,
                som: req.som && has_visual,
                coord_mode: req.coord_mode,
                hook_override: req.hook_override.clone(),
                model_override: req.model_override.clone(),
                reasoning_effort_override: req.reasoning_effort_override.clone(),
                timeout_ms: req.timeout_ms,
            },
            registry,
        );

        // Re-acquire lock and refresh session state after healing.
        let new_lock = match SessionLock::try_acquire(&session_dir, &req.id) {
            Ok(lock) => lock,
            Err(LockError::Busy(msg)) => {
                return error_response(ExitCode::Environment, "busy", secrets.redact(&msg));
            }
            Err(LockError::Io(msg)) => {
                return error_response(ExitCode::Environment, "environment", secrets.redact(&msg));
            }
        };
        lock_opt = Some(new_lock);

        state = match store::load_state(&session_dir) {
            Ok(reloaded) => reloaded,
            Err(message) => {
                return error_response(
                    ExitCode::Environment,
                    "environment",
                    secrets.redact(&message),
                );
            }
        };
        secrets = store::secrets_from_env_names(&state.env_names);

        let tagged_count =
            store::tag_steps_origin_from(&session_dir, steps_before_heal, "healed", &secrets)
                .unwrap_or(0);
        existing_step_count = store::load_steps(&session_dir)
            .map(|steps| steps.len())
            .unwrap_or(existing_step_count + tagged_count);

        if let Some(usage) = act_resp.payload.get("usage") {
            usage_acc.add(usage);
        }

        let heal_ok = act_resp.exit_code == ExitCode::Success;
        heals.push(json!({
            "case_step": step_num,
            "ok": heal_ok,
            "healed_actions": tagged_count,
            "steps_taken": act_resp.payload.get("steps_taken").cloned().unwrap_or(json!(0)),
            "summary": act_resp.payload.get("summary").cloned().unwrap_or(Value::Null),
            "reason": act_resp.payload.get("reason").cloned().unwrap_or(Value::Null),
            "model": act_resp.payload.get("model").cloned().unwrap_or(Value::Null),
            "usage": act_resp.payload.get("usage").cloned().unwrap_or(Value::Null),
        }));

        if !heal_ok {
            let heal_err = act_resp
                .payload
                .get("reason")
                .and_then(Value::as_str)
                .or_else(|| {
                    act_resp
                        .payload
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                })
                .map(|msg| format!("ai-heal could not recover step {step_num}: {msg}"))
                .unwrap_or_else(|| {
                    format!("ai-heal could not recover step {step_num}: {failure_message}")
                });
            return build_failed_replay_response(
                FailedReplaySummary {
                    state: &state,
                    case_name: &loaded.case.name,
                    case_path: &req.case_path,
                    exit_code: act_resp.exit_code,
                    replayed_steps,
                    healed_steps,
                    failed_step_index: step_num,
                    total_steps,
                    step_entries: &step_entries,
                    heals: &heals,
                    error_message: &heal_err,
                    heal_response: Some(&act_resp.payload),
                    snapshot: last_snapshot.as_ref(),
                    preview: &last_preview,
                    usage_acc: &usage_acc,
                    detach_errors: &[],
                    local_only_reason: None,
                },
                &secrets,
            );
        }

        healed_steps += 1;
        runtime_vars = state.vars.clone();
        if let Err(message) = case::expand_vars(&mut runtime_vars, &mut secrets) {
            return error_response(
                ExitCode::InvalidCase,
                "invalid_input",
                secrets.redact(&message),
            );
        }

        sessions = match reattach_sessions(&state, &replay_base_dir, effective_registry.as_ref()) {
            Ok(reattached) => reattached,
            Err(message) => {
                return error_response(
                    ExitCode::Environment,
                    "environment",
                    secrets.redact(&message),
                );
            }
        };
    }

    let local_only_reason = sessions.local_only_reason();
    let detached = sessions.detach_all();
    state.handles = detached.handles;
    state.last_active_ms = store::now_ms();
    if let Err(message) = store::save_state(&session_dir, &state, &secrets) {
        return error_response(
            ExitCode::Environment,
            "environment",
            secrets.redact(&message),
        );
    }
    drop(lock_opt);

    let next_step_index = (end_step < total_steps).then_some(end_step + 1);
    let ok = detached.errors.is_empty();
    let exit_code = if ok {
        ExitCode::Success
    } else {
        ExitCode::Environment
    };
    let token_usage = usage_acc.to_value();

    let mut payload = json!({
        "ok": ok,
        "session_id": state.id,
        "case_name": loaded.case.name,
        "case_file": paths::display(&req.case_path),
        "from_step": start_step,
        "until_step": end_step,
        "total_case_steps": total_steps,
        "replayed_steps": replayed_steps,
        "healed_steps": healed_steps,
        "on_failure": req.on_failure.as_str(),
        "session_alive": true,
        "steps": step_entries,
        "heals": heals,
        "saved_vars": redacted_vars_json(&state.vars, &secrets),
        "token_usage": token_usage,
        "paused_for_human": state.paused_for_human,
    });
    if let Some(next) = next_step_index {
        payload["next_step_index"] = json!(next);
    }
    if let Some(snap) = last_snapshot {
        payload["snapshot"] = snap;
    }
    if !detached.errors.is_empty() {
        payload["detach_errors"] = json!(detached.errors);
    }
    if let Some(reason) = local_only_reason {
        payload["local_only"] = json!(true);
        payload["local_only_reason"] = json!(reason);
    }
    last_preview.apply_to_payload(&mut payload);

    let mut text = format!(
        "replay: passed ({replayed_steps} replayed, {healed_steps} healed, range {start_step}..={end_step}/{total_steps}, session_alive: true)\n"
    );
    if let Some(next) = next_step_index {
        text.push_str(&format!("next_step_index: {next}\n"));
    }

    SessionResponse {
        exit_code,
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: Some(secrets.redact(&text)),
    }
}

fn validate_replay_request(req: &ReplayRequest) -> Result<(), Box<SessionResponse>> {
    if req.heal_max_steps == 0 || req.heal_max_steps > MAX_ACT_MAX_STEPS {
        return Err(Box::new(error_response(
            ExitCode::Usage,
            "usage",
            format!("`--heal-max-steps` must be between 1 and {MAX_ACT_MAX_STEPS}"),
        )));
    }
    if req.timeout_ms == 0 {
        return Err(Box::new(error_response(
            ExitCode::Usage,
            "usage",
            "`--timeout-ms` must be at least 1",
        )));
    }
    if req.from_step == Some(0) {
        return Err(Box::new(error_response(
            ExitCode::Usage,
            "usage",
            "`--from-step` must be at least 1 (1-based)",
        )));
    }
    if req.until_step == Some(0) {
        return Err(Box::new(error_response(
            ExitCode::Usage,
            "usage",
            "`--until-step` must be at least 1 (1-based)",
        )));
    }
    if let (Some(from), Some(until)) = (req.from_step, req.until_step)
        && until < from
    {
        return Err(Box::new(error_response(
            ExitCode::Usage,
            "usage",
            format!(
                "`--until-step` ({until}) must be greater than or equal to `--from-step` ({from})"
            ),
        )));
    }
    Ok(())
}

fn collect_case_env_names(
    case_def: &case::Case,
    file_vars: &[(String, String)],
    cli_vars: &[(String, String)],
    start_step: usize,
    end_step: usize,
    state: &mut SessionState,
) {
    for val in case_def.vars.values() {
        state
            .env_names
            .extend(case::env_references(&Value::String(val.clone())));
    }
    for (_, val) in file_vars.iter().chain(cli_vars.iter()) {
        state
            .env_names
            .extend(case::env_references(&Value::String(val.clone())));
    }
    for obs in &case_def.observe {
        state.env_names.extend(case::env_references(&obs.args));
    }
    for step in &case_def.steps[(start_step - 1)..end_step] {
        state.env_names.extend(case::env_references(&step.args));
    }
}

fn merge_replay_vars(
    state: &mut SessionState,
    case_vars: &BTreeMap<String, String>,
    file_vars: &[(String, String)],
    cli_vars: &[(String, String)],
) -> BTreeSet<String> {
    let mut env_placeholders = BTreeSet::new();
    let mut apply = |k: &str, v: &str| {
        if !case::env_references(&Value::String(v.to_string())).is_empty() {
            env_placeholders.insert(k.to_string());
        } else {
            env_placeholders.remove(k);
        }
        state.vars.insert(k.to_string(), v.to_string());
    };
    for (k, v) in case_vars {
        apply(k, v);
    }
    for (k, v) in file_vars {
        apply(k, v);
    }
    for (k, v) in cli_vars {
        apply(k, v);
    }
    env_placeholders
}

fn merge_case_observations(state: &mut SessionState, case_obs: &[case::Observation]) {
    for obs in case_obs {
        let stored = StoredObservation {
            name: obs.name.clone(),
            kind: obs.kind.clone(),
            raw_args: obs.args.clone(),
        };
        if let Some(existing) = state.observe.iter_mut().find(|item| item.name == obs.name) {
            *existing = stored;
        } else {
            state.observe.push(stored);
        }
    }
}

fn is_healable_problem(problem: Option<&Problem>) -> bool {
    matches!(
        problem.map(|p| p.kind),
        Some(ProblemKind::Execution | ProblemKind::Assertion | ProblemKind::Timeout)
    )
}

fn replay_failure_exit_code(problem: Option<&Problem>) -> ExitCode {
    match problem.map(|p| p.kind) {
        Some(ProblemKind::InvalidInput) => ExitCode::InvalidCase,
        Some(ProblemKind::Environment) => ExitCode::Environment,
        Some(ProblemKind::Timeout) => ExitCode::Timeout,
        _ => ExitCode::TestFailure,
    }
}

fn build_heal_goal(
    case_name: &str,
    step_num: usize,
    total_steps: usize,
    step: &Step,
    report: &StepReport,
    secrets: &Secrets,
) -> String {
    let args_json = report
        .args
        .as_ref()
        .map(|val| secrets.redact_json(val).to_string())
        .unwrap_or_else(|| "{}".to_string());
    let err_msg = report
        .error
        .as_ref()
        .map(|p| secrets.redact(&p.message))
        .unwrap_or_else(|| "step failed".to_string());
    format!(
        "Recover from failed replay step {step_num}/{total_steps} of case `{case_name}`. \
         Failed action: `{}` with args {args_json}. Error: {err_msg}. \
         Inspect the current screen, dismiss any unexpected modal/popup or locate the equivalent \
         updated control to satisfy ONLY this step's intent, then finish immediately without \
         performing later steps of the case.",
        step.action
    )
}

fn redacted_vars_json(vars: &BTreeMap<String, String>, secrets: &Secrets) -> Value {
    let mut map = serde_json::Map::new();
    for (k, v) in vars {
        map.insert(k.clone(), Value::String(secrets.redact(v)));
    }
    Value::Object(map)
}

#[allow(clippy::too_many_arguments)]
fn build_paused_replay_response(
    state: &SessionState,
    case_name: &str,
    case_path: &std::path::Path,
    replayed_steps: usize,
    healed_steps: usize,
    resumable_from_step: usize,
    step_entries: &[Value],
    heals: &[Value],
    usage_acc: &ActUsageAccumulator,
    secrets: &Secrets,
) -> SessionResponse {
    let payload = json!({
        "ok": false,
        "session_id": state.id,
        "case_name": case_name,
        "case_file": paths::display(case_path),
        "replayed_steps": replayed_steps,
        "healed_steps": healed_steps,
        "resumable_from_step": resumable_from_step,
        "session_alive": true,
        "paused_for_human": true,
        "privacy_mode": state.privacy_mode,
        "paused_reason": state.paused_reason,
        "steps": step_entries,
        "heals": heals,
        "token_usage": usage_acc.to_value(),
        "error": {
            "kind": "paused_for_human",
            "message": format!(
                "session `{}` is paused for human takeover; run `da session resume {}` then replay with `--from-step {}`",
                state.id, state.id, resumable_from_step
            ),
        },
    });
    SessionResponse {
        exit_code: ExitCode::TestFailure,
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: None,
    }
}

struct FailedReplaySummary<'a> {
    state: &'a SessionState,
    case_name: &'a str,
    case_path: &'a std::path::Path,
    exit_code: ExitCode,
    replayed_steps: usize,
    healed_steps: usize,
    failed_step_index: usize,
    total_steps: usize,
    step_entries: &'a [Value],
    heals: &'a [Value],
    error_message: &'a str,
    heal_response: Option<&'a Value>,
    snapshot: Option<&'a Value>,
    preview: &'a PreviewOutcome,
    usage_acc: &'a ActUsageAccumulator,
    detach_errors: &'a [String],
    local_only_reason: Option<&'a str>,
}

fn build_failed_replay_response(
    info: FailedReplaySummary<'_>,
    secrets: &Secrets,
) -> SessionResponse {
    let mut payload = json!({
        "ok": false,
        "session_id": info.state.id,
        "case_name": info.case_name,
        "case_file": paths::display(info.case_path),
        "total_case_steps": info.total_steps,
        "replayed_steps": info.replayed_steps,
        "healed_steps": info.healed_steps,
        "failed_step_index": info.failed_step_index,
        "resumable_from_step": info.failed_step_index,
        "session_alive": true,
        "steps": info.step_entries,
        "heals": info.heals,
        "saved_vars": redacted_vars_json(&info.state.vars, secrets),
        "token_usage": info.usage_acc.to_value(),
        "paused_for_human": info.state.paused_for_human,
        "error": {
            "kind": "replay_failed",
            "message": info.error_message,
        },
    });
    if let Some(heal_resp) = info.heal_response {
        payload["heal_response"] = heal_resp.clone();
    }
    if let Some(snap) = info.snapshot {
        payload["snapshot"] = snap.clone();
    }
    if !info.detach_errors.is_empty() {
        payload["detach_errors"] = json!(info.detach_errors);
    }
    if let Some(reason) = info.local_only_reason {
        payload["local_only"] = json!(true);
        payload["local_only_reason"] = json!(reason);
    }
    info.preview.apply_to_payload(&mut payload);

    let text = format!(
        "replay: failed at step {}/{} ({} replayed, {} healed, session_alive: true): {}\n",
        info.failed_step_index,
        info.total_steps,
        info.replayed_steps,
        info.healed_steps,
        info.error_message
    );

    SessionResponse {
        exit_code: info.exit_code,
        payload: secrets.redact_json(&payload),
        raw_yaml: None,
        raw_text: Some(secrets.redact(&text)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_on_failure_parses_supported_modes_and_rejects_unknown() {
        assert_eq!(
            ReplayOnFailure::parse("stop").unwrap(),
            ReplayOnFailure::Stop
        );
        assert_eq!(
            ReplayOnFailure::parse("ai-heal").unwrap(),
            ReplayOnFailure::AiHeal
        );
        assert_eq!(
            ReplayOnFailure::parse("AI_HEAL").unwrap(),
            ReplayOnFailure::AiHeal
        );
        assert!(ReplayOnFailure::parse("retry-forever").is_err());
    }
}

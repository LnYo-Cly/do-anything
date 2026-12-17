//! Explicit opt-in AI execution runtime for `da run --allow-ai`.
//!
//! Plain `da run` remains strictly 0-token and deterministic by default. Only
//! when the caller explicitly passes `--allow-ai` together with `--model` or
//! `--model-hook` are `ai.judge`, `ai.extract`, and bounded `--on-failure
//! ai-heal` activated, all sharing a hard atomic `--ai-max-calls` budget and
//! uniform [`Secrets`] redaction.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use crate::core::case::{LifecycleHooks, LoadedCase};
use crate::core::registry::{
    DynamicStepDefinition, Registry, StepDefinition, StepError, allow_retry,
};
use crate::core::report::{Problem, ProblemKind, UsageTotals};
use crate::core::runner::{FailureContext, FailureHandler, ProjectScope, RecoveryOutcome};
use crate::core::secrets::Secrets;
use crate::core::session::{MaskedViewportCapture, Sessions};
#[cfg(feature = "ai")]
use crate::session::model_ai;
use crate::session::model_hook::{
    self, ActStepAction, ActStepOutcome, ActStepParams, ActStepStatus, BuiltinModelSpec, CoordMode,
    ExtractOutcome, ExtractParams, HookError, JudgeOutcome, JudgeParams, ModelHookSpec,
};

/// Step name for explicit opt-in visual/semantic assertions inside YAML cases.
pub const STEP_AI_JUDGE: &str = "ai.judge";

/// Step name for explicit opt-in structured data extraction inside YAML cases.
pub const STEP_AI_EXTRACT: &str = "ai.extract";

/// Default hard cap on total model/hook calls across one `da run --allow-ai` invocation.
pub const DEFAULT_AI_MAX_CALLS: usize = 20;

/// Default maximum healing actions attempted for a single failing step under `--on-failure ai-heal`.
pub const DEFAULT_RUN_HEAL_MAX_STEPS: usize = 3;

const ALLOW_AI_WARNING: &str = "requires `--allow-ai` with `--model` or `--model-hook` at runtime (default `da run` is 0-token)";

/// Failure policy selected via `da run --on-failure <fail|ai-heal>`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RunOnFailure {
    /// Fail immediately with 0 model calls (the default).
    #[default]
    Fail,
    /// Attempt bounded AI recovery on `Execution`/`Timeout` main-step failures (requires `--allow-ai`).
    AiHeal,
}

impl RunOnFailure {
    /// Parses a CLI `--on-failure` mode keyword.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fail" | "stop" => Ok(Self::Fail),
            "ai-heal" | "ai_heal" => Ok(Self::AiHeal),
            other => Err(format!(
                "invalid `--on-failure` value `{other}`; expected `fail` or `ai-heal`"
            )),
        }
    }

    /// Canonical CLI keyword.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fail => "fail",
            Self::AiHeal => "ai-heal",
        }
    }
}

/// Returns whether `action` is an opt-in `ai.*` runtime step.
pub fn is_ai_step(action: &str) -> bool {
    action.starts_with("ai.")
}

/// Finds the first `ai.*` step declared anywhere in `cases` (including
/// `steps`, `finally`, and `on_overlay` `when` / `do` rules).
///
/// Used by `da run` before execution when `--allow-ai` was NOT passed so cases
/// containing `ai.*` steps are rejected immediately with exit code `2`.
pub fn find_disallowed_ai_step(cases: &[LoadedCase]) -> Option<(PathBuf, String)> {
    for loaded in cases {
        for step in loaded.case.steps.iter().chain(&loaded.case.finally) {
            if is_ai_step(&step.action) {
                return Some((loaded.path.clone(), step.action.clone()));
            }
        }
        for rule in &loaded.case.on_overlay {
            if is_ai_step(&rule.when.action) {
                return Some((loaded.path.clone(), rule.when.action.clone()));
            }
            for step in &rule.do_steps {
                if is_ai_step(&step.action) {
                    return Some((loaded.path.clone(), step.action.clone()));
                }
            }
        }
    }
    None
}

fn find_disallowed_ai_step_in_hooks(hooks: &LifecycleHooks) -> Option<String> {
    hooks
        .before_all
        .iter()
        .chain(&hooks.after_all)
        .chain(&hooks.before_each)
        .chain(&hooks.after_each)
        .find(|step| is_ai_step(&step.action))
        .map(|step| step.action.clone())
}

/// Finds the first `ai.*` step declared anywhere in `scopes`, including
/// project-level hooks (`da.yaml`), file-level hooks, and every case's
/// `steps`, `finally`, and `on_overlay` rules.
pub fn find_disallowed_ai_step_in_scopes(scopes: &[ProjectScope]) -> Option<(PathBuf, String)> {
    for project in scopes {
        if let Some(action) = find_disallowed_ai_step_in_hooks(&project.hooks) {
            return Some((project.source_file.clone(), action));
        }
        for file in &project.files {
            if let Some(action) = find_disallowed_ai_step_in_hooks(&file.hooks) {
                return Some((file.path.clone(), action));
            }
            if let Some(found) = find_disallowed_ai_step(&file.cases) {
                return Some(found);
            }
        }
    }
    None
}

/// Configuration for an active `da run --allow-ai` session.
#[derive(Debug, Clone)]
pub struct RunAiConfig {
    /// External JSON-RPC 2.0 model hook command, when configured.
    pub model_hook: Option<ModelHookSpec>,
    /// Built-in `genai` model specification, when configured.
    pub model: Option<BuiltinModelSpec>,
    /// Default per-call timeout in milliseconds.
    pub timeout_ms: u64,
    /// Hard upper bound on total model/hook calls across the entire run.
    pub max_calls: usize,
    /// Maximum bounded healing actions per failing main step.
    pub heal_max_steps: usize,
    /// Coordinate grounding mode for visual healing actions.
    pub coord_mode: CoordMode,
}

/// Shared run-scoped AI runtime enforcing `--ai-max-calls`, secret redaction,
/// and redacted usage aggregation across `ai.judge`, `ai.extract`, and
/// `--on-failure ai-heal`.
pub struct RunAiRuntime {
    config: RunAiConfig,
    calls: AtomicUsize,
    input_tokens: AtomicU64,
    output_tokens: AtomicU64,
    total_tokens: AtomicU64,
    secrets: Mutex<Secrets>,
}

impl RunAiRuntime {
    /// Creates a new run-scoped AI runtime seeded with the run's secrets.
    pub fn new(config: RunAiConfig, secrets: Secrets) -> Self {
        #[cfg_attr(not(feature = "ai"), allow(unused_mut))]
        let mut secrets = secrets;
        #[cfg(feature = "ai")]
        if let Some(spec) = &config.model {
            let mut env_names = BTreeSet::new();
            model_ai::collect_env_names(spec, &mut env_names);
            for name in env_names {
                if let Ok(value) = std::env::var(&name)
                    && !value.is_empty()
                {
                    secrets.record(&value);
                }
            }
        }
        #[cfg(not(feature = "ai"))]
        let _ = BTreeSet::<String>::new();

        Self {
            config,
            calls: AtomicUsize::new(0),
            input_tokens: AtomicU64::new(0),
            output_tokens: AtomicU64::new(0),
            total_tokens: AtomicU64::new(0),
            secrets: Mutex::new(secrets),
        }
    }

    /// Merges newly discovered secret values into the runtime's redaction set.
    pub fn merge_secrets(&self, extra: &Secrets) {
        let mut guard = self
            .secrets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.merge(extra);
    }

    /// Returns aggregated usage totals recorded across all calls so far.
    pub fn usage_totals(&self) -> UsageTotals {
        UsageTotals {
            calls: self.calls.load(Ordering::SeqCst),
            input_tokens: self.input_tokens.load(Ordering::SeqCst),
            output_tokens: self.output_tokens.load(Ordering::SeqCst),
            total_tokens: self.total_tokens.load(Ordering::SeqCst),
        }
    }

    fn snapshot_secrets(&self) -> Secrets {
        self.secrets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn reserve_call(&self) -> Result<usize, StepError> {
        let max_calls = self.config.max_calls;
        let mut used = self.calls.load(Ordering::SeqCst);
        loop {
            if used >= max_calls {
                return Err(StepError::Execution(format!(
                    "`--ai-max-calls` limit ({max_calls}) reached; raise `--ai-max-calls` or reduce AI steps"
                )));
            }
            match self.calls.compare_exchange_weak(
                used,
                used + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Ok(used + 1),
                Err(actual) => used = actual,
            }
        }
    }

    fn record_usage(&self, usage: Option<&Value>) {
        let Some(obj) = usage.and_then(Value::as_object) else {
            return;
        };
        let read_u64 = |keys: &[&str]| -> Option<u64> {
            for key in keys {
                if let Some(value) = obj.get(*key).and_then(Value::as_u64) {
                    return Some(value);
                }
            }
            None
        };
        let input = read_u64(&["input_tokens", "prompt_tokens"]).unwrap_or(0);
        let output = read_u64(&["output_tokens", "completion_tokens"]).unwrap_or(0);
        let total = read_u64(&["total_tokens"]).unwrap_or_else(|| input.saturating_add(output));
        self.input_tokens.fetch_add(input, Ordering::SeqCst);
        self.output_tokens.fetch_add(output, Ordering::SeqCst);
        self.total_tokens.fetch_add(total, Ordering::SeqCst);
    }

    fn invoke_judge(
        &self,
        timeout_ms: u64,
        params: JudgeParams<'_>,
        secrets: &mut Secrets,
    ) -> Result<JudgeOutcome, HookError> {
        if let Some(hook) = &self.config.model_hook {
            return model_hook::call_judge(hook, timeout_ms, params, secrets);
        }
        #[cfg(feature = "ai")]
        if let Some(spec) = &self.config.model {
            return model_ai::call_judge(spec, timeout_ms, params, secrets);
        }
        Err(HookError::Usage(
            "`--allow-ai` requires `--model` (built with `ai` feature) or `--model-hook`"
                .to_string(),
        ))
    }

    fn invoke_extract(
        &self,
        timeout_ms: u64,
        params: ExtractParams<'_>,
        secrets: &mut Secrets,
    ) -> Result<ExtractOutcome, HookError> {
        if let Some(hook) = &self.config.model_hook {
            return model_hook::call_extract(hook, timeout_ms, params, secrets);
        }
        #[cfg(feature = "ai")]
        if let Some(spec) = &self.config.model {
            return model_ai::call_extract(spec, timeout_ms, params, secrets);
        }
        Err(HookError::Usage(
            "`--allow-ai` requires `--model` (built with `ai` feature) or `--model-hook`"
                .to_string(),
        ))
    }

    fn invoke_act_step(
        &self,
        timeout_ms: u64,
        params: ActStepParams<'_>,
        secrets: &mut Secrets,
    ) -> Result<ActStepOutcome, HookError> {
        if let Some(hook) = &self.config.model_hook {
            return model_hook::call_act_step(hook, timeout_ms, params, secrets);
        }
        #[cfg(feature = "ai")]
        if let Some(spec) = &self.config.model {
            return model_ai::call_act_step(spec, timeout_ms, params, secrets);
        }
        Err(HookError::Usage(
            "`--allow-ai` requires `--model` (built with `ai` feature) or `--model-hook`"
                .to_string(),
        ))
    }

    fn run_judge(&self, args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
        validate_judge_args(args).map_err(StepError::InvalidArguments)?;
        let rubric = args
            .get("rubric")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let assert_pass = args.get("assert").and_then(Value::as_bool).unwrap_or(true);
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(self.config.timeout_ms);
        let screenshot_opt = args.get("screenshot").and_then(Value::as_bool);
        let evidence = args.get("evidence");

        let (session_kind, snapshot, capture) =
            collect_visual_context(sessions, screenshot_opt, STEP_AI_JUDGE)?;

        let _call_num = self.reserve_call()?;
        let mut secrets = self.snapshot_secrets();
        let outcome = self
            .invoke_judge(
                timeout_ms,
                JudgeParams {
                    session_id: "da-run",
                    session_kind: &session_kind,
                    rubric,
                    snapshot: snapshot.as_ref(),
                    evidence,
                    masked_capture: capture.as_ref(),
                },
                &mut secrets,
            )
            .map_err(|err| hook_error_to_step_error(err, &secrets))?;

        self.record_usage(outcome.audit.usage.as_ref());

        let mut out = Map::new();
        out.insert("pass".to_string(), Value::Bool(outcome.passed));
        out.insert(
            "reason".to_string(),
            Value::String(secrets.redact(&outcome.rationale)),
        );
        if let Some(conf) = outcome.audit.confidence {
            out.insert("confidence".to_string(), json!(conf));
        }
        out.insert(
            "model".to_string(),
            Value::String(secrets.redact(&outcome.audit.model)),
        );
        out.insert("latency_ms".to_string(), json!(outcome.audit.latency_ms));
        if let Some(usage) = outcome.audit.usage {
            out.insert("usage".to_string(), secrets.redact_json(&usage));
        }
        if let Some(trace_id) = outcome.audit.trace_id {
            out.insert(
                "trace_id".to_string(),
                Value::String(secrets.redact(&trace_id)),
            );
        }

        if assert_pass && !outcome.passed {
            return Err(StepError::Execution(format!(
                "ai.judge failed: {}",
                secrets.redact(&outcome.rationale)
            )));
        }
        Ok(Value::Object(out))
    }

    fn run_extract(&self, args: &Value, sessions: &mut Sessions) -> Result<Value, StepError> {
        validate_extract_args(args).map_err(StepError::InvalidArguments)?;
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let schema = args.get("schema");
        let evidence = args.get("evidence");
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(self.config.timeout_ms);
        let screenshot_opt = args.get("screenshot").and_then(Value::as_bool);

        let (session_kind, snapshot, capture) =
            collect_visual_context(sessions, screenshot_opt, STEP_AI_EXTRACT)?;

        let _call_num = self.reserve_call()?;
        let mut secrets = self.snapshot_secrets();
        let outcome = self
            .invoke_extract(
                timeout_ms,
                ExtractParams {
                    session_id: "da-run",
                    session_kind: &session_kind,
                    query,
                    schema,
                    snapshot: snapshot.as_ref(),
                    evidence,
                    masked_capture: capture.as_ref(),
                },
                &mut secrets,
            )
            .map_err(|err| hook_error_to_step_error(err, &secrets))?;

        self.record_usage(outcome.audit.usage.as_ref());

        let mut out = Map::new();
        out.insert("data".to_string(), secrets.redact_json(&outcome.data));
        if let Some(conf) = outcome.audit.confidence {
            out.insert("confidence".to_string(), json!(conf));
        }
        out.insert(
            "model".to_string(),
            Value::String(secrets.redact(&outcome.audit.model)),
        );
        out.insert("latency_ms".to_string(), json!(outcome.audit.latency_ms));
        if let Some(usage) = outcome.audit.usage {
            out.insert("usage".to_string(), secrets.redact_json(&usage));
        }
        if let Some(trace_id) = outcome.audit.trace_id {
            out.insert(
                "trace_id".to_string(),
                Value::String(secrets.redact(&trace_id)),
            );
        }
        Ok(Value::Object(out))
    }
}

impl FailureHandler for RunAiRuntime {
    fn recover(
        &self,
        ctx: &FailureContext<'_>,
        sessions: &mut Sessions,
        secrets_lock: &Mutex<&mut Secrets>,
    ) -> Result<RecoveryOutcome, Problem> {
        // Never recursively heal an `ai.*` step itself.
        if is_ai_step(&ctx.step.action) {
            return Ok(RecoveryOutcome {
                healed: false,
                step_completed: false,
                result: None,
            });
        }

        let mut secrets = {
            let guard = secrets_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut merged = self.snapshot_secrets();
            merged.merge(&guard);
            merged
        };

        let available_actions: Vec<String> = ctx
            .registry
            .names()
            .into_iter()
            .filter(|name| !is_ai_step(name))
            .map(str::to_string)
            .collect();
        let args_summary = ctx
            .resolved_args
            .map(|value| secrets.redact_json(value).to_string())
            .unwrap_or_else(|| "{}".to_string());
        let goal = secrets.redact(&format!(
            "Recover failed step {}/{} (`{}` args={}) in case `{}` after error: {}. Complete the step's intent using an available action, then return `done`.",
            ctx.step_index + 1,
            ctx.total_steps,
            ctx.step.action,
            args_summary,
            ctx.case_name,
            ctx.problem.message,
        ));

        let mut history: Vec<Value> = Vec::new();
        for heal_idx in 0..self.config.heal_max_steps {
            if ctx.cancel.is_cancelled() {
                return Err(Problem {
                    kind: ProblemKind::Execution,
                    message: "run interrupted by signal".to_string(),
                });
            }
            if let Err(budget_err) = self.reserve_call() {
                return Err(step_error_to_problem(budget_err));
            }

            let snapshot_pair = sessions.collect_snapshot(None, None, None).ok().flatten();
            let capture_pair = sessions.collect_masked_viewport_capture().ok().flatten();
            let session_kind = capture_pair
                .as_ref()
                .map(|(k, _)| k.clone())
                .or_else(|| snapshot_pair.as_ref().map(|(k, _)| k.clone()))
                .unwrap_or_else(|| "none".to_string());
            let snapshot = snapshot_pair.map(|(_, v)| v);
            let capture = capture_pair.map(|(_, c)| c);

            let outcome = match self.invoke_act_step(
                self.config.timeout_ms,
                ActStepParams {
                    session_id: "da-run-heal",
                    session_kind: &session_kind,
                    goal: &goal,
                    step_index: heal_idx,
                    max_steps: self.config.heal_max_steps,
                    available_actions: &available_actions,
                    history: &history,
                    snapshot: snapshot.as_ref(),
                    evidence: None,
                    masked_capture: capture.as_ref(),
                    coord_mode: self.config.coord_mode,
                    som_marks: None,
                },
                &mut secrets,
            ) {
                Ok(outcome) => outcome,
                Err(HookError::InvalidOutput { message, audit })
                    if heal_idx + 1 < self.config.heal_max_steps =>
                {
                    if let Some(a) = audit {
                        self.record_usage(a.usage.as_ref());
                    }
                    history.push(json!({
                        "action": "invalid_output",
                        "ok": false,
                        "error": secrets.redact(&message),
                    }));
                    continue;
                }
                Err(err) => {
                    return Err(step_error_to_problem(hook_error_to_step_error(
                        err, &secrets,
                    )));
                }
            };

            self.record_usage(outcome.audit.usage.as_ref());

            match outcome.status {
                ActStepStatus::Done => {
                    return Ok(RecoveryOutcome {
                        healed: true,
                        step_completed: true,
                        result: Some(json!({
                            "healed": true,
                            "summary": secrets.redact(&outcome.summary),
                            "heal_steps": history.len(),
                            "model": secrets.redact(&outcome.audit.model),
                        })),
                    });
                }
                ActStepStatus::Failed => {
                    return Ok(RecoveryOutcome {
                        healed: false,
                        step_completed: false,
                        result: None,
                    });
                }
                ActStepStatus::Continue => {
                    let Some(action) = outcome.action else {
                        return Ok(RecoveryOutcome {
                            healed: false,
                            step_completed: false,
                            result: None,
                        });
                    };
                    let step_record = execute_heal_action(
                        action,
                        &session_kind,
                        capture.as_ref(),
                        ctx.registry,
                        sessions,
                        &secrets,
                    );
                    history.push(step_record);
                }
            }
        }

        Ok(RecoveryOutcome {
            healed: false,
            step_completed: false,
            result: None,
        })
    }
}

fn execute_heal_action(
    action: ActStepAction,
    session_kind: &str,
    capture: Option<&MaskedViewportCapture>,
    registry: &Registry,
    sessions: &mut Sessions,
    secrets: &Secrets,
) -> Value {
    match action {
        ActStepAction::Step { use_action, with } => {
            if is_ai_step(&use_action) {
                return json!({
                    "action": use_action,
                    "ok": false,
                    "error": "nested `ai.*` actions are not allowed during healing",
                });
            }
            let Some(def) = registry.get(&use_action) else {
                return json!({
                    "action": use_action,
                    "ok": false,
                    "error": format!("`{use_action}` is not a registered step"),
                });
            };
            if let Err(err) = def.validate_step(&with) {
                return json!({
                    "action": use_action,
                    "ok": false,
                    "error": secrets.redact(err.message()),
                });
            }
            match def.run(&with, sessions) {
                Ok(result) => json!({
                    "action": use_action,
                    "ok": true,
                    "result": secrets.redact_json(&result),
                }),
                Err(err) => json!({
                    "action": use_action,
                    "ok": false,
                    "error": secrets.redact(err.message()),
                }),
            }
        }
        ActStepAction::LocateClick {
            x,
            y,
            button,
            modifiers,
        } => {
            let Some((step_name, mut args)) = build_coord_click_step(session_kind, capture, x, y)
            else {
                return json!({
                    "action": "locate_click",
                    "ok": false,
                    "error": format!("no coordinate click step available for session `{session_kind}`"),
                });
            };
            if let Some(obj) = args.as_object_mut() {
                if let Some(btn) = button.as_deref() {
                    if step_name == "desktop.click" {
                        if btn != "middle" {
                            obj.insert("button".to_string(), json!(btn));
                        }
                    } else if step_name == "browser.click" {
                        match btn {
                            "double" => {
                                obj.insert("count".to_string(), json!(2));
                            }
                            "left" | "right" | "middle" => {
                                obj.insert("button".to_string(), json!(btn));
                            }
                            _ => {}
                        }
                    }
                }
                if !modifiers.is_empty() && step_name == "desktop.click" {
                    obj.insert("modifiers".to_string(), json!(modifiers));
                }
            }
            execute_heal_action(
                ActStepAction::Step {
                    use_action: step_name,
                    with: args,
                },
                session_kind,
                capture,
                registry,
                sessions,
                secrets,
            )
        }
        ActStepAction::LocateType { x, y, text } => {
            let click_res = execute_heal_action(
                ActStepAction::LocateClick {
                    x,
                    y,
                    button: None,
                    modifiers: Vec::new(),
                },
                session_kind,
                capture,
                registry,
                sessions,
                secrets,
            );
            if click_res.get("ok").and_then(Value::as_bool) != Some(true) {
                return click_res;
            }
            let Some((step_name, args)) = build_type_step(session_kind, &text) else {
                return json!({
                    "action": "locate_type",
                    "ok": false,
                    "error": format!("no text input step available for session `{session_kind}`"),
                });
            };
            execute_heal_action(
                ActStepAction::Step {
                    use_action: step_name,
                    with: args,
                },
                session_kind,
                capture,
                registry,
                sessions,
                secrets,
            )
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
            let Some((step_name, args)) = build_coord_drag_step(
                session_kind,
                capture,
                (from_x, from_y),
                (to_x, to_y),
                button.as_deref(),
                steps,
                duration_ms,
            ) else {
                return json!({
                    "action": "locate_drag",
                    "ok": false,
                    "error": format!("no coordinate drag step available for session `{session_kind}`"),
                });
            };
            execute_heal_action(
                ActStepAction::Step {
                    use_action: step_name,
                    with: args,
                },
                session_kind,
                capture,
                registry,
                sessions,
                secrets,
            )
        }
        ActStepAction::LocateHover { x, y } => {
            let Some((step_name, args)) = build_coord_hover_step(session_kind, capture, x, y)
            else {
                return json!({
                    "action": "locate_hover",
                    "ok": false,
                    "error": format!("no coordinate hover step available for session `{session_kind}`"),
                });
            };
            execute_heal_action(
                ActStepAction::Step {
                    use_action: step_name,
                    with: args,
                },
                session_kind,
                capture,
                registry,
                sessions,
                secrets,
            )
        }
        ActStepAction::LocateScroll {
            x,
            y,
            delta_x,
            delta_y,
        } => {
            let Some((step_name, args)) =
                build_coord_scroll_step(session_kind, capture, x, y, delta_x, delta_y)
            else {
                return json!({
                    "action": "locate_scroll",
                    "ok": false,
                    "error": format!("no coordinate scroll step available for session `{session_kind}`"),
                });
            };
            execute_heal_action(
                ActStepAction::Step {
                    use_action: step_name,
                    with: args,
                },
                session_kind,
                capture,
                registry,
                sessions,
                secrets,
            )
        }
    }
}

fn build_coord_click_step(
    session_kind: &str,
    capture: Option<&MaskedViewportCapture>,
    x: f64,
    y: f64,
) -> Option<(String, Value)> {
    match session_kind {
        "browser" => {
            let mut at = json!({ "x": x, "y": y });
            if let Some(cap) = capture
                && let Some(obj) = at.as_object_mut()
            {
                obj.insert(
                    "viewport".to_string(),
                    json!({ "width": cap.width, "height": cap.height }),
                );
            }
            Some(("browser.click".to_string(), json!({ "at": at })))
        }
        "desktop" => {
            let mut at = json!({ "x": x, "y": y });
            if let Some(cap) = capture
                && let Some(obj) = at.as_object_mut()
            {
                obj.insert(
                    "window".to_string(),
                    json!({ "width": cap.width, "height": cap.height }),
                );
            }
            Some(("desktop.click".to_string(), json!({ "at": at })))
        }
        "android" => Some(("android.tap".to_string(), json!({ "x": x, "y": y }))),
        "none" => None,
        other => Some((format!("{other}.tap"), json!({ "x": x, "y": y }))),
    }
}

fn build_coord_drag_step(
    session_kind: &str,
    capture: Option<&MaskedViewportCapture>,
    from: (f64, f64),
    to: (f64, f64),
    button: Option<&str>,
    steps: Option<u32>,
    duration_ms: Option<u64>,
) -> Option<(String, Value)> {
    let make_at = |x: f64, y: f64, key: &str| {
        let mut at = if key == "window" {
            json!({ "x": x.round() as i64, "y": y.round() as i64 })
        } else {
            json!({ "x": x, "y": y })
        };
        if let Some(cap) = capture
            && let Some(obj) = at.as_object_mut()
        {
            obj.insert(
                key.to_string(),
                json!({ "width": cap.width, "height": cap.height }),
            );
        }
        at
    };
    match session_kind {
        "browser" => Some((
            "browser.drag".to_string(),
            json!({
                "from": { "at": make_at(from.0, from.1, "viewport") },
                "to": { "at": make_at(to.0, to.1, "viewport") },
            }),
        )),
        "desktop" => {
            let mut args = json!({
                "from": { "at": make_at(from.0, from.1, "window") },
                "to": { "at": make_at(to.0, to.1, "window") },
            });
            if let Some(obj) = args.as_object_mut() {
                if let Some(btn) = button {
                    obj.insert("button".to_string(), json!(btn));
                }
                if let Some(st) = steps {
                    obj.insert("steps".to_string(), json!(st));
                }
                if let Some(ms) = duration_ms {
                    obj.insert("duration_ms".to_string(), json!(ms));
                }
            }
            Some(("desktop.drag".to_string(), args))
        }
        _ => None,
    }
}

fn build_coord_hover_step(
    session_kind: &str,
    capture: Option<&MaskedViewportCapture>,
    x: f64,
    y: f64,
) -> Option<(String, Value)> {
    match session_kind {
        "browser" => {
            let mut at = json!({ "x": x, "y": y });
            if let Some(cap) = capture
                && let Some(obj) = at.as_object_mut()
            {
                obj.insert(
                    "viewport".to_string(),
                    json!({ "width": cap.width, "height": cap.height }),
                );
            }
            Some(("browser.hover".to_string(), json!({ "at": at })))
        }
        "desktop" => {
            let mut at = json!({ "x": x.round() as i64, "y": y.round() as i64 });
            if let Some(cap) = capture
                && let Some(obj) = at.as_object_mut()
            {
                obj.insert(
                    "window".to_string(),
                    json!({ "width": cap.width, "height": cap.height }),
                );
            }
            Some(("desktop.hover".to_string(), json!({ "at": at })))
        }
        _ => None,
    }
}

fn build_coord_scroll_step(
    session_kind: &str,
    capture: Option<&MaskedViewportCapture>,
    x: f64,
    y: f64,
    delta_x: f64,
    delta_y: f64,
) -> Option<(String, Value)> {
    match session_kind {
        "browser" => {
            let mut at = json!({ "x": x, "y": y });
            if let Some(cap) = capture
                && let Some(obj) = at.as_object_mut()
            {
                obj.insert(
                    "viewport".to_string(),
                    json!({ "width": cap.width, "height": cap.height }),
                );
            }
            Some((
                "browser.scroll".to_string(),
                json!({ "at": at, "delta_x": delta_x, "delta_y": delta_y }),
            ))
        }
        "desktop" => {
            let mut at = json!({ "x": x.round() as i64, "y": y.round() as i64 });
            if let Some(cap) = capture
                && let Some(obj) = at.as_object_mut()
            {
                obj.insert(
                    "window".to_string(),
                    json!({ "width": cap.width, "height": cap.height }),
                );
            }
            Some((
                "desktop.scroll".to_string(),
                json!({ "at": at, "delta_x": delta_x, "delta_y": delta_y }),
            ))
        }
        _ => None,
    }
}

fn build_type_step(session_kind: &str, text: &str) -> Option<(String, Value)> {
    match session_kind {
        "browser" => Some(("browser.type".to_string(), json!({ "text": text }))),
        "desktop" => Some(("desktop.type".to_string(), json!({ "text": text }))),
        "android" => Some(("android.input_text".to_string(), json!({ "text": text }))),
        "none" => None,
        other => Some((format!("{other}.input_text"), json!({ "text": text }))),
    }
}

fn collect_visual_context(
    sessions: &mut Sessions,
    screenshot_opt: Option<bool>,
    step_name: &str,
) -> Result<(String, Option<Value>, Option<MaskedViewportCapture>), StepError> {
    let want_screenshot = screenshot_opt.unwrap_or(true);
    let snapshot_pair = sessions.collect_snapshot(None, None, None).ok().flatten();
    let capture_pair = if want_screenshot {
        sessions
            .collect_masked_viewport_capture()
            .map_err(StepError::Environment)?
    } else {
        None
    };

    if screenshot_opt == Some(true) && capture_pair.is_none() {
        return Err(StepError::Execution(format!(
            "`{step_name}` requested `screenshot: true`, but no active visual session is open"
        )));
    }

    let session_kind = capture_pair
        .as_ref()
        .map(|(k, _)| k.clone())
        .or_else(|| snapshot_pair.as_ref().map(|(k, _)| k.clone()))
        .unwrap_or_else(|| "none".to_string());
    Ok((
        session_kind,
        snapshot_pair.map(|(_, v)| v),
        capture_pair.map(|(_, c)| c),
    ))
}

fn hook_error_to_step_error(error: HookError, secrets: &Secrets) -> StepError {
    match error {
        HookError::Usage(msg) => StepError::InvalidArguments(secrets.redact(&msg)),
        HookError::Timeout(msg) => StepError::Timeout(secrets.redact(&msg)),
        HookError::Environment(msg) | HookError::InvalidOutput { message: msg, .. } => {
            StepError::Environment(secrets.redact(&msg))
        }
    }
}

fn step_error_to_problem(error: StepError) -> Problem {
    match error {
        StepError::InvalidArguments(message) => Problem {
            kind: ProblemKind::InvalidInput,
            message,
        },
        StepError::Environment(message) => Problem {
            kind: ProblemKind::Environment,
            message,
        },
        StepError::Timeout(message) => Problem {
            kind: ProblemKind::Timeout,
            message,
        },
        StepError::Execution(message) => Problem {
            kind: ProblemKind::Execution,
            message,
        },
    }
}

/// JSON Schema for `ai.judge` step arguments.
pub fn judge_args_schema() -> Value {
    json!({
        "$schema": crate::CASE_SCHEMA_DIALECT,
        "title": "ai.judge arguments",
        "type": "object",
        "additionalProperties": false,
        "required": ["rubric"],
        "properties": {
            "rubric": {
                "type": "string",
                "minLength": 1,
                "pattern": "\\S",
                "description": "Visual or semantic criterion evaluated against the current screen and/or evidence."
            },
            "screenshot": {
                "type": "boolean",
                "description": "Capture an input-masked screenshot from the active visual session. Defaults to true when a visual session is open."
            },
            "evidence": {
                "description": "Optional structured JSON or text evidence passed to the model."
            },
            "assert": {
                "type": "boolean",
                "default": true,
                "description": "Fail the step when the verdict is false. Set to false to assert on `$.pass` explicitly."
            },
            "timeout_ms": {
                "type": "integer",
                "minimum": 1,
                "description": "Maximum runtime for this model call in milliseconds."
            }
        }
    })
}

/// JSON Schema for `ai.extract` step arguments.
pub fn extract_args_schema() -> Value {
    json!({
        "$schema": crate::CASE_SCHEMA_DIALECT,
        "title": "ai.extract arguments",
        "type": "object",
        "additionalProperties": false,
        "required": ["query"],
        "properties": {
            "query": {
                "type": "string",
                "minLength": 1,
                "pattern": "\\S",
                "description": "Natural-language description of the structured data to extract from the current screen and/or evidence."
            },
            "schema": {
                "type": "object",
                "description": "Optional JSON Schema describing the expected shape of `$.data`."
            },
            "screenshot": {
                "type": "boolean",
                "description": "Capture an input-masked screenshot from the active visual session. Defaults to true when a visual session is open."
            },
            "evidence": {
                "description": "Optional structured JSON or text evidence passed to the model."
            },
            "timeout_ms": {
                "type": "integer",
                "minimum": 1,
                "description": "Maximum runtime for this model call in milliseconds."
            }
        }
    })
}

/// Validates `ai.judge` arguments against [`judge_args_schema`].
pub fn validate_judge_args(args: &Value) -> Result<(), String> {
    let Some(obj) = args.as_object() else {
        return Err("arguments must be a mapping".to_string());
    };
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "rubric" | "screenshot" | "evidence" | "assert" | "timeout_ms"
        ) {
            return Err(format!("unknown argument `{key}`"));
        }
    }
    match obj.get("rubric") {
        Some(Value::String(s)) if !s.trim().is_empty() => {}
        Some(Value::String(_)) => return Err("`rubric` must not be blank".to_string()),
        Some(_) => return Err("`rubric` must be a non-empty string".to_string()),
        None => return Err("missing required argument `rubric`".to_string()),
    }
    if let Some(flag) = obj.get("screenshot")
        && !flag.is_boolean()
    {
        return Err("`screenshot` must be a boolean".to_string());
    }
    if let Some(flag) = obj.get("assert")
        && !flag.is_boolean()
    {
        return Err("`assert` must be a boolean".to_string());
    }
    if let Some(ms) = obj.get("timeout_ms") {
        match ms.as_u64() {
            Some(v) if v >= 1 => {}
            _ => return Err("`timeout_ms` must be a positive integer (>= 1)".to_string()),
        }
    }
    Ok(())
}

/// Validates `ai.extract` arguments against [`extract_args_schema`].
pub fn validate_extract_args(args: &Value) -> Result<(), String> {
    let Some(obj) = args.as_object() else {
        return Err("arguments must be a mapping".to_string());
    };
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "query" | "schema" | "screenshot" | "evidence" | "timeout_ms"
        ) {
            return Err(format!("unknown argument `{key}`"));
        }
    }
    match obj.get("query") {
        Some(Value::String(s)) if !s.trim().is_empty() => {}
        Some(Value::String(_)) => return Err("`query` must not be blank".to_string()),
        Some(_) => return Err("`query` must be a non-empty string".to_string()),
        None => return Err("missing required argument `query`".to_string()),
    }
    if let Some(schema) = obj.get("schema")
        && !schema.is_object()
    {
        return Err("`schema` must be a JSON object".to_string());
    }
    if let Some(flag) = obj.get("screenshot")
        && !flag.is_boolean()
    {
        return Err("`screenshot` must be a boolean".to_string());
    }
    if let Some(ms) = obj.get("timeout_ms") {
        match ms.as_u64() {
            Some(v) if v >= 1 => {}
            _ => return Err("`timeout_ms` must be a positive integer (>= 1)".to_string()),
        }
    }
    Ok(())
}

fn ai_lint_warnings(_args: &Value) -> Vec<String> {
    vec![ALLOW_AI_WARNING.to_string()]
}

fn refuse_without_allow_ai(_args: &Value, _sessions: &mut Sessions) -> Result<Value, StepError> {
    Err(StepError::InvalidArguments(ALLOW_AI_WARNING.to_string()))
}

/// Registers schema-only `ai.judge` and `ai.extract` steps for `da schema` and
/// `da lint` (refusing execution unless activated by `--allow-ai`).
pub fn register_schema_steps(registry: &mut Registry) -> Result<(), String> {
    registry.register(StepDefinition {
        name: STEP_AI_JUDGE,
        description: "Evaluates a visual or semantic rubric via an opt-in model (`da run --allow-ai`).",
        args_schema: judge_args_schema(),
        validate: validate_judge_args,
        check_retry: allow_retry,
        lint_warnings: ai_lint_warnings,
        run: refuse_without_allow_ai,
    })?;
    registry.register(StepDefinition {
        name: STEP_AI_EXTRACT,
        description: "Extracts structured JSON data via an opt-in model (`da run --allow-ai`).",
        args_schema: extract_args_schema(),
        validate: validate_extract_args,
        check_retry: allow_retry,
        lint_warnings: ai_lint_warnings,
        run: refuse_without_allow_ai,
    })?;
    Ok(())
}

/// Activates live `ai.judge` and `ai.extract` steps bound to `runtime` inside `registry`.
pub fn register_active_steps(
    registry: &mut Registry,
    runtime: Arc<RunAiRuntime>,
) -> Result<(), String> {
    let judge_rt = Arc::clone(&runtime);
    registry.register_or_replace_dynamic(DynamicStepDefinition {
        name: STEP_AI_JUDGE.to_string(),
        description:
            "Evaluates a visual or semantic rubric via an opt-in model (`da run --allow-ai`)."
                .to_string(),
        args_schema: judge_args_schema(),
        validate: Arc::new(|args| validate_judge_args(args).map_err(StepError::InvalidArguments)),
        validate_session: None,
        check_retry: Arc::new(allow_retry),
        lint_warnings: Arc::new(ai_lint_warnings),
        run: Arc::new(move |args, sessions| judge_rt.run_judge(args, sessions)),
    })?;

    let extract_rt = runtime;
    registry.register_or_replace_dynamic(DynamicStepDefinition {
        name: STEP_AI_EXTRACT.to_string(),
        description: "Extracts structured JSON data via an opt-in model (`da run --allow-ai`)."
            .to_string(),
        args_schema: extract_args_schema(),
        validate: Arc::new(|args| validate_extract_args(args).map_err(StepError::InvalidArguments)),
        validate_session: None,
        check_retry: Arc::new(allow_retry),
        lint_warnings: Arc::new(ai_lint_warnings),
        run: Arc::new(move |args, sessions| extract_rt.run_extract(args, sessions)),
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_failure_parses_known_values_and_rejects_unknown() {
        assert_eq!(
            RunOnFailure::parse("fail").expect("fail"),
            RunOnFailure::Fail
        );
        assert_eq!(
            RunOnFailure::parse("ai-heal").expect("ai-heal"),
            RunOnFailure::AiHeal
        );
        assert_eq!(
            RunOnFailure::parse("AI_HEAL").expect("AI_HEAL"),
            RunOnFailure::AiHeal
        );
        assert!(RunOnFailure::parse("forever").is_err());
    }

    #[test]
    fn validators_enforce_required_fields_and_bounds() {
        assert!(validate_judge_args(&json!({"rubric": "Shows red badge"})).is_ok());
        assert!(validate_judge_args(&json!({"rubric": "   "})).is_err());
        assert!(validate_judge_args(&json!({"rubric": "ok", "timeout_ms": 0})).is_err());
        assert!(validate_judge_args(&json!({"rubric": "ok", "extra": 1})).is_err());

        assert!(validate_extract_args(&json!({"query": "Extract price"})).is_ok());
        assert!(validate_extract_args(&json!({"query": ""})).is_err());
        assert!(validate_extract_args(&json!({"query": "x", "schema": []})).is_err());
        assert!(validate_extract_args(&json!({"query": "x", "timeout_ms": 0})).is_err());
    }

    #[test]
    fn runtime_enforces_hard_max_calls_budget_and_aggregates_usage() {
        let rt = RunAiRuntime::new(
            RunAiConfig {
                model_hook: None,
                model: None,
                timeout_ms: 1000,
                max_calls: 2,
                heal_max_steps: 2,
                coord_mode: CoordMode::Auto,
            },
            Secrets::new(),
        );
        assert_eq!(rt.reserve_call().expect("call 1"), 1);
        assert_eq!(rt.reserve_call().expect("call 2"), 2);
        let err = rt.reserve_call().expect_err("call 3 must exceed budget");
        assert!(err.message().contains("--ai-max-calls"));

        rt.record_usage(Some(
            &json!({"prompt_tokens": 120, "completion_tokens": 30}),
        ));
        rt.record_usage(Some(
            &json!({"input_tokens": 80, "output_tokens": 20, "total_tokens": 100}),
        ));
        assert_eq!(
            rt.usage_totals(),
            UsageTotals {
                calls: 2,
                input_tokens: 200,
                output_tokens: 50,
                total_tokens: 250,
            }
        );
    }
}

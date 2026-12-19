//! Standalone source-level locator repair (`da repair`).
//!
//! Keeps `da run` 100% model-free while giving engineers an explicit, auditable
//! repair workflow when UI locators drift. `da repair` executes a case
//! step-by-step against the live target, patches **only** broken locator fields
//! on locator-bearing UI steps (never assertions or non-locator arguments), and
//! gates every repaired YAML through `da lint --against`
//! ([`crate::core::strength::compare_strength`]) plus a fresh zero-token
//! [`crate::core::runner::run`] verification pass before writing to disk.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Map, Value, json};

use crate::core::case::{self, Case, DEFAULT_RETRY_INTERVAL_MS, Expectation, LoadedCase, Step};
use crate::core::events::EventBus;
use crate::core::filter::Filters;
use crate::core::paths;
use crate::core::registry::{Registry, StepError};
use crate::core::report::{CaseStatus, Problem, ProblemKind, RunOutcome};
use crate::core::runner::{self, CaseStepRunner};
use crate::core::secrets::Secrets;
use crate::core::session::{MaskedSomMark, MaskedViewportCapture, Sessions, SynthesizedTarget};
use crate::core::strength::{self, StrengthCheck, StrengthFinding};
use crate::exit::ExitCode;
use crate::session::export::{
    format_inline_or_block, format_key, format_scalar_string, write_yaml_value,
};
use crate::session::model_hook::{
    self, BuiltinModelSpec, CoordMode, LocateOutcome, LocateParams, LocatedPoint, ModelAudit,
    ModelHookSpec, SelectRefParams, merge_usage,
};
use crate::session::{
    ModelBackend, build_at_value, compute_deep_think_crop, invoke_locate, invoke_select_ref,
    map_deep_think_stage2, resolve_standalone_model_backend, should_run_deep_think_stage2,
};

/// Default upper bound on repaired locator targets per `da repair` invocation.
pub const DEFAULT_MAX_REPAIRS: usize = 5;

/// Default timeout for each quick drag-endpoint probe, in milliseconds.
const DRAG_PROBE_TIMEOUT_MS: u64 = 150;

/// Inputs for one standalone `da repair` run.
#[derive(Debug, Clone)]
pub struct RepairRequest {
    /// Path to the case YAML file to repair.
    pub case_path: PathBuf,
    /// Expanded variable overrides from `--vars-file` and `--var` (never persisted into YAML).
    pub var_overrides: Vec<(String, String)>,
    /// Sorted variable names overridden from CLI sources.
    pub overridden_vars: Vec<String>,
    /// Optional destination file for the repaired YAML.
    pub out: Option<PathBuf>,
    /// Rewrite `case_path` in place after all verification gates pass.
    pub in_place: bool,
    /// Force dry-run output without writing any file.
    pub dry_run: bool,
    /// Maximum number of locator repairs allowed in one run.
    pub max_repairs: usize,
    /// Per-call model timeout in milliseconds.
    pub timeout_ms: u64,
    /// Run a fresh zero-token `da run` replay after `da lint --against` passes.
    pub verify: bool,
    /// Enable Set-of-Mark overlays on visual fallback locating.
    pub som: bool,
    /// Enable two-stage zoomed crop refinement on visual fallback locating.
    pub deep_think: bool,
    /// Optional external JSON-RPC 2.0 model hook override.
    pub model_hook: Option<ModelHookSpec>,
    /// Optional built-in `genai` model specification override.
    pub model: Option<BuiltinModelSpec>,
    /// Optional coordinate mode override for visual fallback locating.
    pub coord_mode: Option<CoordMode>,
}

/// Result of one `da repair` run ready for `--output text` or `--output json`.
#[derive(Debug, Clone)]
pub struct RepairOutcome {
    /// Process exit code matching `da` conventions.
    pub exit_code: ExitCode,
    /// Redacted structured JSON report.
    pub payload: Value,
    /// Redacted human-readable text report.
    pub text: String,
}

/// Which locator slot on a step is being repaired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetSlot {
    Single,
    DragFrom,
    DragTo,
}

impl TargetSlot {
    fn as_str(self) -> Option<&'static str> {
        match self {
            Self::Single => None,
            Self::DragFrom => Some("from"),
            Self::DragTo => Some("to"),
        }
    }
}

/// Recorded audit details for one applied locator patch.
#[derive(Debug, Clone)]
struct RepairRecord {
    phase: &'static str,
    step_index: usize,
    action: String,
    slot: TargetSlot,
    old_locator: Value,
    new_locator: Value,
    strategy: &'static str,
    fragile: bool,
    audit: ModelAudit,
}

impl RepairRecord {
    fn to_json(&self, secrets: &Secrets) -> Value {
        let mut entry = json!({
            "phase": self.phase,
            "step_index": self.step_index + 1,
            "action": self.action,
            "old_locator": secrets.redact_json(&self.old_locator),
            "new_locator": secrets.redact_json(&self.new_locator),
            "strategy": self.strategy,
            "fragile": self.fragile,
            "model": secrets.redact(&self.audit.model),
            "latency_ms": self.audit.latency_ms,
        });
        if let Some(side) = self.slot.as_str() {
            entry["endpoint"] = Value::String(side.to_string());
        }
        if let Some(confidence) = self.audit.confidence {
            entry["confidence"] = json!(confidence);
        }
        if let Some(usage) = &self.audit.usage {
            entry["usage"] = secrets.redact_json(usage);
        }
        if let Some(trace_id) = &self.audit.trace_id {
            entry["trace_id"] = Value::String(secrets.redact(trace_id));
        }
        entry
    }
}

/// A synthesized replacement locator from either snapshot `select_ref` or visual `locate`.
struct CandidateLocator {
    locator: Value,
    fragile: bool,
    strategy: &'static str,
    audit: ModelAudit,
}

/// Outcome of applying and executing one candidate replacement locator.
enum CandidateAttempt {
    Applied(Box<RepairRecord>, Option<Problem>),
    Rejected(String),
}

/// Runs standalone locator repair, enforces `da lint --against` and optional
/// zero-token replay verification, and writes the repaired YAML only after all
/// gates succeed.
pub fn run_repair(req: RepairRequest, registry: &Registry, secrets: &mut Secrets) -> RepairOutcome {
    if let Err(outcome) = validate_request(&req) {
        return outcome;
    }

    let backend = match resolve_standalone_model_backend(
        req.model_hook.as_ref(),
        req.model.as_ref(),
        secrets,
    ) {
        Ok(backend) => backend,
        Err((code, kind, message)) => {
            return failure_outcome(&req, code, kind, message, &[], &[], secrets);
        }
    };

    let coord_mode = req
        .coord_mode
        .or(match &backend {
            ModelBackend::Builtin(spec) => spec.coord_mode,
            ModelBackend::Hook(_) => None,
        })
        .unwrap_or(CoordMode::Auto);

    let raw_loaded = match case::load_file(&req.case_path) {
        Ok(loaded) => loaded,
        Err(error) => {
            return failure_outcome(
                &req,
                ExitCode::InvalidCase,
                error.kind.as_str(),
                format!("{}: {}", paths::display(&error.file), error.message),
                &[],
                &[],
                secrets,
            );
        }
    };

    let baseline_loaded = match prepare_executable_case(
        &raw_loaded,
        &req.var_overrides,
        &req.overridden_vars,
        secrets,
    ) {
        Ok(loaded) => loaded,
        Err(message) => {
            return failure_outcome(
                &req,
                ExitCode::InvalidCase,
                "invalid_input",
                message,
                &[],
                &[],
                secrets,
            );
        }
    };

    let preflight_errors =
        runner::preflight(std::slice::from_ref(&baseline_loaded), registry, secrets);
    if !preflight_errors.is_empty() {
        let code = crate::core::report::rejected_exit_code(&preflight_errors);
        let summary = preflight_errors
            .iter()
            .map(|err| format!("{}: {}", paths::display(&err.file), err.message))
            .collect::<Vec<_>>()
            .join("\n");
        return failure_outcome(&req, code, "invalid_input", summary, &[], &[], secrets);
    }

    let mut repaired_raw_case = raw_loaded.case.clone();
    let mut repairs: Vec<RepairRecord> = Vec::new();
    let mut model_calls: usize = 0;

    let mut step_runner = match CaseStepRunner::start(&baseline_loaded, registry, secrets) {
        Ok(runner) => runner,
        Err(problem) => {
            return failure_outcome(
                &req,
                exit_code_for_problem(&problem),
                problem.kind.as_str(),
                problem.message,
                &[],
                &[],
                secrets,
            );
        }
    };

    let main_result = repair_step_phase(
        "steps",
        0,
        &mut repaired_raw_case.steps,
        &repaired_raw_case.name,
        &mut step_runner,
        registry,
        &backend,
        coord_mode,
        &req,
        &mut repairs,
        &mut model_calls,
        secrets,
    );

    // Always run `finally` cleanup steps before closing sessions, matching `da run`.
    let finally_result = if main_result.is_ok() {
        repair_step_phase(
            "finally",
            repaired_raw_case.steps.len(),
            &mut repaired_raw_case.finally,
            &repaired_raw_case.name,
            &mut step_runner,
            registry,
            &backend,
            coord_mode,
            &req,
            &mut repairs,
            &mut model_calls,
            secrets,
        )
    } else {
        let offset = repaired_raw_case.steps.len();
        for (idx, step) in repaired_raw_case.finally.iter().enumerate() {
            let _ = step_runner.run_step(offset + idx, step, secrets);
        }
        Ok(())
    };

    let close_errors = step_runner.close();

    if let Err((code, kind, message)) = main_result.and(finally_result) {
        return failure_outcome(&req, code, kind, message, &repairs, &[], secrets);
    }

    if !close_errors.is_empty() {
        return failure_outcome(
            &req,
            ExitCode::Environment,
            "environment",
            format!(
                "could not close repair sessions: {}",
                close_errors.join("; ")
            ),
            &repairs,
            &[],
            secrets,
        );
    }

    let is_dry_run = req.dry_run || (!req.in_place && req.out.is_none());

    // Fast path: case already passed without needing any locator repair.
    if repairs.is_empty() {
        let mut wrote = false;
        let mut output_path: Option<PathBuf> = None;
        if let Some(dest) = &req.out {
            let source_bytes = match fs::read(&req.case_path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    return failure_outcome(
                        &req,
                        ExitCode::Environment,
                        "environment",
                        format!(
                            "could not read `{}` to copy unchanged case: {error}",
                            paths::display(&req.case_path)
                        ),
                        &repairs,
                        &[],
                        secrets,
                    );
                }
            };
            if let Err(message) = write_output_bytes(dest, &source_bytes) {
                return failure_outcome(
                    &req,
                    ExitCode::Environment,
                    "environment",
                    message,
                    &repairs,
                    &[],
                    secrets,
                );
            }
            wrote = true;
            output_path = Some(dest.clone());
        }
        let payload = json!({
            "ok": true,
            "status": "unchanged",
            "case": paths::display(&req.case_path),
            "case_name": repaired_raw_case.name,
            "dry_run": is_dry_run,
            "wrote": wrote,
            "output_path": output_path.as_ref().map(|p| paths::display(p)),
            "total_repairs": 0,
            "model_calls": model_calls,
            "repairs": [],
            "lint_against_passed": true,
            "lint_findings": [],
            "verified_zero_token": true,
        });
        let text = format!(
            "da repair: `{}` already passed with 0 locator repairs needed (0 model calls).\n",
            paths::display(&req.case_path)
        );
        return RepairOutcome {
            exit_code: ExitCode::Success,
            payload: secrets.redact_json(&payload),
            text: secrets.redact(&text),
        };
    }

    // Serialize repaired AST (with original unexpanded `vars:` and `${env:...}` placeholders).
    let repaired_yaml = match serialize_case_yaml(&repaired_raw_case) {
        Ok(yaml) => yaml,
        Err(message) => {
            return failure_outcome(
                &req,
                ExitCode::Environment,
                "environment",
                message,
                &repairs,
                &[],
                secrets,
            );
        }
    };

    // Gate 1a: Parse back and run full `runner::preflight`.
    let candidate_raw = match case::parse(&repaired_yaml) {
        Ok(parsed) => LoadedCase::new(req.case_path.clone(), parsed),
        Err(error) => {
            return failure_outcome(
                &req,
                ExitCode::TestFailure,
                "invalid_repair",
                format!("internal error: serialized repaired YAML failed to parse: {error}"),
                &repairs,
                &[],
                secrets,
            );
        }
    };
    let candidate_loaded = match prepare_executable_case(
        &candidate_raw,
        &req.var_overrides,
        &req.overridden_vars,
        secrets,
    ) {
        Ok(loaded) => loaded,
        Err(message) => {
            return failure_outcome(
                &req,
                ExitCode::TestFailure,
                "invalid_repair",
                message,
                &repairs,
                &[],
                secrets,
            );
        }
    };

    let candidate_preflight =
        runner::preflight(std::slice::from_ref(&candidate_loaded), registry, secrets);
    if !candidate_preflight.is_empty() {
        let detail = candidate_preflight
            .iter()
            .map(|err| err.message.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        return failure_outcome(
            &req,
            ExitCode::TestFailure,
            "preflight_rejected",
            format!("repaired case failed `da lint` preflight: {detail}"),
            &repairs,
            &[],
            secrets,
        );
    }

    // Gate 1b: Mandatory static `da lint --against` anti-Goodhart verification.
    let single_input = std::slice::from_ref(&req.case_path);
    let lint_findings = strength::compare_strength(
        &StrengthCheck {
            baseline_inputs: single_input,
            baseline_cases: std::slice::from_ref(&baseline_loaded),
            candidate_inputs: single_input,
            candidate_cases: std::slice::from_ref(&candidate_loaded),
            baseline_hooks: &[],
            candidate_hooks: &[],
            registry,
            filters: &Filters::default(),
            acknowledged: false,
        },
        secrets,
    );
    if !lint_findings.is_empty() {
        let summary = lint_findings
            .iter()
            .map(|finding| format!("[{}] {}", finding.kind, finding.message))
            .collect::<Vec<_>>()
            .join("; ");
        return failure_outcome(
            &req,
            ExitCode::TestFailure,
            "strength_weakened",
            format!("repaired case refused by `da lint --against`: {summary}"),
            &repairs,
            &lint_findings,
            secrets,
        );
    }

    // Gate 2: Fresh zero-token deterministic replay verification via `core::runner::run`.
    let mut verify_duration_ms: Option<u64> = None;
    let verified_zero_token = if req.verify {
        let started = Instant::now();
        let outcome = runner::run(
            std::slice::from_ref(&candidate_loaded),
            registry,
            &EventBus::new(),
            None,
            &Filters::default(),
            secrets,
            1,
        );
        verify_duration_ms = Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        match outcome {
            RunOutcome::Completed(report)
                if report
                    .cases
                    .first()
                    .is_some_and(|case_report| case_report.status == CaseStatus::Passed) =>
            {
                true
            }
            RunOutcome::Completed(report) => {
                let err_msg = report
                    .cases
                    .first()
                    .and_then(|case_report| case_report.error.as_ref())
                    .map(|problem| problem.message.clone())
                    .unwrap_or_else(|| "case did not pass".to_string());
                return failure_outcome(
                    &req,
                    ExitCode::TestFailure,
                    "verification_failed",
                    format!(
                        "repaired case passed `da lint --against` but failed fresh zero-token `da run` verification: {err_msg}"
                    ),
                    &repairs,
                    &[],
                    secrets,
                );
            }
            RunOutcome::Rejected { errors } => {
                let detail = errors
                    .iter()
                    .map(|err| err.message.as_str())
                    .collect::<Vec<_>>()
                    .join("; ");
                return failure_outcome(
                    &req,
                    ExitCode::TestFailure,
                    "verification_failed",
                    format!("repaired case rejected during verification: {detail}"),
                    &repairs,
                    &[],
                    secrets,
                );
            }
            RunOutcome::NoMatch { message } => {
                return failure_outcome(
                    &req,
                    ExitCode::TestFailure,
                    "verification_failed",
                    message,
                    &repairs,
                    &[],
                    secrets,
                );
            }
        }
    } else {
        false
    };

    // Only write to disk after ALL gates pass.
    let destination = if req.in_place {
        Some(req.case_path.clone())
    } else if !req.dry_run {
        req.out.clone()
    } else {
        None
    };

    let wrote = if let Some(dest) = &destination {
        if let Err(message) = write_output_bytes(dest, repaired_yaml.as_bytes()) {
            return failure_outcome(
                &req,
                ExitCode::Environment,
                "environment",
                message,
                &repairs,
                &[],
                secrets,
            );
        }
        true
    } else {
        false
    };

    let repair_items: Vec<Value> = repairs.iter().map(|r| r.to_json(secrets)).collect();
    let total_usage = aggregate_usage(&repairs);
    let mut payload = json!({
        "ok": true,
        "status": "repaired",
        "case": paths::display(&req.case_path),
        "case_name": repaired_raw_case.name,
        "dry_run": is_dry_run,
        "wrote": wrote,
        "output_path": destination.as_ref().map(|p| paths::display(p)),
        "total_repairs": repairs.len(),
        "model_calls": model_calls,
        "repairs": repair_items,
        "lint_against_passed": true,
        "lint_findings": [],
        "verified_zero_token": verified_zero_token,
        "yaml": repaired_yaml,
    });
    if let Some(ms) = verify_duration_ms {
        payload["verify_duration_ms"] = json!(ms);
    }
    if let Some(usage) = total_usage {
        payload["usage"] = secrets.redact_json(&usage);
    }

    let text = render_success_text(
        &req.case_path,
        destination.as_deref(),
        is_dry_run,
        &repairs,
        model_calls,
        verified_zero_token,
        verify_duration_ms,
        &repaired_yaml,
        secrets,
    );

    RepairOutcome {
        exit_code: ExitCode::Success,
        payload: secrets.redact_json(&payload),
        text: secrets.redact(&text),
    }
}

fn validate_request(req: &RepairRequest) -> Result<(), RepairOutcome> {
    if req.max_repairs == 0 {
        return Err(usage_outcome(req, "`--max-repairs` must be at least 1"));
    }
    if req.timeout_ms == 0 {
        return Err(usage_outcome(req, "`--timeout-ms` must be at least 1"));
    }
    if req.in_place && req.out.is_some() {
        return Err(usage_outcome(
            req,
            "pass either `--in-place` or `--out <FILE>`, not both",
        ));
    }
    if req.dry_run && (req.in_place || req.out.is_some()) {
        return Err(usage_outcome(
            req,
            "`--dry-run` cannot be combined with `--in-place` or `--out`",
        ));
    }
    Ok(())
}

fn usage_outcome(req: &RepairRequest, message: &str) -> RepairOutcome {
    let secrets = Secrets::new();
    failure_outcome(
        req,
        ExitCode::Usage,
        "usage",
        message.to_string(),
        &[],
        &[],
        &secrets,
    )
}

fn prepare_executable_case(
    raw: &LoadedCase,
    var_overrides: &[(String, String)],
    overridden_vars: &[String],
    secrets: &mut Secrets,
) -> Result<LoadedCase, String> {
    let mut loaded = raw.clone();
    case::expand_vars(&mut loaded.case.vars, secrets)?;
    for (name, value) in var_overrides {
        loaded.case.vars.insert(name.clone(), value.clone());
    }
    loaded.overridden_vars = overridden_vars.to_vec();
    Ok(loaded)
}

#[allow(
    clippy::too_many_arguments,
    reason = "step-phase repair loop carries phase metadata, runner state, model config, and accumulated repairs"
)]
fn repair_step_phase(
    phase: &'static str,
    index_offset: usize,
    steps: &mut [Step],
    case_name: &str,
    step_runner: &mut CaseStepRunner<'_>,
    registry: &Registry,
    backend: &ModelBackend,
    coord_mode: CoordMode,
    req: &RepairRequest,
    repairs: &mut Vec<RepairRecord>,
    model_calls: &mut usize,
    secrets: &mut Secrets,
) -> Result<(), (ExitCode, &'static str, String)> {
    for (idx, step) in steps.iter_mut().enumerate() {
        let abs_index = index_offset + idx;
        let (_report, problem) = step_runner.run_step(abs_index, step, secrets);
        let Some(mut active_problem) = problem else {
            continue;
        };

        let max_attempts_this_step = if step.action == "browser.drag" { 2 } else { 1 };
        let mut repaired_slots: Vec<TargetSlot> = Vec::new();

        for _attempt in 0..max_attempts_this_step {
            match active_problem.kind {
                ProblemKind::Assertion => {
                    return Err((
                        ExitCode::TestFailure,
                        "assertion_failed",
                        format!(
                            "{phase} step {} (`{}`) failed an assertion ({}), not a locator lookup; `da repair` only patches broken locators",
                            idx + 1,
                            step.action,
                            active_problem.message
                        ),
                    ));
                }
                ProblemKind::Execution | ProblemKind::Timeout => {}
                other => {
                    return Err((
                        exit_code_for_problem(&active_problem),
                        other.as_str(),
                        format!(
                            "{phase} step {} (`{}`) failed with non-repairable error: {}",
                            idx + 1,
                            step.action,
                            active_problem.message
                        ),
                    ));
                }
            }

            if !is_repairable_locator_step(&step.action, &step.args) {
                return Err((
                    ExitCode::TestFailure,
                    "not_locator_step",
                    format!(
                        "{phase} step {} (`{}`) is not a locator-bearing UI step and cannot be repaired: {}",
                        idx + 1,
                        step.action,
                        active_problem.message
                    ),
                ));
            }

            if repairs.len() >= req.max_repairs {
                return Err((
                    ExitCode::TestFailure,
                    "max_repairs_exceeded",
                    format!(
                        "reached `--max-repairs {}` while attempting to repair {phase} step {} (`{}`)",
                        req.max_repairs,
                        idx + 1,
                        step.action
                    ),
                ));
            }

            let slot = choose_target_slot(
                step,
                &active_problem.message,
                &repaired_slots,
                step_runner,
                registry,
                secrets,
            );
            repaired_slots.push(slot);

            let (record, next_problem) = repair_single_slot(
                phase,
                idx,
                abs_index,
                slot,
                step,
                case_name,
                &active_problem.message,
                step_runner,
                registry,
                backend,
                coord_mode,
                req,
                model_calls,
                secrets,
            )?;

            repairs.push(record);

            match next_problem {
                None => break,
                Some(prob) => {
                    if step.action == "browser.drag" && repaired_slots.len() < 2 {
                        active_problem = prob;
                        continue;
                    }
                    return Err((
                        exit_code_for_problem(&prob),
                        prob.kind.as_str(),
                        format!(
                            "repaired {phase} step {} (`{}`) still failed: {}",
                            idx + 1,
                            step.action,
                            prob.message
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "single-slot repair needs step context, runner, model config, and redaction secrets"
)]
fn repair_single_slot(
    phase: &'static str,
    idx: usize,
    abs_index: usize,
    slot: TargetSlot,
    step: &mut Step,
    case_name: &str,
    failure_message: &str,
    step_runner: &mut CaseStepRunner<'_>,
    registry: &Registry,
    backend: &ModelBackend,
    coord_mode: CoordMode,
    req: &RepairRequest,
    model_calls: &mut usize,
    secrets: &mut Secrets,
) -> Result<(RepairRecord, Option<Problem>), (ExitCode, &'static str, String)> {
    let old_locator = extract_locator_descriptor_for_slot(&step.action, &step.args, slot);
    let original_used_at = slot_uses_at(&step.args, slot);
    let query = build_repair_query(
        case_name,
        &step.action,
        slot,
        &old_locator,
        failure_message,
        secrets,
    );

    // Stage A: Snapshot `select_ref` -> `synthesize_ref` (text-only, token-efficient).
    let stage_a_error: Option<String> = match try_snapshot_repair(
        &step.action,
        &query,
        step_runner.sessions_mut(),
        backend,
        req.timeout_ms,
        model_calls,
        secrets,
    ) {
        Ok(Some(candidate)) => {
            match try_apply_and_execute_candidate(
                phase,
                idx,
                abs_index,
                slot,
                step,
                &old_locator,
                candidate,
                step_runner,
                registry,
                secrets,
            )? {
                CandidateAttempt::Applied(record, next_problem) => {
                    return Ok((*record, next_problem));
                }
                CandidateAttempt::Rejected(reason) => Some(reason),
            }
        }
        Ok(None) => Some("no addressable snapshot candidates available".to_string()),
        Err((code, kind, message)) => {
            if matches!(code, ExitCode::Timeout | ExitCode::Usage) {
                return Err((code, kind, message));
            }
            Some(message)
        }
    };

    // Stage B: Visual grounding fallback (`locate`, with optional `--som` / `--deep-think`).
    let visual_candidate = try_visual_repair(
        &query,
        original_used_at,
        step_runner.sessions_mut(),
        backend,
        coord_mode,
        req.som,
        req.deep_think,
        req.timeout_ms,
        model_calls,
        secrets,
    )
    .map_err(|(code, kind, message)| {
        let combined = match &stage_a_error {
            Some(prev) => format!("{message} (after snapshot stage: {prev})"),
            None => message,
        };
        (code, kind, combined)
    })?;

    match try_apply_and_execute_candidate(
        phase,
        idx,
        abs_index,
        slot,
        step,
        &old_locator,
        visual_candidate,
        step_runner,
        registry,
        secrets,
    )? {
        CandidateAttempt::Applied(record, next_problem) => Ok((*record, next_problem)),
        CandidateAttempt::Rejected(reason) => Err((
            ExitCode::TestFailure,
            "repair_failed",
            format!(
                "could not repair {phase} step {} (`{}`): {reason}",
                idx + 1,
                step.action
            ),
        )),
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "applies, validates, and executes one candidate locator while preserving rollback on failure"
)]
fn try_apply_and_execute_candidate(
    phase: &'static str,
    idx: usize,
    abs_index: usize,
    slot: TargetSlot,
    step: &mut Step,
    old_locator: &Value,
    candidate: CandidateLocator,
    step_runner: &mut CaseStepRunner<'_>,
    registry: &Registry,
    secrets: &mut Secrets,
) -> Result<CandidateAttempt, (ExitCode, &'static str, String)> {
    // Refuse leaking any registered secret value into a synthesized locator.
    if secrets.redact_json(&candidate.locator) != candidate.locator {
        return Err((
            ExitCode::TestFailure,
            "secret_in_locator",
            format!(
                "refused synthesized locator for {phase} step {} (`{}`) because it contains a registered secret value",
                idx + 1,
                step.action
            ),
        ));
    }

    if candidate.locator == *old_locator {
        return Ok(CandidateAttempt::Rejected(
            "candidate matched the same failing locator".to_string(),
        ));
    }

    let patched_args = match patch_step_locator(&step.action, &step.args, slot, &candidate.locator)
    {
        Ok(args) => args,
        Err(err) => return Ok(CandidateAttempt::Rejected(format!("patch failed: {err}"))),
    };

    // Validate interpolated patched args against the step definition before executing.
    let Some(definition) = registry.get(&step.action) else {
        return Ok(CandidateAttempt::Rejected(format!(
            "unregistered step `{}`",
            step.action
        )));
    };
    let expanded = match case::interpolate(&patched_args, step_runner.vars(), secrets) {
        Ok(val) => val,
        Err(err) => {
            return Ok(CandidateAttempt::Rejected(format!(
                "variable interpolation failed: {}",
                err.message
            )));
        }
    };
    if let Err(err) = definition.validate(&expanded) {
        return Ok(CandidateAttempt::Rejected(format!(
            "patched step failed schema validation: {err}"
        )));
    }

    let mut trial_step = step.clone();
    trial_step.args = patched_args;

    let (_report, problem) = step_runner.run_step(abs_index, &trial_step, secrets);
    match problem {
        None => {
            step.args = trial_step.args;
            let record = RepairRecord {
                phase,
                step_index: idx,
                action: step.action.clone(),
                slot,
                old_locator: old_locator.clone(),
                new_locator: candidate.locator,
                strategy: candidate.strategy,
                fragile: candidate.fragile,
                audit: candidate.audit,
            };
            Ok(CandidateAttempt::Applied(Box::new(record), None))
        }
        Some(prob) if prob.kind == ProblemKind::Assertion => Err((
            ExitCode::TestFailure,
            "assertion_failed",
            format!(
                "{phase} step {} (`{}`) matched the replacement element, then failed an assertion: {}",
                idx + 1,
                step.action,
                prob.message
            ),
        )),
        Some(prob)
            if step.action == "browser.drag"
                && matches!(prob.kind, ProblemKind::Execution | ProblemKind::Timeout) =>
        {
            // For `browser.drag`, repairing `from` may succeed while `to` still needs repair.
            if matches!(slot, TargetSlot::DragFrom)
                && probe_drag_endpoint_present(
                    &trial_step.args,
                    "from",
                    step_runner,
                    registry,
                    secrets,
                )
            {
                step.args = trial_step.args;
                let record = RepairRecord {
                    phase,
                    step_index: idx,
                    action: step.action.clone(),
                    slot,
                    old_locator: old_locator.clone(),
                    new_locator: candidate.locator,
                    strategy: candidate.strategy,
                    fragile: candidate.fragile,
                    audit: candidate.audit,
                };
                Ok(CandidateAttempt::Applied(Box::new(record), Some(prob)))
            } else {
                Ok(CandidateAttempt::Rejected(format!(
                    "patched drag failed: {}",
                    prob.message
                )))
            }
        }
        Some(prob) => Ok(CandidateAttempt::Rejected(format!(
            "patched step failed execution: {}",
            prob.message
        ))),
    }
}

fn try_snapshot_repair(
    action: &str,
    query: &str,
    sessions: &mut Sessions,
    backend: &ModelBackend,
    timeout_ms: u64,
    model_calls: &mut usize,
    secrets: &mut Secrets,
) -> Result<Option<CandidateLocator>, (ExitCode, &'static str, String)> {
    let Some((session_kind, snapshot)) = sessions
        .collect_snapshot(None, None, None)
        .map_err(|msg| (ExitCode::Environment, "environment", secrets.redact(&msg)))?
    else {
        return Ok(None);
    };
    let raw_candidates = model_hook::extract_snapshot_candidates(&snapshot);
    if raw_candidates.is_empty() {
        return Ok(None);
    }
    let candidates: Vec<Value> = raw_candidates
        .into_iter()
        .map(|item| secrets.redact_json(&item))
        .collect();

    *model_calls += 1;
    let outcome = invoke_select_ref(
        backend,
        timeout_ms,
        SelectRefParams {
            session_id: "repair",
            session_kind: &session_kind,
            query,
            candidates: &candidates,
        },
        secrets,
    )
    .map_err(|err| {
        let (code, kind, msg) = err.into_code_and_kind();
        (code, kind, secrets.redact(&msg))
    })?;

    let synthesized = sessions
        .synthesize_ref(Some(&session_kind), &outcome.selected_ref)
        .map_err(|msg| (ExitCode::Environment, "environment", secrets.redact(&msg)))?;

    let Some((_, SynthesizedTarget { locator, fragile })) = synthesized else {
        return Err((
            ExitCode::TestFailure,
            "synthesis_failed",
            format!(
                "could not synthesize a deterministic locator for ref `{}` on `{action}`",
                outcome.selected_ref
            ),
        ));
    };

    Ok(Some(CandidateLocator {
        locator,
        fragile,
        strategy: "select_ref",
        audit: outcome.audit,
    }))
}

#[allow(
    clippy::too_many_arguments,
    reason = "visual fallback handles SoM, deep-think two-stage crop, coord adapters, and anti-Goodhart guard"
)]
fn try_visual_repair(
    query: &str,
    original_used_at: bool,
    sessions: &mut Sessions,
    backend: &ModelBackend,
    coord_mode: CoordMode,
    som: bool,
    deep_think: bool,
    timeout_ms: u64,
    model_calls: &mut usize,
    secrets: &mut Secrets,
) -> Result<CandidateLocator, (ExitCode, &'static str, String)> {
    let (session_kind, capture, som_marks): (
        String,
        MaskedViewportCapture,
        Option<Vec<MaskedSomMark>>,
    ) = if som {
        match sessions
            .collect_masked_som_capture()
            .map_err(|msg| (ExitCode::Environment, "environment", secrets.redact(&msg)))?
        {
            Some((kind, som_cap)) => (kind, som_cap.capture, Some(som_cap.marks)),
            None => match sessions
                .collect_masked_viewport_capture()
                .map_err(|msg| (ExitCode::Environment, "environment", secrets.redact(&msg)))?
            {
                Some((kind, cap)) => (kind, cap, None),
                None => {
                    return Err((
                        ExitCode::Environment,
                        "environment",
                        "no active visual session available for locator repair".to_string(),
                    ));
                }
            },
        }
    } else {
        match sessions
            .collect_masked_viewport_capture()
            .map_err(|msg| (ExitCode::Environment, "environment", secrets.redact(&msg)))?
        {
            Some((kind, cap)) => (kind, cap, None),
            None => {
                return Err((
                    ExitCode::Environment,
                    "environment",
                    "no active visual session available for locator repair".to_string(),
                ));
            }
        }
    };

    *model_calls += 1;
    let stage1 = invoke_locate(
        backend,
        timeout_ms,
        LocateParams {
            session_id: "repair",
            session_kind: &session_kind,
            query,
            masked_png: &capture.png,
            width: capture.width,
            height: capture.height,
            coord_mode,
            som_marks: som_marks.as_deref(),
            crop_hint: None,
            crop_anchor: None,
        },
        secrets,
    )
    .map_err(|err| {
        let (code, kind, msg) = err.into_code_and_kind();
        (code, kind, secrets.redact(&msg))
    })?;

    let mut strategy: &'static str = if som && stage1.target.is_some_and(|pt| pt.som_id.is_some()) {
        "locate_som"
    } else {
        "locate"
    };

    let outcome = match stage1.target {
        None => stage1,
        Some(pt1)
            if deep_think
                && pt1.som_id.is_none()
                && should_run_deep_think_stage2(capture.width, capture.height, pt1.bbox) =>
        {
            let crop =
                compute_deep_think_crop(capture.width, capture.height, pt1.x, pt1.y, pt1.bbox);
            let anchor = crop.crop_anchor();
            match sessions
                .collect_masked_region_capture_for(
                    &session_kind,
                    crop.x,
                    crop.y,
                    crop.width,
                    crop.height,
                    crop.scale,
                )
                .map_err(|msg| (ExitCode::Environment, "environment", secrets.redact(&msg)))?
            {
                Some(region) => {
                    *model_calls += 1;
                    let stage2 = invoke_locate(
                        backend,
                        timeout_ms,
                        LocateParams {
                            session_id: "repair",
                            session_kind: &session_kind,
                            query,
                            masked_png: &region.png,
                            width: region.width,
                            height: region.height,
                            coord_mode,
                            som_marks: None,
                            crop_hint: Some("zoomed_region"),
                            crop_anchor: Some(anchor),
                        },
                        secrets,
                    )
                    .map_err(|err| {
                        let (code, kind, msg) = err.into_code_and_kind();
                        (code, kind, secrets.redact(&msg))
                    })?;
                    strategy = "locate_deep_think";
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
                    match stage2.target {
                        Some(pt2) => {
                            let (final_x, final_y, final_bbox) = map_deep_think_stage2(
                                (capture.width, capture.height),
                                crop,
                                (region.width, region.height),
                                (pt2.x, pt2.y),
                                pt2.bbox,
                            );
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
                        None => LocateOutcome {
                            target: None,
                            refusal_reason: stage2.refusal_reason,
                            effective_coord_mode: stage2.effective_coord_mode,
                            audit: merged_audit,
                        },
                    }
                }
                None => stage1,
            }
        }
        Some(_) => stage1,
    };

    let Some(target) = outcome.target else {
        let reason = outcome
            .refusal_reason
            .unwrap_or_else(|| "target not found on screen".to_string());
        return Err((
            ExitCode::TestFailure,
            "not_found",
            secrets.redact(&format!(
                "visual repair model reported target absent on screen: {reason}"
            )),
        ));
    };

    // If SoM returned a badge with a snapshot ref, prefer synthesizing that exact ref.
    let mut synthesized: Option<SynthesizedTarget> = None;
    if let (Some(som_id), Some(marks)) = (target.som_id, som_marks.as_deref())
        && let Some(mark) = marks.iter().find(|m| m.id == som_id)
        && let Some(ref_id) = mark.ref_id.as_deref()
        && let Ok(Some((_, target))) = sessions.synthesize_ref(Some(&session_kind), ref_id)
    {
        synthesized = Some(target);
    }

    if synthesized.is_none() {
        synthesized = sessions
            .synthesize_at_point(Some(&session_kind), target.x, target.y)
            .map_err(|msg| (ExitCode::Environment, "environment", secrets.redact(&msg)))?
            .map(|(_, target)| target);
    }

    if let Some(SynthesizedTarget { locator, fragile }) = synthesized {
        return Ok(CandidateLocator {
            locator,
            fragile,
            strategy,
            audit: outcome.audit,
        });
    }

    // Anti-Goodhart rule: never downgrade a deterministic locator to fragile `at:` coordinates.
    if original_used_at {
        let (_viewport, at_value, _x, _y) = build_at_value(
            &session_kind,
            target.x,
            target.y,
            capture.width,
            capture.height,
        );
        return Ok(CandidateLocator {
            locator: json!({ "at": at_value }),
            fragile: true,
            strategy,
            audit: outcome.audit,
        });
    }

    Err((
        ExitCode::TestFailure,
        "fragile_fallback_refused",
        "visual locate landed on an unaddressable point and `da repair` refuses to downgrade a deterministic locator to fragile `at:` coordinates".to_string(),
    ))
}

/// Determines whether `action` with `args` is a locator-bearing UI step eligible for repair.
pub fn is_repairable_locator_step(action: &str, args: &Value) -> bool {
    let Some(map) = args.as_object() else {
        return false;
    };
    match action {
        "browser.click" | "browser.type" | "browser.select" | "browser.upload" | "browser.read"
        | "browser.hover" | "browser.drag" | "desktop.click" | "desktop.type" | "desktop.wait"
        | "desktop.read" => true,
        "browser.wait" => map.get("url_contains").is_none(),
        "browser.scroll" => ["css", "xpath", "text", "role", "testid", "at"]
            .iter()
            .any(|key| map.contains_key(*key)),
        _ => false,
    }
}

fn choose_target_slot(
    step: &Step,
    failure_message: &str,
    already_repaired: &[TargetSlot],
    step_runner: &mut CaseStepRunner<'_>,
    registry: &Registry,
    secrets: &mut Secrets,
) -> TargetSlot {
    if step.action != "browser.drag" {
        return TargetSlot::Single;
    }
    if already_repaired.contains(&TargetSlot::DragFrom) {
        return TargetSlot::DragTo;
    }
    if already_repaired.contains(&TargetSlot::DragTo) {
        return TargetSlot::DragFrom;
    }
    let from_has_locator = !slot_uses_at(&step.args, TargetSlot::DragFrom);
    let to_has_locator = !slot_uses_at(&step.args, TargetSlot::DragTo);
    if from_has_locator
        && !probe_drag_endpoint_present(&step.args, "from", step_runner, registry, secrets)
    {
        return TargetSlot::DragFrom;
    }
    if to_has_locator
        && !probe_drag_endpoint_present(&step.args, "to", step_runner, registry, secrets)
    {
        return TargetSlot::DragTo;
    }
    if failure_message.contains("to ") && !failure_message.contains("from ") {
        TargetSlot::DragTo
    } else {
        TargetSlot::DragFrom
    }
}

fn probe_drag_endpoint_present(
    drag_args: &Value,
    side: &str,
    step_runner: &mut CaseStepRunner<'_>,
    registry: &Registry,
    secrets: &mut Secrets,
) -> bool {
    let Some(wait_def) = registry.get("browser.wait") else {
        return true;
    };
    let Some(endpoint) = drag_args.get(side).and_then(Value::as_object) else {
        return true;
    };
    if endpoint.contains_key("at") {
        return true;
    }
    let mut wait_map = Map::new();
    for key in [
        "css", "xpath", "text", "role", "name", "testid", "within", "nth",
    ] {
        if let Some(val) = endpoint.get(key) {
            wait_map.insert(key.to_string(), val.clone());
        }
    }
    if wait_map.is_empty() {
        return true;
    }
    wait_map.insert("timeout_ms".to_string(), json!(DRAG_PROBE_TIMEOUT_MS));
    let Ok(expanded) = case::interpolate(&Value::Object(wait_map), step_runner.vars(), secrets)
    else {
        return true;
    };
    match wait_def.run(&expanded, step_runner.sessions_mut()) {
        Ok(_) => true,
        Err(StepError::Execution(_) | StepError::Timeout(_)) => false,
        Err(_) => true,
    }
}

fn slot_uses_at(args: &Value, slot: TargetSlot) -> bool {
    match slot {
        TargetSlot::Single => args.get("at").is_some(),
        TargetSlot::DragFrom => args.get("from").and_then(|v| v.get("at")).is_some(),
        TargetSlot::DragTo => args.get("to").and_then(|v| v.get("at")).is_some(),
    }
}

fn is_text_a_locator_key(action: &str, map: &Map<String, Value>) -> bool {
    match action {
        "browser.type" | "desktop.type" => map.contains_key("value"),
        _ => true,
    }
}

fn locator_keys_for_action(action: &str) -> &'static [&'static str] {
    if action.starts_with("desktop.") {
        &[
            "automation_id",
            "role",
            "name",
            "class_name",
            "within",
            "nth",
            "at",
            "ref",
        ]
    } else {
        &[
            "css", "xpath", "role", "name", "testid", "within", "nth", "at", "ref",
        ]
    }
}

/// Extracts ONLY the locator fields of a step (never typed payloads or secret args).
pub fn extract_locator_descriptor(action: &str, args: &Value, slot_opt: Option<&str>) -> Value {
    let slot = match slot_opt {
        Some("from") => TargetSlot::DragFrom,
        Some("to") => TargetSlot::DragTo,
        _ => TargetSlot::Single,
    };
    extract_locator_descriptor_inner(action, args, slot)
}

fn extract_locator_descriptor_inner(action: &str, args: &Value, slot: TargetSlot) -> Value {
    let target_obj = match slot {
        TargetSlot::Single => args.as_object(),
        TargetSlot::DragFrom => args.get("from").and_then(Value::as_object),
        TargetSlot::DragTo => args.get("to").and_then(Value::as_object),
    };
    let Some(map) = target_obj else {
        return Value::Object(Map::new());
    };
    let mut loc = Map::new();
    for key in locator_keys_for_action(action) {
        if let Some(val) = map.get(*key) {
            loc.insert((*key).to_string(), val.clone());
        }
    }
    if is_text_a_locator_key(action, map)
        && let Some(val) = map.get("text")
    {
        loc.insert("text".to_string(), val.clone());
    }
    Value::Object(loc)
}

fn extract_locator_descriptor_for_slot(action: &str, args: &Value, slot: TargetSlot) -> Value {
    extract_locator_descriptor_inner(action, args, slot)
}

/// Replaces ONLY the locator fields of `args` with `new_locator`, preserving
/// every non-locator argument and all `${env:...}` / `${var}` placeholders.
pub fn patch_locator_fields(
    action: &str,
    args: &Value,
    endpoint: Option<&str>,
    new_locator: &Value,
) -> Result<Value, String> {
    let slot = match endpoint {
        Some("from") => TargetSlot::DragFrom,
        Some("to") => TargetSlot::DragTo,
        None => TargetSlot::Single,
        Some(other) => return Err(format!("unsupported drag endpoint `{other}`")),
    };
    patch_step_locator(action, args, slot, new_locator)
}

fn patch_step_locator(
    action: &str,
    args: &Value,
    slot: TargetSlot,
    new_locator: &Value,
) -> Result<Value, String> {
    let Some(loc_map) = new_locator.as_object() else {
        return Err("synthesized locator must be a JSON object".to_string());
    };
    if loc_map.is_empty() {
        return Err("synthesized locator must not be empty".to_string());
    }
    let Some(base_obj) = args.as_object() else {
        return Err(format!("step `{action}` arguments must be a mapping"));
    };

    match slot {
        TargetSlot::Single => Ok(Value::Object(replace_locator_in_map(
            action,
            base_obj.clone(),
            loc_map,
        ))),
        TargetSlot::DragFrom | TargetSlot::DragTo => {
            let side = slot.as_str().unwrap_or("from");
            let mut root = base_obj.clone();
            let Some(ep_obj) = root.get(side).and_then(Value::as_object).cloned() else {
                return Err(format!("`browser.drag` is missing `{side}` endpoint"));
            };
            let patched_ep = replace_locator_in_map("browser.drag", ep_obj, loc_map);
            root.insert(side.to_string(), Value::Object(patched_ep));
            Ok(Value::Object(root))
        }
    }
}

fn replace_locator_in_map(
    action: &str,
    mut base: Map<String, Value>,
    loc_map: &Map<String, Value>,
) -> Map<String, Value> {
    let is_type_action = matches!(action, "browser.type" | "desktop.type");
    let text_was_locator = is_text_a_locator_key(action, &base);

    let typed_payload: Option<(&'static str, Value)> = if is_type_action {
        if let Some(val) = base.remove("value") {
            Some(("value", val))
        } else {
            base.remove("text").map(|val| ("text", val))
        }
    } else {
        None
    };

    for key in locator_keys_for_action(action) {
        base.remove(*key);
    }
    if text_was_locator {
        base.remove("text");
    }

    let mut merged = Map::new();
    for (k, v) in loc_map {
        merged.insert(k.clone(), v.clone());
    }
    if let Some((orig_key, typed_val)) = typed_payload {
        if loc_map.contains_key("text") {
            merged.insert("value".to_string(), typed_val);
        } else {
            merged.insert(orig_key.to_string(), typed_val);
        }
    }
    for (k, v) in base {
        merged.entry(k).or_insert(v);
    }
    merged
}

fn build_repair_query(
    case_name: &str,
    action: &str,
    slot: TargetSlot,
    old_locator: &Value,
    failure_message: &str,
    secrets: &Secrets,
) -> String {
    let redacted_locator = secrets.redact_json(old_locator);
    let locator_text =
        serde_json::to_string(&redacted_locator).unwrap_or_else(|_| "{}".to_string());
    let slot_note = match slot {
        TargetSlot::Single => String::new(),
        TargetSlot::DragFrom => " (drag source `from` endpoint)".to_string(),
        TargetSlot::DragTo => " (drag destination `to` endpoint)".to_string(),
    };
    let raw = format!(
        "Repair broken UI locator in case \"{case_name}\" for step `{action}`{slot_note}. \
Previous locator: {locator_text}. \
Failure: {failure_message}. \
Select the updated UI element on the current page that serves the same role and purpose even if its label, text, CSS class, id, or position changed."
    );
    secrets.redact(&raw)
}

/// Serializes a [`Case`] back into deterministic, `da lint`-valid YAML with LF
/// line endings, preserving every top-level and per-step field verbatim.
pub fn serialize_case_yaml(case: &Case) -> Result<String, String> {
    let mut yaml = String::new();
    yaml.push_str(&format!("name: {}\n", format_scalar_string(&case.name)));

    if let Some(project) = &case.project {
        yaml.push_str(&format!("project: {}\n", format_scalar_string(project)));
    }
    if let Some(suite) = &case.suite {
        yaml.push_str(&format!("suite: {}\n", format_scalar_string(suite)));
    }
    if let Some(layer) = &case.layer {
        yaml.push_str(&format!("layer: {}\n", format_scalar_string(layer)));
    }
    if !case.tags.is_empty() {
        yaml.push_str("tags:\n");
        for tag in &case.tags {
            yaml.push_str(&format!("  - {}\n", format_scalar_string(tag)));
        }
    }
    if !case.vars.is_empty() {
        yaml.push_str("vars:\n");
        for (key, value) in &case.vars {
            yaml.push_str(&format!(
                "  {}: {}\n",
                format_key(key),
                format_scalar_string(value)
            ));
        }
    }
    if !case.observe.is_empty() {
        yaml.push_str("observe:\n");
        for item in &case.observe {
            yaml.push_str(&format!("  {}:\n", format_key(&item.name)));
            yaml.push_str(&format!("    {}:", format_key(&item.kind)));
            match &item.args {
                Value::Null => yaml.push_str(" {}\n"),
                Value::Object(map) if map.is_empty() => yaml.push_str(" {}\n"),
                other => {
                    yaml.push('\n');
                    write_yaml_value(&mut yaml, other, 6);
                }
            }
        }
    }

    yaml.push_str("steps:\n");
    write_steps_yaml(&mut yaml, &case.steps);

    if !case.finally.is_empty() {
        yaml.push_str("finally:\n");
        write_steps_yaml(&mut yaml, &case.finally);
    }

    // Round-trip sanity check.
    case::parse(&yaml).map_err(|error| {
        format!("internal repair error: serialized YAML failed case parsing: {error}")
    })?;

    Ok(yaml)
}

fn write_steps_yaml(yaml: &mut String, steps: &[Step]) {
    for step in steps {
        yaml.push_str(&format!("  - {}:", step.action));
        match &step.args {
            Value::Null => yaml.push_str(" {}\n"),
            Value::Object(map) if map.is_empty() => yaml.push_str(" {}\n"),
            other => {
                yaml.push('\n');
                write_yaml_value(yaml, other, 6);
            }
        }

        if step.optional {
            yaml.push_str("    optional: true\n");
        }

        if let Some(retry) = &step.retry {
            yaml.push_str("    retry:\n");
            yaml.push_str(&format!("      timeout_ms: {}\n", retry.timeout_ms));
            if retry.interval_ms != DEFAULT_RETRY_INTERVAL_MS {
                yaml.push_str(&format!("      interval_ms: {}\n", retry.interval_ms));
            }
            yaml.push_str("      until:\n");
            write_expectations_yaml(yaml, &retry.until, 8);
        }

        if !step.expect.is_empty() {
            yaml.push_str("    expect:\n");
            write_expectations_yaml(yaml, &step.expect, 6);
        }

        if !step.save.is_empty() {
            yaml.push_str("    save:\n");
            for saved in &step.save {
                yaml.push_str(&format!(
                    "      {}: {}\n",
                    format_key(&saved.name),
                    format_scalar_string(&saved.path)
                ));
            }
        }
    }
}

fn write_expectations_yaml(yaml: &mut String, expectations: &[Expectation], indent: usize) {
    let pad = " ".repeat(indent);
    for item in expectations {
        yaml.push_str(&format!(
            "{pad}- path: {}\n",
            format_scalar_string(&item.path)
        ));
        yaml.push_str(&format!(
            "{pad}  {}: {}\n",
            item.matcher.comparison(),
            format_inline_or_block(&item.matcher.expected(), indent + 2)
        ));
    }
}

fn write_output_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "could not create parent directory `{}`: {error}",
                paths::display(parent)
            )
        })?;
    }
    fs::write(path, bytes)
        .map_err(|error| format!("could not write `{}`: {error}", paths::display(path)))
}

fn aggregate_usage(repairs: &[RepairRecord]) -> Option<Value> {
    let mut acc: Option<Value> = None;
    for repair in repairs {
        acc = merge_usage(acc, repair.audit.usage.as_ref());
    }
    acc
}

fn exit_code_for_problem(problem: &Problem) -> ExitCode {
    match problem.kind {
        ProblemKind::InvalidInput => ExitCode::InvalidCase,
        ProblemKind::Environment => ExitCode::Environment,
        ProblemKind::Timeout => ExitCode::Timeout,
        ProblemKind::Assertion | ProblemKind::Execution => ExitCode::TestFailure,
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "human-readable repair summary combines paths, repairs, verification status, and dry-run YAML"
)]
fn render_success_text(
    case_path: &Path,
    destination: Option<&Path>,
    dry_run: bool,
    repairs: &[RepairRecord],
    model_calls: usize,
    verified_zero_token: bool,
    verify_duration_ms: Option<u64>,
    repaired_yaml: &str,
    secrets: &Secrets,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "da repair: repaired {} locator(s) in `{}` ({model_calls} model call(s))\n",
        repairs.len(),
        paths::display(case_path)
    ));
    for r in repairs {
        let old_str = serde_json::to_string(&secrets.redact_json(&r.old_locator))
            .unwrap_or_else(|_| "{}".to_string());
        let new_str = serde_json::to_string(&secrets.redact_json(&r.new_locator))
            .unwrap_or_else(|_| "{}".to_string());
        let slot_label = match r.slot.as_str() {
            Some(side) => format!(".{side}"),
            None => String::new(),
        };
        out.push_str(&format!(
            "  - {} step {} (`{}{slot_label}` via {}): {old_str} -> {new_str}\n",
            r.phase,
            r.step_index + 1,
            r.action,
            r.strategy
        ));
    }
    out.push_str("  - da lint --against: PASS (0 strength findings)\n");
    if verified_zero_token {
        let ms = verify_duration_ms.unwrap_or(0);
        out.push_str(&format!(
            "  - zero-token `da run` verification: PASS ({ms} ms, 0 model calls)\n"
        ));
    } else {
        out.push_str("  - zero-token `da run` verification: skipped (--no-verify)\n");
    }
    if let Some(dest) = destination {
        out.push_str(&format!("  - wrote: {}\n", paths::display(dest)));
    } else if dry_run {
        out.push_str(
            "\n--- repaired YAML (dry-run; pass `--in-place` or `--out <FILE>` to save) ---\n",
        );
        out.push_str(repaired_yaml);
    }
    out
}

fn failure_outcome(
    req: &RepairRequest,
    exit_code: ExitCode,
    kind: &'static str,
    message: String,
    repairs: &[RepairRecord],
    lint_findings: &[StrengthFinding],
    secrets: &Secrets,
) -> RepairOutcome {
    let redacted_msg = secrets.redact(&message);
    let repair_items: Vec<Value> = repairs.iter().map(|r| r.to_json(secrets)).collect();
    let finding_items: Vec<Value> = lint_findings
        .iter()
        .map(|f| {
            json!({
                "kind": f.kind,
                "case": f.case_name,
                "message": secrets.redact(&f.message),
            })
        })
        .collect();
    let payload = json!({
        "ok": false,
        "status": "failed",
        "case": paths::display(&req.case_path),
        "error": {
            "kind": kind,
            "message": redacted_msg,
        },
        "total_repairs": repairs.len(),
        "repairs": repair_items,
        "lint_against_passed": lint_findings.is_empty() && kind != "strength_weakened",
        "lint_findings": finding_items,
        "verified_zero_token": false,
    });
    let text = format!("da repair: {redacted_msg}\n");
    RepairOutcome {
        exit_code,
        payload: secrets.redact_json(&payload),
        text: secrets.redact(&text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_browser_type_preserves_secret_placeholder_and_switches_to_value_when_locator_uses_text()
     {
        let old = json!({
            "role": "textbox",
            "name": "Password",
            "text": "${env:USER_SECRET}",
            "clear": true,
            "timeout_ms": 3000
        });
        // Replacement locator using role+name keeps `text` as the typed field.
        let patched_role = patch_locator_fields(
            "browser.type",
            &old,
            None,
            &json!({ "role": "textbox", "name": "Passphrase" }),
        )
        .expect("role patch must succeed");
        assert_eq!(patched_role["role"], json!("textbox"));
        assert_eq!(patched_role["name"], json!("Passphrase"));
        assert_eq!(patched_role["text"], json!("${env:USER_SECRET}"));
        assert_eq!(patched_role["clear"], json!(true));
        assert_eq!(patched_role["timeout_ms"], json!(3000));
        assert!(patched_role.get("value").is_none());

        // Replacement locator using `text` shifts the typed payload into `value`.
        let patched_text = patch_locator_fields(
            "browser.type",
            &old,
            None,
            &json!({ "text": "Enter passphrase" }),
        )
        .expect("text patch must succeed");
        assert_eq!(patched_text["text"], json!("Enter passphrase"));
        assert_eq!(patched_text["value"], json!("${env:USER_SECRET}"));
        assert_eq!(patched_text["clear"], json!(true));
    }

    #[test]
    fn patch_browser_type_when_old_locator_used_text_and_value() {
        let old = json!({
            "text": "Promo code",
            "value": "${coupon}",
            "clear": false
        });
        let extracted = extract_locator_descriptor("browser.type", &old, None);
        assert_eq!(extracted, json!({ "text": "Promo code" }));

        let patched = patch_locator_fields(
            "browser.type",
            &old,
            None,
            &json!({ "role": "textbox", "name": "Voucher" }),
        )
        .expect("patch must succeed");
        assert_eq!(patched["role"], json!("textbox"));
        assert_eq!(patched["name"], json!("Voucher"));
        assert_eq!(patched["value"], json!("${coupon}"));
        assert!(patched.get("text").is_none());
        assert_eq!(patched["clear"], json!(false));
    }

    #[test]
    fn patch_browser_click_strips_within_nth_and_preserves_button_count_dialog() {
        let old = json!({
            "role": "button",
            "name": "Place Order",
            "within": { "css": "#checkout-v1" },
            "nth": 1,
            "button": "right",
            "count": 2,
            "dialog": "accept"
        });
        let patched = patch_locator_fields(
            "browser.click",
            &old,
            None,
            &json!({ "testid": "complete-purchase" }),
        )
        .expect("click patch must succeed");
        assert_eq!(
            patched,
            json!({
                "testid": "complete-purchase",
                "button": "right",
                "count": 2,
                "dialog": "accept"
            })
        );
    }

    #[test]
    fn patch_browser_drag_updates_only_requested_endpoint() {
        let old = json!({
            "from": { "css": ".card-old", "nth": 0 },
            "to": { "testid": "done-col" },
            "timeout_ms": 4000
        });
        let patched = patch_locator_fields(
            "browser.drag",
            &old,
            Some("from"),
            &json!({ "role": "listitem", "name": "Card A" }),
        )
        .expect("drag patch must succeed");
        assert_eq!(
            patched,
            json!({
                "from": { "role": "listitem", "name": "Card A" },
                "to": { "testid": "done-col" },
                "timeout_ms": 4000
            })
        );
    }

    #[test]
    fn is_repairable_locator_step_classifies_url_wait_and_viewport_scroll_as_non_locator() {
        assert!(is_repairable_locator_step(
            "browser.wait",
            &json!({ "role": "button", "name": "Go" })
        ));
        assert!(!is_repairable_locator_step(
            "browser.wait",
            &json!({ "url_contains": "/dashboard" })
        ));
        assert!(is_repairable_locator_step(
            "browser.scroll",
            &json!({ "css": ".list", "delta_y": 200 })
        ));
        assert!(!is_repairable_locator_step(
            "browser.scroll",
            &json!({ "delta_y": 200 })
        ));
        assert!(!is_repairable_locator_step(
            "http.request",
            &json!({ "method": "GET", "url": "http://127.0.0.1/ok" })
        ));
        assert!(!is_repairable_locator_step(
            "browser.open",
            &json!({ "url": "http://127.0.0.1/" })
        ));
    }

    #[test]
    fn build_repair_query_never_includes_secret_values() {
        let mut secrets = Secrets::new();
        secrets.record("super-secret-password-999");
        let old_loc = json!({ "role": "textbox", "name": "Secret super-secret-password-999" });
        let query = build_repair_query(
            "Checkout with super-secret-password-999",
            "browser.type",
            TargetSlot::Single,
            &old_loc,
            "timed out waiting for super-secret-password-999",
            &secrets,
        );
        assert!(
            !query.contains("super-secret-password-999"),
            "query leaked secret: {query}"
        );
    }

    #[test]
    fn serialize_case_yaml_round_trips_all_case_and_step_fields() {
        let source = r##"name: Full round-trip case
project: web
suite: checkout
layer: e2e
tags:
  - smoke
  - checkout
vars:
  base_url: http://127.0.0.1:8080
  api_token: "${env:API_TOKEN}"
observe:
  net:
    browser.network: {}
steps:
  - browser.open:
      url: "${base_url}/s7?v=2"
  - browser.type:
      role: textbox
      name: Voucher
      text: "${api_token}"
  - browser.click:
      role: button
      name: Complete Purchase
    optional: true
  - browser.read:
      css: "#s7-msg"
    retry:
      timeout_ms: 3000
      interval_ms: 100
      until:
        - path: $.text
          contains: Purchased
    expect:
      - path: $.text
        equals: Purchased (v2)
    save:
      msg: $.text
finally:
  - browser.read:
      css: "#s7-msg"
"##;
        let parsed = case::parse(source).expect("source YAML must parse");
        let serialized = serialize_case_yaml(&parsed).expect("serialize must succeed");
        let reparsed = case::parse(&serialized).expect("re-serialized YAML must parse");

        assert_eq!(parsed.name, reparsed.name);
        assert_eq!(parsed.project, reparsed.project);
        assert_eq!(parsed.suite, reparsed.suite);
        assert_eq!(parsed.layer, reparsed.layer);
        assert_eq!(parsed.tags, reparsed.tags);
        assert_eq!(parsed.vars, reparsed.vars);
        assert_eq!(parsed.observe.len(), reparsed.observe.len());
        assert_eq!(parsed.steps.len(), reparsed.steps.len());
        assert_eq!(parsed.finally.len(), reparsed.finally.len());
        for (a, b) in parsed.steps.iter().zip(reparsed.steps.iter()) {
            assert_eq!(a.action, b.action);
            assert_eq!(a.args, b.args);
            assert_eq!(a.optional, b.optional);
            assert_eq!(a.retry, b.retry);
            assert_eq!(a.expect, b.expect);
            assert_eq!(a.save, b.save);
        }
        assert!(
            serialized.contains("\"${env:API_TOKEN}\""),
            "env placeholder must stay unexpanded: {serialized}"
        );
    }
}

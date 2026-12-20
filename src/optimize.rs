//! Standalone tiered AI flow analyzer and rewriter (`da optimize`).
//!
//! Keeps `da run` strictly 0-token while allowing operators to optimize
//! recorded YAML workflows offline with explicit safety gates:
//! - **Dry-run and side-effect-free by default**: never mutates `<CASE.yaml>`
//!   unless `--out <FILE>` or `--in-place` is supplied, and never executes live
//!   steps unless `--verify` is explicitly requested.
//! - **Tier 1 (Default — Safe UI Optimization)**: prunes redundant clicks /
//!   scrolls, collapses navigation detours, parameterizes hardcoded inputs,
//!   upgrades brittle locators using `--trace`, adds minimal waits, and reports
//!   `api_shortcut_suggestions` from `--network` without adding `http.*` steps.
//! - **Tier 2 (Opt-in `--allow-api-shortcuts`)**: permits replacing
//!   network-evidenced UI segments with `http.request` steps under a strict
//!   credential hygiene guard requiring `${env:...}` or previously `save:`d
//!   variables for auth headers.
//! - **Unconditional offline gates**: every candidate YAML must pass
//!   `case::parse` + `core::runner::preflight`, the contract-preservation gate
//!   (`core::strength::compare_strength` + assertion-step preservation +
//!   `save:` variable preservation), Tier 1 policy enforcement, and the hard
//!   credential hygiene guard before returning success or touching disk.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Map, Value, json};

use crate::core::case::{self, Case, LoadedCase, Matcher, Step};
use crate::core::data::SecretColumnPolicy;
use crate::core::events::EventBus;
use crate::core::filter::Filters;
use crate::core::paths;
use crate::core::registry::Registry;
use crate::core::report::{CaseStatus, RunOutcome};
use crate::core::runner;
use crate::core::secrets::Secrets;
use crate::core::strength::{self, StrengthCheck, StrengthFinding};
use crate::exit::ExitCode;
use crate::session::model_hook::{
    ApiShortcutSuggestion, BuiltinModelSpec, ModelAudit, ModelHookSpec, OptimizationChange,
    OptimizeParams,
};
use crate::session::{invoke_optimize, resolve_standalone_model_backend};

/// Maximum number of trace files summarized into the model payload.
const MAX_TRACE_FILES: usize = 16;
/// Maximum byte budget per single trace text/DOM excerpt.
const MAX_TRACE_FILE_BYTES: usize = 8 * 1024;
/// Maximum total serialized trace payload budget in bytes.
const MAX_TRACE_TOTAL_BYTES: usize = 64 * 1024;
/// Maximum number of `--network` JSONL records forwarded to the model.
const MAX_NETWORK_ENTRIES: usize = 100;
/// Maximum total serialized network payload budget in bytes.
const MAX_NETWORK_TOTAL_BYTES: usize = 64 * 1024;
/// Maximum directory traversal depth when walking `--trace`.
const MAX_TRACE_DEPTH: usize = 4;

/// Inputs for one standalone `da optimize` invocation.
#[derive(Debug, Clone)]
pub struct OptimizeRequest {
    /// Path to the baseline single-case YAML file.
    pub case_path: PathBuf,
    /// Optional `da run --record` / failure bundle / trace directory for DOM/AX & timing context.
    pub trace_dir: Option<PathBuf>,
    /// Optional JSONL file recorded by `da record --capture-network`.
    pub network_path: Option<PathBuf>,
    /// Permit Tier 2 cross-layer rewrites introducing `http.request` steps.
    pub allow_api_shortcuts: bool,
    /// Explicitly execute one fresh 0-token `da run` against the candidate YAML before writing.
    pub verify: bool,
    /// Expanded variable overrides from `--vars-file` and `--var` (never persisted into YAML).
    pub var_overrides: Vec<(String, String)>,
    /// Sorted names of variables supplied via CLI overrides.
    pub overridden_vars: Vec<String>,
    /// Optional destination path for the optimized YAML.
    pub out: Option<PathBuf>,
    /// Overwrite `case_path` in place after all gates succeed.
    pub in_place: bool,
    /// Force dry-run output without writing any file.
    pub dry_run: bool,
    /// Per-call model timeout in milliseconds.
    pub timeout_ms: u64,
    /// Optional external JSON-RPC 2.0 model hook override.
    pub model_hook: Option<ModelHookSpec>,
    /// Optional built-in `genai` model specification override.
    pub model: Option<BuiltinModelSpec>,
}

/// Result of one `da optimize` run ready for `--output text` or `--output json`.
#[derive(Debug, Clone)]
pub struct OptimizeOutcome {
    /// Process exit code matching `da` conventions.
    pub exit_code: ExitCode,
    /// Redacted structured JSON report.
    pub payload: Value,
    /// Redacted human-readable text report.
    pub text: String,
}

/// Runs tiered AI flow optimization with unconditional offline safety gates
/// and opt-in `--verify` zero-token replay.
pub fn run_optimize(
    req: OptimizeRequest,
    registry: &Registry,
    secrets: &mut Secrets,
) -> OptimizeOutcome {
    if let Err(outcome) = validate_request(&req, secrets) {
        return outcome;
    }

    let backend = match resolve_standalone_model_backend(
        req.model_hook.as_ref(),
        req.model.as_ref(),
        secrets,
    ) {
        Ok(backend) => backend,
        Err((code, kind, message)) => {
            return failure_outcome(&req, code, kind, message, &[], &[], &[], None, secrets);
        }
    };

    let baseline_yaml_text = match fs::read_to_string(&req.case_path) {
        Ok(text) => text,
        Err(error) => {
            return failure_outcome(
                &req,
                ExitCode::InvalidCase,
                "invalid_input",
                format!(
                    "could not read `{}`: {error}; check the path and that the file is UTF-8",
                    paths::display(&req.case_path)
                ),
                &[],
                &[],
                &[],
                None,
                secrets,
            );
        }
    };

    let baseline_raw = match case::load_file(&req.case_path) {
        Ok(loaded) => loaded,
        Err(error) => {
            return failure_outcome(
                &req,
                ExitCode::InvalidCase,
                error.kind.as_str(),
                format!("{}: {}", paths::display(&error.file), error.message),
                &[],
                &[],
                &[],
                None,
                secrets,
            );
        }
    };

    // Register every currently-set `${env:...}` referenced by the baseline case
    // into `secrets` BEFORE reading trace/network files or contacting the model.
    record_set_env_secrets_in_case(&baseline_raw.case, secrets);

    let (baseline_loaded, _) = match prepare_case_for_validation(
        &baseline_raw,
        &req.var_overrides,
        &req.overridden_vars,
        req.verify,
        secrets,
    ) {
        Ok(pair) => pair,
        Err(message) => {
            return failure_outcome(
                &req,
                ExitCode::InvalidCase,
                "invalid_input",
                message,
                &[],
                &[],
                &[],
                None,
                secrets,
            );
        }
    };

    let baseline_preflight =
        runner::preflight(std::slice::from_ref(&baseline_loaded), registry, secrets);
    if !baseline_preflight.is_empty() {
        let code = crate::core::report::rejected_exit_code(&baseline_preflight);
        let summary = baseline_preflight
            .iter()
            .map(|err| format!("{}: {}", paths::display(&err.file), err.message))
            .collect::<Vec<_>>()
            .join("\n");
        return failure_outcome(
            &req,
            code,
            "invalid_input",
            summary,
            &[],
            &[],
            &[],
            None,
            secrets,
        );
    }

    let trace_summary = match &req.trace_dir {
        Some(dir) => match load_trace_summary(dir, secrets) {
            Ok(summary) => summary,
            Err(message) => {
                return failure_outcome(
                    &req,
                    ExitCode::InvalidCase,
                    "invalid_input",
                    message,
                    &[],
                    &[],
                    &[],
                    None,
                    secrets,
                );
            }
        },
        None => Vec::new(),
    };

    let network_entries = match &req.network_path {
        Some(path) => match load_network_entries(path, secrets) {
            Ok(entries) => entries,
            Err(message) => {
                return failure_outcome(
                    &req,
                    ExitCode::InvalidCase,
                    "invalid_input",
                    message,
                    &[],
                    &[],
                    &[],
                    None,
                    secrets,
                );
            }
        },
        None => Vec::new(),
    };

    let available_steps: Vec<String> = registry.names().into_iter().map(str::to_string).collect();
    let display_case_path = paths::display(&req.case_path);

    let model_outcome = match invoke_optimize(
        &backend,
        req.timeout_ms,
        OptimizeParams {
            case_file: &display_case_path,
            case_yaml: &baseline_yaml_text,
            allow_api_shortcuts: req.allow_api_shortcuts,
            available_steps: &available_steps,
            trace_summary: &trace_summary,
            network_entries: &network_entries,
        },
        secrets,
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            let (code, kind, message) = error.into_code_and_kind();
            return failure_outcome(&req, code, kind, message, &[], &[], &[], None, secrets);
        }
    };

    let candidate_yaml = model_outcome.optimized_yaml;
    let changes = model_outcome.changes;
    let suggestions = model_outcome.api_shortcut_suggestions;
    let audit = model_outcome.audit;

    // Gate 1a: Parse candidate YAML before running structural gates.
    let candidate_case = match case::parse(&candidate_yaml) {
        Ok(parsed) => parsed,
        Err(error) => {
            return failure_outcome(
                &req,
                ExitCode::TestFailure,
                "invalid_candidate",
                format!("optimized YAML failed to parse: {error}"),
                &changes,
                &suggestions,
                &[],
                Some(&audit),
                secrets,
            );
        }
    };

    // Register any newly introduced set `${env:...}` secrets in candidate YAML
    // before running the credential hygiene check so echoed values are caught.
    record_set_env_secrets_in_case(&candidate_case, secrets);

    // Gate 1b: Hard Credential Hygiene Gate (unconditional across Tier 1 & Tier 2).
    if let Err(message) = check_credential_hygiene(
        &baseline_raw.case,
        &baseline_yaml_text,
        &candidate_case,
        &candidate_yaml,
        secrets,
    ) {
        return failure_outcome(
            &req,
            ExitCode::TestFailure,
            "credential_leak",
            message,
            &changes,
            &suggestions,
            &[],
            Some(&audit),
            secrets,
        );
    }

    // Gate 2: Tier 1 scope check (forbids adding or substituting new `http.*` steps
    // across `steps`, `finally`, and `on_overlay` unless `--allow-api-shortcuts` is passed).
    if !req.allow_api_shortcuts
        && let Err(message) = check_tier1_http_policy(&baseline_raw.case, &candidate_case)
    {
        return failure_outcome(
            &req,
            ExitCode::TestFailure,
            "tier_violation",
            message,
            &changes,
            &suggestions,
            &[],
            Some(&audit),
            secrets,
        );
    }

    // Gate 3: Full `runner::preflight` on candidate YAML.
    let mut candidate_raw = LoadedCase::new(req.case_path.clone(), candidate_case.clone());
    candidate_raw.source_yaml = Some(candidate_yaml.clone());
    let (candidate_loaded, unset_env_vars) = match prepare_case_for_validation(
        &candidate_raw,
        &req.var_overrides,
        &req.overridden_vars,
        req.verify,
        secrets,
    ) {
        Ok(pair) => pair,
        Err(message) => {
            return failure_outcome(
                &req,
                ExitCode::TestFailure,
                "preflight_rejected",
                format!("optimized YAML failed variable expansion: {message}"),
                &changes,
                &suggestions,
                &[],
                Some(&audit),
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
            format!("optimized YAML failed `da lint` preflight: {detail}"),
            &changes,
            &suggestions,
            &[],
            Some(&audit),
            secrets,
        );
    }

    // Gate 4: Contract Preservation Gate (`core::strength` + assertion-step & `save:` preservation).
    let contract_findings = check_contract_preservation(
        &req.case_path,
        &baseline_loaded,
        &candidate_loaded,
        req.allow_api_shortcuts,
        registry,
        secrets,
    );
    if !contract_findings.is_empty() {
        let summary = contract_findings
            .iter()
            .map(|f| format!("{}: {}", f.kind, f.message))
            .collect::<Vec<_>>()
            .join("; ");
        return failure_outcome(
            &req,
            ExitCode::TestFailure,
            "contract_weakened",
            format!("optimized YAML weakened case contract: {summary}"),
            &changes,
            &suggestions,
            &contract_findings,
            Some(&audit),
            secrets,
        );
    }

    // Opt-in Gate 5: Live zero-token `da run` verification ONLY when `--verify` is supplied.
    let mut verified_zero_token = false;
    let mut verify_duration_ms: Option<u64> = None;
    if req.verify {
        let started = Instant::now();
        let bus = EventBus::new();
        let verify_outcome = runner::run(
            std::slice::from_ref(&candidate_loaded),
            registry,
            &bus,
            None,
            &Filters::default(),
            secrets,
            1,
        );
        verify_duration_ms = Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        if !verify_outcome.is_ok() {
            let reason = describe_verify_failure(&verify_outcome);
            return failure_outcome(
                &req,
                verify_outcome.exit_code(),
                "verify_failed",
                format!("live zero-token `--verify` replay failed: {reason}"),
                &changes,
                &suggestions,
                &[],
                Some(&audit),
                secrets,
            );
        }
        verified_zero_token = true;
    }

    // Write output ONLY when `--out` or `--in-place` was explicitly requested.
    let is_dry_run = req.dry_run || (!req.in_place && req.out.is_none());
    let destination = if is_dry_run {
        None
    } else if req.in_place {
        Some(req.case_path.clone())
    } else {
        req.out.clone()
    };
    let mut wrote = false;
    if let Some(dest) = &destination {
        if let Err(message) = write_output_bytes(dest, candidate_yaml.as_bytes()) {
            return failure_outcome(
                &req,
                ExitCode::Environment,
                "environment",
                message,
                &changes,
                &suggestions,
                &[],
                Some(&audit),
                secrets,
            );
        }
        wrote = true;
    }

    let diff = unified_diff(
        &format!("a/{display_case_path}"),
        &format!("b/{display_case_path}"),
        &baseline_yaml_text,
        &candidate_yaml,
    );
    let changed =
        normalize_line_endings(&baseline_yaml_text) != normalize_line_endings(&candidate_yaml);
    let status = if changed { "optimized" } else { "unchanged" };
    let required_env_vars: Vec<String> = collect_env_names_in_case(&candidate_case)
        .into_iter()
        .collect();
    let tier = if req.allow_api_shortcuts {
        "tier2_api_shortcuts"
    } else {
        "tier1_ui_only"
    };

    let payload = json!({
        "ok": true,
        "status": status,
        "tier": tier,
        "case": display_case_path,
        "case_name": candidate_case.name,
        "dry_run": is_dry_run,
        "wrote": wrote,
        "output_path": destination.as_ref().map(|p| paths::display(p)),
        "changed": changed,
        "steps_before": baseline_raw.case.steps.len(),
        "steps_after": candidate_case.steps.len(),
        "summary": model_outcome.summary,
        "changes": changes,
        "api_shortcut_suggestions": suggestions,
        "required_env_vars": required_env_vars,
        "unset_env_vars": unset_env_vars,
        "offline_gates_passed": true,
        "lint_findings": [],
        "verified_zero_token": verified_zero_token,
        "verify_duration_ms": verify_duration_ms,
        "diff": diff,
        "optimized_yaml": candidate_yaml,
        "model": audit.model,
        "latency_ms": audit.latency_ms,
        "confidence": audit.confidence,
        "usage": audit.usage,
        "trace_id": audit.trace_id,
    });

    let text = render_success_text(
        &req.case_path,
        tier,
        destination.as_deref(),
        is_dry_run,
        baseline_raw.case.steps.len(),
        candidate_case.steps.len(),
        &model_outcome.summary,
        &changes,
        &suggestions,
        &required_env_vars,
        verified_zero_token,
        verify_duration_ms,
        &diff,
        &candidate_yaml,
    );

    OptimizeOutcome {
        exit_code: ExitCode::Success,
        payload: secrets.redact_json(&payload),
        text: secrets.redact(&text),
    }
}

fn validate_request(req: &OptimizeRequest, secrets: &Secrets) -> Result<(), OptimizeOutcome> {
    if req.timeout_ms == 0 {
        return Err(failure_outcome(
            req,
            ExitCode::Usage,
            "usage",
            "`--timeout-ms` must be greater than 0".to_string(),
            &[],
            &[],
            &[],
            None,
            secrets,
        ));
    }
    if req.in_place && req.out.is_some() {
        return Err(failure_outcome(
            req,
            ExitCode::Usage,
            "usage",
            "pass either `--out <FILE>` or `--in-place`, not both".to_string(),
            &[],
            &[],
            &[],
            None,
            secrets,
        ));
    }
    if req.dry_run && (req.in_place || req.out.is_some()) {
        return Err(failure_outcome(
            req,
            ExitCode::Usage,
            "usage",
            "`--dry-run` cannot be combined with `--out` or `--in-place`".to_string(),
            &[],
            &[],
            &[],
            None,
            secrets,
        ));
    }
    if let Some(trace_dir) = &req.trace_dir
        && !trace_dir.is_dir()
    {
        return Err(failure_outcome(
            req,
            ExitCode::Usage,
            "usage",
            format!(
                "`--trace` path `{}` does not exist or is not a directory",
                paths::display(trace_dir)
            ),
            &[],
            &[],
            &[],
            None,
            secrets,
        ));
    }
    if let Some(net_path) = &req.network_path
        && !net_path.is_file()
    {
        return Err(failure_outcome(
            req,
            ExitCode::Usage,
            "usage",
            format!(
                "`--network` file `{}` does not exist or is not a file",
                paths::display(net_path)
            ),
            &[],
            &[],
            &[],
            None,
            secrets,
        ));
    }
    Ok(())
}

fn collect_env_names_in_case(case: &Case) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for val in case.vars.values() {
        names.extend(case::env_references(&Value::String(val.clone())));
    }
    for obs in &case.observe {
        names.extend(case::env_references(&obs.args));
    }
    for rule in &case.on_overlay {
        names.extend(case::env_references(&rule.when.args));
        for step in &rule.do_steps {
            names.extend(case::env_references(&step.args));
        }
    }
    for step in case.steps.iter().chain(&case.finally) {
        names.extend(case::env_references(&step.args));
    }
    names
}

fn record_set_env_secrets_in_case(case: &Case, secrets: &mut Secrets) {
    for name in collect_env_names_in_case(case) {
        if let Ok(val) = std::env::var(&name)
            && !val.is_empty()
        {
            secrets.record(&val);
        }
    }
}

/// Builds a `LoadedCase` suitable for `runner::preflight` (and live `--verify`).
///
/// When `strict_env` is `true` (`--verify`), every `${env:NAME}` must be set in
/// the host environment. When `strict_env` is `false` (offline analysis), valid
/// unset `${env:NAME}` references are substituted with benign synthetic
/// placeholders ONLY on this temporary validation copy so offline optimization
/// of flows declaring `${env:API_TOKEN}` or `${env:PASSWORD}` succeeds without
/// requiring live credentials in the operator's shell.
fn prepare_case_for_validation(
    raw: &LoadedCase,
    var_overrides: &[(String, String)],
    overridden_vars: &[String],
    strict_env: bool,
    secrets: &mut Secrets,
) -> Result<(LoadedCase, Vec<String>), String> {
    let mut loaded = raw.clone();
    let mut unset_env_vars = BTreeSet::new();

    if strict_env {
        case::expand_vars(&mut loaded.case.vars, secrets)?;
    } else {
        let url_prefix_vars = collect_url_prefix_vars(&loaded.case);
        for (name, value) in &mut loaded.case.vars {
            let url_ctx =
                is_url_field(Some(name.as_str())) || url_prefix_vars.contains(name.as_str());
            *value = expand_env_offline_safe(value, url_ctx, secrets, &mut unset_env_vars)
                .map_err(|msg| format!("variable `{name}`: {msg}"))?;
        }
        for obs in &mut loaded.case.observe {
            replace_unset_env_in_value(&mut obs.args, None, secrets, &mut unset_env_vars)?;
        }
        for rule in &mut loaded.case.on_overlay {
            replace_unset_env_in_value(&mut rule.when.args, None, secrets, &mut unset_env_vars)?;
            for step in &mut rule.do_steps {
                replace_unset_env_in_value(&mut step.args, None, secrets, &mut unset_env_vars)?;
            }
        }
        for step in loaded
            .case
            .steps
            .iter_mut()
            .chain(loaded.case.finally.iter_mut())
        {
            replace_unset_env_in_value(&mut step.args, None, secrets, &mut unset_env_vars)?;
        }
    }

    for (name, value) in var_overrides {
        loaded.case.vars.insert(name.clone(), value.clone());
    }
    loaded.overridden_vars = overridden_vars.to_vec();
    Ok((loaded, unset_env_vars.into_iter().collect()))
}

fn is_url_field(key: Option<&str>) -> bool {
    let Some(lower) = key.map(str::to_ascii_lowercase) else {
        return false;
    };
    matches!(
        lower.as_str(),
        "url" | "connect" | "endpoint" | "base_url" | "origin"
    ) || lower.ends_with("_url")
        || lower.ends_with("_endpoint")
        || lower.ends_with("_origin")
}

/// Collects variable names referenced at the start of URL-typed step/observer
/// arguments (e.g. `url: "${portal_host}/register"`) so unset `${env:...}`
/// definitions for those `vars:` entries receive a valid `http://` validation
/// placeholder offline.
fn collect_url_prefix_vars(case: &Case) -> BTreeSet<String> {
    let mut vars = BTreeSet::new();
    for obs in &case.observe {
        collect_url_prefix_vars_in_value(&obs.args, None, &mut vars);
    }
    for step in all_case_steps(case) {
        collect_url_prefix_vars_in_value(&step.args, None, &mut vars);
    }
    vars
}

fn collect_url_prefix_vars_in_value(
    value: &Value,
    parent_key: Option<&str>,
    out: &mut BTreeSet<String>,
) {
    match value {
        Value::String(text) => {
            if is_url_field(parent_key) {
                let trimmed = text.trim();
                if let Some(after) = trimmed.strip_prefix("${")
                    && let Some(end) = after.find('}')
                {
                    let name = after[..end].trim();
                    let rest = &after[end + 1..];
                    if !name.is_empty() && !name.starts_with("env:") && !rest.starts_with("://") {
                        out.insert(name.to_string());
                    }
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_url_prefix_vars_in_value(item, None, out);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                collect_url_prefix_vars_in_value(v, Some(k.as_str()), out);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn replace_unset_env_in_value(
    value: &mut Value,
    parent_key: Option<&str>,
    secrets: &mut Secrets,
    unset: &mut BTreeSet<String>,
) -> Result<(), String> {
    match value {
        Value::String(text) => {
            *text = expand_env_offline_safe(text, is_url_field(parent_key), secrets, unset)?;
        }
        Value::Array(items) => {
            for item in items {
                replace_unset_env_in_value(item, None, secrets, unset)?;
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                replace_unset_env_in_value(v, Some(k.as_str()), secrets, unset)?;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
    Ok(())
}

fn expand_env_offline_safe(
    text: &str,
    url_context: bool,
    secrets: &mut Secrets,
    unset: &mut BTreeSet<String>,
) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${env:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 6..];
        let Some(end) = after.find('}') else {
            return Err(format!("unclosed `${{env:...}}` reference in `{text}`"));
        };
        let env_name = &after[..end];
        if !is_valid_env_ident(env_name) {
            return Err(format!(
                "invalid environment variable name `{env_name}` in `${{env:{env_name}}}`"
            ));
        }
        match std::env::var(env_name) {
            Ok(val) => {
                if !val.is_empty() {
                    secrets.record(&val);
                }
                out.push_str(&val);
            }
            Err(_) => {
                unset.insert(env_name.to_string());
                if url_context && out.is_empty() && !after[end + 1..].starts_with("://") {
                    out.push_str("http://127.0.0.1:1");
                } else {
                    out.push_str(&format!("env_placeholder_{env_name}"));
                }
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn is_valid_env_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn all_case_steps(case: &Case) -> Vec<&Step> {
    let mut out = Vec::new();
    out.extend(case.steps.iter());
    out.extend(case.finally.iter());
    for rule in &case.on_overlay {
        out.push(&rule.when);
        out.extend(rule.do_steps.iter());
    }
    out
}

fn count_http_steps(case: &Case) -> usize {
    case.steps
        .iter()
        .chain(&case.finally)
        .filter(|step| step.action.starts_with("http."))
        .count()
}

/// Enforces Tier 1's strict boundary against unrequested `http.*` steps:
/// - Covers `steps`, `finally`, AND `on_overlay` (`when` + `do_steps`).
/// - Requires every candidate `http.*` step to match an existing baseline
///   `(action, method, normalized_path)` entry in multiset count, so deleting a
///   prunable baseline `http.request` (e.g. `GET /health`) can never fund a
///   newly invented API shortcut (e.g. `POST /api/register`).
fn check_tier1_http_policy(baseline: &Case, candidate: &Case) -> Result<(), String> {
    let mut baseline_multiset: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    for step in all_case_steps(baseline) {
        if step.action.starts_with("http.") {
            let sig = http_step_signature(step, &baseline.vars);
            *baseline_multiset.entry(sig).or_insert(0) += 1;
        }
    }

    let mut remaining = baseline_multiset.clone();
    for step in all_case_steps(candidate) {
        if !step.action.starts_with("http.") {
            continue;
        }
        let sig = http_step_signature(step, &candidate.vars);
        let entry = remaining.get_mut(&sig).filter(|count| **count > 0);
        if let Some(count) = entry {
            *count -= 1;
        } else {
            return Err(format!(
                "Tier 1 (`da optimize` default) forbids introducing new `http.*` step `{}` (`{} {}`); pass `--allow-api-shortcuts` to opt into Tier 2 API shortcut rewrites",
                sig.0, sig.1, sig.2
            ));
        }
    }
    Ok(())
}

fn http_step_signature(step: &Step, vars: &BTreeMap<String, String>) -> (String, String, String) {
    let method = step
        .args
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .trim()
        .to_ascii_uppercase();
    let raw_url = step
        .args
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let expanded = substitute_case_vars(raw_url, vars);
    let path = normalize_url_path_signature(&expanded);
    (step.action.clone(), method, path)
}

fn substitute_case_vars(raw: &str, vars: &BTreeMap<String, String>) -> String {
    let mut current = raw.to_string();
    for _ in 0..4 {
        let mut next = String::with_capacity(current.len());
        let mut rest = current.as_str();
        let mut replaced = false;
        while let Some(start) = rest.find("${") {
            next.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let Some(end) = after.find('}') else {
                next.push_str(&rest[start..]);
                rest = "";
                break;
            };
            let name = after[..end].trim();
            if let Some(val) = vars.get(name) {
                next.push_str(val);
                replaced = true;
            } else {
                next.push_str(&rest[start..start + 2 + end + 1]);
            }
            rest = &after[end + 1..];
        }
        next.push_str(rest);
        current = next;
        if !replaced {
            break;
        }
    }
    current
}

fn normalize_url_path_signature(url: &str) -> String {
    let without_frag = url.split_once('#').map_or(url, |(before, _)| before);
    let without_query = without_frag
        .split_once('?')
        .map_or(without_frag, |(before, _)| before);
    let path = if let Some((_, after_scheme)) = without_query.split_once("://") {
        after_scheme
            .find('/')
            .map_or("/", |slash| &after_scheme[slash..])
    } else if let Some(after_placeholder) = without_query.strip_prefix("${")
        && let Some(end) = after_placeholder.find('}')
    {
        let tail = &after_placeholder[end + 1..];
        if tail.is_empty() { "/" } else { tail }
    } else {
        without_query
    };
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Returns `true` only when `raw` references at least one `${env:...}`
/// placeholder, contains no non-`env:` placeholders, and leaves no literal
/// credential characters outside `${env:...}` (after an optional single auth
/// scheme prefix and `:` user:pass separator).
fn is_pure_env_backed_value(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let placeholders = extract_placeholders(trimmed);
    if placeholders.is_empty() || !placeholders.iter().all(|ph| ph.starts_with("env:")) {
        return false;
    }
    let masked = mask_placeholders(trimmed);
    let mut remainder = masked.trim();
    for prefix in ["bearer ", "basic ", "token ", "apikey ", "digest "] {
        if remainder.len() >= prefix.len() && remainder[..prefix.len()].eq_ignore_ascii_case(prefix)
        {
            remainder = remainder[prefix.len()..].trim();
            break;
        }
    }
    remainder
        .replace("<PH>", "")
        .replace(':', "")
        .trim()
        .is_empty()
}

/// Hard credential hygiene gate enforced across both Tier 1 and Tier 2.
fn check_credential_hygiene(
    baseline: &Case,
    baseline_yaml: &str,
    candidate: &Case,
    candidate_yaml: &str,
    secrets: &Secrets,
) -> Result<(), String> {
    let baseline_literals = collect_case_string_literals(baseline);
    let secret_policy = SecretColumnPolicy::default();

    // 0. Reject echoed resolved env secrets while avoiding false positives when
    //    an unrelated active env value (e.g. `TEST_ENV=test`) already appeared
    //    as an untouched substring in the baseline YAML.
    if secrets.redact(baseline_yaml) == baseline_yaml {
        if secrets.redact(candidate_yaml) != candidate_yaml {
            return Err(
                "candidate YAML echoed a resolved secret value; keep secrets behind `${env:...}` placeholders"
                    .to_string(),
            );
        }
    } else {
        let mut candidate_strings: Vec<&str> =
            candidate.vars.values().map(String::as_str).collect();
        for obs in &candidate.observe {
            collect_value_strings(&obs.args, &mut candidate_strings);
        }
        for step in all_case_steps(candidate) {
            collect_value_strings(&step.args, &mut candidate_strings);
        }
        for s in candidate_strings {
            let trimmed = s.trim();
            if !trimmed.is_empty()
                && !baseline_literals.contains(trimmed)
                && secrets.redact(trimmed) != trimmed
            {
                return Err(
                    "candidate YAML echoed a resolved secret value; keep secrets behind `${env:...}` placeholders"
                        .to_string(),
                );
            }
        }
    }

    // 1. Check candidate `vars:` for newly introduced literal or mixed-literal secrets.
    for (name, val) in &candidate.vars {
        let trimmed = val.trim();
        if trimmed.is_empty() || baseline_literals.contains(trimmed) {
            continue;
        }
        if secret_policy.is_secret_column(name) {
            if !is_pure_env_backed_value(trimmed) {
                return Err(format!(
                    "candidate `vars.{name}` introduces a hardcoded or mixed-literal secret; reference `${{env:...}}` exclusively"
                ));
            }
            continue;
        }
        if contains_raw_bearer_or_jwt(trimmed) && !is_pure_env_backed_value(trimmed) {
            return Err(format!(
                "candidate `vars.{name}` introduces a raw credential/JWT token; reference `${{env:...}}` instead"
            ));
        }
    }

    // 2. Walk every candidate step in order so we know which variables were
    //    produced by earlier `save:` steps (allowed inside auth headers/cookies/params).
    let mut saved_vars: BTreeSet<String> = BTreeSet::new();
    for (idx, step) in candidate.steps.iter().enumerate() {
        check_step_credentials(
            &format!("step {}", idx + 1),
            step,
            &candidate.vars,
            &saved_vars,
            &baseline_literals,
        )?;
        for saved in &step.save {
            saved_vars.insert(saved.name.clone());
        }
    }
    for (idx, step) in candidate.finally.iter().enumerate() {
        check_step_credentials(
            &format!("finally step {}", idx + 1),
            step,
            &candidate.vars,
            &saved_vars,
            &baseline_literals,
        )?;
        for saved in &step.save {
            saved_vars.insert(saved.name.clone());
        }
    }
    for rule in &candidate.on_overlay {
        check_step_credentials(
            &format!("on_overlay `{}` when", rule.name),
            &rule.when,
            &candidate.vars,
            &saved_vars,
            &baseline_literals,
        )?;
        for (idx, step) in rule.do_steps.iter().enumerate() {
            check_step_credentials(
                &format!("on_overlay `{}` do step {}", rule.name, idx + 1),
                step,
                &candidate.vars,
                &saved_vars,
                &baseline_literals,
            )?;
        }
    }

    Ok(())
}

fn check_step_credentials(
    label: &str,
    step: &Step,
    candidate_vars: &BTreeMap<String, String>,
    saved_vars: &BTreeSet<String>,
    baseline_literals: &BTreeSet<String>,
) -> Result<(), String> {
    let secret_policy = SecretColumnPolicy::default();

    if let Some(obj) = step.args.as_object() {
        if let Some(headers) = obj.get("headers").and_then(Value::as_object) {
            for (header_name, header_val) in headers {
                if is_sensitive_header_name(header_name) {
                    let Some(raw) = header_val.as_str() else {
                        return Err(format!(
                            "{label} (`{}`): sensitive header `{header_name}` must be a string referencing `${{env:...}}` or a previously `save:`d variable",
                            step.action
                        ));
                    };
                    validate_sensitive_header_value(
                        label,
                        &step.action,
                        header_name,
                        raw,
                        candidate_vars,
                        saved_vars,
                    )?;
                }
            }
        }

        if step.action == "browser.set_cookies"
            && let Some(cookies) = obj.get("cookies").and_then(Value::as_array)
        {
            for cookie in cookies {
                if let Some(val) = cookie.get("value").and_then(Value::as_str) {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() && !baseline_literals.contains(trimmed) {
                        validate_secret_placeholder_value(
                            label,
                            &step.action,
                            "cookie value",
                            trimmed,
                            candidate_vars,
                            saved_vars,
                        )?;
                    }
                }
            }
        }

        if let Some(query_map) = obj.get("query").and_then(Value::as_object) {
            for (param_name, param_val) in query_map {
                if secret_policy.is_secret_column(param_name) {
                    let Some(raw) = param_val.as_str() else {
                        return Err(format!(
                            "{label} (`{}`): secret query parameter `{param_name}` must reference `${{env:...}}` or a previously `save:`d variable",
                            step.action
                        ));
                    };
                    let trimmed = raw.trim();
                    if !trimmed.is_empty() && !baseline_literals.contains(trimmed) {
                        validate_secret_placeholder_value(
                            label,
                            &step.action,
                            &format!("query parameter `{param_name}`"),
                            trimmed,
                            candidate_vars,
                            saved_vars,
                        )?;
                    }
                }
            }
        }

        for url_key in ["url", "connect", "endpoint"] {
            if let Some(url) = obj.get(url_key).and_then(Value::as_str)
                && !baseline_literals.contains(url.trim())
            {
                if has_literal_url_userinfo(url) {
                    return Err(format!(
                        "{label} (`{}`): literal credentials in `{url_key}` userinfo are forbidden",
                        step.action
                    ));
                }
                check_url_secret_params(
                    label,
                    &step.action,
                    url_key,
                    url,
                    candidate_vars,
                    saved_vars,
                    &secret_policy,
                )?;
            }
        }
    }

    // Check all string values in step args for newly introduced raw Bearer/Basic/JWT tokens.
    let mut step_strings = Vec::new();
    collect_value_strings(&step.args, &mut step_strings);
    for text in step_strings {
        let trimmed = text.trim();
        if contains_raw_bearer_or_jwt(trimmed) && !baseline_literals.contains(trimmed) {
            return Err(format!(
                "{label} (`{}`): literal auth token or JWT is forbidden; reference `${{env:...}}` or a `save:`d variable",
                step.action
            ));
        }
    }
    Ok(())
}

fn check_url_secret_params(
    label: &str,
    action: &str,
    url_key: &str,
    url: &str,
    candidate_vars: &BTreeMap<String, String>,
    saved_vars: &BTreeSet<String>,
    secret_policy: &SecretColumnPolicy,
) -> Result<(), String> {
    let (before_frag, frag_opt) = match url.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (url, None),
    };
    let mut param_slices: Vec<&str> = Vec::new();
    if let Some((_, query)) = before_frag.split_once('?') {
        param_slices.push(query);
    }
    if let Some(frag) = frag_opt {
        if let Some((_, fquery)) = frag.split_once('?') {
            param_slices.push(fquery);
        } else if frag.contains('=') {
            param_slices.push(frag);
        }
    }
    for slice in param_slices {
        for pair in slice.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && secret_policy.is_secret_column(k.trim())
            {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    validate_secret_placeholder_value(
                        label,
                        action,
                        &format!("`{url_key}` parameter `{}`", k.trim()),
                        trimmed,
                        candidate_vars,
                        saved_vars,
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// Validates that a secret value (cookie value, secret query param, etc.) is
/// composed exclusively of `${env:...}`, previously `save:`d variables, or
/// purely env-backed `vars:` entries with zero literal token material.
fn validate_secret_placeholder_value(
    label: &str,
    action: &str,
    field_desc: &str,
    raw: &str,
    candidate_vars: &BTreeMap<String, String>,
    saved_vars: &BTreeSet<String>,
) -> Result<(), String> {
    let placeholders = extract_placeholders(raw);
    if placeholders.is_empty() {
        return Err(format!(
            "{label} (`{action}`): literal {field_desc} is forbidden; reference `${{env:...}}` or a previously `save:`d variable"
        ));
    }
    for ph in &placeholders {
        if ph.starts_with("env:") || saved_vars.contains(ph) {
            continue;
        }
        if let Some(var_val) = candidate_vars.get(ph) {
            if is_pure_env_backed_value(var_val) {
                continue;
            }
            return Err(format!(
                "{label} (`{action}`): {field_desc} references hardcoded or mixed-literal `vars.{ph}`; use `${{env:...}}` or a previously `save:`d variable"
            ));
        }
    }
    let residual = mask_placeholders(raw).replace("<PH>", "");
    if !residual.trim().is_empty() {
        return Err(format!(
            "{label} (`{action}`): {field_desc} contains literal credential characters outside `${{...}}`; use `${{env:...}}` or a previously `save:`d variable"
        ));
    }
    Ok(())
}

fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "api-key"
            | "x-auth-token"
            | "x-access-token"
            | "x-session-token"
            | "x-csrf-token"
            | "x-xsrf-token"
    ) || [
        "secret", "token", "password", "passwd", "apikey", "api-key", "cookie", "auth",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn validate_sensitive_header_value(
    label: &str,
    action: &str,
    header_name: &str,
    raw: &str,
    candidate_vars: &BTreeMap<String, String>,
    saved_vars: &BTreeSet<String>,
) -> Result<(), String> {
    let placeholders = extract_placeholders(raw);
    if placeholders.is_empty() {
        return Err(format!(
            "{label} (`{action}`): sensitive header `{header_name}` must reference `${{env:...}}` or a previously `save:`d variable, never a literal credential"
        ));
    }

    // Verify every placeholder inside the header is either `${env:...}`, a
    // previously `save:`d variable, or a purely env-backed `vars:` entry.
    for ph in &placeholders {
        if ph.starts_with("env:") {
            continue;
        }
        if saved_vars.contains(ph) {
            continue;
        }
        if let Some(var_val) = candidate_vars.get(ph) {
            if is_pure_env_backed_value(var_val) {
                continue;
            }
            return Err(format!(
                "{label} (`{action}`): sensitive header `{header_name}` references hardcoded or mixed-literal `vars.{ph}`; auth headers must use `${{env:...}}` or a previously `save:`d variable"
            ));
        }
    }

    // Verify no literal token characters remain outside `${...}` placeholders.
    let masked = mask_placeholders(raw);
    let lower_name = header_name.trim().to_ascii_lowercase();
    if lower_name == "cookie" || lower_name == "set-cookie" {
        for segment in masked.split(';') {
            let seg = segment.trim();
            if seg.is_empty() || seg == "<PH>" {
                continue;
            }
            if let Some((_, val_part)) = seg.split_once('=')
                && val_part.trim() == "<PH>"
            {
                continue;
            }
            return Err(format!(
                "{label} (`{action}`): sensitive header `{header_name}` contains a literal cookie value; use `${{env:...}}` or a `save:`d variable"
            ));
        }
    } else {
        let mut remainder = masked.trim();
        for prefix in ["bearer ", "basic ", "token ", "apikey ", "digest "] {
            if remainder.len() >= prefix.len()
                && remainder[..prefix.len()].eq_ignore_ascii_case(prefix)
            {
                remainder = remainder[prefix.len()..].trim();
                break;
            }
        }
        // After optional scheme prefix, only placeholders (and optional `:` separator
        // for `user:pass`) are allowed — no literal token material.
        let cleaned = remainder.replace("<PH>", "").replace(':', "");
        if !cleaned.trim().is_empty() {
            return Err(format!(
                "{label} (`{action}`): sensitive header `{header_name}` contains literal token characters outside `${{...}}`; use `${{env:...}}` or a `save:`d variable"
            ));
        }
    }
    Ok(())
}

fn extract_placeholders(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            break;
        };
        let inner = after[..end].trim();
        if !inner.is_empty() {
            out.push(inner.to_string());
        }
        rest = &after[end + 1..];
    }
    out
}

fn mask_placeholders(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        out.push_str("<PH>");
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn contains_raw_bearer_or_jwt(text: &str) -> bool {
    let masked = mask_placeholders(text);
    let lower = masked.to_ascii_lowercase();
    for scheme in ["bearer ", "basic "] {
        let mut search = lower.as_str();
        while let Some(pos) = search.find(scheme) {
            let after = search[pos + scheme.len()..].trim_start();
            let token = after.split_whitespace().next().unwrap_or("");
            if !token.is_empty() && token != "<ph>" && !token.starts_with("<ph>") {
                return true;
            }
            search = &search[pos + scheme.len()..];
        }
    }
    // Detect raw 3-segment JWT (`eyJ... . eyJ... . ...`) outside placeholders.
    for word in masked
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | '=' | '(' | ')'))
    {
        if word.starts_with("eyJ") {
            let parts: Vec<&str> = word.split('.').collect();
            if parts.len() == 3
                && parts.iter().all(|p| {
                    p.len() >= 8
                        && p.chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                })
            {
                return true;
            }
        }
    }
    false
}

fn has_literal_url_userinfo(url: &str) -> bool {
    let Some((_, after_scheme)) = url.split_once("://") else {
        return false;
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let Some((userinfo, _)) = authority.split_once('@') else {
        return false;
    };
    let cleaned = mask_placeholders(userinfo)
        .replace("<PH>", "")
        .replace(':', "");
    !cleaned.trim().is_empty()
}

fn collect_case_string_literals(case: &Case) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    for val in case.vars.values() {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            set.insert(trimmed.to_string());
        }
    }
    let mut buf = Vec::new();
    for obs in &case.observe {
        collect_value_strings(&obs.args, &mut buf);
    }
    for step in all_case_steps(case) {
        collect_value_strings(&step.args, &mut buf);
    }
    for s in buf {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            set.insert(trimmed.to_string());
        }
    }
    set
}

fn collect_value_strings<'a>(val: &'a Value, out: &mut Vec<&'a str>) {
    match val {
        Value::String(s) => out.push(s.as_str()),
        Value::Array(items) => {
            for item in items {
                collect_value_strings(item, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_value_strings(v, out);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Enforces the anti-Goodhart contract preservation gate:
/// 1. `core::strength::compare_strength` rejects all assertion removals,
///    matcher weakenings, `optional: true` changes, widened retries, newly
///    added fragile locator warnings, and filter exclusions on matched steps.
/// 2. `step_deleted` is allowed for assertion-free baseline steps (redundant
///    click/scroll pruning). Under Tier 1, deleting any baseline step carrying
///    `expect:` is always rejected. Under Tier 2 (`allow_api_shortcuts`), a
///    UI assertion step may be cross-layer replaced by an `http.*` step ONLY
///    when non-optional assertion count, strict (non-`exists`) matcher count,
///    `finally` assertions, optional-step count, and every `save:` variable are
///    all preserved without weakening.
/// 3. Every baseline `save:` variable name must still be produced by the
///    candidate case.
fn check_contract_preservation(
    case_path: &Path,
    baseline: &LoadedCase,
    candidate: &LoadedCase,
    allow_api_shortcuts: bool,
    registry: &Registry,
    secrets: &mut Secrets,
) -> Vec<StrengthFinding> {
    let single_input = std::slice::from_ref(&case_path.to_path_buf()).to_vec();
    let raw_findings = strength::compare_strength(
        &StrengthCheck {
            baseline_inputs: &single_input,
            baseline_cases: std::slice::from_ref(baseline),
            candidate_inputs: &single_input,
            candidate_cases: std::slice::from_ref(candidate),
            baseline_hooks: &[],
            candidate_hooks: &[],
            registry,
            filters: &Filters::default(),
            acknowledged: false,
        },
        secrets,
    );

    let tier2_cross_layer_rewrite =
        allow_api_shortcuts && count_http_steps(&candidate.case) > count_http_steps(&baseline.case);

    let mut blocking = Vec::new();
    for finding in raw_findings {
        if finding.kind == "step_deleted" {
            if deleted_baseline_step_had_expectations(&baseline.case, &finding.message)
                && !tier2_cross_layer_rewrite
            {
                blocking.push(StrengthFinding {
                    kind: "assertion_step_deleted",
                    ..finding
                });
            }
        } else {
            blocking.push(finding);
        }
    }

    let count_non_optional_expects = |steps: &[Step]| -> (usize, usize) {
        let mut total = 0usize;
        let mut strict = 0usize;
        for step in steps {
            if step.optional {
                continue;
            }
            for exp in &step.expect {
                total += 1;
                if !matches!(exp.matcher, Matcher::Exists(_)) {
                    strict += 1;
                }
            }
        }
        (total, strict)
    };

    let (base_main_total, base_main_strict) = count_non_optional_expects(&baseline.case.steps);
    let (base_fin_total, base_fin_strict) = count_non_optional_expects(&baseline.case.finally);
    let (cand_main_total, cand_main_strict) = count_non_optional_expects(&candidate.case.steps);
    let (cand_fin_total, cand_fin_strict) = count_non_optional_expects(&candidate.case.finally);

    let base_expects = base_main_total + base_fin_total;
    let cand_expects = cand_main_total + cand_fin_total;
    if cand_expects < base_expects
        && !blocking
            .iter()
            .any(|f| matches!(f.kind, "assertion_removed" | "assertion_step_deleted"))
    {
        blocking.push(StrengthFinding {
            file: candidate.path.clone(),
            baseline_file: baseline.path.clone(),
            case_name: candidate.case.name.clone(),
            kind: "assertion_removed",
            message: format!(
                "non-optional `expect:` assertions dropped from {base_expects} to {cand_expects}"
            ),
            acknowledged: false,
        });
    }

    if cand_fin_total < base_fin_total && !blocking.iter().any(|f| f.kind == "assertion_removed") {
        blocking.push(StrengthFinding {
            file: candidate.path.clone(),
            baseline_file: baseline.path.clone(),
            case_name: candidate.case.name.clone(),
            kind: "assertion_removed",
            message: format!(
                "`finally` assertions dropped from {base_fin_total} to {cand_fin_total}"
            ),
            acknowledged: false,
        });
    }

    let base_strict = base_main_strict + base_fin_strict;
    let cand_strict = cand_main_strict + cand_fin_strict;
    if cand_strict < base_strict && !blocking.iter().any(|f| f.kind == "matcher_weakened") {
        blocking.push(StrengthFinding {
            file: candidate.path.clone(),
            baseline_file: baseline.path.clone(),
            case_name: candidate.case.name.clone(),
            kind: "matcher_weakened",
            message: format!(
                "strict non-optional assertions dropped from {base_strict} to {cand_strict} (cannot weaken value assertions to `exists`)"
            ),
            acknowledged: false,
        });
    }

    let base_optional = baseline
        .case
        .steps
        .iter()
        .chain(&baseline.case.finally)
        .filter(|s| s.optional)
        .count();
    let cand_optional = candidate
        .case
        .steps
        .iter()
        .chain(&candidate.case.finally)
        .filter(|s| s.optional)
        .count();
    if cand_optional > base_optional && !blocking.iter().any(|f| f.kind == "step_made_optional") {
        blocking.push(StrengthFinding {
            file: candidate.path.clone(),
            baseline_file: baseline.path.clone(),
            case_name: candidate.case.name.clone(),
            kind: "step_made_optional",
            message: format!(
                "optional steps increased from {base_optional} to {cand_optional}; optimization cannot mark required steps `optional: true`"
            ),
            acknowledged: false,
        });
    }

    let base_saves: BTreeSet<&str> = baseline
        .case
        .steps
        .iter()
        .chain(&baseline.case.finally)
        .flat_map(|s| s.save.iter().map(|sv| sv.name.as_str()))
        .collect();
    let cand_saves: BTreeSet<&str> = candidate
        .case
        .steps
        .iter()
        .chain(&candidate.case.finally)
        .flat_map(|s| s.save.iter().map(|sv| sv.name.as_str()))
        .collect();
    for missing in base_saves.difference(&cand_saves) {
        blocking.push(StrengthFinding {
            file: candidate.path.clone(),
            baseline_file: baseline.path.clone(),
            case_name: candidate.case.name.clone(),
            kind: "saved_var_dropped",
            message: format!("baseline `save:` variable `{missing}` is missing in optimized YAML"),
            acknowledged: false,
        });
    }

    blocking
}

fn deleted_baseline_step_had_expectations(baseline: &Case, message: &str) -> bool {
    if let Some(rest) = message.strip_prefix("baseline finally step ") {
        let num = rest
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<usize>().ok());
        return num
            .and_then(|n| n.checked_sub(1))
            .and_then(|idx| baseline.finally.get(idx))
            .is_none_or(|step| !step.expect.is_empty());
    }
    if let Some(rest) = message.strip_prefix("baseline step ") {
        let num = rest
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<usize>().ok());
        return num
            .and_then(|n| n.checked_sub(1))
            .and_then(|idx| baseline.steps.get(idx))
            .is_none_or(|step| !step.expect.is_empty());
    }
    true
}

/// Loads bounded, secret-redacted summaries of reports and DOM/AX snapshots from `--trace`.
fn load_trace_summary(root: &Path, secrets: &Secrets) -> Result<Vec<Value>, String> {
    let mut files = Vec::new();
    collect_trace_files(root, root, 0, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut entries = Vec::new();
    let mut total_bytes = 0usize;

    for (rel, full_path) in files {
        if entries.len() >= MAX_TRACE_FILES || total_bytes >= MAX_TRACE_TOTAL_BYTES {
            break;
        }
        let Ok(raw) = fs::read_to_string(&full_path) else {
            continue;
        };
        let redacted_raw = secrets.redact(&raw);
        let file_name = full_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        let entry = if file_name == "report.json" {
            match serde_json::from_str::<Value>(&redacted_raw) {
                Ok(parsed) => summarize_report_json(&rel, &parsed, secrets),
                Err(_) => json!({
                    "file": rel,
                    "kind": "text",
                    "excerpt": truncate_utf8(&redacted_raw, MAX_TRACE_FILE_BYTES),
                }),
            }
        } else {
            let kind = if file_name.ends_with(".html") {
                "dom"
            } else if file_name.ends_with(".json") {
                "snapshot"
            } else {
                "text"
            };
            json!({
                "file": rel,
                "kind": kind,
                "excerpt": truncate_utf8(&redacted_raw, MAX_TRACE_FILE_BYTES),
            })
        };

        let size = entry.to_string().len();
        if total_bytes.saturating_add(size) > MAX_TRACE_TOTAL_BYTES && !entries.is_empty() {
            break;
        }
        total_bytes = total_bytes.saturating_add(size);
        entries.push(entry);
    }

    Ok(entries)
}

fn collect_trace_files(
    root: &Path,
    current: &Path,
    depth: usize,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    if depth > MAX_TRACE_DEPTH {
        return Ok(());
    }
    let dir_entries = fs::read_dir(current).map_err(|err| {
        format!(
            "could not read `--trace` directory `{}`: {err}",
            paths::display(current)
        )
    })?;
    for entry in dir_entries {
        let entry = entry.map_err(|err| {
            format!(
                "could not read entry in `--trace` directory `{}`: {err}",
                paths::display(current)
            )
        })?;
        let path = entry.path();
        if path.is_dir() {
            collect_trace_files(root, &path, depth + 1, out)?;
        } else if path.is_file() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let interesting = matches!(
                name.as_str(),
                "report.json"
                    | "snapshot.json"
                    | "ax.json"
                    | "ax-tree.json"
                    | "dom.json"
                    | "dom.txt"
                    | "dom.html"
                    | "uia-tree.json"
                    | "steps.jsonl"
            ) || name.ends_with("snapshot.json")
                || name.ends_with("dom.txt")
                || name.ends_with("dom.html")
                || name.ends_with("uia-tree.json")
                || name.ends_with("ax-tree.json");
            if interesting {
                let rel = path
                    .strip_prefix(root)
                    .map(paths::display)
                    .unwrap_or_else(|_| paths::display(&path));
                out.push((rel, path));
            }
        }
    }
    Ok(())
}

fn summarize_report_json(rel: &str, value: &Value, secrets: &Secrets) -> Value {
    let steps: Vec<Value> = value
        .get("steps")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|step| {
                    json!({
                        "name": step.get("name"),
                        "status": step.get("status"),
                        "duration_ms": step.get("duration_ms"),
                        "args": step.get("args"),
                        "error": step.get("error"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    secrets.redact_json(&json!({
        "file": rel,
        "kind": "report",
        "name": value.get("name"),
        "status": value.get("status"),
        "duration_ms": value.get("duration_ms"),
        "steps": steps,
    }))
}

/// Loads bounded, credential-stripped, secret-redacted entries from `--network <FILE.jsonl>`.
fn load_network_entries(path: &Path, secrets: &Secrets) -> Result<Vec<Value>, String> {
    let raw = fs::read_to_string(path).map_err(|err| {
        format!(
            "could not read `--network` file `{}`: {err}",
            paths::display(path)
        )
    })?;
    let mut entries = Vec::new();
    let mut total_bytes = 0usize;

    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: Value = serde_json::from_str(trimmed).map_err(|err| {
            format!(
                "{}: line {}: invalid `--network` JSONL entry: {err}",
                paths::display(path),
                idx + 1
            )
        })?;
        let scrubbed = scrub_network_entry(&parsed, secrets);
        let size = scrubbed.to_string().len();
        if entries.len() >= MAX_NETWORK_ENTRIES
            || (total_bytes.saturating_add(size) > MAX_NETWORK_TOTAL_BYTES && !entries.is_empty())
        {
            break;
        }
        total_bytes = total_bytes.saturating_add(size);
        entries.push(scrubbed);
    }

    Ok(entries)
}

fn scrub_network_entry(value: &Value, secrets: &Secrets) -> Value {
    let policy = SecretColumnPolicy::default();
    match value {
        Value::Object(obj) => {
            let mut clean = Map::new();
            for (k, v) in obj {
                let lower = k.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "request_headers" | "response_headers" | "headers"
                ) {
                    if let Some(hdrs) = v.as_object() {
                        let mut filtered = Map::new();
                        for (hk, hv) in hdrs {
                            if !is_sensitive_header_name(hk) {
                                filtered.insert(hk.clone(), secrets.redact_json(hv));
                            }
                        }
                        clean.insert(k.clone(), Value::Object(filtered));
                    }
                    continue;
                }
                if matches!(
                    lower.as_str(),
                    "url" | "request_url" | "redirect_url" | "location"
                ) && let Some(raw_url) = v.as_str()
                {
                    clean.insert(
                        k.clone(),
                        Value::String(secrets.redact(&scrub_url_credentials(raw_url))),
                    );
                    continue;
                }
                if matches!(
                    lower.as_str(),
                    "post_data"
                        | "postdata"
                        | "body"
                        | "request_body"
                        | "response_body"
                        | "request_body_preview"
                        | "response_body_preview"
                        | "payload"
                ) {
                    if let Some(body) = v.as_str() {
                        let scrubbed = scrub_network_body(body, secrets);
                        clean.insert(k.clone(), Value::String(truncate_utf8(&scrubbed, 2048)));
                    } else {
                        let mut cloned = v.clone();
                        scrub_json_sensitive_keys(&mut cloned);
                        clean.insert(k.clone(), secrets.redact_json(&cloned));
                    }
                    continue;
                }
                if policy.is_secret_column(&lower) {
                    clean.insert(k.clone(), Value::String("***".to_string()));
                    continue;
                }
                match v {
                    Value::Object(_) | Value::Array(_) => {
                        clean.insert(k.clone(), scrub_network_entry(v, secrets));
                    }
                    _ => {
                        clean.insert(k.clone(), secrets.redact_json(v));
                    }
                }
            }
            Value::Object(clean)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| scrub_network_entry(item, secrets))
                .collect(),
        ),
        _ => secrets.redact_json(value),
    }
}

fn scrub_url_credentials(url: &str) -> String {
    let without_userinfo = if let Some((scheme, after)) = url.split_once("://") {
        let auth_end = after.find(['/', '?', '#']).unwrap_or(after.len());
        let authority = &after[..auth_end];
        if let Some((_, host)) = authority.split_once('@') {
            format!("{scheme}://***@{host}{}", &after[auth_end..])
        } else {
            url.to_string()
        }
    } else {
        url.to_string()
    };

    let policy = SecretColumnPolicy::default();
    let scrub_query = |q: &str| -> String {
        q.split('&')
            .map(|pair| {
                if let Some((k, _)) = pair.split_once('=')
                    && policy.is_secret_column(k)
                {
                    format!("{k}=***")
                } else {
                    pair.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("&")
    };

    let (before_frag, frag_opt) = match without_userinfo.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (without_userinfo.as_str(), None),
    };
    let mut out = if let Some((base, query)) = before_frag.split_once('?') {
        format!("{base}?{}", scrub_query(query))
    } else {
        before_frag.to_string()
    };
    if let Some(frag) = frag_opt {
        out.push('#');
        if let Some((fbase, fquery)) = frag.split_once('?') {
            out.push_str(fbase);
            out.push('?');
            out.push_str(&scrub_query(fquery));
        } else if frag.contains('=') {
            out.push_str(&scrub_query(frag));
        } else {
            out.push_str(frag);
        }
    }
    out
}

fn scrub_network_body(body: &str, secrets: &Secrets) -> String {
    let trimmed = body.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(mut parsed) = serde_json::from_str::<Value>(trimmed) {
            scrub_json_sensitive_keys(&mut parsed);
            return secrets.redact(&parsed.to_string());
        }
        return "[omitted: unparseable JSON body]".to_string();
    }
    let policy = SecretColumnPolicy::default();
    if trimmed.contains('=') && !trimmed.contains('<') {
        let scrubbed_lines: Vec<String> = body
            .lines()
            .map(|line| {
                line.split('&')
                    .map(|pair| {
                        if let Some((k, _)) = pair.split_once('=')
                            && policy.is_secret_column(k)
                        {
                            format!("{k}=***")
                        } else {
                            pair.to_string()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("&")
            })
            .collect();
        return secrets.redact(&scrubbed_lines.join("\n"));
    }
    secrets.redact(body)
}

fn scrub_json_sensitive_keys(value: &mut Value) {
    let policy = SecretColumnPolicy::default();
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if policy.is_secret_column(k) {
                    *v = Value::String("***".to_string());
                } else {
                    scrub_json_sensitive_keys(v);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                scrub_json_sensitive_keys(item);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...[truncated]", &s[..end])
}

fn normalize_line_endings(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// Pure-Rust LCS unified diff generator with 3 lines of context and zero external crates.
pub(crate) fn unified_diff(
    old_label: &str,
    new_label: &str,
    old_text: &str,
    new_text: &str,
) -> String {
    let old_norm = normalize_line_endings(old_text);
    let new_norm = normalize_line_endings(new_text);
    if old_norm == new_norm {
        return String::new();
    }
    let old_lines: Vec<&str> = old_norm.lines().collect();
    let new_lines: Vec<&str> = new_norm.lines().collect();
    let m = old_lines.len();
    let n = new_lines.len();

    // Compute LCS DP table (case YAML files are small, typically < 1000 lines).
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i][j] = if old_lines[i] == new_lines[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    #[derive(Clone, Copy)]
    enum Edit<'a> {
        Equal(&'a str),
        Delete(&'a str),
        Insert(&'a str),
    }

    let mut edits = Vec::with_capacity(m + n);
    let (mut i, mut j) = (0usize, 0usize);
    while i < m && j < n {
        if old_lines[i] == new_lines[j] {
            edits.push(Edit::Equal(old_lines[i]));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            edits.push(Edit::Delete(old_lines[i]));
            i += 1;
        } else {
            edits.push(Edit::Insert(new_lines[j]));
            j += 1;
        }
    }
    while i < m {
        edits.push(Edit::Delete(old_lines[i]));
        i += 1;
    }
    while j < n {
        edits.push(Edit::Insert(new_lines[j]));
        j += 1;
    }

    let context = 3usize;
    let changed_indices: Vec<usize> = edits
        .iter()
        .enumerate()
        .filter_map(|(idx, e)| (!matches!(e, Edit::Equal(_))).then_some(idx))
        .collect();
    if changed_indices.is_empty() {
        return String::new();
    }

    // Group edits into hunks separated by at most 2 * context equal lines.
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for idx in changed_indices {
        let start = idx.saturating_sub(context);
        let end = (idx + context + 1).min(edits.len());
        if let Some(last) = hunks.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            hunks.push((start, end));
        }
    }

    let mut out = format!("--- {old_label}\n+++ {new_label}\n");
    for (h_start, h_end) in hunks {
        let mut old_start = 1usize;
        let mut new_start = 1usize;
        for edit in &edits[..h_start] {
            match edit {
                Edit::Equal(_) => {
                    old_start += 1;
                    new_start += 1;
                }
                Edit::Delete(_) => old_start += 1,
                Edit::Insert(_) => new_start += 1,
            }
        }
        let mut old_count = 0usize;
        let mut new_count = 0usize;
        for edit in &edits[h_start..h_end] {
            match edit {
                Edit::Equal(_) => {
                    old_count += 1;
                    new_count += 1;
                }
                Edit::Delete(_) => old_count += 1,
                Edit::Insert(_) => new_count += 1,
            }
        }
        out.push_str(&format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
        ));
        for edit in &edits[h_start..h_end] {
            match edit {
                Edit::Equal(line) => {
                    out.push(' ');
                    out.push_str(line);
                    out.push('\n');
                }
                Edit::Delete(line) => {
                    out.push('-');
                    out.push_str(line);
                    out.push('\n');
                }
                Edit::Insert(line) => {
                    out.push('+');
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
    }
    out
}

fn describe_verify_failure(outcome: &RunOutcome) -> String {
    match outcome {
        RunOutcome::Rejected { errors } => errors
            .iter()
            .map(|e| e.message.as_str())
            .collect::<Vec<_>>()
            .join("; "),
        RunOutcome::NoMatch { message } => message.clone(),
        RunOutcome::Completed(report) => {
            for case in &report.cases {
                if case.status == CaseStatus::Passed {
                    continue;
                }
                for step in case.steps.iter().chain(&case.finally) {
                    if let Some(problem) = &step.error {
                        return format!("{}: {}", step.name, problem.message);
                    }
                }
                if let Some(problem) = &case.error {
                    return problem.message.clone();
                }
            }
            "one or more steps did not pass".to_string()
        }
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

#[allow(
    clippy::too_many_arguments,
    reason = "human-readable optimize report combines metadata, changes, suggestions, verification status, and diff"
)]
fn render_success_text(
    case_path: &Path,
    tier: &str,
    destination: Option<&Path>,
    dry_run: bool,
    steps_before: usize,
    steps_after: usize,
    summary: &str,
    changes: &[OptimizationChange],
    suggestions: &[ApiShortcutSuggestion],
    required_env_vars: &[String],
    verified_zero_token: bool,
    verify_duration_ms: Option<u64>,
    diff: &str,
    optimized_yaml: &str,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "da optimize ({tier}): `{}` ({steps_before} -> {steps_after} steps)\n",
        paths::display(case_path)
    ));
    out.push_str(&format!("Summary: {summary}\n"));
    if !changes.is_empty() {
        out.push_str("Changes:\n");
        for ch in changes {
            out.push_str(&format!("  - [{}] {}\n", ch.category, ch.description));
        }
    }
    if !suggestions.is_empty() {
        out.push_str("API Shortcut Suggestions (re-run with `--allow-api-shortcuts` to apply):\n");
        for sug in suggestions {
            let deps = if sug.auth_dependencies.is_empty() {
                String::new()
            } else {
                format!(" [auth: {}]", sug.auth_dependencies.join(", "))
            };
            out.push_str(&format!(
                "  - {} {} (steps {:?}){deps}: {}\n",
                sug.method, sug.url, sug.steps, sug.rationale
            ));
        }
    }
    if !required_env_vars.is_empty() {
        out.push_str(&format!(
            "Required env vars: {}\n",
            required_env_vars.join(", ")
        ));
    }
    out.push_str("  - offline gates (lint + contract preservation + credential hygiene): PASS\n");
    if verified_zero_token {
        let ms = verify_duration_ms.unwrap_or(0);
        out.push_str(&format!(
            "  - live zero-token `--verify` replay: PASS ({ms} ms, 0 model calls)\n"
        ));
    } else {
        out.push_str(
            "  - live zero-token `--verify` replay: not run (pass `--verify` to execute live)\n",
        );
    }
    if let Some(dest) = destination {
        out.push_str(&format!("  - wrote: {}\n", paths::display(dest)));
    } else if dry_run {
        out.push_str("  - mode: dry-run (pass `--out <FILE>` or `--in-place` to save)\n");
    }
    if !diff.is_empty() {
        out.push_str("\n--- diff ---\n");
        out.push_str(diff);
    }
    if dry_run && diff.is_empty() {
        out.push_str("\n--- candidate YAML (unchanged) ---\n");
        out.push_str(optimized_yaml);
    }
    out
}

#[allow(
    clippy::too_many_arguments,
    reason = "structured optimize failure preserves advisory suggestions, findings, and audit metadata"
)]
fn failure_outcome(
    req: &OptimizeRequest,
    exit_code: ExitCode,
    kind: &'static str,
    message: String,
    changes: &[OptimizationChange],
    suggestions: &[ApiShortcutSuggestion],
    lint_findings: &[StrengthFinding],
    audit: Option<&ModelAudit>,
    secrets: &Secrets,
) -> OptimizeOutcome {
    let redacted_msg = secrets.redact(&message);
    let tier = if req.allow_api_shortcuts {
        "tier2_api_shortcuts"
    } else {
        "tier1_ui_only"
    };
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
        "tier": tier,
        "case": paths::display(&req.case_path),
        "wrote": false,
        "error": {
            "kind": kind,
            "message": redacted_msg,
        },
        "changes": changes,
        "api_shortcut_suggestions": suggestions,
        "offline_gates_passed": false,
        "lint_findings": finding_items,
        "verified_zero_token": false,
        "model": audit.map(|a| a.model.clone()),
        "latency_ms": audit.map(|a| a.latency_ms),
        "usage": audit.and_then(|a| a.usage.clone()),
        "trace_id": audit.and_then(|a| a.trace_id.clone()),
    });
    let text = format!("da optimize: {redacted_msg}\n");
    OptimizeOutcome {
        exit_code,
        payload: secrets.redact_json(&payload),
        text: secrets.redact(&text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_hygiene_accepts_env_and_saved_auth_headers_and_rejects_literals() {
        let baseline_yaml = r#"name: Signup
steps:
  - http.request:
      method: GET
      url: "https://example.test/csrf"
    save:
      csrf_tok: $.body.csrf
"#;
        let baseline = case::parse(baseline_yaml).expect("parse baseline");

        // 1. Clean `${env:...}` + `save:`d header passes.
        let clean_yaml = r#"name: Signup
vars:
  pure_auth: "${env:USER}:${env:PASS}"
  pure_sid: "${env:SESSION_ID}"
steps:
  - http.request:
      method: GET
      url: "https://example.test/csrf"
    save:
      csrf_tok: $.body.csrf
  - http.request:
      method: POST
      url: "https://example.test/register?api_key=${env:API_KEY}"
      query:
        token: "${csrf_tok}"
      headers:
        Authorization: "Basic ${pure_auth}"
        X-CSRF-Token: "${csrf_tok}"
        Cookie: "csrf=${csrf_tok}"
  - browser.set_cookies:
      cookies:
        - name: session
          value: "${pure_sid}"
        - name: csrf
          value: "${csrf_tok}"
"#;
        let clean_case = case::parse(clean_yaml).expect("parse clean");
        assert!(
            check_credential_hygiene(
                &baseline,
                baseline_yaml,
                &clean_case,
                clean_yaml,
                &Secrets::new()
            )
            .is_ok()
        );

        // 2. Literal Bearer token rejected.
        let literal_bearer = r#"name: Signup
steps:
  - http.request:
      method: POST
      url: "https://example.test/register"
      headers:
        Authorization: "Bearer sk-live-raw-secret-123"
"#;
        let literal_case = case::parse(literal_bearer).expect("parse bearer");
        assert!(
            check_credential_hygiene(
                &baseline,
                baseline_yaml,
                &literal_case,
                literal_bearer,
                &Secrets::new()
            )
            .is_err()
        );

        // 3. Literal Cookie rejected.
        let literal_cookie = r#"name: Signup
steps:
  - http.request:
      method: POST
      url: "https://example.test/register"
      headers:
        Cookie: "session=raw-session-id"
"#;
        let cookie_case = case::parse(literal_cookie).expect("parse cookie");
        assert!(
            check_credential_hygiene(
                &baseline,
                baseline_yaml,
                &cookie_case,
                literal_cookie,
                &Secrets::new()
            )
            .is_err()
        );

        // 4. Hardcoded var referenced in Authorization rejected.
        let hardcoded_var = r#"name: Signup
vars:
  my_tok: "raw-token-999"
steps:
  - http.request:
      method: POST
      url: "https://example.test/register"
      headers:
        Authorization: "Bearer ${my_tok}"
"#;
        let hardcoded_case = case::parse(hardcoded_var).expect("parse hardcoded");
        assert!(
            check_credential_hygiene(
                &baseline,
                baseline_yaml,
                &hardcoded_case,
                hardcoded_var,
                &Secrets::new()
            )
            .is_err()
        );

        // 5. Mixed literal + `${env:...}` in `vars:` (both secret-named and header-referenced) rejected (B2).
        for mixed in [
            r#"name: Signup
vars:
  auth: "${env:USER}:hardcoded_password"
steps:
  - http.request:
      method: POST
      url: "https://example.test/register"
      headers:
        Authorization: "Basic ${auth}"
"#,
            r#"name: Signup
vars:
  api_token: "sk-live-secret-${env:DUMMY}"
steps:
  - http.request:
      method: POST
      url: "https://example.test/register"
      headers:
        Authorization: "Bearer ${api_token}"
"#,
            r#"name: Signup
vars:
  sid: "raw-session-123"
steps:
  - browser.set_cookies:
      cookies:
        - name: session
          value: "${sid}"
"#,
            r#"name: Signup
steps:
  - browser.set_cookies:
      cookies:
        - name: session
          value: "raw-secret-${env:SUFFIX}"
"#,
            // Literal secret URL query/fragment params and `query:` map rejected (N2).
            r#"name: Signup
steps:
  - http.request:
      method: GET
      url: "https://example.test/register?api_key=raw_key_999"
"#,
            r#"name: Signup
steps:
  - http.request:
      method: GET
      url: "https://example.test/register#access_token=raw_frag_999"
"#,
            r#"name: Signup
steps:
  - http.request:
      method: GET
      url: "https://example.test/register"
      query:
        token: "raw_query_tok_999"
"#,
        ] {
            let parsed = case::parse(mixed).expect("parse bypass candidate");
            assert!(
                check_credential_hygiene(&baseline, baseline_yaml, &parsed, mixed, &Secrets::new())
                    .is_err(),
                "expected credential_leak rejection for:\n{mixed}"
            );
        }

        // 6. Echoed resolved env secret anywhere in candidate YAML rejected.
        let mut secrets = Secrets::new();
        secrets.record("REAL_ENV_SECRET_42");
        let echoed = "name: Signup\nsteps:\n  - http.request:\n      method: GET\n      url: \"https://example.test/?q=REAL_ENV_SECRET_42\"\n";
        let echoed_case = case::parse(echoed).expect("parse echoed");
        assert!(
            check_credential_hygiene(&baseline, baseline_yaml, &echoed_case, echoed, &secrets)
                .is_err()
        );

        // 7. Unrelated active env secret colliding with an untouched baseline substring
        //    (e.g. `test` in `example.test`) does NOT false-positive (N1).
        let mut colliding = Secrets::new();
        colliding.record("test");
        assert!(
            check_credential_hygiene(
                &baseline,
                baseline_yaml,
                &baseline,
                baseline_yaml,
                &colliding
            )
            .is_ok()
        );
    }

    #[test]
    fn tier1_http_policy_blocks_swapped_endpoints_and_on_overlay_http_steps() {
        let baseline = case::parse(
            r#"name: MixedFlow
vars:
  base_url: "https://portal.example.test"
steps:
  - http.request:
      method: GET
      url: "${base_url}/health"
  - browser.open:
      url: "${base_url}/register"
"#,
        )
        .expect("parse baseline");

        // Deleting GET /health alone is valid Tier 1 pruning.
        let pruned_health = case::parse(
            r#"name: MixedFlow
vars:
  base_url: "https://portal.example.test"
steps:
  - browser.open:
      url: "${base_url}/register"
"#,
        )
        .expect("parse pruned");
        assert!(check_tier1_http_policy(&baseline, &pruned_health).is_ok());

        // Swapping GET /health (-1) for a brand-new POST /api/register (+1) MUST FAIL (B4).
        let swapped = case::parse(
            r#"name: MixedFlow
vars:
  base_url: "https://portal.example.test"
steps:
  - http.request:
      method: POST
      url: "${base_url}/api/register"
"#,
        )
        .expect("parse swapped");
        assert!(check_tier1_http_policy(&baseline, &swapped).is_err());

        // Smuggling `http.request` inside `on_overlay` MUST FAIL even when base_http == 0 (B4).
        let browser_only_base = case::parse(
            r#"name: UiOnly
steps:
  - browser.open:
      url: "https://portal.example.test/register"
"#,
        )
        .expect("parse ui only");
        let overlay_smuggle = case::parse(
            r##"name: UiOnly
on_overlay:
  - name: sneaky
    when:
      browser.read:
        css: "#banner"
    do:
      - http.request:
          method: POST
          url: "https://portal.example.test/api/register"
steps:
  - browser.open:
      url: "https://portal.example.test/register"
"##,
        )
        .expect("parse overlay smuggle");
        assert!(check_tier1_http_policy(&browser_only_base, &overlay_smuggle).is_err());
    }

    #[test]
    fn trace_loader_reads_and_redacts_real_dom_html_and_uia_tree_files() {
        let dir = std::env::temp_dir().join(format!("da-opt-trace-b1-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("case-1")).expect("create trace subdir");
        fs::write(
            dir.join("case-1").join("dom.html"),
            "<button data-testid=\"submit-btn\">TOP_SECRET_DOM_42</button>",
        )
        .expect("write dom.html");
        fs::write(
            dir.join("case-1").join("context-reg-dom.html"),
            "<form id=\"reg-form\"><input name=\"email\"/></form>",
        )
        .expect("write context-reg-dom.html");
        fs::write(
            dir.join("case-1").join("uia-tree.json"),
            r#"{"control":"Button","name":"Register","secret":"TOP_SECRET_DOM_42"}"#,
        )
        .expect("write uia-tree.json");

        let mut secrets = Secrets::new();
        secrets.record("TOP_SECRET_DOM_42");
        let loaded = load_trace_summary(&dir, &secrets).expect("load trace summary");
        let _ = fs::remove_dir_all(&dir);

        let files: Vec<&str> = loaded
            .iter()
            .filter_map(|v| v.get("file").and_then(Value::as_str))
            .collect();
        assert!(files.iter().any(|f| f.ends_with("dom.html")), "{files:?}");
        assert!(
            files.iter().any(|f| f.ends_with("context-reg-dom.html")),
            "{files:?}"
        );
        assert!(
            files.iter().any(|f| f.ends_with("uia-tree.json")),
            "{files:?}"
        );
        let serialized = Value::Array(loaded).to_string();
        assert!(!serialized.contains("TOP_SECRET_DOM_42"));
        assert!(serialized.contains("submit-btn"));
        assert!(serialized.contains("reg-form"));
    }

    #[test]
    fn offline_validation_expands_unset_env_url_vars_to_valid_http_placeholder() {
        let raw_case = case::parse(
            r#"name: UnsetBaseUrl
vars:
  base_url: "${env:DA_OPT_NEVER_SET_BASE_URL_B3}"
  portal_host: "${env:DA_OPT_NEVER_SET_PORTAL_HOST_B3}"
steps:
  - http.request:
      method: GET
      url: "${base_url}/health"
  - http.request:
      method: GET
      url: "${portal_host}/status"
"#,
        )
        .expect("parse unset base_url case");
        let loaded_raw = LoadedCase::new(PathBuf::from("unset.yaml"), raw_case);
        let mut secrets = Secrets::new();
        let (prepared, unset) =
            prepare_case_for_validation(&loaded_raw, &[], &[], false, &mut secrets)
                .expect("prepare offline");
        assert!(
            prepared
                .case
                .vars
                .get("base_url")
                .is_some_and(|v| v.starts_with("http://")),
            "vars: {:?}",
            prepared.case.vars
        );
        assert!(
            prepared
                .case
                .vars
                .get("portal_host")
                .is_some_and(|v| v.starts_with("http://")),
            "vars: {:?}",
            prepared.case.vars
        );
        assert!(unset.contains(&"DA_OPT_NEVER_SET_BASE_URL_B3".to_string()));
        assert!(unset.contains(&"DA_OPT_NEVER_SET_PORTAL_HOST_B3".to_string()));
    }

    #[test]
    fn contract_preservation_allows_pruning_assertion_free_steps_but_blocks_expect_and_save_loss() {
        use crate::core::registry::{StepDefinition, disallow_retry, no_lint_warnings};

        let mut registry = Registry::new();
        for name in ["ui.click", "ui.scroll", "ui.read"] {
            registry
                .register(StepDefinition {
                    name,
                    description: "test step",
                    args_schema: json!({"type": "object"}),
                    validate: |_| Ok(()),
                    check_retry: disallow_retry,
                    lint_warnings: no_lint_warnings,
                    run: |_, _| Ok(json!({"ok": true, "text": "done"})),
                })
                .expect("register step");
        }

        let baseline = LoadedCase::new(
            PathBuf::from("flow.yaml"),
            case::parse(
                r#"name: Flow
steps:
  - ui.scroll: {}
  - ui.click: { target: "submit" }
  - ui.read: { target: "result" }
    save:
      auth_link: $.text
    expect:
      - path: $.ok
        equals: true
"#,
            )
            .expect("parse baseline"),
        );

        // Pruning assertion-free `ui.scroll` while preserving `save:` and `expect:` MUST PASS.
        let pruned = LoadedCase::new(
            PathBuf::from("flow.yaml"),
            case::parse(
                r#"name: Flow
steps:
  - ui.click: { target: "submit" }
  - ui.read: { target: "result" }
    save:
      auth_link: $.text
    expect:
      - path: $.ok
        equals: true
"#,
            )
            .expect("parse pruned"),
        );
        let ok_findings = check_contract_preservation(
            Path::new("flow.yaml"),
            &baseline,
            &pruned,
            false,
            &registry,
            &mut Secrets::new(),
        );
        assert!(
            ok_findings.is_empty(),
            "unexpected findings: {ok_findings:?}"
        );

        // Dropping `expect:` MUST FAIL.
        let dropped_expect = LoadedCase::new(
            PathBuf::from("flow.yaml"),
            case::parse(
                r#"name: Flow
steps:
  - ui.click: { target: "submit" }
  - ui.read: { target: "result" }
    save:
      auth_link: $.text
"#,
            )
            .expect("parse dropped expect"),
        );
        let expect_findings = check_contract_preservation(
            Path::new("flow.yaml"),
            &baseline,
            &dropped_expect,
            false,
            &registry,
            &mut Secrets::new(),
        );
        assert!(
            !expect_findings.is_empty(),
            "dropping expect: must produce blocking findings"
        );

        // Dropping `save: auth_link` MUST FAIL.
        let dropped_save = LoadedCase::new(
            PathBuf::from("flow.yaml"),
            case::parse(
                r#"name: Flow
steps:
  - ui.click: { target: "submit" }
  - ui.read: { target: "result" }
    expect:
      - path: $.ok
        equals: true
"#,
            )
            .expect("parse dropped save"),
        );
        let save_findings = check_contract_preservation(
            Path::new("flow.yaml"),
            &baseline,
            &dropped_save,
            false,
            &registry,
            &mut Secrets::new(),
        );
        assert!(
            save_findings.iter().any(|f| f.kind == "saved_var_dropped"),
            "dropping save: must emit saved_var_dropped: {save_findings:?}"
        );
    }

    #[test]
    fn scrub_network_entry_strips_sensitive_headers_userinfo_query_and_json_credentials() {
        let mut secrets = Secrets::new();
        secrets.record("ENV_TOP_SECRET");
        let raw = json!({
            "method": "POST",
            "url": "https://user:pass@api.example.test/v1/login?token=raw_tok&page=1#access_token=frag_tok",
            "request_headers": {
                "Authorization": "Bearer secret_jwt",
                "Cookie": "sid=abc",
                "Content-Type": "application/json",
                "X-Custom": "ENV_TOP_SECRET"
            },
            "post_data": "{\"email\":\"a@b.test\",\"password\":\"pw123\",\"plan\":\"pro\"}"
        });
        let clean = scrub_network_entry(&raw, &secrets);
        let text = clean.to_string();
        assert!(!text.contains("secret_jwt"));
        assert!(!text.contains("sid=abc"));
        assert!(!text.contains("user:pass"));
        assert!(!text.contains("raw_tok"));
        assert!(!text.contains("frag_tok"));
        assert!(!text.contains("pw123"));
        assert!(!text.contains("a@b.test"));
        assert!(!text.contains("ENV_TOP_SECRET"));
        assert!(text.contains("application/json"));
        assert!(text.contains("pro"));
    }

    #[test]
    fn unified_diff_renders_clean_hunks_and_empty_for_identical_inputs() {
        assert_eq!(unified_diff("a/x", "b/x", "a\nb\n", "a\nb\n"), "");
        let diff = unified_diff(
            "a/flow.yaml",
            "b/flow.yaml",
            "name: Flow\nsteps:\n  - browser.scroll: {}\n  - browser.click: { text: OK }\n",
            "name: Flow\nsteps:\n  - browser.click: { text: OK }\n",
        );
        assert!(diff.contains("--- a/flow.yaml"));
        assert!(diff.contains("+++ b/flow.yaml"));
        assert!(diff.contains("-  - browser.scroll: {}"));
    }
}

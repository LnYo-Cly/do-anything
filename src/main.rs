use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand, ValueEnum};
use do_anything::compare as run_compare;
use do_anything::core::bundle::{self, FailureBundles};
use do_anything::core::case::{self, CaseError, CaseErrorKind, LifecycleHooks, LoadedCase};
use do_anything::core::data::{
    self, CheckpointLedger, CheckpointSink, DataSet, PreparedRowIdentity, SecretColumnPolicy,
};
use do_anything::core::events::EventBus;
use do_anything::core::filter::{self, Filters};
use do_anything::core::output::{self, Format};
use do_anything::core::paths as core_paths;
use do_anything::core::registry::Registry;
use do_anything::core::repeat::{RepeatOutcome, RepeatReport};
use do_anything::core::report::{CaseReport, RunOutcome, RunReport, rejected_exit_code};
use do_anything::core::runner;
use do_anything::core::schema;
use do_anything::core::secrets::Secrets;
use do_anything::core::strength::{self, StrengthCheck};
use do_anything::doctor::{self, DoctorCheckName, DoctorOptions};
use do_anything::drivers;
use do_anything::exit::ExitCode as DaExitCode;
use do_anything::optimize::{self, OptimizeRequest};
use do_anything::record;
use do_anything::repair::{self, DEFAULT_MAX_REPAIRS, RepairRequest};
use do_anything::report as html_report;
use do_anything::run_ai::{
    self, DEFAULT_AI_MAX_CALLS, DEFAULT_RUN_HEAL_MAX_STEPS, RunAiConfig, RunAiRuntime, RunOnFailure,
};
#[cfg(feature = "live-preview")]
use do_anything::session::daemon;
use do_anything::session::export::ExportOptions;
use do_anything::session::model_hook::{
    BuiltinModelSpec, CoordMode, DEFAULT_HOOK_TIMEOUT_MS, ModelHookSpec, validate_reasoning_effort,
};
use do_anything::session::{
    self, ActOptions, ActRequest, DEFAULT_ACT_MAX_STEPS, DEFAULT_IDLE_TIMEOUT_MS,
    DEFAULT_REPLAY_HEAL_MAX_STEPS, DEFAULT_SESSIONS_DIR, DEFAULT_WAIT_FOR_INTERVAL_MS,
    DEFAULT_WAIT_FOR_TIMEOUT_MS, ExtractRequest, JudgeRequest, LocateRequest, ReplayOnFailure,
    ReplayRequest, SelectRefAction, SelectRefRequest, SessionRequest, StepInput, WaitForRequest,
};
use do_anything::update::{self, UpdateOptions};
use do_anything::workspace::{CliRunOverrides, DEFAULT_CONFIG_FILE, VarLayer, WorkspaceConfig};

/// An agent-friendly, cross-layer testing tool.
#[derive(Debug, Parser)]
#[command(name = "da", version, about)]
struct Cli {
    /// How command results are reported.
    #[arg(long, global = true, value_enum)]
    output: Option<OutputFormat>,

    /// Loads an external plugin executable. Repeat for more than one.
    #[arg(long = "plugin", global = true, value_name = "EXECUTABLE")]
    plugins: Vec<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

/// Output format selected with `--output`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    /// Human-readable results on standard output, diagnostics on standard error.
    Text,
    /// A single JSON object on standard output.
    Json,
}

impl From<OutputFormat> for Format {
    fn from(format: OutputFormat) -> Self {
        match format {
            OutputFormat::Text => Self::Text,
            OutputFormat::Json => Self::Json,
        }
    }
}

/// Shared `--var` and `--vars-file` flags for `run` and `lint`.
#[derive(Debug, Args)]
struct CaseVarArgs {
    /// Overrides or defines a case variable. Repeat for more than one.
    #[arg(long = "var", value_name = "NAME=VALUE", value_parser = parse_var)]
    vars: Vec<(String, String)>,
    /// Reads variables from a YAML mapping. Repeat for more than one; a
    /// later file overrides an earlier one.
    #[arg(long = "vars-file", value_name = "FILE")]
    vars_files: Vec<PathBuf>,
}

/// Shared case selection filters for `run`, `lint` and `list`.
#[derive(Debug, Args)]
struct CaseFilterArgs {
    /// Only selects cases in one of these projects. Repeat for more than one.
    #[arg(long = "project", value_name = "NAME")]
    projects: Vec<String>,
    /// Only selects cases in one of these suites. Repeat for more than one.
    #[arg(long = "suite", value_name = "NAME")]
    suites: Vec<String>,
    /// Only selects cases in one of these layers. Repeat for more than one.
    #[arg(long = "layer", value_name = "NAME")]
    layers: Vec<String>,
    /// Only selects cases that have one of these tags. Repeat for more than one.
    #[arg(long = "tag", value_name = "TAG")]
    tags: Vec<String>,
    /// Skips cases that have any of these tags. Repeat for more than one.
    #[arg(long = "skip-tag", value_name = "TAG")]
    skip_tags: Vec<String>,
    /// Selects cases whose `covers` globs match this repo-relative changed path. Repeat for more than one.
    #[arg(long = "changed-file", value_name = "PATH")]
    changed_files: Vec<String>,
    /// Reads changed repo-relative paths from FILE (one per line; `-` reads standard input). Repeat for more than one.
    #[arg(long = "changed-files-from", value_name = "FILE")]
    changed_files_from: Vec<PathBuf>,
    /// Also selects cases that declare no `covers` globs when a changed-file filter is active.
    #[arg(long)]
    include_uncovered: bool,
}

impl CaseFilterArgs {
    /// Resolves changed-file sources and builds the shared [`Filters`].
    fn into_filters(self) -> Result<Filters, String> {
        let changed_selection =
            !self.changed_files.is_empty() || !self.changed_files_from.is_empty();
        let mut changed_files = Vec::new();
        let mut seen = BTreeSet::new();
        let mut push = |raw: &str| {
            let path = filter::normalize_path(raw);
            if path.is_empty() {
                return Err(
                    "`--changed-file` and `--changed-files-from` must contain a non-empty path"
                        .to_string(),
                );
            }
            if seen.insert(path.clone()) {
                changed_files.push(path);
            }
            Ok(())
        };
        for raw in &self.changed_files {
            push(raw)?;
        }
        for source in &self.changed_files_from {
            let text = if source == Path::new("-") {
                let mut buffer = String::new();
                io::stdin().read_to_string(&mut buffer).map_err(|error| {
                    format!("could not read changed paths from standard input: {error}")
                })?;
                buffer
            } else {
                std::fs::read_to_string(source).map_err(|error| {
                    format!(
                        "could not read changed paths from `{}`: {error}; pass an existing newline-delimited file or `-` for stdin",
                        core_paths::display(source)
                    )
                })?
            };
            for line in text.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                push(line)?;
            }
        }
        Ok(Filters {
            project: self.projects,
            suite: self.suites,
            layer: self.layers,
            tag: self.tags,
            skip_tag: self.skip_tags,
            changed_files,
            changed_selection,
            include_uncovered: self.include_uncovered,
        })
    }
}

/// Shared session/MCP startup model configuration flags.
#[derive(Debug, Args)]
struct ModelStartArgs {
    /// Configure an external JSON-RPC 2.0 model hook executable.
    #[arg(long, value_name = "EXECUTABLE")]
    model_hook: Option<String>,
    /// Pass an argument to `--model-hook`. Repeat for more than one.
    #[arg(
        long = "model-hook-arg",
        value_name = "ARG",
        allow_hyphen_values = true
    )]
    model_hook_args: Vec<String>,
    /// Configure a built-in `genai` model identifier (e.g. `openai::gpt-4o-mini`, `omlx::ui-tars-1.5-7b`).
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,
    /// Optional `genai` adapter override (`openai`, `openai_resp`, `anthropic`, `gemini`, `deepseek`, `ollama`, `omlx`, `genai_<n>`, ...).
    #[arg(long, value_name = "ADAPTER")]
    model_adapter: Option<String>,
    /// Optional custom HTTP endpoint URL for `--model` (supports `${env:NAME}`).
    #[arg(long, value_name = "URL")]
    model_endpoint: Option<String>,
    /// Environment variable name holding the API key for `--model`.
    #[arg(long, value_name = "NAME")]
    model_api_key_env: Option<String>,
    /// Optional reasoning effort level for `--model` (`none`/`zero`/`minimal`/`low`/`medium`/`high`/`xhigh`/`max`).
    #[arg(long, alias = "reasoning-effort", value_name = "LEVEL")]
    model_reasoning_effort: Option<String>,
    /// Optional default coordinate mode for visual grounding (`auto`/`pixels`/`norm1000`/`norm1`/`bbox-pixels`/`bbox-1000`).
    #[arg(long, alias = "coord-mode", value_name = "MODE")]
    model_coord_mode: Option<String>,
}

/// Shared per-call model override flags (without `--timeout-ms`).
#[derive(Debug, Args)]
struct ModelCallBaseArgs {
    /// Override the session's model hook executable for this call.
    #[arg(long, value_name = "EXECUTABLE")]
    hook: Option<String>,
    /// Pass an argument to `--hook`. Repeat for more than one.
    #[arg(long = "hook-arg", value_name = "ARG", allow_hyphen_values = true)]
    hook_args: Vec<String>,
    /// Override with a built-in `genai` model identifier for this call.
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,
    /// Optional `genai` adapter override for `--model`.
    #[arg(long, alias = "model-adapter", value_name = "ADAPTER")]
    adapter: Option<String>,
    /// Optional custom HTTP endpoint URL for `--model` (supports `${env:NAME}`).
    #[arg(long, alias = "model-endpoint", value_name = "URL")]
    endpoint: Option<String>,
    /// Environment variable name holding the API key for `--model`.
    #[arg(long, alias = "model-api-key-env", value_name = "NAME")]
    api_key_env: Option<String>,
    /// Optional reasoning effort level (`none`/`zero`/`minimal`/`low`/`medium`/`high`/`xhigh`/`max`).
    #[arg(long, alias = "model-reasoning-effort", value_name = "LEVEL")]
    reasoning_effort: Option<String>,
}

/// Shared per-call model override and timeout flags for `da session` AI commands.
#[derive(Debug, Args)]
struct ModelCallArgs {
    #[command(flatten)]
    base: ModelCallBaseArgs,
    /// Maximum model/hook runtime per call/iteration in milliseconds. Defaults to 30000.
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_HOOK_TIMEOUT_MS)]
    timeout_ms: u64,
}

#[derive(Debug, Args)]
struct DataInputArgs {
    /// Dataset file (`.csv`, `.jsonl`/`.ndjson`, or `.yaml`/`.yml`) expanding each case once per row.
    #[arg(long, value_name = "FILE")]
    data: Option<PathBuf>,
    /// Dataset columns whose values must be redacted from output, reports, bundles, and checkpoints (repeatable or comma-separated).
    #[arg(long = "secret-cols", value_name = "COL1,COL2", value_delimiter = ',')]
    secret_cols: Vec<String>,
    /// Disable automatic PII/secret column redaction (only `--secret-cols` are redacted).
    #[arg(long)]
    no_auto_secret_cols: bool,
    /// Dataset column uniquely identifying each row for checkpointing and row labels.
    #[arg(long, value_name = "COL")]
    row_key: Option<String>,
}

#[derive(Debug, Args)]
struct RunArgs {
    /// Case files or directories to run (omit when using `--config` or `--project` with `./da.yaml`).
    paths: Vec<PathBuf>,
    /// Load multi-project workspace configuration from `FILE` (typically `da.yaml`).
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Authorize executing external plugins declared inside `--config` (`da.yaml`).
    #[arg(long)]
    trust_config_plugins: bool,
    #[command(flatten)]
    vars: CaseVarArgs,
    #[command(flatten)]
    data_input: DataInputArgs,
    /// Append one JSONL checkpoint line to `FILE` immediately after each row completes. Requires `--data`.
    #[arg(long, value_name = "FILE")]
    checkpoint: Option<PathBuf>,
    /// Skip rows already marked `passed` in `--checkpoint`. Requires `--checkpoint` and `--data`.
    #[arg(long)]
    resume: bool,
    /// Non-secret saved variable names to record inside each `--checkpoint` entry (repeatable or comma-separated).
    #[arg(long = "export-vars", value_name = "VAR1,VAR2", value_delimiter = ',')]
    export_vars: Vec<String>,
    #[command(flatten)]
    filters: CaseFilterArgs,
    /// Directory that receives one subdirectory per failed case.
    #[arg(long, value_name = "DIRECTORY")]
    bundle_dir: Option<PathBuf>,
    /// Do not write failure bundles.
    #[arg(long)]
    no_bundle: bool,
    /// Write the evidence of every executed case into this empty directory.
    #[arg(long, value_name = "DIRECTORY")]
    record: Option<PathBuf>,
    /// Capture per-step session evidence (such as screenshots and DOM snapshots) under `trace/`. Requires `--record`.
    #[arg(long)]
    trace_steps: bool,
    /// Runs up to N cases at the same time. Defaults to 1 (or workspace config value).
    #[arg(long, value_name = "N", value_parser = parse_jobs)]
    jobs: Option<usize>,
    /// Stop scheduling remaining queued cases after the first failure or error.
    #[arg(long)]
    bail: bool,
    /// Retry failing or errored cases up to N additional times after session teardown. Defaults to 0.
    #[arg(long, value_name = "N")]
    retries: Option<usize>,
    /// Executes each selected case N times to classify flaky cases. Defaults to 1.
    #[arg(long, value_name = "N", default_value_t = 1, value_parser = parse_repeat)]
    repeat: usize,
    /// Runs every selected case once, then re-runs only the failing or errored cases until they have N attempts.
    #[arg(long, value_name = "N", value_parser = parse_repeat_failures)]
    repeat_failures: Option<usize>,
    /// Write a compact, secret-redacted Markdown summary to `FILE`.
    #[arg(long, value_name = "FILE")]
    summary_md: Option<PathBuf>,
    /// Optional report URL or path prefix used for `#case=<n>&step=last-error` links inside `--summary-md`.
    #[arg(long, value_name = "LINK")]
    report_link: Option<String>,
    /// Explicitly opt in to model calls during `da run` (`ai.judge`, `ai.extract`, or `--on-failure ai-heal`). Default `da run` is strictly 0-token.
    #[arg(long)]
    allow_ai: bool,
    /// Failure policy for recoverable main-step errors (`fail` or `ai-heal`). `ai-heal` requires `--allow-ai`.
    #[arg(long, default_value = "fail", value_name = "MODE")]
    on_failure: String,
    /// Maximum bounded healing actions per failing step under `--on-failure ai-heal`. Defaults to 3.
    #[arg(long, default_value_t = DEFAULT_RUN_HEAL_MAX_STEPS, value_name = "N")]
    heal_max_steps: usize,
    /// Hard upper bound on total model calls across one `da run --allow-ai` invocation. Defaults to 20.
    #[arg(long, default_value_t = DEFAULT_AI_MAX_CALLS, value_name = "N")]
    ai_max_calls: usize,
    /// Maximum runtime per model/hook call under `--allow-ai` in milliseconds. Defaults to 30000.
    #[arg(long, default_value_t = DEFAULT_HOOK_TIMEOUT_MS, value_name = "MS")]
    ai_timeout_ms: u64,
    #[command(flatten)]
    model: ModelStartArgs,
}

#[derive(Debug, Args)]
struct CompareArgs {
    /// Baseline directory written by `da run --record`.
    #[arg(value_name = "BASELINE_DIR")]
    baseline_dir: PathBuf,
    /// Candidate directory written by `da run --record`.
    #[arg(value_name = "CANDIDATE_DIR")]
    candidate_dir: PathBuf,
    /// Treat baseline cases the candidate never executed as `not_run` instead of `removed`.
    #[arg(long)]
    partial: bool,
}

#[derive(Debug, Args)]
struct ReportArgs {
    /// Directory written by `da run --record`, one `.da/failures/<run>`, or a `.da/sessions/<id>` session.
    #[arg(value_name = "DIRECTORY")]
    directory: PathBuf,
    /// Write the report here instead of `<directory>/report.html`.
    #[arg(short = 'o', value_name = "FILE")]
    output_file: Option<PathBuf>,
    /// Do not embed screenshots.
    #[arg(long)]
    shareable: bool,
    /// Write a compact, secret-redacted Markdown summary alongside the HTML report.
    #[arg(long, value_name = "FILE")]
    summary_md: Option<PathBuf>,
    /// Optional report URL or path prefix used for `#case=<n>&step=last-error` links inside `--summary-md`.
    #[arg(long, value_name = "LINK")]
    report_link: Option<String>,
}

#[derive(Debug, Args)]
struct DoctorArgs {
    /// Limit diagnostics to one or more areas (`drivers`, `browser`, `android`, `desktop`, `ocr`, `model`).
    #[arg(long = "check", value_name = "AREA")]
    checks: Vec<String>,
    /// Explicitly issue a minimal model/hook connectivity probe (default `da doctor` is offline and 0-token).
    #[arg(long)]
    verify_model: bool,
    /// Maximum runtime for `--verify-model` in milliseconds. Defaults to 30000.
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_HOOK_TIMEOUT_MS)]
    timeout_ms: u64,
    #[command(flatten)]
    model: ModelStartArgs,
}

#[derive(Debug, Args)]
struct LintArgs {
    /// Case files or directories to validate (omit when using `--config` or `--project` with `./da.yaml`).
    paths: Vec<PathBuf>,
    /// Load multi-project workspace configuration from `FILE` (typically `da.yaml`).
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Authorize executing external plugins declared inside `--config` (`da.yaml`).
    #[arg(long)]
    trust_config_plugins: bool,
    #[command(flatten)]
    vars: CaseVarArgs,
    #[command(flatten)]
    data_input: DataInputArgs,
    /// Baseline case file or directory to guard against Goodhart assertion weakening.
    #[arg(long, value_name = "PATH")]
    against: Option<PathBuf>,
    /// Explicitly acknowledge assertion weakening with a non-empty reason.
    #[arg(long, value_name = "REASON")]
    allow_weaken: Option<String>,
    #[command(flatten)]
    filters: CaseFilterArgs,
}

#[derive(Debug, Args)]
struct ListArgs {
    /// Case files or directories to list (omit when using `--config` or `--project` with `./da.yaml`).
    paths: Vec<PathBuf>,
    /// Load multi-project workspace configuration from `FILE` (typically `da.yaml`).
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,
    #[command(flatten)]
    filters: CaseFilterArgs,
    /// Exit 0 with an empty selection instead of failing when no case matches.
    #[arg(long)]
    allow_empty: bool,
}

#[derive(Debug, Args)]
struct RepairArgs {
    /// Case YAML file whose broken UI locators should be repaired.
    #[arg(value_name = "CASE")]
    case: PathBuf,
    #[command(flatten)]
    vars: CaseVarArgs,
    /// Write the verified repaired YAML to `FILE`.
    #[arg(short = 'o', long = "out", value_name = "FILE")]
    out: Option<PathBuf>,
    /// Overwrite `CASE` in place after `da lint --against` and zero-token verification pass.
    #[arg(short = 'i', long = "in-place")]
    in_place: bool,
    /// Preview the verified repair without writing any file (default when neither `--out` nor `--in-place` is passed).
    #[arg(long)]
    dry_run: bool,
    /// Maximum number of locator repairs allowed in one run. Defaults to 5.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_MAX_REPAIRS)]
    max_repairs: usize,
    /// Maximum model/hook runtime per call in milliseconds. Defaults to 30000.
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_HOOK_TIMEOUT_MS)]
    timeout_ms: u64,
    /// Skip the fresh zero-token `da run` verification pass (`da lint --against` is always enforced).
    #[arg(long)]
    no_verify: bool,
    /// Enable Set-of-Mark (SoM) overlays on visual fallback locating.
    #[arg(long)]
    som: bool,
    /// Enable two-stage zoomed crop refinement on visual fallback locating.
    #[arg(long)]
    deep_think: bool,
    #[command(flatten)]
    model: ModelStartArgs,
}

#[derive(Debug, Args)]
struct OptimizeArgs {
    /// Case YAML file whose workflow should be analyzed and optimized offline.
    #[arg(value_name = "CASE")]
    case: PathBuf,
    /// Optional `da run --record` / failure-bundle trace directory for DOM/AX and timing context.
    #[arg(long = "trace", value_name = "DIR")]
    trace_dir: Option<PathBuf>,
    /// Optional JSONL file recorded by `da record --capture-network` for API shortcut analysis.
    #[arg(long = "network", value_name = "FILE")]
    network_path: Option<PathBuf>,
    /// Opt into Tier 2 cross-layer rewrites introducing `http.request` steps (guarded by credential hygiene).
    #[arg(long = "allow-api-shortcuts")]
    allow_api_shortcuts: bool,
    /// Opt into executing one fresh 0-token `da run` against the candidate YAML before writing.
    #[arg(long)]
    verify: bool,
    #[command(flatten)]
    vars: CaseVarArgs,
    /// Write the gate-checked optimized YAML to `FILE`.
    #[arg(short = 'o', long = "out", value_name = "FILE")]
    out: Option<PathBuf>,
    /// Overwrite `CASE` in place after all safety gates (and optional `--verify`) pass.
    #[arg(short = 'i', long = "in-place")]
    in_place: bool,
    /// Preview the optimization summary and unified diff without writing any file (default when neither `--out` nor `--in-place` is passed).
    #[arg(long)]
    dry_run: bool,
    /// Maximum model/hook runtime in milliseconds. Defaults to 30000.
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_HOOK_TIMEOUT_MS)]
    timeout_ms: u64,
    #[command(flatten)]
    model: ModelStartArgs,
}

#[cfg(feature = "live-preview")]
#[derive(Debug, Args)]
struct StudioArgs {
    /// Workspace directory for loading/saving YAML flows and CSV/JSONL datasets. Defaults to current directory.
    #[arg(long, value_name = "DIR")]
    workspace: Option<PathBuf>,
    /// Optional initial flow YAML file inside `--workspace` (defaults to `flow.yaml`).
    #[arg(long, value_name = "FILE")]
    file: Option<PathBuf>,
    /// Loopback TCP port on `127.0.0.1` (`0` selects an ephemeral port).
    #[arg(long, default_value_t = 0)]
    port: u16,
    /// Do not automatically open the studio workbench URL in the default browser.
    #[arg(long = "no-open")]
    no_open: bool,
    #[command(flatten)]
    model: ModelStartArgs,
}

#[cfg(feature = "live-preview")]
#[derive(Debug, Args)]
struct PlaygroundArgs {
    /// Existing session identifier to attach to (creates a fresh managed session when omitted).
    #[arg(long, value_name = "ID")]
    session: Option<String>,
    /// Optional URL to open immediately on startup.
    #[arg(long, value_name = "URL")]
    url: Option<String>,
    /// Connect to an existing loopback DevTools endpoint or `da browser-bridge` (e.g. `http://127.0.0.1:9224` or `auto`).
    #[arg(long, value_name = "ENDPOINT")]
    connect: Option<String>,
    /// Launch a visible browser window instead of headless mode when `da` starts its own browser.
    #[arg(long)]
    headed: bool,
    /// Loopback TCP port on `127.0.0.1` (`0` selects an ephemeral port).
    #[arg(long, default_value_t = 0)]
    port: u16,
    /// Screencast image format (`jpeg` or `png`).
    #[arg(long, default_value = "jpeg")]
    format: String,
    /// JPEG compression quality (`1..=100`).
    #[arg(long, default_value_t = 80)]
    quality: u8,
    /// Optional maximum screencast frame width in pixels.
    #[arg(long)]
    max_width: Option<u32>,
    /// Optional maximum screencast frame height in pixels.
    #[arg(long)]
    max_height: Option<u32>,
    /// Directory that stores session state. Defaults to `.da/sessions`.
    #[arg(long, value_name = "DIR")]
    sessions_dir: Option<PathBuf>,
    #[command(flatten)]
    model: ModelStartArgs,
}

#[cfg(feature = "live-preview")]
#[derive(Debug, Args)]
struct BrowserBridgeArgs {
    /// Loopback TCP port on `127.0.0.1` (`0` selects an ephemeral port).
    #[arg(long, default_value_t = 9224)]
    port: u16,
    /// Optional explicit pairing token (at least 16 URL-safe characters; auto-generated when omitted).
    #[arg(long, value_name = "TOKEN")]
    token: Option<String>,
}

#[cfg(feature = "mcp")]
#[derive(Debug, Args)]
struct McpArgs {
    /// Directory that stores session state. Defaults to `.da/sessions`.
    #[arg(long, value_name = "DIR")]
    sessions_dir: Option<PathBuf>,
    /// Idle timeout in milliseconds before sessions are reaped. Defaults to 1800000.
    #[arg(long, value_name = "MS")]
    idle_timeout_ms: Option<u64>,
    #[command(flatten)]
    model: ModelStartArgs,
}

#[derive(Debug, Args)]
struct UpdateArgs {
    /// Check whether a newer release is available without modifying the installed binary.
    #[arg(long)]
    check: bool,
    /// Install a specific release tag (for example `v0.2.0` or `0.2.0`).
    #[arg(long, value_name = "TAG")]
    version: Option<String>,
    /// Reinstall even when the current binary is already at or ahead of the target version.
    #[arg(long)]
    force: bool,
    /// Base URL holding release archives and `SHA256SUMS` (defaults to `DA_DOWNLOAD_URL` or GitHub Releases).
    #[arg(long, value_name = "URL")]
    download_url: Option<String>,
    /// URL whose redirect resolves the latest release tag (defaults to `DA_RELEASES_URL` or GitHub Releases).
    #[arg(long, value_name = "URL")]
    releases_url: Option<String>,
}

#[derive(Debug, Args)]
struct RecordArgs {
    /// Starting URL to open and record in Chrome/Edge.
    #[arg(long, value_name = "URL")]
    url: Option<String>,
    /// Repeatable named browser context (`<NAME>=<SPEC>`) for multi-context recording:
    /// `<URL>`, `incognito:<URL>`, `connect:<ENDPOINT>|<URL>`, `connect+incognito:<ENDPOINT>|<URL>`,
    /// or `profile:<PROFILE>|<URL>`. Mutually exclusive with `--url`, `--connect`, and `--profile`.
    #[arg(long = "context", value_name = "NAME=SPEC")]
    context: Vec<String>,
    /// Output YAML file path. Prints YAML to stdout when omitted in text mode.
    #[arg(short = 'o', long = "out", value_name = "FILE")]
    out: Option<PathBuf>,
    /// Case name written into `name:`.
    #[arg(long, value_name = "NAME")]
    name: Option<String>,
    /// Loopback Chrome DevTools endpoint (for example `http://127.0.0.1:9222` or `auto`).
    #[arg(long, value_name = "ENDPOINT")]
    connect: Option<String>,
    /// Named persistent browser profile under `.da/profiles/<name>`.
    #[arg(long, value_name = "NAME")]
    profile: Option<String>,
    /// Write credential-stripped CDP network traces across all recorded browser contexts as JSONL.
    #[arg(long = "capture-network", value_name = "FILE")]
    capture_network: Option<PathBuf>,
    /// Launch browser headless (useful for automated tests). Defaults to headed.
    #[arg(long)]
    headless: bool,
    /// Stop recording automatically after capturing N user interactions.
    #[arg(long, value_name = "N")]
    max_events: Option<usize>,
    /// Stop recording automatically after MS milliseconds.
    #[arg(long, value_name = "MS")]
    timeout_ms: Option<u64>,
    /// Keep the launched browser open after recording ends.
    #[arg(long)]
    keep_open: bool,
    /// Synthesize a deterministic YAML case from a JSONL stream of recorded events.
    #[arg(long, value_name = "FILE")]
    from_events: Option<PathBuf>,
    /// Launch a native desktop command for interactive desktop recording (repeatable for args).
    #[arg(long = "desktop", value_name = "ARG")]
    desktop: Vec<String>,
    /// Attach to an existing native desktop window whose title contains this substring.
    #[arg(long = "desktop-title", value_name = "TEXT")]
    desktop_title: Option<String>,
    /// Attach to an existing native desktop window owned by this process name.
    #[arg(long = "desktop-process", value_name = "NAME")]
    desktop_process: Option<String>,
    /// Capture real point-and-click Windows desktop actions live (`F9` pause, `F10` stop, `Ctrl+Shift+E` extract).
    #[arg(long = "desktop-live")]
    desktop_live: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run test cases from the given files or directories.
    Run(Box<RunArgs>),
    /// Compare two recorded evidence directories and classify regressions.
    Compare(Box<CompareArgs>),
    /// Render a recorded evidence directory as one static HTML file.
    Report(Box<ReportArgs>),
    /// Validate case files without running them.
    Lint(Box<LintArgs>),
    /// List the cases the filters select without running or linting them.
    List(Box<ListArgs>),
    /// Repair broken UI locators in a case file and verify with `da lint --against` and zero-token replay.
    Repair(Box<RepairArgs>),
    /// Analyze and rewrite a YAML workflow offline with tiered AI optimization and safety gates.
    Optimize(Box<OptimizeArgs>),
    /// Record interactive browser, desktop, or event-stream interactions into a deterministic YAML case.
    Record(Box<RecordArgs>),
    /// Launch the local single-file Web Playground with live screencast, human takeover, AI exploration, and YAML export.
    #[cfg(feature = "live-preview")]
    Playground(Box<PlaygroundArgs>),
    /// Launch the local visual RPA Studio workbench with multi-context HUD recording, visual step-card editing, and CSV binding.
    #[cfg(feature = "live-preview")]
    Studio(Box<StudioArgs>),
    /// Run the loopback DevTools bridge for the zero-build MV3 Chrome extension (`extensions/chrome-bridge/`).
    #[cfg(feature = "live-preview")]
    BrowserBridge(Box<BrowserBridgeArgs>),
    /// Print the JSON Schema for the case file format.
    Schema,
    /// Diagnose compiled drivers, local browser/device/OCR tooling, and optional model connectivity.
    Doctor(Box<DoctorArgs>),
    /// Check for or install a verified `da` release from GitHub Releases.
    Update(Box<UpdateArgs>),
    /// Serve the Model Context Protocol on standard input and output.
    #[cfg(feature = "mcp")]
    Mcp(Box<McpArgs>),
    /// Manage persistent interactive sessions for step-by-step exploration.
    Session {
        /// Directory that stores session state. Defaults to `.da/sessions`.
        #[arg(long, global = true, value_name = "DIR")]
        sessions_dir: Option<PathBuf>,
        /// Idle timeout in milliseconds before sessions are reaped. Defaults to 1800000.
        #[arg(long, global = true, value_name = "MS")]
        idle_timeout_ms: Option<u64>,
        /// Target a running `da session daemon` (`http://127.0.0.1:<port>#token=<token>`) instead of standalone files.
        #[arg(long, global = true, value_name = "URL")]
        daemon: Option<String>,
        #[command(subcommand)]
        action: Box<SessionCommand>,
    },
}

#[derive(Debug, Args)]
struct SessionStartArgs {
    /// Attach a declared observer (`NAME=KIND`, `NAME=KIND:key=val`, or YAML/JSON mapping). Repeat for more than one.
    #[arg(long = "observe", value_name = "SPEC")]
    observe: Vec<String>,
    /// Atomically write input-masked `preview.png` and `preview.json` after UI steps without adding images to LLM content.
    #[arg(long)]
    preview_frames: bool,
    #[command(flatten)]
    model: ModelStartArgs,
}

#[derive(Debug, Args)]
struct SessionStepArgs {
    /// Session identifier returned by `da session start`.
    id: String,
    /// Step name (for example `browser.open`), when passing `--arg` flags.
    action: Option<String>,
    /// Step name (alternative to positional action).
    #[arg(long = "use", value_name = "STEP")]
    use_step: Option<String>,
    /// Step argument as `KEY=VALUE`. Repeat for more than one.
    #[arg(long = "arg", value_name = "KEY=VALUE", value_parser = parse_var)]
    args: Vec<(String, String)>,
    /// Step arguments mapping as YAML or JSON.
    #[arg(long, value_name = "YAML_OR_JSON")]
    with: Option<String>,
    /// Complete step definition as YAML or JSON.
    #[arg(long, value_name = "YAML_OR_JSON")]
    step: Option<String>,
    /// Read the step definition from a YAML or JSON file (`-` for stdin).
    #[arg(short = 'f', long, value_name = "FILE")]
    file: Option<PathBuf>,
    /// Save a value from the step result as `NAME=JSONPATH`.
    #[arg(long = "save", value_name = "NAME=JSONPATH", value_parser = parse_var)]
    save: Vec<(String, String)>,
}

#[derive(Debug, Args)]
struct SessionSnapshotArgs {
    /// Session identifier returned by `da session start`.
    id: String,
    /// Optional element reference from a prior snapshot to expand within.
    #[arg(long = "ref", value_name = "REF")]
    scope_ref: Option<String>,
    /// Maximum traversal depth (relative to root or `--ref`).
    #[arg(long, value_name = "N")]
    max_depth: Option<usize>,
    /// Maximum nodes included before truncation.
    #[arg(long, value_name = "N")]
    max_nodes: Option<usize>,
}

#[derive(Debug, Args)]
struct SessionSelectRefArgs {
    /// Session identifier returned by `da session start`.
    id: String,
    /// Natural-language target description (redacted via `Secrets`).
    #[arg(long, value_name = "TEXT")]
    query: String,
    /// Optional element reference from a prior snapshot to scope candidates within.
    #[arg(long = "ref", value_name = "REF")]
    scope_ref: Option<String>,
    /// Maximum snapshot traversal depth.
    #[arg(long, value_name = "N")]
    max_depth: Option<usize>,
    /// Maximum snapshot nodes included before truncation.
    #[arg(long, value_name = "N")]
    max_nodes: Option<usize>,
    #[command(flatten)]
    model: ModelCallArgs,
    /// Immediately execute a step (such as `browser.click`) using the selected `ref`.
    #[arg(long, value_name = "STEP")]
    act: Option<String>,
    /// Step arguments mapping as YAML or JSON when `--act` is passed.
    #[arg(long, value_name = "YAML_OR_JSON")]
    with: Option<String>,
    /// Step argument as `KEY=VALUE` when `--act` is passed. Repeat for more than one.
    #[arg(long = "arg", value_name = "KEY=VALUE", value_parser = parse_var)]
    args: Vec<(String, String)>,
    /// Save a value from the `--act` step result as `NAME=JSONPATH`.
    #[arg(long = "save", value_name = "NAME=JSONPATH", value_parser = parse_var)]
    save: Vec<(String, String)>,
}

#[derive(Debug, Args)]
struct SessionLocateArgs {
    /// Session identifier returned by `da session start`.
    id: String,
    /// Visual grounding query (redacted via `Secrets`).
    #[arg(long, value_name = "TEXT")]
    query: String,
    /// Coordinate adapter override (`auto`, `pixels`, `norm1000`, `norm1`, `bbox-pixels`, `bbox-1000`).
    #[arg(long, value_name = "MODE")]
    coord_mode: Option<String>,
    /// Enable two-stage coarse-to-fine CDP `clip + scale` crop locate for tiny icons and dense UIs.
    #[arg(long)]
    deep_think: bool,
    /// Draw Set-of-Mark (SoM) badges over interactive elements (safe non-value labels over `#000000`-masked inputs).
    #[arg(long)]
    som: bool,
    #[command(flatten)]
    model: ModelCallArgs,
    /// Immediately click the located target and record the step for `da session export`.
    #[arg(long)]
    click: bool,
}

#[derive(Debug, Args)]
struct SessionJudgeArgs {
    /// Session identifier returned by `da session start`.
    id: String,
    /// Evaluation rubric (redacted via `Secrets`).
    #[arg(long, value_name = "TEXT")]
    rubric: String,
    /// Custom evidence as YAML or JSON; defaults to redacted session steps and variables.
    #[arg(long, value_name = "YAML_OR_JSON")]
    evidence: Option<String>,
    /// Attach an input-masked PNG screenshot from the active visual session.
    #[arg(long)]
    screenshot: bool,
    #[command(flatten)]
    model: ModelCallArgs,
}

#[derive(Debug, Args)]
struct SessionExtractArgs {
    /// Session identifier returned by `da session start`.
    id: String,
    /// What structured data to extract (redacted via `Secrets`).
    #[arg(long, value_name = "TEXT")]
    query: String,
    /// Optional JSON Schema (YAML or JSON object) constraining extracted `data`.
    #[arg(long, value_name = "YAML_OR_JSON")]
    schema: Option<String>,
    /// Custom evidence as YAML or JSON; defaults to redacted session steps and variables.
    #[arg(long, value_name = "YAML_OR_JSON")]
    evidence: Option<String>,
    /// Attach an input-masked PNG screenshot from the active visual session.
    #[arg(long)]
    screenshot: bool,
    /// Save the extracted value into session variable `NAME` for subsequent steps.
    #[arg(long, value_name = "NAME")]
    save: Option<String>,
    #[command(flatten)]
    model: ModelCallArgs,
}

#[derive(Debug, Args)]
struct SessionActArgs {
    /// Session identifier returned by `da session start`.
    id: String,
    /// High-level goal for the bounded exploration loop (redacted via `Secrets`).
    #[arg(long, value_name = "TEXT")]
    goal: String,
    /// Maximum autonomous steps before stopping (1..=500). Defaults to 8.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_ACT_MAX_STEPS)]
    max_steps: usize,
    /// Optional custom evidence as YAML or JSON supplied on each iteration.
    #[arg(long, value_name = "YAML_OR_JSON")]
    evidence: Option<String>,
    /// Capture and attach an input-masked PNG screenshot on every iteration.
    #[arg(long)]
    screenshot: bool,
    /// Draw Set-of-Mark (SoM) badges on each iteration's masked screenshot (implies `--screenshot`).
    #[arg(long)]
    som: bool,
    /// Coordinate adapter override for visual actions (`auto`, `pixels`, `norm1000`, `norm1`, `bbox-pixels`, `bbox-1000`).
    #[arg(long, value_name = "MODE")]
    coord_mode: Option<String>,
    /// Unlock hybrid multi-driver mode exposing all registered drivers (`desktop.*`, `browser.*`, `cli.run`, `shell.*`, `proc.*`, `db.query`, `http.request`) together.
    #[arg(long)]
    hybrid: bool,
    /// Pinned constraint carried verbatim on every `act_step` iteration (repeatable; never compacted out).
    #[arg(long = "constraint", value_name = "TEXT")]
    constraints: Vec<String>,
    /// Require at least one deterministic read-only verification step since the last mutating action before accepting `status: "done"` (bounded to 1 interception).
    #[arg(long)]
    verify_before_done: bool,
    /// Opt-in sandbox flag allowing unmasked screenshot capture policy (`mask_inputs: false`; defaults to masked).
    #[arg(long)]
    allow_unmasked: bool,
    /// Enable opt-in two-stage ROI PNG crop refinement for small or zoom-requested visual targets.
    #[arg(long)]
    roi_zoom: bool,
    #[command(flatten)]
    model: ModelCallArgs,
}

#[derive(Debug, Args)]
struct SessionReplayArgs {
    /// Session identifier returned by `da session start`.
    id: String,
    /// Path to the YAML case file to replay inside the live session.
    #[arg(value_name = "CASE_FILE")]
    case: PathBuf,
    /// Override a case variable (`--var name=value`). Repeat for more than one.
    #[arg(long = "var", value_name = "NAME=VALUE", value_parser = parse_var)]
    vars: Vec<(String, String)>,
    /// Load variable overrides from a YAML file. Repeat for more than one.
    #[arg(long = "vars-file", value_name = "FILE")]
    vars_files: Vec<PathBuf>,
    /// First 1-based step index of the case to replay. Defaults to 1.
    #[arg(long, value_name = "N")]
    from_step: Option<usize>,
    /// Last 1-based step index of the case to replay (inclusive). Defaults to the last step.
    #[arg(long, value_name = "N")]
    until_step: Option<usize>,
    /// Behavior when a replayed step fails (`stop` or `ai-heal`). Defaults to `stop`.
    #[arg(long, value_name = "MODE", default_value = "stop")]
    on_failure: String,
    /// Maximum AI steps allowed to heal a single failed replay step. Defaults to 4.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_REPLAY_HEAL_MAX_STEPS)]
    heal_max_steps: usize,
    /// Capture and attach an input-masked PNG screenshot when `--on-failure ai-heal` triggers.
    #[arg(long)]
    screenshot: bool,
    /// Draw Set-of-Mark (SoM) badges during `--on-failure ai-heal` (implies `--screenshot`).
    #[arg(long)]
    som: bool,
    /// Coordinate adapter override during `--on-failure ai-heal`.
    #[arg(long, value_name = "MODE")]
    coord_mode: Option<String>,
    #[command(flatten)]
    model: ModelCallArgs,
}

#[derive(Debug, Args)]
struct SessionWaitForArgs {
    /// Session identifier returned by `da session start`.
    id: String,
    /// Semantic condition to wait for until true (redacted via `Secrets`).
    #[arg(long, value_name = "TEXT")]
    assertion: String,
    /// Total wait timeout in milliseconds (`1..=300000`). Defaults to 15000.
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_WAIT_FOR_TIMEOUT_MS)]
    timeout_ms: u64,
    /// Polling interval in milliseconds (`>= 100`). Defaults to 1000.
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_WAIT_FOR_INTERVAL_MS)]
    interval_ms: u64,
    /// Optional custom evidence as YAML or JSON supplied on each check.
    #[arg(long, value_name = "YAML_OR_JSON")]
    evidence: Option<String>,
    /// Capture and attach an input-masked PNG screenshot on each changed poll.
    #[arg(long)]
    screenshot: bool,
    /// Maximum model/hook runtime per individual check in milliseconds. Defaults to 30000.
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_HOOK_TIMEOUT_MS)]
    call_timeout_ms: u64,
    #[command(flatten)]
    model: ModelCallBaseArgs,
}

#[derive(Debug, Args)]
struct SessionFreezeContextArgs {
    /// Session identifier returned by `da session start`.
    id: String,
    /// Skip capturing an input-masked screenshot and freeze only the accessibility snapshot.
    #[arg(long)]
    no_screenshot: bool,
}

#[derive(Debug, Args)]
struct SessionExportArgs {
    /// Session identifier returned by `da session start`.
    id: String,
    /// Write the exported YAML case to `FILE`.
    #[arg(short = 'o', long = "out", value_name = "FILE")]
    out: Option<PathBuf>,
    /// Case `name:` written to the exported YAML.
    #[arg(long, value_name = "NAME")]
    name: Option<String>,
    /// Include read-only `browser.read` steps without `expect` or `save`.
    #[arg(long)]
    include_reads: bool,
    /// Print raw YAML to stdout instead of a JSON report object.
    #[arg(long)]
    yaml: bool,
}

#[cfg(feature = "live-preview")]
#[derive(Debug, Args)]
struct SessionDaemonArgs {
    /// Loopback TCP port on `127.0.0.1` (`0` selects an ephemeral port).
    #[arg(long, default_value_t = 0)]
    port: u16,
}

#[cfg(feature = "live-preview")]
#[derive(Debug, Args)]
struct SessionPreviewBridgeArgs {
    /// Session identifier returned by `da session start`.
    id: String,
    /// Loopback TCP port on `127.0.0.1` (`0` selects an ephemeral port).
    #[arg(long, default_value_t = 0)]
    port: u16,
    /// Screencast image format (`jpeg` or `png`).
    #[arg(long, default_value = "jpeg")]
    format: String,
    /// JPEG compression quality (`1..=100`).
    #[arg(long, default_value_t = 80)]
    quality: u8,
    /// Optional maximum screencast frame width in pixels.
    #[arg(long)]
    max_width: Option<u32>,
    /// Optional maximum screencast frame height in pixels.
    #[arg(long)]
    max_height: Option<u32>,
}

#[derive(Debug, Subcommand)]
enum SessionCommand {
    /// Create a new interactive session directory.
    Start(Box<SessionStartArgs>),
    /// Execute one step in an existing session.
    Step(Box<SessionStepArgs>),
    /// Take an accessibility snapshot without executing a step.
    Snapshot(Box<SessionSnapshotArgs>),
    /// Pause an active session for human takeover, immediately rejecting queued agent steps.
    Pause {
        /// Session identifier returned by `da session start`.
        id: String,
        /// Optional human-readable reason recorded in `state.json` and `preview.json`.
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },
    /// Resume a paused session so queued agent steps can proceed again.
    Resume {
        /// Session identifier returned by `da session start`.
        id: String,
    },
    /// Run the opt-in `127.0.0.1` loopback bearer-authenticated CDP screencast & takeover bridge.
    #[cfg(feature = "live-preview")]
    PreviewBridge(Box<SessionPreviewBridgeArgs>),
    /// Run the loopback bearer-authenticated multi-session daemon that owns session browsers across independent calls.
    #[cfg(feature = "live-preview")]
    Daemon(SessionDaemonArgs),
    /// Choose a candidate `ref` from the active snapshot using the built-in model or an external `model/select_ref` hook.
    SelectRef(Box<SessionSelectRefArgs>),
    /// Capture an input-masked screenshot, invoke `model/locate`, and reverse-synthesize a deterministic locator.
    Locate(Box<SessionLocateArgs>),
    /// Invoke `model/judge` over redacted session evidence (and optional masked screenshot) and exit 1 if `passed` is false.
    Judge(Box<SessionJudgeArgs>),
    /// Extract structured JSON data from redacted session state and optional masked screenshot (omitted from `export`).
    Extract(Box<SessionExtractArgs>),
    /// Run a bounded autonomous observe → decide → execute loop toward `--goal`, recording deterministic UI steps.
    Act(Box<SessionActArgs>),
    /// Replay a parameterized YAML case (or step range) inside the live session at 0 tokens, with optional bounded `--on-failure ai-heal`.
    Replay(Box<SessionReplayArgs>),
    /// Poll a semantic `--assertion` during exploration until true (skipping unchanged polls) or timed out.
    WaitFor(Box<SessionWaitForArgs>),
    /// Freeze the current redacted snapshot and masked screenshot for repeated read-only exploration queries.
    FreezeContext(Box<SessionFreezeContextArgs>),
    /// Clear any frozen exploration context on the session.
    UnfreezeContext {
        /// Session identifier returned by `da session start`.
        id: String,
    },
    /// Export successful steps as a deterministic, replayable YAML case.
    Export(Box<SessionExportArgs>),
    /// Close all resources and delete the session directory.
    Stop {
        /// Session identifier returned by `da session start`.
        id: String,
    },
    /// List active sessions and reap idle ones.
    List,
}

/// Splits a `--var name=value` argument.
fn parse_var(text: &str) -> Result<(String, String), String> {
    let Some((name, value)) = text.split_once('=') else {
        return Err(format!("`{text}` has no `=`; write `--var name=value`"));
    };
    if name.is_empty() {
        return Err(format!(
            "the name is empty in `{text}`; write `--var name=value`"
        ));
    }
    Ok((name.to_string(), value.to_string()))
}

/// Reads the `--jobs` count.
///
/// Zero is refused instead of treated as "one job" or "no job at all", because
/// either reading would silently run something other than what was asked for.
fn parse_jobs(text: &str) -> Result<usize, String> {
    match text.parse::<usize>() {
        Ok(0) => Err(
            "a run needs at least 1 job; write `--jobs 1` to run one case at a time".to_string(),
        ),
        Ok(jobs) => Ok(jobs),
        Err(_) => Err(format!(
            "`{text}` is not a number of jobs; write `--jobs N` with N at least 1"
        )),
    }
}

/// Reads the `--repeat-failures` count, refusing fewer than two attempts so a
/// classification always compares at least one re-run against the first pass.
fn parse_repeat_failures(text: &str) -> Result<usize, String> {
    match text.parse::<usize>() {
        Ok(0) | Ok(1) => Err(
            "`--repeat-failures` needs at least 2 attempts; write `--repeat-failures 2` to re-run each failure once"
                .to_string(),
        ),
        Ok(repeat) => Ok(repeat),
        Err(_) => Err(format!(
            "`{text}` is not a valid repeat count; write `--repeat-failures N` with N at least 2"
        )),
    }
}

/// Reads the `--repeat` count, refusing zero so every repeat run executes at least once.
fn parse_repeat(text: &str) -> Result<usize, String> {
    match text.parse::<usize>() {
        Ok(0) => Err(
            "a run needs `--repeat` of at least 1; write `--repeat 1` for a single run".to_string(),
        ),
        Ok(repeat) => Ok(repeat),
        Err(_) => Err(format!(
            "`{text}` is not a valid repeat count; write `--repeat N` with N at least 1"
        )),
    }
}

fn main() -> ExitCode {
    #[cfg(all(windows, feature = "desktop"))]
    {
        if let Some(code) = drivers::desktop::maybe_run_internal_uia_invoke() {
            return ExitCode::from(code);
        }
        drivers::desktop::enable_internal_uia_invoke_helper();
    }

    #[cfg(windows)]
    {
        // Windows MSVC defaults the OS main-thread PE stack reserve to 1 MiB,
        // which unoptimized debug builds with deep clap/tokio/reqwest/rustls
        // call chains can still approach; match Unix's 8 MiB main-thread stack.
        match std::thread::Builder::new()
            .name("da-main".to_string())
            .stack_size(8 * 1024 * 1024)
            .spawn(run_main)
        {
            Ok(handle) => match handle.join() {
                Ok(code) => code,
                Err(payload) => std::panic::resume_unwind(payload),
            },
            Err(_) => run_main(),
        }
    }
    #[cfg(not(windows))]
    {
        run_main()
    }
}

fn run_main() -> ExitCode {
    let cli = Cli::parse();

    let plugin_paths = deduplicate_paths(&cli.plugins);

    let mut registry = Registry::new();
    if let Err(message) =
        drivers::register(&mut registry).and_then(|()| drivers::register_observers(&mut registry))
    {
        let _ = write_stderr(&format!("da: internal error: {message}\n"));
        return DaExitCode::Environment.into();
    }
    let activated_plugins = match register_plugins(&mut registry, &plugin_paths) {
        Ok(paths) => paths,
        Err((code, message)) => {
            let _ = write_stderr(&format!("da: {message}\n"));
            return code.into();
        }
    };
    let session_plugins = if matches!(
        &cli.command,
        Command::Session { action, .. } if consumes_session_plugins(action)
    ) {
        activated_plugins.clone()
    } else {
        Vec::new()
    };

    let default_output = cli.output.unwrap_or(OutputFormat::Text);

    match cli.command {
        Command::Run(args) => dispatch_run(default_output, &mut registry, &plugin_paths, *args),
        Command::Compare(args) => compare(
            default_output,
            &args.baseline_dir,
            &args.candidate_dir,
            args.partial,
        ),
        Command::Report(args) => report(
            default_output,
            &args.directory,
            args.output_file,
            args.shareable,
            args.summary_md,
            args.report_link,
        ),
        Command::Lint(args) => dispatch_lint(default_output, &mut registry, &plugin_paths, *args),
        Command::List(args) => dispatch_list(default_output, *args),
        Command::Repair(args) => dispatch_repair(default_output, &registry, *args),
        Command::Optimize(args) => dispatch_optimize(default_output, &registry, *args),
        Command::Record(args) => dispatch_record(default_output, &registry, *args),
        #[cfg(feature = "live-preview")]
        Command::Playground(args) => {
            dispatch_playground(default_output, &registry, &activated_plugins, *args)
        }
        #[cfg(feature = "live-preview")]
        Command::Studio(args) => dispatch_studio(default_output, &registry, *args),
        #[cfg(feature = "live-preview")]
        Command::BrowserBridge(args) => dispatch_browser_bridge(default_output, *args),
        Command::Schema => print_schema(&registry, default_output),
        Command::Doctor(args) => dispatch_doctor(default_output, *args),
        Command::Update(args) => dispatch_update(default_output, *args),
        #[cfg(feature = "mcp")]
        Command::Mcp(args) => dispatch_mcp(&registry, &activated_plugins, *args),
        Command::Session {
            sessions_dir,
            idle_timeout_ms,
            daemon,
            action,
        } => run_session(
            cli.output.unwrap_or(OutputFormat::Json),
            &registry,
            sessions_dir,
            idle_timeout_ms,
            daemon.as_deref(),
            &session_plugins,
            *action,
        ),
    }
}

fn dispatch_record(
    default_output: OutputFormat,
    // `registry` is only consumed when the `desktop` feature is compiled in; kept unconditionally to keep one dispatch signature.
    #[allow(unused_variables)] registry: &Registry,
    args: RecordArgs,
) -> ExitCode {
    let has_from_events = args.from_events.is_some();
    let has_contexts = !args.context.is_empty();
    let has_browser = args.url.is_some() || has_contexts;
    let has_desktop = args.desktop_live
        || !args.desktop.is_empty()
        || args.desktop_title.is_some()
        || args.desktop_process.is_some();
    let is_mixed_live = has_browser && args.desktop_live;

    if !has_from_events && !has_browser && !has_desktop {
        return usage_error(
            "choose one recording source: `--url <URL>`, `--context <NAME>=<SPEC>`, `--from-events <FILE>`, `--desktop-live` (optionally combined with `--url`/`--context` for unified mixed recording), or `--desktop <CMD>` / `--desktop-title <TEXT>`",
        );
    }
    if has_from_events && (has_browser || has_desktop) {
        return usage_error(
            "cannot combine `--from-events` with live browser (`--url`/`--context`) or desktop (`--desktop*`) flags",
        );
    }
    if has_browser && has_desktop && !args.desktop_live {
        return usage_error(
            "add `--desktop-live` to combine browser (`--url`/`--context`) with native desktop recording; legacy terminal-REPL `--desktop` cannot be combined with browser flags",
        );
    }
    if has_contexts && (args.url.is_some() || args.connect.is_some() || args.profile.is_some()) {
        return usage_error(
            "cannot combine `--context` with top-level `--url`, `--connect`, or `--profile`",
        );
    }
    if args.capture_network.is_some() && !has_browser {
        return usage_error(
            "`--capture-network` can only be used with browser or mixed recording (`--url` or `--context`)",
        );
    }

    let result: Result<record::RecordResult, String> = if let Some(events_path) = args.from_events {
        record::record_from_events_file(&events_path, args.name.as_deref(), args.out.as_deref())
    } else if is_mixed_live {
        let mut parsed_contexts = Vec::with_capacity(args.context.len());
        for raw in &args.context {
            match record::parse_context_spec(raw) {
                Ok(spec) => parsed_contexts.push(spec),
                Err(message) => return usage_error(&message),
            }
        }
        if !parsed_contexts.is_empty()
            && let Err(message) = record::validate_context_specs(&parsed_contexts)
        {
            return usage_error(&message);
        }
        let mut scope = record::desktop_live::DesktopScopeFilter::default();
        if args.desktop_title.is_some() || args.desktop_process.is_some() {
            scope
                .allow_targets
                .push(record::desktop_live::DesktopWindowTarget {
                    hwnd: None,
                    executable: args.desktop_process,
                    title_contains: args.desktop_title,
                });
        }
        record::mixed::record_mixed(&record::mixed::MixedRecordOptions {
            url: args.url.unwrap_or_default(),
            contexts: parsed_contexts,
            connect: args.connect,
            profile: args.profile,
            capture_network: args.capture_network,
            headless: args.headless,
            keep_open: args.keep_open,
            desktop_launch: args.desktop,
            desktop_scope: scope,
            case_name: args.name,
            out_path: args.out,
            max_events: args.max_events,
            timeout_ms: args.timeout_ms,
            quiet: default_output == OutputFormat::Json,
            ..record::mixed::MixedRecordOptions::default()
        })
    } else if has_browser {
        let mut parsed_contexts = Vec::with_capacity(args.context.len());
        for raw in &args.context {
            match record::parse_context_spec(raw) {
                Ok(spec) => parsed_contexts.push(spec),
                Err(message) => return usage_error(&message),
            }
        }
        if !parsed_contexts.is_empty()
            && let Err(message) = record::validate_context_specs(&parsed_contexts)
        {
            return usage_error(&message);
        }
        #[cfg(feature = "browser")]
        {
            record::browser::record_browser(&record::browser::BrowserRecordOptions {
                url: args.url.unwrap_or_default(),
                contexts: parsed_contexts,
                case_name: args.name,
                out_path: args.out,
                connect: args.connect,
                profile: args.profile,
                capture_network: args.capture_network,
                headless: args.headless,
                max_events: args.max_events,
                timeout_ms: args.timeout_ms,
                keep_open: args.keep_open,
                quiet: default_output == OutputFormat::Json,
                ..record::browser::BrowserRecordOptions::default()
            })
        }
        #[cfg(not(feature = "browser"))]
        {
            let _ = parsed_contexts;
            Err("browser recording requires the `browser` feature in this build".to_string())
        }
    } else if args.desktop_live {
        let mut scope = record::desktop_live::DesktopScopeFilter::default();
        if args.desktop_title.is_some() || args.desktop_process.is_some() {
            scope
                .allow_targets
                .push(record::desktop_live::DesktopWindowTarget {
                    hwnd: None,
                    executable: args.desktop_process,
                    title_contains: args.desktop_title,
                });
        }
        record::desktop_live::record_desktop_live(&record::desktop_live::DesktopLiveOptions {
            launch_command: args.desktop,
            scope,
            case_name: args.name,
            out_path: args.out,
            max_events: args.max_events,
            timeout_ms: args.timeout_ms,
            quiet: default_output == OutputFormat::Json,
            ..record::desktop_live::DesktopLiveOptions::default()
        })
    } else {
        #[cfg(feature = "desktop")]
        {
            record::desktop::record_desktop(
                registry,
                &record::desktop::DesktopRecordOptions {
                    command: args.desktop,
                    title_contains: args.desktop_title,
                    process_name: args.desktop_process,
                    case_name: args.name,
                    out_path: args.out,
                    quiet: default_output == OutputFormat::Json,
                },
            )
        }
        #[cfg(not(feature = "desktop"))]
        {
            Err("desktop recording requires the `desktop` feature in this build".to_string())
        }
    };

    match result {
        Ok(recorded) => {
            match default_output {
                OutputFormat::Json => {
                    let mut payload = serde_json::json!({
                        "ok": true,
                        "case_name": recorded.case_name,
                        "raw_events": recorded.raw_events,
                        "step_count": recorded.step_count,
                        "output_path": recorded.output_path,
                        "required_env_vars": recorded.required_env_vars,
                        "yaml": recorded.yaml,
                    });
                    if let Some(net_path) = &recorded.network_capture_path
                        && let Some(obj) = payload.as_object_mut()
                    {
                        obj.insert(
                            "network_capture_path".to_string(),
                            serde_json::json!(net_path),
                        );
                        obj.insert(
                            "captured_requests".to_string(),
                            serde_json::json!(recorded.captured_requests),
                        );
                    }
                    let line =
                        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string());
                    let _ = write_stdout(&format!("{line}\n"));
                }
                OutputFormat::Text => {
                    if let Some(path) = &recorded.output_path {
                        let _ = write_stdout(&format!(
                            "Recorded {} step(s) (from {} event(s)) -> {}\n",
                            recorded.step_count,
                            recorded.raw_events,
                            path.display()
                        ));
                        if let Some(net_path) = &recorded.network_capture_path {
                            let _ = write_stdout(&format!(
                                "Captured {} network request(s) -> {}\n",
                                recorded.captured_requests,
                                net_path.display()
                            ));
                        }
                        if !recorded.required_env_vars.is_empty() {
                            let _ = write_stdout(&format!(
                                "Masked secrets via env vars: {}\n",
                                recorded.required_env_vars.join(", ")
                            ));
                        }
                    } else {
                        let _ = write_stdout(&recorded.yaml);
                    }
                }
            }
            DaExitCode::Success.into()
        }
        Err(message) => {
            match default_output {
                OutputFormat::Json => {
                    let payload = serde_json::json!({
                        "ok": false,
                        "error": message,
                    });
                    let line =
                        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string());
                    let _ = write_stdout(&format!("{line}\n"));
                }
                OutputFormat::Text => {
                    let _ = write_stderr(&format!("da record: {message}\n"));
                }
            }
            DaExitCode::Environment.into()
        }
    }
}

fn dispatch_update(default_output: OutputFormat, args: UpdateArgs) -> ExitCode {
    let mut options = UpdateOptions {
        check_only: args.check,
        version: args.version,
        force: args.force,
        ..UpdateOptions::default()
    };
    if let Some(download_url) = args.download_url {
        options.download_url = download_url;
    }
    if let Some(releases_url) = args.releases_url {
        options.releases_url = releases_url;
    }

    match update::run_update(&options) {
        Ok(outcome) => {
            match default_output {
                OutputFormat::Json => {
                    let line =
                        serde_json::to_string_pretty(&outcome).unwrap_or_else(|_| "{}".to_string());
                    let _ = write_stdout(&format!("{line}\n"));
                }
                OutputFormat::Text => {
                    let _ = write_stdout(&format!("{}\n", outcome.message));
                }
            }
            DaExitCode::Success.into()
        }
        Err(error) => {
            match default_output {
                OutputFormat::Json => {
                    let payload = serde_json::json!({
                        "ok": false,
                        "error": {
                            "kind": error.kind.as_str(),
                            "message": error.message,
                        }
                    });
                    let line =
                        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string());
                    let _ = write_stdout(&format!("{line}\n"));
                }
                OutputFormat::Text => {
                    let _ = write_stderr(&format!("da update: {}\n", error.message));
                }
            }
            error.exit_code().into()
        }
    }
}

fn dispatch_run(
    default_output: OutputFormat,
    registry: &mut Registry,
    cli_plugins: &[PathBuf],
    args: RunArgs,
) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let config_path = match WorkspaceConfig::discover(
        args.config.as_deref(),
        !args.paths.is_empty(),
        !args.filters.projects.is_empty(),
        &cwd,
    ) {
        Ok(path) => path,
        Err(message) => return usage_error(&message),
    };

    if args.retries.is_some_and(|n| n > 0) && args.repeat > 1 {
        return usage_error(
            "`--retries` and `--repeat > 1` cannot be combined; use `--retries` for CI recovery or `--repeat` to measure flakiness",
        );
    }
    if args.repeat_failures.is_some() && (args.repeat > 1 || args.retries.is_some_and(|n| n > 0)) {
        return usage_error(
            "`--repeat-failures` cannot be combined with `--repeat > 1` or `--retries > 0`; run `--repeat-failures N` alone to classify only the cases that fail",
        );
    }
    if args.repeat_failures.is_some() && (args.checkpoint.is_some() || args.resume) {
        return usage_error(
            "`--repeat-failures` cannot be combined with `--checkpoint` or `--resume`; every attempt must start from a fresh run",
        );
    }
    let data_batch = match parse_run_data_options(
        &args.data_input,
        args.checkpoint,
        args.resume,
        &args.export_vars,
        args.repeat,
    ) {
        Ok(batch) => batch,
        Err(message) => return usage_error(&message),
    };
    let filters = match args.filters.into_filters() {
        Ok(filters) => filters,
        Err(message) => return usage_error(&message),
    };
    let on_failure = match RunOnFailure::parse(&args.on_failure) {
        Ok(mode) => mode,
        Err(message) => return usage_error(&message),
    };
    let resolved_models = match args.model.resolve() {
        Ok(models) => models,
        Err(message) => return usage_error(&message),
    };
    let ai_config = if args.allow_ai {
        if args.ai_max_calls == 0 {
            return usage_error("`--ai-max-calls` must be at least 1");
        }
        if args.heal_max_steps == 0 {
            return usage_error("`--heal-max-steps` must be at least 1");
        }
        if args.ai_timeout_ms == 0 {
            return usage_error("`--ai-timeout-ms` must be greater than 0");
        }
        let mut hook = resolved_models.hook;
        let mut model = resolved_models.model;
        if hook.is_none() && model.is_none() {
            if let Ok(env_hook) = std::env::var("DA_MODEL_HOOK")
                && !env_hook.trim().is_empty()
            {
                hook = Some(ModelHookSpec {
                    command: env_hook,
                    args: Vec::new(),
                });
            } else if let Ok(env_model) = std::env::var("DA_MODEL")
                && !env_model.trim().is_empty()
            {
                model = Some(BuiltinModelSpec {
                    model: env_model,
                    adapter: None,
                    endpoint: None,
                    api_key_env: None,
                    reasoning_effort: None,
                    coord_mode: None,
                });
            }
        }
        if hook.is_none() && model.is_none() {
            return usage_error(
                "`--allow-ai` requires `--model <MODEL>` (or `DA_MODEL`) or `--model-hook <EXECUTABLE>` (or `DA_MODEL_HOOK`)",
            );
        }
        if let Some(spec) = &model
            && let Err(message) = session::validate_builtin_model(spec)
        {
            return usage_error(&message);
        }
        let coord_mode = model
            .as_ref()
            .and_then(|spec| spec.coord_mode)
            .unwrap_or_default();
        Some(RunAiConfig {
            model_hook: hook,
            model,
            timeout_ms: args.ai_timeout_ms,
            max_calls: args.ai_max_calls,
            heal_max_steps: args.heal_max_steps,
            coord_mode,
        })
    } else {
        if on_failure == RunOnFailure::AiHeal {
            return usage_error(
                "`--on-failure ai-heal` requires `--allow-ai` with `--model` or `--model-hook` (default `da run` is 0-token)",
            );
        }
        if resolved_models.model.is_some() || resolved_models.hook.is_some() {
            return usage_error(
                "`--model` and `--model-hook` on `da run` require `--allow-ai` (default `da run` is strictly 0-token)",
            );
        }
        None
    };

    let (case_source, jobs, retries, bail, bundle_dir, no_bundle, record, trace_steps) =
        if let Some(cfg_path) = config_path {
            let ws = match WorkspaceConfig::load(&cfg_path) {
                Ok(ws) => ws,
                Err(message) => return usage_error(&message),
            };
            let selected_projects = match ws.select_projects(&filters.project) {
                Ok(projects) => projects,
                Err(message) => return usage_error(&message),
            };
            if let Err((code, message)) = register_workspace_plugins(
                registry,
                &ws,
                &selected_projects,
                cli_plugins,
                args.trust_config_plugins,
            ) {
                let _ = write_stderr(&format!("error: {message}\n"));
                return code.into();
            }
            let resolved = ws.resolve_run_settings(
                &selected_projects,
                &CliRunOverrides {
                    jobs: args.jobs,
                    retries: args.retries,
                    bail: args.bail,
                    bundle_dir: args.bundle_dir,
                    no_bundle: args.no_bundle,
                    record: args.record,
                    trace_steps: args.trace_steps,
                    repeat: args.repeat,
                },
            );
            (
                CaseSource::Workspace {
                    config: Box::new(ws),
                    selected_projects,
                    cli_vars_files: args.vars.vars_files,
                    cli_inline_vars: args.vars.vars,
                },
                resolved.jobs,
                resolved.retries,
                resolved.bail,
                resolved.bundle_dir,
                resolved.no_bundle,
                resolved.record,
                resolved.trace_steps,
            )
        } else {
            let sources = match VarSources::load(&args.vars.vars_files, &args.vars.vars) {
                Ok(sources) => sources,
                Err(message) => return usage_error(&message),
            };
            (
                CaseSource::Direct {
                    paths: args.paths,
                    sources,
                },
                args.jobs.unwrap_or(1),
                args.retries.unwrap_or(0),
                args.bail,
                args.bundle_dir,
                args.no_bundle,
                args.record,
                args.trace_steps,
            )
        };

    if trace_steps && record.is_none() {
        return usage_error("`--trace-steps` requires `--record <DIRECTORY>`");
    }
    if let Some(directory) = &record
        && let Err(message) = check_record_directory(directory)
    {
        return usage_error(&message);
    }
    run(
        default_output,
        registry,
        RunOptions {
            source: case_source,
            filters,
            bundle_dir,
            no_bundle,
            record,
            trace_steps,
            jobs,
            bail,
            retries,
            repeat: args.repeat,
            repeat_failures: args.repeat_failures,
            summary_md: args.summary_md,
            report_link: args.report_link,
            on_failure,
            ai_config,
            data_batch,
        },
    )
}

fn dispatch_doctor(default_output: OutputFormat, args: DoctorArgs) -> ExitCode {
    if args.timeout_ms == 0 {
        return usage_error("`--timeout-ms` must be greater than 0");
    }
    let mut checks = Vec::with_capacity(args.checks.len());
    for raw in &args.checks {
        match DoctorCheckName::parse(raw) {
            Ok(check) => checks.push(check),
            Err(message) => return usage_error(&message),
        }
    }
    let resolved = match args.model.resolve() {
        Ok(models) => models,
        Err(message) => return usage_error(&message),
    };
    let report = doctor::run_doctor(&DoctorOptions {
        checks,
        verify_model: args.verify_model,
        timeout_ms: args.timeout_ms,
        model: resolved.model,
        model_hook: resolved.hook,
    });
    let rendered = doctor::render_doctor(&report, default_output.into());
    let _ = write_stdout(&rendered.stdout);
    let _ = write_stderr(&rendered.stderr);
    report.exit_code.into()
}

fn dispatch_lint(
    default_output: OutputFormat,
    registry: &mut Registry,
    cli_plugins: &[PathBuf],
    args: LintArgs,
) -> ExitCode {
    if let Some(reason) = &args.allow_weaken {
        if reason.trim().is_empty() {
            return lint_usage_error(
                default_output,
                "`--allow-weaken` requires a non-empty reason explaining the intentional contract change",
            );
        }
        if args.against.is_none() {
            return lint_usage_error(
                default_output,
                "`--allow-weaken` requires `--against <PATH>`",
            );
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let config_path = match WorkspaceConfig::discover(
        args.config.as_deref(),
        !args.paths.is_empty(),
        !args.filters.projects.is_empty(),
        &cwd,
    ) {
        Ok(path) => path,
        Err(message) => return lint_usage_error(default_output, &message),
    };
    let data_input = match parse_data_input_args(&args.data_input) {
        Ok(input) => input,
        Err(message) => return lint_usage_error(default_output, &message),
    };
    let filters = match args.filters.into_filters() {
        Ok(filters) => filters,
        Err(message) => return lint_usage_error(default_output, &message),
    };
    let case_source = if let Some(cfg_path) = config_path {
        let ws = match WorkspaceConfig::load(&cfg_path) {
            Ok(ws) => ws,
            Err(message) => return lint_usage_error(default_output, &message),
        };
        let selected_projects = match ws.select_projects(&filters.project) {
            Ok(projects) => projects,
            Err(message) => return lint_usage_error(default_output, &message),
        };
        if let Err((code, message)) = register_workspace_plugins(
            registry,
            &ws,
            &selected_projects,
            cli_plugins,
            args.trust_config_plugins,
        ) {
            if default_output == OutputFormat::Json {
                let err = serde_json::json!({
                    "ok": false,
                    "error": { "kind": "usage", "message": message }
                });
                let _ = write_stdout(&format!("{err}\n"));
            }
            let _ = write_stderr(&format!("error: {message}\n"));
            return code.into();
        }
        CaseSource::Workspace {
            config: Box::new(ws),
            selected_projects,
            cli_vars_files: args.vars.vars_files,
            cli_inline_vars: args.vars.vars,
        }
    } else {
        let sources = match VarSources::load(&args.vars.vars_files, &args.vars.vars) {
            Ok(sources) => sources,
            Err(message) => return usage_error(&message),
        };
        CaseSource::Direct {
            paths: args.paths,
            sources,
        }
    };
    lint(
        registry,
        LintOptions {
            source: case_source,
            format: default_output,
            against: args.against,
            allow_weaken: args.allow_weaken,
            filters,
            data_input,
        },
    )
}

fn dispatch_list(default_output: OutputFormat, args: ListArgs) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let config_path = match WorkspaceConfig::discover(
        args.config.as_deref(),
        !args.paths.is_empty(),
        !args.filters.projects.is_empty(),
        &cwd,
    ) {
        Ok(path) => path,
        Err(message) => return lint_usage_error(default_output, &message),
    };
    let filters = match args.filters.into_filters() {
        Ok(filters) => filters,
        Err(message) => return lint_usage_error(default_output, &message),
    };

    let mut errors = Vec::new();
    let mut files = Vec::new();
    let mut discovered: Vec<(LoadedCase, Filters)> = Vec::new();
    if let Some(cfg_path) = config_path {
        let ws = match WorkspaceConfig::load(&cfg_path) {
            Ok(ws) => ws,
            Err(message) => return lint_usage_error(default_output, &message),
        };
        let selected_projects = match ws.select_projects(&filters.project) {
            Ok(projects) => projects,
            Err(message) => return lint_usage_error(default_output, &message),
        };
        for project_name in &selected_projects {
            let Some(project) = ws.projects.get(project_name) else {
                continue;
            };
            let effective = ws.filters_for(project_name, &filters);
            let cases = list_load_cases(
                &project.paths,
                Some((project_name, &project.covers, project.always_run)),
                Some(&ws.path),
                &mut files,
                &mut errors,
            );
            for case in cases {
                discovered.push((case, effective.clone()));
            }
        }
    } else {
        let cases = list_load_cases(&args.paths, None, None, &mut files, &mut errors);
        for case in cases {
            discovered.push((case, filters.clone()));
        }
    }

    let all_cases: Vec<LoadedCase> = discovered.iter().map(|(case, _)| case.clone()).collect();
    let available = filter::Available::of(&all_cases);
    let total_discovered = all_cases.len();
    let uncovered_count = all_cases
        .iter()
        .filter(|loaded| filter::is_uncovered(&loaded.case))
        .count();
    let mut cases = Vec::new();
    for (loaded, effective) in &discovered {
        if let Some(matched_by) = effective.selection_reasons(&loaded.case) {
            cases.push(output::ListCase {
                file: loaded.path.clone(),
                name: loaded.case.name.clone(),
                project: loaded.case.project.clone(),
                suite: loaded.case.suite.clone(),
                layer: loaded.case.layer.clone(),
                tags: loaded.case.tags.clone(),
                covers: loaded.case.covers.clone(),
                matched_by,
            });
        }
    }
    let selected_count = cases.len();
    let filtered_count = total_discovered.saturating_sub(selected_count);
    let no_match = if errors.is_empty() && selected_count == 0 && !args.allow_empty {
        Some(filter::no_match_message_with_uncovered(
            &filters,
            &available,
            uncovered_count,
        ))
    } else {
        None
    };
    let secrets = Secrets::new();
    let report = output::ListReport {
        files: files.len(),
        total_discovered,
        selected_count,
        filtered_count,
        uncovered_count,
        cases,
        available,
        errors,
        no_match,
    };
    let rendered = output::render_list(&report, default_output.into(), &secrets);
    let _ = write_stdout(&rendered.stdout);
    let _ = write_stderr(&rendered.stderr);
    if !report.errors.is_empty() {
        rejected_exit_code(&report.errors).into()
    } else if report.no_match.is_some() {
        DaExitCode::Usage.into()
    } else {
        DaExitCode::Success.into()
    }
}

/// Loads cases for `da list` without expanding variables, preflighting or
/// executing anything; only file discovery, parsing and workspace metadata
/// inheritance matter for selection.
fn list_load_cases(
    paths: &[PathBuf],
    project: Option<(&str, &[String], bool)>,
    config_path: Option<&Path>,
    files: &mut Vec<PathBuf>,
    errors: &mut Vec<CaseError>,
) -> Vec<LoadedCase> {
    let discovered = match case::discover(paths) {
        Ok(discovered) => discovered,
        Err(error) => {
            errors.push(error);
            return Vec::new();
        }
    };
    if discovered.is_empty() {
        let message = match project {
            Some((name, _, _)) => format!(
                "project `{name}`: no `.yaml` or `.yml` case files found; check `projects.{name}.paths` in `{}`",
                core_paths::display(config_path.unwrap_or_else(|| Path::new("da.yaml")))
            ),
            None => "no `.yaml` or `.yml` case files found; pass a case file or a directory that contains one".to_string(),
        };
        errors.push(CaseError::invalid(
            paths.first().cloned().unwrap_or_default(),
            message,
        ));
        return Vec::new();
    }
    let mut cases = Vec::new();
    for file in discovered {
        files.push(file.clone());
        match case::load_file_suite(&file) {
            Ok(loaded) => {
                for mut loaded_case in loaded.cases {
                    if let Some((name, covers, always_run)) = project {
                        if loaded_case.case.project.is_none() {
                            loaded_case.case.project = Some(name.to_string());
                        }
                        if !covers.is_empty() {
                            let mut merged = covers.to_vec();
                            for cover in &loaded_case.case.covers {
                                if !merged.contains(cover) {
                                    merged.push(cover.clone());
                                }
                            }
                            loaded_case.case.covers = merged;
                        }
                        if always_run {
                            loaded_case.case.always_run = true;
                        }
                    }
                    cases.push(loaded_case);
                }
            }
            Err(error) => errors.push(error),
        }
    }
    cases
}
fn dispatch_repair(
    default_output: OutputFormat,
    registry: &Registry,
    args: RepairArgs,
) -> ExitCode {
    let resolved_models = match args.model.resolve() {
        Ok(models) => models,
        Err(message) => return usage_error(&message),
    };
    let sources = match VarSources::load(&args.vars.vars_files, &args.vars.vars) {
        Ok(sources) => sources,
        Err(message) => return usage_error(&message),
    };
    let mut secrets = Secrets::new();
    let mut var_overrides = Vec::new();
    let mut overridden_names = BTreeSet::new();
    for (file, entries) in &sources.files {
        for (name, value) in entries {
            overridden_names.insert(name.clone());
            match case::expand_env(value, &mut secrets) {
                Ok(expanded) => var_overrides.push((name.clone(), expanded)),
                Err(message) => {
                    let msg = format!("{}: variable `{name}`: {message}", file.display());
                    let _ = write_stderr(&format!("da repair: {}\n", secrets.redact(&msg)));
                    return DaExitCode::InvalidCase.into();
                }
            }
        }
    }
    for (name, _) in &sources.inline {
        overridden_names.insert(name.clone());
    }
    var_overrides.extend(sources.inline);
    let overridden_vars: Vec<String> = overridden_names.into_iter().collect();
    let coord_mode = resolved_models
        .model
        .as_ref()
        .and_then(|spec| spec.coord_mode);

    let outcome = repair::run_repair(
        RepairRequest {
            case_path: args.case,
            var_overrides,
            overridden_vars,
            out: args.out,
            in_place: args.in_place,
            dry_run: args.dry_run,
            max_repairs: args.max_repairs,
            timeout_ms: args.timeout_ms,
            verify: !args.no_verify,
            som: args.som,
            deep_think: args.deep_think,
            model_hook: resolved_models.hook,
            model: resolved_models.model,
            coord_mode,
        },
        registry,
        &mut secrets,
    );

    match default_output {
        OutputFormat::Json => {
            let line =
                serde_json::to_string_pretty(&outcome.payload).unwrap_or_else(|_| "{}".to_string());
            let _ = write_stdout(&format!("{line}\n"));
        }
        OutputFormat::Text => {
            if outcome.exit_code == DaExitCode::Success {
                let _ = write_stdout(&outcome.text);
            } else {
                let _ = write_stderr(&outcome.text);
            }
        }
    }
    outcome.exit_code.into()
}

fn dispatch_optimize(
    default_output: OutputFormat,
    registry: &Registry,
    args: OptimizeArgs,
) -> ExitCode {
    let resolved_models = match args.model.resolve() {
        Ok(models) => models,
        Err(message) => return usage_error(&message),
    };
    let sources = match VarSources::load(&args.vars.vars_files, &args.vars.vars) {
        Ok(sources) => sources,
        Err(message) => return usage_error(&message),
    };
    let mut secrets = Secrets::new();
    let mut var_overrides = Vec::new();
    let mut overridden_names = BTreeSet::new();
    for (file, entries) in &sources.files {
        for (name, value) in entries {
            overridden_names.insert(name.clone());
            match case::expand_env(value, &mut secrets) {
                Ok(expanded) => var_overrides.push((name.clone(), expanded)),
                Err(message) => {
                    let msg = format!("{}: variable `{name}`: {message}", file.display());
                    let _ = write_stderr(&format!("da optimize: {}\n", secrets.redact(&msg)));
                    return DaExitCode::InvalidCase.into();
                }
            }
        }
    }
    for (name, _) in &sources.inline {
        overridden_names.insert(name.clone());
    }
    var_overrides.extend(sources.inline);
    let overridden_vars: Vec<String> = overridden_names.into_iter().collect();

    let outcome = optimize::run_optimize(
        OptimizeRequest {
            case_path: args.case,
            trace_dir: args.trace_dir,
            network_path: args.network_path,
            allow_api_shortcuts: args.allow_api_shortcuts,
            verify: args.verify,
            var_overrides,
            overridden_vars,
            out: args.out,
            in_place: args.in_place,
            dry_run: args.dry_run,
            timeout_ms: args.timeout_ms,
            model_hook: resolved_models.hook,
            model: resolved_models.model,
        },
        registry,
        &mut secrets,
    );

    match default_output {
        OutputFormat::Json => {
            let line =
                serde_json::to_string_pretty(&outcome.payload).unwrap_or_else(|_| "{}".to_string());
            let _ = write_stdout(&format!("{line}\n"));
        }
        OutputFormat::Text => {
            if outcome.exit_code == DaExitCode::Success {
                let _ = write_stdout(&outcome.text);
            } else {
                let _ = write_stderr(&outcome.text);
            }
        }
    }
    outcome.exit_code.into()
}

#[cfg(feature = "live-preview")]
fn dispatch_playground(
    format: OutputFormat,
    registry: &Registry,
    activated_plugins: &[String],
    args: PlaygroundArgs,
) -> ExitCode {
    use do_anything::playground::{PlaygroundConfig, PlaygroundServer};

    let resolved_models = match args.model.resolve() {
        Ok(models) => models,
        Err(message) => return usage_error(&message),
    };
    if let Some(spec) = &resolved_models.model
        && let Err(message) = session::validate_builtin_model(spec)
    {
        return usage_error(&message);
    }
    let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let config = PlaygroundConfig {
        sessions_dir: args
            .sessions_dir
            .unwrap_or_else(|| PathBuf::from(DEFAULT_SESSIONS_DIR)),
        session_id: args.session,
        initial_url: args.url,
        connect: args.connect,
        headless: !args.headed,
        port: args.port,
        format: args.format,
        quality: args.quality,
        max_width: args.max_width,
        max_height: args.max_height,
        model_hook: resolved_models.hook,
        model: resolved_models.model,
        plugins: activated_plugins.to_vec(),
        base_directory,
    };
    if let Err(message) = config.validate() {
        return usage_error(&message);
    }
    let mut server = match PlaygroundServer::start(config, registry.clone()) {
        Ok(server) => server,
        Err(message) => {
            if format == OutputFormat::Json {
                let err = serde_json::json!({
                    "ok": false,
                    "error": { "kind": "environment", "message": message }
                });
                let _ = write_stdout(&format!("{err}\n"));
            } else {
                let _ = write_stderr(&format!("da playground: {message}\n"));
            }
            return DaExitCode::Environment.into();
        }
    };

    let announcement = server.announcement_json();
    if format == OutputFormat::Json {
        let _ = write_stdout(&format!("{announcement}\n"));
    } else {
        let _ = write_stdout(&format!(
            "da playground listening on {}\n  Open UI:    {}\n  Session ID: {}\n  WebSocket:  {}\nPress Ctrl+C or close stdin to stop.\n",
            server.addr(),
            server.ui_url(),
            server.session_id(),
            server.ws_url(),
        ));
    }

    let mut stdin = io::stdin().lock();
    let mut buf = [0u8; 64];
    loop {
        match stdin.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    server.shutdown();
    DaExitCode::Success.into()
}

#[cfg(feature = "live-preview")]
fn dispatch_studio(format: OutputFormat, registry: &Registry, args: StudioArgs) -> ExitCode {
    use do_anything::studio::{StudioConfig, StudioServer, open_url_in_browser};
    use std::sync::atomic::{AtomicBool, Ordering};

    let resolved_models = match args.model.resolve() {
        Ok(models) => models,
        Err(message) => return usage_error(&message),
    };
    if let Some(spec) = &resolved_models.model
        && let Err(message) = session::validate_builtin_model(spec)
    {
        return usage_error(&message);
    }
    let workspace = args
        .workspace
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let config = StudioConfig {
        workspace,
        initial_file: args.file,
        port: args.port,
        model_hook: resolved_models.hook,
        model: resolved_models.model,
    };
    if let Err(message) = config.validate() {
        return usage_error(&message);
    }

    let mut server = match StudioServer::start(config, registry.clone()) {
        Ok(server) => server,
        Err(message) => {
            if format == OutputFormat::Json {
                let err = serde_json::json!({
                    "ok": false,
                    "error": { "kind": "environment", "message": message }
                });
                let _ = write_stdout(&format!("{err}\n"));
            } else {
                let _ = write_stderr(&format!("da studio: {message}\n"));
            }
            return DaExitCode::Environment.into();
        }
    };

    let ui_url = server.ui_url();
    if !args.no_open {
        let _ = open_url_in_browser(&ui_url);
    }

    let announcement = server.announcement_json();
    if format == OutputFormat::Json {
        let _ = write_stdout(&format!("{announcement}\n"));
    } else {
        let _ = write_stdout(&format!(
            "da studio listening on {}\n  Open UI:   {}\n  WebSocket: {}\nPress Ctrl+C or close stdin to stop.\n",
            server.addr(),
            ui_url,
            server.ws_url(),
        ));
    }

    let stopped = Arc::new(AtomicBool::new(false));
    let ctrlc_flag = Arc::clone(&stopped);
    let _ = ctrlc::set_handler(move || {
        ctrlc_flag.store(true, Ordering::SeqCst);
    });

    let stdin_flag = Arc::clone(&stopped);
    let _ = std::thread::Builder::new()
        .name("da-studio-stdin".to_string())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut buf = [0u8; 64];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        stdin_flag.store(true, Ordering::SeqCst);
                        break;
                    }
                    Ok(_) => {}
                }
            }
        });

    while !stopped.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(25));
    }
    server.shutdown();
    DaExitCode::Success.into()
}

#[cfg(feature = "live-preview")]
fn dispatch_browser_bridge(format: OutputFormat, args: BrowserBridgeArgs) -> ExitCode {
    use do_anything::browser_bridge::{BridgeServerConfig, BrowserBridgeServer};

    let config = BridgeServerConfig {
        port: args.port,
        token: args.token,
    };
    if let Err(message) = config.validate() {
        return usage_error(&message);
    }
    let mut bridge = match BrowserBridgeServer::start(config) {
        Ok(bridge) => bridge,
        Err(message) => {
            if format == OutputFormat::Json {
                let err = serde_json::json!({
                    "ok": false,
                    "error": { "kind": "environment", "message": message }
                });
                let _ = write_stdout(&format!("{err}\n"));
            } else {
                let _ = write_stderr(&format!("da browser-bridge: {message}\n"));
            }
            return DaExitCode::Environment.into();
        }
    };

    let announcement = bridge.announcement_json();
    if format == OutputFormat::Json {
        let _ = write_stdout(&format!("{announcement}\n"));
    } else {
        let _ = write_stdout(&format!(
            "da browser-bridge listening on {}\n  Extension WS: {}\n  Pairing Token: {}\n  Connect URL:  {}\n  Env hint:     DA_BROWSER_CONNECT={}\nLoad `extensions/chrome-bridge/` in chrome://extensions, connect, then run `da`.\nPress Ctrl+C or close stdin to stop.\n",
            bridge.addr(),
            bridge.extension_ws_url(),
            bridge.token(),
            bridge.http_url(),
            bridge.http_url(),
        ));
    }

    let mut stdin = io::stdin().lock();
    let mut buf = [0u8; 64];
    loop {
        match stdin.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    bridge.shutdown();
    DaExitCode::Success.into()
}

#[cfg(feature = "mcp")]
fn dispatch_mcp(registry: &Registry, activated_plugins: &[String], args: McpArgs) -> ExitCode {
    let resolved_models = match args.model.resolve() {
        Ok(models) => models,
        Err(message) => return usage_error(&message),
    };
    if let Some(spec) = &resolved_models.model
        && let Err(message) = session::validate_builtin_model(spec)
    {
        return usage_error(&message);
    }
    do_anything::mcp::serve(
        registry,
        do_anything::mcp::Options {
            sessions_dir: args
                .sessions_dir
                .unwrap_or_else(|| PathBuf::from(DEFAULT_SESSIONS_DIR)),
            idle_timeout_ms: args.idle_timeout_ms.unwrap_or(DEFAULT_IDLE_TIMEOUT_MS),
            model_hook: resolved_models.hook,
            model: resolved_models.model,
            plugins: activated_plugins.to_vec(),
        },
    )
    .into()
}

struct CliModelFlags<'a> {
    hook_flag: &'a str,
    hook_arg_flag: &'a str,
    model_flag: &'a str,
    adapter_flag: &'a str,
    endpoint_flag: &'a str,
    api_key_env_flag: &'a str,
    reasoning_effort_flag: &'a str,
    coord_mode_flag: &'a str,
}

const START_CLI_MODEL_FLAGS: CliModelFlags<'static> = CliModelFlags {
    hook_flag: "--model-hook",
    hook_arg_flag: "--model-hook-arg",
    model_flag: "--model",
    adapter_flag: "--model-adapter",
    endpoint_flag: "--model-endpoint",
    api_key_env_flag: "--model-api-key-env",
    reasoning_effort_flag: "--model-reasoning-effort",
    coord_mode_flag: "--model-coord-mode",
};

const CALL_CLI_MODEL_FLAGS: CliModelFlags<'static> = CliModelFlags {
    hook_flag: "--hook",
    hook_arg_flag: "--hook-arg",
    model_flag: "--model",
    adapter_flag: "--adapter",
    endpoint_flag: "--endpoint",
    api_key_env_flag: "--api-key-env",
    reasoning_effort_flag: "--reasoning-effort",
    coord_mode_flag: "--coord-mode",
};

struct CliModelInputs {
    hook: Option<String>,
    hook_args: Vec<String>,
    model: Option<String>,
    adapter: Option<String>,
    endpoint: Option<String>,
    api_key_env: Option<String>,
    reasoning_effort: Option<String>,
    coord_mode: Option<String>,
}

impl ModelStartArgs {
    fn resolve(self) -> Result<ResolvedCliModelConfig, String> {
        resolve_cli_model_config(
            CliModelInputs {
                hook: self.model_hook,
                hook_args: self.model_hook_args,
                model: self.model,
                adapter: self.model_adapter,
                endpoint: self.model_endpoint,
                api_key_env: self.model_api_key_env,
                reasoning_effort: self.model_reasoning_effort,
                coord_mode: self.model_coord_mode,
            },
            &START_CLI_MODEL_FLAGS,
            true,
        )
    }
}

impl ModelCallBaseArgs {
    fn resolve(self) -> Result<ResolvedCliModelConfig, String> {
        resolve_cli_model_config(
            CliModelInputs {
                hook: self.hook,
                hook_args: self.hook_args,
                model: self.model,
                adapter: self.adapter,
                endpoint: self.endpoint,
                api_key_env: self.api_key_env,
                reasoning_effort: self.reasoning_effort,
                coord_mode: None,
            },
            &CALL_CLI_MODEL_FLAGS,
            false,
        )
    }
}

impl ModelCallArgs {
    fn resolve(self) -> Result<(ResolvedCliModelConfig, u64), String> {
        let timeout_ms = self.timeout_ms;
        let resolved = self.base.resolve()?;
        Ok((resolved, timeout_ms))
    }
}

fn build_cli_hook_spec(
    command: Option<String>,
    args: Vec<String>,
    cmd_flag: &str,
    arg_flag: &str,
) -> Result<Option<ModelHookSpec>, String> {
    match command {
        Some(cmd) => {
            if cmd.trim().is_empty() {
                return Err(format!("`{cmd_flag}` executable path must not be empty"));
            }
            Ok(Some(ModelHookSpec { command: cmd, args }))
        }
        None if args.is_empty() => Ok(None),
        None => Err(format!("`{arg_flag}` requires `{cmd_flag} <EXECUTABLE>`")),
    }
}

fn build_cli_model_spec(
    inputs: CliModelInputs,
    flags: &CliModelFlags<'_>,
    require_model_for_effort: bool,
) -> Result<(Option<BuiltinModelSpec>, Option<String>), String> {
    for (value, flag) in [
        (&inputs.adapter, flags.adapter_flag),
        (&inputs.endpoint, flags.endpoint_flag),
        (&inputs.api_key_env, flags.api_key_env_flag),
    ] {
        if let Some(raw) = value
            && raw.trim().is_empty()
        {
            return Err(format!("`{flag}` must not be empty"));
        }
    }
    let normalized_effort = match inputs.reasoning_effort {
        Some(raw) => Some(validate_reasoning_effort(&raw)?),
        None => None,
    };
    let parsed_coord_mode = match inputs.coord_mode {
        Some(raw) => Some(CoordMode::parse(&raw)?),
        None => None,
    };
    match inputs.model {
        Some(m) => {
            if m.trim().is_empty() {
                return Err(format!("`{}` must not be empty", flags.model_flag));
            }
            Ok((
                Some(BuiltinModelSpec {
                    model: m,
                    adapter: inputs.adapter,
                    endpoint: inputs.endpoint,
                    api_key_env: inputs.api_key_env,
                    reasoning_effort: normalized_effort,
                    coord_mode: parsed_coord_mode,
                }),
                None,
            ))
        }
        None => {
            for (present, flag) in [
                (inputs.adapter.is_some(), flags.adapter_flag),
                (inputs.endpoint.is_some(), flags.endpoint_flag),
                (inputs.api_key_env.is_some(), flags.api_key_env_flag),
                (
                    require_model_for_effort && normalized_effort.is_some(),
                    flags.reasoning_effort_flag,
                ),
                (parsed_coord_mode.is_some(), flags.coord_mode_flag),
            ] {
                if present {
                    return Err(format!("`{flag}` requires `{} <MODEL>`", flags.model_flag));
                }
            }
            Ok((None, normalized_effort))
        }
    }
}

struct ResolvedCliModelConfig {
    hook: Option<ModelHookSpec>,
    model: Option<BuiltinModelSpec>,
    reasoning_effort: Option<String>,
}

fn resolve_cli_model_config(
    mut inputs: CliModelInputs,
    flags: &CliModelFlags<'_>,
    require_model_for_effort: bool,
) -> Result<ResolvedCliModelConfig, String> {
    let hook_spec = build_cli_hook_spec(
        inputs.hook.take(),
        std::mem::take(&mut inputs.hook_args),
        flags.hook_flag,
        flags.hook_arg_flag,
    )?;
    let (model_spec, effort_override) =
        build_cli_model_spec(inputs, flags, require_model_for_effort)?;
    if hook_spec.is_some() && model_spec.is_some() {
        return Err(format!(
            "pass either `{}` or `{}`, not both",
            flags.hook_flag, flags.model_flag
        ));
    }
    if hook_spec.is_some() && effort_override.is_some() {
        return Err(format!(
            "`{}` applies only to the built-in `{}`, not `{}`",
            flags.reasoning_effort_flag, flags.model_flag, flags.hook_flag
        ));
    }
    Ok(ResolvedCliModelConfig {
        hook: hook_spec,
        model: model_spec,
        reasoning_effort: effort_override,
    })
}

fn parse_optional_session_json(
    raw: Option<String>,
    flag: &str,
) -> Result<Option<serde_json::Value>, String> {
    match raw {
        Some(text) => case::parse_json_value(&text)
            .map(Some)
            .map_err(|err| format!("could not parse `{flag}`: {err}")),
        None => Ok(None),
    }
}

/// Whether a `da session` subcommand records the CLI `--plugin` paths in new
/// sessions. `da session daemon` starts sessions on behalf of later HTTP
/// callers, so it needs the same activated plugin list as `da session start`.
fn consumes_session_plugins(action: &SessionCommand) -> bool {
    match action {
        SessionCommand::Start(..) => true,
        #[cfg(feature = "live-preview")]
        SessionCommand::Daemon(..) => true,
        _ => false,
    }
}

fn run_session(
    format: OutputFormat,
    registry: &Registry,
    sessions_dir: Option<PathBuf>,
    idle_timeout_ms: Option<u64>,
    daemon: Option<&str>,
    session_plugins: &[String],
    action: SessionCommand,
) -> ExitCode {
    let sessions_dir = sessions_dir.unwrap_or_else(|| PathBuf::from(DEFAULT_SESSIONS_DIR));
    let mut print_raw_yaml = false;

    #[allow(unused_variables)]
    let daemon_target = daemon.map(str::to_string).or_else(|| {
        std::env::var("DA_SESSION_DAEMON")
            .ok()
            .filter(|v| !v.trim().is_empty())
    });

    let request = match action {
        #[cfg(feature = "live-preview")]
        SessionCommand::Daemon(args) => {
            return run_session_daemon(
                format,
                registry,
                sessions_dir,
                idle_timeout_ms.unwrap_or(DEFAULT_IDLE_TIMEOUT_MS),
                args.port,
                session_plugins,
            );
        }
        SessionCommand::Start(args) => {
            let args = *args;
            let parsed_observe = match session::parse_observe_specs(&args.observe, registry) {
                Ok(items) => items,
                Err(message) => return session_usage_error(format, &message),
            };
            let resolved_models = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            SessionRequest::Start {
                sessions_dir,
                idle_timeout_ms: idle_timeout_ms.unwrap_or(DEFAULT_IDLE_TIMEOUT_MS),
                observe: parsed_observe,
                model_hook: resolved_models.hook,
                model: resolved_models.model,
                plugins: session_plugins.to_vec(),
                preview_frames: args.preview_frames,
            }
        }
        SessionCommand::Pause { id, reason } => SessionRequest::Pause {
            sessions_dir,
            id,
            reason,
        },
        SessionCommand::Resume { id } => SessionRequest::Resume { sessions_dir, id },
        #[cfg(feature = "live-preview")]
        SessionCommand::PreviewBridge(args) => {
            return run_preview_bridge(sessions_dir, *args, format);
        }
        SessionCommand::Step(args) => {
            let args = *args;
            let step_input = match resolve_step_input(
                args.action,
                args.use_step,
                args.args,
                args.with,
                args.step,
                args.file,
                args.save,
            ) {
                Ok(input) => input,
                Err(message) => return session_usage_error(format, &message),
            };
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::Step {
                sessions_dir,
                id: args.id,
                base_directory,
                step: step_input,
            }
        }
        SessionCommand::Snapshot(args) => {
            let args = *args;
            SessionRequest::Snapshot {
                sessions_dir,
                id: args.id,
                scope_ref: args.scope_ref,
                max_depth: args.max_depth,
                max_nodes: args.max_nodes,
            }
        }
        SessionCommand::SelectRef(args) => {
            let args = *args;
            let (resolved_models, timeout_ms) = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            if (args.with.is_some() || !args.args.is_empty() || !args.save.is_empty())
                && args.act.is_none()
            {
                return session_usage_error(
                    format,
                    "`--with`, `--arg`, and `--save` on `select-ref` require `--act <STEP>`",
                );
            }
            let act_spec = args.act.map(|action| SelectRefAction {
                action,
                with_raw: args.with,
                args: args.args,
                save: args.save,
            });
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::SelectRef(SelectRefRequest {
                sessions_dir,
                id: args.id,
                base_directory,
                query: args.query,
                scope_ref: args.scope_ref,
                max_depth: args.max_depth,
                max_nodes: args.max_nodes,
                hook_override: resolved_models.hook,
                model_override: resolved_models.model,
                reasoning_effort_override: resolved_models.reasoning_effort,
                timeout_ms,
                act: act_spec,
            })
        }
        SessionCommand::Locate(args) => {
            let args = *args;
            let (resolved_models, timeout_ms) = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            let coord_mode = match args.coord_mode.as_deref().map(CoordMode::parse).transpose() {
                Ok(mode) => mode,
                Err(message) => return session_usage_error(format, &message),
            };
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::Locate(LocateRequest {
                sessions_dir,
                id: args.id,
                base_directory,
                query: args.query,
                hook_override: resolved_models.hook,
                model_override: resolved_models.model,
                reasoning_effort_override: resolved_models.reasoning_effort,
                coord_mode,
                deep_think: args.deep_think,
                som: args.som,
                timeout_ms,
                click: args.click,
            })
        }
        SessionCommand::Judge(args) => {
            let args = *args;
            let (resolved_models, timeout_ms) = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            let parsed_evidence = match parse_optional_session_json(args.evidence, "--evidence") {
                Ok(val) => val,
                Err(message) => return session_usage_error(format, &message),
            };
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::Judge(JudgeRequest {
                sessions_dir,
                id: args.id,
                base_directory,
                rubric: args.rubric,
                evidence: parsed_evidence,
                screenshot: args.screenshot,
                hook_override: resolved_models.hook,
                model_override: resolved_models.model,
                reasoning_effort_override: resolved_models.reasoning_effort,
                timeout_ms,
            })
        }
        SessionCommand::Extract(args) => {
            let args = *args;
            let (resolved_models, timeout_ms) = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            let parsed_schema = match parse_optional_session_json(args.schema, "--schema") {
                Ok(val) => val,
                Err(message) => return session_usage_error(format, &message),
            };
            let parsed_evidence = match parse_optional_session_json(args.evidence, "--evidence") {
                Ok(val) => val,
                Err(message) => return session_usage_error(format, &message),
            };
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::Extract(ExtractRequest {
                sessions_dir,
                id: args.id,
                base_directory,
                query: args.query,
                schema: parsed_schema,
                evidence: parsed_evidence,
                screenshot: args.screenshot,
                save: args.save,
                hook_override: resolved_models.hook,
                model_override: resolved_models.model,
                reasoning_effort_override: resolved_models.reasoning_effort,
                timeout_ms,
            })
        }
        SessionCommand::Act(args) => {
            let args = *args;
            let (resolved_models, timeout_ms) = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            let coord_mode = match args.coord_mode.as_deref().map(CoordMode::parse).transpose() {
                Ok(mode) => mode,
                Err(message) => return session_usage_error(format, &message),
            };
            let parsed_evidence = match parse_optional_session_json(args.evidence, "--evidence") {
                Ok(val) => val,
                Err(message) => return session_usage_error(format, &message),
            };
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            ActRequest {
                sessions_dir,
                id: args.id,
                base_directory,
                goal: args.goal,
                max_steps: args.max_steps,
                evidence: parsed_evidence,
                screenshot: args.screenshot,
                som: args.som,
                coord_mode,
                hook_override: resolved_models.hook,
                model_override: resolved_models.model,
                reasoning_effort_override: resolved_models.reasoning_effort,
                timeout_ms,
            }
            .with_options(ActOptions {
                hybrid: args.hybrid,
                constraints: args.constraints,
                verify_before_done: args.verify_before_done,
                allow_unmasked: args.allow_unmasked,
                roi_zoom: args.roi_zoom,
            })
        }
        SessionCommand::Replay(args) => {
            let args = *args;
            let on_failure = match ReplayOnFailure::parse(&args.on_failure) {
                Ok(mode) => mode,
                Err(message) => return session_usage_error(format, &message),
            };
            let (resolved_models, timeout_ms) = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            let coord_mode = match args.coord_mode.as_deref().map(CoordMode::parse).transpose() {
                Ok(mode) => mode,
                Err(message) => return session_usage_error(format, &message),
            };
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::Replay(ReplayRequest {
                sessions_dir,
                id: args.id,
                base_directory,
                case_path: args.case,
                vars: args.vars,
                vars_files: args.vars_files,
                from_step: args.from_step,
                until_step: args.until_step,
                on_failure,
                heal_max_steps: args.heal_max_steps,
                screenshot: args.screenshot,
                som: args.som,
                coord_mode,
                hook_override: resolved_models.hook,
                model_override: resolved_models.model,
                reasoning_effort_override: resolved_models.reasoning_effort,
                timeout_ms,
            })
        }
        SessionCommand::WaitFor(args) => {
            let args = *args;
            let resolved_models = match args.model.resolve() {
                Ok(models) => models,
                Err(message) => return session_usage_error(format, &message),
            };
            let parsed_evidence = match parse_optional_session_json(args.evidence, "--evidence") {
                Ok(val) => val,
                Err(message) => return session_usage_error(format, &message),
            };
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::WaitFor(WaitForRequest {
                sessions_dir,
                id: args.id,
                base_directory,
                assertion: args.assertion,
                timeout_ms: args.timeout_ms,
                interval_ms: args.interval_ms,
                evidence: parsed_evidence,
                screenshot: args.screenshot,
                hook_override: resolved_models.hook,
                model_override: resolved_models.model,
                reasoning_effort_override: resolved_models.reasoning_effort,
                call_timeout_ms: args.call_timeout_ms,
            })
        }
        SessionCommand::FreezeContext(args) => {
            let args = *args;
            let base_directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            SessionRequest::FreezeContext {
                sessions_dir,
                id: args.id,
                base_directory,
                screenshot: !args.no_screenshot,
            }
        }
        SessionCommand::UnfreezeContext { id } => {
            SessionRequest::UnfreezeContext { sessions_dir, id }
        }
        SessionCommand::Export(args) => {
            let args = *args;
            print_raw_yaml = args.yaml || (format == OutputFormat::Text && args.out.is_none());
            SessionRequest::Export {
                sessions_dir,
                id: args.id,
                options: ExportOptions {
                    case_name: args.name,
                    include_reads: args.include_reads,
                },
                out_path: args.out,
            }
        }
        SessionCommand::Stop { id } => SessionRequest::Stop { sessions_dir, id },
        SessionCommand::List => SessionRequest::List {
            sessions_dir,
            idle_override_ms: idle_timeout_ms,
        },
    };

    let response = match daemon_endpoint(&daemon_target) {
        #[cfg(feature = "live-preview")]
        Some(Ok(endpoint)) => match send_request_to_daemon(&endpoint, request, registry) {
            Ok(response) => response,
            Err(message) => return session_usage_error(format, &message),
        },
        Some(Err(message)) => return session_usage_error(format, &message),
        // Without `live-preview` the daemon endpoint always reports an error above,
        // so this arm is only reached for the standalone (no `--daemon`) path.
        _ => session::handle(request, registry),
    };
    if print_raw_yaml
        && response.exit_code == DaExitCode::Success
        && let Some(yaml) = &response.raw_yaml
    {
        let _ = write_stdout(yaml);
    } else if format == OutputFormat::Text
        && let Some(text) = &response.raw_text
    {
        let _ = write_stdout(text);
    } else if format == OutputFormat::Json {
        let _ = write_stdout(&format!("{}\n", response.payload));
    } else {
        let rendered = serde_json::to_string_pretty(&response.payload)
            .unwrap_or_else(|_| response.payload.to_string());
        let _ = write_stdout(&format!("{rendered}\n"));
    }
    response.exit_code.into()
}

#[cfg(feature = "live-preview")]
fn daemon_endpoint(target: &Option<String>) -> Option<Result<daemon::DaemonEndpoint, String>> {
    target
        .as_deref()
        .map(|raw| daemon::DaemonEndpoint::parse(raw, None))
}

#[cfg(not(feature = "live-preview"))]
fn daemon_endpoint(target: &Option<String>) -> Option<Result<(), String>> {
    target.as_ref().map(|_| {
        Err(
            "this build was compiled without the `live-preview` feature; rebuild with `--features live-preview` to use `--daemon`"
                .to_string(),
        )
    })
}

#[cfg(feature = "live-preview")]
fn send_request_to_daemon(
    endpoint: &daemon::DaemonEndpoint,
    request: SessionRequest,
    registry: &Registry,
) -> Result<session::SessionResponse, String> {
    use serde_json::{Value, json};

    let (method, path, body) = match request {
        SessionRequest::Start {
            idle_timeout_ms,
            observe,
            model_hook,
            model,
            preview_frames,
            ..
        } => (
            "POST",
            "/start",
            json!({
                "idle_timeout_ms": idle_timeout_ms,
                "observe": observe,
                "model_hook": model_hook,
                "model": model,
                "preview_frames": preview_frames,
            }),
        ),
        SessionRequest::Step { id, step, .. } => (
            "POST",
            "/step",
            daemon::step_input_request(&id, step, registry)?,
        ),
        SessionRequest::Snapshot {
            id,
            scope_ref,
            max_depth,
            max_nodes,
            ..
        } => (
            "POST",
            "/snapshot",
            json!({
                "id": id,
                "ref": scope_ref,
                "max_depth": max_depth,
                "max_nodes": max_nodes,
            }),
        ),
        SessionRequest::Pause { id, reason, .. } => {
            ("POST", "/pause", json!({ "id": id, "reason": reason }))
        }
        SessionRequest::Resume { id, .. } => ("POST", "/resume", json!({ "id": id })),
        SessionRequest::Export {
            id,
            options,
            out_path,
            ..
        } => (
            "POST",
            "/export",
            json!({
                "id": id,
                "case_name": options.case_name,
                "include_reads": options.include_reads,
                "out": out_path.map(|path| {
                    let absolute = if path.is_absolute() {
                        path
                    } else {
                        std::env::current_dir()
                            .map(|cwd| cwd.join(&path))
                            .unwrap_or(path)
                    };
                    absolute.to_string_lossy().into_owned()
                }),
            }),
        ),
        SessionRequest::Stop { id, .. } => ("POST", "/stop", json!({ "id": id })),
        SessionRequest::List { .. } => ("GET", "/list", Value::Null),
        _ => {
            return Err(
                "`da session --daemon` supports start, step, snapshot, pause, resume, export, stop, and list; omit `--daemon` for this command"
                    .to_string(),
            );
        }
    };
    let body = if method == "GET" { None } else { Some(&body) };
    let reply = endpoint.request(method, path, body)?;
    let exit_code = match reply.exit_code {
        Some(0) => DaExitCode::Success,
        Some(1) => DaExitCode::TestFailure,
        Some(2) => DaExitCode::Usage,
        Some(3) => DaExitCode::InvalidCase,
        Some(4) => DaExitCode::Environment,
        Some(5) => DaExitCode::Timeout,
        Some(9) => DaExitCode::NotImplemented,
        Some(130) => DaExitCode::Interrupted,
        Some(_) | None if reply.is_success() => DaExitCode::Success,
        Some(_) | None => DaExitCode::Environment,
    };
    let raw_yaml = reply
        .payload
        .get("yaml")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(session::SessionResponse {
        exit_code,
        payload: reply.payload,
        raw_yaml,
        raw_text: None,
    })
}

#[cfg(feature = "live-preview")]
fn run_session_daemon(
    format: OutputFormat,
    registry: &Registry,
    sessions_dir: PathBuf,
    idle_timeout_ms: u64,
    port: u16,
    session_plugins: &[String],
) -> ExitCode {
    use do_anything::session::daemon::{DaemonConfig, SessionDaemon};
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};

    let config = DaemonConfig {
        sessions_dir,
        idle_timeout_ms,
        port,
        plugins: session_plugins.to_vec(),
    };
    if let Err(message) = config.validate() {
        return session_usage_error(format, &message);
    }
    let mut daemon = match SessionDaemon::start(config, registry.clone()) {
        Ok(daemon) => daemon,
        Err(message) => {
            if format == OutputFormat::Json {
                let err =
                    json!({ "ok": false, "error": { "kind": "environment", "message": message } });
                let _ = write_stdout(&format!("{err}\n"));
            } else {
                let _ = write_stderr(&format!("da session daemon: {message}\n"));
            }
            return DaExitCode::Environment.into();
        }
    };
    let announcement = daemon.announcement_json();
    let _ = write_stdout(&format!("{announcement}\n"));

    let stopped = Arc::new(AtomicBool::new(false));
    let ctrlc_flag = Arc::clone(&stopped);
    let _ = ctrlc::set_handler(move || {
        ctrlc_flag.store(true, Ordering::SeqCst);
    });
    let stdin_flag = Arc::clone(&stopped);
    let _ = std::thread::Builder::new()
        .name("da-session-daemon-stdin".to_string())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut buf = [0u8; 64];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        stdin_flag.store(true, Ordering::SeqCst);
                        break;
                    }
                    Ok(_) => {}
                }
            }
        });
    while !stopped.load(Ordering::SeqCst) && !daemon.shutdown_requested() {
        std::thread::sleep(Duration::from_millis(25));
    }
    let report = daemon.shutdown();
    if !report.errors.is_empty() {
        for error in &report.errors {
            let _ = write_stderr(&format!("da session daemon: {error}\n"));
        }
        return DaExitCode::Environment.into();
    }
    DaExitCode::Success.into()
}

fn session_usage_error(format: OutputFormat, message: &str) -> ExitCode {
    if format == OutputFormat::Json {
        let err = serde_json::json!({
            "ok": false,
            "error": { "kind": "usage", "message": message }
        });
        let _ = write_stdout(&format!("{err}\n"));
    } else {
        let _ = write_stderr(&format!("error: {message}\n"));
    }
    DaExitCode::Usage.into()
}

#[cfg(feature = "live-preview")]
fn run_preview_bridge(
    sessions_dir: PathBuf,
    args: SessionPreviewBridgeArgs,
    format: OutputFormat,
) -> ExitCode {
    use do_anything::session::live_preview::{BridgeConfig, LivePreviewBridge};

    let config = BridgeConfig {
        sessions_dir,
        session_id: args.id,
        port: args.port,
        format: args.format,
        quality: args.quality,
        max_width: args.max_width,
        max_height: args.max_height,
    };
    if let Err(message) = config.validate() {
        return session_usage_error(format, &message);
    }
    let mut bridge = match LivePreviewBridge::start(config) {
        Ok(bridge) => bridge,
        Err(message) => {
            if format == OutputFormat::Json {
                let err = serde_json::json!({
                    "ok": false,
                    "error": { "kind": "environment", "message": message }
                });
                let _ = write_stdout(&format!("{err}\n"));
            } else {
                let _ = write_stderr(&format!("error: {message}\n"));
            }
            return DaExitCode::Environment.into();
        }
    };
    let announcement = bridge.announcement_json();
    let _ = write_stdout(&format!("{announcement}\n"));
    // Keep serving until the parent host closes stdin (or the process receives SIGINT/SIGTERM).
    let mut stdin = io::stdin().lock();
    let mut buf = [0u8; 64];
    loop {
        match stdin.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    bridge.shutdown();
    DaExitCode::Success.into()
}

/// Deduplicates explicit `--plugin` paths on this invocation while preserving order.
fn deduplicate_paths(raw: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = raw.to_vec();
    let mut seen = BTreeSet::new();
    paths.retain(|path| seen.insert(path.clone()));
    paths
}

#[cfg(feature = "plugin")]
fn register_plugins(
    registry: &mut Registry,
    paths: &[PathBuf],
) -> Result<Vec<String>, (DaExitCode, String)> {
    do_anything::plugin::register(registry, paths)
        .map_err(|error| (error.exit_code(), error.message().to_string()))
}

#[cfg(not(feature = "plugin"))]
fn register_plugins(
    _registry: &mut Registry,
    paths: &[PathBuf],
) -> Result<Vec<String>, (DaExitCode, String)> {
    if paths.is_empty() {
        Ok(Vec::new())
    } else {
        Err((
            DaExitCode::Usage,
            "this build was compiled without the `plugin` feature; rebuild with `--features plugin`".to_string(),
        ))
    }
}

fn resolve_step_input(
    action: Option<String>,
    use_step: Option<String>,
    args: Vec<(String, String)>,
    with: Option<String>,
    step: Option<String>,
    file: Option<PathBuf>,
    save: Vec<(String, String)>,
) -> Result<StepInput, String> {
    let chosen_action = match (action, use_step) {
        (Some(_), Some(_)) => {
            return Err(
                "pass either positional `<action>` or `--use <step>`, not both".to_string(),
            );
        }
        (Some(a), None) => Some(a),
        (None, Some(u)) => Some(u),
        (None, None) => None,
    };

    let sources = [
        chosen_action.is_some() || !args.is_empty() || with.is_some() || !save.is_empty(),
        step.is_some(),
        file.is_some(),
    ]
    .into_iter()
    .filter(|present| *present)
    .count();

    if sources > 1 {
        return Err(
            "provide one step source: stdin, `--file`, `--step`, or `<action>`/`--use` flags"
                .to_string(),
        );
    }

    if let Some(path) = file {
        if path.as_os_str() == "-" {
            let mut text = String::new();
            io::stdin()
                .read_to_string(&mut text)
                .map_err(|error| format!("could not read step from stdin: {error}"))?;
            if text.trim().is_empty() {
                return Err("stdin was empty; pass a YAML or JSON step".to_string());
            }
            return Ok(StepInput::Text(text));
        }
        let text = std::fs::read_to_string(&path).map_err(|error| {
            format!(
                "could not read step file `{}`: {error}",
                path.to_string_lossy()
            )
        })?;
        return Ok(StepInput::Text(text));
    }

    if let Some(text) = step {
        if text.trim().is_empty() {
            return Err("`--step` must not be empty".to_string());
        }
        return Ok(StepInput::Text(text));
    }

    if let Some(action) = chosen_action {
        return Ok(StepInput::Flags {
            action,
            with_raw: with,
            args,
            save,
        });
    }

    if !args.is_empty() || with.is_some() || !save.is_empty() {
        return Err(
            "`--arg`, `--with`, and `--save` require a step name (`<action>` or `--use`)"
                .to_string(),
        );
    }

    if io::stdin().is_terminal() {
        return Err(
            "no step provided; pipe a YAML/JSON step on stdin, pass `--file`, `--step`, or `<action> --arg key=value`"
                .to_string(),
        );
    }
    let mut text = String::new();
    io::stdin()
        .read_to_string(&mut text)
        .map_err(|error| format!("could not read step from stdin: {error}"))?;
    if text.trim().is_empty() {
        return Err(
            "no step provided on stdin; pipe a YAML/JSON step, pass `--file`, `--step`, or `<action> --arg key=value`"
                .to_string(),
        );
    }
    Ok(StepInput::Text(text))
}

/// Variables that come from outside the case file, in increasing precedence.
#[derive(Debug, Default)]
struct VarSources {
    /// The values of each `--vars-file`, with the file they came from, in
    /// command-line order.
    files: Vec<(PathBuf, Vec<(String, String)>)>,
    /// The values of each `--var`.
    inline: Vec<(String, String)>,
}

impl VarSources {
    /// Reads every `--vars-file` in command-line order.
    ///
    /// The file each value came from is kept so that a problem inside one can
    /// name it; the values are applied in this order, so a later file wins.
    fn load(paths: &[PathBuf], inline: &[(String, String)]) -> Result<Self, String> {
        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            files.push((path.clone(), case::load_vars_file(path)?));
        }
        Ok(Self {
            files,
            inline: inline.to_vec(),
        })
    }
}

/// Reports a problem with the command line without running anything.
fn usage_error(message: &str) -> ExitCode {
    let _ = write_stderr(&format!("error: {message}\n"));
    DaExitCode::Usage.into()
}

/// Refuses a record directory that already holds files.
///
/// Writing a second run into the same names would leave a mix of two runs, and
/// deleting the old contents could destroy evidence the user still needs.
fn check_record_directory(directory: &PathBuf) -> Result<(), String> {
    match std::fs::metadata(directory) {
        Ok(metadata) if !metadata.is_dir() => Err(format!(
            "`{}` is not a directory; choose an empty directory for `--record`",
            do_anything::core::paths::display(directory)
        )),
        Ok(_) => {
            let mut entries = std::fs::read_dir(directory).map_err(|error| {
                format!(
                    "could not read `{}`: {error}",
                    do_anything::core::paths::display(directory)
                )
            })?;
            if entries.next().is_some() {
                return Err(format!(
                    "`{}` is not empty; choose an empty directory for `--record` or remove its contents first",
                    do_anything::core::paths::display(directory)
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "could not check `{}`: {error}",
            do_anything::core::paths::display(directory)
        )),
    }
}

/// Where `da run` / `da lint` loads cases and variable overrides from.
enum CaseSource {
    /// Zero-config positional case files or directories.
    Direct {
        paths: Vec<PathBuf>,
        sources: VarSources,
    },
    /// Multi-project workspace loaded from `da.yaml`.
    Workspace {
        config: Box<WorkspaceConfig>,
        selected_projects: Vec<String>,
        cli_vars_files: Vec<PathBuf>,
        cli_inline_vars: Vec<(String, String)>,
    },
}

#[derive(Debug, Clone)]
struct DataInputOptions {
    path: PathBuf,
    secret_policy: SecretColumnPolicy,
    row_key: Option<String>,
}

#[derive(Debug, Clone)]
struct DataBatchOptions {
    input: DataInputOptions,
    checkpoint: Option<PathBuf>,
    resume: bool,
    export_vars: Vec<String>,
}

#[derive(Clone, Copy)]
struct LoadedBatchData<'a> {
    dataset: &'a DataSet,
    identities: &'a [PreparedRowIdentity],
}

fn parse_data_input_args(args: &DataInputArgs) -> Result<Option<DataInputOptions>, String> {
    let Some(path) = &args.data else {
        if !args.secret_cols.is_empty() {
            return Err("`--secret-cols` requires `--data <FILE>`".to_string());
        }
        if args.no_auto_secret_cols {
            return Err("`--no-auto-secret-cols` requires `--data <FILE>`".to_string());
        }
        if args.row_key.is_some() {
            return Err("`--row-key` requires `--data <FILE>`".to_string());
        }
        return Ok(None);
    };
    let row_key = match &args.row_key {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("`--row-key` column name must not be empty".to_string());
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    let secret_policy = SecretColumnPolicy::new(!args.no_auto_secret_cols, &args.secret_cols)?;
    Ok(Some(DataInputOptions {
        path: path.clone(),
        secret_policy,
        row_key,
    }))
}

fn normalize_export_vars(raw: &[String]) -> Result<Vec<String>, String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return Err("`--export-vars` contains an empty variable name".to_string());
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    Ok(out)
}

fn parse_run_data_options(
    data_input: &DataInputArgs,
    checkpoint: Option<PathBuf>,
    resume: bool,
    export_vars: &[String],
    repeat: usize,
) -> Result<Option<DataBatchOptions>, String> {
    if resume && checkpoint.is_none() {
        return Err("`--resume` requires `--checkpoint <FILE>`".to_string());
    }
    if !export_vars.is_empty() && checkpoint.is_none() {
        return Err("`--export-vars` requires `--checkpoint <FILE>`".to_string());
    }
    if checkpoint.is_some() && data_input.data.is_none() {
        return Err("`--checkpoint` requires `--data <FILE>`".to_string());
    }
    if checkpoint.is_some() && repeat > 1 {
        return Err("`--checkpoint` cannot be combined with `--repeat > 1`".to_string());
    }
    let export_vars = normalize_export_vars(export_vars)?;
    let Some(input) = parse_data_input_args(data_input)? else {
        return Ok(None);
    };
    Ok(Some(DataBatchOptions {
        input,
        checkpoint,
        resume,
        export_vars,
    }))
}

fn load_batch_data(
    input: &DataInputOptions,
    secrets: &mut Secrets,
) -> Result<(DataSet, Vec<PreparedRowIdentity>), CaseError> {
    let dataset = data::load_dataset(&input.path)
        .map_err(|message| CaseError::invalid(input.path.clone(), message))?;
    // Register secret columns before validating row keys or preflighting cases
    // so PII cannot leak into any error, report, bundle, or model prompt.
    input
        .secret_policy
        .register_dataset_secrets(&dataset, secrets);
    let identities = data::prepare_row_identities(
        &dataset,
        input.row_key.as_deref(),
        &input.secret_policy,
        secrets,
    )?;
    Ok((dataset, identities))
}

fn apply_checkpoint_resume(
    scopes: Vec<runner::ProjectScope>,
    ledger: &CheckpointLedger,
) -> (Vec<runner::ProjectScope>, usize) {
    let mut skipped_resumed = 0usize;
    let mut remaining_projects = Vec::with_capacity(scopes.len());
    for mut project in scopes {
        let mut remaining_files = Vec::with_capacity(project.files.len());
        for mut file in project.files {
            let mut remaining_cases = Vec::with_capacity(file.cases.len());
            for loaded in file.cases {
                if loaded
                    .data_row
                    .as_ref()
                    .is_some_and(|meta| ledger.is_passed(meta))
                {
                    skipped_resumed += 1;
                } else {
                    remaining_cases.push(loaded);
                }
            }
            if !remaining_cases.is_empty() {
                file.cases = remaining_cases;
                remaining_files.push(file);
            }
        }
        if !remaining_files.is_empty() {
            project.files = remaining_files;
            remaining_projects.push(project);
        }
    }
    (remaining_projects, skipped_resumed)
}

fn collect_profile_from_step(
    step: &case::Step,
    vars: &BTreeMap<String, String>,
    secrets: &Secrets,
    out: &mut BTreeSet<String>,
) {
    if step.action != "browser.open" {
        return;
    }
    let Some(raw) = step.args.get("profile").and_then(|value| value.as_str()) else {
        return;
    };
    let mut temp_secrets = secrets.clone();
    let resolved = case::interpolate(
        &serde_json::Value::String(raw.to_string()),
        vars,
        &mut temp_secrets,
    )
    .ok()
    .and_then(|value| value.as_str().map(str::to_string))
    .unwrap_or_else(|| raw.to_string());
    let trimmed = resolved.trim();
    if !trimmed.is_empty() {
        out.insert(trimmed.to_string());
    }
}

fn warn_parallel_browser_profiles(scopes: &[runner::ProjectScope], jobs: usize, secrets: &Secrets) {
    if jobs <= 1 {
        return;
    }
    let total_cases = count_scope_cases(scopes);
    if total_cases == 0 {
        return;
    }
    let mut profile_case_counts: BTreeMap<String, usize> = BTreeMap::new();
    for project in scopes {
        for file in &project.files {
            for loaded in &file.cases {
                let mut case_profiles = BTreeSet::new();
                for step in project
                    .hooks
                    .before_each
                    .iter()
                    .chain(&file.hooks.before_each)
                    .chain(&loaded.case.steps)
                    .chain(&loaded.case.finally)
                    .chain(&file.hooks.after_each)
                    .chain(&project.hooks.after_each)
                {
                    collect_profile_from_step(step, &loaded.case.vars, secrets, &mut case_profiles);
                }
                for profile in case_profiles {
                    *profile_case_counts.entry(profile).or_insert(0) += 1;
                }
            }
        }
    }
    for (profile, count) in profile_case_counts {
        let safe_profile = secrets.redact(&profile);
        if count >= 2 {
            let _ = write_stderr(&format!(
                "warning: `--jobs {jobs}` shares `browser.open` profile `{safe_profile}` across {count} cases; named browser profiles hold an exclusive lock and cannot run concurrently (use `--jobs 1` or distinct per-row profiles)\n"
            ));
        } else if total_cases == 1 {
            let _ = write_stderr(&format!(
                "warning: `--jobs {jobs}` combined with `browser.open` profile `{safe_profile}`; named browser profiles hold an exclusive lock and cannot run concurrently across parallel workers (use `--jobs 1`)\n"
            ));
        }
    }
}

/// Everything one `da run` asked for, as the command line stated it.
struct RunOptions {
    source: CaseSource,
    filters: Filters,
    bundle_dir: Option<PathBuf>,
    no_bundle: bool,
    record: Option<PathBuf>,
    trace_steps: bool,
    jobs: usize,
    bail: bool,
    retries: usize,
    repeat: usize,
    repeat_failures: Option<usize>,
    summary_md: Option<PathBuf>,
    report_link: Option<String>,
    on_failure: RunOnFailure,
    ai_config: Option<RunAiConfig>,
    data_batch: Option<DataBatchOptions>,
}

/// Registers a cross-platform `Ctrl+C`/`SIGTERM` handler that triggers
/// cooperative cancellation on the first signal (letting `finally` blocks and
/// reverse session teardown run) and forces immediate exit `130` on the second.
fn install_interrupt_handler() -> runner::CancelToken {
    let cancel = runner::CancelToken::new();
    let signal_cancel = cancel.clone();
    let hits = Arc::new(AtomicUsize::new(0));
    let _ = ctrlc::set_handler(move || {
        let count = hits.fetch_add(1, Ordering::SeqCst);
        if count == 0 {
            signal_cancel.cancel();
            let _ = write_stderr(
                "da: interrupted, cleaning up open sessions (press Ctrl+C again to exit immediately)...\n",
            );
        } else {
            let _ = write_stderr("da: second interrupt received, exiting immediately.\n");
            std::process::exit(DaExitCode::Interrupted as i32);
        }
    });
    cancel
}

fn run(format: OutputFormat, registry: &Registry, options: RunOptions) -> ExitCode {
    let cancel = install_interrupt_handler();
    if options.repeat <= 1 && options.repeat_failures.is_none() {
        let mut secrets = Secrets::new();
        let mut outcome = match prepare_run_cases(registry, &options, &mut secrets) {
            PrepareOutcome::Ready(prepared) => {
                execute_prepared(&prepared, &options, &mut secrets, &cancel)
            }
            PrepareOutcome::DisallowedAi { file, action } => {
                return session_usage_error(
                    format,
                    &format!(
                        "`{}` uses `{action}`, which requires `--allow-ai` with `--model` or `--model-hook` (default `da run` is strictly 0-token)",
                        do_anything::core::paths::display(&file)
                    ),
                );
            }
            PrepareOutcome::Rejected(errors) => RunOutcome::Rejected { errors },
            PrepareOutcome::NoMatch(message) => RunOutcome::NoMatch { message },
        };
        // The run-level manifest is the last file of a recorded run: every case
        // bundle is already complete when it is written.
        let mut attestation = None;
        if let RunOutcome::Completed(report) = &mut outcome {
            let built = run_attestation(report, &options);
            if let Some(record_dir) = &options.record
                && let Err(message) = bundle::write_manifest(record_dir, &built.manifest, &secrets)
            {
                report.bundle_errors.push(message);
            }
            attestation = Some(built.cases_digest);
        }
        if let Some(summary_path) = &options.summary_md {
            let link = options
                .report_link
                .as_deref()
                .or_else(|| options.record.as_ref().map(|_| "report.html"));
            let md = output::render_run_summary_markdown(&outcome, &secrets, link);
            if let Err(message) = write_markdown_summary(summary_path, &md) {
                match &mut outcome {
                    RunOutcome::Completed(report) => report.bundle_errors.push(message),
                    _ => {
                        let _ = write_stderr(&format!("error: {message}\n"));
                    }
                }
            }
        }
        let mut rendered = output::render(&outcome, format.into(), &secrets);
        if let Some(digest) = &attestation
            && format == OutputFormat::Json
        {
            rendered.stdout = output::with_run_attestation(
                &rendered.stdout,
                options.ai_config.is_some(),
                digest,
                &secrets,
            );
        }
        // A write error must not replace the run's exit code. The common case is a
        // reader that exits early, such as `head` or `jq`; there is usually nowhere
        // left to report the failure either.
        let _ = write_stdout(&rendered.stdout);
        let _ = write_stderr(&rendered.stderr);
        return outcome.exit_code().into();
    }

    let mut secrets = Secrets::new();
    let requested_attempts = options.repeat_failures.unwrap_or(options.repeat);
    let mut outcome = match prepare_run_cases(registry, &options, &mut secrets) {
        PrepareOutcome::Ready(prepared) => match options.repeat_failures {
            Some(attempts) => execute_repeat_failures_prepared(
                &prepared,
                &options,
                attempts,
                &mut secrets,
                &cancel,
            ),
            None => execute_repeat_prepared(&prepared, &options, &mut secrets, &cancel),
        },
        PrepareOutcome::DisallowedAi { file, action } => {
            return session_usage_error(
                format,
                &format!(
                    "`{}` uses `{action}`, which requires `--allow-ai` with `--model` or `--model-hook` (default `da run` is strictly 0-token)",
                    do_anything::core::paths::display(&file)
                ),
            );
        }
        PrepareOutcome::Rejected(errors) => RepeatOutcome::Rejected {
            repeat_count: requested_attempts,
            errors,
        },
        PrepareOutcome::NoMatch(message) => RepeatOutcome::NoMatch {
            repeat_count: requested_attempts,
            message,
        },
    };
    if let Some(summary_path) = &options.summary_md {
        let md = output::render_repeat_summary_markdown(&outcome, &secrets);
        if let Err(message) = write_markdown_summary(summary_path, &md) {
            match &mut outcome {
                RepeatOutcome::Completed(report) => report.bundle_errors.push(message),
                _ => {
                    let _ = write_stderr(&format!("error: {message}\n"));
                }
            }
        }
    }
    if let (Some(record_dir), RepeatOutcome::Completed(_)) = (&options.record, &outcome) {
        let summary_value = output::repeat_json(&outcome, &secrets);
        if let Err(message) = write_repeat_summary(record_dir, &summary_value)
            && let RepeatOutcome::Completed(report) = &mut outcome
        {
            report.bundle_errors.push(message);
        }
    }
    let rendered = output::render_repeat(&outcome, format.into(), &secrets);
    let _ = write_stdout(&rendered.stdout);
    let _ = write_stderr(&rendered.stderr);
    outcome.exit_code().into()
}

fn write_repeat_summary(
    record_dir: &std::path::Path,
    value: &serde_json::Value,
) -> Result<(), String> {
    std::fs::create_dir_all(record_dir).map_err(|error| {
        format!(
            "could not create `{}`: {error}",
            do_anything::core::paths::display(record_dir)
        )
    })?;
    let summary_path = record_dir.join("repeat-summary.json");
    let text = serde_json::to_string_pretty(value).map_err(|error| {
        format!(
            "could not serialize `{}`: {error}",
            do_anything::core::paths::display(&summary_path)
        )
    })?;
    std::fs::write(&summary_path, format!("{text}\n")).map_err(|error| {
        format!(
            "could not write `{}`: {error}",
            do_anything::core::paths::display(&summary_path)
        )
    })
}

/// Prepared scopes ready for execution after loading, 0-token gating, active AI
/// registry wiring, whole-workspace static preflight, per-project filters, and
/// optional `--resume` checkpoint filtering.
struct PreparedRun {
    selected_scopes: Vec<runner::ProjectScope>,
    filtered: usize,
    skipped_resumed: usize,
    active_registry: Registry,
    ai_runtime: Option<Arc<RunAiRuntime>>,
}

enum PrepareOutcome {
    Ready(PreparedRun),
    DisallowedAi { file: PathBuf, action: String },
    Rejected(Vec<CaseError>),
    NoMatch(String),
}

fn prepare_run_registry(
    base: &Registry,
    scopes: &[runner::ProjectScope],
    options: &RunOptions,
    secrets: &mut Secrets,
) -> (Registry, Option<Arc<RunAiRuntime>>) {
    let Some(ai_config) = options.ai_config.clone() else {
        return (base.clone(), None);
    };
    let runtime = Arc::new(RunAiRuntime::new(ai_config, secrets.clone()));
    let mut active = base.clone();
    let _ = run_ai::register_active_steps(&mut active, Arc::clone(&runtime));
    // Run preflight early so any `${env:...}` references inside hook or step
    // arguments are recorded into `secrets` and mirrored into `runtime` before
    // the first model call executes.
    let _ = runner::preflight_scopes(scopes, &active, secrets);
    runtime.merge_secrets(secrets);
    (active, Some(runtime))
}

fn filter_project_scope(
    scope: &runner::ProjectScope,
    filters: &Filters,
) -> Option<runner::ProjectScope> {
    let mut files = Vec::new();
    for file in &scope.files {
        let cases: Vec<LoadedCase> = file
            .cases
            .iter()
            .filter(|loaded| filters.matches(&loaded.case))
            .cloned()
            .collect();
        if !cases.is_empty() {
            files.push(runner::FileScope {
                path: file.path.clone(),
                source_yaml: file.source_yaml.clone(),
                vars: file.vars.clone(),
                hooks: file.hooks.clone(),
                cases,
            });
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(runner::ProjectScope {
        name: scope.name.clone(),
        source_file: scope.source_file.clone(),
        base_dir: scope.base_dir.clone(),
        vars: scope.vars.clone(),
        hooks: scope.hooks.clone(),
        files,
    })
}

fn count_scope_cases(scopes: &[runner::ProjectScope]) -> usize {
    scopes
        .iter()
        .flat_map(|project| project.files.iter())
        .map(|file| file.cases.len())
        .sum()
}

fn prepare_run_cases(
    registry: &Registry,
    options: &RunOptions,
    secrets: &mut Secrets,
) -> PrepareOutcome {
    let loaded_batch = if let Some(batch) = &options.data_batch {
        match load_batch_data(&batch.input, secrets) {
            Ok(pair) => Some(pair),
            Err(error) => return PrepareOutcome::Rejected(vec![error]),
        }
    } else {
        None
    };
    let batch_ref = loaded_batch
        .as_ref()
        .map(|(dataset, identities)| LoadedBatchData {
            dataset,
            identities,
        });

    let (selected_scopes, filtered, active_registry, ai_runtime) = match &options.source {
        CaseSource::Direct { paths, sources } => {
            let LoadedCases {
                mut scopes, errors, ..
            } = load_cases(paths, sources, batch_ref, secrets);
            if !errors.is_empty() {
                return PrepareOutcome::Rejected(errors);
            }
            if options.ai_config.is_none()
                && let Some((file, action)) = run_ai::find_disallowed_ai_step_in_scopes(&scopes)
            {
                return PrepareOutcome::DisallowedAi { file, action };
            }
            let (active_registry, ai_runtime) =
                prepare_run_registry(registry, &scopes, options, secrets);
            let preflight_errors = runner::preflight_scopes(&scopes, &active_registry, secrets);
            if !preflight_errors.is_empty() {
                return PrepareOutcome::Rejected(preflight_errors);
            }
            data::sanitize_row_identities_for_secrets(&mut scopes, secrets);
            let total_cases = count_scope_cases(&scopes);
            let selected_scopes: Vec<runner::ProjectScope> = scopes
                .iter()
                .filter_map(|scope| filter_project_scope(scope, &options.filters))
                .collect();
            let selected_count = count_scope_cases(&selected_scopes);
            if selected_count == 0 {
                if options.filters.is_empty() {
                    // A run that selects nothing must never look like a pass:
                    // an empty selection is a configuration problem, not a
                    // green run.
                    return PrepareOutcome::NoMatch(
                        "no case was selected: the given paths declare no runnable case; pass a case file or a directory that contains one"
                            .to_string(),
                    );
                }
                let all_cases: Vec<LoadedCase> = scopes
                    .iter()
                    .flat_map(|project| project.files.iter())
                    .flat_map(|file| file.cases.iter().cloned())
                    .collect();
                let uncovered_count = all_cases
                    .iter()
                    .filter(|loaded| filter::is_uncovered(&loaded.case))
                    .count();
                return PrepareOutcome::NoMatch(filter::no_match_message_with_uncovered(
                    &options.filters,
                    &filter::Available::of(&all_cases),
                    uncovered_count,
                ));
            }
            let filtered = total_cases.saturating_sub(selected_count);
            (selected_scopes, filtered, active_registry, ai_runtime)
        }
        CaseSource::Workspace {
            config,
            selected_projects,
            cli_vars_files,
            cli_inline_vars,
        } => {
            let LoadedWorkspaceCases {
                mut projects,
                errors,
                ..
            } = load_workspace_cases(
                config,
                selected_projects,
                cli_vars_files,
                cli_inline_vars,
                &options.filters,
                batch_ref,
                secrets,
            );
            if !errors.is_empty() {
                return PrepareOutcome::Rejected(errors);
            }
            let all_scopes: Vec<runner::ProjectScope> =
                projects.iter().map(|entry| entry.scope.clone()).collect();
            if options.ai_config.is_none()
                && let Some((file, action)) = run_ai::find_disallowed_ai_step_in_scopes(&all_scopes)
            {
                return PrepareOutcome::DisallowedAi { file, action };
            }
            let (active_registry, ai_runtime) =
                prepare_run_registry(registry, &all_scopes, options, secrets);
            let preflight_errors = runner::preflight_scopes(&all_scopes, &active_registry, secrets);
            if !preflight_errors.is_empty() {
                return PrepareOutcome::Rejected(preflight_errors);
            }
            for entry in &mut projects {
                data::sanitize_row_identities_for_secrets(
                    std::slice::from_mut(&mut entry.scope),
                    secrets,
                );
            }
            let total_cases: usize = projects
                .iter()
                .map(|entry| count_scope_cases(std::slice::from_ref(&entry.scope)))
                .sum();
            let selected_scopes: Vec<runner::ProjectScope> = projects
                .iter()
                .filter_map(|entry| filter_project_scope(&entry.scope, &entry.filters))
                .collect();
            let selected_count = count_scope_cases(&selected_scopes);
            if selected_count == 0 {
                let all_cases: Vec<LoadedCase> = projects
                    .iter()
                    .flat_map(|entry| entry.scope.files.iter())
                    .flat_map(|file| file.cases.iter().cloned())
                    .collect();
                let effective = projects
                    .first()
                    .map(|e| &e.filters)
                    .unwrap_or(&options.filters);
                let uncovered_count = all_cases
                    .iter()
                    .filter(|loaded| filter::is_uncovered(&loaded.case))
                    .count();
                return PrepareOutcome::NoMatch(filter::no_match_message_with_uncovered(
                    effective,
                    &filter::Available::of(&all_cases),
                    uncovered_count,
                ));
            }
            let filtered = total_cases.saturating_sub(selected_count);
            (selected_scopes, filtered, active_registry, ai_runtime)
        }
    };

    let (selected_scopes, skipped_resumed) = if let Some(batch) = &options.data_batch
        && batch.resume
        && let Some(ckpt_path) = &batch.checkpoint
    {
        let ledger = match CheckpointLedger::load(ckpt_path) {
            Ok(ledger) => ledger,
            Err(message) => {
                return PrepareOutcome::Rejected(vec![CaseError::invalid(
                    ckpt_path.clone(),
                    message,
                )]);
            }
        };
        apply_checkpoint_resume(selected_scopes, &ledger)
    } else {
        (selected_scopes, 0)
    };

    PrepareOutcome::Ready(PreparedRun {
        selected_scopes,
        filtered,
        skipped_resumed,
        active_registry,
        ai_runtime,
    })
}

fn execute_repeat_prepared(
    prepared: &PreparedRun,
    options: &RunOptions,
    secrets: &mut Secrets,
    cancel: &runner::CancelToken,
) -> RepeatOutcome {
    let failure_handler: Option<Arc<dyn runner::FailureHandler>> =
        if options.on_failure == RunOnFailure::AiHeal {
            prepared
                .ai_runtime
                .as_ref()
                .map(|rt| Arc::clone(rt) as Arc<dyn runner::FailureHandler>)
        } else {
            None
        };

    warn_parallel_browser_profiles(&prepared.selected_scopes, options.jobs, secrets);

    let started = Instant::now();
    let mut attempt_reports = Vec::with_capacity(options.repeat);

    for attempt in 1..=options.repeat {
        if cancel.is_cancelled() {
            break;
        }
        let mut bundles = if options.no_bundle {
            None
        } else {
            Some(FailureBundles::new(
                options
                    .bundle_dir
                    .clone()
                    .unwrap_or_else(|| PathBuf::from(bundle::DEFAULT_DIRECTORY)),
            ))
        };
        let attempt_record_dir = options
            .record
            .as_ref()
            .map(|root| root.join(format!("attempt-{attempt}")));
        let mut record = attempt_record_dir.clone().map(FailureBundles::record);

        let bus = EventBus::new();
        let outcome = runner::run_scoped(
            &prepared.selected_scopes,
            &prepared.active_registry,
            &bus,
            runner::RecordWriters {
                failures: bundles.as_mut(),
                record: record.as_mut(),
                trace_steps: options.trace_steps,
            },
            secrets,
            &runner::RunConfig {
                jobs: options.jobs,
                bail: options.bail,
                retries: 0,
                cancel: Some(cancel.clone()),
                failure_handler: failure_handler.clone(),
                completion_sink: None,
            },
        );

        match outcome {
            RunOutcome::Rejected { errors } => {
                return RepeatOutcome::Rejected {
                    repeat_count: options.repeat,
                    errors,
                };
            }
            RunOutcome::NoMatch { message } => {
                return RepeatOutcome::NoMatch {
                    repeat_count: options.repeat,
                    message,
                };
            }
            RunOutcome::Completed(mut report) => {
                report.filtered += prepared.filtered;
                let was_interrupted = report.interrupted;
                if let Some(rt) = &prepared.ai_runtime {
                    let usage = rt.usage_totals();
                    if usage.calls > 0 {
                        report.usage = Some(usage);
                    }
                }
                if let Some(dir) = &attempt_record_dir {
                    let _ = std::fs::create_dir_all(dir);
                    let built = run_attestation(&report, options);
                    if let Err(message) = bundle::write_manifest(dir, &built.manifest, secrets) {
                        report.bundle_errors.push(message);
                    }
                }
                attempt_reports.push(report);
                if was_interrupted || cancel.is_cancelled() {
                    break;
                }
            }
        }
    }

    let mut report = RepeatReport::from_attempts(
        options.repeat,
        attempt_reports,
        started.elapsed(),
        Vec::new(),
    );
    if cancel.is_cancelled() {
        report.interrupted = true;
    }
    RepeatOutcome::Completed(report)
}

/// Whether a case that did not pass on the first pass may be re-run for
/// classification. Invalid input is a case defect, not a flake: re-running it
/// would only repeat the same rejection.
fn is_retry_eligible(case: &CaseReport) -> bool {
    use do_anything::core::report::{CaseStatus, ProblemKind};

    if case.status == CaseStatus::Passed {
        return false;
    }
    let invalid_input = case
        .error
        .as_ref()
        .is_some_and(|problem| problem.kind == ProblemKind::InvalidInput)
        || case.steps.iter().any(|step| {
            step.error
                .as_ref()
                .is_some_and(|problem| problem.kind == ProblemKind::InvalidInput)
        });
    !invalid_input
}

/// Narrows prepared scopes to the cases identified by `(file, name)`, keeping
/// discovery order and dropping files and projects that keep no case.
fn narrow_scopes_to_cases(
    scopes: &[runner::ProjectScope],
    targets: &[(PathBuf, String)],
) -> Vec<runner::ProjectScope> {
    let mut remaining = targets.to_vec();
    let mut narrowed = Vec::new();
    for scope in scopes {
        let mut files = Vec::new();
        for file in &scope.files {
            let cases: Vec<LoadedCase> = file
                .cases
                .iter()
                .filter(|loaded| {
                    let key = (loaded.path.clone(), loaded.case.name.clone());
                    match remaining.iter().position(|candidate| *candidate == key) {
                        Some(position) => {
                            remaining.remove(position);
                            true
                        }
                        None => false,
                    }
                })
                .cloned()
                .collect();
            if !cases.is_empty() {
                files.push(runner::FileScope {
                    path: file.path.clone(),
                    source_yaml: file.source_yaml.clone(),
                    vars: file.vars.clone(),
                    hooks: file.hooks.clone(),
                    cases,
                });
            }
        }
        if !files.is_empty() {
            narrowed.push(runner::ProjectScope {
                name: scope.name.clone(),
                source_file: scope.source_file.clone(),
                base_dir: scope.base_dir.clone(),
                vars: scope.vars.clone(),
                hooks: scope.hooks.clone(),
                files,
            });
        }
    }
    narrowed
}

/// Runs every selected case once, then re-runs only the cases that failed or
/// errored on that first pass until each has `attempts` total attempts.
///
/// A green first pass costs exactly one execution per case; every extra
/// attempt runs a fresh, fully torn-down scope narrowed to the failing cases.
fn execute_repeat_failures_prepared(
    prepared: &PreparedRun,
    options: &RunOptions,
    attempts: usize,
    secrets: &mut Secrets,
    cancel: &runner::CancelToken,
) -> RepeatOutcome {
    let failure_handler: Option<Arc<dyn runner::FailureHandler>> =
        if options.on_failure == RunOnFailure::AiHeal {
            prepared
                .ai_runtime
                .as_ref()
                .map(|rt| Arc::clone(rt) as Arc<dyn runner::FailureHandler>)
        } else {
            None
        };

    warn_parallel_browser_profiles(&prepared.selected_scopes, options.jobs, secrets);

    let started = Instant::now();
    let run_attempt =
        |scopes: &[runner::ProjectScope], attempt: usize, secrets: &mut Secrets| -> RunOutcome {
            let mut bundles = if options.no_bundle {
                None
            } else {
                Some(FailureBundles::new(
                    options
                        .bundle_dir
                        .clone()
                        .unwrap_or_else(|| PathBuf::from(bundle::DEFAULT_DIRECTORY)),
                ))
            };
            let attempt_record_dir = options
                .record
                .as_ref()
                .map(|root| root.join(format!("attempt-{attempt}")));
            let mut record = attempt_record_dir.clone().map(FailureBundles::record);
            let bus = EventBus::new();
            let outcome = runner::run_scoped(
                scopes,
                &prepared.active_registry,
                &bus,
                runner::RecordWriters {
                    failures: bundles.as_mut(),
                    record: record.as_mut(),
                    trace_steps: options.trace_steps,
                },
                secrets,
                &runner::RunConfig {
                    jobs: options.jobs,
                    bail: options.bail,
                    retries: 0,
                    cancel: Some(cancel.clone()),
                    failure_handler: failure_handler.clone(),
                    completion_sink: None,
                },
            );
            if let (Some(dir), RunOutcome::Completed(report)) = (&attempt_record_dir, &outcome)
                && report.cases.is_empty()
            {
                let _ = std::fs::create_dir_all(dir);
            }
            outcome
        };

    let first = match run_attempt(&prepared.selected_scopes, 1, secrets) {
        RunOutcome::Rejected { errors } => {
            return RepeatOutcome::Rejected {
                repeat_count: attempts,
                errors,
            };
        }
        RunOutcome::NoMatch { message } => {
            return RepeatOutcome::NoMatch {
                repeat_count: attempts,
                message,
            };
        }
        RunOutcome::Completed(mut report) => {
            report.filtered += prepared.filtered;
            report
        }
    };

    let targets: Vec<(PathBuf, String)> = first
        .cases
        .iter()
        .filter(|case| is_retry_eligible(case))
        .map(|case| (case.file.clone(), case.name.clone()))
        .collect();

    let mut retry_reports = Vec::new();
    if !targets.is_empty() && !first.interrupted && !cancel.is_cancelled() {
        let narrowed = narrow_scopes_to_cases(&prepared.selected_scopes, &targets);
        for attempt in 2..=attempts {
            if cancel.is_cancelled() {
                break;
            }
            match run_attempt(&narrowed, attempt, secrets) {
                RunOutcome::Completed(report) => {
                    let was_interrupted = report.interrupted;
                    retry_reports.push(report);
                    if was_interrupted || cancel.is_cancelled() {
                        break;
                    }
                }
                RunOutcome::Rejected { errors } => {
                    return RepeatOutcome::Rejected {
                        repeat_count: attempts,
                        errors,
                    };
                }
                RunOutcome::NoMatch { message } => {
                    return RepeatOutcome::NoMatch {
                        repeat_count: attempts,
                        message,
                    };
                }
            }
        }
    }

    let mut report = RepeatReport::from_failure_only_attempts(
        attempts,
        first,
        retry_reports,
        started.elapsed(),
        Vec::new(),
    );
    if cancel.is_cancelled() {
        report.interrupted = true;
    }
    RepeatOutcome::Completed(report)
}

fn compare(
    format: OutputFormat,
    baseline_dir: &std::path::Path,
    candidate_dir: &std::path::Path,
    partial: bool,
) -> ExitCode {
    let options = run_compare::CompareOptions { partial };
    match run_compare::compare_with_options(baseline_dir, candidate_dir, options) {
        Ok(report) => {
            let rendered = output::render_compare(&report, format.into());
            let _ = write_stdout(&rendered.stdout);
            let _ = write_stderr(&rendered.stderr);
            if report.is_ok() {
                DaExitCode::Success.into()
            } else {
                DaExitCode::TestFailure.into()
            }
        }
        Err(error) => {
            let rendered =
                output::render_compare_error(error.kind(), error.message(), format.into());
            let _ = write_stdout(&rendered.stdout);
            let _ = write_stderr(&rendered.stderr);
            error.exit_code().into()
        }
    }
}

fn write_markdown_summary(path: &std::path::Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "could not create summary directory `{}`: {error}",
                do_anything::core::paths::display(parent)
            )
        })?;
    }
    std::fs::write(path, content.as_bytes()).map_err(|error| {
        format!(
            "could not write summary `{}`: {error}",
            do_anything::core::paths::display(path)
        )
    })
}

/// Renders one recorded directory and reports where it was written.
fn report(
    format: OutputFormat,
    directory: &std::path::Path,
    output_file: Option<PathBuf>,
    shareable: bool,
    summary_md: Option<PathBuf>,
    report_link: Option<String>,
) -> ExitCode {
    let report = match html_report::build(directory, shareable) {
        Ok(report) => report,
        Err(error) => {
            let _ = write_stderr(&format!("error: {}\n", error.message()));
            return error.exit_code().into();
        }
    };
    let path = output_file.unwrap_or_else(|| directory.join("report.html"));
    if let Err(error) = report.write(&path) {
        let _ = write_stderr(&format!("error: {}\n", error.message()));
        return error.exit_code().into();
    }
    if let Some(summary_path) = summary_md {
        let default_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("report.html");
        let link = report_link.as_deref().unwrap_or(default_name);
        let md = report.summary_markdown(Some(link));
        if let Err(message) = write_markdown_summary(&summary_path, &md) {
            let _ = write_stderr(&format!("error: {message}\n"));
            return DaExitCode::Environment.into();
        }
    }
    let rendered = output::render_report(report.summary(), &path, format.into());
    let _ = write_stdout(&rendered.stdout);
    let _ = write_stderr(&rendered.stderr);
    DaExitCode::Success.into()
}

fn execute_prepared(
    prepared: &PreparedRun,
    options: &RunOptions,
    secrets: &mut Secrets,
    cancel: &runner::CancelToken,
) -> RunOutcome {
    warn_parallel_browser_profiles(&prepared.selected_scopes, options.jobs, secrets);

    if prepared.selected_scopes.is_empty() && prepared.skipped_resumed > 0 {
        return RunOutcome::Completed(RunReport {
            cases: Vec::new(),
            hooks: Vec::new(),
            filtered: prepared.filtered,
            duration: Duration::ZERO,
            bundle_errors: Vec::new(),
            interrupted: false,
            bailed: false,
            not_run: 0,
            skipped_resumed: prepared.skipped_resumed,
            usage: None,
        });
    }

    let completion_sink: Option<Arc<dyn runner::CaseCompletionSink>> = if let Some(batch) =
        &options.data_batch
        && let Some(ckpt_path) = &batch.checkpoint
    {
        match CheckpointSink::open(
            ckpt_path.clone(),
            batch.export_vars.clone(),
            batch.input.secret_policy.clone(),
        ) {
            Ok(sink) => Some(Arc::new(sink) as Arc<dyn runner::CaseCompletionSink>),
            Err(message) => {
                return RunOutcome::Rejected {
                    errors: vec![CaseError {
                        file: ckpt_path.clone(),
                        message,
                        kind: CaseErrorKind::Environment,
                    }],
                };
            }
        }
    } else {
        None
    };

    let failure_handler: Option<Arc<dyn runner::FailureHandler>> =
        if options.on_failure == RunOnFailure::AiHeal {
            prepared
                .ai_runtime
                .as_ref()
                .map(|rt| Arc::clone(rt) as Arc<dyn runner::FailureHandler>)
        } else {
            None
        };

    let mut bundles = if options.no_bundle {
        None
    } else {
        Some(FailureBundles::new(
            options
                .bundle_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from(bundle::DEFAULT_DIRECTORY)),
        ))
    };
    let mut record = options.record.clone().map(FailureBundles::record);

    let bus = EventBus::new();
    let mut outcome = runner::run_scoped(
        &prepared.selected_scopes,
        &prepared.active_registry,
        &bus,
        runner::RecordWriters {
            failures: bundles.as_mut(),
            record: record.as_mut(),
            trace_steps: options.trace_steps,
        },
        secrets,
        &runner::RunConfig {
            jobs: options.jobs,
            bail: options.bail,
            retries: options.retries,
            cancel: Some(cancel.clone()),
            failure_handler,
            completion_sink,
        },
    );
    if let RunOutcome::Completed(ref mut report) = outcome {
        report.filtered += prepared.filtered;
        report.skipped_resumed += prepared.skipped_resumed;
        if let Some(rt) = &prepared.ai_runtime {
            let usage = rt.usage_totals();
            if usage.calls > 0 {
                report.usage = Some(usage);
            }
        }
    }
    outcome
}

/// Run-level attestation of a completed run.
struct RunAttestation {
    /// The `manifest.json` document written last into a `--record` directory.
    manifest: serde_json::Value,
    /// Canonical digest over the case identities of the run.
    cases_digest: String,
}

/// Builds the run-level attestation from a completed report and the options
/// that produced it.
///
/// The attestation describes the run itself rather than any single case: what
/// was authorized, what was selected, and what the run concluded.
fn run_attestation(report: &RunReport, options: &RunOptions) -> RunAttestation {
    let cases: Vec<bundle::ManifestCase> = report
        .cases
        .iter()
        .map(|case| bundle::ManifestCase {
            case_file: run_compare::normalize_case_file(&core_paths::display(&case.file)),
            case_name: case.name.clone(),
            case_sha256: case.case_sha256.clone(),
        })
        .collect();
    let cases_digest = bundle::cases_digest(&cases);
    let summary = report.summary();
    let filters = &options.filters;
    let ai_calls = report.usage.as_ref().map_or(0, |usage| usage.calls as u64);
    let config_sha256 = match &options.source {
        CaseSource::Workspace { config, .. } => std::fs::read(&config.path)
            .ok()
            .map(|bytes| do_anything::core::sha256::hex(&bytes)),
        CaseSource::Direct { .. } => None,
    };
    let mut manifest = serde_json::json!({
        "schema_version": bundle::MANIFEST_SCHEMA_VERSION,
        "da_version": env!("CARGO_PKG_VERSION"),
        "created_at": bundle::now_millis(),
        "allow_ai": options.ai_config.is_some(),
        "ai_calls": ai_calls,
        "filters": {
            "project": &filters.project,
            "suite": &filters.suite,
            "layer": &filters.layer,
            "tag": &filters.tag,
            "skip_tag": &filters.skip_tag,
        },
        "coverage_scope": if filters.is_empty() { "full" } else { "partial" },
        "cases_digest": cases_digest,
        "case_count": report.cases.len(),
        "summary": {
            "cases": summary.cases,
            "passed": summary.cases_passed,
            "failed": summary.cases_failed,
            "errored": summary.cases_errored,
            "flaky": summary.cases_flaky,
            "not_run": summary.not_run,
            "filtered": summary.filtered,
            "skipped_resumed": summary.skipped_resumed,
        },
        "exit_code": do_anything::core::report::report_exit_code(report) as u8,
        "bailed": report.bailed,
        "interrupted": report.interrupted,
    });
    if let Some(usage) = &report.usage {
        manifest["usage"] = serde_json::json!({
            "calls": usage.calls,
            "input_tokens": usage.input_tokens,
            "output_tokens": usage.output_tokens,
            "total_tokens": usage.total_tokens,
        });
    }
    if let Some(hash) = config_sha256 {
        manifest["config_sha256"] = serde_json::Value::String(hash);
    }
    RunAttestation {
        manifest,
        cases_digest,
    }
}

struct LintOptions {
    source: CaseSource,
    format: OutputFormat,
    against: Option<PathBuf>,
    allow_weaken: Option<String>,
    filters: Filters,
    data_input: Option<DataInputOptions>,
}

fn lint_usage_error(format: OutputFormat, message: &str) -> ExitCode {
    if format == OutputFormat::Json {
        let err = serde_json::json!({
            "ok": false,
            "error": { "kind": "usage", "message": message }
        });
        let _ = write_stdout(&format!("{err}\n"));
    }
    let _ = write_stderr(&format!("error: {message}\n"));
    DaExitCode::Usage.into()
}

/// Validates the cases without running them.
///
/// It shares discovery, loading and [`runner::preflight`] with `da run`, so the
/// two commands cannot disagree about which cases are valid. Unlike a run, it
/// keeps going after the first bad file and reports every problem at once.
fn lint(registry: &Registry, options: LintOptions) -> ExitCode {
    let mut secrets = Secrets::new();
    let loaded_batch = if let Some(input) = &options.data_input {
        match load_batch_data(input, &mut secrets) {
            Ok(pair) => Some(pair),
            Err(error) => {
                let report = output::LintReport {
                    files: 0,
                    errors: vec![error],
                    warnings: Vec::new(),
                    cases: Vec::new(),
                    against: options.against,
                    strength_findings: Vec::new(),
                    acknowledged_reason: options.allow_weaken,
                };
                let rendered = output::render_lint(&report, options.format.into(), &secrets);
                let _ = write_stdout(&rendered.stdout);
                let _ = write_stderr(&rendered.stderr);
                return rejected_exit_code(&report.errors).into();
            }
        }
    } else {
        None
    };
    let batch_ref = loaded_batch
        .as_ref()
        .map(|(dataset, identities)| LoadedBatchData {
            dataset,
            identities,
        });

    let (files, mut scopes, mut errors, candidate_inputs, baseline_sources, scope_filters) =
        match &options.source {
            CaseSource::Direct { paths, sources } => {
                let LoadedCases {
                    files,
                    scopes,
                    errors,
                    ..
                } = load_cases(paths, sources, batch_ref, &mut secrets);
                (
                    files,
                    scopes,
                    errors,
                    paths.clone(),
                    VarSources {
                        files: sources.files.clone(),
                        inline: sources.inline.clone(),
                    },
                    None,
                )
            }
            CaseSource::Workspace {
                config,
                selected_projects,
                cli_vars_files,
                cli_inline_vars,
            } => {
                let LoadedWorkspaceCases {
                    files,
                    projects,
                    errors,
                } = load_workspace_cases(
                    config,
                    selected_projects,
                    cli_vars_files,
                    cli_inline_vars,
                    &options.filters,
                    batch_ref,
                    &mut secrets,
                );
                let mut scopes = Vec::with_capacity(projects.len());
                let mut scope_filters = Vec::with_capacity(projects.len());
                for entry in projects {
                    scopes.push(entry.scope);
                    scope_filters.push(entry.filters);
                }
                let candidate_inputs: Vec<PathBuf> = selected_projects
                    .iter()
                    .filter_map(|name| config.projects.get(name))
                    .flat_map(|p| p.paths.iter().cloned())
                    .collect();
                let baseline_sources =
                    VarSources::load(cli_vars_files, cli_inline_vars).unwrap_or_default();
                (
                    files,
                    scopes,
                    errors,
                    candidate_inputs,
                    baseline_sources,
                    Some(scope_filters),
                )
            }
        };
    errors.extend(runner::preflight_scopes(&scopes, registry, &mut secrets));
    let warnings = runner::preflight_warnings_scopes(&scopes, registry, &mut secrets);
    data::sanitize_row_identities_for_secrets(&mut scopes, &secrets);
    let all_cases: Vec<LoadedCase> = scopes
        .iter()
        .flat_map(|project| project.files.iter())
        .flat_map(|file| file.cases.iter().cloned())
        .collect();
    let filters_per_scope: Vec<Filters> = match scope_filters {
        Some(filters) => filters,
        None => vec![options.filters.clone(); scopes.len()],
    };
    // Classification filters never remove cases from `da lint`: they are the
    // `--against` strength guard that reports `filter_excluded`. Only the
    // changed-file part of an explicit selection narrows which cases lint
    // reports, and an active selection that matches nothing fails closed like
    // `da run`.
    let cases: Vec<LoadedCase> = if options.filters.has_changed_file_filter() {
        let changed_filters: Vec<Filters> = filters_per_scope
            .iter()
            .map(Filters::changed_file_only)
            .collect();
        let mut selected = Vec::new();
        for (scope, changed) in scopes.iter().zip(&changed_filters) {
            for file in &scope.files {
                for loaded in &file.cases {
                    if changed.matches(&loaded.case) {
                        selected.push(loaded.clone());
                    }
                }
            }
        }
        if errors.is_empty() && selected.is_empty() {
            let changed = changed_filters
                .first()
                .cloned()
                .unwrap_or_else(|| options.filters.changed_file_only());
            let uncovered_count = all_cases
                .iter()
                .filter(|loaded| filter::is_uncovered(&loaded.case))
                .count();
            let message = filter::no_match_message_with_uncovered(
                &changed,
                &filter::Available::of(&all_cases),
                uncovered_count,
            );
            return lint_usage_error(options.format, &message);
        }
        selected
    } else {
        all_cases.clone()
    };

    let mut strength_findings = Vec::new();
    if let Some(against_path) = &options.against {
        // A workspace candidate may guard against a baseline workspace copy
        // whose `da.yaml` carries project-level lifecycle hooks. Any other
        // `--against` path stays a case file or a directory of case files.
        let baseline_workspace = match &options.source {
            CaseSource::Workspace {
                selected_projects,
                cli_vars_files,
                cli_inline_vars,
                ..
            } => baseline_workspace_config_path(against_path).and_then(|path| {
                WorkspaceConfig::load(&path).ok().map(|config| {
                    (
                        config,
                        selected_projects.clone(),
                        cli_vars_files.clone(),
                        cli_inline_vars.clone(),
                    )
                })
            }),
            CaseSource::Direct { .. } => None,
        };
        let baseline_inputs: Vec<PathBuf>;
        let mut baseline_scopes: Vec<runner::ProjectScope>;
        let baseline_errors: Vec<CaseError>;
        if let Some((config, selected, cli_files, cli_inline)) = baseline_workspace {
            baseline_inputs = selected
                .iter()
                .filter_map(|name| config.projects.get(name))
                .flat_map(|project| project.paths.iter().cloned())
                .collect();
            let LoadedWorkspaceCases {
                projects, errors, ..
            } = load_workspace_cases(
                &config,
                &selected,
                &cli_files,
                &cli_inline,
                &options.filters,
                batch_ref,
                &mut secrets,
            );
            baseline_errors = errors;
            baseline_scopes = projects.into_iter().map(|entry| entry.scope).collect();
        } else {
            baseline_inputs = vec![against_path.clone()];
            let LoadedCases { scopes, errors, .. } =
                load_cases(&baseline_inputs, &baseline_sources, batch_ref, &mut secrets);
            baseline_scopes = scopes;
            baseline_errors = errors;
        }
        errors.extend(baseline_errors);
        errors.extend(runner::preflight_scopes(
            &baseline_scopes,
            registry,
            &mut secrets,
        ));
        data::sanitize_row_identities_for_secrets(&mut baseline_scopes, &secrets);
        let baseline_cases: Vec<LoadedCase> = baseline_scopes
            .iter()
            .flat_map(|project| project.files.iter())
            .flat_map(|file| file.cases.iter().cloned())
            .collect();

        if errors.is_empty() {
            let candidate_hooks = collect_hook_scopes(&scopes);
            let baseline_hooks = collect_hook_scopes(&baseline_scopes);
            strength_findings = strength::compare_strength(
                &StrengthCheck {
                    baseline_inputs: &baseline_inputs,
                    baseline_cases: &baseline_cases,
                    candidate_inputs: &candidate_inputs,
                    candidate_cases: &all_cases,
                    baseline_hooks: &baseline_hooks,
                    candidate_hooks: &candidate_hooks,
                    registry,
                    filters: &options.filters,
                    acknowledged: options.allow_weaken.is_some(),
                },
                &mut secrets,
            );
        }
    }

    let report = output::LintReport {
        files: files.len(),
        errors,
        warnings,
        cases: cases.iter().map(output::LintCase::new).collect(),
        against: options.against,
        strength_findings,
        acknowledged_reason: options.allow_weaken,
    };
    let rendered = output::render_lint(&report, options.format.into(), &secrets);
    let _ = write_stdout(&rendered.stdout);
    let _ = write_stderr(&rendered.stderr);

    if report.is_ok() {
        DaExitCode::Success.into()
    } else {
        rejected_exit_code(&report.errors).into()
    }
}

/// Writes the schema of the case file format to standard output.
fn print_schema(registry: &Registry, format: OutputFormat) -> ExitCode {
    let value = schema::case_schema(registry);
    let rendered = output::render_schema(&value, format.into());
    let _ = write_stdout(&rendered.stdout);
    let _ = write_stderr(&rendered.stderr);
    DaExitCode::Success.into()
}

/// The files a path list expands to and their scoped representation.
struct LoadedCases {
    files: Vec<PathBuf>,
    scopes: Vec<runner::ProjectScope>,
    errors: Vec<CaseError>,
}

/// Returns the workspace config path a `--against` argument points to, when it
/// is a `da.yaml` file or a directory that contains one.
fn baseline_workspace_config_path(against: &Path) -> Option<PathBuf> {
    if against.is_dir() {
        let candidate = against.join(DEFAULT_CONFIG_FILE);
        return candidate.is_file().then_some(candidate);
    }
    against
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == DEFAULT_CONFIG_FILE)
        .then(|| against.to_path_buf())
}

/// Collects the project-level and file-level lifecycle hooks declared around
/// loaded scopes so `da lint --against` can compare them like case steps.
fn collect_hook_scopes(scopes: &[runner::ProjectScope]) -> Vec<strength::HookScope> {
    let mut collected = Vec::new();
    for project in scopes {
        let owner = (!project.name.is_empty()).then(|| project.name.clone());
        if let Some(name) = &owner {
            collected.push(strength::HookScope {
                project: Some(name.clone()),
                owner: None,
                file: project.source_file.clone(),
                vars: project.vars.clone(),
                hooks: project.hooks.clone(),
            });
        }
        for file in &project.files {
            collected.push(strength::HookScope {
                project: None,
                owner: owner.clone(),
                file: file.path.clone(),
                vars: file.vars.clone(),
                hooks: file.hooks.clone(),
            });
        }
    }
    collected
}

/// Discovers, loads and parses every case or multi-case suite file without
/// running anything.
///
/// A file that does not parse becomes an entry in `errors`; the remaining files
/// still load, so lint can report every problem at once.
fn load_cases(
    paths: &[PathBuf],
    sources: &VarSources,
    batch: Option<LoadedBatchData<'_>>,
    secrets: &mut Secrets,
) -> LoadedCases {
    let files = match case::discover(paths) {
        Ok(files) => files,
        Err(error) => {
            return LoadedCases {
                files: Vec::new(),
                scopes: Vec::new(),
                errors: vec![error],
            };
        }
    };
    if files.is_empty() {
        return LoadedCases {
            files,
            scopes: Vec::new(),
            errors: vec![CaseError::invalid(
                paths.first().cloned().unwrap_or_default(),
                "no `.yaml` or `.yml` case files found; pass a case file or a directory that contains one",
            )],
        };
    }

    let mut file_scopes = Vec::with_capacity(files.len());
    let mut errors = Vec::new();
    // The command line beats the case file, and a later source beats an earlier
    // one: `vars:` first, then each `--vars-file` in order, then `--var`.
    // A value in a vars file may itself reference the environment; the problem
    // then belongs to that file, not to the case the value ends up in.
    let mut overrides: Vec<(String, String)> = Vec::new();
    let mut overridden_names = BTreeSet::new();
    for (file, entries) in &sources.files {
        for (name, value) in entries {
            overridden_names.insert(name.clone());
            match case::expand_env(value, secrets) {
                Ok(value) => overrides.push((name.clone(), value)),
                Err(message) => errors.push(CaseError::invalid(
                    file.clone(),
                    format!("variable `{name}`: {message}"),
                )),
            }
        }
    }
    for (name, _) in &sources.inline {
        overridden_names.insert(name.clone());
    }
    overrides.extend(sources.inline.iter().cloned());
    let overridden_vars: Vec<String> = overridden_names.into_iter().collect();

    for file in &files {
        match case::load_file_suite(file) {
            Ok(mut loaded_file) => {
                if let Err(message) = case::expand_vars(&mut loaded_file.file_vars, secrets) {
                    errors.push(CaseError::invalid(loaded_file.path.clone(), message));
                    continue;
                }
                for (name, value) in &overrides {
                    loaded_file.file_vars.insert(name.clone(), value.clone());
                }

                let mut valid_cases = Vec::with_capacity(loaded_file.cases.len());
                let mut file_had_error = false;
                for mut loaded_case in loaded_file.cases {
                    if let Err(message) = case::expand_vars(&mut loaded_case.case.vars, secrets) {
                        errors.push(CaseError::invalid(loaded_case.path.clone(), message));
                        file_had_error = true;
                        continue;
                    }
                    if let Some(batch) = batch {
                        valid_cases.extend(data::expand_case_with_dataset(
                            &loaded_case,
                            batch.dataset,
                            batch.identities,
                            &overrides,
                            &overridden_vars,
                        ));
                    } else {
                        // A case that does not use the name ignores it.
                        for (name, value) in &overrides {
                            loaded_case.case.vars.insert(name.clone(), value.clone());
                        }
                        loaded_case.overridden_vars = overridden_vars.clone();
                        valid_cases.push(loaded_case);
                    }
                }
                if file_had_error && valid_cases.is_empty() {
                    continue;
                }
                file_scopes.push(runner::FileScope {
                    path: loaded_file.path,
                    source_yaml: None,
                    vars: loaded_file.file_vars,
                    hooks: loaded_file.hooks,
                    cases: valid_cases,
                });
            }
            Err(error) => errors.push(error),
        }
    }

    let scopes = if file_scopes.is_empty() {
        Vec::new()
    } else {
        vec![runner::ProjectScope {
            name: String::new(),
            source_file: PathBuf::new(),
            base_dir: None,
            vars: BTreeMap::new(),
            hooks: LifecycleHooks::default(),
            files: file_scopes,
        }]
    };

    LoadedCases {
        files,
        scopes,
        errors,
    }
}

/// Authorizes and registers external plugins declared inside a workspace config
/// (`da.yaml`), enforcing `--trust-config-plugins` and emitting an audit line
/// on stderr for every workspace plugin executable that gets loaded.
fn register_workspace_plugins(
    registry: &mut Registry,
    workspace: &WorkspaceConfig,
    selected_projects: &[String],
    cli_plugins: &[PathBuf],
    trust_config_plugins: bool,
) -> Result<(), (DaExitCode, String)> {
    let requested = workspace.selected_plugins(selected_projects);
    if requested.is_empty() {
        return Ok(());
    }
    let already_loaded: BTreeSet<PathBuf> = cli_plugins
        .iter()
        .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    let pending: Vec<PathBuf> = requested
        .into_iter()
        .filter(|path| {
            let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            !already_loaded.contains(&key)
        })
        .collect();
    if pending.is_empty() {
        return Ok(());
    }
    if !trust_config_plugins {
        let names: Vec<String> = pending.iter().map(|p| core_paths::display(p)).collect();
        return Err((
            DaExitCode::Usage,
            format!(
                "workspace config `{}` declares external plugin(s): {}; pass `--trust-config-plugins` to authorize executing them, or load them explicitly via `--plugin <EXECUTABLE>`",
                core_paths::display(&workspace.path),
                names.join(", ")
            ),
        ));
    }
    for plugin in &pending {
        let _ = write_stderr(&format!(
            "da: loading trusted workspace plugin from {}: {}\n",
            core_paths::display(&workspace.path),
            core_paths::display(plugin),
        ));
    }
    register_plugins(registry, &pending).map(|_| ())
}

struct WorkspaceProjectEntry {
    scope: runner::ProjectScope,
    filters: Filters,
}

struct LoadedWorkspaceCases {
    files: Vec<PathBuf>,
    projects: Vec<WorkspaceProjectEntry>,
    errors: Vec<CaseError>,
}

/// Loads every selected workspace project's cases and 3-tier lifecycle scopes
/// with strict `CLI > project > defaults > case vars` precedence and
/// per-project filters.
fn load_workspace_cases(
    config: &WorkspaceConfig,
    selected_projects: &[String],
    cli_vars_files: &[PathBuf],
    cli_inline_vars: &[(String, String)],
    cli_filters: &Filters,
    batch: Option<LoadedBatchData<'_>>,
    secrets: &mut Secrets,
) -> LoadedWorkspaceCases {
    let mut all_files = Vec::new();
    let mut projects = Vec::new();
    let mut errors = Vec::new();

    for project_name in selected_projects {
        let Some(project) = config.projects.get(project_name) else {
            continue;
        };
        let files = match case::discover(&project.paths) {
            Ok(files) => files,
            Err(error) => {
                errors.push(error);
                continue;
            }
        };
        if files.is_empty() {
            errors.push(CaseError::invalid(
                project.paths.first().cloned().unwrap_or_default(),
                format!(
                    "project `{project_name}`: no `.yaml` or `.yml` case files found; check `projects.{project_name}.paths` in `{}`",
                    core_paths::display(&config.path)
                ),
            ));
            continue;
        }

        let workspace_layers = config.var_layers_for(project_name, &[], &[]);
        let mut workspace_overrides: Vec<(String, String)> = Vec::new();
        let mut cli_overrides: Vec<(String, String)> = Vec::new();
        let mut overridden_names = BTreeSet::new();
        let mut load_layer = |layer: VarLayer, target: &mut Vec<(String, String)>| match layer {
            VarLayer::File(path) => match case::load_vars_file(&path) {
                Ok(pairs) => {
                    for (name, value) in pairs {
                        overridden_names.insert(name.clone());
                        match case::expand_env(&value, secrets) {
                            Ok(expanded) => target.push((name, expanded)),
                            Err(message) => errors.push(CaseError::invalid(
                                path.clone(),
                                format!("variable `{name}`: {message}"),
                            )),
                        }
                    }
                }
                Err(message) => errors.push(CaseError::invalid(path, message)),
            },
            VarLayer::Inline {
                source,
                entries: inline_entries,
            } => {
                for (name, value) in inline_entries {
                    overridden_names.insert(name.clone());
                    match case::expand_env(&value, secrets) {
                        Ok(expanded) => target.push((name, expanded)),
                        Err(message) => errors.push(CaseError::invalid(
                            source.clone(),
                            format!("variable `{name}`: {message}"),
                        )),
                    }
                }
            }
            VarLayer::CliLiteral(inline_entries) => {
                for (name, value) in inline_entries {
                    overridden_names.insert(name.clone());
                    target.push((name, value));
                }
            }
        };
        for layer in workspace_layers {
            load_layer(layer, &mut workspace_overrides);
        }
        for file in cli_vars_files {
            load_layer(VarLayer::File(file.clone()), &mut cli_overrides);
        }
        if !cli_inline_vars.is_empty() {
            load_layer(
                VarLayer::CliLiteral(cli_inline_vars.to_vec()),
                &mut cli_overrides,
            );
        }
        let overridden_vars: Vec<String> = overridden_names.into_iter().collect();
        let mut project_vars = BTreeMap::new();
        for (name, value) in workspace_overrides.iter().chain(&cli_overrides) {
            project_vars.insert(name.clone(), value.clone());
        }
        let project_filters = config.filters_for(project_name, cli_filters);
        let project_hooks = config.hooks_for(project_name);
        let project_covers = project.covers.clone();
        let project_always_run = project.always_run;
        let mut project_file_scopes = Vec::with_capacity(files.len());

        for file in files {
            all_files.push(file.clone());
            match case::load_file_suite(&file) {
                Ok(mut loaded_file) => {
                    if let Err(message) = case::expand_vars(&mut loaded_file.file_vars, secrets) {
                        errors.push(CaseError::invalid(loaded_file.path.clone(), message));
                        continue;
                    }
                    for (name, value) in workspace_overrides.iter().chain(&cli_overrides) {
                        loaded_file.file_vars.insert(name.clone(), value.clone());
                    }

                    let mut valid_cases = Vec::with_capacity(loaded_file.cases.len());
                    let mut file_had_error = false;
                    for mut loaded_case in loaded_file.cases {
                        if let Err(message) = case::expand_vars(&mut loaded_case.case.vars, secrets)
                        {
                            errors.push(CaseError::invalid(loaded_case.path.clone(), message));
                            file_had_error = true;
                            continue;
                        }
                        for (name, value) in &workspace_overrides {
                            loaded_case.case.vars.insert(name.clone(), value.clone());
                        }
                        if loaded_case.case.project.is_none() {
                            loaded_case.case.project = Some(project_name.clone());
                        }
                        if !project_covers.is_empty() {
                            let mut merged = project_covers.clone();
                            for cover in &loaded_case.case.covers {
                                if !merged.contains(cover) {
                                    merged.push(cover.clone());
                                }
                            }
                            loaded_case.case.covers = merged;
                        }
                        if project_always_run {
                            loaded_case.case.always_run = true;
                        }
                        if let Some(batch) = batch {
                            valid_cases.extend(data::expand_case_with_dataset(
                                &loaded_case,
                                batch.dataset,
                                batch.identities,
                                &cli_overrides,
                                &overridden_vars,
                            ));
                        } else {
                            for (name, value) in &cli_overrides {
                                loaded_case.case.vars.insert(name.clone(), value.clone());
                            }
                            loaded_case.overridden_vars = overridden_vars.clone();
                            valid_cases.push(loaded_case);
                        }
                    }
                    if file_had_error && valid_cases.is_empty() {
                        continue;
                    }
                    project_file_scopes.push(runner::FileScope {
                        path: loaded_file.path,
                        source_yaml: None,
                        vars: loaded_file.file_vars,
                        hooks: loaded_file.hooks,
                        cases: valid_cases,
                    });
                }
                Err(error) => errors.push(error),
            }
        }

        projects.push(WorkspaceProjectEntry {
            scope: runner::ProjectScope {
                name: project_name.clone(),
                source_file: config.path.clone(),
                base_dir: config.path.parent().map(Path::to_path_buf),
                vars: project_vars,
                hooks: project_hooks,
                files: project_file_scopes,
            },
            filters: project_filters,
        });
    }

    LoadedWorkspaceCases {
        files: all_files,
        projects,
        errors,
    }
}

/// Writes `text` to standard output, returning a write error instead of
/// panicking.
///
/// `print!` panics when the reader of the pipe exits early, which replaces the
/// run's exit code with 101 and hides the test result.
fn write_stdout(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()
}

/// Writes `text` to standard error, returning a write error instead of
/// panicking for the same reason as [`write_stdout`].
fn write_stderr(text: &str) -> io::Result<()> {
    let mut stderr = io::stderr().lock();
    stderr.write_all(text.as_bytes())?;
    stderr.flush()
}

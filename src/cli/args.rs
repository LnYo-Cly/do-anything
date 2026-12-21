//! Command-line arguments and their parsers.

use super::*;

/// An agent-friendly, cross-layer testing tool.
#[derive(Debug, Parser)]
#[command(name = "da", version, about)]
pub(crate) struct Cli {
    /// How command results are reported.
    #[arg(long, global = true, value_enum)]
    pub(crate) output: Option<OutputFormat>,

    /// Loads an external plugin executable. Repeat for more than one.
    #[arg(long = "plugin", global = true, value_name = "EXECUTABLE")]
    pub(crate) plugins: Vec<PathBuf>,

    #[command(subcommand)]
    pub(crate) command: Command,
}

/// Output format selected with `--output`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum OutputFormat {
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
pub(crate) struct CaseVarArgs {
    /// Overrides or defines a case variable. Repeat for more than one.
    #[arg(long = "var", value_name = "NAME=VALUE", value_parser = parse_var)]
    pub(crate) vars: Vec<(String, String)>,
    /// Reads variables from a YAML mapping. Repeat for more than one; a
    /// later file overrides an earlier one.
    #[arg(long = "vars-file", value_name = "FILE")]
    pub(crate) vars_files: Vec<PathBuf>,
}

/// Shared case selection filters for `run`, `lint` and `list`.
#[derive(Debug, Args)]
pub(crate) struct CaseFilterArgs {
    /// Only selects cases in one of these projects. Repeat for more than one.
    #[arg(long = "project", value_name = "NAME")]
    pub(crate) projects: Vec<String>,
    /// Only selects cases in one of these suites. Repeat for more than one.
    #[arg(long = "suite", value_name = "NAME")]
    pub(crate) suites: Vec<String>,
    /// Only selects cases in one of these layers. Repeat for more than one.
    #[arg(long = "layer", value_name = "NAME")]
    pub(crate) layers: Vec<String>,
    /// Only selects cases that have one of these tags. Repeat for more than one.
    #[arg(long = "tag", value_name = "TAG")]
    pub(crate) tags: Vec<String>,
    /// Skips cases that have any of these tags. Repeat for more than one.
    #[arg(long = "skip-tag", value_name = "TAG")]
    pub(crate) skip_tags: Vec<String>,
    /// Selects cases whose `covers` globs match this repo-relative changed path. Repeat for more than one.
    #[arg(long = "changed-file", value_name = "PATH")]
    pub(crate) changed_files: Vec<String>,
    /// Reads changed repo-relative paths from FILE (one per line; `-` reads standard input). Repeat for more than one.
    #[arg(long = "changed-files-from", value_name = "FILE")]
    pub(crate) changed_files_from: Vec<PathBuf>,
    /// Also selects cases that declare no `covers` globs when a changed-file filter is active.
    #[arg(long)]
    pub(crate) include_uncovered: bool,
}

impl CaseFilterArgs {
    /// Resolves changed-file sources and builds the shared [`Filters`].
    pub(crate) fn into_filters(self) -> Result<Filters, String> {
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
pub(crate) struct ModelStartArgs {
    /// Configure an external JSON-RPC 2.0 model hook executable.
    #[arg(long, value_name = "EXECUTABLE")]
    pub(crate) model_hook: Option<String>,
    /// Pass an argument to `--model-hook`. Repeat for more than one.
    #[arg(
        long = "model-hook-arg",
        value_name = "ARG",
        allow_hyphen_values = true
    )]
    pub(crate) model_hook_args: Vec<String>,
    /// Configure a built-in `genai` model identifier (e.g. `openai::gpt-4o-mini`, `omlx::ui-tars-1.5-7b`).
    #[arg(long, value_name = "MODEL")]
    pub(crate) model: Option<String>,
    /// Optional `genai` adapter override (`openai`, `openai_resp`, `anthropic`, `gemini`, `deepseek`, `ollama`, `omlx`, `genai_<n>`, ...).
    #[arg(long, value_name = "ADAPTER")]
    pub(crate) model_adapter: Option<String>,
    /// Optional custom HTTP endpoint URL for `--model` (supports `${env:NAME}`).
    #[arg(long, value_name = "URL")]
    pub(crate) model_endpoint: Option<String>,
    /// Environment variable name holding the API key for `--model`.
    #[arg(long, value_name = "NAME")]
    pub(crate) model_api_key_env: Option<String>,
    /// Optional reasoning effort level for `--model` (`none`/`zero`/`minimal`/`low`/`medium`/`high`/`xhigh`/`max`).
    #[arg(long, alias = "reasoning-effort", value_name = "LEVEL")]
    pub(crate) model_reasoning_effort: Option<String>,
    /// Optional default coordinate mode for visual grounding (`auto`/`pixels`/`norm1000`/`norm1`/`bbox-pixels`/`bbox-1000`).
    #[arg(long, alias = "coord-mode", value_name = "MODE")]
    pub(crate) model_coord_mode: Option<String>,
}

/// Shared per-call model override flags (without `--timeout-ms`).
#[derive(Debug, Args)]
pub(crate) struct ModelCallBaseArgs {
    /// Override the session's model hook executable for this call.
    #[arg(long, value_name = "EXECUTABLE")]
    pub(crate) hook: Option<String>,
    /// Pass an argument to `--hook`. Repeat for more than one.
    #[arg(long = "hook-arg", value_name = "ARG", allow_hyphen_values = true)]
    pub(crate) hook_args: Vec<String>,
    /// Override with a built-in `genai` model identifier for this call.
    #[arg(long, value_name = "MODEL")]
    pub(crate) model: Option<String>,
    /// Optional `genai` adapter override for `--model`.
    #[arg(long, alias = "model-adapter", value_name = "ADAPTER")]
    pub(crate) adapter: Option<String>,
    /// Optional custom HTTP endpoint URL for `--model` (supports `${env:NAME}`).
    #[arg(long, alias = "model-endpoint", value_name = "URL")]
    pub(crate) endpoint: Option<String>,
    /// Environment variable name holding the API key for `--model`.
    #[arg(long, alias = "model-api-key-env", value_name = "NAME")]
    pub(crate) api_key_env: Option<String>,
    /// Optional reasoning effort level (`none`/`zero`/`minimal`/`low`/`medium`/`high`/`xhigh`/`max`).
    #[arg(long, alias = "model-reasoning-effort", value_name = "LEVEL")]
    pub(crate) reasoning_effort: Option<String>,
}

/// Shared per-call model override and timeout flags for `da session` AI commands.
#[derive(Debug, Args)]
pub(crate) struct ModelCallArgs {
    #[command(flatten)]
    pub(crate) base: ModelCallBaseArgs,
    /// Maximum model/hook runtime per call/iteration in milliseconds. Defaults to 30000.
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_HOOK_TIMEOUT_MS)]
    pub(crate) timeout_ms: u64,
}

#[derive(Debug, Args)]
pub(crate) struct DataInputArgs {
    /// Dataset file (`.csv`, `.jsonl`/`.ndjson`, or `.yaml`/`.yml`) expanding each case once per row.
    #[arg(long, value_name = "FILE")]
    pub(crate) data: Option<PathBuf>,
    /// Dataset columns whose values must be redacted from output, reports, bundles, and checkpoints (repeatable or comma-separated).
    #[arg(long = "secret-cols", value_name = "COL1,COL2", value_delimiter = ',')]
    pub(crate) secret_cols: Vec<String>,
    /// Disable automatic PII/secret column redaction (only `--secret-cols` are redacted).
    #[arg(long)]
    pub(crate) no_auto_secret_cols: bool,
    /// Dataset column uniquely identifying each row for checkpointing and row labels.
    #[arg(long, value_name = "COL")]
    pub(crate) row_key: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct RunArgs {
    /// Case files or directories to run (omit when using `--config` or `--project` with `./da.yaml`).
    pub(crate) paths: Vec<PathBuf>,
    /// Load multi-project workspace configuration from `FILE` (typically `da.yaml`).
    #[arg(long, value_name = "FILE")]
    pub(crate) config: Option<PathBuf>,
    /// Authorize executing external plugins declared inside `--config` (`da.yaml`).
    #[arg(long)]
    pub(crate) trust_config_plugins: bool,
    #[command(flatten)]
    pub(crate) vars: CaseVarArgs,
    #[command(flatten)]
    pub(crate) data_input: DataInputArgs,
    /// Append one JSONL checkpoint line to `FILE` immediately after each row completes. Requires `--data`.
    #[arg(long, value_name = "FILE")]
    pub(crate) checkpoint: Option<PathBuf>,
    /// Skip rows already marked `passed` in `--checkpoint`. Requires `--checkpoint` and `--data`.
    #[arg(long)]
    pub(crate) resume: bool,
    /// Non-secret saved variable names to record inside each `--checkpoint` entry (repeatable or comma-separated).
    #[arg(long = "export-vars", value_name = "VAR1,VAR2", value_delimiter = ',')]
    pub(crate) export_vars: Vec<String>,
    #[command(flatten)]
    pub(crate) filters: CaseFilterArgs,
    /// Directory that receives one subdirectory per failed case.
    #[arg(long, value_name = "DIRECTORY")]
    pub(crate) bundle_dir: Option<PathBuf>,
    /// Do not write failure bundles.
    #[arg(long)]
    pub(crate) no_bundle: bool,
    /// Write the evidence of every executed case into this empty directory.
    #[arg(long, value_name = "DIRECTORY")]
    pub(crate) record: Option<PathBuf>,
    /// Capture per-step session evidence (such as screenshots and DOM snapshots) under `trace/`. Requires `--record`.
    #[arg(long)]
    pub(crate) trace_steps: bool,
    /// Runs up to N cases at the same time. Defaults to 1 (or workspace config value).
    #[arg(long, value_name = "N", value_parser = parse_jobs)]
    pub(crate) jobs: Option<usize>,
    /// Stop scheduling remaining queued cases after the first failure or error.
    #[arg(long)]
    pub(crate) bail: bool,
    /// Retry failing or errored cases up to N additional times after session teardown. Defaults to 0.
    #[arg(long, value_name = "N")]
    pub(crate) retries: Option<usize>,
    /// Executes each selected case N times to classify flaky cases. Defaults to 1.
    #[arg(long, value_name = "N", default_value_t = 1, value_parser = parse_repeat)]
    pub(crate) repeat: usize,
    /// Runs every selected case once, then re-runs only the failing or errored cases until they have N attempts.
    #[arg(long, value_name = "N", value_parser = parse_repeat_failures)]
    pub(crate) repeat_failures: Option<usize>,
    /// Write a compact, secret-redacted Markdown summary to `FILE`.
    #[arg(long, value_name = "FILE")]
    pub(crate) summary_md: Option<PathBuf>,
    /// Optional report URL or path prefix used for `#case=<n>&step=last-error` links inside `--summary-md`.
    #[arg(long, value_name = "LINK")]
    pub(crate) report_link: Option<String>,
    /// Explicitly opt in to model calls during `da run` (`ai.judge`, `ai.extract`, or `--on-failure ai-heal`). Default `da run` is strictly 0-token.
    #[arg(long)]
    pub(crate) allow_ai: bool,
    /// Failure policy for recoverable main-step errors (`fail` or `ai-heal`). `ai-heal` requires `--allow-ai`.
    #[arg(long, default_value = "fail", value_name = "MODE")]
    pub(crate) on_failure: String,
    /// Maximum bounded healing actions per failing step under `--on-failure ai-heal`. Defaults to 3.
    #[arg(long, default_value_t = DEFAULT_RUN_HEAL_MAX_STEPS, value_name = "N")]
    pub(crate) heal_max_steps: usize,
    /// Hard upper bound on total model calls across one `da run --allow-ai` invocation. Defaults to 20.
    #[arg(long, default_value_t = DEFAULT_AI_MAX_CALLS, value_name = "N")]
    pub(crate) ai_max_calls: usize,
    /// Maximum runtime per model/hook call under `--allow-ai` in milliseconds. Defaults to 30000.
    #[arg(long, default_value_t = DEFAULT_HOOK_TIMEOUT_MS, value_name = "MS")]
    pub(crate) ai_timeout_ms: u64,
    #[command(flatten)]
    pub(crate) model: ModelStartArgs,
}

#[derive(Debug, Args)]
pub(crate) struct CompareArgs {
    /// Baseline directory written by `da run --record`.
    #[arg(value_name = "BASELINE_DIR")]
    pub(crate) baseline_dir: PathBuf,
    /// Candidate directory written by `da run --record`.
    #[arg(value_name = "CANDIDATE_DIR")]
    pub(crate) candidate_dir: PathBuf,
    /// Treat baseline cases the candidate never executed as `not_run` instead of `removed`.
    #[arg(long)]
    pub(crate) partial: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ReportArgs {
    /// Directory written by `da run --record`, one `.da/failures/<run>`, or a `.da/sessions/<id>` session.
    #[arg(value_name = "DIRECTORY")]
    pub(crate) directory: PathBuf,
    /// Write the report here instead of `<directory>/report.html`.
    #[arg(short = 'o', value_name = "FILE")]
    pub(crate) output_file: Option<PathBuf>,
    /// Do not embed screenshots.
    #[arg(long)]
    pub(crate) shareable: bool,
    /// Write a compact, secret-redacted Markdown summary alongside the HTML report.
    #[arg(long, value_name = "FILE")]
    pub(crate) summary_md: Option<PathBuf>,
    /// Optional report URL or path prefix used for `#case=<n>&step=last-error` links inside `--summary-md`.
    #[arg(long, value_name = "LINK")]
    pub(crate) report_link: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct DoctorArgs {
    /// Limit diagnostics to one or more areas (`drivers`, `browser`, `android`, `desktop`, `ocr`, `model`).
    #[arg(long = "check", value_name = "AREA")]
    pub(crate) checks: Vec<String>,
    /// Explicitly issue a minimal model/hook connectivity probe (default `da doctor` is offline and 0-token).
    #[arg(long)]
    pub(crate) verify_model: bool,
    /// Maximum runtime for `--verify-model` in milliseconds. Defaults to 30000.
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_HOOK_TIMEOUT_MS)]
    pub(crate) timeout_ms: u64,
    #[command(flatten)]
    pub(crate) model: ModelStartArgs,
}

#[derive(Debug, Args)]
pub(crate) struct LintArgs {
    /// Case files or directories to validate (omit when using `--config` or `--project` with `./da.yaml`).
    pub(crate) paths: Vec<PathBuf>,
    /// Load multi-project workspace configuration from `FILE` (typically `da.yaml`).
    #[arg(long, value_name = "FILE")]
    pub(crate) config: Option<PathBuf>,
    /// Authorize executing external plugins declared inside `--config` (`da.yaml`).
    #[arg(long)]
    pub(crate) trust_config_plugins: bool,
    #[command(flatten)]
    pub(crate) vars: CaseVarArgs,
    #[command(flatten)]
    pub(crate) data_input: DataInputArgs,
    /// Baseline case file or directory to guard against Goodhart assertion weakening.
    #[arg(long, value_name = "PATH")]
    pub(crate) against: Option<PathBuf>,
    /// Explicitly acknowledge assertion weakening with a non-empty reason.
    #[arg(long, value_name = "REASON")]
    pub(crate) allow_weaken: Option<String>,
    #[command(flatten)]
    pub(crate) filters: CaseFilterArgs,
}

#[derive(Debug, Args)]
pub(crate) struct ListArgs {
    /// Case files or directories to list (omit when using `--config` or `--project` with `./da.yaml`).
    pub(crate) paths: Vec<PathBuf>,
    /// Load multi-project workspace configuration from `FILE` (typically `da.yaml`).
    #[arg(long, value_name = "FILE")]
    pub(crate) config: Option<PathBuf>,
    #[command(flatten)]
    pub(crate) filters: CaseFilterArgs,
    /// Exit 0 with an empty selection instead of failing when no case matches.
    #[arg(long)]
    pub(crate) allow_empty: bool,
}

#[derive(Debug, Args)]
pub(crate) struct RepairArgs {
    /// Case YAML file whose broken UI locators should be repaired.
    #[arg(value_name = "CASE")]
    pub(crate) case: PathBuf,
    #[command(flatten)]
    pub(crate) vars: CaseVarArgs,
    /// Write the verified repaired YAML to `FILE`.
    #[arg(short = 'o', long = "out", value_name = "FILE")]
    pub(crate) out: Option<PathBuf>,
    /// Overwrite `CASE` in place after `da lint --against` and zero-token verification pass.
    #[arg(short = 'i', long = "in-place")]
    pub(crate) in_place: bool,
    /// Preview the verified repair without writing any file (default when neither `--out` nor `--in-place` is passed).
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Maximum number of locator repairs allowed in one run. Defaults to 5.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_MAX_REPAIRS)]
    pub(crate) max_repairs: usize,
    /// Maximum model/hook runtime per call in milliseconds. Defaults to 30000.
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_HOOK_TIMEOUT_MS)]
    pub(crate) timeout_ms: u64,
    /// Skip the fresh zero-token `da run` verification pass (`da lint --against` is always enforced).
    #[arg(long)]
    pub(crate) no_verify: bool,
    /// Enable Set-of-Mark (SoM) overlays on visual fallback locating.
    #[arg(long)]
    pub(crate) som: bool,
    /// Enable two-stage zoomed crop refinement on visual fallback locating.
    #[arg(long)]
    pub(crate) deep_think: bool,
    #[command(flatten)]
    pub(crate) model: ModelStartArgs,
}

#[derive(Debug, Args)]
pub(crate) struct OptimizeArgs {
    /// Case YAML file whose workflow should be analyzed and optimized offline.
    #[arg(value_name = "CASE")]
    pub(crate) case: PathBuf,
    /// Optional `da run --record` / failure-bundle trace directory for DOM/AX and timing context.
    #[arg(long = "trace", value_name = "DIR")]
    pub(crate) trace_dir: Option<PathBuf>,
    /// Optional JSONL file recorded by `da record --capture-network` for API shortcut analysis.
    #[arg(long = "network", value_name = "FILE")]
    pub(crate) network_path: Option<PathBuf>,
    /// Opt into Tier 2 cross-layer rewrites introducing `http.request` steps (guarded by credential hygiene).
    #[arg(long = "allow-api-shortcuts")]
    pub(crate) allow_api_shortcuts: bool,
    /// Opt into executing one fresh 0-token `da run` against the candidate YAML before writing.
    #[arg(long)]
    pub(crate) verify: bool,
    #[command(flatten)]
    pub(crate) vars: CaseVarArgs,
    /// Write the gate-checked optimized YAML to `FILE`.
    #[arg(short = 'o', long = "out", value_name = "FILE")]
    pub(crate) out: Option<PathBuf>,
    /// Overwrite `CASE` in place after all safety gates (and optional `--verify`) pass.
    #[arg(short = 'i', long = "in-place")]
    pub(crate) in_place: bool,
    /// Preview the optimization summary and unified diff without writing any file (default when neither `--out` nor `--in-place` is passed).
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Maximum model/hook runtime in milliseconds. Defaults to 30000.
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_HOOK_TIMEOUT_MS)]
    pub(crate) timeout_ms: u64,
    #[command(flatten)]
    pub(crate) model: ModelStartArgs,
}

#[cfg(feature = "live-preview")]
#[derive(Debug, Args)]
pub(crate) struct StudioArgs {
    /// Workspace directory for loading/saving YAML flows and CSV/JSONL datasets. Defaults to current directory.
    #[arg(long, value_name = "DIR")]
    pub(crate) workspace: Option<PathBuf>,
    /// Optional initial flow YAML file inside `--workspace` (defaults to `flow.yaml`).
    #[arg(long, value_name = "FILE")]
    pub(crate) file: Option<PathBuf>,
    /// Loopback TCP port on `127.0.0.1` (`0` selects an ephemeral port).
    #[arg(long, default_value_t = 0)]
    pub(crate) port: u16,
    /// Do not automatically open the studio workbench URL in the default browser.
    #[arg(long = "no-open")]
    pub(crate) no_open: bool,
    #[command(flatten)]
    pub(crate) model: ModelStartArgs,
}

#[cfg(feature = "live-preview")]
#[derive(Debug, Args)]
pub(crate) struct PlaygroundArgs {
    /// Existing session identifier to attach to (creates a fresh managed session when omitted).
    #[arg(long, value_name = "ID")]
    pub(crate) session: Option<String>,
    /// Optional URL to open immediately on startup.
    #[arg(long, value_name = "URL")]
    pub(crate) url: Option<String>,
    /// Connect to an existing loopback DevTools endpoint or `da browser-bridge` (e.g. `http://127.0.0.1:9224` or `auto`).
    #[arg(long, value_name = "ENDPOINT")]
    pub(crate) connect: Option<String>,
    /// Launch a visible browser window instead of headless mode when `da` starts its own browser.
    #[arg(long)]
    pub(crate) headed: bool,
    /// Loopback TCP port on `127.0.0.1` (`0` selects an ephemeral port).
    #[arg(long, default_value_t = 0)]
    pub(crate) port: u16,
    /// Screencast image format (`jpeg` or `png`).
    #[arg(long, default_value = "jpeg")]
    pub(crate) format: String,
    /// JPEG compression quality (`1..=100`).
    #[arg(long, default_value_t = 80)]
    pub(crate) quality: u8,
    /// Optional maximum screencast frame width in pixels.
    #[arg(long)]
    pub(crate) max_width: Option<u32>,
    /// Optional maximum screencast frame height in pixels.
    #[arg(long)]
    pub(crate) max_height: Option<u32>,
    /// Directory that stores session state. Defaults to `.da/sessions`.
    #[arg(long, value_name = "DIR")]
    pub(crate) sessions_dir: Option<PathBuf>,
    #[command(flatten)]
    pub(crate) model: ModelStartArgs,
}

#[cfg(feature = "live-preview")]
#[derive(Debug, Args)]
pub(crate) struct BrowserBridgeArgs {
    /// Loopback TCP port on `127.0.0.1` (`0` selects an ephemeral port).
    #[arg(long, default_value_t = 9224)]
    pub(crate) port: u16,
    /// Optional explicit pairing token (at least 16 URL-safe characters; auto-generated when omitted).
    #[arg(long, value_name = "TOKEN")]
    pub(crate) token: Option<String>,
}

#[cfg(feature = "mcp")]
#[derive(Debug, Args)]
pub(crate) struct McpArgs {
    /// Directory that stores session state. Defaults to `.da/sessions`.
    #[arg(long, value_name = "DIR")]
    pub(crate) sessions_dir: Option<PathBuf>,
    /// Idle timeout in milliseconds before sessions are reaped. Defaults to 1800000.
    #[arg(long, value_name = "MS")]
    pub(crate) idle_timeout_ms: Option<u64>,
    #[command(flatten)]
    pub(crate) model: ModelStartArgs,
}

#[derive(Debug, Args)]
pub(crate) struct UpdateArgs {
    /// Check whether a newer release is available without modifying the installed binary.
    #[arg(long)]
    pub(crate) check: bool,
    /// Install a specific release tag (for example `v0.2.0` or `0.2.0`).
    #[arg(long, value_name = "TAG")]
    pub(crate) version: Option<String>,
    /// Reinstall even when the current binary is already at or ahead of the target version.
    #[arg(long)]
    pub(crate) force: bool,
    /// Base URL holding release archives and `SHA256SUMS` (defaults to `DA_DOWNLOAD_URL` or GitHub Releases).
    #[arg(long, value_name = "URL")]
    pub(crate) download_url: Option<String>,
    /// URL whose redirect resolves the latest release tag (defaults to `DA_RELEASES_URL` or GitHub Releases).
    #[arg(long, value_name = "URL")]
    pub(crate) releases_url: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct RecordArgs {
    /// Starting URL to open and record in Chrome/Edge.
    #[arg(long, value_name = "URL")]
    pub(crate) url: Option<String>,
    /// Repeatable named browser context (`<NAME>=<SPEC>`) for multi-context recording:
    /// `<URL>`, `incognito:<URL>`, `connect:<ENDPOINT>|<URL>`, `connect+incognito:<ENDPOINT>|<URL>`,
    /// or `profile:<PROFILE>|<URL>`. Mutually exclusive with `--url`, `--connect`, and `--profile`.
    #[arg(long = "context", value_name = "NAME=SPEC")]
    pub(crate) context: Vec<String>,
    /// Output YAML file path. Prints YAML to stdout when omitted in text mode.
    #[arg(short = 'o', long = "out", value_name = "FILE")]
    pub(crate) out: Option<PathBuf>,
    /// Case name written into `name:`.
    #[arg(long, value_name = "NAME")]
    pub(crate) name: Option<String>,
    /// Loopback Chrome DevTools endpoint (for example `http://127.0.0.1:9222` or `auto`).
    #[arg(long, value_name = "ENDPOINT")]
    pub(crate) connect: Option<String>,
    /// Named persistent browser profile under `.da/profiles/<name>`.
    #[arg(long, value_name = "NAME")]
    pub(crate) profile: Option<String>,
    /// Write credential-stripped CDP network traces across all recorded browser contexts as JSONL.
    #[arg(long = "capture-network", value_name = "FILE")]
    pub(crate) capture_network: Option<PathBuf>,
    /// Launch browser headless (useful for automated tests). Defaults to headed.
    #[arg(long)]
    pub(crate) headless: bool,
    /// Stop recording automatically after capturing N user interactions.
    #[arg(long, value_name = "N")]
    pub(crate) max_events: Option<usize>,
    /// Stop recording automatically after MS milliseconds.
    #[arg(long, value_name = "MS")]
    pub(crate) timeout_ms: Option<u64>,
    /// Keep the launched browser open after recording ends.
    #[arg(long)]
    pub(crate) keep_open: bool,
    /// Synthesize a deterministic YAML case from a JSONL stream of recorded events.
    #[arg(long, value_name = "FILE")]
    pub(crate) from_events: Option<PathBuf>,
    /// Launch a native desktop command for interactive desktop recording (repeatable for args).
    #[arg(long = "desktop", value_name = "ARG")]
    pub(crate) desktop: Vec<String>,
    /// Attach to an existing native desktop window whose title contains this substring.
    #[arg(long = "desktop-title", value_name = "TEXT")]
    pub(crate) desktop_title: Option<String>,
    /// Attach to an existing native desktop window owned by this process name.
    #[arg(long = "desktop-process", value_name = "NAME")]
    pub(crate) desktop_process: Option<String>,
    /// Capture real point-and-click Windows desktop actions live (`F9` pause, `F10` stop, `Ctrl+Shift+E` extract).
    #[arg(long = "desktop-live")]
    pub(crate) desktop_live: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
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

/// Splits a `--var name=value` argument.
pub(crate) fn parse_var(text: &str) -> Result<(String, String), String> {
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
pub(crate) fn parse_jobs(text: &str) -> Result<usize, String> {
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
pub(crate) fn parse_repeat_failures(text: &str) -> Result<usize, String> {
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
pub(crate) fn parse_repeat(text: &str) -> Result<usize, String> {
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

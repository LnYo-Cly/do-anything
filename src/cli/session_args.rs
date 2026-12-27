//! Arguments of the `da session` subcommands.

use super::*;

#[derive(Debug, Args)]
pub(crate) struct SessionStartArgs {
    /// Attach a declared observer (`NAME=KIND`, `NAME=KIND:key=val`, or YAML/JSON mapping). Repeat for more than one.
    #[arg(long = "observe", value_name = "SPEC")]
    pub(crate) observe: Vec<String>,
    /// Atomically write input-masked `preview.png` and `preview.json` after UI steps without adding images to LLM content.
    #[arg(long)]
    pub(crate) preview_frames: bool,
    #[command(flatten)]
    pub(crate) model: ModelStartArgs,
}

#[derive(Debug, Args)]
pub(crate) struct SessionStepArgs {
    /// Session identifier returned by `da session start`.
    pub(crate) id: String,
    /// Step name (for example `browser.open`), when passing `--arg` flags.
    pub(crate) action: Option<String>,
    /// Step name (alternative to positional action).
    #[arg(long = "use", value_name = "STEP")]
    pub(crate) use_step: Option<String>,
    /// Step argument as `KEY=VALUE`. Repeat for more than one.
    #[arg(long = "arg", value_name = "KEY=VALUE", value_parser = parse_var)]
    pub(crate) args: Vec<(String, String)>,
    /// Step arguments mapping as YAML or JSON.
    #[arg(long, value_name = "YAML_OR_JSON")]
    pub(crate) with: Option<String>,
    /// Complete step definition as YAML or JSON.
    #[arg(long, value_name = "YAML_OR_JSON")]
    pub(crate) step: Option<String>,
    /// Read the step definition from a YAML or JSON file (`-` for stdin).
    #[arg(short = 'f', long, value_name = "FILE")]
    pub(crate) file: Option<PathBuf>,
    /// Save a value from the step result as `NAME=JSONPATH`.
    #[arg(long = "save", value_name = "NAME=JSONPATH", value_parser = parse_var)]
    pub(crate) save: Vec<(String, String)>,
}

#[derive(Debug, Args)]
pub(crate) struct SessionSnapshotArgs {
    /// Session identifier returned by `da session start`.
    pub(crate) id: String,
    /// Optional element reference from a prior snapshot to expand within.
    #[arg(long = "ref", value_name = "REF")]
    pub(crate) scope_ref: Option<String>,
    /// Maximum traversal depth (relative to root or `--ref`).
    #[arg(long, value_name = "N")]
    pub(crate) max_depth: Option<usize>,
    /// Maximum nodes included before truncation.
    #[arg(long, value_name = "N")]
    pub(crate) max_nodes: Option<usize>,
}

#[derive(Debug, Args)]
pub(crate) struct SessionSelectRefArgs {
    /// Session identifier returned by `da session start`.
    pub(crate) id: String,
    /// Natural-language target description (redacted via `Secrets`).
    #[arg(long, value_name = "TEXT")]
    pub(crate) query: String,
    /// Optional element reference from a prior snapshot to scope candidates within.
    #[arg(long = "ref", value_name = "REF")]
    pub(crate) scope_ref: Option<String>,
    /// Maximum snapshot traversal depth.
    #[arg(long, value_name = "N")]
    pub(crate) max_depth: Option<usize>,
    /// Maximum snapshot nodes included before truncation.
    #[arg(long, value_name = "N")]
    pub(crate) max_nodes: Option<usize>,
    #[command(flatten)]
    pub(crate) model: ModelCallArgs,
    /// Immediately execute a step (such as `browser.click`) using the selected `ref`.
    #[arg(long, value_name = "STEP")]
    pub(crate) act: Option<String>,
    /// Step arguments mapping as YAML or JSON when `--act` is passed.
    #[arg(long, value_name = "YAML_OR_JSON")]
    pub(crate) with: Option<String>,
    /// Step argument as `KEY=VALUE` when `--act` is passed. Repeat for more than one.
    #[arg(long = "arg", value_name = "KEY=VALUE", value_parser = parse_var)]
    pub(crate) args: Vec<(String, String)>,
    /// Save a value from the `--act` step result as `NAME=JSONPATH`.
    #[arg(long = "save", value_name = "NAME=JSONPATH", value_parser = parse_var)]
    pub(crate) save: Vec<(String, String)>,
}

#[derive(Debug, Args)]
pub(crate) struct SessionLocateArgs {
    /// Session identifier returned by `da session start`.
    pub(crate) id: String,
    /// Visual grounding query (redacted via `Secrets`).
    #[arg(long, value_name = "TEXT")]
    pub(crate) query: String,
    /// Coordinate adapter override (`auto`, `pixels`, `norm1000`, `norm1`, `bbox-pixels`, `bbox-1000`).
    #[arg(long, value_name = "MODE")]
    pub(crate) coord_mode: Option<String>,
    /// Enable two-stage coarse-to-fine CDP `clip + scale` crop locate for tiny icons and dense UIs.
    #[arg(long)]
    pub(crate) deep_think: bool,
    /// Draw Set-of-Mark (SoM) badges over interactive elements (safe non-value labels over `#000000`-masked inputs).
    #[arg(long)]
    pub(crate) som: bool,
    #[command(flatten)]
    pub(crate) model: ModelCallArgs,
    /// Immediately click the located target and record the step for `da session export`.
    #[arg(long)]
    pub(crate) click: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SessionJudgeArgs {
    /// Session identifier returned by `da session start`.
    pub(crate) id: String,
    /// Evaluation rubric (redacted via `Secrets`).
    #[arg(long, value_name = "TEXT")]
    pub(crate) rubric: String,
    /// Custom evidence as YAML or JSON; defaults to redacted session steps and variables.
    #[arg(long, value_name = "YAML_OR_JSON")]
    pub(crate) evidence: Option<String>,
    /// Attach an input-masked PNG screenshot from the active visual session.
    #[arg(long)]
    pub(crate) screenshot: bool,
    #[command(flatten)]
    pub(crate) model: ModelCallArgs,
}

#[derive(Debug, Args)]
pub(crate) struct SessionExtractArgs {
    /// Session identifier returned by `da session start`.
    pub(crate) id: String,
    /// What structured data to extract (redacted via `Secrets`).
    #[arg(long, value_name = "TEXT")]
    pub(crate) query: String,
    /// Optional JSON Schema (YAML or JSON object) constraining extracted `data`.
    #[arg(long, value_name = "YAML_OR_JSON")]
    pub(crate) schema: Option<String>,
    /// Custom evidence as YAML or JSON; defaults to redacted session steps and variables.
    #[arg(long, value_name = "YAML_OR_JSON")]
    pub(crate) evidence: Option<String>,
    /// Attach an input-masked PNG screenshot from the active visual session.
    #[arg(long)]
    pub(crate) screenshot: bool,
    /// Save the extracted value into session variable `NAME` for subsequent steps.
    #[arg(long, value_name = "NAME")]
    pub(crate) save: Option<String>,
    #[command(flatten)]
    pub(crate) model: ModelCallArgs,
}

#[derive(Debug, Args)]
pub(crate) struct SessionActArgs {
    /// Session identifier returned by `da session start`.
    pub(crate) id: String,
    /// High-level goal for the bounded exploration loop (redacted via `Secrets`).
    #[arg(long, value_name = "TEXT")]
    pub(crate) goal: String,
    /// Maximum autonomous steps before stopping (1..=500). Defaults to 8.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_ACT_MAX_STEPS)]
    pub(crate) max_steps: usize,
    /// Optional custom evidence as YAML or JSON supplied on each iteration.
    #[arg(long, value_name = "YAML_OR_JSON")]
    pub(crate) evidence: Option<String>,
    /// Capture and attach an input-masked PNG screenshot on every iteration.
    #[arg(long)]
    pub(crate) screenshot: bool,
    /// Draw Set-of-Mark (SoM) badges on each iteration's masked screenshot (implies `--screenshot`).
    #[arg(long)]
    pub(crate) som: bool,
    /// Coordinate adapter override for visual actions (`auto`, `pixels`, `norm1000`, `norm1`, `bbox-pixels`, `bbox-1000`).
    #[arg(long, value_name = "MODE")]
    pub(crate) coord_mode: Option<String>,
    /// Unlock hybrid multi-driver mode exposing all registered drivers (`desktop.*`, `browser.*`, `cli.run`, `shell.*`, `proc.*`, `db.query`, `http.request`) together.
    #[arg(long)]
    pub(crate) hybrid: bool,
    /// Pinned constraint carried verbatim on every `act_step` iteration (repeatable; never compacted out).
    #[arg(long = "constraint", value_name = "TEXT")]
    pub(crate) constraints: Vec<String>,
    /// Require at least one deterministic read-only verification step since the last mutating action before accepting `status: "done"` (bounded to 1 interception).
    #[arg(long)]
    pub(crate) verify_before_done: bool,
    /// Opt-in flag masking editable inputs in solid black on captured screenshots (`mask_inputs: true`; defaults to unmasked).
    #[arg(long)]
    pub(crate) mask_inputs: bool,
    /// Backwards-compatible flag explicitly requesting unmasked screenshots (`mask_inputs: false`, which is now the default).
    #[arg(long)]
    pub(crate) allow_unmasked: bool,
    /// Enable opt-in two-stage ROI PNG crop refinement for small or zoom-requested visual targets.
    #[arg(long)]
    pub(crate) roi_zoom: bool,
    #[command(flatten)]
    pub(crate) model: ModelCallArgs,
}

#[derive(Debug, Args)]
pub(crate) struct SessionReplayArgs {
    /// Session identifier returned by `da session start`.
    pub(crate) id: String,
    /// Path to the YAML case file to replay inside the live session.
    #[arg(value_name = "CASE_FILE")]
    pub(crate) case: PathBuf,
    /// Override a case variable (`--var name=value`). Repeat for more than one.
    #[arg(long = "var", value_name = "NAME=VALUE", value_parser = parse_var)]
    pub(crate) vars: Vec<(String, String)>,
    /// Load variable overrides from a YAML file. Repeat for more than one.
    #[arg(long = "vars-file", value_name = "FILE")]
    pub(crate) vars_files: Vec<PathBuf>,
    /// First 1-based step index of the case to replay. Defaults to 1.
    #[arg(long, value_name = "N")]
    pub(crate) from_step: Option<usize>,
    /// Last 1-based step index of the case to replay (inclusive). Defaults to the last step.
    #[arg(long, value_name = "N")]
    pub(crate) until_step: Option<usize>,
    /// Behavior when a replayed step fails (`stop` or `ai-heal`). Defaults to `stop`.
    #[arg(long, value_name = "MODE", default_value = "stop")]
    pub(crate) on_failure: String,
    /// Maximum AI steps allowed to heal a single failed replay step. Defaults to 4.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_REPLAY_HEAL_MAX_STEPS)]
    pub(crate) heal_max_steps: usize,
    /// Capture and attach an input-masked PNG screenshot when `--on-failure ai-heal` triggers.
    #[arg(long)]
    pub(crate) screenshot: bool,
    /// Draw Set-of-Mark (SoM) badges during `--on-failure ai-heal` (implies `--screenshot`).
    #[arg(long)]
    pub(crate) som: bool,
    /// Coordinate adapter override during `--on-failure ai-heal`.
    #[arg(long, value_name = "MODE")]
    pub(crate) coord_mode: Option<String>,
    #[command(flatten)]
    pub(crate) model: ModelCallArgs,
}

#[derive(Debug, Args)]
pub(crate) struct SessionWaitForArgs {
    /// Session identifier returned by `da session start`.
    pub(crate) id: String,
    /// Semantic condition to wait for until true (redacted via `Secrets`).
    #[arg(long, value_name = "TEXT")]
    pub(crate) assertion: String,
    /// Total wait timeout in milliseconds (`1..=300000`). Defaults to 15000.
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_WAIT_FOR_TIMEOUT_MS)]
    pub(crate) timeout_ms: u64,
    /// Polling interval in milliseconds (`>= 100`). Defaults to 1000.
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_WAIT_FOR_INTERVAL_MS)]
    pub(crate) interval_ms: u64,
    /// Optional custom evidence as YAML or JSON supplied on each check.
    #[arg(long, value_name = "YAML_OR_JSON")]
    pub(crate) evidence: Option<String>,
    /// Capture and attach an input-masked PNG screenshot on each changed poll.
    #[arg(long)]
    pub(crate) screenshot: bool,
    /// Maximum model/hook runtime per individual check in milliseconds. Defaults to 30000.
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_HOOK_TIMEOUT_MS)]
    pub(crate) call_timeout_ms: u64,
    #[command(flatten)]
    pub(crate) model: ModelCallBaseArgs,
}

#[derive(Debug, Args)]
pub(crate) struct SessionFreezeContextArgs {
    /// Session identifier returned by `da session start`.
    pub(crate) id: String,
    /// Skip capturing an input-masked screenshot and freeze only the accessibility snapshot.
    #[arg(long)]
    pub(crate) no_screenshot: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SessionExportArgs {
    /// Session identifier returned by `da session start`.
    pub(crate) id: String,
    /// Write the exported YAML case to `FILE`.
    #[arg(short = 'o', long = "out", value_name = "FILE")]
    pub(crate) out: Option<PathBuf>,
    /// Case `name:` written to the exported YAML.
    #[arg(long, value_name = "NAME")]
    pub(crate) name: Option<String>,
    /// Include read-only `browser.read` steps without `expect` or `save`.
    #[arg(long)]
    pub(crate) include_reads: bool,
    /// Print raw YAML to stdout instead of a JSON report object.
    #[arg(long)]
    pub(crate) yaml: bool,
}

#[cfg(feature = "live-preview")]
#[derive(Debug, Args)]
pub(crate) struct SessionDaemonArgs {
    /// Loopback TCP port on `127.0.0.1` (`0` selects an ephemeral port).
    #[arg(long, default_value_t = 0)]
    pub(crate) port: u16,
}

#[cfg(feature = "live-preview")]
#[derive(Debug, Args)]
pub(crate) struct SessionPreviewBridgeArgs {
    /// Session identifier returned by `da session start`.
    pub(crate) id: String,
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
}

#[derive(Debug, Subcommand)]
pub(crate) enum SessionCommand {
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

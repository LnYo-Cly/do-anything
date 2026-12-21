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

mod args;
mod cases;
mod compare_report;
mod dataset;
mod execute;
mod lint;
mod list;
mod model;
mod prepare;
mod record_command;
mod repair_command;
mod run;
mod run_command;
mod session_args;
mod session_command;
mod step_input;
#[cfg(any(feature = "live-preview", feature = "mcp"))]
mod studio;

pub(crate) use self::args::*;
pub(crate) use self::cases::*;
pub(crate) use self::compare_report::*;
pub(crate) use self::dataset::*;
pub(crate) use self::execute::*;
pub(crate) use self::lint::*;
pub(crate) use self::list::*;
pub(crate) use self::model::*;
pub(crate) use self::prepare::*;
pub(crate) use self::record_command::*;
pub(crate) use self::repair_command::*;
pub(crate) use self::run::*;
pub(crate) use self::run_command::*;
pub(crate) use self::session_args::*;
pub(crate) use self::session_command::*;
pub(crate) use self::step_input::*;
#[cfg(any(feature = "live-preview", feature = "mcp"))]
pub(crate) use self::studio::*;

pub(crate) fn run_main() -> ExitCode {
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

/// Deduplicates explicit `--plugin` paths on this invocation while preserving order.
pub(crate) fn deduplicate_paths(raw: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = raw.to_vec();
    let mut seen = BTreeSet::new();
    paths.retain(|path| seen.insert(path.clone()));
    paths
}

#[cfg(feature = "plugin")]
pub(crate) fn register_plugins(
    registry: &mut Registry,
    paths: &[PathBuf],
) -> Result<Vec<String>, (DaExitCode, String)> {
    do_anything::plugin::register(registry, paths)
        .map_err(|error| (error.exit_code(), error.message().to_string()))
}

#[cfg(not(feature = "plugin"))]
pub(crate) fn register_plugins(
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

/// Writes `text` to standard output, returning a write error instead of
/// panicking.
///
/// `print!` panics when the reader of the pipe exits early, which replaces the
/// run's exit code with 101 and hides the test result.
pub(crate) fn write_stdout(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()
}

/// Writes `text` to standard error, returning a write error instead of
/// panicking for the same reason as [`write_stdout`].
pub(crate) fn write_stderr(text: &str) -> io::Result<()> {
    let mut stderr = io::stderr().lock();
    stderr.write_all(text.as_bytes())?;
    stderr.flush()
}

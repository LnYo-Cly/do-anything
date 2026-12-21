//! Executes loaded cases against a registry.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use jsonpath_rust::JsonPath;
use serde_json::{Map, Value};
use serde_saphyr::Location;

use crate::core::assert::{self, AssertionReport};
use crate::core::bundle::{FailureBundles, StepPhase, StepTrace};
use crate::core::case::{
    self, CaseError, CaseErrorKind, CaseWarning, Expectation, LifecycleHooks, LoadedCase,
    Observation, OverlayRule, SavedValue, Step,
};
use crate::core::events::{Event, EventBus};
use crate::core::filter::{self, Filters};
use crate::core::observer::{Observer, ObserverError};
use crate::core::paths;
use crate::core::registry::{Registry, StepError};
use crate::core::report::{
    CaseReport, CaseStatus, HookPhase, HookReport, HookScopeKind, OverlayDismissal, Problem,
    ProblemKind, RunOutcome, RunReport, StepReport, StepStatus,
};
use crate::core::secrets::Secrets;
use crate::core::session::{SessionEvidence, Sessions};

/// File-level execution scope holding file variables, file lifecycle hooks,
/// and the cases declared in that file.
#[derive(Debug, Clone)]
pub struct FileScope {
    /// Path to the YAML case or suite file.
    pub path: PathBuf,
    /// Optional in-memory YAML source text for located diagnostics.
    pub source_yaml: Option<String>,
    /// File-level variables (after workspace/CLI variable overrides and `${env:...}` expansion).
    pub vars: BTreeMap<String, String>,
    /// File-level lifecycle hooks (`before_all`/`after_all`/`before_each`/`after_each`).
    pub hooks: LifecycleHooks,
    /// Cases declared in this file, in declaration order.
    pub cases: Vec<LoadedCase>,
}

/// Project-level execution scope grouping files that share project variables
/// and project lifecycle hooks (or a single anonymous default scope for
/// direct zero-config runs).
#[derive(Debug, Clone)]
pub struct ProjectScope {
    /// Project name shown in hook reports (empty for direct non-workspace runs).
    pub name: String,
    /// Source file where project hooks were declared (for located diagnostics).
    pub source_file: PathBuf,
    /// Base directory used for project-level `before_all` / `after_all` sessions.
    pub base_dir: Option<PathBuf>,
    /// Project-level variables (merged defaults, project, and CLI overrides).
    pub vars: BTreeMap<String, String>,
    /// Combined project lifecycle hooks (defaults outer + project inner).
    pub hooks: LifecycleHooks,
    /// File scopes belonging to this project, in deterministic order.
    pub files: Vec<FileScope>,
}

/// Cooperative cancellation signal shared between signal handlers and the runner.
///
/// Checking [`Self::is_cancelled`] is lock-free and domain-neutral; when
/// triggered, the runner stops starting new cases and main steps while still
/// executing `finally` blocks and closing open [`Sessions`] in reverse order.
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    /// Creates an uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Signals cancellation to every worker sharing this token.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Returns whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Result returned by an injected [`FailureHandler`] after a main step fails.
#[derive(Debug, Clone)]
pub struct RecoveryOutcome {
    /// Whether recovery resolved the failure so the step can succeed.
    pub healed: bool,
    /// Whether recovery already completed the step's intended action (`true`)
    /// or only cleared a prerequisite so the original step should be retried (`false`).
    pub step_completed: bool,
    /// Optional replacement JSON result when `step_completed` is `true`.
    pub result: Option<Value>,
}

/// Context passed to an injected [`FailureHandler`] when a main step fails
/// with `ProblemKind::Execution` or `ProblemKind::Timeout`.
pub struct FailureContext<'a> {
    /// Human-readable name of the running case.
    pub case_name: &'a str,
    /// 0-based index of the failing step within `steps`.
    pub step_index: usize,
    /// Total number of main steps in the case.
    pub total_steps: usize,
    /// The failing step definition.
    pub step: &'a Step,
    /// Redacted resolved arguments of the failing step, when available.
    pub resolved_args: Option<&'a Value>,
    /// The execution or timeout problem reported by the step.
    pub problem: &'a Problem,
    /// Active registry for executing recovery steps.
    pub registry: &'a Registry,
    /// Current case variables.
    pub vars: &'a BTreeMap<String, String>,
    /// Cooperative cancellation token.
    pub cancel: &'a CancelToken,
}

/// Domain-neutral recovery hook invoked on recoverable main-step failures.
pub trait FailureHandler: Send + Sync {
    /// Attempts bounded recovery for a failed main step.
    fn recover(
        &self,
        ctx: &FailureContext<'_>,
        sessions: &mut Sessions,
        secrets: &Mutex<&mut Secrets>,
    ) -> Result<RecoveryOutcome, Problem>;
}

/// Domain-neutral completion hook invoked immediately after each case finishes
/// (including failure/interruption) so durable progress ledgers can flush per row.
pub trait CaseCompletionSink: Send + Sync {
    /// Persists or observes the completion of one case execution.
    fn on_case_completed(
        &self,
        loaded: &LoadedCase,
        report: &CaseReport,
        secrets: &Secrets,
        interrupted: bool,
    ) -> Result<(), String>;
}

/// Execution policy options for [`run_configured`].
#[derive(Clone, Default)]
pub struct RunConfig {
    /// Maximum number of cases executed concurrently. Values below `1` run sequentially.
    pub jobs: usize,
    /// Stop scheduling remaining queued cases after any case fails or errors.
    pub bail: bool,
    /// Additional retry attempts for failing/errored cases after full session teardown.
    pub retries: usize,
    /// Optional cooperative cancellation token (such as a `Ctrl+C`/`SIGTERM` handler).
    pub cancel: Option<CancelToken>,
    /// Optional domain-neutral recovery handler invoked on main-step `Execution`/`Timeout` failures.
    pub failure_handler: Option<Arc<dyn FailureHandler>>,
    /// Optional per-case completion sink flushed immediately as each case finishes.
    pub completion_sink: Option<Arc<dyn CaseCompletionSink>>,
}

impl std::fmt::Debug for RunConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunConfig")
            .field("jobs", &self.jobs)
            .field("bail", &self.bail)
            .field("retries", &self.retries)
            .field("cancel", &self.cancel)
            .field("failure_handler", &self.failure_handler.is_some())
            .field("completion_sink", &self.completion_sink.is_some())
            .finish()
    }
}

/// Bounded sleep slice used when waiting inside `retry.until` with cancellation enabled.
const CANCEL_POLL_SLICE: Duration = Duration::from_millis(25);

/// Maximum reactive `on_overlay` recovery cycles attempted for a single main step.
pub const MAX_OVERLAY_RECOVERIES_PER_STEP: usize = 2;

/// Built-in read-only runtime variables available to hooks and steps.
///
/// `worker_id` is the 0-based slot of the worker running the case, `worker_total`
/// is the number of concurrent worker slots and `case_index` is the 0-based
/// position of the case in the run. User `--var` and case `vars:` definitions
/// with the same name take precedence.
pub const BUILTIN_RUNTIME_VARS: [&str; 4] =
    ["worker_id", "worker_total", "case_index", "DA_WORKER_ID"];

/// Injects the built-in runtime variables for one case execution, keeping any
/// explicit user or case definition of the same name.
fn inject_runtime_vars(
    vars: &mut BTreeMap<String, String>,
    worker_id: usize,
    worker_total: usize,
    case_index: usize,
) {
    vars.entry("worker_id".to_string())
        .or_insert_with(|| worker_id.to_string());
    vars.entry("DA_WORKER_ID".to_string())
        .or_insert_with(|| worker_id.to_string());
    vars.entry("worker_total".to_string())
        .or_insert_with(|| worker_total.to_string());
    vars.entry("case_index".to_string())
        .or_insert_with(|| case_index.to_string());
}

/// Defines placeholder values for the built-in runtime variables so preflight
/// and `da lint` recognize them as defined without flagging them as undefined.
fn define_runtime_var_placeholders(vars: &mut BTreeMap<String, String>) {
    for name in BUILTIN_RUNTIME_VARS {
        vars.entry(name.to_string())
            .or_insert_with(|| "0".to_string());
    }
}

mod api;
mod attempt;
mod case_exec;
mod case_run;
mod interactive;
mod preflight;
mod scoped;
mod step_exec;

#[cfg(test)]
mod tests;

pub use self::api::*;
pub(crate) use self::attempt::*;
pub(crate) use self::case_exec::*;
pub(crate) use self::case_run::*;
pub use self::interactive::*;
pub use self::preflight::*;
pub use self::scoped::*;
pub(crate) use self::step_exec::*;

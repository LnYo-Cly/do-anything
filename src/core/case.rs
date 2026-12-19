//! Case files: the YAML model, loading, discovery and variable substitution.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use crate::core::paths;
use crate::core::secrets::Secrets;
use jsonpath_rust::JsonPath;
use serde::de::{Error as DeError, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use serde_saphyr::{CroppedRegion, Error, Location, Options, Spanned};

/// A test case as written in a case file.
#[derive(Debug, Clone, PartialEq)]
pub struct Case {
    /// Human-readable case name.
    pub name: String,
    /// Variables defined for the whole case.
    pub vars: BTreeMap<String, String>,
    /// Project the case belongs to, if it declares one.
    pub project: Option<String>,
    /// Suite the case belongs to, if it declares one.
    pub suite: Option<String>,
    /// Free-form layer of the case, if it declares one.
    pub layer: Option<String>,
    /// Tags of the case, in declaration order. Empty when it has none.
    pub tags: Vec<String>,
    /// Source path globs this case covers for changed-file selection, normalized
    /// to `/` separators. Empty when it declares none.
    pub covers: Vec<String>,
    /// Whether changed-file selection always keeps this case.
    pub always_run: bool,
    /// Observations collected around every step, in declaration order.
    pub observe: Vec<Observation>,
    /// Reactive overlay-dismissal rules checked only when a main step fails
    /// with an execution or timeout error.
    pub on_overlay: Vec<OverlayRule>,
    /// Steps, executed in order until one fails.
    pub steps: Vec<Step>,
    /// Cleanup steps executed in order after `steps`, before sessions close.
    pub finally: Vec<Step>,
}

/// Default per-rule trigger cap for `on_overlay` rules within one case attempt.
pub const DEFAULT_OVERLAY_MAX_TRIGGERS: usize = 3;

/// One reactive overlay-dismissal rule declared by a case.
///
/// Rules never run while main steps succeed. When a main step fails with an
/// execution or timeout error, the runner probes each rule whose remaining
/// budget allows it by executing `when`; on match, it executes `do_steps` in
/// order, records the dismissal, and retries the obstructed step.
#[derive(Debug, Clone, PartialEq)]
pub struct OverlayRule {
    /// Human-readable unique name of this overlay rule, shown in reports.
    pub name: String,
    /// Probe step that detects whether this whitelisted overlay is present.
    pub when: Step,
    /// Dismiss steps executed in order when `when` succeeds.
    pub do_steps: Vec<Step>,
    /// Maximum number of times this rule may fire within one case attempt.
    pub max_triggers: usize,
    /// Where the rule starts in the case file.
    pub location: Location,
}

/// One observation declared by a case.
///
/// The name belongs to the case; the kind names a registered observer. The
/// collected value of the kind appears under the name in every step result, as
/// `observed.<name>`.
#[derive(Debug, Clone, PartialEq)]
pub struct Observation {
    /// Name the case gives this observation.
    pub name: String,
    /// Registered observer name, for example `log.file`.
    pub kind: String,
    /// Arguments passed to the observer.
    pub args: Value,
    /// Where the observer is named. A registry-dependent error, such as an
    /// unknown observer, points here.
    pub location: Location,
    /// Where the observer's arguments start. An argument error points here.
    pub args_location: Location,
}

/// Default polling pause between failed `retry` attempts, in milliseconds.
pub const DEFAULT_RETRY_INTERVAL_MS: u64 = 250;

/// Polling policy for a read-only step.
#[derive(Debug, Clone, PartialEq)]
pub struct RetryPolicy {
    /// Assertions polled on every attempt until all pass.
    pub until: Vec<Expectation>,
    /// Maximum total time budget for polling, in milliseconds.
    pub timeout_ms: u64,
    /// Wait between failed attempts, in milliseconds. Defaults to 250.
    pub interval_ms: u64,
}

/// One step of a case.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// Registered step name, for example `sample.call`.
    pub action: String,
    /// Arguments passed to the step.
    pub args: Value,
    /// Whether the step may be skipped instead of stopping the case.
    ///
    /// A failed assertion, a `StepError::Execution` or a `StepError::Timeout`
    /// leaves an optional step `skipped` and the case continues; an environment
    /// or input error still stops the case. Only a step that is not optional may
    /// `save`, because a skipped step would leave the variable undefined.
    pub optional: bool,
    /// Optional polling policy for read-only steps.
    pub retry: Option<RetryPolicy>,
    /// Assertions evaluated against the step result.
    pub expect: Vec<Expectation>,
    /// Values copied out of the step result into case variables.
    pub save: Vec<SavedValue>,
    /// Where the step name is written. A registry-dependent error about the
    /// step itself, such as an unregistered name, points here.
    pub location: Location,
    /// Where the step's arguments start. An argument error points here.
    pub args_location: Location,
    /// Where `retry` is written, if present. A `check_retry` error points here.
    pub retry_location: Location,
    /// Where every string of `args` is written, by JSON pointer. A reference
    /// that does not expand points at the value that holds it.
    pub arg_locations: Vec<(String, Location)>,
}

impl Step {
    /// Where the value at `pointer` is written.
    ///
    /// Falls back to the arguments mapping, because a pointer only names a
    /// string the parser recorded and the mapping is still the right node to
    /// edit.
    pub fn location_of(&self, pointer: &str) -> Location {
        self.arg_locations
            .iter()
            .find(|(at, _)| at == pointer)
            .map_or(self.args_location, |(_, location)| *location)
    }
}

/// One `expect` entry.
#[derive(Debug, Clone, PartialEq)]
pub struct Expectation {
    /// JSON path into the step result.
    pub path: String,
    /// How the selected value is compared.
    pub matcher: Matcher,
}

/// The comparison applied by an expectation.
#[derive(Debug, Clone, PartialEq)]
pub enum Matcher {
    /// The selected value equals the expected JSON value.
    Equals(Value),
    /// The selected value differs from the expected JSON value.
    NotEquals(Value),
    /// A string contains a substring, or an array contains a value.
    Contains(Value),
    /// A value is present (`true`) or absent (`false`).
    Exists(bool),
    /// The selected number is strictly greater than the expected number.
    GreaterThan(Value),
    /// The selected number is greater than or equal to the expected number.
    GreaterThanOrEqual(Value),
    /// The selected number is strictly less than the expected number.
    LessThan(Value),
    /// The selected number is less than or equal to the expected number.
    LessThanOrEqual(Value),
    /// The selected list, mapping or string has the expected length.
    Length(usize),
    /// The selected mapping recursively contains all expected fields and values.
    Matches(Value),
    /// At least one mapping in the selected list satisfies [`Self::Matches`].
    AnyMatches(Value),
    /// Every mapping in a non-empty selected list satisfies [`Self::Matches`].
    AllMatch(Value),
}

impl Matcher {
    /// The name used in reports and in case files.
    pub fn comparison(&self) -> &'static str {
        match self {
            Self::Equals(_) => "equals",
            Self::NotEquals(_) => "not_equals",
            Self::Contains(_) => "contains",
            Self::Exists(_) => "exists",
            Self::GreaterThan(_) => "gt",
            Self::GreaterThanOrEqual(_) => "gte",
            Self::LessThan(_) => "lt",
            Self::LessThanOrEqual(_) => "lte",
            Self::Length(_) => "length",
            Self::Matches(_) => "matches",
            Self::AnyMatches(_) => "any_matches",
            Self::AllMatch(_) => "all_match",
        }
    }

    /// The expected value shown in reports.
    pub fn expected(&self) -> Value {
        match self {
            Self::Equals(value)
            | Self::NotEquals(value)
            | Self::Contains(value)
            | Self::GreaterThan(value)
            | Self::GreaterThanOrEqual(value)
            | Self::LessThan(value)
            | Self::LessThanOrEqual(value)
            | Self::Matches(value)
            | Self::AnyMatches(value)
            | Self::AllMatch(value) => value.clone(),
            Self::Exists(wanted) => Value::Bool(*wanted),
            Self::Length(len) => Value::from(*len),
        }
    }
}

/// A `save` entry: a variable name and the JSON path it comes from.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedValue {
    /// Variable name used by later `${name}` references.
    pub name: String,
    /// JSON path into the step result.
    pub path: String,
}

/// Lifecycle hooks attached to a workspace project or a multi-case suite file.
///
/// Execution order across tiers is:
/// `project.before_all` -> `file.before_all` ->
///   (`project.before_each` -> `file.before_each` -> `case.steps` ->
///    `case.finally` -> `file.after_each` -> `project.after_each`) ->
/// `file.after_all` -> `project.after_all`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LifecycleHooks {
    /// Steps executed once before any child scope or case runs.
    pub before_all: Vec<Step>,
    /// Cleanup steps executed once after all child scopes finish, even on
    /// failure, timeout, `--bail`, or cancellation.
    pub after_all: Vec<Step>,
    /// Steps executed before each case inside that case's isolated `Sessions`.
    pub before_each: Vec<Step>,
    /// Cleanup steps executed after each case's `finally` inside that case's
    /// isolated `Sessions`.
    pub after_each: Vec<Step>,
}

impl LifecycleHooks {
    /// Whether no hook steps are declared in any phase.
    pub fn is_empty(&self) -> bool {
        self.before_all.is_empty()
            && self.after_all.is_empty()
            && self.before_each.is_empty()
            && self.after_each.is_empty()
    }
}

/// One parsed YAML case or suite file.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedFile {
    /// Optional file-level suite title (`name:` on a multi-case file).
    pub suite_name: Option<String>,
    /// File-level variables available to `before_all`/`after_all` and inherited
    /// by every case in the file.
    pub file_vars: BTreeMap<String, String>,
    /// File-level lifecycle hooks (`before_all`/`after_all`/`before_each`/`after_each`).
    pub hooks: LifecycleHooks,
    /// Cases declared in this file, in declaration order (always non-empty).
    pub cases: Vec<Case>,
    /// Whether the file used multi-case `cases:` syntax.
    pub is_suite: bool,
}

/// One loaded YAML file from disk with its file-level hooks and expanded cases.
#[derive(Debug, Clone)]
pub struct LoadedFile {
    /// Path shown in reports.
    pub path: PathBuf,
    /// File-level variables (after workspace/CLI variable overrides and `${env:...}` expansion).
    pub file_vars: BTreeMap<String, String>,
    /// File-level lifecycle hooks (`before_all`/`after_all`/`before_each`/`after_each`).
    pub hooks: LifecycleHooks,
    /// Cases in declaration order (always non-empty).
    pub cases: Vec<LoadedCase>,
}

/// Deserializable non-empty list of [`Step`]s for external configs (`da.yaml`
/// lifecycle hooks), reusing the exact case-file step grammar.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HookSteps(pub Vec<Step>);

impl<'de> Deserialize<'de> for HookSteps {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawHookList::deserialize(deserializer)?;
        let mut steps = Vec::with_capacity(raw.steps.len());
        for (index, item) in raw.steps.into_iter().enumerate() {
            let label = format!("hook step {}", index + 1);
            let step = parse_step(&label, item).map_err(|p| D::Error::custom(p.message))?;
            steps.push(step);
        }
        Ok(Self(steps))
    }
}

/// A case together with the file it was loaded from.
#[derive(Debug, Clone)]
pub struct LoadedCase {
    /// Path shown in reports.
    pub path: PathBuf,
    /// The parsed case.
    pub case: Case,
    /// Lowercase hex SHA-256 of the source case file bytes, when loaded from disk.
    pub case_sha256: Option<String>,
    /// Sorted names of variables supplied via `--vars-file` or `--var`.
    pub overridden_vars: Vec<String>,
    /// Optional in-memory YAML source for programmatic or inline cases not backed by a file on disk.
    pub source_yaml: Option<String>,
    /// Data-row identity when this case was expanded from `--data`.
    pub data_row: Option<crate::core::data::DataRowMeta>,
}

impl LoadedCase {
    /// Wraps a parsed case with no file hash or variable overrides.
    pub fn new(path: PathBuf, case: Case) -> Self {
        Self {
            path,
            case,
            case_sha256: None,
            overridden_vars: Vec::new(),
            source_yaml: None,
            data_row: None,
        }
    }
}

/// Category of a case loading or preflight failure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CaseErrorKind {
    /// The case file or a step's arguments are invalid.
    #[default]
    InvalidInput,
    /// An external validator or environment check failed.
    Environment,
    /// An external validator exceeded its timeout.
    Timeout,
}

impl CaseErrorKind {
    /// The name used in JSON reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::Environment => "environment",
            Self::Timeout => "timeout",
        }
    }
}

/// A case file that could not be loaded or is not valid.
#[derive(Debug, Clone)]
pub struct CaseError {
    /// File the problem belongs to.
    pub file: PathBuf,
    /// What is wrong and, where the parser knows it, where.
    pub message: String,
    /// Failure category, which decides the process exit code.
    pub kind: CaseErrorKind,
}

impl CaseError {
    /// Constructs an input/validation error for `file`.
    pub fn invalid(file: PathBuf, message: impl Into<String>) -> Self {
        Self {
            file,
            message: message.into(),
            kind: CaseErrorKind::InvalidInput,
        }
    }
}

/// A valid case that relies on something fragile.
///
/// A warning never makes a case invalid; `da lint` reports it so the caller can
/// decide whether a stronger contract is available. The shape matches
/// [`CaseError`] so both can be printed the same way.
#[derive(Debug, Clone)]
pub struct CaseWarning {
    /// File the warning belongs to.
    pub file: PathBuf,
    /// What is fragile and, where the parser knows it, where.
    pub message: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCase {
    name: String,
    #[serde(default)]
    vars: BTreeMap<String, Spanned<Value>>,
    project: Option<String>,
    suite: Option<String>,
    layer: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    covers: Vec<String>,
    #[serde(default)]
    always_run: bool,
    #[serde(default)]
    observe: RawObservations,
    #[serde(default)]
    on_overlay: RawOnOverlay,
    steps: Vec<Spanned<RawStep>>,
    #[serde(default)]
    finally: RawFinally,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDocument {
    name: Option<String>,
    #[serde(default)]
    vars: BTreeMap<String, Spanned<Value>>,
    project: Option<String>,
    suite: Option<String>,
    layer: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    covers: Vec<String>,
    #[serde(default)]
    always_run: bool,
    #[serde(default)]
    observe: RawObservations,
    #[serde(default)]
    on_overlay: RawOnOverlay,
    steps: Option<Vec<Spanned<RawStep>>>,
    #[serde(default)]
    finally: RawFinally,
    #[serde(default)]
    before_all: Option<Spanned<RawHookList>>,
    #[serde(default)]
    after_all: Option<Spanned<RawHookList>>,
    #[serde(default)]
    before_each: Option<Spanned<RawHookList>>,
    #[serde(default)]
    after_each: Option<Spanned<RawHookList>>,
    cases: Option<Spanned<RawSuiteCases>>,
}

#[derive(Debug, Default)]
struct RawHookList {
    steps: Vec<Spanned<RawStep>>,
}

impl<'de> Deserialize<'de> for RawHookList {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct HookListVisitor;

        impl<'de> Visitor<'de> for HookListVisitor {
            type Value = RawHookList;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a non-empty list of lifecycle hook steps")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<RawHookList, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut steps = Vec::new();
                while let Some(step) = seq.next_element::<Spanned<RawStep>>()? {
                    steps.push(step);
                }
                if steps.is_empty() {
                    return Err(A::Error::custom(
                        "lifecycle hook block has no steps; add at least one step or remove the hook",
                    ));
                }
                Ok(RawHookList { steps })
            }

            fn visit_map<A>(self, _: A) -> Result<RawHookList, A::Error>
            where
                A: MapAccess<'de>,
            {
                Err(A::Error::custom(
                    "lifecycle hook must be a list of steps, found a mapping",
                ))
            }

            fn visit_str<E>(self, _: &str) -> Result<RawHookList, E>
            where
                E: DeError,
            {
                Err(E::custom(
                    "lifecycle hook must be a list of steps, found a string",
                ))
            }

            fn visit_i64<E>(self, _: i64) -> Result<RawHookList, E>
            where
                E: DeError,
            {
                Err(E::custom(
                    "lifecycle hook must be a list of steps, found a number",
                ))
            }

            fn visit_u64<E>(self, _: u64) -> Result<RawHookList, E>
            where
                E: DeError,
            {
                Err(E::custom(
                    "lifecycle hook must be a list of steps, found a number",
                ))
            }

            fn visit_f64<E>(self, _: f64) -> Result<RawHookList, E>
            where
                E: DeError,
            {
                Err(E::custom(
                    "lifecycle hook must be a list of steps, found a number",
                ))
            }

            fn visit_bool<E>(self, _: bool) -> Result<RawHookList, E>
            where
                E: DeError,
            {
                Err(E::custom(
                    "lifecycle hook must be a list of steps, found a boolean",
                ))
            }

            fn visit_unit<E>(self) -> Result<RawHookList, E>
            where
                E: DeError,
            {
                Err(E::custom(
                    "lifecycle hook must be a list of steps, found null",
                ))
            }

            fn visit_none<E>(self) -> Result<RawHookList, E>
            where
                E: DeError,
            {
                Err(E::custom(
                    "lifecycle hook must be a list of steps, found null",
                ))
            }
        }

        deserializer.deserialize_any(HookListVisitor)
    }
}

#[derive(Debug)]
enum RawSuiteCases {
    List(Vec<Spanned<RawCase>>),
    Other(&'static str),
}

impl<'de> Deserialize<'de> for RawSuiteCases {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SuiteCasesVisitor;

        impl<'de> Visitor<'de> for SuiteCasesVisitor {
            type Value = RawSuiteCases;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a non-empty list of cases")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<RawSuiteCases, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut cases = Vec::new();
                while let Some(case) = seq.next_element::<Spanned<RawCase>>()? {
                    cases.push(case);
                }
                Ok(RawSuiteCases::List(cases))
            }

            fn visit_map<A>(self, _: A) -> Result<RawSuiteCases, A::Error>
            where
                A: MapAccess<'de>,
            {
                Ok(RawSuiteCases::Other("a mapping"))
            }

            fn visit_str<E>(self, _: &str) -> Result<RawSuiteCases, E>
            where
                E: DeError,
            {
                Ok(RawSuiteCases::Other("a string"))
            }

            fn visit_i64<E>(self, _: i64) -> Result<RawSuiteCases, E>
            where
                E: DeError,
            {
                Ok(RawSuiteCases::Other("a number"))
            }

            fn visit_u64<E>(self, _: u64) -> Result<RawSuiteCases, E>
            where
                E: DeError,
            {
                Ok(RawSuiteCases::Other("a number"))
            }

            fn visit_f64<E>(self, _: f64) -> Result<RawSuiteCases, E>
            where
                E: DeError,
            {
                Ok(RawSuiteCases::Other("a number"))
            }

            fn visit_bool<E>(self, _: bool) -> Result<RawSuiteCases, E>
            where
                E: DeError,
            {
                Ok(RawSuiteCases::Other("a boolean"))
            }

            fn visit_unit<E>(self) -> Result<RawSuiteCases, E>
            where
                E: DeError,
            {
                Ok(RawSuiteCases::Other("null"))
            }

            fn visit_none<E>(self) -> Result<RawSuiteCases, E>
            where
                E: DeError,
            {
                Ok(RawSuiteCases::Other("null"))
            }
        }

        deserializer.deserialize_any(SuiteCasesVisitor)
    }
}

/// The optional `on_overlay:` rule list as written.
///
/// Kept distinct from `Option<Vec<...>>` so an explicit `on_overlay:` with
/// `null`, an empty list or a non-list value is rejected instead of silently
/// treated as omitted.
#[derive(Debug, Default)]
struct RawOnOverlay {
    rules: Vec<Spanned<RawOverlayRule>>,
}

impl<'de> Deserialize<'de> for RawOnOverlay {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct OnOverlayVisitor;

        impl<'de> Visitor<'de> for OnOverlayVisitor {
            type Value = RawOnOverlay;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a non-empty list of overlay rules")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<RawOnOverlay, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut rules = Vec::new();
                while let Some(rule) = seq.next_element::<Spanned<RawOverlayRule>>()? {
                    rules.push(rule);
                }
                if rules.is_empty() {
                    return Err(A::Error::custom(
                        "the `on_overlay` block has no rules; add at least one rule or remove `on_overlay`",
                    ));
                }
                Ok(RawOnOverlay { rules })
            }

            fn visit_map<A>(self, _: A) -> Result<RawOnOverlay, A::Error>
            where
                A: MapAccess<'de>,
            {
                Err(A::Error::custom(on_overlay_expects("a mapping")))
            }

            fn visit_str<E>(self, _: &str) -> Result<RawOnOverlay, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(on_overlay_expects("a string")))
            }

            fn visit_i64<E>(self, _: i64) -> Result<RawOnOverlay, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(on_overlay_expects("a number")))
            }

            fn visit_u64<E>(self, _: u64) -> Result<RawOnOverlay, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(on_overlay_expects("a number")))
            }

            fn visit_f64<E>(self, _: f64) -> Result<RawOnOverlay, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(on_overlay_expects("a number")))
            }

            fn visit_bool<E>(self, _: bool) -> Result<RawOnOverlay, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(on_overlay_expects("a boolean")))
            }

            fn visit_unit<E>(self) -> Result<RawOnOverlay, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(on_overlay_expects("null")))
            }

            fn visit_none<E>(self) -> Result<RawOnOverlay, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(on_overlay_expects("null")))
            }
        }

        deserializer.deserialize_any(OnOverlayVisitor)
    }
}

fn on_overlay_expects(found: &str) -> String {
    format!("`on_overlay` must be a list of overlay rules, found {found}")
}

#[derive(Debug)]
enum RawOverlayStep {
    Step(Box<RawStep>),
    Other(&'static str),
}

impl<'de> Deserialize<'de> for RawOverlayStep {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct OverlayStepVisitor;

        impl<'de> Visitor<'de> for OverlayStepVisitor {
            type Value = RawOverlayStep;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a step mapping")
            }

            fn visit_map<A>(self, mut map: A) -> Result<RawOverlayStep, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut fields = Vec::new();
                let mut optional = None;
                let mut retry = None;
                let mut expect = None;
                let mut save = None;
                while let Some(key) = map.next_key::<Spanned<String>>()? {
                    let name = key.value;
                    if name == "optional" {
                        optional = Some(map.next_value()?);
                    } else if name == "retry" {
                        retry = Some((key.referenced, map.next_value()?));
                    } else if name == "expect" {
                        expect = Some(map.next_value()?);
                    } else if name == "save" {
                        save = Some((key.referenced, map.next_value()?));
                    } else {
                        fields.push((name, key.referenced, map.next_value()?));
                    }
                }
                Ok(RawOverlayStep::Step(Box::new(RawStep {
                    fields,
                    optional,
                    retry,
                    expect,
                    save,
                })))
            }

            fn visit_seq<A>(self, _: A) -> Result<RawOverlayStep, A::Error>
            where
                A: SeqAccess<'de>,
            {
                Ok(RawOverlayStep::Other("a list"))
            }

            fn visit_bool<E>(self, _: bool) -> Result<RawOverlayStep, E> {
                Ok(RawOverlayStep::Other("a boolean"))
            }

            fn visit_i64<E>(self, _: i64) -> Result<RawOverlayStep, E> {
                Ok(RawOverlayStep::Other("a number"))
            }

            fn visit_u64<E>(self, _: u64) -> Result<RawOverlayStep, E> {
                Ok(RawOverlayStep::Other("a number"))
            }

            fn visit_f64<E>(self, _: f64) -> Result<RawOverlayStep, E> {
                Ok(RawOverlayStep::Other("a number"))
            }

            fn visit_str<E>(self, _: &str) -> Result<RawOverlayStep, E> {
                Ok(RawOverlayStep::Other("a string"))
            }

            fn visit_string<E>(self, _: String) -> Result<RawOverlayStep, E> {
                Ok(RawOverlayStep::Other("a string"))
            }

            fn visit_unit<E>(self) -> Result<RawOverlayStep, E> {
                Ok(RawOverlayStep::Other("null"))
            }

            fn visit_none<E>(self) -> Result<RawOverlayStep, E> {
                Ok(RawOverlayStep::Other("null"))
            }
        }

        deserializer.deserialize_any(OverlayStepVisitor)
    }
}

#[derive(Debug)]
enum RawOverlayDo {
    Steps(Vec<Spanned<RawStep>>),
    Other(&'static str),
}

impl<'de> Deserialize<'de> for RawOverlayDo {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct OverlayDoVisitor;

        impl<'de> Visitor<'de> for OverlayDoVisitor {
            type Value = RawOverlayDo;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a non-empty list of dismiss steps")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<RawOverlayDo, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut steps = Vec::new();
                while let Some(step) = seq.next_element::<Spanned<RawStep>>()? {
                    steps.push(step);
                }
                Ok(RawOverlayDo::Steps(steps))
            }

            fn visit_map<A>(self, _: A) -> Result<RawOverlayDo, A::Error>
            where
                A: MapAccess<'de>,
            {
                Ok(RawOverlayDo::Other("a mapping"))
            }

            fn visit_bool<E>(self, _: bool) -> Result<RawOverlayDo, E> {
                Ok(RawOverlayDo::Other("a boolean"))
            }

            fn visit_i64<E>(self, _: i64) -> Result<RawOverlayDo, E> {
                Ok(RawOverlayDo::Other("a number"))
            }

            fn visit_u64<E>(self, _: u64) -> Result<RawOverlayDo, E> {
                Ok(RawOverlayDo::Other("a number"))
            }

            fn visit_f64<E>(self, _: f64) -> Result<RawOverlayDo, E> {
                Ok(RawOverlayDo::Other("a number"))
            }

            fn visit_str<E>(self, _: &str) -> Result<RawOverlayDo, E> {
                Ok(RawOverlayDo::Other("a string"))
            }

            fn visit_string<E>(self, _: String) -> Result<RawOverlayDo, E> {
                Ok(RawOverlayDo::Other("a string"))
            }

            fn visit_unit<E>(self) -> Result<RawOverlayDo, E> {
                Ok(RawOverlayDo::Other("null"))
            }

            fn visit_none<E>(self) -> Result<RawOverlayDo, E> {
                Ok(RawOverlayDo::Other("null"))
            }
        }

        deserializer.deserialize_any(OverlayDoVisitor)
    }
}

#[derive(Debug)]
struct RawOverlayRuleMap {
    name: Option<Spanned<Value>>,
    when: Option<Spanned<RawOverlayStep>>,
    do_steps: Option<Spanned<RawOverlayDo>>,
    max_triggers: Option<Spanned<Value>>,
    unknown: Vec<(String, Location)>,
}

#[derive(Debug)]
enum RawOverlayRule {
    Map(Box<RawOverlayRuleMap>),
    Other(&'static str),
}

impl<'de> Deserialize<'de> for RawOverlayRule {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct OverlayRuleVisitor;

        impl<'de> Visitor<'de> for OverlayRuleVisitor {
            type Value = RawOverlayRule;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an overlay rule mapping with `name`, `when` and `do`")
            }

            fn visit_map<A>(self, mut map: A) -> Result<RawOverlayRule, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut name = None;
                let mut when = None;
                let mut do_steps = None;
                let mut max_triggers = None;
                let mut unknown = Vec::new();
                while let Some(key) = map.next_key::<Spanned<String>>()? {
                    match key.value.as_str() {
                        "name" => name = Some(map.next_value()?),
                        "when" => when = Some(map.next_value()?),
                        "do" => do_steps = Some(map.next_value()?),
                        "max_triggers" => max_triggers = Some(map.next_value()?),
                        other => {
                            let _: Value = map.next_value()?;
                            unknown.push((other.to_string(), key.referenced));
                        }
                    }
                }
                Ok(RawOverlayRule::Map(Box::new(RawOverlayRuleMap {
                    name,
                    when,
                    do_steps,
                    max_triggers,
                    unknown,
                })))
            }

            fn visit_seq<A>(self, _: A) -> Result<RawOverlayRule, A::Error>
            where
                A: SeqAccess<'de>,
            {
                Ok(RawOverlayRule::Other("a list"))
            }

            fn visit_bool<E>(self, _: bool) -> Result<RawOverlayRule, E> {
                Ok(RawOverlayRule::Other("a boolean"))
            }

            fn visit_i64<E>(self, _: i64) -> Result<RawOverlayRule, E> {
                Ok(RawOverlayRule::Other("a number"))
            }

            fn visit_u64<E>(self, _: u64) -> Result<RawOverlayRule, E> {
                Ok(RawOverlayRule::Other("a number"))
            }

            fn visit_f64<E>(self, _: f64) -> Result<RawOverlayRule, E> {
                Ok(RawOverlayRule::Other("a number"))
            }

            fn visit_str<E>(self, _: &str) -> Result<RawOverlayRule, E> {
                Ok(RawOverlayRule::Other("a string"))
            }

            fn visit_string<E>(self, _: String) -> Result<RawOverlayRule, E> {
                Ok(RawOverlayRule::Other("a string"))
            }

            fn visit_unit<E>(self) -> Result<RawOverlayRule, E> {
                Ok(RawOverlayRule::Other("null"))
            }

            fn visit_none<E>(self) -> Result<RawOverlayRule, E> {
                Ok(RawOverlayRule::Other("null"))
            }
        }

        deserializer.deserialize_any(OverlayRuleVisitor)
    }
}

/// The optional `finally:` step list as written.
///
/// Kept distinct from `Option<Vec<...>>` so an explicit `finally:` with `null`
/// or a non-list value is rejected instead of silently treated as omitted.
#[derive(Debug, Default)]
struct RawFinally {
    steps: Vec<Spanned<RawStep>>,
}

impl<'de> Deserialize<'de> for RawFinally {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct FinallyVisitor;

        impl<'de> Visitor<'de> for FinallyVisitor {
            type Value = RawFinally;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a non-empty list of cleanup steps")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<RawFinally, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut steps = Vec::new();
                while let Some(step) = seq.next_element::<Spanned<RawStep>>()? {
                    steps.push(step);
                }
                if steps.is_empty() {
                    return Err(A::Error::custom(
                        "the `finally` block has no steps; add at least one step or remove `finally`",
                    ));
                }
                Ok(RawFinally { steps })
            }

            fn visit_map<A>(self, _: A) -> Result<RawFinally, A::Error>
            where
                A: MapAccess<'de>,
            {
                Err(A::Error::custom(finally_expects("a mapping")))
            }

            fn visit_str<E>(self, _: &str) -> Result<RawFinally, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(finally_expects("a string")))
            }

            fn visit_i64<E>(self, _: i64) -> Result<RawFinally, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(finally_expects("a number")))
            }

            fn visit_u64<E>(self, _: u64) -> Result<RawFinally, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(finally_expects("a number")))
            }

            fn visit_f64<E>(self, _: f64) -> Result<RawFinally, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(finally_expects("a number")))
            }

            fn visit_bool<E>(self, _: bool) -> Result<RawFinally, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(finally_expects("a boolean")))
            }

            fn visit_unit<E>(self) -> Result<RawFinally, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(finally_expects("null")))
            }

            fn visit_none<E>(self) -> Result<RawFinally, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(finally_expects("null")))
            }
        }

        deserializer.deserialize_any(FinallyVisitor)
    }
}

/// The message a `finally:` block that is not a list reports.
fn finally_expects(found: &str) -> String {
    format!("`finally` must be a list of steps, found {found}")
}

/// The `observe:` mapping as written, keeping the location of every entry.
#[derive(Debug, Default)]
struct RawObservations {
    entries: Vec<(String, Spanned<RawObservation>)>,
}

impl<'de> Deserialize<'de> for RawObservations {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ObserveVisitor;

        impl<'de> Visitor<'de> for ObserveVisitor {
            type Value = RawObservations;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a mapping of observation names to one observer")
            }

            fn visit_map<A>(self, mut map: A) -> Result<RawObservations, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut entries = Vec::new();
                while let Some(name) = map.next_key::<String>()? {
                    entries.push((name, map.next_value::<Spanned<RawObservation>>()?));
                }
                Ok(RawObservations { entries })
            }

            // `deserialize_any` reaches these for a block that is not a
            // mapping, so the message can say what `observe` expects instead of
            // the parser's generic `expected mapping start`.
            fn visit_seq<A>(self, _: A) -> Result<RawObservations, A::Error>
            where
                A: SeqAccess<'de>,
            {
                Err(A::Error::custom(observe_expects("a list")))
            }

            fn visit_str<E>(self, _: &str) -> Result<RawObservations, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(observe_expects("a string")))
            }

            fn visit_i64<E>(self, _: i64) -> Result<RawObservations, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(observe_expects("a number")))
            }

            fn visit_u64<E>(self, _: u64) -> Result<RawObservations, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(observe_expects("a number")))
            }

            fn visit_f64<E>(self, _: f64) -> Result<RawObservations, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(observe_expects("a number")))
            }

            fn visit_bool<E>(self, _: bool) -> Result<RawObservations, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(observe_expects("a boolean")))
            }

            fn visit_unit<E>(self) -> Result<RawObservations, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(observe_expects("null")))
            }
        }

        deserializer.deserialize_any(ObserveVisitor)
    }
}

/// The message an `observe:` block that is not a mapping reports.
fn observe_expects(found: &str) -> String {
    format!("`observe` must be a mapping of observation names to one observer, found {found}")
}

/// One `observe:` entry before the single-observer rule is applied.
#[derive(Debug)]
struct RawObservation {
    /// The observer name and its arguments, with the location of the latter.
    fields: Vec<(String, Spanned<Value>)>,
}

impl<'de> Deserialize<'de> for RawObservation {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ObservationVisitor;

        impl<'de> Visitor<'de> for ObservationVisitor {
            type Value = RawObservation;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a mapping naming one observer and its arguments")
            }

            fn visit_map<A>(self, mut map: A) -> Result<RawObservation, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut fields = Vec::new();
                while let Some(kind) = map.next_key::<String>()? {
                    fields.push((kind, map.next_value::<Spanned<Value>>()?));
                }
                Ok(RawObservation { fields })
            }

            fn visit_seq<A>(self, _: A) -> Result<RawObservation, A::Error>
            where
                A: SeqAccess<'de>,
            {
                Err(A::Error::custom(
                    "an observation must name one observer and its arguments, found a list",
                ))
            }

            fn visit_str<E>(self, _: &str) -> Result<RawObservation, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(
                    "an observation must name one observer and its arguments, found a string",
                ))
            }

            fn visit_i64<E>(self, _: i64) -> Result<RawObservation, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(
                    "an observation must name one observer and its arguments, found a number",
                ))
            }

            fn visit_u64<E>(self, _: u64) -> Result<RawObservation, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(
                    "an observation must name one observer and its arguments, found a number",
                ))
            }

            fn visit_f64<E>(self, _: f64) -> Result<RawObservation, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(
                    "an observation must name one observer and its arguments, found a number",
                ))
            }

            fn visit_bool<E>(self, _: bool) -> Result<RawObservation, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(
                    "an observation must name one observer and its arguments, found a boolean",
                ))
            }

            fn visit_unit<E>(self) -> Result<RawObservation, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom(
                    "an observation must name one observer and its arguments, found null",
                ))
            }
        }

        deserializer.deserialize_any(ObservationVisitor)
    }
}

/// One step as written, with the location of every part a structural error can
/// name.
#[derive(Debug)]
struct RawStep {
    /// Keys other than `optional`, `retry`, `expect` and `save`, each with the
    /// location of the key and of its value. A valid step has exactly one: the
    /// step name.
    fields: Vec<(String, Location, Spanned<RawArgs>)>,
    /// The `optional` value, if the step has one.
    optional: Option<Spanned<Value>>,
    /// The `retry` value, if the step has one, with the location of the key.
    retry: Option<(Location, Spanned<RawRetry>)>,
    /// The `expect` value, if the step has one.
    expect: Option<Spanned<RawNodes>>,
    /// The `save` value, if the step has one, with the location of the key.
    /// The key is where a message points when the field itself has to go.
    save: Option<(Location, Spanned<RawNodes>)>,
}

impl<'de> Deserialize<'de> for RawStep {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StepVisitor;

        impl<'de> Visitor<'de> for StepVisitor {
            type Value = RawStep;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a step mapping with one step name")
            }

            fn visit_map<A>(self, mut map: A) -> Result<RawStep, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut fields = Vec::new();
                let mut optional = None;
                let mut retry = None;
                let mut expect = None;
                let mut save = None;
                // The step name is chosen by the case, so the value type of each
                // key is decided here rather than by a struct: `optional`,
                // `retry`, `expect` and `save` must keep the location of the
                // node they hold. The keys keep their own location, because an
                // unregistered step has to point at its name even when it is
                // not the first entry of the mapping.
                while let Some(key) = map.next_key::<Spanned<String>>()? {
                    let name = key.value;
                    if name == "optional" {
                        optional = Some(map.next_value()?);
                    } else if name == "retry" {
                        retry = Some((key.referenced, map.next_value()?));
                    } else if name == "expect" {
                        expect = Some(map.next_value()?);
                    } else if name == "save" {
                        save = Some((key.referenced, map.next_value()?));
                    } else {
                        fields.push((name, key.referenced, map.next_value()?));
                    }
                }
                Ok(RawStep {
                    fields,
                    optional,
                    retry,
                    expect,
                    save,
                })
            }
        }

        deserializer.deserialize_map(StepVisitor)
    }
}

/// A raw `retry` block, keeping the location of every field inside it.
#[derive(Debug)]
struct RawRetryMap {
    until: Option<Spanned<RawNodes>>,
    timeout_ms: Option<Spanned<Value>>,
    interval_ms: Option<Spanned<Value>>,
    unknown: Vec<(String, Location)>,
}

/// A raw `retry` value before structural validation.
#[derive(Debug)]
enum RawRetry {
    Map(Box<RawRetryMap>),
    Other(&'static str),
}

impl<'de> Deserialize<'de> for RawRetry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RetryVisitor;

        impl<'de> Visitor<'de> for RetryVisitor {
            type Value = RawRetry;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a retry mapping with `until` and `timeout_ms`")
            }

            fn visit_map<A>(self, mut map: A) -> Result<RawRetry, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut until = None;
                let mut timeout_ms = None;
                let mut interval_ms = None;
                let mut unknown = Vec::new();
                while let Some(key) = map.next_key::<Spanned<String>>()? {
                    match key.value.as_str() {
                        "until" => until = Some(map.next_value()?),
                        "timeout_ms" => timeout_ms = Some(map.next_value()?),
                        "interval_ms" => interval_ms = Some(map.next_value()?),
                        other => {
                            let _: Value = map.next_value()?;
                            unknown.push((other.to_string(), key.referenced));
                        }
                    }
                }
                Ok(RawRetry::Map(Box::new(RawRetryMap {
                    until,
                    timeout_ms,
                    interval_ms,
                    unknown,
                })))
            }

            fn visit_seq<A>(self, _: A) -> Result<RawRetry, A::Error>
            where
                A: SeqAccess<'de>,
            {
                Ok(RawRetry::Other("a list"))
            }

            fn visit_bool<E>(self, _: bool) -> Result<RawRetry, E> {
                Ok(RawRetry::Other("a boolean"))
            }

            fn visit_i64<E>(self, _: i64) -> Result<RawRetry, E> {
                Ok(RawRetry::Other("a number"))
            }

            fn visit_u64<E>(self, _: u64) -> Result<RawRetry, E> {
                Ok(RawRetry::Other("a number"))
            }

            fn visit_f64<E>(self, _: f64) -> Result<RawRetry, E> {
                Ok(RawRetry::Other("a number"))
            }

            fn visit_str<E>(self, _: &str) -> Result<RawRetry, E> {
                Ok(RawRetry::Other("a string"))
            }

            fn visit_string<E>(self, _: String) -> Result<RawRetry, E> {
                Ok(RawRetry::Other("a string"))
            }

            fn visit_unit<E>(self) -> Result<RawRetry, E> {
                Ok(RawRetry::Other("null"))
            }

            fn visit_none<E>(self) -> Result<RawRetry, E> {
                Ok(RawRetry::Other("null"))
            }
        }

        deserializer.deserialize_any(RetryVisitor)
    }
}

/// A step's arguments as written, keeping the location of every node.
///
/// `Spanned<Value>` knows where a value starts, but the values inside it lose
/// their own location. A registry error has to point at the argument that is
/// wrong, so the arguments are read one node at a time.
#[derive(Debug)]
enum RawArgs {
    /// A string, number, boolean or null, with its JSON value.
    Scalar(Value),
    /// A list, with the location of every item.
    List(Vec<Spanned<RawArgs>>),
    /// A mapping, with the location of every value.
    Map(Vec<(String, Spanned<RawArgs>)>),
}

impl RawArgs {
    /// The kind of value, for an error message.
    fn kind(&self) -> &'static str {
        match self {
            Self::Scalar(value) => kind_name(value),
            Self::List(_) => "a list",
            Self::Map(_) => "a mapping",
        }
    }

    /// The JSON value, recording where every string is written.
    fn into_json(
        self,
        pointer: &str,
        written: Location,
        strings: &mut Vec<(String, Location)>,
    ) -> Value {
        match self {
            Self::Scalar(value) => {
                if value.is_string() {
                    strings.push((pointer.to_string(), written));
                }
                value
            }
            Self::List(items) => Value::Array(
                items
                    .into_iter()
                    .enumerate()
                    .map(|(index, item)| {
                        let at = format!("{pointer}/{index}");
                        let written = item.referenced;
                        item.value.into_json(&at, written, strings)
                    })
                    .collect(),
            ),
            Self::Map(entries) => Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| {
                        let at = child_pointer(pointer, &key);
                        let written = value.referenced;
                        (key, value.value.into_json(&at, written, strings))
                    })
                    .collect(),
            ),
        }
    }
}

/// The JSON pointer of one entry of `parent`, with `~` and `/` escaped as the
/// JSON pointer format requires.
fn child_pointer(parent: &str, key: &str) -> String {
    let mut pointer = String::with_capacity(parent.len() + key.len() + 1);
    pointer.push_str(parent);
    pointer.push('/');
    for character in key.chars() {
        match character {
            '~' => pointer.push_str("~0"),
            '/' => pointer.push_str("~1"),
            other => pointer.push(other),
        }
    }
    pointer
}

impl<'de> Deserialize<'de> for RawArgs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ArgsVisitor;

        impl<'de> Visitor<'de> for ArgsVisitor {
            type Value = RawArgs;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON value")
            }

            fn visit_bool<E>(self, value: bool) -> Result<RawArgs, E> {
                Ok(RawArgs::Scalar(Value::Bool(value)))
            }

            fn visit_i64<E>(self, value: i64) -> Result<RawArgs, E> {
                Ok(RawArgs::Scalar(Value::Number(value.into())))
            }

            fn visit_u64<E>(self, value: u64) -> Result<RawArgs, E> {
                Ok(RawArgs::Scalar(Value::Number(value.into())))
            }

            fn visit_f64<E>(self, value: f64) -> Result<RawArgs, E>
            where
                E: DeError,
            {
                let number = serde_json::Number::from_f64(value)
                    .ok_or_else(|| E::custom("a non-finite number is not a JSON value"))?;
                Ok(RawArgs::Scalar(Value::Number(number)))
            }

            fn visit_str<E>(self, value: &str) -> Result<RawArgs, E> {
                Ok(RawArgs::Scalar(Value::String(value.to_string())))
            }

            fn visit_string<E>(self, value: String) -> Result<RawArgs, E> {
                Ok(RawArgs::Scalar(Value::String(value)))
            }

            fn visit_unit<E>(self) -> Result<RawArgs, E> {
                Ok(RawArgs::Scalar(Value::Null))
            }

            fn visit_none<E>(self) -> Result<RawArgs, E> {
                Ok(RawArgs::Scalar(Value::Null))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<RawArgs, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<Spanned<RawArgs>>()? {
                    items.push(item);
                }
                Ok(RawArgs::List(items))
            }

            fn visit_map<A>(self, mut map: A) -> Result<RawArgs, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut entries = Vec::new();
                // A key is read as a string, not as an inferred YAML value, so
                // its spelling survives: a plain `y` is an argument name, not
                // the YAML 1.1 boolean it would become under untyped inference.
                while let Some(key) = map.next_key::<String>()? {
                    entries.push((key, map.next_value::<Spanned<RawArgs>>()?));
                }
                Ok(RawArgs::Map(entries))
            }
        }

        deserializer.deserialize_any(ArgsVisitor)
    }
}

/// A raw `expect` or `save` value.
#[derive(Debug)]
enum RawNodes {
    /// A list, with the location of every entry.
    List(Vec<Spanned<Value>>),
    /// A mapping, with the location of every value.
    Map(Vec<(String, Spanned<Value>)>),
    /// Anything else, kept as the kind of value that was found.
    Other(&'static str),
}

impl RawNodes {
    /// The kind of value, for an error message.
    fn kind(&self) -> &'static str {
        match self {
            Self::List(_) => "a list",
            Self::Map(_) => "a mapping",
            Self::Other(kind) => kind,
        }
    }
}

impl<'de> Deserialize<'de> for RawNodes {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct NodesVisitor;

        impl<'de> Visitor<'de> for NodesVisitor {
            type Value = RawNodes;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a list or a mapping")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<RawNodes, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<Spanned<Value>>()? {
                    items.push(item);
                }
                Ok(RawNodes::List(items))
            }

            fn visit_map<A>(self, mut map: A) -> Result<RawNodes, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut entries = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    entries.push((key, map.next_value::<Spanned<Value>>()?));
                }
                Ok(RawNodes::Map(entries))
            }

            fn visit_bool<E>(self, _: bool) -> Result<RawNodes, E> {
                Ok(RawNodes::Other("a boolean"))
            }

            fn visit_i64<E>(self, _: i64) -> Result<RawNodes, E> {
                Ok(RawNodes::Other("a number"))
            }

            fn visit_u64<E>(self, _: u64) -> Result<RawNodes, E> {
                Ok(RawNodes::Other("a number"))
            }

            fn visit_f64<E>(self, _: f64) -> Result<RawNodes, E> {
                Ok(RawNodes::Other("a number"))
            }

            fn visit_str<E>(self, _: &str) -> Result<RawNodes, E> {
                Ok(RawNodes::Other("a string"))
            }

            fn visit_string<E>(self, _: String) -> Result<RawNodes, E> {
                Ok(RawNodes::Other("a string"))
            }

            fn visit_unit<E>(self) -> Result<RawNodes, E> {
                Ok(RawNodes::Other("null"))
            }

            fn visit_none<E>(self) -> Result<RawNodes, E> {
                Ok(RawNodes::Other("null"))
            }
        }

        deserializer.deserialize_any(NodesVisitor)
    }
}

/// A structural problem in a case file together with the node it belongs to.
#[derive(Debug)]
struct Problem {
    /// Where the offending node starts.
    location: Location,
    /// What is wrong.
    message: String,
}

impl Problem {
    /// Renders the problem the way the YAML parser reports a grammar error: a
    /// `line L column C:` prefix and a source snippet with a caret line.
    ///
    /// The parser already renders that layout, so a structural error reuses its
    /// renderer rather than keeping a second copy of the format.
    fn render(self, text: &str) -> String {
        let options = Options::default();
        let error = Error::WithSnippet {
            regions: vec![CroppedRegion::new(
                text,
                "<input>",
                1,
                text.lines().count(),
                self.location,
            )],
            crop_radius: options.crop_radius,
            error: Box::new(Error::Message {
                msg: self.message,
                location: self.location,
            }),
        };
        strip_error_prefix(&error.to_string())
    }
}

/// Drops the `error: ` prefix the YAML parser puts on its messages.
///
/// The caller prints its own prefix, so keeping the parser's would duplicate it.
fn strip_error_prefix(message: &str) -> String {
    message
        .strip_prefix("error: ")
        .unwrap_or(message)
        .to_string()
}

/// Rewrites the parser's message into advice the case format can act on.
///
/// A duplicate key is refused on purpose: silently keeping one of the two
/// values would hide a mistake. The parser ends that message with an option of
/// its own API, which a case file cannot set, so the sentence becomes what the
/// user has to edit.
fn parser_message(message: &str) -> String {
    strip_error_prefix(message).replace(
        ", set DuplicateKeyPolicy in Options if acceptable",
        "; keep each key once",
    )
}

/// Parses one single-case YAML document.
///
/// Errors carry the location of the node they belong to: the one the YAML
/// parser reports for a grammar error, and the one of the offending step,
/// assertion or `save` entry for a structural error.
pub fn parse(text: &str) -> Result<Case, String> {
    let raw: Spanned<RawCase> =
        serde_saphyr::from_str(text).map_err(|error| parser_message(&error.to_string()))?;
    build_case(raw).map_err(|problem| problem.render(text))
}

/// Parses either a single-case YAML document (`name` + `steps`) or a multi-case
/// suite YAML document (`cases: [...]` with optional file-level defaults and
/// `before_all` / `after_all` / `before_each` / `after_each` hooks).
pub fn parse_file(text: &str) -> Result<ParsedFile, String> {
    let raw: Spanned<RawDocument> =
        serde_saphyr::from_str(text).map_err(|error| parser_message(&error.to_string()))?;
    build_file(raw).map_err(|problem| problem.render(text))
}

fn parse_raw_vars(
    vars: BTreeMap<String, Spanned<Value>>,
) -> Result<BTreeMap<String, String>, Problem> {
    let mut expanded = BTreeMap::new();
    for (name, value) in vars {
        let location = value.referenced;
        let text = match value.value {
            Value::String(text) => text,
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
            Value::Null => {
                return Err(Problem {
                    location,
                    message: format!(
                        "variable `{name}` has no value; use a string, number or boolean"
                    ),
                });
            }
            Value::Array(_) | Value::Object(_) => {
                return Err(Problem {
                    location,
                    message: format!("variable `{name}` must be a string, number or boolean"),
                });
            }
        };
        expanded.insert(name, text);
    }
    Ok(expanded)
}

fn parse_hook_block(
    hook_name: &str,
    block: Option<Spanned<RawHookList>>,
) -> Result<Vec<Step>, Problem> {
    let Some(node) = block else {
        return Ok(Vec::new());
    };
    let mut steps = Vec::with_capacity(node.value.steps.len());
    for (index, raw_step) in node.value.steps.into_iter().enumerate() {
        let label = format!("{hook_name} step {}", index + 1);
        steps.push(parse_step(&label, raw_step)?);
    }
    Ok(steps)
}

fn build_file(raw: Spanned<RawDocument>) -> Result<ParsedFile, Problem> {
    let document = raw.referenced;
    let RawDocument {
        name,
        vars,
        project,
        suite,
        layer,
        tags,
        covers,
        always_run,
        observe,
        on_overlay: raw_on_overlay,
        steps: raw_steps,
        finally: raw_finally,
        before_all,
        after_all,
        before_each,
        after_each,
        cases: raw_cases,
    } = raw.value;

    let Some(cases_node) = raw_cases else {
        // Classic single-case file.
        for (hook_name, present) in [
            ("before_all", before_all.as_ref().map(|n| n.referenced)),
            ("after_all", after_all.as_ref().map(|n| n.referenced)),
            ("before_each", before_each.as_ref().map(|n| n.referenced)),
            ("after_each", after_each.as_ref().map(|n| n.referenced)),
        ] {
            if let Some(loc) = present {
                return Err(Problem {
                    location: loc,
                    message: format!(
                        "`{hook_name}` requires a multi-case `cases:` list; for a single case use `steps:` and `finally:`"
                    ),
                });
            }
        }
        let Some(case_name) = name else {
            return Err(Problem {
                location: document,
                message:
                    "missing required field `name` (or declare a multi-case file with `cases:`)"
                        .to_string(),
            });
        };
        let Some(steps) = raw_steps else {
            return Err(Problem {
                location: document,
                message: "missing required field `steps`".to_string(),
            });
        };
        let case = build_case(Spanned {
            value: RawCase {
                name: case_name,
                vars,
                project,
                suite,
                layer,
                tags,
                covers,
                always_run,
                observe,
                on_overlay: raw_on_overlay,
                steps,
                finally: raw_finally,
            },
            referenced: document,
            defined: raw.defined,
        })?;
        let file_vars = case.vars.clone();
        return Ok(ParsedFile {
            suite_name: None,
            file_vars,
            hooks: LifecycleHooks::default(),
            cases: vec![case],
            is_suite: false,
        });
    };

    // Multi-case suite file.
    if raw_steps.is_some() {
        return Err(Problem {
            location: document,
            message: "a multi-case file uses `cases:` and cannot also declare top-level `steps:`"
                .to_string(),
        });
    }
    if !raw_finally.steps.is_empty() {
        return Err(Problem {
            location: document,
            message: "a multi-case file uses `cases:` and cannot declare top-level `finally:`; use `after_each:` or `after_all:` instead".to_string(),
        });
    }
    let suite_cases_location = cases_node.referenced;
    let raw_case_list = match cases_node.value {
        RawSuiteCases::List(list) => list,
        RawSuiteCases::Other(kind) => {
            return Err(Problem {
                location: suite_cases_location,
                message: format!("`cases` must be a non-empty list of cases, found {kind}"),
            });
        }
    };
    if raw_case_list.is_empty() {
        return Err(Problem {
            location: suite_cases_location,
            message: "`cases` has no entries; add at least one case under `cases`".to_string(),
        });
    }

    let file_vars = parse_raw_vars(vars)?;
    let file_project = classification(project, "project", document)?;
    let file_suite = classification(suite, "suite", document)?;
    let file_layer = classification(layer, "layer", document)?;
    let file_tags = classification_tags(tags, document)?;
    let file_covers = classification_covers(covers, document)?;
    let file_observe = parse_observations(observe)?;
    let file_on_overlay = parse_on_overlay(raw_on_overlay)?;
    let hooks = LifecycleHooks {
        before_all: parse_hook_block("before_all", before_all)?,
        after_all: parse_hook_block("after_all", after_all)?,
        before_each: parse_hook_block("before_each", before_each)?,
        after_each: parse_hook_block("after_each", after_each)?,
    };

    let mut cases = Vec::with_capacity(raw_case_list.len());
    for raw_case in raw_case_list {
        let case_loc = raw_case.referenced;
        let mut built = build_case(raw_case)?;

        // Merge file-level defaults under case-level overrides.
        let mut merged_vars = file_vars.clone();
        merged_vars.extend(built.vars);
        built.vars = merged_vars;

        if built.project.is_none() {
            built.project.clone_from(&file_project);
        }
        if built.suite.is_none() {
            built.suite.clone_from(&file_suite);
        }
        if built.layer.is_none() {
            built.layer.clone_from(&file_layer);
        }

        if !file_tags.is_empty() {
            let mut merged_tags = file_tags.clone();
            for tag in built.tags {
                if !merged_tags.contains(&tag) {
                    merged_tags.push(tag);
                }
            }
            built.tags = merged_tags;
        }

        if !file_covers.is_empty() {
            let mut merged_covers = file_covers.clone();
            for cover in built.covers {
                if !merged_covers.contains(&cover) {
                    merged_covers.push(cover);
                }
            }
            built.covers = merged_covers;
        }
        if always_run {
            built.always_run = true;
        }

        if !file_observe.is_empty() {
            let mut merged_obs = file_observe.clone();
            for obs in built.observe {
                if merged_obs.iter().any(|existing| existing.name == obs.name) {
                    return Err(Problem {
                        location: obs.location,
                        message: format!(
                            "observation `{}` is declared at both file level and case `{}`",
                            obs.name, built.name
                        ),
                    });
                }
                merged_obs.push(obs);
            }
            built.observe = merged_obs;
        }

        if !file_on_overlay.is_empty() {
            let mut merged_overlay = file_on_overlay.clone();
            for rule in built.on_overlay {
                if merged_overlay
                    .iter()
                    .any(|existing| existing.name == rule.name)
                {
                    return Err(Problem {
                        location: case_loc,
                        message: format!(
                            "on_overlay rule `{}` is declared at both file level and case `{}`",
                            rule.name, built.name
                        ),
                    });
                }
                merged_overlay.push(rule);
            }
            built.on_overlay = merged_overlay;
        }

        cases.push(built);
    }

    Ok(ParsedFile {
        suite_name: name,
        file_vars,
        hooks,
        cases,
        is_suite: true,
    })
}

/// Parses a single step in either case-file format (`<action>: { ... }`) or
/// envelope format (`use: <action>`, `with: { ... }`), with optional `expect`
/// and `save`.
pub fn parse_single_step(text: &str) -> Result<Step, String> {
    let raw: Spanned<RawStep> =
        serde_saphyr::from_str(text).map_err(|error| parser_message(&error.to_string()))?;
    normalize_and_parse_step(raw).map_err(|problem| problem.render(text))
}

/// Parses one YAML or JSON value, keeping every mapping key as it was written.
///
/// The interactive session accepts step arguments as YAML or JSON. It has to
/// follow the same key rule as a case file, where a plain `y` is an argument
/// name rather than the YAML 1.1 boolean an untyped parse would infer.
pub fn parse_json_value(text: &str) -> Result<Value, String> {
    let raw: RawArgs =
        serde_saphyr::from_str(text).map_err(|error| parser_message(&error.to_string()))?;
    let mut strings = Vec::new();
    Ok(raw.into_json("", Location::UNKNOWN, &mut strings))
}

fn normalize_and_parse_step(mut raw: Spanned<RawStep>) -> Result<Step, Problem> {
    let location = raw.referenced;
    let has_use = raw.value.fields.iter().any(|(name, _, _)| name == "use");
    let has_with = raw.value.fields.iter().any(|(name, _, _)| name == "with");
    if has_use || has_with {
        let mut action: Option<(String, Location)> = None;
        let mut with_args: Option<Spanned<RawArgs>> = None;
        let mut extra = Vec::new();
        for (key, key_loc, val) in raw.value.fields.drain(..) {
            match key.as_str() {
                "use" => {
                    let RawArgs::Scalar(Value::String(name)) = val.value else {
                        return Err(Problem {
                            location: val.referenced,
                            message: "step `use` must be a step name string".to_string(),
                        });
                    };
                    if name.trim().is_empty() {
                        return Err(Problem {
                            location: val.referenced,
                            message: "step `use` must not be empty".to_string(),
                        });
                    }
                    action = Some((name, val.referenced));
                }
                "with" => {
                    with_args = Some(val);
                }
                _ => extra.push((key, key_loc)),
            }
        }
        if !extra.is_empty() {
            let names: Vec<&str> = extra.iter().map(|(name, _)| name.as_str()).collect();
            return Err(Problem {
                location: extra[0].1,
                message: format!(
                    "step with `use`/`with` cannot also name step keys: {}",
                    names.join(", ")
                ),
            });
        }
        let Some((name, action_loc)) = action else {
            return Err(Problem {
                location,
                message: "step with `with` must also specify `use`".to_string(),
            });
        };
        let args = with_args.unwrap_or(Spanned {
            value: RawArgs::Map(Vec::new()),
            referenced: action_loc,
            defined: action_loc,
        });
        raw.value.fields.push((name, action_loc, args));
    }
    parse_step("step 1", raw)
}

/// Renders a message at the place in a case file it belongs to.
///
/// A check that needs the registry runs after parsing, but its message belongs
/// to a node the parser saw, so it uses the same location and snippet layout as
/// a structural error.
pub fn render_problem(text: &str, location: Location, message: String) -> String {
    Problem { location, message }.render(text)
}

/// Turns the raw document into a case, adding the location to every problem.
fn build_case(raw: Spanned<RawCase>) -> Result<Case, Problem> {
    // Problems without a more precise node point at the document itself.
    let document = raw.referenced;
    let RawCase {
        name,
        vars,
        project,
        suite,
        layer,
        tags,
        covers,
        always_run,
        observe,
        on_overlay: raw_on_overlay,
        steps: raw_steps,
        finally: raw_finally,
    } = raw.value;

    let expanded = parse_raw_vars(vars)?;

    let mut steps = Vec::with_capacity(raw_steps.len());
    for (index, step) in raw_steps.into_iter().enumerate() {
        let label = format!("step {}", index + 1);
        steps.push(parse_step(&label, step)?);
    }
    if steps.is_empty() {
        return Err(Problem {
            location: document,
            message: "the case has no steps; add at least one step under `steps`".to_string(),
        });
    }

    let mut finally = Vec::with_capacity(raw_finally.steps.len());
    for (index, step) in raw_finally.steps.into_iter().enumerate() {
        let label = format!("finally step {}", index + 1);
        finally.push(parse_step(&label, step)?);
    }

    let on_overlay = parse_on_overlay(raw_on_overlay)?;

    Ok(Case {
        name,
        vars: expanded,
        project: classification(project, "project", document)?,
        suite: classification(suite, "suite", document)?,
        layer: classification(layer, "layer", document)?,
        tags: classification_tags(tags, document)?,
        covers: classification_covers(covers, document)?,
        always_run,
        observe: parse_observations(observe)?,
        on_overlay,
        steps,
        finally,
    })
}

/// Parses `on_overlay:` rules, checking rule names, `when` probes, `do` steps
/// and `max_triggers` bounds.
fn parse_on_overlay(raw: RawOnOverlay) -> Result<Vec<OverlayRule>, Problem> {
    let mut rules = Vec::with_capacity(raw.rules.len());
    let mut seen_names = BTreeSet::new();

    for (index, item) in raw.rules.into_iter().enumerate() {
        let rule_location = item.referenced;
        let position_label = format!("on_overlay rule {}", index + 1);
        let RawOverlayRule::Map(map) = item.value else {
            let found = match item.value {
                RawOverlayRule::Other(kind) => kind,
                RawOverlayRule::Map(_) => unreachable!(),
            };
            return Err(Problem {
                location: rule_location,
                message: format!(
                    "{position_label}: expected an overlay rule mapping with `name`, `when` and `do`, found {found}"
                ),
            });
        };

        if let Some((field, location)) = map.unknown.into_iter().next() {
            return Err(Problem {
                location,
                message: format!(
                    "{position_label}: unknown field `{field}` in `on_overlay` rule; expected `name`, `when`, `do` or `max_triggers`"
                ),
            });
        }

        let name_node = map.name.ok_or_else(|| Problem {
            location: rule_location,
            message: format!("{position_label}: missing required field `name`"),
        })?;
        let name_location = name_node.referenced;
        let name = match name_node.value {
            Value::String(text) if !text.trim().is_empty() => text,
            Value::String(_) => {
                return Err(Problem {
                    location: name_location,
                    message: format!(
                        "{position_label}: `name` is empty; give the overlay rule a non-empty name"
                    ),
                });
            }
            other => {
                return Err(Problem {
                    location: name_location,
                    message: format!(
                        "{position_label}: `name` must be a non-empty string, found {}",
                        kind_name(&other)
                    ),
                });
            }
        };
        if !seen_names.insert(name.clone()) {
            return Err(Problem {
                location: name_location,
                message: format!(
                    "on_overlay rule `{name}` is declared twice; give each overlay rule a unique `name`"
                ),
            });
        }

        let rule_label = format!("on_overlay `{name}`");
        let when_node = map.when.ok_or_else(|| Problem {
            location: rule_location,
            message: format!("{rule_label}: missing required field `when`"),
        })?;
        let when_location = when_node.referenced;
        let when_defined = when_node.defined;
        let RawOverlayStep::Step(raw_when) = when_node.value else {
            let found = match when_node.value {
                RawOverlayStep::Other(kind) => kind,
                RawOverlayStep::Step(_) => unreachable!(),
            };
            return Err(Problem {
                location: when_location,
                message: format!("{rule_label}: `when` must be a step mapping, found {found}"),
            });
        };
        let when_save_location = raw_when.save.as_ref().map(|(loc, _)| *loc);
        let when_optional_location = raw_when.optional.as_ref().map(|node| node.referenced);
        let when = parse_step(
            &format!("{rule_label} `when`"),
            Spanned {
                value: *raw_when,
                referenced: when_location,
                defined: when_defined,
            },
        )?;
        if let Some(save_loc) = when_save_location {
            return Err(Problem {
                location: save_loc,
                message: format!(
                    "{rule_label} `when`: `save` is not allowed in an overlay probe; remove `save`"
                ),
            });
        }
        if when.optional {
            return Err(Problem {
                location: when_optional_location.unwrap_or(when_location),
                message: format!(
                    "{rule_label} `when`: `optional: true` is not allowed in an overlay probe; a failing probe already means the overlay is absent"
                ),
            });
        }

        let do_node = map.do_steps.ok_or_else(|| Problem {
            location: rule_location,
            message: format!("{rule_label}: missing required field `do`"),
        })?;
        let do_location = do_node.referenced;
        let raw_do_steps = match do_node.value {
            RawOverlayDo::Steps(steps) => steps,
            RawOverlayDo::Other(kind) => {
                return Err(Problem {
                    location: do_location,
                    message: format!("{rule_label}: `do` must be a list of steps, found {kind}"),
                });
            }
        };
        if raw_do_steps.is_empty() {
            return Err(Problem {
                location: do_location,
                message: format!("{rule_label}: `do` has no steps; add at least one dismiss step"),
            });
        }

        let mut do_steps = Vec::with_capacity(raw_do_steps.len());
        for (step_index, raw_step) in raw_do_steps.into_iter().enumerate() {
            let step_label = format!("{rule_label} `do` step {}", step_index + 1);
            let save_loc = raw_step.value.save.as_ref().map(|(loc, _)| *loc);
            let step = parse_step(&step_label, raw_step)?;
            if let Some(save_loc) = save_loc {
                return Err(Problem {
                    location: save_loc,
                    message: format!(
                        "{step_label}: `save` is not allowed inside `on_overlay`; an overlay handler runs opportunistically and cannot define variables for later steps"
                    ),
                });
            }
            do_steps.push(step);
        }

        let max_triggers = match map.max_triggers {
            None => DEFAULT_OVERLAY_MAX_TRIGGERS,
            Some(node) => {
                let loc = node.referenced;
                match node.value {
                    Value::Number(num) => match num.as_u64() {
                        Some(0) => {
                            return Err(Problem {
                                location: loc,
                                message: format!(
                                    "{rule_label}: `max_triggers` must be at least 1, found 0"
                                ),
                            });
                        }
                        Some(value) => usize::try_from(value).map_err(|_| Problem {
                            location: loc,
                            message: format!("{rule_label}: `max_triggers` is too large"),
                        })?,
                        None => {
                            return Err(Problem {
                                location: loc,
                                message: format!(
                                    "{rule_label}: `max_triggers` must be a positive integer, found {num}"
                                ),
                            });
                        }
                    },
                    other => {
                        return Err(Problem {
                            location: loc,
                            message: format!(
                                "{rule_label}: `max_triggers` must be a positive integer, found {}",
                                kind_name(&other)
                            ),
                        });
                    }
                }
            }
        };

        rules.push(OverlayRule {
            name,
            when,
            do_steps,
            max_triggers,
            location: rule_location,
        });
    }

    Ok(rules)
}

/// Turns the raw `observe:` mapping into observations.
///
/// Everything this function checks is visible in the file alone: the name, one
/// observer per name and a mapping of arguments. Whether the observer exists
/// and whether the arguments satisfy it needs the registry, so the runner
/// checks that and points at the locations kept here.
fn parse_observations(raw: RawObservations) -> Result<Vec<Observation>, Problem> {
    let mut observations = Vec::with_capacity(raw.entries.len());
    for (name, value) in raw.entries {
        let location = value.referenced;
        validate_observation_name(&name).map_err(|message| Problem {
            location,
            message: format!("observation `{name}`: {message}"),
        })?;

        let fields = value.value.fields;
        let (kind, args) = match fields.len() {
            1 => {
                let mut entries = fields.into_iter();
                let Some(entry) = entries.next() else {
                    return Err(Problem {
                        location,
                        message: format!(
                            "observation `{name}` must name exactly one observer such as `log.file`, found none"
                        ),
                    });
                };
                entry
            }
            0 => {
                return Err(Problem {
                    location,
                    message: format!(
                        "observation `{name}` must name exactly one observer such as `log.file`, found none"
                    ),
                });
            }
            count => {
                let kinds: Vec<String> = fields.iter().map(|(kind, _)| kind.clone()).collect();
                return Err(Problem {
                    location,
                    message: format!(
                        "observation `{name}` must name exactly one observer, found {count}: {}",
                        kinds.join(", ")
                    ),
                });
            }
        };
        if !args.value.is_object() {
            return Err(Problem {
                location: args.referenced,
                message: format!(
                    "observation `{name}`: `{kind}` takes a mapping of arguments, found {}",
                    kind_name(&args.value)
                ),
            });
        }

        observations.push(Observation {
            name,
            kind,
            args: args.value,
            location,
            args_location: args.referenced,
        });
    }
    Ok(observations)
}

/// Checks the name a case gives an observation.
///
/// The name becomes a key of every step result, which an assertion addresses as
/// `$.observed.<name>`, so it follows the same character rule as a registered
/// name and needs no bracket escaping.
pub fn validate_observation_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(
            "the name is empty; use lowercase letters, digits, `.`, `_` and `-`".to_string(),
        );
    }
    if let Some(character) = name
        .chars()
        .find(|character| !crate::core::registry::is_allowed_name_character(*character))
    {
        return Err(format!(
            "the name contains `{character}`; use only lowercase letters, digits, `.`, `_` and `-`"
        ));
    }
    Ok(())
}

/// Checks one optional classification value.
///
/// A value is used as written and never interpolated, so an empty value is
/// always a mistake rather than a reference to a variable.
fn classification(
    value: Option<String>,
    field: &str,
    location: Location,
) -> Result<Option<String>, Problem> {
    match value {
        None => Ok(None),
        Some(text) if text.trim().is_empty() => Err(Problem {
            location,
            message: format!("`{field}` is empty; give it a value or remove the field"),
        }),
        Some(text) => Ok(Some(text)),
    }
}

/// Checks the tag list: every tag needs a value and may appear only once.
fn classification_tags(tags: Vec<String>, location: Location) -> Result<Vec<String>, Problem> {
    let mut seen = BTreeSet::new();
    for tag in &tags {
        if tag.trim().is_empty() {
            return Err(Problem {
                location,
                message: "`tags` contains an empty tag; give it a value or remove it".to_string(),
            });
        }
        if !seen.insert(tag.as_str()) {
            return Err(Problem {
                location,
                message: format!("`tags` contains `{tag}` twice; keep each tag once"),
            });
        }
    }
    Ok(tags)
}

/// Checks the `covers` glob list: every pattern needs a value, compiles as a
/// glob and may appear only once; patterns are normalized to `/` separators.
fn classification_covers(covers: Vec<String>, location: Location) -> Result<Vec<String>, Problem> {
    let mut out = Vec::with_capacity(covers.len());
    let mut seen = BTreeSet::new();
    for cover in covers {
        let normalized = crate::core::filter::normalize_path(&cover);
        if normalized.is_empty() {
            return Err(Problem {
                location,
                message: "`covers` contains an empty glob; give it a value or remove it"
                    .to_string(),
            });
        }
        if !seen.insert(normalized.clone()) {
            return Err(Problem {
                location,
                message: format!("`covers` contains `{normalized}` twice; keep each glob once"),
            });
        }
        if let Err(error) = crate::core::filter::validate_glob(&normalized) {
            return Err(Problem {
                location,
                message: format!(
                    "`covers` contains invalid glob `{cover}`: {error}; use `/` separators and `*`, `?`, `**` or `[...]`"
                ),
            });
        }
        out.push(normalized);
    }
    Ok(out)
}

fn parse_step(step_label: &str, step: Spanned<RawStep>) -> Result<Step, Problem> {
    let location = step.referenced;
    let RawStep {
        mut fields,
        optional,
        retry,
        expect,
        save,
    } = step.value;

    let optional = match optional {
        None => false,
        Some(node) => match node.value {
            Value::Bool(flag) => flag,
            other => {
                return Err(Problem {
                    location: node.referenced,
                    message: format!(
                        "{step_label}: `optional` must be true or false, found {}",
                        kind_name(&other)
                    ),
                });
            }
        },
    };

    let (action, name_location, args) = match fields.len() {
        1 => {
            let Some(field) = fields.pop() else {
                return Err(Problem {
                    location,
                    message: format!("{step_label}: expected one step name"),
                });
            };
            field
        }
        0 => {
            return Err(Problem {
                location,
                message: format!(
                    "{step_label}: expected one step name such as `sample.call`, found none"
                ),
            });
        }
        count => {
            let names: Vec<String> = fields.into_iter().map(|(name, _, _)| name).collect();
            return Err(Problem {
                location,
                message: format!(
                    "{step_label}: expected exactly one step name, found {count}: {}",
                    names.join(", ")
                ),
            });
        }
    };

    if !matches!(args.value, RawArgs::Map(_)) {
        return Err(Problem {
            location: args.referenced,
            message: format!(
                "{step_label}: `{action}` takes a mapping of arguments, found {}",
                args.value.kind()
            ),
        });
    }

    let args_location = args.referenced;
    let mut arg_locations = Vec::new();
    let args = args.value.into_json("", args_location, &mut arg_locations);

    let (retry, retry_location) = match retry {
        None => (None, Location::UNKNOWN),
        Some((retry_location, node)) => (
            Some(parse_retry(step_label, retry_location, node)?),
            retry_location,
        ),
    };

    let expect = match expect {
        None => Vec::new(),
        Some(node) => parse_expectation_list(step_label, "`expect`", node)?,
    };

    let save_location = save.as_ref().map(|(location, _)| *location);
    let save = match save {
        None => Vec::new(),
        Some((_, node)) => match node.value {
            RawNodes::Map(entries) => {
                let mut saved = Vec::with_capacity(entries.len());
                for (name, value) in entries {
                    let Value::String(path) = value.value else {
                        return Err(Problem {
                            location: value.referenced,
                            message: format!(
                                "{step_label}: the `save` path for `{name}` must be a string, found {}",
                                kind_name(&value.value)
                            ),
                        });
                    };
                    validate_path(&path).map_err(|message| Problem {
                        location: value.referenced,
                        message: format!(
                            "{step_label}: the `save` path for `{name}` is invalid: {message}"
                        ),
                    })?;
                    saved.push(SavedValue { name, path });
                }
                saved
            }
            other => {
                return Err(Problem {
                    location: node.referenced,
                    message: format!(
                        "{step_label}: `save` must be a mapping of variable names to JSON paths, found {}",
                        other.kind()
                    ),
                });
            }
        },
    };

    // A skipped step never reaches its result, so a variable saved from one
    // would be undefined for every later step. Refusing the combination while
    // parsing keeps that failure out of the middle of a run.
    if optional && let Some(save_location) = save_location {
        return Err(Problem {
            location: save_location,
            message: format!(
                "{step_label}: `optional: true` cannot be combined with `save`; remove `save`, or drop `optional` so the step always sets the variable"
            ),
        });
    }

    Ok(Step {
        action,
        args,
        optional,
        retry,
        expect,
        save,
        location: name_location,
        args_location,
        retry_location,
        arg_locations,
    })
}

fn parse_expectation_list(
    step_label: &str,
    field: &str,
    node: Spanned<RawNodes>,
) -> Result<Vec<Expectation>, Problem> {
    match node.value {
        RawNodes::List(items) => {
            let mut expectations = Vec::with_capacity(items.len());
            for (position, item) in items.iter().enumerate() {
                expectations.push(parse_expectation(step_label, position + 1, item)?);
            }
            Ok(expectations)
        }
        other => Err(Problem {
            location: node.referenced,
            message: format!(
                "{step_label}: {field} must be a list of assertions, found {}",
                other.kind()
            ),
        }),
    }
}

fn parse_retry(
    step_label: &str,
    key_location: Location,
    node: Spanned<RawRetry>,
) -> Result<RetryPolicy, Problem> {
    let (until, timeout_ms, interval_ms, unknown) = match node.value {
        RawRetry::Map(map) => (map.until, map.timeout_ms, map.interval_ms, map.unknown),
        RawRetry::Other(kind) => {
            return Err(Problem {
                location: node.referenced,
                message: format!(
                    "{step_label}: `retry` must be a mapping with `until` and `timeout_ms`, found {kind}"
                ),
            });
        }
    };

    if let Some((field, location)) = unknown.into_iter().next() {
        return Err(Problem {
            location,
            message: format!(
                "{step_label}: unknown field `{field}` in `retry`; expected `until`, `timeout_ms` or `interval_ms`"
            ),
        });
    }

    let until_node = until.ok_or_else(|| Problem {
        location: key_location,
        message: format!("{step_label}: `retry` requires `until`"),
    })?;
    let until_location = until_node.referenced;
    let until = parse_expectation_list(step_label, "`retry.until`", until_node)?;
    if until.is_empty() {
        return Err(Problem {
            location: until_location,
            message: format!("{step_label}: `retry.until` must contain at least one assertion"),
        });
    }

    let timeout_node = timeout_ms.ok_or_else(|| Problem {
        location: key_location,
        message: format!("{step_label}: `retry` requires `timeout_ms`"),
    })?;
    let timeout_ms = parse_positive_ms(step_label, "timeout_ms", timeout_node)?;

    let interval_ms = match interval_ms {
        None => DEFAULT_RETRY_INTERVAL_MS,
        Some(node) => parse_positive_ms(step_label, "interval_ms", node)?,
    };

    Ok(RetryPolicy {
        until,
        timeout_ms,
        interval_ms,
    })
}

fn parse_positive_ms(step_label: &str, field: &str, node: Spanned<Value>) -> Result<u64, Problem> {
    match node.value {
        Value::Number(number) => match number.as_u64() {
            Some(0) => Err(Problem {
                location: node.referenced,
                message: format!("{step_label}: `retry.{field}` must be at least 1"),
            }),
            Some(ms) => Ok(ms),
            None => Err(Problem {
                location: node.referenced,
                message: format!(
                    "{step_label}: `retry.{field}` must be a positive integer, found {number}"
                ),
            }),
        },
        other => Err(Problem {
            location: node.referenced,
            message: format!(
                "{step_label}: `retry.{field}` must be a positive integer, found {}",
                kind_name(&other)
            ),
        }),
    }
}

const COMPARISONS: [&str; 12] = [
    "equals",
    "not_equals",
    "contains",
    "exists",
    "gt",
    "gte",
    "lt",
    "lte",
    "length",
    "matches",
    "any_matches",
    "all_match",
];

fn parse_expectation(
    step_label: &str,
    position: usize,
    item: &Spanned<Value>,
) -> Result<Expectation, Problem> {
    let location = item.referenced;
    let Value::Object(entries) = &item.value else {
        return Err(Problem {
            location,
            message: format!(
                "{step_label}: assertion {position} must be a mapping with `path` and one comparison, found {}",
                kind_name(&item.value)
            ),
        });
    };
    let mut entries = entries.clone();

    let path = match entries.remove("path") {
        Some(Value::String(path)) => path,
        Some(other) => {
            return Err(Problem {
                location,
                message: format!(
                    "{step_label}: assertion {position}: `path` must be a string, found {}",
                    kind_name(&other)
                ),
            });
        }
        None => {
            return Err(Problem {
                location,
                message: format!("{step_label}: assertion {position}: `path` is required"),
            });
        }
    };
    validate_path(&path).map_err(|message| Problem {
        location,
        message: format!(
            "{step_label}: assertion {position}: `{path}` is not a valid JSON path: {message}"
        ),
    })?;

    let mut found = Vec::new();
    for comparison in COMPARISONS {
        if let Some(value) = entries.remove(comparison) {
            found.push((comparison, value));
        }
    }
    if !entries.is_empty() {
        let unknown: Vec<String> = entries.keys().cloned().collect();
        return Err(Problem {
            location,
            message: format!(
                "{step_label}: assertion {position}: unknown field(s) {}; use one of {}",
                unknown.join(", "),
                COMPARISONS.join(", ")
            ),
        });
    }
    let (comparison, expected) = match found.len() {
        0 => {
            return Err(Problem {
                location,
                message: format!(
                    "{step_label}: assertion {position}: expected one of {}",
                    COMPARISONS.join(", ")
                ),
            });
        }
        1 => found.remove(0),
        _ => {
            let names: Vec<&str> = found.iter().map(|(name, _)| *name).collect();
            return Err(Problem {
                location,
                message: format!(
                    "{step_label}: assertion {position}: expected exactly one comparison, found {}",
                    names.join(", ")
                ),
            });
        }
    };

    let matcher = match comparison {
        "equals" => Matcher::Equals(expected),
        "not_equals" => Matcher::NotEquals(expected),
        "contains" => {
            if !expected.is_string() && !expected.is_array() {
                return Err(Problem {
                    location,
                    message: format!(
                        "{step_label}: assertion {position}: `contains` compares a string or an array, found {}; use `equals` for other values",
                        kind_name(&expected)
                    ),
                });
            }
            Matcher::Contains(expected)
        }
        "exists" => match expected {
            Value::Bool(wanted) => Matcher::Exists(wanted),
            other => {
                return Err(Problem {
                    location,
                    message: format!(
                        "{step_label}: assertion {position}: `exists` takes true or false, found {}",
                        kind_name(&other)
                    ),
                });
            }
        },
        "gt" | "gte" | "lt" | "lte" => {
            if !expected.is_number() {
                return Err(Problem {
                    location,
                    message: format!(
                        "{step_label}: assertion {position}: `{comparison}` takes a number, found {}",
                        kind_name(&expected)
                    ),
                });
            }
            match comparison {
                "gt" => Matcher::GreaterThan(expected),
                "gte" => Matcher::GreaterThanOrEqual(expected),
                "lt" => Matcher::LessThan(expected),
                _ => Matcher::LessThanOrEqual(expected),
            }
        }
        "length" => match expected.as_u64().and_then(|n| usize::try_from(n).ok()) {
            Some(len) => Matcher::Length(len),
            None => {
                let detail = if expected.is_number() {
                    expected.to_string()
                } else {
                    kind_name(&expected).to_string()
                };
                return Err(Problem {
                    location,
                    message: format!(
                        "{step_label}: assertion {position}: `length` takes a non-negative integer, found {detail}"
                    ),
                });
            }
        },
        "matches" | "any_matches" | "all_match" => match &expected {
            Value::Object(map) if map.is_empty() => {
                return Err(Problem {
                    location,
                    message: format!(
                        "{step_label}: assertion {position}: `{comparison}` requires at least one field"
                    ),
                });
            }
            Value::Object(_) => match comparison {
                "matches" => Matcher::Matches(expected),
                "any_matches" => Matcher::AnyMatches(expected),
                _ => Matcher::AllMatch(expected),
            },
            other => {
                return Err(Problem {
                    location,
                    message: format!(
                        "{step_label}: assertion {position}: `{comparison}` takes a mapping of fields, found {}",
                        kind_name(other)
                    ),
                });
            }
        },
        other => {
            return Err(Problem {
                location,
                message: format!(
                    "{step_label}: assertion {position}: `{other}` is not a comparison; use one of {}",
                    COMPARISONS.join(", ")
                ),
            });
        }
    };

    Ok(Expectation { path, matcher })
}

/// Checks that `path` is syntactically valid JSONPath.
pub(crate) fn validate_path(path: &str) -> Result<(), String> {
    Value::Null
        .query(path)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Describes a JSON value for an error message.
pub fn kind_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "a list",
        Value::Object(_) => "a mapping",
    }
}

/// A value whose `${...}` references could not be expanded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterpolateError {
    /// What is wrong and what to write instead.
    pub message: String,
    /// JSON pointer of the string that holds the failing reference, so the
    /// caller can point at the value the user has to edit.
    pub pointer: String,
}

/// Expands every `${name}` reference inside `value`.
///
/// The substitution is textual and applies to strings only, so a variable may
/// not change the type of a value. `vars` supplies the defined names; a
/// `${env:NAME}` reference reads the process environment and records its value
/// in `secrets`.
pub fn interpolate(
    value: &Value,
    vars: &BTreeMap<String, String>,
    secrets: &mut Secrets,
) -> Result<Value, InterpolateError> {
    interpolate_at(value, vars, secrets, "")
}

fn interpolate_at(
    value: &Value,
    vars: &BTreeMap<String, String>,
    secrets: &mut Secrets,
    pointer: &str,
) -> Result<Value, InterpolateError> {
    match value {
        Value::String(text) => interpolate_str(text, vars, secrets)
            .map(Value::String)
            .map_err(|message| InterpolateError {
                message,
                pointer: pointer.to_string(),
            }),
        Value::Array(items) => {
            let mut expanded = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                expanded.push(interpolate_at(
                    item,
                    vars,
                    secrets,
                    &format!("{pointer}/{index}"),
                )?);
            }
            Ok(Value::Array(expanded))
        }
        Value::Object(entries) => {
            let mut expanded = Map::new();
            for (key, item) in entries {
                expanded.insert(
                    key.clone(),
                    interpolate_at(item, vars, secrets, &child_pointer(pointer, key))?,
                );
            }
            Ok(Value::Object(expanded))
        }
        other => Ok(other.clone()),
    }
}

fn interpolate_str(
    input: &str,
    vars: &BTreeMap<String, String>,
    secrets: &mut Secrets,
) -> Result<String, String> {
    substitute(input, Some(vars), secrets)
}

/// Expands the `${env:NAME}` references of `text` and leaves every other
/// reference as written.
///
/// A variable's own value uses this: it may contain a `${name}` that only a
/// step argument resolves, so that reference must survive.
pub fn expand_env(text: &str, secrets: &mut Secrets) -> Result<String, String> {
    substitute(text, None, secrets)
}

/// Expands the environment references in a case's own `vars:` values.
///
/// The error names the variable, because the value has no line of its own by
/// the time it is expanded.
pub fn expand_vars(
    vars: &mut BTreeMap<String, String>,
    secrets: &mut Secrets,
) -> Result<(), String> {
    for (name, value) in vars.iter_mut() {
        let expanded = expand_env(value, secrets)
            .map_err(|message| format!("variable `{name}`: {message}"))?;
        *value = expanded;
    }
    Ok(())
}

/// The prefix that marks an environment variable reference.
const ENV_PREFIX: &str = "env:";

/// Replaces the `${...}` references of `input`.
///
/// `vars` supplies the defined names. With `None`, an unknown name stays as
/// written instead of being an error.
fn substitute(
    input: &str,
    vars: Option<&BTreeMap<String, String>>,
    secrets: &mut Secrets,
) -> Result<String, String> {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        output.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            return Err(format!(
                "unterminated variable reference in `{input}`; write `${{name}}`"
            ));
        };
        let name = &after[..end];
        if name.is_empty() {
            return Err(format!(
                "empty variable name in `{input}`; write `${{name}}`"
            ));
        }
        match name.strip_prefix(ENV_PREFIX) {
            Some(env_name) => output.push_str(&env_value(env_name, secrets)?),
            None => match vars.and_then(|vars| vars.get(name)) {
                Some(value) => output.push_str(value),
                None if vars.is_some() => {
                    return Err(format!(
                        "undefined variable `${{{name}}}`; define it under `vars:` or save it in an earlier step"
                    ));
                }
                None => {
                    output.push_str("${");
                    output.push_str(name);
                    output.push('}');
                }
            },
        }
        rest = &after[end + 1..];
    }
    output.push_str(rest);
    Ok(output)
}

/// Reads one environment variable and records its value as a secret.
fn env_value(name: &str, secrets: &mut Secrets) -> Result<String, String> {
    if name.is_empty() {
        return Err("empty environment variable name; write `${env:NAME}`".to_string());
    }
    if !is_env_name(name) {
        return Err(format!(
            "`{name}` is not a valid environment variable name; use letters, digits and `_`, and do not start with a digit"
        ));
    }
    match std::env::var(name) {
        Ok(value) => {
            secrets.record(&value);
            Ok(value)
        }
        Err(std::env::VarError::NotPresent) => Err(format!(
            "environment variable `{name}` is not set; set it before running"
        )),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!(
            "environment variable `{name}` is not valid UTF-8; set it to text"
        )),
    }
}

/// Whether `name` is a usable environment variable name.
fn is_env_name(name: &str) -> bool {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

/// Collects every valid environment variable name referenced as `${env:NAME}`
/// anywhere inside `value`, without reading or exposing its value.
pub fn env_references(value: &Value) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    collect_env_references(value, &mut names);
    names
}

fn collect_env_references(value: &Value, names: &mut BTreeSet<String>) {
    match value {
        Value::String(text) => {
            let mut rest = text.as_str();
            while let Some(start) = rest.find("${") {
                let after = &rest[start + 2..];
                let Some(end) = after.find('}') else {
                    break;
                };
                if let Some(name) = after[..end].strip_prefix(ENV_PREFIX)
                    && is_env_name(name)
                {
                    names.insert(name.to_string());
                }
                rest = &after[end + 1..];
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_env_references(item, names);
            }
        }
        Value::Object(entries) => {
            for item in entries.values() {
                collect_env_references(item, names);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Expands case files and directories into a sorted list of case files.
///
/// A directory is searched recursively for `.yaml` and `.yml` files. Symlinks
/// are skipped so that a link cycle cannot loop forever.
pub fn discover(inputs: &[PathBuf]) -> Result<Vec<PathBuf>, CaseError> {
    let mut files = Vec::new();
    for input in inputs {
        let metadata = std::fs::metadata(input).map_err(|error| {
            CaseError::invalid(
                input.clone(),
                format!(
                    "could not read `{}`: {error}; check that the path exists",
                    paths::display(input)
                ),
            )
        })?;
        if metadata.is_dir() {
            collect_yaml(input, &mut files)?;
        } else {
            files.push(input.clone());
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

fn collect_yaml(dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), CaseError> {
    let entries = std::fs::read_dir(dir).map_err(|error| {
        CaseError::invalid(
            dir.to_path_buf(),
            format!("could not list `{}`: {error}", paths::display(dir)),
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            CaseError::invalid(
                dir.to_path_buf(),
                format!(
                    "could not read an entry of `{}`: {error}",
                    paths::display(dir)
                ),
            )
        })?;
        let file_type = entry.file_type().map_err(|error| {
            CaseError::invalid(
                entry.path(),
                format!(
                    "could not inspect `{}`: {error}",
                    paths::display(&entry.path())
                ),
            )
        })?;
        let path = entry.path();
        if file_type.is_dir() {
            collect_yaml(&path, files)?;
        } else if file_type.is_file() && is_yaml(&path) {
            files.push(path);
        }
    }
    Ok(())
}

fn is_yaml(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("yaml") || extension.eq_ignore_ascii_case("yml")
        })
}

/// Loads a `--vars-file`: a YAML mapping of names to string, number or boolean
/// values.
///
/// The values are read the same way a case's `vars:` are, so a number or a
/// boolean becomes its text form. A problem is reported with the file and, when
/// the parser knows it, the line and column of the offending value; the caller
/// decides the exit code.
pub fn load_vars_file(path: &Path) -> Result<Vec<(String, String)>, String> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        format!(
            "could not read `{}`: {error}; check that the file exists and is UTF-8",
            paths::display(path)
        )
    })?;
    let raw: Spanned<BTreeMap<String, Spanned<Value>>> =
        serde_saphyr::from_str(&text).map_err(|error| {
            format!(
                "{}: {}",
                paths::display(path),
                parser_message(&error.to_string())
            )
        })?;

    let mut values = Vec::with_capacity(raw.value.len());
    for (name, value) in raw.value {
        let location = value.referenced;
        let text = match value.value {
            Value::String(text) => text,
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
            Value::Null => {
                return Err(vars_file_problem(
                    path,
                    &text,
                    location,
                    format!("variable `{name}` has no value; use a string, number or boolean"),
                ));
            }
            Value::Array(_) | Value::Object(_) => {
                return Err(vars_file_problem(
                    path,
                    &text,
                    location,
                    format!("variable `{name}` must be a string, number or boolean"),
                ));
            }
        };
        values.push((name, text));
    }
    Ok(values)
}

/// Renders a problem of a `--vars-file` the way a case error is rendered: the
/// file name, then the location and source snippet when there is one.
fn vars_file_problem(path: &Path, source: &str, location: Location, message: String) -> String {
    format!(
        "{}: {}",
        paths::display(path),
        Problem { location, message }.render(source)
    )
}

/// Loads and parses one single-case file.
pub fn load_file(path: &Path) -> Result<LoadedCase, CaseError> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        CaseError::invalid(
            path.to_path_buf(),
            format!(
                "could not read the case file: {error}; check the path and that the file is UTF-8"
            ),
        )
    })?;
    let case = parse(&text).map_err(|message| CaseError::invalid(path.to_path_buf(), message))?;
    Ok(LoadedCase {
        path: path.to_path_buf(),
        case,
        case_sha256: Some(crate::core::sha256::hex(text.as_bytes())),
        overridden_vars: Vec::new(),
        source_yaml: None,
        data_row: None,
    })
}

/// Loads and parses either a single-case file or a multi-case suite file
/// (`cases:` with optional `before_all` / `after_all` / `before_each` / `after_each`).
pub fn load_file_suite(path: &Path) -> Result<LoadedFile, CaseError> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        CaseError::invalid(
            path.to_path_buf(),
            format!(
                "could not read the case file: {error}; check the path and that the file is UTF-8"
            ),
        )
    })?;
    let parsed =
        parse_file(&text).map_err(|message| CaseError::invalid(path.to_path_buf(), message))?;
    let sha = Some(crate::core::sha256::hex(text.as_bytes()));
    let cases = parsed
        .cases
        .into_iter()
        .map(|case| LoadedCase {
            path: path.to_path_buf(),
            case,
            case_sha256: sha.clone(),
            overridden_vars: Vec::new(),
            source_yaml: None,
            data_row: None,
        })
        .collect();
    Ok(LoadedFile {
        path: path.to_path_buf(),
        file_vars: parsed.file_vars,
        hooks: parsed.hooks,
        cases,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case_text() -> &'static str {
        r#"
name: Example
vars:
  port: 8080
steps:
  - sample.call:
      target: "service:${port}"
    expect:
      - path: $.status
        equals: 200
    save:
      token: $.body.token
"#
    }

    #[test]
    fn parses_a_case_with_vars_expectations_and_saves() {
        let case = parse(case_text()).expect("the case must parse");

        assert_eq!(case.name, "Example");
        assert_eq!(case.vars.get("port").map(String::as_str), Some("8080"));
        assert_eq!(case.steps.len(), 1);
        assert_eq!(case.steps[0].action, "sample.call");
        assert_eq!(case.steps[0].expect.len(), 1);
        assert_eq!(case.steps[0].expect[0].matcher.comparison(), "equals");
        assert_eq!(case.steps[0].save[0].name, "token");
    }

    #[test]
    fn an_argument_key_keeps_the_spelling_it_was_written_with() {
        let case = parse(
            "name: Keys\nsteps:\n  - sample.call:\n      x: 1\n      y: 2\n      1: numeric\n",
        )
        .expect("the case must parse");

        let args = &case.steps[0].args;
        assert_eq!(args.get("x"), Some(&serde_json::json!(1)));
        assert_eq!(
            args.get("y"),
            Some(&serde_json::json!(2)),
            "a plain `y` key is the text the user wrote, not the boolean it resembles"
        );
        assert!(
            args.get("true").is_none(),
            "an unquoted `y` must not be rewritten to `true`: {args}"
        );
        assert_eq!(args.get("1"), Some(&serde_json::json!("numeric")));
    }

    #[test]
    fn a_step_is_not_optional_unless_it_says_so() {
        let case = parse("name: Example\nsteps:\n  - sample.call:\n      target: local\n")
            .expect("the case must parse");

        assert!(!case.steps[0].optional);
    }

    #[test]
    fn reads_the_optional_field_of_a_step() {
        let case = parse(
            "name: Example\nsteps:\n  - sample.call:\n      target: local\n    optional: true\n  - sample.call:\n      target: local\n    optional: false\n",
        )
        .expect("the case must parse");

        assert!(case.steps[0].optional);
        assert!(!case.steps[1].optional);
    }

    #[test]
    fn a_step_may_not_be_optional_and_save_a_variable() {
        let error = parse(&step_with(
            "    optional: true\n    save:\n      code: $.exit_code\n",
        ))
        .expect_err("the combination must be refused");

        assert!(error.contains("`optional: true`"), "got: {error}");
        assert!(error.contains("`save`"), "got: {error}");
        assert!(
            error.contains("remove"),
            "the message must say what to change, got: {error}"
        );
        assert!(
            error.starts_with("line 6 column 5: "),
            "the error must point at the `save` block, got: {error}"
        );
    }

    #[test]
    fn a_step_that_is_not_optional_may_still_save() {
        let case = parse(&step_with(
            "    optional: false\n    save:\n      code: $.exit_code\n",
        ))
        .expect("an explicit false must not be refused");

        assert!(!case.steps[0].optional);
        assert_eq!(case.steps[0].save.len(), 1);
    }

    #[test]
    fn parses_the_optional_classification() {
        let case = parse(
            "name: Example\nproject: shop\nsuite: smoke\nlayer: api\ntags:\n  - smoke\n  - fast\nsteps:\n  - sample.call:\n      target: local\n",
        )
        .expect("the case must parse");

        assert_eq!(case.project.as_deref(), Some("shop"));
        assert_eq!(case.suite.as_deref(), Some("smoke"));
        assert_eq!(case.layer.as_deref(), Some("api"));
        assert_eq!(case.tags, vec!["smoke", "fast"]);
    }

    #[test]
    fn a_case_without_classification_leaves_every_field_empty() {
        let case = parse("name: Example\nsteps:\n  - sample.call:\n      target: local\n")
            .expect("the case must parse");

        assert_eq!(case.project, None);
        assert_eq!(case.suite, None);
        assert_eq!(case.layer, None);
        assert!(case.tags.is_empty());
    }

    #[test]
    fn classification_values_are_not_interpolated() {
        let case = parse(
            "name: Example\nproject: \"${project}\"\nsteps:\n  - sample.call:\n      target: local\n",
        )
        .expect("the case must parse");

        assert_eq!(case.project.as_deref(), Some("${project}"));
    }

    #[test]
    fn rejects_a_duplicate_tag_and_names_it() {
        let error = parse(
            "name: Broken\ntags:\n  - smoke\n  - smoke\nsteps:\n  - sample.call:\n      target: local\n",
        )
        .expect_err("the case must be rejected");

        assert!(error.contains("smoke"), "got: {error}");
        assert!(error.contains("twice"), "got: {error}");
    }

    #[test]
    fn rejects_an_empty_classification_value() {
        for field in ["project", "suite", "layer"] {
            let text = format!(
                "name: Broken\n{field}: \"\"\nsteps:\n  - sample.call:\n      target: local\n"
            );
            let error = parse(&text).expect_err("the case must be rejected");

            assert!(error.contains(field), "got: {error}");
            assert!(error.contains("empty"), "got: {error}");
        }
    }

    #[test]
    fn rejects_an_empty_tag() {
        let error =
            parse("name: Broken\ntags:\n  - \"\"\nsteps:\n  - sample.call:\n      target: local\n")
                .expect_err("the case must be rejected");

        assert!(error.contains("tags"), "got: {error}");
    }

    #[test]
    fn rejects_an_unknown_top_level_field() {
        let error =
            parse("name: Broken\nnaem: typo\nsteps:\n  - sample.call:\n      target: local\n")
                .expect_err("the case must be rejected");

        assert!(error.contains("naem"), "got: {error}");
        assert!(error.contains("line 2"), "got: {error}");
        assert!(
            error.contains("observe"),
            "the accepted fields must include `observe`, got: {error}"
        );
    }

    #[test]
    fn parses_the_observe_block_in_declaration_order() {
        let case = parse(
            "name: Example\nobserve:\n  app_log:\n    log.file:\n      path: app.log\n  second:\n    log.file:\n      path: b.log\nsteps:\n  - sample.call:\n      target: local\n",
        )
        .expect("the case must parse");

        assert_eq!(case.observe.len(), 2);
        assert_eq!(case.observe[0].name, "app_log");
        assert_eq!(case.observe[0].kind, "log.file");
        assert_eq!(case.observe[0].args, serde_json::json!({"path": "app.log"}));
        assert_eq!(case.observe[1].name, "second");
        assert_eq!(case.observe[1].args, serde_json::json!({"path": "b.log"}));
    }

    #[test]
    fn an_observation_keeps_the_locations_of_its_observer_and_arguments() {
        let case = parse(
            "name: Example\nobserve:\n  app_log:\n    log.file:\n      path: app.log\nsteps:\n  - sample.call:\n      target: local\n",
        )
        .expect("the case must parse");

        assert_eq!(case.observe[0].location.line(), 4);
        assert_eq!(case.observe[0].location.column(), 5);
        assert_eq!(case.observe[0].args_location.line(), 5);
        assert_eq!(case.observe[0].args_location.column(), 7);
    }

    #[test]
    fn a_case_without_observations_has_an_empty_list() {
        let case = parse("name: Example\nsteps:\n  - sample.call:\n      target: local\n")
            .expect("the case must parse");
        assert!(case.observe.is_empty());

        let empty =
            parse("name: Example\nobserve: {}\nsteps:\n  - sample.call:\n      target: local\n")
                .expect("an empty observe block must parse");
        assert!(empty.observe.is_empty());
    }

    #[test]
    fn an_observation_names_exactly_one_observer() {
        for (body, fragment) in [
            ("  app_log: {}\n", "found none"),
            (
                "  app_log:\n    log.file: {}\n    other.watch: {}\n",
                "found 2",
            ),
        ] {
            let text = format!(
                "name: Broken\nobserve:\n{body}steps:\n  - sample.call:\n      target: local\n"
            );
            let error = parse(&text).expect_err("the case must be rejected");

            assert!(error.contains(fragment), "got: {error}");
            assert!(error.contains("app_log"), "got: {error}");
            assert!(error.starts_with("line "), "got: {error}");
        }
    }

    #[test]
    fn an_observation_needs_a_mapping_of_arguments() {
        let text = "name: Broken\nobserve:\n  app_log:\n    log.file:\nsteps:\n  - sample.call:\n      target: local\n";
        let error = parse(text).expect_err("the case must be rejected");

        assert!(error.contains("log.file"), "got: {error}");
        assert!(error.contains("mapping of arguments"), "got: {error}");
        assert!(error.contains("found null"), "got: {error}");
        assert!(error.starts_with("line 4"), "got: {error}");
    }

    #[test]
    fn an_observation_name_must_be_a_key_of_observed() {
        for (name, fragment) in [("App_log", "`A`"), ("app log", "` `"), ("", "empty")] {
            let text = format!(
                "name: Broken\nobserve:\n  \"{name}\":\n    log.file:\n      path: app.log\nsteps:\n  - sample.call:\n      target: local\n"
            );
            let error = parse(&text).expect_err("the case must be rejected");

            assert!(error.contains(fragment), "`{name}`: got: {error}");
            assert!(error.contains("lowercase letters"), "got: {error}");
        }
    }

    #[test]
    fn a_null_observe_block_is_refused_with_its_location() {
        let error =
            parse("name: Broken\nobserve:\nsteps:\n  - sample.call:\n      target: local\n")
                .expect_err("a null observe block must be refused");

        assert!(error.contains("`observe`"), "got: {error}");
        assert!(error.contains("found null"), "got: {error}");
        assert!(error.starts_with("line "), "got: {error}");
    }

    #[test]
    fn an_observe_block_that_is_not_a_mapping_is_refused_with_its_location() {
        for (value, kind) in [
            ("  - app_log\n", "found a list"),
            ("  3\n", "found a number"),
        ] {
            let text = format!(
                "name: Broken\nobserve:\n{value}steps:\n  - sample.call:\n      target: local\n"
            );
            let error = parse(&text).expect_err("the case must be rejected");

            assert!(
                error.contains("mapping of observation names"),
                "got: {error}"
            );
            assert!(error.contains(kind), "got: {error}");
            assert!(error.contains("line 3"), "got: {error}");
        }
    }

    #[test]
    fn rejects_a_step_without_a_step_name() {
        let error = parse("name: Broken\nsteps:\n  - expect: []\n").expect_err("must be rejected");

        assert!(error.contains("step 1"), "got: {error}");
    }

    #[test]
    fn rejects_a_step_with_two_step_names() {
        let error = parse(
            "name: Broken\nsteps:\n  - sample.call:\n      target: local\n    other.step: {}\n",
        )
        .expect_err("must be rejected");

        assert!(error.contains("sample.call"), "got: {error}");
        assert!(error.contains("other.step"), "got: {error}");
    }

    #[test]
    fn rejects_a_contains_comparison_against_a_number() {
        let error = parse(
            "name: Broken\nsteps:\n  - sample.call:\n      target: local\n    expect:\n      - path: $.a\n        contains: 3\n",
        )
        .expect_err("must be rejected");

        assert!(error.contains("contains"), "got: {error}");
    }

    #[test]
    fn rejects_an_invalid_json_path() {
        let error = parse(
            "name: Broken\nsteps:\n  - sample.call:\n      target: local\n    expect:\n      - path: $[\n        exists: true\n",
        )
        .expect_err("must be rejected");

        assert!(error.contains("JSON path"), "got: {error}");
    }

    #[test]
    fn interpolates_strings_and_reports_undefined_variables() {
        let vars = BTreeMap::from([("name".to_string(), "alice".to_string())]);
        let value = serde_json::json!({"who": "hi ${name}", "nested": ["${name}"]});
        let mut secrets = Secrets::new();

        let expanded = interpolate(&value, &vars, &mut secrets).expect("the value must expand");
        assert_eq!(
            expanded,
            serde_json::json!({"who": "hi alice", "nested": ["alice"]})
        );

        let error = interpolate(
            &serde_json::json!({"outer": {"inner": "${missing}"}}),
            &vars,
            &mut secrets,
        )
        .expect_err("the reference must be rejected");
        assert!(error.message.contains("missing"), "got: {error:?}");
        assert_eq!(
            error.pointer, "/outer/inner",
            "the error must name the value that holds the reference"
        );
    }

    #[test]
    fn a_variable_value_keeps_a_reference_it_cannot_resolve() {
        let mut vars = BTreeMap::from([("template".to_string(), "${later}".to_string())]);
        let mut secrets = Secrets::new();

        expand_vars(&mut vars, &mut secrets).expect("a plain reference is not an error");

        assert_eq!(vars["template"], "${later}");
    }

    #[test]
    fn an_environment_reference_is_expanded_and_recorded_as_a_secret() {
        // The test process's own environment is never changed: `PATH` is used
        // because every platform that runs these tests has it.
        let path = std::env::var("PATH").expect("the test process must have a PATH");

        let vars = BTreeMap::new();
        let mut secrets = Secrets::new();
        let expanded = interpolate(
            &serde_json::json!({"a": "${env:PATH}"}),
            &vars,
            &mut secrets,
        )
        .expect("the reference must expand");

        assert_eq!(expanded, serde_json::json!({"a": path}));
        assert_eq!(secrets.redact(&path), "***");

        let mut values = BTreeMap::from([("from_env".to_string(), "${env:PATH}".to_string())]);
        expand_vars(&mut values, &mut secrets).expect("the value must expand");
        assert_eq!(values["from_env"], path);
    }

    #[test]
    fn a_missing_environment_variable_names_itself_and_what_to_do() {
        let mut secrets = Secrets::new();
        let vars = BTreeMap::new();

        let error = interpolate(
            &serde_json::json!("${env:DA_CORE_UNIT_MISSING_5C9D}"),
            &vars,
            &mut secrets,
        )
        .expect_err("the reference must be rejected");

        assert!(
            error.message.contains("DA_CORE_UNIT_MISSING_5C9D"),
            "got: {error:?}"
        );
        assert!(
            error.message.contains("set it before running"),
            "got: {error:?}"
        );

        for (reference, fragment) in [
            ("${env:}", "empty environment variable name"),
            ("${env:9BAD}", "not a valid environment variable name"),
            ("${env:BAD-NAME}", "not a valid environment variable name"),
        ] {
            let error = interpolate(&serde_json::json!(reference), &vars, &mut secrets)
                .expect_err("the reference must be rejected");
            assert!(error.message.contains(fragment), "{reference}: {error:?}");
        }
    }

    /// A case whose first step is `cli.run` followed by `extra`.
    ///
    /// The fixed first lines keep a fixture's own line numbers predictable.
    fn step_with(extra: &str) -> String {
        format!("name: Broken\nsteps:\n  - cli.run:\n      command: da\n{extra}")
    }

    /// The typical structural mistakes of a case file and the node each one
    /// belongs to, as 1-based line and column numbers.
    fn structural_mistakes() -> Vec<(String, u64, u64, &'static str)> {
        vec![
            (
                step_with("    expect:\n      - path: $.exit_code\n        equal: 0\n"),
                6,
                9,
                "unknown field(s) equal",
            ),
            (
                step_with("    expect:\n      - equals: 0\n"),
                6,
                9,
                "`path` is required",
            ),
            (
                step_with(
                    "    expect:\n      - path: $.exit_code\n        equals: 0\n        contains: \"0\"\n",
                ),
                6,
                9,
                "expected exactly one comparison",
            ),
            (
                "name: Broken\nsteps:\n  - cli.run:\n      command: da\n    other.step: {}\n"
                    .to_string(),
                3,
                5,
                "expected exactly one step name",
            ),
            (
                step_with("    save:\n      code: 3\n"),
                6,
                13,
                "must be a string",
            ),
            (
                step_with("    expect: 3\n"),
                5,
                13,
                "`expect` must be a list of assertions",
            ),
            (
                step_with("    save: 3\n"),
                5,
                11,
                "`save` must be a mapping",
            ),
            (
                step_with("    optional: \"true\"\n"),
                5,
                15,
                "`optional` must be true or false",
            ),
            (
                step_with("    retry: 3\n"),
                5,
                12,
                "`retry` must be a mapping",
            ),
            (
                step_with("    retry:\n      until: []\n      timeout_ms: 100\n"),
                6,
                14,
                "`retry.until` must contain at least one assertion",
            ),
            (
                step_with(
                    "    retry:\n      until:\n        - path: $.a\n          equals: 1\n      timeout_ms: 0\n",
                ),
                9,
                19,
                "`retry.timeout_ms` must be at least 1",
            ),
            (
                step_with(
                    "    retry:\n      until:\n        - path: $.a\n          equals: 1\n      timeout_ms: 100\n      interval_ms: 0\n",
                ),
                10,
                20,
                "`retry.interval_ms` must be at least 1",
            ),
            (
                step_with(
                    "    retry:\n      until:\n        - path: $.a\n          equals: 1\n      timeout_ms: 100\n      extra: 1\n",
                ),
                10,
                7,
                "unknown field `extra` in `retry`",
            ),
        ]
    }

    #[test]
    fn parses_retry_with_default_and_explicit_interval() {
        let case = parse(
            "name: Retry\nsteps:\n  - sample.call:\n      target: local\n    retry:\n      until:\n        - path: $.ready\n          equals: true\n      timeout_ms: 1500\n  - sample.call:\n      target: local\n    retry:\n      until:\n        - path: $.ok\n          exists: true\n      timeout_ms: 500\n      interval_ms: 50\n",
        )
        .expect("retry must parse");

        let first = case.steps[0].retry.as_ref().expect("first retry");
        assert_eq!(first.until.len(), 1);
        assert_eq!(first.timeout_ms, 1500);
        assert_eq!(first.interval_ms, DEFAULT_RETRY_INTERVAL_MS);

        let second = case.steps[1].retry.as_ref().expect("second retry");
        assert_eq!(second.timeout_ms, 500);
        assert_eq!(second.interval_ms, 50);
    }

    #[test]
    fn rejects_retry_without_until_or_timeout_ms() {
        let missing_until = parse(&step_with("    retry:\n      timeout_ms: 100\n"))
            .expect_err("missing until must be rejected");
        assert!(
            missing_until.contains("`retry` requires `until`"),
            "got: {missing_until}"
        );

        let missing_timeout = parse(&step_with(
            "    retry:\n      until:\n        - path: $.a\n          equals: 1\n",
        ))
        .expect_err("missing timeout_ms must be rejected");
        assert!(
            missing_timeout.contains("`retry` requires `timeout_ms`"),
            "got: {missing_timeout}"
        );
    }

    #[test]
    fn a_structural_error_names_its_line_and_column_with_a_snippet() {
        for (text, line, column, fragment) in structural_mistakes() {
            let error = parse(&text).expect_err("the case must be rejected");

            assert!(
                error.starts_with(&format!("line {line} column {column}: ")),
                "the error must start with its location, got: {error}"
            );
            assert!(error.contains(fragment), "got: {error}");
            // The snippet is the one the YAML parser writes: a header naming the
            // position, the reported source line with its line number and a caret
            // under the column.
            assert!(
                error.contains(&format!(" --> <input>:{line}:{column}\n")),
                "the snippet header must name the position, got: {error}"
            );
            let source = text
                .lines()
                .nth(usize::try_from(line - 1).expect("a fixture line fits a usize"))
                .expect("the reported line must exist");
            assert!(
                error.contains(&format!("{line} | {source}\n")),
                "the snippet must quote line {line}, got: {error}"
            );
            assert!(
                error
                    .lines()
                    .any(|text| text.contains('|') && text.contains('^')),
                "the snippet must keep a caret line, got: {error}"
            );
        }
    }

    #[test]
    fn a_grammar_error_and_a_structural_error_share_the_snippet_layout() {
        let grammar = parse("name: Broken\nsteps:\n  - cli.run: [\n").expect_err("grammar error");
        let structural =
            parse(&step_with("    expect:\n      - equals: 0\n")).expect_err("structural error");

        for error in [grammar, structural] {
            assert!(error.contains(" --> <input>:"), "got: {error}");
            assert!(
                error
                    .lines()
                    .any(|text| text.contains('|') && text.contains('^')),
                "got: {error}"
            );
        }
    }

    #[test]
    fn a_variable_error_names_the_variable_line() {
        let error =
            parse("name: Broken\nvars:\n  port: [8080]\nsteps:\n  - cli.run:\n      command: da\n")
                .expect_err("the variable must be rejected");

        assert!(error.contains("port"), "got: {error}");
        assert!(error.starts_with("line 3 column 9: "), "got: {error}");
    }

    #[test]
    fn a_case_without_steps_points_at_the_document() {
        let error = parse("name: Broken\nsteps: []\n").expect_err("the case must be rejected");

        assert!(error.contains("no steps"), "got: {error}");
        assert!(error.starts_with("line 1 column 1: "), "got: {error}");
    }

    #[test]
    fn a_step_keeps_the_locations_of_its_name_and_arguments() {
        let case = parse(
            "name: Example\nsteps:\n  - sample.call:\n      target: local\n      nested:\n        - ${port}\n",
        )
        .expect("the case must parse");
        let step = &case.steps[0];

        assert_eq!(step.location.line(), 3);
        assert_eq!(step.location.column(), 5);
        assert_eq!(step.args_location.line(), 4);
        assert_eq!(step.args_location.column(), 7);
        let value = step.location_of("/nested/0");
        assert_eq!((value.line(), value.column()), (6, 11));
        assert_eq!(
            step.location_of("/missing"),
            step.args_location,
            "an unknown pointer must fall back to the arguments mapping"
        );
    }

    #[test]
    fn a_duplicate_mapping_key_names_the_key_and_what_to_do() {
        let error =
            parse("name: Broken\nsteps:\n  - sample.call:\n      params: []\n      params: []\n")
                .expect_err("the duplicate key must be rejected");

        assert!(
            !error.contains("DuplicateKeyPolicy"),
            "the message must not name a parser option, got: {error}"
        );
        assert!(error.contains("duplicate mapping key"), "got: {error}");
        assert!(error.contains("params"), "got: {error}");
        assert!(error.contains("keep each key once"), "got: {error}");
        assert!(error.starts_with("line 5 column 7: "), "got: {error}");
    }

    #[test]
    fn a_vars_file_refuses_a_duplicate_key_without_the_parser_option_name() {
        let dir =
            std::env::temp_dir().join(format!("da-core-vars-duplicate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the fixture directory");
        let path = dir.join("vars.yaml");
        std::fs::write(&path, "port: 8080\nport: 9090\n").expect("write the vars file");

        let error = load_vars_file(&path).expect_err("the duplicate key must be rejected");

        assert!(error.contains("vars.yaml"), "got: {error}");
        assert!(
            !error.contains("DuplicateKeyPolicy"),
            "the message must not name a parser option, got: {error}"
        );
        assert!(error.contains("keep each key once"), "got: {error}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discovers_yaml_files_recursively_in_order() {
        let root = std::env::temp_dir().join(format!("da-core-discover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("nested")).expect("create the fixture tree");
        std::fs::write(root.join("b.yaml"), "name: b\nsteps: []\n").expect("write b");
        std::fs::write(root.join("a.yml"), "name: a\nsteps: []\n").expect("write a");
        std::fs::write(root.join("nested/c.yaml"), "name: c\nsteps: []\n").expect("write c");
        std::fs::write(root.join("ignored.txt"), "not yaml").expect("write the ignored file");

        let files = discover(std::slice::from_ref(&root)).expect("discovery must succeed");
        let names: Vec<String> = files
            .iter()
            .map(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();

        assert_eq!(names, vec!["a.yml", "b.yaml", "c.yaml"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_vars_file_reads_strings_numbers_and_booleans_as_text() {
        let dir = std::env::temp_dir().join(format!("da-core-vars-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the fixture directory");
        let path = dir.join("vars.yaml");
        std::fs::write(
            &path,
            "name: alice\nport: 8080\nratio: 1.5\nenabled: true\ndisabled: false\n",
        )
        .expect("write the vars file");

        let values = load_vars_file(&path).expect("the vars file must load");

        assert_eq!(
            values,
            vec![
                ("disabled".to_string(), "false".to_string()),
                ("enabled".to_string(), "true".to_string()),
                ("name".to_string(), "alice".to_string()),
                ("port".to_string(), "8080".to_string()),
                ("ratio".to_string(), "1.5".to_string()),
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_vars_file_value_that_is_not_scalar_names_its_line() {
        let dir = std::env::temp_dir().join(format!("da-core-vars-type-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the fixture directory");
        let path = dir.join("vars.yaml");
        std::fs::write(&path, "name: alice\ntoken:\n  - one\n").expect("write the vars file");

        let error = load_vars_file(&path).expect_err("the value must be rejected");

        assert!(error.contains("vars.yaml"), "got: {error}");
        assert!(error.contains("token"), "got: {error}");
        assert!(error.contains("line 3 column 3: "), "got: {error}");
        assert!(
            error.contains("must be a string, number or boolean"),
            "got: {error}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_vars_file_that_is_not_a_mapping_is_reported_with_its_file() {
        let dir = std::env::temp_dir().join(format!("da-core-vars-map-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the fixture directory");
        let path = dir.join("vars.yaml");
        std::fs::write(&path, "- one\n- two\n").expect("write the vars file");

        let error = load_vars_file(&path).expect_err("the document must be rejected");

        assert!(error.contains("vars.yaml"), "got: {error}");
        assert!(error.contains("line 1"), "got: {error}");

        let missing = load_vars_file(&dir.join("nope.yaml")).expect_err("the file must be missing");
        assert!(missing.contains("nope.yaml"), "got: {missing}");
        assert!(
            missing.contains("check that the file exists"),
            "got: {missing}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_single_step_supports_case_and_envelope_formats() {
        let case_fmt = parse_single_step(
            "browser.click:\n  css: '#go'\nexpect:\n  - path: $.text\n    equals: Go\nsave:\n  btn: $.text\n",
        )
        .expect("case format must parse");
        assert_eq!(case_fmt.action, "browser.click");
        assert_eq!(case_fmt.args, serde_json::json!({"css": "#go"}));
        assert_eq!(case_fmt.expect.len(), 1);
        assert_eq!(case_fmt.save.len(), 1);

        let env_fmt = parse_single_step(
            r#"{"use":"browser.click","with":{"ref":"e1"},"expect":[{"path":"$.text","equals":"Go"}],"save":{"btn":"$.text"}}"#,
        )
        .expect("envelope format must parse");
        assert_eq!(env_fmt.action, "browser.click");
        assert_eq!(env_fmt.args, serde_json::json!({"ref": "e1"}));
        assert_eq!(env_fmt.expect.len(), 1);
        assert_eq!(env_fmt.save.len(), 1);

        let no_with =
            parse_single_step(r#"{"use":"sample.ping"}"#).expect("use without with must default");
        assert_eq!(no_with.action, "sample.ping");
        assert_eq!(no_with.args, serde_json::json!({}));

        let optional_save_err =
            parse_single_step("sample.call:\n  target: a\noptional: true\nsave:\n  id: $.id\n")
                .expect_err("single-step parser must enforce the same optional+save rule");
        assert!(
            optional_save_err.contains("step 1"),
            "got: {optional_save_err}"
        );
    }

    #[test]
    fn env_references_extracts_names_without_reading_values() {
        let value = serde_json::json!({
            "a": "${env:TOKEN_ONE}",
            "b": ["prefix-${env:SECOND_VAR}-suffix", "${plain_var}"],
            "c": { "nested": "${env:TOKEN_ONE}" }
        });
        let refs = env_references(&value);
        assert_eq!(
            refs,
            BTreeSet::from(["SECOND_VAR".to_string(), "TOKEN_ONE".to_string()])
        );
    }

    #[test]
    fn parses_optional_finally_steps_and_rejects_empty_or_non_list_finally() {
        let omitted = parse("name: No finally\nsteps:\n  - sample.call:\n      target: local\n")
            .expect("omitted finally must parse");
        assert!(omitted.finally.is_empty());

        let with_finally = parse(
            "name: With finally\nsteps:\n  - sample.call:\n      target: local\nfinally:\n  - sample.cleanup:\n      target: first\n    optional: true\n  - sample.cleanup:\n      target: second\n",
        )
        .expect("non-empty finally must parse");
        assert_eq!(with_finally.finally.len(), 2);
        assert_eq!(with_finally.finally[0].action, "sample.cleanup");
        assert!(with_finally.finally[0].optional);
        assert_eq!(with_finally.finally[1].action, "sample.cleanup");
        assert!(!with_finally.finally[1].optional);

        let empty_err = parse(
            "name: Empty finally\nsteps:\n  - sample.call:\n      target: local\nfinally: []\n",
        )
        .expect_err("empty finally list must be rejected");
        assert!(empty_err.contains("finally"), "got: {empty_err}");

        for bad in [
            "finally:\n",
            "finally: {}\n",
            "finally: \"step\"\n",
            "finally: 3\n",
        ] {
            let text =
                format!("name: Bad finally\nsteps:\n  - sample.call:\n      target: local\n{bad}");
            let error = parse(&text).expect_err("non-list finally must be rejected");
            assert!(
                error.contains("`finally` must be a list of steps"),
                "{bad:?}: got: {error}"
            );
        }

        let structural = parse(
            "name: Structural error in finally\nsteps:\n  - sample.call:\n      target: local\nfinally:\n  - sample.cleanup:\n      target: a\n    optional: true\n    save:\n      id: $.id\n",
        )
        .expect_err("finally step enforces the same step rules");
        assert!(structural.contains("finally step 1"), "got: {structural}");
    }

    #[test]
    fn parses_numeric_length_and_subset_matchers_and_rejects_bad_shapes() {
        let yaml = r#"
name: Structured assertions
steps:
  - sample.read:
      id: order
    expect:
      - path: $.total
        gt: 0
      - path: $.total
        gte: 10.5
      - path: $.discount
        lt: 100
      - path: $.discount
        lte: 50.25
      - path: $.items
        length: 2
      - path: $.summary
        matches:
          status: paid
          meta:
            source: web
      - path: $.items
        any_matches:
          sku: SKU-1
      - path: $.items
        all_match:
          in_stock: true
"#;
        let case = parse(yaml).expect("all structured matchers must parse");
        let comparisons: Vec<&str> = case.steps[0]
            .expect
            .iter()
            .map(|e| e.matcher.comparison())
            .collect();
        assert_eq!(
            comparisons,
            vec![
                "gt",
                "gte",
                "lt",
                "lte",
                "length",
                "matches",
                "any_matches",
                "all_match"
            ]
        );
        assert_eq!(case.steps[0].expect[4].matcher, Matcher::Length(2));

        let rejected = [
            ("gt: \"5\"", "`gt` takes a number"),
            ("gte: true", "`gte` takes a number"),
            ("lt: []", "`lt` takes a number"),
            ("lte: {}", "`lte` takes a number"),
            ("length: -1", "`length` takes a non-negative integer"),
            ("length: 1.5", "`length` takes a non-negative integer"),
            ("length: \"2\"", "`length` takes a non-negative integer"),
            ("matches: {}", "`matches` requires at least one field"),
            ("matches: [1]", "`matches` takes a mapping of fields"),
            (
                "any_matches: {}",
                "`any_matches` requires at least one field",
            ),
            (
                "any_matches: \"row\"",
                "`any_matches` takes a mapping of fields",
            ),
            ("all_match: {}", "`all_match` requires at least one field"),
            ("all_match: 1", "`all_match` takes a mapping of fields"),
        ];
        for (line, expected_fragment) in rejected {
            let input = format!(
                "name: Bad\nsteps:\n  - sample.read:\n      id: a\n    expect:\n      - path: $.v\n        {line}\n"
            );
            let err = parse(&input).expect_err("invalid matcher value must be rejected");
            assert!(
                err.contains(expected_fragment),
                "{line}: expected {expected_fragment:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn parses_on_overlay_rules_with_default_and_custom_max_triggers() {
        let yaml = r#"
name: Checkout with overlays
on_overlay:
  - name: promo-banner
    when:
      sample.check:
        target: promo
    do:
      - sample.dismiss:
          target: promo-close
  - name: cookie-sheet
    max_triggers: 1
    when:
      sample.check:
        target: cookie
      expect:
        - path: $.visible
          equals: true
    do:
      - sample.dismiss:
          target: cookie-accept
      - sample.wait:
          target: cookie
        optional: true
steps:
  - sample.act:
      target: submit
"#;
        let case = parse(yaml).expect("valid on_overlay case must parse");
        assert_eq!(case.on_overlay.len(), 2);
        assert_eq!(case.on_overlay[0].name, "promo-banner");
        assert_eq!(case.on_overlay[0].when.action, "sample.check");
        assert_eq!(case.on_overlay[0].do_steps.len(), 1);
        assert_eq!(
            case.on_overlay[0].max_triggers,
            DEFAULT_OVERLAY_MAX_TRIGGERS
        );
        assert_eq!(case.on_overlay[1].name, "cookie-sheet");
        assert_eq!(case.on_overlay[1].max_triggers, 1);
        assert_eq!(case.on_overlay[1].when.expect.len(), 1);
        assert_eq!(case.on_overlay[1].do_steps.len(), 2);
        assert!(case.on_overlay[1].do_steps[1].optional);
    }

    #[test]
    fn rejects_invalid_on_overlay_shapes_and_constraints() {
        let cases = [
            (
                "name: Empty\non_overlay: []\nsteps:\n  - sample.act: {}\n",
                "has no rules",
            ),
            (
                "name: NullOverlay\non_overlay:\nsteps:\n  - sample.act: {}\n",
                "must be a list of overlay rules",
            ),
            (
                "name: Map\non_overlay:\n  promo: {}\nsteps:\n  - sample.act: {}\n",
                "must be a list of overlay rules",
            ),
            (
                "name: MissingName\non_overlay:\n  - when:\n      sample.check: {}\n    do:\n      - sample.dismiss: {}\nsteps:\n  - sample.act: {}\n",
                "missing required field `name`",
            ),
            (
                "name: BlankName\non_overlay:\n  - name: \"   \"\n    when:\n      sample.check: {}\n    do:\n      - sample.dismiss: {}\nsteps:\n  - sample.act: {}\n",
                "`name` is empty",
            ),
            (
                "name: DuplicateName\non_overlay:\n  - name: promo\n    when:\n      sample.check: {}\n    do:\n      - sample.dismiss: {}\n  - name: promo\n    when:\n      sample.check: {}\n    do:\n      - sample.dismiss: {}\nsteps:\n  - sample.act: {}\n",
                "declared twice",
            ),
            (
                "name: UnknownField\non_overlay:\n  - name: promo\n    extra: 1\n    when:\n      sample.check: {}\n    do:\n      - sample.dismiss: {}\nsteps:\n  - sample.act: {}\n",
                "unknown field `extra`",
            ),
            (
                "name: OptionalWhen\non_overlay:\n  - name: promo\n    when:\n      sample.check: {}\n      optional: true\n    do:\n      - sample.dismiss: {}\nsteps:\n  - sample.act: {}\n",
                "`optional: true` is not allowed in an overlay probe",
            ),
            (
                "name: SaveInWhen\non_overlay:\n  - name: promo\n    when:\n      sample.check: {}\n      save:\n        x: $.id\n    do:\n      - sample.dismiss: {}\nsteps:\n  - sample.act: {}\n",
                "`save` is not allowed in an overlay probe",
            ),
            (
                "name: SaveInDo\non_overlay:\n  - name: promo\n    when:\n      sample.check: {}\n    do:\n      - sample.dismiss: {}\n        save:\n          x: $.id\nsteps:\n  - sample.act: {}\n",
                "`save` is not allowed inside `on_overlay`",
            ),
            (
                "name: EmptyDo\non_overlay:\n  - name: promo\n    when:\n      sample.check: {}\n    do: []\nsteps:\n  - sample.act: {}\n",
                "`do` has no steps",
            ),
            (
                "name: ZeroMax\non_overlay:\n  - name: promo\n    max_triggers: 0\n    when:\n      sample.check: {}\n    do:\n      - sample.dismiss: {}\nsteps:\n  - sample.act: {}\n",
                "`max_triggers` must be at least 1",
            ),
        ];

        for (yaml, fragment) in cases {
            let err = parse(yaml).expect_err(&format!("must reject: {yaml}"));
            assert!(
                err.contains(fragment),
                "expected {fragment:?} in error for:\n{yaml}\ngot: {err:?}"
            );
        }
    }

    #[test]
    fn covers_and_always_run_parse_normalize_and_merge_from_suite_defaults() {
        let case = parse(
            "name: C\ncovers:\n  - 'src\\orders\\**'\n  - api/schema/*.json\nalways_run: true\nsteps:\n  - sample.call: {}\n",
        )
        .expect("covers and always_run must parse");
        assert_eq!(case.covers, vec!["src/orders/**", "api/schema/*.json"]);
        assert!(case.always_run);

        let suite = parse_file(
            "name: S\ncovers: [\"src/shared/**\"]\ncases:\n  - name: inherits\n    steps: [{ sample.call: {} }]\n  - name: extends\n    covers: [\"src/extra/**\"]\n    always_run: true\n    steps: [{ sample.call: {} }]\n",
        )
        .expect("suite defaults must parse");
        assert_eq!(suite.cases[0].covers, vec!["src/shared/**"]);
        assert!(!suite.cases[0].always_run);
        assert_eq!(suite.cases[1].covers, vec!["src/shared/**", "src/extra/**"]);
        assert!(suite.cases[1].always_run);
    }

    #[test]
    fn invalid_covers_reports_empty_duplicate_and_bad_glob() {
        let cases = [
            (
                "name: C\ncovers: [\"  \"]\nsteps:\n  - sample.call: {}\n",
                "`covers` contains an empty glob",
            ),
            (
                "name: C\ncovers: [\"src/**\", \"src/**\"]\nsteps:\n  - sample.call: {}\n",
                "`covers` contains `src/**` twice",
            ),
            (
                "name: C\ncovers: [\"src/[unclosed\"]\nsteps:\n  - sample.call: {}\n",
                "`covers` contains invalid glob `src/[unclosed`",
            ),
        ];
        for (yaml, fragment) in cases {
            let err = parse(yaml).expect_err(&format!("must reject: {yaml}"));
            assert!(
                err.contains(fragment),
                "expected {fragment:?}, got: {err:?}"
            );
        }
    }
}

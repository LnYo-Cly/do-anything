//! Renders run outcomes for people and for machines.
//!
//! This is the only place the JSON report is built, and the only place result
//! text is formatted, so the two views cannot drift apart.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::core::assert::AssertionReport;
use crate::core::case::{CaseError, CaseWarning, LoadedCase};
use crate::core::filter::{Available, MatchReason};
use crate::core::paths;
use crate::core::repeat::{RepeatClassification, RepeatOutcome, RepeatReport, RepeatedCaseReport};
use crate::core::report::{
    CaseReport, CaseStatus, HookReport, Problem, RunOutcome, StepReport, StepStatus, Summary,
};
use crate::core::secrets::Secrets;
use crate::core::strength::StrengthFinding;

/// How results are rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// One line per case, assertion details on failure, then a summary line.
    Text,
    /// Exactly one JSON object.
    Json,
}

/// The text `da` writes to standard output and standard error.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rendered {
    /// Results.
    pub stdout: String,
    /// Diagnostics.
    pub stderr: String,
}

mod compare_render;
mod lint_render;
mod list_render;
mod repeat_render;
mod run_render;
mod summary_md;
mod text;

#[cfg(test)]
mod tests;

pub use self::compare_render::*;
pub use self::lint_render::*;
pub use self::list_render::*;
pub use self::repeat_render::*;
pub use self::run_render::*;
pub use self::summary_md::*;
pub(crate) use self::text::*;

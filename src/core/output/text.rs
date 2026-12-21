//! Small text helpers shared by every renderer in this module.

use super::*;

/// Picks the singular or plural form for a count.
pub(crate) fn noun(count: usize, singular: &'static str, plural: &'static str) -> &'static str {
    if count == 1 { singular } else { plural }
}

pub(crate) fn label(status: CaseStatus) -> &'static str {
    match status {
        CaseStatus::Passed => "PASS",
        CaseStatus::Failed => "FAIL",
        CaseStatus::Error => "ERROR",
    }
}

pub(crate) fn describe(assertion: &AssertionReport) -> String {
    let actual = assertion
        .actual
        .as_ref()
        .map_or_else(|| "<missing>".to_string(), compact);
    let mut line = format!(
        "{} {} {} (actual {})",
        assertion.path,
        assertion.comparison,
        compact(&assertion.expected),
        actual
    );
    if let Some(message) = &assertion.message {
        line.push_str(": ");
        line.push_str(message);
    }
    line
}

pub(crate) fn compact(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "<unprintable>".to_string())
}

pub(crate) fn millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").trim().to_string()
}

pub(crate) fn escape_md_cell(text: &str) -> String {
    text.replace(['\r', '\n'], " ").replace('|', "\\|")
}

pub(crate) fn escape_md_link(href: &str) -> String {
    href.replace(' ', "%20")
        .replace('(', "%28")
        .replace(')', "%29")
}

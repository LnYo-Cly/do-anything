//! Domain-neutral expectations over a step's JSON result.

use std::cmp::Ordering;

use jsonpath_rust::JsonPath;
use serde_json::Value;

use crate::core::case::{Expectation, Matcher, kind_name};

/// The outcome of one expectation.
#[derive(Debug, Clone, PartialEq)]
pub struct AssertionReport {
    /// JSON path that was evaluated.
    pub path: String,
    /// Comparison name, for example `equals`.
    pub comparison: String,
    /// Expected value.
    pub expected: Value,
    /// Selected value, or `None` when the path matched nothing.
    pub actual: Option<Value>,
    /// Whether the expectation passed.
    pub passed: bool,
    /// Extra detail when the comparison could not be made.
    pub message: Option<String>,
}

/// Evaluates one expectation against a step result.
pub fn evaluate(expectation: &Expectation, result: &Value) -> AssertionReport {
    let mut report = AssertionReport {
        path: expectation.path.clone(),
        comparison: expectation.matcher.comparison().to_string(),
        expected: expectation.matcher.expected(),
        actual: None,
        passed: false,
        message: None,
    };

    let selected = match result.query(&expectation.path) {
        Ok(values) => values,
        Err(error) => {
            report.message = Some(format!("the JSON path could not be evaluated: {error}"));
            return report;
        }
    };
    report.actual = selected.first().map(|value| (*value).clone());

    // Comparisons other than `exists` need exactly one selected value; a path
    // that matches nothing is reported instead of silently comparing null.
    let single = if selected.len() == 1 {
        Some(selected[0].clone())
    } else {
        None
    };

    match &expectation.matcher {
        Matcher::Exists(wanted) => {
            report.passed = if *wanted {
                !selected.is_empty()
            } else {
                selected.is_empty()
            };
        }
        Matcher::Equals(wanted) => match &single {
            Some(actual) => report.passed = actual == wanted,
            None => report.message = Some(match_count(selected.len())),
        },
        Matcher::NotEquals(wanted) => match &single {
            Some(actual) => report.passed = actual != wanted,
            None => report.message = Some(match_count(selected.len())),
        },
        Matcher::Contains(wanted) => match &single {
            Some(Value::String(actual)) => match wanted {
                Value::String(needle) => report.passed = actual.contains(needle.as_str()),
                other => {
                    report.message = Some(format!(
                        "`contains` needs a string to look for in a string, found {}",
                        kind_name(other)
                    ));
                }
            },
            Some(Value::Array(items)) => {
                report.passed = items.iter().any(|item| item == wanted);
            }
            Some(other) => {
                report.message = Some(format!(
                    "`contains` needs a string or a list, found {}",
                    kind_name(other)
                ));
            }
            None => report.message = Some(match_count(selected.len())),
        },
        Matcher::GreaterThan(wanted)
        | Matcher::GreaterThanOrEqual(wanted)
        | Matcher::LessThan(wanted)
        | Matcher::LessThanOrEqual(wanted) => {
            let cmp_name = expectation.matcher.comparison();
            match &single {
                Some(actual) if !actual.is_number() => {
                    report.message = Some(format!(
                        "`{cmp_name}` needs a number, found {}",
                        kind_name(actual)
                    ));
                }
                Some(actual) => match compare_json_numbers(actual, wanted) {
                    Some(ord) => {
                        report.passed = match &expectation.matcher {
                            Matcher::GreaterThan(_) => ord == Ordering::Greater,
                            Matcher::GreaterThanOrEqual(_) => {
                                matches!(ord, Ordering::Greater | Ordering::Equal)
                            }
                            Matcher::LessThan(_) => ord == Ordering::Less,
                            Matcher::LessThanOrEqual(_) => {
                                matches!(ord, Ordering::Less | Ordering::Equal)
                            }
                            _ => false,
                        };
                    }
                    None => {
                        report.message = Some(format!(
                            "`{cmp_name}` expected a number, found {}",
                            kind_name(wanted)
                        ));
                    }
                },
                None => report.message = Some(match_count(selected.len())),
            }
        }
        Matcher::Length(wanted) => match &single {
            Some(Value::Array(items)) => {
                let actual_len = items.len();
                report.passed = actual_len == *wanted;
                if !report.passed {
                    report.message = Some(format!("expected length {wanted}, found {actual_len}"));
                }
            }
            Some(Value::Object(map)) => {
                let actual_len = map.len();
                report.passed = actual_len == *wanted;
                if !report.passed {
                    report.message = Some(format!("expected length {wanted}, found {actual_len}"));
                }
            }
            Some(Value::String(text)) => {
                let actual_len = text.chars().count();
                report.passed = actual_len == *wanted;
                if !report.passed {
                    report.message = Some(format!("expected length {wanted}, found {actual_len}"));
                }
            }
            Some(other) => {
                report.message = Some(format!(
                    "`length` needs a list, a mapping or a string, found {}",
                    kind_name(other)
                ));
            }
            None => report.message = Some(match_count(selected.len())),
        },
        Matcher::Matches(wanted) => match &single {
            Some(actual @ Value::Object(_)) if wanted.is_object() => {
                if json_matches_subset(actual, wanted) {
                    report.passed = true;
                } else {
                    report.message = Some(describe_subset_mismatch(actual, wanted));
                }
            }
            Some(Value::Object(_)) => {
                report.message = Some(format!(
                    "`matches` expected a mapping of fields, found {}",
                    kind_name(wanted)
                ));
            }
            Some(other) => {
                report.message = Some(format!(
                    "`matches` needs a mapping, found {}",
                    kind_name(other)
                ));
            }
            None => report.message = Some(match_count(selected.len())),
        },
        Matcher::AnyMatches(wanted) => match &single {
            Some(Value::Array(items)) if wanted.is_object() => {
                report.passed = items
                    .iter()
                    .any(|item| item.is_object() && json_matches_subset(item, wanted));
                if !report.passed {
                    report.message = Some(if items.is_empty() {
                        "list is empty; no item matched".to_string()
                    } else {
                        format!("no item out of {} matched the expected fields", items.len())
                    });
                }
            }
            Some(Value::Array(_)) => {
                report.message = Some(format!(
                    "`any_matches` expected a mapping of fields, found {}",
                    kind_name(wanted)
                ));
            }
            Some(other) => {
                report.message = Some(format!(
                    "`any_matches` needs a list, found {}",
                    kind_name(other)
                ));
            }
            None => report.message = Some(match_count(selected.len())),
        },
        Matcher::AllMatch(wanted) => match &single {
            Some(Value::Array(items)) if wanted.is_object() => {
                if items.is_empty() {
                    report.message =
                        Some("`all_match` requires a non-empty list, found 0 items".to_string());
                } else {
                    let mut failure = None;
                    for (idx, item) in items.iter().enumerate() {
                        if !item.is_object() {
                            failure = Some(format!(
                                "item {idx} is {}, expected a mapping",
                                kind_name(item)
                            ));
                            break;
                        }
                        if !json_matches_subset(item, wanted) {
                            failure = Some(format!(
                                "item {idx}: {}",
                                describe_subset_mismatch(item, wanted)
                            ));
                            break;
                        }
                    }
                    if let Some(detail) = failure {
                        report.message = Some(detail);
                    } else {
                        report.passed = true;
                    }
                }
            }
            Some(Value::Array(_)) => {
                report.message = Some(format!(
                    "`all_match` expected a mapping of fields, found {}",
                    kind_name(wanted)
                ));
            }
            Some(other) => {
                report.message = Some(format!(
                    "`all_match` needs a list, found {}",
                    kind_name(other)
                ));
            }
            None => report.message = Some(match_count(selected.len())),
        },
    }

    report
}

/// Losslessly compares two JSON numbers, including 64-bit integers against
/// floating-point numbers. Returns `None` if either value is not a finite number.
pub(crate) fn compare_json_numbers(actual: &Value, expected: &Value) -> Option<Ordering> {
    let (Value::Number(lhs), Value::Number(rhs)) = (actual, expected) else {
        return None;
    };
    if let (Some(a), Some(b)) = (lhs.as_i64(), rhs.as_i64()) {
        return Some(a.cmp(&b));
    }
    if let (Some(a), Some(b)) = (lhs.as_u64(), rhs.as_u64()) {
        return Some(a.cmp(&b));
    }
    if let (Some(a), Some(b)) = (lhs.as_i64(), rhs.as_u64()) {
        return Some(i128::from(a).cmp(&i128::from(b)));
    }
    if let (Some(a), Some(b)) = (lhs.as_u64(), rhs.as_i64()) {
        return Some(i128::from(a).cmp(&i128::from(b)));
    }
    if let Some(a) = lhs
        .as_i64()
        .map(i128::from)
        .or_else(|| lhs.as_u64().map(i128::from))
        && let Some(b) = rhs.as_f64()
    {
        return cmp_i128_f64(a, b);
    }
    if let Some(a) = lhs.as_f64()
        && let Some(b) = rhs
            .as_i64()
            .map(i128::from)
            .or_else(|| rhs.as_u64().map(i128::from))
    {
        return cmp_i128_f64(b, a).map(Ordering::reverse);
    }
    lhs.as_f64()?.partial_cmp(&rhs.as_f64()?)
}

fn cmp_i128_f64(int: i128, float: f64) -> Option<Ordering> {
    if float.is_nan() {
        return None;
    }
    // 2^127 is the exact upper boundary where `float.trunc() as i128` would overflow.
    const TWO_POW_127: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;
    if float >= TWO_POW_127 {
        return Some(Ordering::Less);
    }
    if float < -TWO_POW_127 {
        return Some(Ordering::Greater);
    }
    let trunc = float.trunc();
    let trunc_int = trunc as i128;
    match int.cmp(&trunc_int) {
        Ordering::Equal => {
            let frac = float - trunc;
            if frac > 0.0 {
                Some(Ordering::Less)
            } else if frac < 0.0 {
                Some(Ordering::Greater)
            } else {
                Some(Ordering::Equal)
            }
        }
        non_eq => Some(non_eq),
    }
}

fn json_matches_subset(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Object(actual_map), Value::Object(expected_map)) => {
            expected_map.iter().all(|(key, expected_val)| {
                actual_map
                    .get(key)
                    .is_some_and(|actual_val| json_matches_subset(actual_val, expected_val))
            })
        }
        (Value::Number(_), Value::Number(_)) => {
            compare_json_numbers(actual, expected) == Some(Ordering::Equal)
        }
        _ => actual == expected,
    }
}

fn describe_subset_mismatch(actual: &Value, expected: &Value) -> String {
    describe_subset_mismatch_at(actual, expected, "")
        .unwrap_or_else(|| "mapping did not match".to_string())
}

fn describe_subset_mismatch_at(actual: &Value, expected: &Value, prefix: &str) -> Option<String> {
    if let (Value::Object(actual_map), Value::Object(expected_map)) = (actual, expected) {
        for (key, expected_val) in expected_map {
            let field = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            let Some(actual_val) = actual_map.get(key) else {
                return Some(format!("missing field `{field}`"));
            };
            if let Some(detail) = describe_subset_mismatch_at(actual_val, expected_val, &field) {
                return Some(detail);
            }
        }
        None
    } else if json_matches_subset(actual, expected) {
        None
    } else {
        Some(format!(
            "field `{prefix}`: expected {expected}, found {actual}"
        ))
    }
}

fn match_count(len: usize) -> String {
    if len == 0 {
        "the path matched no value".to_string()
    } else {
        format!("the path matched {len} values, expected one")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expectation(path: &str, matcher: Matcher) -> Expectation {
        Expectation {
            path: path.to_string(),
            matcher,
        }
    }

    fn result() -> Value {
        serde_json::json!({
            "status": 200,
            "body": {"name": "alice", "tags": ["admin", "beta"], "count": 2},
        })
    }

    #[test]
    fn equals_compares_the_selected_value() {
        let report = evaluate(
            &expectation("$.status", Matcher::Equals(Value::from(200))),
            &result(),
        );

        assert!(report.passed);
        assert_eq!(report.actual, Some(Value::from(200)));
        assert_eq!(report.comparison, "equals");
    }

    #[test]
    fn equals_fails_when_the_path_matches_nothing() {
        let report = evaluate(
            &expectation("$.body.missing", Matcher::Equals(Value::from(1))),
            &result(),
        );

        assert!(!report.passed);
        assert_eq!(report.actual, None);
        assert!(
            report
                .message
                .as_deref()
                .is_some_and(|message| message.contains("no value")),
            "got: {report:?}"
        );
    }

    #[test]
    fn not_equals_is_the_inverse_of_equals() {
        let report = evaluate(
            &expectation("$.status", Matcher::NotEquals(Value::from(500))),
            &result(),
        );

        assert!(report.passed);
    }

    #[test]
    fn contains_checks_substrings_and_list_members() {
        let substring = evaluate(
            &expectation("$.body.name", Matcher::Contains(Value::from("lic"))),
            &result(),
        );
        assert!(substring.passed);

        let member = evaluate(
            &expectation("$.body.tags", Matcher::Contains(Value::from("admin"))),
            &result(),
        );
        assert!(member.passed);

        let missing = evaluate(
            &expectation("$.body.tags", Matcher::Contains(Value::from("owner"))),
            &result(),
        );
        assert!(!missing.passed);
    }

    #[test]
    fn contains_reports_a_value_it_cannot_search() {
        let report = evaluate(
            &expectation("$.body.count", Matcher::Contains(Value::from(2))),
            &result(),
        );

        assert!(!report.passed);
        assert!(
            report
                .message
                .as_deref()
                .is_some_and(|message| message.contains("a number")),
            "got: {report:?}"
        );
    }

    #[test]
    fn exists_tests_presence_in_both_directions() {
        let present = evaluate(
            &expectation("$.body.name", Matcher::Exists(true)),
            &result(),
        );
        assert!(present.passed);

        let absent = evaluate(
            &expectation("$.body.missing", Matcher::Exists(false)),
            &result(),
        );
        assert!(absent.passed);

        let wrong = evaluate(
            &expectation("$.body.name", Matcher::Exists(false)),
            &result(),
        );
        assert!(!wrong.passed);
    }

    #[test]
    fn numeric_matchers_compare_integers_floats_and_large_integers_losslessly() {
        let data = serde_json::json!({
            "count": 10,
            "price": 19.5,
            "big": 9_007_199_254_740_993_i64,
            "neg": -5,
            "label": "10",
        });

        assert!(
            evaluate(
                &expectation("$.count", Matcher::GreaterThan(serde_json::json!(9))),
                &data
            )
            .passed
        );
        assert!(
            !evaluate(
                &expectation("$.count", Matcher::GreaterThan(serde_json::json!(10))),
                &data
            )
            .passed
        );
        assert!(
            evaluate(
                &expectation(
                    "$.count",
                    Matcher::GreaterThanOrEqual(serde_json::json!(10.0))
                ),
                &data
            )
            .passed
        );
        assert!(
            evaluate(
                &expectation("$.price", Matcher::LessThan(serde_json::json!(20))),
                &data
            )
            .passed
        );
        assert!(
            evaluate(
                &expectation("$.price", Matcher::LessThanOrEqual(serde_json::json!(19.5))),
                &data
            )
            .passed
        );
        assert!(
            !evaluate(
                &expectation("$.price", Matcher::LessThan(serde_json::json!(19.5))),
                &data
            )
            .passed
        );
        // 2^53 + 1 must still compare strictly greater than 2^53 represented as f64.
        assert!(
            evaluate(
                &expectation(
                    "$.big",
                    Matcher::GreaterThan(serde_json::json!(9_007_199_254_740_992.0))
                ),
                &data
            )
            .passed
        );
        assert!(
            evaluate(
                &expectation("$.neg", Matcher::GreaterThan(serde_json::json!(-5.5))),
                &data
            )
            .passed
        );

        let wrong_type = evaluate(
            &expectation("$.label", Matcher::GreaterThan(serde_json::json!(5))),
            &data,
        );
        assert!(!wrong_type.passed);
        assert!(
            wrong_type
                .message
                .as_deref()
                .is_some_and(|m| m.contains("`gt` needs a number, found a string")),
            "got: {wrong_type:?}"
        );
    }

    #[test]
    fn length_checks_lists_mappings_and_unicode_strings() {
        let data = serde_json::json!({
            "rows": [1, 2, 3],
            "obj": {"a": 1, "b": 2},
            "word": "héllo",
            "num": 42,
        });

        assert!(evaluate(&expectation("$.rows", Matcher::Length(3)), &data).passed);
        assert!(evaluate(&expectation("$.obj", Matcher::Length(2)), &data).passed);
        assert!(evaluate(&expectation("$.word", Matcher::Length(5)), &data).passed);

        let wrong_len = evaluate(&expectation("$.rows", Matcher::Length(2)), &data);
        assert!(!wrong_len.passed);
        assert_eq!(
            wrong_len.message.as_deref(),
            Some("expected length 2, found 3")
        );

        let wrong_type = evaluate(&expectation("$.num", Matcher::Length(2)), &data);
        assert!(!wrong_type.passed);
        assert!(
            wrong_type
                .message
                .as_deref()
                .is_some_and(|m| m.contains("`length` needs a list, a mapping or a string")),
            "got: {wrong_type:?}"
        );
    }

    #[test]
    fn matches_checks_recursive_object_subsets_and_reports_mismatch_field() {
        let data = serde_json::json!({
            "order": {
                "id": 99,
                "status": "paid",
                "amount": 10.0,
                "created_at": "2026-12-06T00:00:00Z",
                "meta": {"source": "web", "trace": "abc"}
            }
        });

        let ok = evaluate(
            &expectation(
                "$.order",
                Matcher::Matches(serde_json::json!({
                    "status": "paid",
                    "amount": 10,
                    "meta": {"source": "web"}
                })),
            ),
            &data,
        );
        assert!(ok.passed, "got: {ok:?}");

        let wrong_value = evaluate(
            &expectation(
                "$.order",
                Matcher::Matches(serde_json::json!({"meta": {"source": "mobile"}})),
            ),
            &data,
        );
        assert!(!wrong_value.passed);
        assert!(
            wrong_value
                .message
                .as_deref()
                .is_some_and(|m| m.contains("meta.source")),
            "got: {wrong_value:?}"
        );

        let missing = evaluate(
            &expectation(
                "$.order",
                Matcher::Matches(serde_json::json!({"currency": "USD"})),
            ),
            &data,
        );
        assert!(!missing.passed);
        assert_eq!(missing.message.as_deref(), Some("missing field `currency`"));
    }

    #[test]
    fn any_matches_and_all_match_handle_collections_and_reject_empty_all_match() {
        let data = serde_json::json!({
            "rows": [
                {"id": 1, "status": "paid", "currency": "USD"},
                {"id": 2, "status": "pending", "currency": "USD"}
            ],
            "empty": [],
            "scalars": [1, 2]
        });

        assert!(
            evaluate(
                &expectation(
                    "$.rows",
                    Matcher::AnyMatches(serde_json::json!({"id": 2, "status": "pending"}))
                ),
                &data
            )
            .passed
        );
        let no_match = evaluate(
            &expectation(
                "$.rows",
                Matcher::AnyMatches(serde_json::json!({"status": "refunded"})),
            ),
            &data,
        );
        assert!(!no_match.passed);
        assert!(
            no_match
                .message
                .as_deref()
                .is_some_and(|m| m.contains("no item out of 2")),
            "got: {no_match:?}"
        );

        assert!(
            evaluate(
                &expectation(
                    "$.rows",
                    Matcher::AllMatch(serde_json::json!({"currency": "USD"}))
                ),
                &data
            )
            .passed
        );
        let second_bad = evaluate(
            &expectation(
                "$.rows",
                Matcher::AllMatch(serde_json::json!({"status": "paid"})),
            ),
            &data,
        );
        assert!(!second_bad.passed);
        assert!(
            second_bad
                .message
                .as_deref()
                .is_some_and(|m| m.contains("item 1:") && m.contains("status")),
            "got: {second_bad:?}"
        );

        let empty_all = evaluate(
            &expectation(
                "$.empty",
                Matcher::AllMatch(serde_json::json!({"status": "paid"})),
            ),
            &data,
        );
        assert!(!empty_all.passed);
        assert!(
            empty_all
                .message
                .as_deref()
                .is_some_and(|m| m.contains("non-empty list")),
            "got: {empty_all:?}"
        );

        let scalar_all = evaluate(
            &expectation("$.scalars", Matcher::AllMatch(serde_json::json!({"id": 1}))),
            &data,
        );
        assert!(!scalar_all.passed);
        assert!(
            scalar_all
                .message
                .as_deref()
                .is_some_and(|m| m.contains("item 0 is a number")),
            "got: {scalar_all:?}"
        );
    }
}

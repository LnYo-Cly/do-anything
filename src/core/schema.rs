//! JSON Schema for the case file format.
//!
//! The schema mirrors the rules `case::parse` enforces: the top level has
//! exactly `name`, the four classification fields, `vars`, `observe`,
//! `steps` and optional `finally`; a step carries exactly one registered step name plus optional
//! `optional`, `retry`, `expect` and `save`, and a `save` needs a step that is
//! not optional; an observation carries exactly one registered observer plus
//! its arguments; and every assertion uses one of the supported comparisons. Step
//! and observer argument schemas come from the registry, so a declared schema
//! and the exported schema cannot drift apart.

use serde_json::{Map, Value, json};

use crate::core::case::{DEFAULT_OVERLAY_MAX_TRIGGERS, DEFAULT_RETRY_INTERVAL_MS};
use crate::core::registry::{ObserverRef, Registry, StepRef};

/// Builds a JSON Schema for one case file.
///
/// The schema is a draft 2020-12 document. It describes the shape of a case but
/// not the values that only the parser can check, such as whether a JSON path
/// is syntactically valid or whether a variable is defined.
pub fn case_schema(registry: &Registry) -> Value {
    let mut definitions = Map::new();
    definitions.insert("expect".to_string(), expectation_schema());
    definitions.insert("retry".to_string(), retry_schema());
    definitions.insert("save".to_string(), save_schema());

    let mut branches = Vec::new();
    for name in registry.names() {
        let Some(definition) = registry.get(name) else {
            continue;
        };
        definitions.insert(name.to_string(), step_arguments_schema(&definition));
        branches.push(step_branch(name));
    }

    // An empty `oneOf` is not a valid schema, and a build without registered
    // steps must still produce a legal document. `false` accepts no step,
    // which is exactly what `da run` does with no driver.
    let (step_items, overlay_items) = if branches.is_empty() {
        (Value::Bool(false), Value::Bool(false))
    } else {
        let items = json!({ "oneOf": branches });
        definitions.insert("overlay_rule".to_string(), overlay_rule_schema(&items));
        (items, json!({ "$ref": "#/$defs/overlay_rule" }))
    };

    let mut observer_branches = Vec::new();
    for name in registry.observer_names() {
        let Some(definition) = registry.observer(name) else {
            continue;
        };
        definitions.insert(name.to_string(), observer_arguments_schema(&definition));
        observer_branches.push(observation_branch(name));
    }

    // A build without observers accepts an empty `observe:` block but no
    // observation, for the same reason as the step list above.
    let observation_items = if observer_branches.is_empty() {
        Value::Bool(false)
    } else {
        json!({ "oneOf": observer_branches })
    };

    let single_case_properties = json!({
        "name": {
            // The parser reads the name as text and accepts a YAML
            // string, number or boolean scalar there.
            "type": ["string", "number", "boolean"],
            "description": "Human-readable case name shown in reports."
        },
        "project": {
            "type": "string",
            "pattern": "\\S",
            "description": "Project the case belongs to. Select it with `--project`."
        },
        "suite": {
            "type": "string",
            "pattern": "\\S",
            "description": "Suite the case belongs to. Select it with `--suite`."
        },
        "layer": {
            "type": "string",
            "pattern": "\\S",
            "description": "Free-form layer of the case, for example `unit`, `api`, `cli`, `ui`, `integration`, `e2e` or `db`. Select it with `--layer`."
        },
        "tags": {
            "type": "array",
            "description": "Tags of the case. Select them with `--tag` and exclude them with `--skip-tag`.",
            "uniqueItems": true,
            "items": {
                "type": "string",
                "pattern": "\\S"
            }
        },
        "covers": {
            "type": "array",
            "description": "Repository path globs (`/` separators, `*`, `?`, `**`, `[...]`) this case covers for changed-file selection with `--changed-file` or `--changed-files-from`. Duplicates are a case error.",
            "uniqueItems": true,
            "items": {
                "type": "string",
                "minLength": 1,
                "pattern": "\\S"
            }
        },
        "always_run": {
            "type": "boolean",
            "description": "Keep this case selected whenever a changed-file filter is active, even when no `covers` glob matches."
        },
        "vars": {
            "type": "object",
            "description": "Variables available to every step as ${name}. Values are converted to text.",
            "additionalProperties": {
                "type": ["string", "number", "boolean"]
            }
        },
        "observe": {
            "type": "object",
            "description": "Observations collected around every step. Each entry names one observer and its arguments; its collected value appears in the step result as `observed.<name>`.",
            "propertyNames": {
                "pattern": "^[a-z0-9._-]+$",
                "description": "The name becomes a key of `observed`, so it uses lowercase letters, digits, `.`, `_` and `-`."
            },
            "additionalProperties": observation_items
        },
        "on_overlay": {
            "type": "array",
            "description": "Reactive overlay-dismissal rules evaluated only when a main step fails with an execution or timeout error.",
            "minItems": 1,
            "items": overlay_items
        },
        "steps": {
            "type": "array",
            "description": "Steps executed in order until one fails.",
            "minItems": 1,
            "items": step_items.clone()
        },
        "finally": {
            "type": "array",
            "description": "Cleanup steps executed in order after `steps`, before sessions close.",
            "minItems": 1,
            "items": step_items.clone()
        }
    });

    let mut top_properties = single_case_properties
        .as_object()
        .cloned()
        .unwrap_or_default();
    for (hook_field, desc) in [
        (
            "before_all",
            "Lifecycle hook steps executed once before any case in `cases:` runs.",
        ),
        (
            "after_all",
            "Lifecycle cleanup steps executed once after all cases in `cases:` finish (even on failure, timeout, `--bail`, or interruption).",
        ),
        (
            "before_each",
            "Lifecycle hook steps executed before each case in `cases:`, inside that case's isolated sessions.",
        ),
        (
            "after_each",
            "Lifecycle cleanup steps executed after each case's `finally:`, inside that case's isolated sessions.",
        ),
    ] {
        top_properties.insert(
            hook_field.to_string(),
            json!({
                "type": "array",
                "description": desc,
                "minItems": 1,
                "items": step_items.clone()
            }),
        );
    }
    top_properties.insert(
        "cases".to_string(),
        json!({
            "type": "array",
            "description": "Cases executed as part of this multi-case suite file.",
            "minItems": 1,
            "items": {
                "type": "object",
                "additionalProperties": false,
                "required": ["name", "steps"],
                "properties": single_case_properties
            }
        }),
    );

    json!({
        "$schema": crate::CASE_SCHEMA_DIALECT,
        "title": "da case file",
        "description": "A declarative test case (with `name` and `steps`) or multi-case suite file (with `cases` and optional `before_all` / `after_all` / `before_each` / `after_each` lifecycle hooks).",
        "type": "object",
        "additionalProperties": false,
        "properties": Value::Object(top_properties),
        "oneOf": [
            {
                "required": ["name", "steps"],
                "not": {
                    "anyOf": [
                        {"required": ["cases"]},
                        {"required": ["before_all"]},
                        {"required": ["after_all"]},
                        {"required": ["before_each"]},
                        {"required": ["after_each"]}
                    ]
                }
            },
            {
                "required": ["cases"],
                "not": {
                    "anyOf": [
                        {"required": ["steps"]},
                        {"required": ["finally"]}
                    ]
                }
            }
        ],
        "$defs": Value::Object(definitions)
    })
}

/// One allowed shape of a step: exactly one step name plus `optional`,
/// `retry`, `expect` and `save`.
fn step_branch(name: &str) -> Value {
    let mut properties = Map::new();
    properties.insert(
        name.to_string(),
        json!({ "$ref": format!("#/$defs/{name}") }),
    );
    properties.insert(
        "optional".to_string(),
        json!({
            "type": "boolean",
            "description": "Skips the step instead of stopping the case when it fails an assertion, cannot finish or times out."
        }),
    );
    properties.insert("retry".to_string(), json!({ "$ref": "#/$defs/retry" }));
    properties.insert("expect".to_string(), json!({ "$ref": "#/$defs/expect" }));
    properties.insert("save".to_string(), json!({ "$ref": "#/$defs/save" }));

    json!({
        "type": "object",
        "description": format!("A step that runs `{name}`."),
        "additionalProperties": false,
        "required": [name],
        // A skipped optional step never reaches its result, so the parser
        // refuses to save a variable from one. Expressing that here keeps
        // `da schema` from accepting a case `da lint` rejects. An explicit
        // `optional: false` still saves, because the step always runs.
        "not": {
            "required": ["optional", "save"],
            "properties": {"optional": {"const": true}}
        },
        "properties": Value::Object(properties)
    })
}

/// One allowed shape of an observation: exactly one observer and its arguments.
fn observation_branch(name: &str) -> Value {
    let mut properties = Map::new();
    properties.insert(
        name.to_string(),
        json!({ "$ref": format!("#/$defs/{name}") }),
    );

    json!({
        "type": "object",
        "description": format!("An observation that uses `{name}`."),
        "additionalProperties": false,
        "required": [name],
        "properties": Value::Object(properties)
    })
}

/// Schema for one reactive `on_overlay` rule.
fn overlay_rule_schema(step_items: &Value) -> Value {
    let when_schema = if step_items == &Value::Bool(false) {
        Value::Bool(false)
    } else {
        json!({
            "description": "Probe step checked when a main step fails with execution or timeout. Must not use `save` or `optional: true`.",
            "allOf": [
                step_items.clone(),
                { "not": { "required": ["save"] } },
                {
                    "not": {
                        "required": ["optional"],
                        "properties": { "optional": { "const": true } }
                    }
                }
            ]
        })
    };
    let do_step_schema = if step_items == &Value::Bool(false) {
        Value::Bool(false)
    } else {
        json!({
            "description": "Dismiss step executed when `when` matches. Must not use `save`.",
            "allOf": [
                step_items.clone(),
                { "not": { "required": ["save"] } }
            ]
        })
    };

    json!({
        "type": "object",
        "description": "One reactive overlay-dismissal rule: probe with `when` and dismiss with `do`.",
        "additionalProperties": false,
        "required": ["name", "when", "do"],
        "properties": {
            "name": {
                "type": "string",
                "pattern": "\\S",
                "description": "Unique human-readable rule name shown in reports."
            },
            "when": when_schema,
            "do": {
                "type": "array",
                "description": "Dismiss steps executed in order when `when` matches.",
                "minItems": 1,
                "items": do_step_schema
            },
            "max_triggers": {
                "type": "integer",
                "minimum": 1,
                "default": DEFAULT_OVERLAY_MAX_TRIGGERS,
                "description": "Maximum number of times this rule may fire within one case attempt."
            }
        }
    })
}

/// An argument schema from the registry, with its description and no dialect
/// header, so it can live in `$defs`.
fn arguments_schema(description: &str, args_schema: &Value) -> Value {
    let Value::Object(mut schema) = args_schema.clone() else {
        // A boolean argument schema is already complete and cannot carry a
        // description. No built-in step or observer uses one.
        return args_schema.clone();
    };
    schema.remove("$schema");
    schema.remove("title");
    schema.insert(
        "description".to_string(),
        Value::String(description.to_string()),
    );
    Value::Object(schema)
}

/// The step's own argument schema, with its description and no dialect header.
fn step_arguments_schema(definition: &StepRef<'_>) -> Value {
    arguments_schema(definition.description, definition.args_schema)
}

/// The observer's own argument schema, with its description and no dialect
/// header.
fn observer_arguments_schema(definition: &ObserverRef<'_>) -> Value {
    arguments_schema(definition.description, definition.args_schema)
}

/// One assertion entry allowed in `expect` and `retry.until`.
fn expectation_item_schema() -> Value {
    json!({
        "oneOf": [
            comparison_branch("equals", Value::Bool(true)),
            comparison_branch("not_equals", Value::Bool(true)),
            comparison_branch("contains", json!({
                "type": ["string", "array"],
                "description": "A substring of a string or an element of an array."
            })),
            comparison_branch("exists", json!({
                "type": "boolean",
                "description": "`true` requires a value, `false` requires none."
            })),
            comparison_branch("gt", json!({
                "type": "number",
                "description": "Requires the selected number to be strictly greater than this value."
            })),
            comparison_branch("gte", json!({
                "type": "number",
                "description": "Requires the selected number to be greater than or equal to this value."
            })),
            comparison_branch("lt", json!({
                "type": "number",
                "description": "Requires the selected number to be strictly less than this value."
            })),
            comparison_branch("lte", json!({
                "type": "number",
                "description": "Requires the selected number to be less than or equal to this value."
            })),
            comparison_branch("length", json!({
                "type": "integer",
                "minimum": 0,
                "description": "Requires the selected list, mapping or string to have this exact length."
            })),
            comparison_branch("matches", json!({
                "type": "object",
                "minProperties": 1,
                "description": "Requires the selected mapping to recursively contain all expected fields and values."
            })),
            comparison_branch("any_matches", json!({
                "type": "object",
                "minProperties": 1,
                "description": "Requires at least one mapping in the selected list to match all expected fields and values."
            })),
            comparison_branch("all_match", json!({
                "type": "object",
                "minProperties": 1,
                "description": "Requires the selected list to be non-empty and every item to match all expected fields and values."
            }))
        ]
    })
}

/// The list of assertions allowed in `expect`.
fn expectation_schema() -> Value {
    json!({
        "type": "array",
        "description": "Assertions evaluated against the step result.",
        "items": expectation_item_schema()
    })
}

/// Polling policy schema for `retry`.
fn retry_schema() -> Value {
    json!({
        "type": "object",
        "description": "Polls a read-only step until `until` assertions pass or `timeout_ms` expires.",
        "additionalProperties": false,
        "required": ["until", "timeout_ms"],
        "properties": {
            "until": {
                "type": "array",
                "description": "Assertions polled on every attempt until all pass.",
                "minItems": 1,
                "items": expectation_item_schema()
            },
            "timeout_ms": {
                "type": "integer",
                "minimum": 1,
                "description": "Total polling budget in milliseconds for starting new attempts; an already in-flight attempt is allowed to finish."
            },
            "interval_ms": {
                "type": "integer",
                "minimum": 1,
                "default": DEFAULT_RETRY_INTERVAL_MS,
                "description": "Wait between failed polling attempts, in milliseconds. Defaults to 250."
            }
        }
    })
}

/// One assertion shape: `path` plus exactly one comparison.
fn comparison_branch(comparison: &str, value_schema: Value) -> Value {
    let mut properties = Map::new();
    properties.insert(
        "path".to_string(),
        json!({
            "type": "string",
            "description": "JSONPath expression into the step result, for example `$.body.token`."
        }),
    );
    properties.insert(comparison.to_string(), value_schema);

    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["path", comparison],
        "properties": Value::Object(properties)
    })
}

/// The mapping of variable names to JSON paths that `save` accepts.
fn save_schema() -> Value {
    json!({
        "type": "object",
        "description": "Copies values out of the step result into variables for later steps.",
        "additionalProperties": {
            "type": "string",
            "description": "JSONPath expression into the step result."
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::observer::{Observer, ObserverDefinition, ObserverError};
    use crate::core::registry::StepDefinition;
    use serde_json::json;

    fn registry() -> Registry {
        let mut registry = Registry::new();
        registry
            .register(StepDefinition {
                name: "test.echo",
                description: "Returns its arguments.",
                args_schema: json!({
                    "$schema": "dialect-placeholder",
                    "title": "Arguments",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {"value": {"type": "string"}}
                }),
                validate: |_| Ok(()),
                check_retry: crate::core::registry::disallow_retry,
                lint_warnings: crate::core::registry::no_lint_warnings,
                run: |_, _| Ok(Value::Null),
            })
            .expect("the test step must register");
        registry
    }

    /// An observer that collects nothing, for schema tests.
    struct Silent;

    impl Observer for Silent {
        fn start(
            &mut self,
            _sessions: &mut crate::core::session::Sessions,
        ) -> Result<(), ObserverError> {
            Ok(())
        }

        fn collect(
            &mut self,
            _sessions: &mut crate::core::session::Sessions,
        ) -> Result<Value, ObserverError> {
            Ok(Value::Null)
        }
    }

    fn observer_registry() -> Registry {
        let mut registry = registry();
        registry
            .register_observer(ObserverDefinition {
                name: "test.watch",
                description: "Reports nothing.",
                args_schema: json!({
                    "$schema": "dialect-placeholder",
                    "title": "Arguments",
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["target"],
                    "properties": {"target": {"type": "string", "minLength": 1}}
                }),
                validate: |_| Ok(()),
                create: |_| Ok(Box::new(Silent)),
            })
            .expect("the test observer must register");
        registry
    }

    #[test]
    fn the_case_shape_refuses_unknown_fields_and_empty_step_lists() {
        let schema = case_schema(&Registry::new());

        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["oneOf"][0]["required"], json!(["name", "steps"]));
        assert_eq!(schema["oneOf"][1]["required"], json!(["cases"]));
        assert_eq!(
            schema["properties"]["name"]["type"],
            json!(["string", "number", "boolean"]),
            "the parser accepts every YAML scalar as the case name"
        );
        assert_eq!(schema["properties"]["steps"]["minItems"], 1);
        assert_eq!(schema["properties"]["cases"]["minItems"], 1);
    }

    #[test]
    fn the_classification_fields_are_optional_strings_and_tags_are_unique() {
        let schema = case_schema(&Registry::new());
        let properties = &schema["properties"];

        for field in ["project", "suite", "layer"] {
            assert_eq!(properties[field]["type"], "string", "{field}");
            assert_eq!(properties[field]["pattern"], "\\S", "{field}");
        }
        assert_eq!(properties["tags"]["type"], "array");
        assert_eq!(properties["tags"]["uniqueItems"], true);
        assert_eq!(properties["tags"]["items"]["type"], "string");
        assert_eq!(properties["tags"]["items"]["pattern"], "\\S");
        for branch in schema["oneOf"].as_array().expect("document oneOf") {
            assert!(
                branch["required"]
                    .as_array()
                    .is_some_and(|required| !required.iter().any(|field| {
                        matches!(field.as_str(), Some("project" | "suite" | "layer" | "tags"))
                    })),
                "classification must stay optional: {}",
                branch["required"]
            );
        }
    }

    #[test]
    fn every_step_branch_allows_an_optional_boolean() {
        let schema = case_schema(&registry());
        let branches = schema["properties"]["steps"]["items"]["oneOf"]
            .as_array()
            .expect("registered steps must produce a oneOf");

        for branch in branches {
            assert_eq!(branch["properties"]["optional"]["type"], "boolean");
            assert!(
                branch["required"]
                    .as_array()
                    .is_some_and(|required| !required.iter().any(|field| field == "optional")),
                "`optional` must stay optional: {}",
                branch["required"]
            );
            // A step that saves needs a step that always runs; the parser
            // refuses the combination and the schema must not promise it.
            assert_eq!(
                branch["not"],
                json!({
                    "required": ["optional", "save"],
                    "properties": {"optional": {"const": true}}
                })
            );
        }
    }

    #[test]
    fn a_build_without_steps_uses_false_as_the_step_item() {
        let schema = case_schema(&Registry::new());

        assert_eq!(schema["properties"]["steps"]["items"], Value::Bool(false));
        assert_eq!(
            schema["properties"]["observe"]["additionalProperties"],
            Value::Bool(false),
            "without observers no observation can be declared"
        );
        assert_eq!(
            schema["$defs"],
            json!({
                "expect": expectation_schema(),
                "retry": retry_schema(),
                "save": save_schema()
            })
        );
    }

    #[test]
    fn every_step_branch_allows_a_retry_policy() {
        let schema = case_schema(&registry());
        let branches = schema["properties"]["steps"]["items"]["oneOf"]
            .as_array()
            .expect("registered steps must produce a oneOf");

        for branch in branches {
            assert_eq!(branch["properties"]["retry"]["$ref"], "#/$defs/retry");
            assert!(
                branch["required"]
                    .as_array()
                    .is_some_and(|required| !required.iter().any(|field| field == "retry")),
                "`retry` must stay optional: {}",
                branch["required"]
            );
        }

        let retry = &schema["$defs"]["retry"];
        assert_eq!(retry["additionalProperties"], false);
        assert_eq!(retry["required"], json!(["until", "timeout_ms"]));
        assert_eq!(retry["properties"]["until"]["minItems"], 1);
        assert_eq!(retry["properties"]["timeout_ms"]["minimum"], 1);
        assert_eq!(retry["properties"]["interval_ms"]["minimum"], 1);
        assert_eq!(
            retry["properties"]["interval_ms"]["default"],
            DEFAULT_RETRY_INTERVAL_MS
        );
    }

    #[test]
    fn every_observer_is_a_definition_with_its_description_and_a_reference() {
        let schema = case_schema(&observer_registry());
        let definition = &schema["$defs"]["test.watch"];

        assert_eq!(definition["type"], "object");
        assert_eq!(definition["description"], "Reports nothing.");
        assert_eq!(definition["title"], Value::Null);
        assert_eq!(definition["$schema"], Value::Null);
        assert_eq!(definition["properties"]["target"]["minLength"], 1);

        let observe = &schema["properties"]["observe"];
        assert_eq!(observe["type"], "object");
        assert_eq!(observe["propertyNames"]["pattern"], "^[a-z0-9._-]+$");
        let branches = observe["additionalProperties"]["oneOf"]
            .as_array()
            .expect("registered observers must produce a oneOf");
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0]["additionalProperties"], false);
        assert_eq!(branches[0]["required"], json!(["test.watch"]));
        assert_eq!(
            branches[0]["properties"]["test.watch"]["$ref"],
            "#/$defs/test.watch"
        );
    }

    #[test]
    fn every_step_is_a_definition_with_its_description_and_a_reference() {
        let schema = case_schema(&registry());
        let definition = &schema["$defs"]["test.echo"];

        assert_eq!(definition["type"], "object");
        assert_eq!(definition["description"], "Returns its arguments.");
        assert_eq!(definition["title"], Value::Null);
        assert_eq!(definition["$schema"], Value::Null);
        assert_eq!(definition["properties"]["value"]["type"], "string");

        let branches = schema["properties"]["steps"]["items"]["oneOf"]
            .as_array()
            .expect("registered steps must produce a oneOf");
        assert_eq!(branches.len(), 1);
        assert_eq!(
            branches[0]["properties"]["test.echo"]["$ref"],
            "#/$defs/test.echo"
        );
    }

    #[test]
    fn an_assertion_requires_a_path_and_exactly_one_comparison() {
        let expect = expectation_schema();
        let branches = expect["items"]["oneOf"]
            .as_array()
            .expect("the comparisons must produce a oneOf");

        assert_eq!(branches.len(), 12);
        for branch in branches {
            assert_eq!(branch["additionalProperties"], false);
            assert_eq!(branch["required"][0], "path");
            assert_eq!(branch["required"].as_array().map(Vec::len), Some(2));
        }
    }

    #[test]
    fn finally_schema_is_optional_non_empty_and_mirrors_steps() {
        let with_steps = case_schema(&registry());
        assert_eq!(with_steps["properties"]["finally"]["type"], "array");
        assert_eq!(with_steps["properties"]["finally"]["minItems"], 1);
        assert_eq!(
            with_steps["properties"]["finally"]["items"],
            with_steps["properties"]["steps"]["items"]
        );
        assert!(
            with_steps["oneOf"][0]["required"]
                .as_array()
                .is_some_and(|required| !required.iter().any(|field| field == "finally")),
            "`finally` must stay optional"
        );

        let without_steps = case_schema(&Registry::new());
        assert_eq!(
            without_steps["properties"]["finally"]["items"],
            Value::Bool(false)
        );
    }
}

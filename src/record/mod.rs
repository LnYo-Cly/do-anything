//! Interactive browser, desktop, and event-stream recorder producing
//! deterministic, `da lint`-clean YAML test / RPA cases.

#[cfg(feature = "browser")]
pub mod browser;
#[cfg(feature = "desktop")]
pub mod desktop;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::core::case;

/// Locator candidates captured for a browser DOM interaction.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedLocator {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub testid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub css: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nth: Option<u64>,
}

/// Optional container scope captured for a native desktop interaction (`within:`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedDesktopWithin {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nth: Option<u64>,
}

/// Locator captured for a native desktop interaction.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedDesktopLocator {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within: Option<RecordedDesktopWithin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nth: Option<u64>,
}

/// One normalized interaction event captured by browser, desktop, or JSONL stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecordedEvent {
    Open {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connect: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
    },
    Navigate {
        url: String,
    },
    Click {
        locator: RecordedLocator,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_type: Option<String>,
    },
    Fill {
        locator: RecordedLocator,
        value: String,
        #[serde(default)]
        sensitive: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        secret_hint: Option<String>,
    },
    Select {
        locator: RecordedLocator,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    Press {
        key: String,
    },
    DesktopLaunch {
        command: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(
            default,
            alias = "title_contains",
            skip_serializing_if = "Option::is_none"
        )]
        window_title_contains: Option<String>,
    },
    DesktopAttach {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title_contains: Option<String>,
        #[serde(
            default,
            alias = "process_name",
            skip_serializing_if = "Option::is_none"
        )]
        executable: Option<String>,
    },
    DesktopClick {
        locator: RecordedDesktopLocator,
    },
    DesktopType {
        locator: RecordedDesktopLocator,
        text: String,
        #[serde(default)]
        sensitive: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        secret_hint: Option<String>,
    },
    DesktopPress {
        key: String,
    },
    DesktopWait {
        locator: RecordedDesktopLocator,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<String>,
    },
}

/// One synthesized deterministic YAML step ready for serialization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SynthesizedStep {
    pub action: String,
    pub args: Map<String, Value>,
}

/// Summary returned by [`synthesize_recording`] and the CLI recorder entry points.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordResult {
    pub case_name: String,
    pub yaml: String,
    pub raw_events: usize,
    pub step_count: usize,
    pub required_env_vars: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<PathBuf>,
}

impl RecordedLocator {
    /// Chooses the highest-stability `browser.*` locator representation.
    ///
    /// When `for_type_step` is `true`, avoids using `text:` as the locator so
    /// `browser.type` keeps the idiomatic `{ <locator>, text: "<typed>" }` form.
    pub fn to_browser_args(&self, for_type_step: bool) -> Result<Map<String, Value>, String> {
        let mut args = Map::new();
        if let Some(testid) = non_empty(&self.testid) {
            args.insert("testid".to_string(), json!(testid));
        } else if let (Some(role), Some(name)) = (non_empty(&self.role), non_empty(&self.name)) {
            args.insert("role".to_string(), json!(role));
            args.insert("name".to_string(), json!(name));
        } else if let Some(css) = non_empty(&self.css)
            && is_stable_css_anchor(css)
        {
            args.insert("css".to_string(), json!(css));
        } else if !for_type_step
            && let Some(text) = non_empty(&self.text)
            && text.len() <= 80
            && !text.contains('\n')
        {
            args.insert("text".to_string(), json!(text));
        } else if let Some(css) = non_empty(&self.css) {
            args.insert("css".to_string(), json!(css));
        } else if let Some(text) = non_empty(&self.text) {
            args.insert("text".to_string(), json!(text));
        } else {
            return Err("recorded browser event had no usable locator".to_string());
        }

        if let Some(nth) = self.nth {
            args.insert("nth".to_string(), json!(nth));
        }
        Ok(args)
    }

    fn identity_key(&self) -> String {
        let nth_tag = self
            .nth
            .map_or_else(|| "none".to_string(), |n| n.to_string());
        if let Some(testid) = non_empty(&self.testid) {
            return format!("testid:{testid}:{nth_tag}");
        }
        if let Some(css) = non_empty(&self.css) {
            return format!("css:{css}:{nth_tag}");
        }
        if let (Some(role), Some(name)) = (non_empty(&self.role), non_empty(&self.name)) {
            return format!("role:{role}:{name}:{nth_tag}");
        }
        if let Some(text) = non_empty(&self.text) {
            return format!("text:{text}:{nth_tag}");
        }
        String::new()
    }
}

impl RecordedDesktopWithin {
    fn to_within_map(&self) -> Option<Map<String, Value>> {
        let mut map = Map::new();
        if let Some(automation_id) = non_empty(&self.automation_id) {
            map.insert("automation_id".to_string(), json!(automation_id));
        }
        if let Some(role) = non_empty(&self.role) {
            map.insert("role".to_string(), json!(role));
        }
        if let Some(name) = non_empty(&self.name) {
            map.insert("name".to_string(), json!(name));
        }
        if let Some(text) = non_empty(&self.text) {
            map.insert("text".to_string(), json!(text));
        }
        if let Some(class_name) = non_empty(&self.class_name) {
            map.insert("class_name".to_string(), json!(class_name));
        }
        if map.is_empty() {
            return None;
        }
        if let Some(nth) = self.nth {
            map.insert("nth".to_string(), json!(nth));
        }
        Some(map)
    }
}

impl RecordedDesktopLocator {
    /// Serializes desktop locator fields matching `desktop.{click,type,wait}` schema.
    pub fn to_desktop_args(&self) -> Result<Map<String, Value>, String> {
        let mut args = Map::new();
        if let Some(image) = non_empty(&self.image) {
            args.insert("image".to_string(), json!({ "path": image }));
            return Ok(args);
        }
        if let Some(ocr) = non_empty(&self.ocr) {
            args.insert("ocr".to_string(), json!({ "text": ocr }));
            return Ok(args);
        }
        if let Some(automation_id) = non_empty(&self.automation_id) {
            args.insert("automation_id".to_string(), json!(automation_id));
        }
        if let Some(role) = non_empty(&self.role) {
            args.insert("role".to_string(), json!(role));
        }
        if let Some(name) = non_empty(&self.name) {
            args.insert("name".to_string(), json!(name));
        }
        if let Some(text) = non_empty(&self.text) {
            args.insert("text".to_string(), json!(text));
        }
        if let Some(class_name) = non_empty(&self.class_name) {
            args.insert("class_name".to_string(), json!(class_name));
        }
        if args.is_empty() {
            return Err("recorded desktop event had no usable locator".to_string());
        }
        if let Some(within) = self
            .within
            .as_ref()
            .and_then(RecordedDesktopWithin::to_within_map)
        {
            args.insert("within".to_string(), Value::Object(within));
        }
        if let Some(nth) = self.nth {
            args.insert("nth".to_string(), json!(nth));
        }
        Ok(args)
    }

    fn identity_key(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// Collapses noisy recorded events into a minimal deterministic sequence.
pub fn coalesce_events(events: &[RecordedEvent]) -> Vec<RecordedEvent> {
    let mut out: Vec<RecordedEvent> = Vec::new();
    let mut last_url: Option<String> = None;

    for event in events {
        match event {
            RecordedEvent::Open { url, .. } => {
                last_url = Some(url.clone());
                out.push(event.clone());
            }
            RecordedEvent::Navigate { url } => {
                if url == "about:blank"
                    || last_url
                        .as_deref()
                        .is_some_and(|prev| urls_canonically_equal(prev, url))
                {
                    continue;
                }
                last_url = Some(url.clone());
                out.push(event.clone());
            }
            RecordedEvent::Fill {
                locator,
                value,
                sensitive,
                secret_hint,
            } => {
                let key = locator.identity_key();
                if let Some(prev) = out.last_mut() {
                    match prev {
                        RecordedEvent::Fill {
                            locator: prev_loc,
                            value: prev_val,
                            sensitive: prev_sens,
                            secret_hint: prev_hint,
                        } if !key.is_empty() && prev_loc.identity_key() == key => {
                            *prev_val = value.clone();
                            *prev_sens = *prev_sens || *sensitive;
                            if prev_hint.is_none() && secret_hint.is_some() {
                                *prev_hint = secret_hint.clone();
                            }
                            continue;
                        }
                        RecordedEvent::Click {
                            locator: prev_loc, ..
                        } if !key.is_empty() && prev_loc.identity_key() == key => {
                            let _ = out.pop();
                        }
                        _ => {}
                    }
                }
                out.push(event.clone());
            }
            RecordedEvent::Select { locator, .. } => {
                let key = locator.identity_key();
                if let Some(RecordedEvent::Click {
                    locator: prev_loc, ..
                }) = out.last()
                    && !key.is_empty()
                    && prev_loc.identity_key() == key
                {
                    let _ = out.pop();
                }
                if let Some(RecordedEvent::Select {
                    locator: prev_loc, ..
                }) = out.last()
                    && !key.is_empty()
                    && prev_loc.identity_key() == key
                {
                    let _ = out.pop();
                }
                out.push(event.clone());
            }
            RecordedEvent::Click {
                locator,
                input_type,
                ..
            } => {
                let key = locator.identity_key();
                // Only collapse repeated radio clicks (idempotent); checkbox clicks toggle state.
                let is_idempotent_radio = input_type.as_deref() == Some("radio");
                if is_idempotent_radio
                    && let Some(RecordedEvent::Click {
                        locator: prev_loc,
                        input_type: prev_type,
                        ..
                    }) = out.last()
                    && prev_type.as_deref() == Some("radio")
                    && !key.is_empty()
                    && prev_loc.identity_key() == key
                {
                    continue;
                }
                out.push(event.clone());
            }
            RecordedEvent::DesktopType { locator, .. } => {
                let key = locator.identity_key();
                if let Some(RecordedEvent::DesktopClick { locator: prev_loc }) = out.last()
                    && !key.is_empty()
                    && prev_loc.identity_key() == key
                {
                    let _ = out.pop();
                }
                out.push(event.clone());
            }
            _ => out.push(event.clone()),
        }
    }
    out
}

struct SecretEnvAllocator {
    used: BTreeSet<String>,
    by_target: BTreeMap<String, String>,
    ordered: Vec<String>,
}

impl SecretEnvAllocator {
    fn new() -> Self {
        Self {
            used: BTreeSet::new(),
            by_target: BTreeMap::new(),
            ordered: Vec::new(),
        }
    }

    fn allocate(&mut self, target_key: &str, hint: Option<&str>) -> String {
        if !target_key.is_empty()
            && let Some(existing) = self.by_target.get(target_key)
        {
            return format!("${{env:{existing}}}");
        }
        let base = hint
            .map(sanitize_env_ident)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "DA_SECRET".to_string());
        let mut candidate = base.clone();
        let mut suffix = 2usize;
        while !self.used.insert(candidate.clone()) {
            candidate = format!("{base}_{suffix}");
            suffix += 1;
        }
        if !target_key.is_empty() {
            self.by_target
                .insert(target_key.to_string(), candidate.clone());
        }
        self.ordered.push(candidate.clone());
        format!("${{env:{candidate}}}")
    }
}

/// Converts raw recorded events into coalesced, secret-safe, `parse_case`-verified YAML.
pub fn synthesize_recording(
    case_name: &str,
    events: &[RecordedEvent],
) -> Result<RecordResult, String> {
    let clean_name = if case_name.trim().is_empty() {
        "Recorded Case"
    } else {
        case_name.trim()
    };
    let coalesced = coalesce_events(events);
    let mut secrets = SecretEnvAllocator::new();
    let mut steps: Vec<SynthesizedStep> = Vec::new();

    for event in &coalesced {
        match event {
            RecordedEvent::Open {
                url,
                connect,
                profile,
            } => {
                let mut args = Map::new();
                args.insert("url".to_string(), json!(url));
                if let Some(connect) = non_empty(connect) {
                    args.insert("connect".to_string(), json!(connect));
                } else if let Some(profile) = non_empty(profile) {
                    args.insert("profile".to_string(), json!(profile));
                }
                steps.push(SynthesizedStep {
                    action: "browser.open".to_string(),
                    args,
                });
            }
            RecordedEvent::Navigate { url } => {
                let mut args = Map::new();
                args.insert("url".to_string(), json!(url));
                steps.push(SynthesizedStep {
                    action: "browser.open".to_string(),
                    args,
                });
            }
            RecordedEvent::Click { locator, .. } => {
                let args = locator.to_browser_args(false)?;
                steps.push(SynthesizedStep {
                    action: "browser.click".to_string(),
                    args,
                });
            }
            RecordedEvent::Fill {
                locator,
                value,
                sensitive,
                secret_hint,
            } => {
                let mut args = locator.to_browser_args(true)?;
                let is_secret =
                    *sensitive || locator_looks_sensitive(locator, secret_hint.as_deref());
                let final_value = if is_secret {
                    let hint = secret_hint
                        .as_deref()
                        .or(locator.name.as_deref())
                        .or(locator.testid.as_deref());
                    secrets.allocate(&locator.identity_key(), hint)
                } else {
                    value.clone()
                };
                if args.contains_key("text") {
                    args.insert("value".to_string(), json!(final_value));
                } else {
                    args.insert("text".to_string(), json!(final_value));
                }
                steps.push(SynthesizedStep {
                    action: "browser.type".to_string(),
                    args,
                });
            }
            RecordedEvent::Select {
                locator,
                value,
                label,
            } => {
                let mut args = locator.to_browser_args(false)?;
                if let Some(val) = non_empty(value) {
                    args.insert("value".to_string(), json!(val));
                } else if let Some(lbl) = non_empty(label) {
                    args.insert("label".to_string(), json!(lbl));
                } else {
                    continue;
                }
                steps.push(SynthesizedStep {
                    action: "browser.select".to_string(),
                    args,
                });
            }
            RecordedEvent::Press { key } => {
                if key.trim().is_empty() {
                    continue;
                }
                let mut args = Map::new();
                args.insert("key".to_string(), json!(key.trim()));
                steps.push(SynthesizedStep {
                    action: "browser.press".to_string(),
                    args,
                });
            }
            RecordedEvent::DesktopLaunch {
                command,
                args: launch_args,
                window_title_contains,
            } => {
                let cmd = command.trim();
                if cmd.is_empty() {
                    return Err("desktop_launch requires a non-empty `command`".to_string());
                }
                let mut args = Map::new();
                args.insert("command".to_string(), json!(cmd));
                if !launch_args.is_empty() {
                    args.insert("args".to_string(), json!(launch_args));
                }
                if let Some(title) = non_empty(window_title_contains) {
                    args.insert("window_title_contains".to_string(), json!(title));
                }
                steps.push(SynthesizedStep {
                    action: "desktop.launch".to_string(),
                    args,
                });
            }
            RecordedEvent::DesktopAttach {
                title_contains,
                executable,
            } => {
                let mut args = Map::new();
                if let Some(title) = non_empty(title_contains) {
                    args.insert("title_contains".to_string(), json!(title));
                }
                if let Some(exec_name) = non_empty(executable) {
                    args.insert("executable".to_string(), json!(exec_name));
                }
                if args.is_empty() {
                    return Err(
                        "desktop_attach requires `title_contains` or `executable`".to_string()
                    );
                }
                steps.push(SynthesizedStep {
                    action: "desktop.attach".to_string(),
                    args,
                });
            }
            RecordedEvent::DesktopClick { locator } => {
                let args = locator.to_desktop_args()?;
                steps.push(SynthesizedStep {
                    action: "desktop.click".to_string(),
                    args,
                });
            }
            RecordedEvent::DesktopType {
                locator,
                text,
                sensitive,
                secret_hint,
            } => {
                let mut args = locator.to_desktop_args()?;
                let is_secret = *sensitive
                    || hint_looks_sensitive(secret_hint.as_deref())
                    || hint_looks_sensitive(locator.name.as_deref())
                    || hint_looks_sensitive(locator.automation_id.as_deref());
                let final_text = if is_secret {
                    let hint = secret_hint
                        .as_deref()
                        .or(locator.name.as_deref())
                        .or(locator.automation_id.as_deref());
                    secrets.allocate(&locator.identity_key(), hint)
                } else {
                    text.clone()
                };
                if args.contains_key("text") {
                    args.insert("value".to_string(), json!(final_text));
                } else {
                    args.insert("text".to_string(), json!(final_text));
                }
                steps.push(SynthesizedStep {
                    action: "desktop.type".to_string(),
                    args,
                });
            }
            RecordedEvent::DesktopPress { key } => {
                if key.trim().is_empty() {
                    continue;
                }
                let mut args = Map::new();
                args.insert("key".to_string(), json!(key.trim()));
                steps.push(SynthesizedStep {
                    action: "desktop.press".to_string(),
                    args,
                });
            }
            RecordedEvent::DesktopWait { locator, state } => {
                let mut args = locator.to_desktop_args()?;
                if let Some(st) = non_empty(state) {
                    args.insert("state".to_string(), json!(st));
                }
                steps.push(SynthesizedStep {
                    action: "desktop.wait".to_string(),
                    args,
                });
            }
        }
    }

    if steps.is_empty() {
        return Err(
            "no recordable interactions were captured; perform at least one action before stopping"
                .to_string(),
        );
    }

    let yaml = render_case_yaml(clean_name, &steps, &secrets.ordered);
    case::parse(&yaml).map_err(|err| {
        format!("internal error: recorded YAML failed case parser validation: {err}")
    })?;

    Ok(RecordResult {
        case_name: clean_name.to_string(),
        yaml,
        raw_events: events.len(),
        step_count: steps.len(),
        required_env_vars: secrets.ordered,
        output_path: None,
    })
}

/// Reads newline-delimited JSON [`RecordedEvent`]s from a file and synthesizes a YAML case.
pub fn record_from_events_file(
    path: &Path,
    case_name: Option<&str>,
    out_path: Option<&Path>,
) -> Result<RecordResult, String> {
    let raw = fs::read_to_string(path)
        .map_err(|err| format!("could not read events file `{}`: {err}", path.display()))?;
    let mut events = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parsed: RecordedEvent = serde_json::from_str(trimmed).map_err(|err| {
            format!(
                "invalid recorded event JSON on line {} of `{}`: {err}",
                idx + 1,
                path.display()
            )
        })?;
        events.push(parsed);
    }
    let default_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Recorded Case");
    let mut result = synthesize_recording(case_name.unwrap_or(default_name), &events)?;
    if let Some(dest) = out_path {
        write_yaml_output(dest, &result.yaml)?;
        result.output_path = Some(dest.to_path_buf());
    }
    Ok(result)
}

/// Writes synthesized YAML to `dest`, creating parent directories when needed.
pub fn write_yaml_output(dest: &Path, yaml: &str) -> Result<(), String> {
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            format!(
                "could not create output directory `{}`: {err}",
                parent.display()
            )
        })?;
    }
    fs::write(dest, yaml)
        .map_err(|err| format!("could not write recorded case `{}`: {err}", dest.display()))
}

fn render_case_yaml(case_name: &str, steps: &[SynthesizedStep], env_vars: &[String]) -> String {
    let mut yaml = String::new();
    if !env_vars.is_empty() {
        yaml.push_str(
            "# Recorded by `da record`. Sensitive inputs were replaced with env placeholders:\n",
        );
        yaml.push_str("# Required env vars: ");
        yaml.push_str(&env_vars.join(", "));
        yaml.push('\n');
    }
    yaml.push_str(&format!("name: {}\n", format_scalar_string(case_name)));
    yaml.push_str("steps:\n");
    for step in steps {
        if step.args.is_empty() {
            yaml.push_str(&format!("  - {}: {{}}\n", step.action));
        } else {
            yaml.push_str(&format!("  - {}:\n", step.action));
            write_yaml_map(&mut yaml, &step.args, 6);
        }
    }
    yaml
}

fn write_yaml_map(out: &mut String, map: &Map<String, Value>, indent: usize) {
    let pad = " ".repeat(indent);
    for (key, value) in map {
        let formatted_key = format_key(key);
        match value {
            Value::Null => out.push_str(&format!("{pad}{formatted_key}: null\n")),
            Value::Bool(b) => out.push_str(&format!("{pad}{formatted_key}: {b}\n")),
            Value::Number(n) => out.push_str(&format!("{pad}{formatted_key}: {n}\n")),
            Value::String(s) => {
                out.push_str(&format!(
                    "{pad}{formatted_key}: {}\n",
                    format_scalar_string(s)
                ));
            }
            Value::Array(items) => {
                if items.is_empty() {
                    out.push_str(&format!("{pad}{formatted_key}: []\n"));
                } else {
                    out.push_str(&format!("{pad}{formatted_key}:\n"));
                    let item_pad = " ".repeat(indent + 2);
                    for item in items {
                        match item {
                            Value::String(s) => {
                                out.push_str(&format!("{item_pad}- {}\n", format_scalar_string(s)))
                            }
                            Value::Bool(b) => out.push_str(&format!("{item_pad}- {b}\n")),
                            Value::Number(n) => out.push_str(&format!("{item_pad}- {n}\n")),
                            _ => out.push_str(&format!(
                                "{item_pad}- {}\n",
                                serde_json::to_string(item).unwrap_or_else(|_| "null".to_string())
                            )),
                        }
                    }
                }
            }
            Value::Object(nested) => {
                if nested.is_empty() {
                    out.push_str(&format!("{pad}{formatted_key}: {{}}\n"));
                } else {
                    out.push_str(&format!("{pad}{formatted_key}:\n"));
                    write_yaml_map(out, nested, indent + 2);
                }
            }
        }
    }
}

fn format_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        key.to_string()
    } else {
        format_scalar_string(key)
    }
}

fn format_scalar_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

fn non_empty(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

fn is_stable_css_anchor(css: &str) -> bool {
    if css.starts_with('#') {
        return !looks_like_generated_id(css);
    }
    css.starts_with("[data-test-id=") || css.starts_with("[data-test=")
}

fn looks_like_generated_id(css: &str) -> bool {
    let raw = css.strip_prefix('#').unwrap_or(css);
    let digits = raw.bytes().filter(u8::is_ascii_digit).count();
    raw.len() > 24 || (raw.len() >= 8 && digits * 2 >= raw.len())
}

pub(crate) fn urls_canonically_equal(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    normalize_bare_origin(a) == normalize_bare_origin(b)
}

fn normalize_bare_origin(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(scheme_end) = trimmed.find("://") else {
        return trimmed.to_string();
    };
    let after_scheme = &trimmed[scheme_end + 3..];
    let split_idx = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let rest = &after_scheme[split_idx..];
    if rest.starts_with('/') {
        return trimmed.to_string();
    }
    format!("{}/{rest}", &trimmed[..scheme_end + 3 + split_idx])
}

fn locator_looks_sensitive(locator: &RecordedLocator, hint: Option<&str>) -> bool {
    hint_looks_sensitive(hint)
        || hint_looks_sensitive(locator.name.as_deref())
        || hint_looks_sensitive(locator.testid.as_deref())
        || hint_looks_sensitive(locator.css.as_deref())
}

fn hint_looks_sensitive(raw: Option<&str>) -> bool {
    let Some(text) = raw else {
        return false;
    };
    let lower = text.to_ascii_lowercase();
    if ["password", "passwd", "passcode", "secret", "token"]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return true;
    }
    identifier_tokens(text)
        .iter()
        .any(|tok| matches!(tok.as_str(), "pin" | "otp" | "cvv" | "cvc" | "pwd"))
}

fn identifier_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut prev_lower = false;
    for ch in raw.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            prev_lower = false;
            continue;
        }
        if ch.is_ascii_uppercase() && prev_lower && !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
        current.push(ch.to_ascii_lowercase());
        prev_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn sanitize_env_ident(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_us = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_uppercase());
            prev_us = false;
        } else if !prev_us && !out.is_empty() {
            out.push('_');
            prev_us = true;
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
        format!("DA_{trimmed}")
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc_css(css: &str) -> RecordedLocator {
        RecordedLocator {
            css: Some(css.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn coalesces_repeated_fills_and_drops_focus_click() {
        let events = vec![
            RecordedEvent::Open {
                url: "http://127.0.0.1:8080/login".to_string(),
                connect: None,
                profile: None,
            },
            RecordedEvent::Navigate {
                url: "http://127.0.0.1:8080/login".to_string(),
            },
            RecordedEvent::Click {
                locator: RecordedLocator {
                    testid: Some("email".to_string()),
                    css: Some("#email".to_string()),
                    ..Default::default()
                },
                tag: Some("input".to_string()),
                input_type: Some("email".to_string()),
            },
            RecordedEvent::Fill {
                locator: RecordedLocator {
                    testid: Some("email".to_string()),
                    css: Some("#email".to_string()),
                    ..Default::default()
                },
                value: "a".to_string(),
                sensitive: false,
                secret_hint: Some("email".to_string()),
            },
            RecordedEvent::Fill {
                locator: RecordedLocator {
                    testid: Some("email".to_string()),
                    css: Some("#email".to_string()),
                    ..Default::default()
                },
                value: "alice@example.com".to_string(),
                sensitive: false,
                secret_hint: Some("email".to_string()),
            },
            RecordedEvent::Click {
                locator: RecordedLocator {
                    role: Some("button".to_string()),
                    name: Some("Sign in".to_string()),
                    text: Some("Sign in".to_string()),
                    ..Default::default()
                },
                tag: Some("button".to_string()),
                input_type: None,
            },
        ];

        let res = synthesize_recording("Login Flow", &events).expect("synthesize");
        assert_eq!(res.step_count, 3);
        assert!(res.yaml.contains("- browser.open:"));
        assert!(res.yaml.contains("- browser.type:"));
        assert!(res.yaml.contains("testid: \"email\""));
        assert!(res.yaml.contains("text: \"alice@example.com\""));
        assert!(res.yaml.contains("role: \"button\""));
        assert!(res.yaml.contains("name: \"Sign in\""));
    }

    #[test]
    fn masks_passwords_and_sensitive_fields_into_env_placeholders() {
        let events = vec![
            RecordedEvent::Open {
                url: "https://example.test/login".to_string(),
                connect: None,
                profile: None,
            },
            RecordedEvent::Fill {
                locator: loc_css("#login-password"),
                value: "SuperSecret!123".to_string(),
                sensitive: true,
                secret_hint: Some("login-password".to_string()),
            },
            RecordedEvent::Fill {
                locator: loc_css("#otp-code"),
                value: "654321".to_string(),
                sensitive: false,
                secret_hint: Some("otp_code".to_string()),
            },
        ];

        let res = synthesize_recording("Secret Masking", &events).expect("synthesize");
        assert!(!res.yaml.contains("SuperSecret!123"));
        assert!(!res.yaml.contains("654321"));
        assert!(res.yaml.contains("${env:LOGIN_PASSWORD}"));
        assert!(res.yaml.contains("${env:OTP_CODE}"));
        assert_eq!(
            res.required_env_vars,
            vec!["LOGIN_PASSWORD".to_string(), "OTP_CODE".to_string()]
        );
    }

    #[test]
    fn synthesizes_desktop_events_including_ocr_and_secret_masking() {
        let events = vec![
            RecordedEvent::DesktopLaunch {
                command: "app.exe".to_string(),
                args: vec!["--demo".to_string()],
                window_title_contains: Some("Demo".to_string()),
            },
            RecordedEvent::DesktopClick {
                locator: RecordedDesktopLocator {
                    automation_id: Some("pin_box".to_string()),
                    ..Default::default()
                },
            },
            RecordedEvent::DesktopType {
                locator: RecordedDesktopLocator {
                    automation_id: Some("pin_box".to_string()),
                    ..Default::default()
                },
                text: "998877".to_string(),
                sensitive: true,
                secret_hint: Some("vault_pin".to_string()),
            },
            RecordedEvent::DesktopClick {
                locator: RecordedDesktopLocator {
                    ocr: Some("Confirm".to_string()),
                    ..Default::default()
                },
            },
        ];

        let res = synthesize_recording("Desktop Flow", &events).expect("synthesize");
        assert_eq!(res.step_count, 3);
        assert!(!res.yaml.contains("998877"));
        assert!(res.yaml.contains("${env:VAULT_PIN}"));
        assert!(res.yaml.contains("text: \"Confirm\""));
    }

    #[test]
    fn preserves_desktop_within_class_name_and_nth_zero() {
        let events = vec![
            RecordedEvent::DesktopAttach {
                title_contains: Some("ERP".to_string()),
                executable: Some("erp.exe".to_string()),
            },
            RecordedEvent::DesktopClick {
                locator: RecordedDesktopLocator {
                    role: Some("button".to_string()),
                    name: Some("Save".to_string()),
                    class_name: Some("WinBtn".to_string()),
                    within: Some(RecordedDesktopWithin {
                        role: Some("group".to_string()),
                        name: Some("Billing".to_string()),
                        nth: Some(0),
                        ..Default::default()
                    }),
                    nth: Some(0),
                    ..Default::default()
                },
            },
        ];

        let res = synthesize_recording("Desktop Scoped", &events).expect("synthesize");
        assert!(res.yaml.contains("class_name: \"WinBtn\""), "{}", res.yaml);
        assert!(res.yaml.contains("within:"), "{}", res.yaml);
        assert!(res.yaml.contains("name: \"Billing\""), "{}", res.yaml);
        assert_eq!(res.yaml.matches("nth: 0").count(), 2, "{}", res.yaml);
    }

    #[test]
    fn sensitive_token_boundaries_preserve_shipping_and_mask_pin_variants() {
        let events = vec![
            RecordedEvent::Open {
                url: "https://shop.example.test".to_string(),
                connect: None,
                profile: None,
            },
            RecordedEvent::Fill {
                locator: loc_css("#shipping-city"),
                value: "Seattle".to_string(),
                sensitive: false,
                secret_hint: Some("shipping_address".to_string()),
            },
            RecordedEvent::Fill {
                locator: loc_css("#shopping_cart_note"),
                value: "Leave at door".to_string(),
                sensitive: false,
                secret_hint: Some("opinion_note".to_string()),
            },
            RecordedEvent::Fill {
                locator: loc_css("#pinCode"),
                value: "1234".to_string(),
                sensitive: false,
                secret_hint: Some("pinCode".to_string()),
            },
            RecordedEvent::Fill {
                locator: loc_css("#card-cvv"),
                value: "789".to_string(),
                sensitive: false,
                secret_hint: Some("card_cvv".to_string()),
            },
        ];

        let res = synthesize_recording("Sensitive Boundaries", &events).expect("synthesize");
        assert!(res.yaml.contains("text: \"Seattle\""), "{}", res.yaml);
        assert!(res.yaml.contains("text: \"Leave at door\""), "{}", res.yaml);
        assert!(!res.yaml.contains("1234"), "{}", res.yaml);
        assert!(!res.yaml.contains("789"), "{}", res.yaml);
        assert!(res.yaml.contains("${env:PINCODE}"), "{}", res.yaml);
        assert!(res.yaml.contains("${env:CARD_CVV}"), "{}", res.yaml);
        assert_eq!(
            res.required_env_vars,
            vec!["PINCODE".to_string(), "CARD_CVV".to_string()]
        );
    }

    #[test]
    fn preserves_browser_nth_zero_bare_origin_dedup_and_checkbox_toggles() {
        let events = vec![
            RecordedEvent::Open {
                url: "http://127.0.0.1:8080".to_string(),
                connect: None,
                profile: None,
            },
            RecordedEvent::Navigate {
                url: "http://127.0.0.1:8080/".to_string(),
            },
            RecordedEvent::Click {
                locator: RecordedLocator {
                    role: Some("button".to_string()),
                    name: Some("Edit".to_string()),
                    nth: Some(0),
                    ..Default::default()
                },
                tag: Some("button".to_string()),
                input_type: None,
            },
            RecordedEvent::Click {
                locator: loc_css("#tos"),
                tag: Some("input".to_string()),
                input_type: Some("checkbox".to_string()),
            },
            RecordedEvent::Click {
                locator: loc_css("#tos"),
                tag: Some("input".to_string()),
                input_type: Some("checkbox".to_string()),
            },
            RecordedEvent::Click {
                locator: loc_css("#plan-pro"),
                tag: Some("input".to_string()),
                input_type: Some("radio".to_string()),
            },
            RecordedEvent::Click {
                locator: loc_css("#plan-pro"),
                tag: Some("input".to_string()),
                input_type: Some("radio".to_string()),
            },
        ];

        let res = synthesize_recording("Coalesce Precision", &events).expect("synthesize");
        assert_eq!(
            res.yaml.matches("- browser.open:").count(),
            1,
            "{}",
            res.yaml
        );
        assert!(res.yaml.contains("nth: 0"), "{}", res.yaml);
        assert_eq!(res.yaml.matches("#tos").count(), 2, "{}", res.yaml);
        assert_eq!(res.yaml.matches("#plan-pro").count(), 1, "{}", res.yaml);
        assert_eq!(res.step_count, 5, "{}", res.yaml);
    }
}

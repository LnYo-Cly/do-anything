//! Interactive browser, desktop, and event-stream recorder producing
//! deterministic, `da lint`-clean YAML test / RPA cases.

#[cfg(feature = "browser")]
pub mod browser;
#[cfg(feature = "desktop")]
pub mod desktop;
pub mod desktop_live;
pub mod mixed;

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

const MIN_CORRELATION_LEN: usize = 6;
const MAX_CONTEXT_NAME_LEN: usize = 64;
const DEFAULT_CONTEXT_NAME: &str = "default";

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// Validates a named recording browser context (`^[A-Za-z0-9_-]+$`, max 64 chars).
pub(crate) fn validate_record_context_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("browser context name must not be empty".to_string());
    }
    if trimmed.len() > MAX_CONTEXT_NAME_LEN {
        return Err(format!(
            "browser context name `{trimmed}` exceeds {MAX_CONTEXT_NAME_LEN} characters"
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(format!(
            "browser context name `{trimmed}` must contain only ASCII letters, digits, `_`, or `-`"
        ));
    }
    Ok(trimmed.to_string())
}

/// Parsed specification for one `--context <NAME>=<SPEC>` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextRecordSpec {
    pub name: String,
    pub url: String,
    pub connect: Option<String>,
    pub profile: Option<String>,
    pub incognito: bool,
}

/// Parses one `--context <NAME>=<SPEC>` CLI flag.
///
/// Supported `<SPEC>` forms:
/// - `connect+incognito:<ENDPOINT>|<URL>`
/// - `connect:<ENDPOINT>|<URL>`
/// - `profile:<PROFILE>|<URL>`
/// - `incognito:<URL>`
/// - `<URL>` (`http://`, `https://`, or `file://`)
pub fn parse_context_spec(raw: &str) -> Result<ContextRecordSpec, String> {
    let Some((raw_name, raw_spec)) = raw.split_once('=') else {
        return Err(format!(
            "invalid `--context` value `{raw}`: expected `<NAME>=<SPEC>` (for example `reg=incognito:https://example.test` or `platform_a=connect:http://127.0.0.1:9222|https://platform.test`)"
        ));
    };
    let name = validate_record_context_name(raw_name)?;
    let spec = raw_spec.trim();
    if spec.is_empty() {
        return Err(format!(
            "invalid `--context` value `{raw}`: missing specification after `{name}=`"
        ));
    }

    if let Some(rest) = spec.strip_prefix("connect+incognito:") {
        let (endpoint, url) = split_pipe_spec(raw, "connect+incognito:<ENDPOINT>|<URL>", rest)?;
        validate_connect_endpoint(endpoint)?;
        validate_record_url(raw, url)?;
        return Ok(ContextRecordSpec {
            name,
            url: url.to_string(),
            connect: Some(endpoint.to_string()),
            profile: None,
            incognito: true,
        });
    }

    if let Some(rest) = spec.strip_prefix("connect:") {
        let (endpoint, url) = split_pipe_spec(raw, "connect:<ENDPOINT>|<URL>", rest)?;
        validate_connect_endpoint(endpoint)?;
        validate_record_url(raw, url)?;
        return Ok(ContextRecordSpec {
            name,
            url: url.to_string(),
            connect: Some(endpoint.to_string()),
            profile: None,
            incognito: false,
        });
    }

    if let Some(rest) = spec.strip_prefix("profile:") {
        let (profile, url) = split_pipe_spec(raw, "profile:<PROFILE>|<URL>", rest)?;
        validate_record_profile_name(profile)?;
        validate_record_url(raw, url)?;
        return Ok(ContextRecordSpec {
            name,
            url: url.to_string(),
            connect: None,
            profile: Some(profile.to_string()),
            incognito: false,
        });
    }

    if let Some(url) = spec.strip_prefix("incognito:") {
        let url = url.trim();
        validate_record_url(raw, url)?;
        return Ok(ContextRecordSpec {
            name,
            url: url.to_string(),
            connect: None,
            profile: None,
            incognito: true,
        });
    }

    validate_record_url(raw, spec)?;
    Ok(ContextRecordSpec {
        name,
        url: spec.to_string(),
        connect: None,
        profile: None,
        incognito: false,
    })
}

/// Validates cross-context invariants across all parsed `--context` flags:
/// unique names, valid endpoints/URLs, no `incognito` + `profile`, and no
/// duplicate persistent `profile` names (which share an exclusive file lock).
pub fn validate_context_specs(specs: &[ContextRecordSpec]) -> Result<(), String> {
    let mut seen_names = BTreeSet::new();
    let mut seen_profiles = BTreeSet::new();
    for spec in specs {
        let clean = validate_record_context_name(&spec.name)?;
        if !seen_names.insert(clean.clone()) {
            return Err(format!("duplicate `--context` name `{clean}`"));
        }
        if spec.incognito && spec.profile.is_some() {
            return Err(format!(
                "context `{clean}` cannot combine `incognito` with `profile`"
            ));
        }
        if let Some(connect) = spec.connect.as_deref() {
            validate_connect_endpoint(connect)?;
        }
        if let Some(profile) = spec.profile.as_deref() {
            validate_record_profile_name(profile)?;
            if !seen_profiles.insert(profile.to_string()) {
                return Err(format!(
                    "duplicate persistent `profile:{profile}` across `--context` flags: each named profile holds an exclusive browser lock"
                ));
            }
        }
        validate_record_url(&spec.name, spec.url.trim())?;
    }
    Ok(())
}

fn split_pipe_spec<'a>(
    raw: &str,
    expected: &str,
    rest: &'a str,
) -> Result<(&'a str, &'a str), String> {
    let Some((left, right)) = rest.split_once('|') else {
        return Err(format!(
            "invalid `--context` value `{raw}`: expected `{expected}`"
        ));
    };
    let left = left.trim();
    let right = right.trim();
    if left.is_empty() || right.is_empty() {
        return Err(format!(
            "invalid `--context` value `{raw}`: expected non-empty parts in `{expected}`"
        ));
    }
    Ok((left, right))
}

fn validate_record_url(raw: &str, url: &str) -> Result<(), String> {
    if url.is_empty() {
        return Err(format!(
            "invalid `--context` value `{raw}`: starting URL must not be empty"
        ));
    }
    if !(url.starts_with("http://") || url.starts_with("https://") || url.starts_with("file://")) {
        return Err(format!(
            "invalid `--context` value `{raw}`: URL `{url}` must start with `http://`, `https://`, or `file://` (or use `incognito:<URL>`, `connect:<ENDPOINT>|<URL>`, `connect+incognito:<ENDPOINT>|<URL>`, or `profile:<PROFILE>|<URL>`)"
        ));
    }
    Ok(())
}

fn validate_record_profile_name(profile: &str) -> Result<(), String> {
    if profile.is_empty()
        || profile.contains("..")
        || !profile
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
    {
        return Err(format!(
            "invalid `--context` profile name `{profile}`: use ASCII letters, digits, `_`, `-`, or `.` without `..`"
        ));
    }
    Ok(())
}

fn validate_connect_endpoint(endpoint: &str) -> Result<(), String> {
    #[cfg(feature = "browser")]
    {
        crate::drivers::browser::connect::ConnectTarget::parse(endpoint).map(|_| ())
    }
    #[cfg(not(feature = "browser"))]
    {
        let trimmed = endpoint.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            return Ok(());
        }
        let Some(rest) = trimmed.strip_prefix("http://") else {
            return Err(format!(
                "invalid arguments: `connect` must be `http://<host>:<port>` with a loopback host, got `{endpoint}`"
            ));
        };
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        if authority.is_empty()
            || authority
                .chars()
                .any(|ch| matches!(ch, '/' | '?' | '#' | '@'))
        {
            return Err(format!(
                "invalid arguments: `connect` must be `http://<host>:<port>` with no path, got `{endpoint}`"
            ));
        }
        let Some((host, port_raw)) = (if let Some(after) = authority.strip_prefix("[::1]:") {
            Some(("[::1]", after))
        } else {
            authority.rsplit_once(':')
        }) else {
            return Err(format!(
                "invalid arguments: `connect` must name a host and a port, got `{endpoint}`"
            ));
        };
        if !matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
            return Err(format!(
                "invalid arguments: `connect` must use a loopback host: `127.0.0.1`, `localhost` or `[::1]`; got `{host}`"
            ));
        }
        let port = port_raw.parse::<u16>().map_err(|err| {
            format!("invalid arguments: `connect` has no usable port `{port_raw}`: {err}")
        })?;
        if port == 0 {
            return Err(
                "invalid arguments: `connect` must use a port between 1 and 65535".to_string(),
            );
        }
        Ok(())
    }
}

fn fnv1a_utf16(text: &str, seed: u32) -> String {
    let mut hash = seed;
    for unit in text.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(16_777_619);
    }
    format!("{hash:08x}")
}

/// Computes a deterministic non-reversible fingerprint over UTF-16 code units
/// matching `RECORDER_JS`'s `fingerprintValue` helper. Returns `None` for
/// short values (`< 6` UTF-16 code units) so trivial words never correlate.
pub(crate) fn fingerprint_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let utf16_len = trimmed.encode_utf16().count();
    if utf16_len < MIN_CORRELATION_LEN {
        return None;
    }
    Some(format!(
        "v1:{utf16_len}:{}{}",
        fnv1a_utf16(trimmed, 0x811c_9dc5),
        fnv1a_utf16(trimmed, 0x050c_5d1f),
    ))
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        incognito: bool,
    },
    SwitchContext {
        context: String,
    },
    SwitchTab {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url_contains: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title_contains: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        index: Option<u64>,
    },
    Navigate {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<String>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_hash: Option<String>,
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
    Read {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        locator: Option<RecordedLocator>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        var_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attribute: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_hash: Option<String>,
        #[serde(default)]
        sensitive: bool,
    },
    Copy {
        locator: RecordedLocator,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attribute: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hint: Option<String>,
        #[serde(default)]
        sensitive: bool,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        button: Option<String>,
    },
    DesktopType {
        locator: RecordedDesktopLocator,
        text: String,
        #[serde(default)]
        sensitive: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        secret_hint: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_hash: Option<String>,
    },
    DesktopPress {
        key: String,
    },
    DesktopRead {
        locator: RecordedDesktopLocator,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        var_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_hash: Option<String>,
        #[serde(default)]
        sensitive: bool,
    },
    DesktopCopy {
        locator: RecordedDesktopLocator,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hint: Option<String>,
        #[serde(default)]
        sensitive: bool,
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub save: BTreeMap<String, String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_capture_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub captured_requests: usize,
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

    fn name_matches_extracted_value(
        &self,
        candidate: &str,
        sensitive: bool,
        extracted_value: Option<&str>,
        value_hash: Option<&str>,
    ) -> bool {
        let trimmed = candidate.trim();
        if let Some(val) = extracted_value.map(str::trim).filter(|s| !s.is_empty())
            && trimmed == val
        {
            return true;
        }
        if let Some(expected_hash) = value_hash.map(str::trim).filter(|s| !s.is_empty())
            && fingerprint_value(trimmed).as_deref() == Some(expected_hash)
        {
            return true;
        }
        if let Some(txt) = non_empty(&self.text)
            && trimmed == txt
        {
            return true;
        }
        let _ = sensitive;
        false
    }

    /// Chooses a structural `browser.read` locator that never bakes dynamic or
    /// sensitive live `innerText` into a `text:` or value-derived `name:` selector.
    ///
    /// Priority: `testid`, then stable CSS anchor (`#id`, `[data-test-id=]`,
    /// `[data-test=]`), then `(role, name)` only when `name` is demonstrably not
    /// the extracted/sensitive value, then general `css`. Refuses falling back to
    /// `text:`.
    pub fn to_browser_read_args(
        &self,
        sensitive: bool,
        extracted_value: Option<&str>,
        value_hash: Option<&str>,
    ) -> Result<Map<String, Value>, String> {
        let mut args = Map::new();
        let name_is_value = |candidate: &str| {
            self.name_matches_extracted_value(candidate, sensitive, extracted_value, value_hash)
        };

        if let Some(testid) = non_empty(&self.testid) {
            args.insert("testid".to_string(), json!(testid));
        } else if let Some(css) = non_empty(&self.css)
            && is_stable_css_anchor(css)
        {
            args.insert("css".to_string(), json!(css));
        } else if let (Some(role), Some(name)) = (non_empty(&self.role), non_empty(&self.name))
            && !name_is_value(name)
            && (!sensitive || self.css.as_deref().map(str::trim).is_none_or(str::is_empty))
        {
            args.insert("role".to_string(), json!(role));
            args.insert("name".to_string(), json!(name));
        } else if let Some(css) = non_empty(&self.css) {
            args.insert("css".to_string(), json!(css));
        } else if let (Some(role), Some(name)) = (non_empty(&self.role), non_empty(&self.name))
            && !name_is_value(name)
        {
            args.insert("role".to_string(), json!(role));
            args.insert("name".to_string(), json!(name));
        } else {
            return Err(
                "recorded `read`/`copy` event had no structural locator (`testid`, `css`, or non-value `role`+`name`)"
                    .to_string(),
            );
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

    fn name_matches_extracted_value(
        &self,
        candidate: &str,
        extracted_value: Option<&str>,
        value_hash: Option<&str>,
    ) -> bool {
        let trimmed = candidate.trim();
        if let Some(val) = extracted_value.map(str::trim).filter(|s| !s.is_empty())
            && trimmed == val
        {
            return true;
        }
        if let Some(expected_hash) = value_hash.map(str::trim).filter(|s| !s.is_empty())
            && fingerprint_value(trimmed).as_deref() == Some(expected_hash)
        {
            return true;
        }
        false
    }

    /// Chooses a structural `desktop.read` locator that avoids baking dynamic or
    /// sensitive live values into `name:` / `text:` whenever structural fields exist.
    pub fn to_desktop_read_args(
        &self,
        sensitive: bool,
        extracted_value: Option<&str>,
        value_hash: Option<&str>,
    ) -> Result<Map<String, Value>, String> {
        let mut args = Map::new();
        if let Some(image) = non_empty(&self.image) {
            args.insert("image".to_string(), json!({ "path": image }));
            return Ok(args);
        }
        if let Some(ocr) = non_empty(&self.ocr) {
            args.insert("ocr".to_string(), json!({ "text": ocr }));
            return Ok(args);
        }
        let name_is_value = |candidate: &str| {
            self.name_matches_extracted_value(candidate, extracted_value, value_hash)
        };
        if let Some(automation_id) = non_empty(&self.automation_id) {
            args.insert("automation_id".to_string(), json!(automation_id));
            if let Some(role) = non_empty(&self.role) {
                args.insert("role".to_string(), json!(role));
            }
        } else {
            if let Some(role) = non_empty(&self.role) {
                args.insert("role".to_string(), json!(role));
            }
            if let Some(class_name) = non_empty(&self.class_name) {
                args.insert("class_name".to_string(), json!(class_name));
            }
            if let Some(name) = non_empty(&self.name)
                && !name_is_value(name)
                && (!sensitive || args.is_empty())
            {
                args.insert("name".to_string(), json!(name));
            }
            if args.is_empty()
                && let Some(text) = non_empty(&self.text)
                && !name_is_value(text)
                && !sensitive
            {
                args.insert("text".to_string(), json!(text));
            }
        }
        if args.is_empty() {
            return Err(
                "recorded `desktop_read` event had no structural locator (`automation_id`, `class_name`, `role`, or non-value `name`)"
                    .to_string(),
            );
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
    let mut last_url_by_context: BTreeMap<String, String> = BTreeMap::new();
    let mut active_context = DEFAULT_CONTEXT_NAME.to_string();
    let mut committed_context = DEFAULT_CONTEXT_NAME.to_string();

    for event in events {
        match event {
            RecordedEvent::Open { url, context, .. } => {
                let ctx_name = non_empty(context)
                    .unwrap_or(DEFAULT_CONTEXT_NAME)
                    .to_string();
                active_context = ctx_name.clone();
                committed_context = ctx_name.clone();
                last_url_by_context.insert(ctx_name, url.clone());
                out.push(event.clone());
            }
            RecordedEvent::SwitchContext { context } => {
                let trimmed = context.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(RecordedEvent::SwitchContext { context: prev }) = out.last() {
                    if prev == trimmed {
                        continue;
                    }
                    let _ = out.pop();
                    if committed_context == trimmed {
                        active_context = trimmed.to_string();
                        continue;
                    }
                } else if active_context == trimmed {
                    continue;
                }
                active_context = trimmed.to_string();
                out.push(RecordedEvent::SwitchContext {
                    context: trimmed.to_string(),
                });
            }
            RecordedEvent::SwitchTab { .. } => {
                if out.last() == Some(event) {
                    continue;
                }
                last_url_by_context.remove(&active_context);
                committed_context = active_context.clone();
                out.push(event.clone());
            }
            RecordedEvent::Navigate { url, context } => {
                let ctx_name = non_empty(context).unwrap_or(&active_context).to_string();
                if url == "about:blank"
                    || last_url_by_context
                        .get(&ctx_name)
                        .is_some_and(|prev| urls_canonically_equal(prev, url))
                {
                    continue;
                }
                active_context = ctx_name.clone();
                committed_context = ctx_name.clone();
                last_url_by_context.insert(ctx_name, url.clone());
                out.push(event.clone());
            }
            RecordedEvent::Fill {
                locator,
                value,
                sensitive,
                secret_hint,
                value_hash,
            } => {
                let key = locator.identity_key();
                if let Some(prev) = out.last_mut() {
                    match prev {
                        RecordedEvent::Fill {
                            locator: prev_loc,
                            value: prev_val,
                            sensitive: prev_sens,
                            secret_hint: prev_hint,
                            value_hash: prev_hash,
                        } if !key.is_empty() && prev_loc.identity_key() == key => {
                            *prev_val = value.clone();
                            *prev_sens = *prev_sens || *sensitive;
                            if prev_hint.is_none() && secret_hint.is_some() {
                                *prev_hint = secret_hint.clone();
                            }
                            *prev_hash = value_hash.clone();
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
                committed_context = active_context.clone();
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
                committed_context = active_context.clone();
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
                committed_context = active_context.clone();
                out.push(event.clone());
            }
            RecordedEvent::Copy { locator, .. } => {
                let key = locator.identity_key();
                if let Some(RecordedEvent::Copy {
                    locator: prev_loc, ..
                }) = out.last()
                    && !key.is_empty()
                    && prev_loc.identity_key() == key
                {
                    let _ = out.pop();
                }
                committed_context = active_context.clone();
                out.push(event.clone());
            }
            RecordedEvent::DesktopCopy { locator, .. } => {
                let key = locator.identity_key();
                if let Some(RecordedEvent::DesktopCopy {
                    locator: prev_loc, ..
                }) = out.last()
                    && !key.is_empty()
                    && prev_loc.identity_key() == key
                {
                    let _ = out.pop();
                }
                committed_context = active_context.clone();
                out.push(event.clone());
            }
            RecordedEvent::DesktopAttach { .. } => {
                if out.last() == Some(event) {
                    continue;
                }
                committed_context = active_context.clone();
                out.push(event.clone());
            }
            RecordedEvent::DesktopType {
                locator,
                text,
                sensitive,
                secret_hint,
                value_hash,
            } => {
                let key = locator.identity_key();
                if let Some(prev) = out.last_mut() {
                    match prev {
                        RecordedEvent::DesktopType {
                            locator: prev_loc,
                            text: prev_text,
                            sensitive: prev_sens,
                            secret_hint: prev_hint,
                            value_hash: prev_hash,
                        } if !key.is_empty() && prev_loc.identity_key() == key => {
                            *prev_text = text.clone();
                            *prev_sens = *prev_sens || *sensitive;
                            if prev_hint.is_none() && secret_hint.is_some() {
                                *prev_hint = secret_hint.clone();
                            }
                            *prev_hash = value_hash.clone();
                            continue;
                        }
                        RecordedEvent::DesktopClick {
                            locator: prev_loc,
                            button,
                        } if !key.is_empty()
                            && prev_loc.identity_key() == key
                            && button.as_deref().is_none_or(|b| b == "left") =>
                        {
                            let _ = out.pop();
                        }
                        _ => {}
                    }
                }
                committed_context = active_context.clone();
                out.push(event.clone());
            }
            _ => {
                committed_context = active_context.clone();
                out.push(event.clone());
            }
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

struct VarNameAllocator {
    used: BTreeSet<String>,
    auto_counter: usize,
}

impl VarNameAllocator {
    fn new() -> Self {
        Self {
            used: BTreeSet::new(),
            auto_counter: 0,
        }
    }

    fn allocate(&mut self, preferred: Option<&str>) -> String {
        let base = preferred
            .map(sanitize_var_ident)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                self.auto_counter += 1;
                format!("captured_{}", self.auto_counter)
            });
        let mut candidate = base.clone();
        let mut suffix = 2usize;
        while !self.used.insert(candidate.clone()) {
            candidate = format!("{base}_{suffix}");
            suffix += 1;
        }
        candidate
    }
}

#[derive(Debug, Clone, Default)]
struct OpenedContextMeta {
    connect: Option<String>,
    profile: Option<String>,
}

#[derive(Debug, Clone)]
struct AvailableVar {
    var_name: String,
    value: Option<String>,
    value_hash: Option<String>,
    sensitive: bool,
}

#[derive(Debug, Clone)]
enum PendingCopySource {
    Browser {
        locator: RecordedLocator,
        attribute: Option<String>,
    },
    Desktop {
        locator: RecordedDesktopLocator,
        field: Option<String>,
    },
}

#[derive(Debug, Clone)]
struct PendingCopy {
    insert_step_idx: usize,
    source: PendingCopySource,
    value: Option<String>,
    value_hash: Option<String>,
    hint: Option<String>,
    sensitive: bool,
    promoted_var: Option<String>,
}

fn infer_desktop_var_hint(
    locator: &RecordedDesktopLocator,
    explicit: Option<&str>,
    sensitive: bool,
    extracted_value: Option<&str>,
    value_hash: Option<&str>,
) -> Option<String> {
    explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| non_empty(&locator.automation_id))
        .or_else(|| {
            if !sensitive {
                non_empty(&locator.name).filter(|n| {
                    n.len() <= 32
                        && !locator.name_matches_extracted_value(n, extracted_value, value_hash)
                })
            } else {
                None
            }
        })
        .map(str::to_string)
}

fn infer_var_hint(
    locator: &RecordedLocator,
    explicit: Option<&str>,
    sensitive: bool,
    extracted_value: Option<&str>,
    value_hash: Option<&str>,
) -> Option<String> {
    if let Some(name) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(name.to_string());
    }
    if let Some(tid) = non_empty(&locator.testid) {
        return Some(tid.to_string());
    }
    if let Some(css) = non_empty(&locator.css)
        && let Some(id) = css.strip_prefix('#')
        && !looks_like_generated_id(css)
    {
        return Some(id.to_string());
    }
    if !sensitive
        && let Some(name) = non_empty(&locator.name)
        && name.len() <= 32
        && !locator.name_matches_extracted_value(name, sensitive, extracted_value, value_hash)
    {
        return Some(name.to_string());
    }
    None
}

fn promote_pending_copy(
    pending_copies: &mut [PendingCopy],
    idx: usize,
    steps: &mut Vec<SynthesizedStep>,
    vars: &mut VarNameAllocator,
    available_vars: &mut Vec<AvailableVar>,
) -> Option<String> {
    if let Some(existing) = pending_copies[idx].promoted_var.clone() {
        return Some(existing);
    }
    let (action, args, save_expr, hint) = match &pending_copies[idx].source {
        PendingCopySource::Browser { locator, attribute } => {
            let mut args = locator
                .to_browser_read_args(
                    pending_copies[idx].sensitive,
                    pending_copies[idx].value.as_deref(),
                    pending_copies[idx].value_hash.as_deref(),
                )
                .ok()?;
            let save_expr = if let Some(attr) = non_empty(attribute) {
                args.insert("attribute".to_string(), json!(attr));
                "$.value".to_string()
            } else {
                "$.text".to_string()
            };
            let hint = infer_var_hint(
                locator,
                pending_copies[idx].hint.as_deref(),
                pending_copies[idx].sensitive,
                pending_copies[idx].value.as_deref(),
                pending_copies[idx].value_hash.as_deref(),
            );
            ("browser.read".to_string(), args, save_expr, hint)
        }
        PendingCopySource::Desktop { locator, field } => {
            let args = locator
                .to_desktop_read_args(
                    pending_copies[idx].sensitive,
                    pending_copies[idx].value.as_deref(),
                    pending_copies[idx].value_hash.as_deref(),
                )
                .ok()?;
            let save_expr = match field.as_deref().map(str::trim) {
                Some("value") => "$.value".to_string(),
                _ => "$.name".to_string(),
            };
            let hint = infer_desktop_var_hint(
                locator,
                pending_copies[idx].hint.as_deref(),
                pending_copies[idx].sensitive,
                pending_copies[idx].value.as_deref(),
                pending_copies[idx].value_hash.as_deref(),
            );
            ("desktop.read".to_string(), args, save_expr, hint)
        }
    };
    let var_name = vars.allocate(hint.as_deref());
    let mut save = BTreeMap::new();
    save.insert(var_name.clone(), save_expr);
    let insert_at = pending_copies[idx].insert_step_idx.min(steps.len());
    steps.insert(insert_at, SynthesizedStep { action, args, save });
    for copy in pending_copies.iter_mut() {
        if copy.insert_step_idx >= insert_at {
            copy.insert_step_idx += 1;
        }
    }
    pending_copies[idx].promoted_var = Some(var_name.clone());
    available_vars.push(AvailableVar {
        var_name: var_name.clone(),
        value: pending_copies[idx].value.clone(),
        value_hash: pending_copies[idx].value_hash.clone(),
        sensitive: pending_copies[idx].sensitive,
    });
    Some(var_name)
}

fn correlate_exact_value(
    raw_value: &str,
    raw_hash: Option<&str>,
    available_vars: &mut Vec<AvailableVar>,
    pending_copies: &mut [PendingCopy],
    steps: &mut Vec<SynthesizedStep>,
    vars: &mut VarNameAllocator,
) -> Option<String> {
    let trimmed = raw_value.trim();
    if trimmed.contains("${") {
        return None;
    }
    let computed_hash = raw_hash
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| fingerprint_value(trimmed));
    let can_match_text = trimmed.encode_utf16().count() >= MIN_CORRELATION_LEN;

    if !can_match_text && computed_hash.is_none() {
        return None;
    }

    for av in available_vars.iter().rev() {
        let hash_hit = computed_hash
            .as_deref()
            .is_some_and(|h| av.value_hash.as_deref() == Some(h));
        let text_hit = can_match_text
            && !av.sensitive
            && av.value.as_deref().is_some_and(|v| v.trim() == trimmed);
        if hash_hit || text_hit {
            return Some(av.var_name.clone());
        }
    }

    for idx in (0..pending_copies.len()).rev() {
        let copy = &pending_copies[idx];
        let hash_hit = computed_hash
            .as_deref()
            .is_some_and(|h| copy.value_hash.as_deref() == Some(h));
        let text_hit = can_match_text
            && !copy.sensitive
            && copy.value.as_deref().is_some_and(|v| v.trim() == trimmed);
        if hash_hit || text_hit {
            return promote_pending_copy(pending_copies, idx, steps, vars, available_vars);
        }
    }
    None
}

fn correlate_url_value(
    raw_url: &str,
    available_vars: &mut Vec<AvailableVar>,
    pending_copies: &mut [PendingCopy],
    steps: &mut Vec<SynthesizedStep>,
    vars: &mut VarNameAllocator,
) -> String {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.contains("${") {
        return raw_url.to_string();
    }
    // 1. Exact full-URL match (works for both plaintext and fingerprint-matched URLs).
    if let Some(var_name) =
        correlate_exact_value(trimmed, None, available_vars, pending_copies, steps, vars)
    {
        return format!("${{{var_name}}}");
    }

    // 2. Substring match for non-sensitive captured tokens/codes embedded inside a URL
    //    (for example `https://example.test/verify?code=AUTH-XYZ-99` -> `...?code=${auth_code}`).
    for av in available_vars.iter().rev() {
        if av.sensitive {
            continue;
        }
        if let Some(needle) = av.value.as_deref().map(str::trim)
            && needle.encode_utf16().count() >= MIN_CORRELATION_LEN
            && !needle.contains("${")
            && trimmed.contains(needle)
        {
            return trimmed.replace(needle, &format!("${{{}}}", av.var_name));
        }
    }

    for idx in (0..pending_copies.len()).rev() {
        if pending_copies[idx].sensitive {
            continue;
        }
        let needle_opt = pending_copies[idx]
            .value
            .as_deref()
            .map(str::trim)
            .filter(|n| n.encode_utf16().count() >= MIN_CORRELATION_LEN && !n.contains("${"))
            .map(str::to_string);
        if let Some(needle) = needle_opt
            && trimmed.contains(&needle)
            && let Some(var_name) =
                promote_pending_copy(pending_copies, idx, steps, vars, available_vars)
        {
            return trimmed.replace(&needle, &format!("${{{var_name}}}"));
        }
    }

    raw_url.to_string()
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
    let mut vars = VarNameAllocator::new();
    let mut steps: Vec<SynthesizedStep> = Vec::new();
    let mut available_vars: Vec<AvailableVar> = Vec::new();
    let mut pending_copies: Vec<PendingCopy> = Vec::new();
    let mut opened_contexts: BTreeMap<String, OpenedContextMeta> = BTreeMap::new();
    let mut active_context: Option<String> = None;

    for event in &coalesced {
        match event {
            RecordedEvent::Open {
                url,
                connect,
                profile,
                context,
                incognito,
            } => {
                if *incognito && non_empty(profile).is_some() {
                    return Err(
                        "recorded `open` event cannot combine `incognito: true` with `profile`"
                            .to_string(),
                    );
                }
                let validated_ctx = match non_empty(context) {
                    Some(name) => Some(validate_record_context_name(name)?),
                    None => None,
                };
                let ctx_key = validated_ctx
                    .clone()
                    .unwrap_or_else(|| DEFAULT_CONTEXT_NAME.to_string());
                let resolved_url = correlate_url_value(
                    url,
                    &mut available_vars,
                    &mut pending_copies,
                    &mut steps,
                    &mut vars,
                );
                let mut args = Map::new();
                if let Some(ctx_name) = &validated_ctx {
                    args.insert("context".to_string(), json!(ctx_name));
                }
                if *incognito {
                    args.insert("incognito".to_string(), json!(true));
                }
                args.insert("url".to_string(), json!(resolved_url));
                let connect_val = non_empty(connect).map(str::to_string);
                let profile_val = non_empty(profile).map(str::to_string);
                if let Some(connect_str) = &connect_val {
                    args.insert("connect".to_string(), json!(connect_str));
                } else if let Some(profile_str) = &profile_val {
                    args.insert("profile".to_string(), json!(profile_str));
                }
                opened_contexts.insert(
                    ctx_key,
                    OpenedContextMeta {
                        connect: connect_val,
                        profile: profile_val,
                    },
                );
                active_context = validated_ctx;
                steps.push(SynthesizedStep {
                    action: "browser.open".to_string(),
                    args,
                    save: BTreeMap::new(),
                });
            }
            RecordedEvent::SwitchContext { context } => {
                let ctx_name = validate_record_context_name(context)?;
                active_context = Some(ctx_name.clone());
                let mut args = Map::new();
                args.insert("context".to_string(), json!(ctx_name));
                steps.push(SynthesizedStep {
                    action: "browser.switch_context".to_string(),
                    args,
                    save: BTreeMap::new(),
                });
            }
            RecordedEvent::SwitchTab {
                url_contains,
                title_contains,
                index,
            } => {
                let mut args = Map::new();
                if let Some(u) = non_empty(url_contains) {
                    args.insert("url_contains".to_string(), json!(u));
                }
                if let Some(t) = non_empty(title_contains) {
                    args.insert("title_contains".to_string(), json!(t));
                }
                if let Some(i) = index {
                    args.insert("index".to_string(), json!(i));
                }
                steps.push(SynthesizedStep {
                    action: "browser.switch_tab".to_string(),
                    args,
                    save: BTreeMap::new(),
                });
            }
            RecordedEvent::Navigate { url, context } => {
                let explicit_ctx = match non_empty(context) {
                    Some(name) => Some(validate_record_context_name(name)?),
                    None => None,
                };
                let effective_ctx = explicit_ctx.or_else(|| active_context.clone());
                let ctx_key = effective_ctx
                    .as_deref()
                    .unwrap_or(DEFAULT_CONTEXT_NAME)
                    .to_string();
                let resolved_url = correlate_url_value(
                    url,
                    &mut available_vars,
                    &mut pending_copies,
                    &mut steps,
                    &mut vars,
                );
                let mut args = Map::new();
                if let Some(ctx_name) = &effective_ctx
                    && ctx_name != DEFAULT_CONTEXT_NAME
                {
                    args.insert("context".to_string(), json!(ctx_name));
                }
                args.insert("url".to_string(), json!(resolved_url));
                if let Some(meta) = opened_contexts.get(&ctx_key) {
                    if let Some(connect_str) = &meta.connect {
                        args.insert("connect".to_string(), json!(connect_str));
                    } else if let Some(profile_str) = &meta.profile {
                        args.insert("profile".to_string(), json!(profile_str));
                    }
                }
                active_context = effective_ctx;
                steps.push(SynthesizedStep {
                    action: "browser.open".to_string(),
                    args,
                    save: BTreeMap::new(),
                });
            }
            RecordedEvent::Click { locator, .. } => {
                let args = locator.to_browser_args(false)?;
                steps.push(SynthesizedStep {
                    action: "browser.click".to_string(),
                    args,
                    save: BTreeMap::new(),
                });
            }
            RecordedEvent::Fill {
                locator,
                value,
                sensitive,
                secret_hint,
                value_hash,
            } => {
                let mut args = locator.to_browser_args(true)?;
                let correlated = correlate_exact_value(
                    value,
                    value_hash.as_deref(),
                    &mut available_vars,
                    &mut pending_copies,
                    &mut steps,
                    &mut vars,
                );
                let final_value = if let Some(var_name) = correlated {
                    format!("${{{var_name}}}")
                } else {
                    let is_secret =
                        *sensitive || locator_looks_sensitive(locator, secret_hint.as_deref());
                    if is_secret {
                        let hint = secret_hint
                            .as_deref()
                            .or(locator.name.as_deref())
                            .or(locator.testid.as_deref());
                        secrets.allocate(&locator.identity_key(), hint)
                    } else {
                        value.clone()
                    }
                };
                if args.contains_key("text") {
                    args.insert("value".to_string(), json!(final_value));
                } else {
                    args.insert("text".to_string(), json!(final_value));
                }
                steps.push(SynthesizedStep {
                    action: "browser.type".to_string(),
                    args,
                    save: BTreeMap::new(),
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
                    save: BTreeMap::new(),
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
                    save: BTreeMap::new(),
                });
            }
            RecordedEvent::Read {
                locator,
                var_name,
                field,
                attribute,
                value,
                value_hash,
                sensitive,
            } => {
                let normalized_field = field
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("text")
                    .to_ascii_lowercase();
                let is_sensitive = *sensitive
                    || locator
                        .as_ref()
                        .is_some_and(|loc| locator_looks_sensitive(loc, var_name.as_deref()))
                    || hint_looks_sensitive(var_name.as_deref());
                let clean_val = if is_sensitive {
                    None
                } else {
                    non_empty(value).map(str::to_string)
                };
                let computed_hash = non_empty(value_hash)
                    .map(str::to_string)
                    .or_else(|| non_empty(value).and_then(fingerprint_value));

                if normalized_field == "url" {
                    let chosen_var = vars.allocate(
                        var_name
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .or(Some("page_url")),
                    );
                    let mut args = Map::new();
                    args.insert("url_contains".to_string(), json!("://"));
                    let mut save = BTreeMap::new();
                    save.insert(chosen_var.clone(), "$.url".to_string());
                    steps.push(SynthesizedStep {
                        action: "browser.wait".to_string(),
                        args,
                        save,
                    });
                    available_vars.push(AvailableVar {
                        var_name: chosen_var,
                        value: clean_val,
                        value_hash: computed_hash,
                        sensitive: is_sensitive,
                    });
                } else {
                    let loc = locator.as_ref().ok_or_else(|| {
                        "recorded `read` event requires a `locator` unless `field` is `\"url\"`"
                            .to_string()
                    })?;
                    let mut args = loc.to_browser_read_args(
                        is_sensitive,
                        non_empty(value),
                        computed_hash.as_deref(),
                    )?;
                    let save_expr = if let Some(attr) = non_empty(attribute) {
                        args.insert("attribute".to_string(), json!(attr));
                        "$.value".to_string()
                    } else {
                        "$.text".to_string()
                    };
                    let hint = infer_var_hint(
                        loc,
                        var_name.as_deref(),
                        is_sensitive,
                        non_empty(value),
                        computed_hash.as_deref(),
                    );
                    let chosen_var = vars.allocate(hint.as_deref());
                    let mut save = BTreeMap::new();
                    save.insert(chosen_var.clone(), save_expr);
                    steps.push(SynthesizedStep {
                        action: "browser.read".to_string(),
                        args,
                        save,
                    });
                    available_vars.push(AvailableVar {
                        var_name: chosen_var,
                        value: clean_val,
                        value_hash: computed_hash,
                        sensitive: is_sensitive,
                    });
                }
            }
            RecordedEvent::Copy {
                locator,
                value,
                value_hash,
                attribute,
                hint,
                sensitive,
            } => {
                let is_sensitive = *sensitive || locator_looks_sensitive(locator, hint.as_deref());
                let clean_val = if is_sensitive {
                    None
                } else {
                    non_empty(value).map(str::to_string)
                };
                let computed_hash = non_empty(value_hash)
                    .map(str::to_string)
                    .or_else(|| non_empty(value).and_then(fingerprint_value));
                if clean_val.is_some() || computed_hash.is_some() {
                    pending_copies.push(PendingCopy {
                        insert_step_idx: steps.len(),
                        source: PendingCopySource::Browser {
                            locator: locator.clone(),
                            attribute: attribute.clone(),
                        },
                        value: clean_val,
                        value_hash: computed_hash,
                        hint: hint.clone(),
                        sensitive: is_sensitive,
                        promoted_var: None,
                    });
                }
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
                    save: BTreeMap::new(),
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
                    save: BTreeMap::new(),
                });
            }
            RecordedEvent::DesktopClick { locator, button } => {
                let mut args = locator.to_desktop_args()?;
                if let Some(btn) = non_empty(button)
                    && matches!(btn, "right" | "double")
                {
                    args.insert("button".to_string(), json!(btn));
                }
                steps.push(SynthesizedStep {
                    action: "desktop.click".to_string(),
                    args,
                    save: BTreeMap::new(),
                });
            }
            RecordedEvent::DesktopType {
                locator,
                text,
                sensitive,
                secret_hint,
                value_hash,
            } => {
                let mut args = locator.to_desktop_args()?;
                let correlated = correlate_exact_value(
                    text,
                    value_hash.as_deref(),
                    &mut available_vars,
                    &mut pending_copies,
                    &mut steps,
                    &mut vars,
                );
                let is_secret = *sensitive
                    || hint_looks_sensitive(secret_hint.as_deref())
                    || hint_looks_sensitive(locator.name.as_deref())
                    || hint_looks_sensitive(locator.automation_id.as_deref())
                    || locator
                        .name
                        .as_deref()
                        .is_some_and(crate::core::data::is_auto_secret_column)
                    || locator
                        .automation_id
                        .as_deref()
                        .is_some_and(crate::core::data::is_auto_secret_column);
                let final_text = if let Some(var_name) = correlated {
                    format!("${{{var_name}}}")
                } else if is_secret {
                    let hint = secret_hint
                        .as_deref()
                        .or(locator.name.as_deref())
                        .or(locator.automation_id.as_deref())
                        .or(Some("DESKTOP_PASSWORD"));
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
                    save: BTreeMap::new(),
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
                    save: BTreeMap::new(),
                });
            }
            RecordedEvent::DesktopRead {
                locator,
                var_name,
                field,
                value,
                value_hash,
                sensitive,
            } => {
                let is_sensitive = *sensitive
                    || hint_looks_sensitive(var_name.as_deref())
                    || hint_looks_sensitive(locator.name.as_deref())
                    || hint_looks_sensitive(locator.automation_id.as_deref())
                    || locator
                        .name
                        .as_deref()
                        .is_some_and(crate::core::data::is_auto_secret_column)
                    || locator
                        .automation_id
                        .as_deref()
                        .is_some_and(crate::core::data::is_auto_secret_column);
                let clean_val = if is_sensitive {
                    None
                } else {
                    non_empty(value).map(str::to_string)
                };
                let computed_hash = non_empty(value_hash)
                    .map(str::to_string)
                    .or_else(|| non_empty(value).and_then(fingerprint_value));
                let args = locator.to_desktop_read_args(
                    is_sensitive,
                    non_empty(value),
                    computed_hash.as_deref(),
                )?;
                let save_expr = match field.as_deref().map(str::trim) {
                    Some("value") => "$.value".to_string(),
                    _ => "$.name".to_string(),
                };
                let preferred = var_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| non_empty(&locator.automation_id))
                    .or_else(|| {
                        if !is_sensitive {
                            non_empty(&locator.name).filter(|n| {
                                n.len() <= 32
                                    && !locator.name_matches_extracted_value(
                                        n,
                                        non_empty(value),
                                        computed_hash.as_deref(),
                                    )
                            })
                        } else {
                            None
                        }
                    });
                let chosen_var = vars.allocate(preferred);
                let mut save = BTreeMap::new();
                save.insert(chosen_var.clone(), save_expr);
                steps.push(SynthesizedStep {
                    action: "desktop.read".to_string(),
                    args,
                    save,
                });
                available_vars.push(AvailableVar {
                    var_name: chosen_var,
                    value: clean_val,
                    value_hash: computed_hash,
                    sensitive: is_sensitive,
                });
            }
            RecordedEvent::DesktopCopy {
                locator,
                field,
                value,
                value_hash,
                hint,
                sensitive,
            } => {
                let is_sensitive = *sensitive
                    || hint_looks_sensitive(hint.as_deref())
                    || hint_looks_sensitive(locator.name.as_deref())
                    || hint_looks_sensitive(locator.automation_id.as_deref())
                    || locator
                        .name
                        .as_deref()
                        .is_some_and(crate::core::data::is_auto_secret_column)
                    || locator
                        .automation_id
                        .as_deref()
                        .is_some_and(crate::core::data::is_auto_secret_column);
                let clean_val = if is_sensitive {
                    None
                } else {
                    non_empty(value).map(str::to_string)
                };
                let computed_hash = non_empty(value_hash)
                    .map(str::to_string)
                    .or_else(|| non_empty(value).and_then(fingerprint_value));
                if clean_val.is_some() || computed_hash.is_some() {
                    pending_copies.push(PendingCopy {
                        insert_step_idx: steps.len(),
                        source: PendingCopySource::Desktop {
                            locator: locator.clone(),
                            field: field.clone(),
                        },
                        value: clean_val,
                        value_hash: computed_hash,
                        hint: hint.clone(),
                        sensitive: is_sensitive,
                        promoted_var: None,
                    });
                }
            }
            RecordedEvent::DesktopWait { locator, state } => {
                let mut args = locator.to_desktop_args()?;
                if let Some(st) = non_empty(state) {
                    args.insert("state".to_string(), json!(st));
                }
                steps.push(SynthesizedStep {
                    action: "desktop.wait".to_string(),
                    args,
                    save: BTreeMap::new(),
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
        network_capture_path: None,
        captured_requests: 0,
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
        if !step.save.is_empty() {
            yaml.push_str("    save:\n");
            for (var_name, expr) in &step.save {
                yaml.push_str(&format!(
                    "      {}: {}\n",
                    format_key(var_name),
                    format_scalar_string(expr)
                ));
            }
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

pub(crate) fn hint_looks_sensitive(raw: Option<&str>) -> bool {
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

pub(crate) fn identifier_tokens(raw: &str) -> Vec<String> {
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

fn sanitize_var_ident(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_us = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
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
        format!("v_{trimmed}")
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
                context: None,
                incognito: false,
            },
            RecordedEvent::Navigate {
                url: "http://127.0.0.1:8080/login".to_string(),
                context: None,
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
                value_hash: None,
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
                value_hash: None,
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
                context: None,
                incognito: false,
            },
            RecordedEvent::Fill {
                locator: loc_css("#login-password"),
                value: "SuperSecret!123".to_string(),
                sensitive: true,
                secret_hint: Some("login-password".to_string()),
                value_hash: None,
            },
            RecordedEvent::Fill {
                locator: loc_css("#otp-code"),
                value: "654321".to_string(),
                sensitive: false,
                secret_hint: Some("otp_code".to_string()),
                value_hash: None,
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
                button: None,
            },
            RecordedEvent::DesktopType {
                locator: RecordedDesktopLocator {
                    automation_id: Some("pin_box".to_string()),
                    ..Default::default()
                },
                text: "998877".to_string(),
                sensitive: true,
                secret_hint: Some("vault_pin".to_string()),
                value_hash: None,
            },
            RecordedEvent::DesktopClick {
                locator: RecordedDesktopLocator {
                    ocr: Some("Confirm".to_string()),
                    ..Default::default()
                },
                button: None,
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
                button: None,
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
                context: None,
                incognito: false,
            },
            RecordedEvent::Fill {
                locator: loc_css("#shipping-city"),
                value: "Seattle".to_string(),
                sensitive: false,
                secret_hint: Some("shipping_address".to_string()),
                value_hash: None,
            },
            RecordedEvent::Fill {
                locator: loc_css("#shopping_cart_note"),
                value: "Leave at door".to_string(),
                sensitive: false,
                secret_hint: Some("opinion_note".to_string()),
                value_hash: None,
            },
            RecordedEvent::Fill {
                locator: loc_css("#pinCode"),
                value: "1234".to_string(),
                sensitive: false,
                secret_hint: Some("pinCode".to_string()),
                value_hash: None,
            },
            RecordedEvent::Fill {
                locator: loc_css("#card-cvv"),
                value: "789".to_string(),
                sensitive: false,
                secret_hint: Some("card_cvv".to_string()),
                value_hash: None,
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
                context: None,
                incognito: false,
            },
            RecordedEvent::Navigate {
                url: "http://127.0.0.1:8080/".to_string(),
                context: None,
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

    #[test]
    fn synthesizes_multi_context_switches_tabs_reads_and_copy_dataflow_correlation() {
        let secret_token_hash = fingerprint_value("TOK-SECRET-9988").expect("hash >= 6 chars");
        let events = vec![
            RecordedEvent::Open {
                url: "http://127.0.0.1:8080/reg".to_string(),
                connect: None,
                profile: None,
                context: Some("reg".to_string()),
                incognito: true,
            },
            // Redundant no-op switch to already-active context must be coalesced away.
            RecordedEvent::SwitchContext {
                context: "reg".to_string(),
            },
            RecordedEvent::Open {
                url: "http://127.0.0.1:8080/platform".to_string(),
                connect: Some("http://127.0.0.1:9222".to_string()),
                profile: None,
                context: Some("platform_a".to_string()),
                incognito: false,
            },
            RecordedEvent::SwitchTab {
                url_contains: Some("/popup".to_string()),
                title_contains: None,
                index: None,
            },
            // Copy of an auth URL (unused short copy "ok" must NOT promote).
            RecordedEvent::Copy {
                locator: loc_css("#short-tag"),
                value: Some("ok".to_string()),
                value_hash: None,
                attribute: None,
                hint: Some("short_tag".to_string()),
                sensitive: false,
            },
            RecordedEvent::Copy {
                locator: RecordedLocator {
                    testid: Some("auth-link".to_string()),
                    ..Default::default()
                },
                value: Some("http://127.0.0.1:8080/verify?code=AUTH-XYZ-99".to_string()),
                value_hash: None,
                attribute: None,
                hint: Some("auth-link".to_string()),
                sensitive: false,
            },
            // Sensitive copy carrying ONLY a fingerprint (no plaintext value!).
            RecordedEvent::Copy {
                locator: RecordedLocator {
                    testid: Some("auth-token".to_string()),
                    ..Default::default()
                },
                value: None,
                value_hash: Some(secret_token_hash.clone()),
                attribute: None,
                hint: Some("auth-token".to_string()),
                sensitive: true,
            },
            // Explicit URL extraction via Alt+Shift+U.
            RecordedEvent::Read {
                locator: None,
                var_name: Some("platform_url".to_string()),
                field: Some("url".to_string()),
                attribute: None,
                value: Some("http://127.0.0.1:8080/platform/popup".to_string()),
                value_hash: None,
                sensitive: false,
            },
            RecordedEvent::SwitchContext {
                context: "reg".to_string(),
            },
            // Navigate using the copied URL -> promotes `#auth-link` copy BEFORE switch_context!
            RecordedEvent::Navigate {
                url: "http://127.0.0.1:8080/verify?code=AUTH-XYZ-99".to_string(),
                context: None,
            },
            // Explicit element extraction via Alt+Shift+E.
            RecordedEvent::Read {
                locator: Some(RecordedLocator {
                    testid: Some("auth-code".to_string()),
                    ..Default::default()
                }),
                var_name: Some("auth_code".to_string()),
                field: Some("text".to_string()),
                attribute: None,
                value: Some("AUTH-CODE-777".to_string()),
                value_hash: None,
                sensitive: false,
            },
            RecordedEvent::Open {
                url: "http://127.0.0.1:8080/records".to_string(),
                connect: Some("http://127.0.0.1:9223".to_string()),
                profile: None,
                context: Some("browser_b".to_string()),
                incognito: false,
            },
            // Fill referencing explicit Read variable.
            RecordedEvent::Fill {
                locator: loc_css("#record-code"),
                value: "AUTH-CODE-777".to_string(),
                sensitive: false,
                secret_hint: None,
                value_hash: None,
            },
            // Sensitive Fill matching sensitive Copy via fingerprint -> `${auth_token}` with ZERO plaintext!
            RecordedEvent::Fill {
                locator: loc_css("#record-token"),
                value: String::new(),
                sensitive: true,
                secret_hint: Some("record_token".to_string()),
                value_hash: Some(secret_token_hash),
            },
            // Navigate inside `browser_b` must keep `context: browser_b` AND `connect: http://127.0.0.1:9223`.
            RecordedEvent::Navigate {
                url: "http://127.0.0.1:8080/records/done?ref=AUTH-CODE-777".to_string(),
                context: None,
            },
        ];

        let res = synthesize_recording("Cross Browser RPA", &events).expect("synthesize");
        assert!(res.yaml.contains("context: \"reg\""), "{}", res.yaml);
        assert!(res.yaml.contains("incognito: true"), "{}", res.yaml);
        assert!(res.yaml.contains("context: \"platform_a\""), "{}", res.yaml);
        assert!(res.yaml.contains("- browser.switch_tab:"), "{}", res.yaml);
        assert!(
            res.yaml.contains("- browser.switch_context:"),
            "{}",
            res.yaml
        );
        assert!(
            res.yaml.contains("auth_link: \"$.text\""),
            "copied auth link must promote to browser.read save:\n{}",
            res.yaml
        );
        assert!(
            res.yaml.contains("auth_token: \"$.text\""),
            "sensitive copied token must promote to browser.read save:\n{}",
            res.yaml
        );
        assert!(
            res.yaml.contains("platform_url: \"$.url\""),
            "Alt+Shift+U must synthesize browser.wait url_contains + save $.url:\n{}",
            res.yaml
        );
        assert!(
            res.yaml.contains("url: \"${auth_link}\""),
            "navigated URL must correlate to ${{auth_link}}:\n{}",
            res.yaml
        );
        assert!(res.yaml.contains("text: \"${auth_code}\""), "{}", res.yaml);
        assert!(
            res.yaml.contains("text: \"${auth_token}\""),
            "sensitive paste matching copied token must use ${{auth_token}}, not env placeholder:\n{}",
            res.yaml
        );
        assert!(
            res.yaml
                .contains("url: \"http://127.0.0.1:8080/records/done?ref=${auth_code}\""),
            "substring correlation in Navigate must replace captured code:\n{}",
            res.yaml
        );
        assert!(
            !res.yaml.contains("TOK-SECRET-9988"),
            "plaintext secret token must never appear in YAML:\n{}",
            res.yaml
        );
        assert!(
            !res.yaml.contains("short_tag"),
            "short < 6 char copy must never promote:\n{}",
            res.yaml
        );
        assert!(
            res.required_env_vars.is_empty(),
            "in-flow token copy-paste should not invent unused env vars: {:?}",
            res.required_env_vars
        );
        // Verify promoted `browser.read` for `auth_link` appears BEFORE `browser.switch_context` to `reg`.
        let read_pos = res
            .yaml
            .find("auth_link: \"$.text\"")
            .expect("auth_link save");
        let switch_pos = res
            .yaml
            .find("- browser.switch_context:")
            .expect("switch_context");
        assert!(
            read_pos < switch_pos,
            "promoted copy read must be placed at copy site before switch_context:\n{}",
            res.yaml
        );
        // Verify Navigate inside `browser_b` kept `connect: "http://127.0.0.1:9223"`.
        assert_eq!(
            res.yaml
                .matches("connect: \"http://127.0.0.1:9223\"")
                .count(),
            2,
            "browser_b Navigate must preserve connect option for ensure_same_options:\n{}",
            res.yaml
        );
    }

    #[test]
    fn rejects_incognito_combined_with_profile_in_open_event() {
        let events = vec![RecordedEvent::Open {
            url: "https://example.test".to_string(),
            connect: None,
            profile: Some("work".to_string()),
            context: Some("reg".to_string()),
            incognito: true,
        }];
        let err = synthesize_recording("Bad Incognito", &events).expect_err("must reject");
        assert!(
            err.contains("incognito") && err.contains("profile"),
            "{err}"
        );
    }

    #[test]
    fn browser_read_and_promoted_copy_never_leak_secrets_or_bake_dynamic_text_locators() {
        let secret_tok = "TOK-SECRET-9988";
        let secret_hash = fingerprint_value(secret_tok).expect("secret hash");
        let events = vec![
            RecordedEvent::Open {
                url: "http://127.0.0.1:8080/auth".to_string(),
                connect: None,
                profile: None,
                context: None,
                incognito: false,
            },
            // Case 1: sensitive `<div id="auth-token" role="status">TOK-SECRET-9988</div>`
            // even if a caller supplied text/name derived from innerText, must pick `#auth-token`.
            RecordedEvent::Read {
                locator: Some(RecordedLocator {
                    role: Some("status".to_string()),
                    name: Some(secret_tok.to_string()),
                    text: Some(secret_tok.to_string()),
                    css: Some("#auth-token".to_string()),
                    ..Default::default()
                }),
                var_name: Some("auth_token".to_string()),
                field: Some("text".to_string()),
                attribute: None,
                value: None,
                value_hash: Some(secret_hash.clone()),
                sensitive: true,
            },
            // Case 2: sensitive `<div aria-label="Auth Token">TOK-SECRET-9988</div>` via copy-paste
            // without testid/role/#id must emit structural CSS, never `text: "TOK-SECRET-9988"`.
            RecordedEvent::Copy {
                locator: RecordedLocator {
                    name: Some("Auth Token".to_string()),
                    text: Some(secret_tok.to_string()),
                    css: Some("div > div:nth-of-type(2)".to_string()),
                    ..Default::default()
                },
                value: None,
                value_hash: Some(secret_hash.clone()),
                attribute: None,
                hint: Some("copied_secret".to_string()),
                sensitive: true,
            },
            RecordedEvent::Fill {
                locator: RecordedLocator {
                    css: Some("#paste-secret".to_string()),
                    ..Default::default()
                },
                value: String::new(),
                sensitive: true,
                secret_hint: Some("paste_secret".to_string()),
                value_hash: Some(secret_hash),
            },
            // Case 3: non-sensitive dynamic `<span class="verify-code">AUTH-998877</span>`
            // must use structural CSS instead of `text: "AUTH-998877"` so future runs replay.
            RecordedEvent::Read {
                locator: Some(RecordedLocator {
                    text: Some("AUTH-998877".to_string()),
                    css: Some("main > span".to_string()),
                    ..Default::default()
                }),
                var_name: Some("verify_code".to_string()),
                field: Some("text".to_string()),
                attribute: None,
                value: Some("AUTH-998877".to_string()),
                value_hash: None,
                sensitive: false,
            },
            // Case 4: sensitive `<div role="status">` with non-stable CSS and secret-like `name`
            // (even without `value` or `value_hash`) must fall back to `css`, never leaking `name`
            // into selector or variable name.
            RecordedEvent::Read {
                locator: Some(RecordedLocator {
                    role: Some("status".to_string()),
                    name: Some("RAW-CRED-4455".to_string()),
                    css: Some("section > div:nth-of-type(3)".to_string()),
                    ..Default::default()
                }),
                var_name: None,
                field: Some("text".to_string()),
                attribute: None,
                value: None,
                value_hash: None,
                sensitive: true,
            },
        ];

        let res = synthesize_recording("Safe Read Locators", &events).expect("synthesize");
        assert!(
            !res.yaml.contains(secret_tok),
            "plaintext secret leaked into YAML:\n{}",
            res.yaml
        );
        assert!(
            !res.yaml.contains("RAW-CRED-4455") && !res.yaml.contains("raw_cred_4455"),
            "sensitive locator.name leaked into YAML:\n{}",
            res.yaml
        );
        assert!(
            !res.yaml.contains("AUTH-998877"),
            "dynamic live innerText must not be baked into browser.read locator:\n{}",
            res.yaml
        );
        assert!(res.yaml.contains("css: \"#auth-token\""), "{}", res.yaml);
        assert!(
            res.yaml.contains("css: \"main > span\""),
            "expected structural css for dynamic span:\n{}",
            res.yaml
        );
        assert!(
            res.yaml.contains("css: \"section > div:nth-of-type(3)\""),
            "expected structural css fallback for sensitive role element:\n{}",
            res.yaml
        );

        // Case 5: a Read event with ONLY a `text` locator has no structural anchor and must error.
        let text_only = vec![RecordedEvent::Read {
            locator: Some(RecordedLocator {
                text: Some("DYNAMIC-ONLY-999".to_string()),
                ..Default::default()
            }),
            var_name: Some("dyn_code".to_string()),
            field: Some("text".to_string()),
            attribute: None,
            value: Some("DYNAMIC-ONLY-999".to_string()),
            value_hash: None,
            sensitive: false,
        }];
        assert!(
            synthesize_recording("Text Only Read", &text_only).is_err(),
            "read with only dynamic text locator must be rejected"
        );
    }
}

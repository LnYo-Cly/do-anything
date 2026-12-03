//! Declarative CDP `Fetch` network mocking (`browser.mock`).
//!
//! Rules are strictly static (URL wildcard + optional HTTP method -> static
//! fulfill or abort, with optional bounded delay and hit limit), persisted
//! across detached `da session` commands, and cleaned up on session close.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::mask_sensitive_value;

/// Maximum artificial delay allowed for a mocked response, in milliseconds.
pub const MAX_DELAY_MS: u64 = 60_000;

/// Maximum number of active mock rules allowed in a single browser session.
pub const MAX_ACTIVE_RULES: usize = 128;

/// CDP `Network.ErrorReason` values accepted by `browser.mock.abort`.
pub const ABORT_REASONS: [&str; 13] = [
    "Failed",
    "Aborted",
    "TimedOut",
    "AccessDenied",
    "ConnectionClosed",
    "ConnectionReset",
    "ConnectionRefused",
    "ConnectionAborted",
    "ConnectionFailed",
    "NameNotResolved",
    "InternetDisconnected",
    "BlockedByClient",
    "BlockedByResponse",
];

/// Arguments accepted by `browser.mock`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MockArgs {
    /// Remove every active mock rule and disable CDP `Fetch` interception.
    #[serde(default)]
    pub clear: Option<bool>,
    /// URL pattern to intercept (`*` matches any sequence, `?` matches one character).
    #[serde(default)]
    pub url_pattern: Option<String>,
    /// Optional HTTP method filter (case-insensitive, e.g. `GET`, `POST`).
    #[serde(default)]
    pub method: Option<String>,
    /// HTTP status code for a fulfilled response (`100..=599`). Defaults to `200`.
    #[serde(default)]
    pub status: Option<u16>,
    /// Optional HTTP response headers for a fulfilled response.
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
    /// Raw UTF-8 response body. Mutually exclusive with `json` and `abort`.
    #[serde(default)]
    pub body: Option<String>,
    /// JSON response payload (auto-sets `content-type: application/json` if absent).
    /// Mutually exclusive with `body` and `abort`.
    #[serde(default)]
    pub json: Option<Value>,
    /// Abort matching requests with a CDP network error reason.
    /// Mutually exclusive with `status`, `headers`, `body`, and `json`.
    #[serde(default)]
    pub abort: Option<String>,
    /// Optional artificial delay before fulfilling or aborting, in milliseconds (`0..=60000`).
    #[serde(default)]
    pub delay_ms: Option<u64>,
    /// Optional maximum number of matching requests handled by this rule (`>= 1`).
    #[serde(default)]
    pub times: Option<u32>,
}

/// Action taken when a [`FetchMockRule`] matches a paused CDP `Fetch` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FetchMockAction {
    Fulfill {
        status: u16,
        headers: Vec<(String, String)>,
        body_base64: String,
    },
    Abort {
        reason: String,
    },
}

/// One validated, serializable CDP `Fetch` interception rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchMockRule {
    pub url_pattern: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub action: FetchMockAction,
    #[serde(default)]
    pub delay_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_times: Option<u32>,
}

/// Parsed command derived from [`MockArgs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockCommand {
    Clear,
    Add(FetchMockRule),
}

impl FetchMockRule {
    /// Returns whether this rule matches the given request URL and HTTP method.
    pub fn matches(&self, url: &str, method: &str) -> bool {
        if let Some(expected_method) = &self.method
            && !expected_method.eq_ignore_ascii_case(method)
        {
            return false;
        }
        wildcard_match(&self.url_pattern, url)
    }
}

/// Builds the self-contained JSON Schema for `browser.mock`.
pub fn mock_args_schema() -> Value {
    let abort_enum: Vec<Value> = ABORT_REASONS
        .iter()
        .map(|s| Value::String((*s).to_string()))
        .collect();
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "clear": {
                "type": "boolean",
                "const": true,
                "description": "Clear every active mock rule and disable CDP `Fetch` interception. Cannot be combined with rule fields."
            },
            "url_pattern": {
                "type": "string",
                "minLength": 1,
                "description": "URL pattern to intercept (`*` matches any sequence, `?` matches a single character)."
            },
            "method": {
                "type": "string",
                "minLength": 1,
                "pattern": "^[A-Za-z0-9!#$%&'*+.^_`|~-]+$",
                "description": "Optional HTTP method filter (case-insensitive, e.g. `GET`, `POST`)."
            },
            "status": {
                "type": "integer",
                "minimum": 100,
                "maximum": 599,
                "description": "HTTP status code for a fulfilled response (100 to 599). Defaults to 200."
            },
            "headers": {
                "type": "object",
                "additionalProperties": { "type": "string" },
                "description": "Optional HTTP response headers for a fulfilled response."
            },
            "body": {
                "type": "string",
                "description": "Raw UTF-8 response body. Cannot be combined with `json` or `abort`."
            },
            "json": {
                "description": "JSON response payload serialized to UTF-8 (sets `content-type: application/json` if absent). Cannot be combined with `body` or `abort`."
            },
            "abort": {
                "type": "string",
                "enum": abort_enum,
                "description": "Abort matching requests with a CDP network error reason. Cannot be combined with `status`, `headers`, `body`, or `json`."
            },
            "delay_ms": {
                "type": "integer",
                "minimum": 0,
                "maximum": MAX_DELAY_MS,
                "description": "Optional artificial delay before fulfilling or aborting, in milliseconds (0 to 60000)."
            },
            "times": {
                "type": "integer",
                "minimum": 1,
                "description": "Optional maximum number of matching requests handled by this rule."
            }
        },
        "oneOf": [
            {
                "required": ["clear"],
                "not": {
                    "anyOf": [
                        { "required": ["url_pattern"] },
                        { "required": ["method"] },
                        { "required": ["status"] },
                        { "required": ["headers"] },
                        { "required": ["body"] },
                        { "required": ["json"] },
                        { "required": ["abort"] },
                        { "required": ["delay_ms"] },
                        { "required": ["times"] }
                    ]
                }
            },
            {
                "required": ["url_pattern"],
                "not": {
                    "anyOf": [
                        { "required": ["clear"] },
                        { "required": ["body", "json"] },
                        { "required": ["abort", "status"] },
                        { "required": ["abort", "headers"] },
                        { "required": ["abort", "body"] },
                        { "required": ["abort", "json"] }
                    ]
                }
            }
        ]
    })
}

/// Validates and compiles [`MockArgs`] into a [`MockCommand`].
pub fn compile_mock_args(args: &MockArgs) -> Result<MockCommand, String> {
    if let Some(clear) = args.clear {
        if !clear {
            return Err(
                "invalid arguments: `clear` only accepts `true`; omit it when registering a mock rule"
                    .to_string(),
            );
        }
        for (field, present) in [
            ("url_pattern", args.url_pattern.is_some()),
            ("method", args.method.is_some()),
            ("status", args.status.is_some()),
            ("headers", args.headers.is_some()),
            ("body", args.body.is_some()),
            ("json", args.json.is_some()),
            ("abort", args.abort.is_some()),
            ("delay_ms", args.delay_ms.is_some()),
            ("times", args.times.is_some()),
        ] {
            if present {
                return Err(format!(
                    "invalid arguments: `clear: true` cannot be combined with `{field}`"
                ));
            }
        }
        return Ok(MockCommand::Clear);
    }

    let url_pattern = args
        .url_pattern
        .as_deref()
        .ok_or_else(|| {
            "invalid arguments: `browser.mock` requires `url_pattern` (or `clear: true`)"
                .to_string()
        })?
        .trim();
    if url_pattern.is_empty() || url_pattern.chars().any(char::is_control) {
        return Err(
            "invalid arguments: `url_pattern` must be a non-empty pattern without control characters"
                .to_string(),
        );
    }

    let method = match &args.method {
        Some(raw) => {
            if raw.is_empty() || !raw.chars().all(is_http_token_char) {
                return Err(format!(
                    "invalid arguments: `method` `{raw}` must be a valid HTTP method token such as `GET` or `POST`"
                ));
            }
            Some(raw.to_ascii_uppercase())
        }
        None => None,
    };

    let delay_ms = args.delay_ms.unwrap_or(0);
    if delay_ms > MAX_DELAY_MS {
        return Err(format!(
            "invalid arguments: `delay_ms` must be at most {MAX_DELAY_MS}"
        ));
    }

    if let Some(times) = args.times
        && times == 0
    {
        return Err("invalid arguments: `times` must be at least 1".to_string());
    }

    let action = if let Some(reason) = &args.abort {
        for (field, present) in [
            ("status", args.status.is_some()),
            ("headers", args.headers.is_some()),
            ("body", args.body.is_some()),
            ("json", args.json.is_some()),
        ] {
            if present {
                return Err(format!(
                    "invalid arguments: `abort` cannot be combined with `{field}`"
                ));
            }
        }
        if !ABORT_REASONS.contains(&reason.as_str()) {
            return Err(format!(
                "invalid arguments: unknown `abort` reason `{reason}`; valid reasons are {}",
                ABORT_REASONS.join(", ")
            ));
        }
        FetchMockAction::Abort {
            reason: reason.clone(),
        }
    } else {
        if args.body.is_some() && args.json.is_some() {
            return Err(
                "invalid arguments: give either `body` or `json` in `browser.mock`, not both"
                    .to_string(),
            );
        }
        let status = args.status.unwrap_or(200);
        if !(100..=599).contains(&status) {
            return Err(format!(
                "invalid arguments: `status` ({status}) must be between 100 and 599"
            ));
        }
        let mut headers = Vec::new();
        let mut has_content_type = false;
        if let Some(map) = &args.headers {
            for (name, value) in map {
                if name.is_empty() || !name.chars().all(is_http_token_char) {
                    return Err(format!(
                        "invalid arguments: header name `{name}` is not a valid HTTP header token"
                    ));
                }
                if value.contains(['\r', '\n']) {
                    return Err(format!(
                        "invalid arguments: header `{name}` value must not contain CR or LF"
                    ));
                }
                if name.eq_ignore_ascii_case("content-type") {
                    has_content_type = true;
                }
                headers.push((name.clone(), value.clone()));
            }
        }
        let body_bytes = if let Some(json_val) = &args.json {
            if !has_content_type {
                headers.push(("content-type".to_string(), "application/json".to_string()));
            }
            serde_json::to_vec(json_val).map_err(|error| {
                format!("invalid arguments: could not serialize `json` payload: {error}")
            })?
        } else if let Some(body) = &args.body {
            body.as_bytes().to_vec()
        } else {
            Vec::new()
        };
        FetchMockAction::Fulfill {
            status,
            headers,
            body_base64: encode_base64(&body_bytes),
        }
    };

    Ok(MockCommand::Add(FetchMockRule {
        url_pattern: url_pattern.to_string(),
        method,
        action,
        delay_ms,
        remaining_times: args.times,
    }))
}

/// Redacts sensitive HTTP header values in `browser.mock` arguments before they
/// enter reports or session logs.
pub fn redact_mock_args(args: &Value, preserve_placeholders: bool) -> Value {
    let mut redacted = args.clone();
    let Some(root) = redacted.as_object_mut() else {
        return redacted;
    };
    if let Some(Value::Object(headers)) = root.get_mut("headers") {
        for (name, val) in headers.iter_mut() {
            if is_sensitive_header_name(name) {
                mask_sensitive_value(val, preserve_placeholders);
            }
        }
    }
    redacted
}

fn is_sensitive_header_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-auth-token"
    )
}

fn is_http_token_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(
            ch,
            '!' | '#'
                | '$'
                | '%'
                | '&'
                | '\''
                | '*'
                | '+'
                | '-'
                | '.'
                | '^'
                | '_'
                | '`'
                | '|'
                | '~'
        )
}

/// Matches `text` against a wildcard `pattern` supporting `*` (0+ chars) and `?` (1 char).
///
/// Uses a linear two-pointer algorithm without recursion or regex backtracking.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Encodes `bytes` to standard base64 (RFC 4648) with `=` padding.
pub fn encode_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let (chunks, rem) = bytes.as_chunks::<3>();
    for chunk in chunks {
        let n = ((u32::from(chunk[0])) << 16) | ((u32::from(chunk[1])) << 8) | u32::from(chunk[2]);
        out.push(ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        out.push(ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        out.push(ALPHABET[(n & 0x3f) as usize] as char);
    }
    match rem.len() {
        1 => {
            let n = u32::from(rem[0]) << 16;
            out.push(ALPHABET[((n >> 18) & 0x3f) as usize] as char);
            out.push(ALPHABET[((n >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        2 => {
            let n = (u32::from(rem[0]) << 16) | (u32::from(rem[1]) << 8);
            out.push(ALPHABET[((n >> 18) & 0x3f) as usize] as char);
            out.push(ALPHABET[((n >> 12) & 0x3f) as usize] as char);
            out.push(ALPHABET[((n >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::browser::decode_base64;

    #[test]
    fn wildcard_matcher_handles_exact_star_question_and_edge_cases() {
        assert!(wildcard_match(
            "*/api/orders*",
            "http://127.0.0.1:8080/api/orders?page=1"
        ));
        assert!(wildcard_match(
            "http://127.0.0.1:*/items/??",
            "http://127.0.0.1:9000/items/42"
        ));
        assert!(!wildcard_match(
            "http://127.0.0.1:*/items/??",
            "http://127.0.0.1:9000/items/420"
        ));
        assert!(wildcard_match("*", "https://example.com/anything"));
        assert!(wildcard_match("", ""));
        assert!(!wildcard_match("", "a"));
        assert!(wildcard_match("***", ""));
        assert!(wildcard_match("a*b*c", "axxxbyyyc"));
        assert!(!wildcard_match("a*b*c", "axxxbyyy"));
    }

    #[test]
    fn base64_encoder_roundtrips_with_decoder() {
        assert_eq!(encode_base64(b""), "");
        for sample in [
            b"M".as_slice(),
            b"Ma".as_slice(),
            b"Man".as_slice(),
            b"{\"ok\":true,\"items\":[1,2,3]}".as_slice(),
            &[0_u8, 1, 2, 253, 254, 255],
        ] {
            let encoded = encode_base64(sample);
            let decoded = decode_base64(&encoded).expect("roundtrip must decode");
            assert_eq!(decoded, sample);
        }
    }

    #[test]
    fn compile_mock_args_validates_modes_and_rejects_conflicts() {
        let clear: MockArgs = serde_json::from_value(json!({ "clear": true })).unwrap();
        assert_eq!(compile_mock_args(&clear), Ok(MockCommand::Clear));

        let json_rule: MockArgs = serde_json::from_value(json!({
            "url_pattern": "*/api/ping",
            "method": "post",
            "status": 201,
            "json": { "pong": true },
            "times": 2,
            "delay_ms": 25
        }))
        .unwrap();
        let compiled = compile_mock_args(&json_rule).expect("valid json mock");
        match compiled {
            MockCommand::Add(rule) => {
                assert_eq!(rule.method.as_deref(), Some("POST"));
                assert_eq!(rule.delay_ms, 25);
                assert_eq!(rule.remaining_times, Some(2));
                assert!(rule.matches("http://127.0.0.1:8080/api/ping", "POST"));
                assert!(!rule.matches("http://127.0.0.1:8080/api/ping", "GET"));
                match rule.action {
                    FetchMockAction::Fulfill {
                        status,
                        headers,
                        body_base64,
                    } => {
                        assert_eq!(status, 201);
                        assert!(
                            headers
                                .iter()
                                .any(|(k, v)| k == "content-type" && v == "application/json")
                        );
                        let body = decode_base64(&body_base64).unwrap();
                        assert_eq!(String::from_utf8(body).unwrap(), "{\"pong\":true}");
                    }
                    FetchMockAction::Abort { .. } => panic!("expected fulfill"),
                }
            }
            MockCommand::Clear => panic!("expected add"),
        }

        let abort_rule: MockArgs = serde_json::from_value(json!({
            "url_pattern": "*/api/fail",
            "abort": "ConnectionRefused"
        }))
        .unwrap();
        assert!(matches!(
            compile_mock_args(&abort_rule),
            Ok(MockCommand::Add(FetchMockRule {
                action: FetchMockAction::Abort { .. },
                ..
            }))
        ));

        for bad in [
            json!({}),
            json!({ "clear": false }),
            json!({ "clear": true, "url_pattern": "*/api/*" }),
            json!({ "url_pattern": "   " }),
            json!({ "url_pattern": "*/api", "body": "a", "json": { "a": 1 } }),
            json!({ "url_pattern": "*/api", "abort": "Failed", "status": 500 }),
            json!({ "url_pattern": "*/api", "abort": "NotARealReason" }),
            json!({ "url_pattern": "*/api", "status": 99 }),
            json!({ "url_pattern": "*/api", "status": 600 }),
            json!({ "url_pattern": "*/api", "times": 0 }),
            json!({ "url_pattern": "*/api", "delay_ms": MAX_DELAY_MS + 1 }),
            json!({ "url_pattern": "*/api", "method": "BAD METHOD" }),
            json!({ "url_pattern": "*/api", "headers": { "Bad Header": "1" } }),
            json!({ "url_pattern": "*/api", "headers": { "x-ok": "bad\r\nval" } }),
        ] {
            let parsed: MockArgs = serde_json::from_value(bad.clone()).unwrap();
            assert!(
                compile_mock_args(&parsed).is_err(),
                "expected invalid mock args to be rejected: {bad}"
            );
        }
    }

    #[test]
    fn redact_mock_args_masks_sensitive_headers_and_preserves_placeholders() {
        let raw = json!({
            "url_pattern": "*/api/*",
            "headers": {
                "Authorization": "${env:API_TOKEN}",
                "Set-Cookie": "sid=raw-secret",
                "X-Custom": "public-val"
            }
        });
        let kept = redact_mock_args(&raw, true);
        assert_eq!(kept["headers"]["Authorization"], "${env:API_TOKEN}");
        assert_eq!(kept["headers"]["Set-Cookie"], "***");
        assert_eq!(kept["headers"]["X-Custom"], "public-val");

        let scrubbed = redact_mock_args(&raw, false);
        assert_eq!(scrubbed["headers"]["Authorization"], "***");
        assert_eq!(scrubbed["headers"]["Set-Cookie"], "***");
        assert_eq!(scrubbed["headers"]["X-Custom"], "public-val");
    }
}

//! Environment and optional model preflight diagnostics (`da doctor`).
//!
//! By default `da doctor` runs strictly offline with zero network calls and
//! zero model tokens, inspecting compiled drivers and local toolchains
//! (Chrome/Chromium, `adb`, desktop accessibility backends, local OCR).
//! Only when `verify_model` is explicitly requested alongside `--model` or
//! `--model-hook` (or `DA_MODEL` / `DA_MODEL_HOOK`) does `da doctor` issue a
//! single minimal text-only connectivity probe.

use std::collections::BTreeSet;
#[cfg(any(feature = "android", not(feature = "desktop")))]
#[cfg(any(
    feature = "android",
    not(any(feature = "browser", feature = "android", feature = "desktop"))
))]
use std::process::Command;
use std::time::Instant;

use serde_json::{Map, Value, json};

use crate::core::output::{Format, Rendered};
#[cfg(feature = "browser")]
use crate::core::paths;
use crate::core::secrets::Secrets;
use crate::exit::ExitCode;
use crate::session::model_hook::{
    BuiltinModelSpec, DEFAULT_HOOK_TIMEOUT_MS, JudgeParams, ModelHookSpec, call_judge as hook_judge,
};
use crate::session::{ModelBackend, resolve_standalone_model_backend};

/// Individual diagnostic areas selectable via `da doctor --check <AREA>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DoctorCheckName {
    /// Compiled Cargo drivers and protocol features.
    Drivers,
    /// Chrome / Chromium discovery for `browser.*`.
    Browser,
    /// `adb` binary and attached devices for `android.*`.
    Android,
    /// Native desktop GUI backend readiness for `desktop.*`.
    Desktop,
    /// Local zero-token OCR engine availability.
    Ocr,
    /// Model configuration validation and opt-in `--verify-model` connectivity probe.
    Model,
}

impl DoctorCheckName {
    /// Canonical lowercase name accepted by `--check`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Drivers => "drivers",
            Self::Browser => "browser",
            Self::Android => "android",
            Self::Desktop => "desktop",
            Self::Ocr => "ocr",
            Self::Model => "model",
        }
    }

    /// Parses one `--check` argument value.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "drivers" => Ok(Self::Drivers),
            "browser" => Ok(Self::Browser),
            "android" => Ok(Self::Android),
            "desktop" => Ok(Self::Desktop),
            "ocr" => Ok(Self::Ocr),
            "model" => Ok(Self::Model),
            other => Err(format!(
                "unknown doctor check `{other}`; expected one of: drivers, browser, android, desktop, ocr, model"
            )),
        }
    }

    /// All checks in deterministic reporting order.
    pub fn all() -> &'static [Self] {
        &[
            Self::Drivers,
            Self::Browser,
            Self::Android,
            Self::Desktop,
            Self::Ocr,
            Self::Model,
        ]
    }
}

/// Severity of one diagnostic check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoctorStatus {
    /// Capability is ready.
    Ok,
    /// Non-blocking caveat (for example optional OCR or 0 attached Android devices).
    Warn,
    /// Blocking environment failure.
    Error,
    /// Feature is not compiled into this binary.
    Skipped,
}

impl DoctorStatus {
    /// Lowercase status identifier used in JSON output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Error => "error",
            Self::Skipped => "skipped",
        }
    }

    /// Uppercase label used in human-readable text output.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
            Self::Skipped => "SKIP",
        }
    }
}

/// Configuration for one `da doctor` execution.
#[derive(Debug, Clone)]
pub struct DoctorOptions {
    /// Optional subset of checks to run. When empty, runs every applicable check.
    pub checks: Vec<DoctorCheckName>,
    /// Explicitly issue a single minimal model connectivity probe.
    pub verify_model: bool,
    /// Timeout in milliseconds for `--verify-model`.
    pub timeout_ms: u64,
    /// Optional built-in model specification (`--model` and related flags).
    pub model: Option<BuiltinModelSpec>,
    /// Optional external JSON-RPC model hook specification (`--model-hook`).
    pub model_hook: Option<ModelHookSpec>,
}

impl Default for DoctorOptions {
    fn default() -> Self {
        Self {
            checks: Vec::new(),
            verify_model: false,
            timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
            model: None,
            model_hook: None,
        }
    }
}

/// Result of one diagnostic check.
#[derive(Debug, Clone)]
pub struct DoctorCheck {
    /// Check identifier.
    pub name: &'static str,
    /// Outcome severity.
    pub status: DoctorStatus,
    /// Single-line summary of what was found.
    pub summary: String,
    /// Optional structured detail (redacted).
    pub detail: Option<String>,
    /// Actionable next step when status is `warn` or `error`.
    pub hint: Option<String>,
    /// Optional probe latency in milliseconds.
    pub latency_ms: Option<u64>,
    /// Optional token/compute usage returned by `--verify-model`.
    pub usage: Option<Value>,
}

/// Aggregated result of `da doctor`.
#[derive(Debug, Clone)]
pub struct DoctorReport {
    /// Whether no blocking error occurred.
    pub ok: bool,
    /// Crate version string.
    pub version: &'static str,
    /// Operating system (`std::env::consts::OS`).
    pub os: &'static str,
    /// Target architecture (`std::env::consts::ARCH`).
    pub arch: &'static str,
    /// Cargo features compiled into this binary.
    pub features: Vec<&'static str>,
    /// Executed check results in deterministic order.
    pub checks: Vec<DoctorCheck>,
    /// Process exit code for this report.
    pub exit_code: ExitCode,
}

/// Returns the list of Cargo feature flags compiled into this `da` binary.
pub fn compiled_features() -> Vec<&'static str> {
    vec![
        #[cfg(feature = "http")]
        "http",
        #[cfg(feature = "cli")]
        "cli",
        #[cfg(feature = "proc")]
        "proc",
        #[cfg(feature = "log")]
        "log",
        #[cfg(feature = "fs")]
        "fs",
        #[cfg(feature = "db")]
        "db",
        #[cfg(feature = "mysql")]
        "mysql",
        #[cfg(feature = "redis")]
        "redis",
        #[cfg(feature = "browser")]
        "browser",
        #[cfg(feature = "live-preview")]
        "live-preview",
        #[cfg(feature = "android")]
        "android",
        #[cfg(feature = "desktop")]
        "desktop",
        #[cfg(feature = "mcp")]
        "mcp",
        #[cfg(feature = "plugin")]
        "plugin",
        #[cfg(feature = "ai")]
        "ai",
    ]
}

/// Runs the requested offline (and optional `--verify-model`) diagnostics.
pub fn run_doctor(options: &DoctorOptions) -> DoctorReport {
    let explicit_filter = !options.checks.is_empty();
    let selected: Vec<DoctorCheckName> = if explicit_filter {
        let mut set = BTreeSet::new();
        for &c in &options.checks {
            set.insert(c);
        }
        if options.verify_model {
            set.insert(DoctorCheckName::Model);
        }
        DoctorCheckName::all()
            .iter()
            .copied()
            .filter(|c| set.contains(c))
            .collect()
    } else {
        DoctorCheckName::all().to_vec()
    };

    let features = compiled_features();
    let mut secrets = Secrets::new();
    let mut checks = Vec::with_capacity(selected.len());
    let mut exit_code = ExitCode::Success;

    for check in selected {
        let (result, override_exit) = match check {
            DoctorCheckName::Drivers => (check_drivers(&features), None),
            DoctorCheckName::Browser => (check_browser(explicit_filter), None),
            DoctorCheckName::Android => (check_android(explicit_filter), None),
            DoctorCheckName::Desktop => (check_desktop(explicit_filter), None),
            DoctorCheckName::Ocr => (check_ocr(), None),
            DoctorCheckName::Model => check_model(options, &mut secrets),
        };
        if let Some(code) = override_exit {
            exit_code = higher_priority_exit(exit_code, code);
        } else if result.status == DoctorStatus::Error {
            exit_code = higher_priority_exit(exit_code, ExitCode::Environment);
        }
        checks.push(redact_check(result, &secrets));
    }

    DoctorReport {
        ok: exit_code == ExitCode::Success,
        version: env!("CARGO_PKG_VERSION"),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        features,
        checks,
        exit_code,
    }
}

fn higher_priority_exit(current: ExitCode, next: ExitCode) -> ExitCode {
    fn rank(code: ExitCode) -> u8 {
        match code {
            ExitCode::Usage => 4,
            ExitCode::InvalidCase => 3,
            ExitCode::Timeout => 2,
            ExitCode::Environment => 1,
            _ => 0,
        }
    }
    if rank(next) > rank(current) {
        next
    } else {
        current
    }
}

fn redact_check(mut check: DoctorCheck, secrets: &Secrets) -> DoctorCheck {
    check.summary = secrets.redact(&check.summary);
    check.detail = check.detail.map(|d| secrets.redact(&d));
    check.hint = check.hint.map(|h| secrets.redact(&h));
    check.usage = check.usage.map(|u| secrets.redact_json(&u));
    check
}

fn check_drivers(features: &[&'static str]) -> DoctorCheck {
    let summary = if features.is_empty() {
        "compiled with --no-default-features (core engine only)".to_string()
    } else {
        format!(
            "{} features compiled: {}",
            features.len(),
            features.join(", ")
        )
    };
    DoctorCheck {
        name: DoctorCheckName::Drivers.as_str(),
        status: DoctorStatus::Ok,
        summary,
        detail: None,
        hint: None,
        latency_ms: None,
        usage: None,
    }
}

fn check_browser(explicit: bool) -> DoctorCheck {
    #[cfg(feature = "browser")]
    {
        let _ = explicit;
        match crate::drivers::browser::launch::probe_browser() {
            Ok(path) => {
                let display = paths::display(&path);
                DoctorCheck {
                    name: DoctorCheckName::Browser.as_str(),
                    status: DoctorStatus::Ok,
                    summary: format!("Chrome/Chromium found at `{display}`"),
                    detail: Some(display),
                    hint: None,
                    latency_ms: None,
                    usage: None,
                }
            }
            Err(message) => DoctorCheck {
                name: DoctorCheckName::Browser.as_str(),
                status: DoctorStatus::Error,
                summary: "Chrome/Chromium executable not found".to_string(),
                detail: Some(message),
                hint: Some(
                    "Install Chrome or Chromium, or set `DA_CHROME` to its executable path."
                        .to_string(),
                ),
                latency_ms: None,
                usage: None,
            },
        }
    }
    #[cfg(not(feature = "browser"))]
    {
        DoctorCheck {
            name: DoctorCheckName::Browser.as_str(),
            status: if explicit {
                DoctorStatus::Warn
            } else {
                DoctorStatus::Skipped
            },
            summary: "browser driver not compiled into this binary".to_string(),
            detail: None,
            hint: explicit
                .then(|| "Rebuild or install with the default `browser` feature.".to_string()),
            latency_ms: None,
            usage: None,
        }
    }
}

fn check_android(explicit: bool) -> DoctorCheck {
    #[cfg(feature = "android")]
    {
        let _ = explicit;
        let program = std::env::var_os("DA_ADB")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| std::ffi::OsString::from("adb"));
        match Command::new(&program).arg("version").output() {
            Ok(out) if out.status.success() => {
                let first = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .unwrap_or("adb")
                    .trim()
                    .to_string();
                let devices = Command::new(&program)
                    .arg("devices")
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| {
                        String::from_utf8_lossy(&o.stdout)
                            .lines()
                            .skip(1)
                            .filter(|line| line.split_whitespace().nth(1) == Some("device"))
                            .count()
                    });
                match devices {
                    Some(0) => DoctorCheck {
                        name: DoctorCheckName::Android.as_str(),
                        status: DoctorStatus::Warn,
                        summary: format!("{first}; 0 attached devices"),
                        detail: None,
                        hint: Some(
                            "Connect an Android device with USB debugging enabled or start an emulator."
                                .to_string(),
                        ),
                        latency_ms: None,
                        usage: None,
                    },
                    Some(n) => DoctorCheck {
                        name: DoctorCheckName::Android.as_str(),
                        status: DoctorStatus::Ok,
                        summary: format!("{first}; {n} device(s) online"),
                        detail: None,
                        hint: None,
                        latency_ms: None,
                        usage: None,
                    },
                    None => DoctorCheck {
                        name: DoctorCheckName::Android.as_str(),
                        status: DoctorStatus::Ok,
                        summary: first,
                        detail: None,
                        hint: None,
                        latency_ms: None,
                        usage: None,
                    },
                }
            }
            Ok(out) => DoctorCheck {
                name: DoctorCheckName::Android.as_str(),
                status: DoctorStatus::Error,
                summary: format!("adb exited with status {}", out.status),
                detail: Some(String::from_utf8_lossy(&out.stderr).trim().to_string()),
                hint: Some("Check `DA_ADB` or install Android Platform Tools (`adb`).".to_string()),
                latency_ms: None,
                usage: None,
            },
            Err(err) => DoctorCheck {
                name: DoctorCheckName::Android.as_str(),
                status: DoctorStatus::Error,
                summary: "adb executable not found".to_string(),
                detail: Some(err.to_string()),
                hint: Some(
                    "Install Android Platform Tools and add `adb` to PATH, or set `DA_ADB`."
                        .to_string(),
                ),
                latency_ms: None,
                usage: None,
            },
        }
    }
    #[cfg(not(feature = "android"))]
    {
        DoctorCheck {
            name: DoctorCheckName::Android.as_str(),
            status: if explicit {
                DoctorStatus::Warn
            } else {
                DoctorStatus::Skipped
            },
            summary: "android driver not compiled into this binary".to_string(),
            detail: None,
            hint: explicit.then(|| {
                "Rebuild with `--features android` to enable `android.*` steps.".to_string()
            }),
            latency_ms: None,
            usage: None,
        }
    }
}

fn check_desktop(explicit: bool) -> DoctorCheck {
    #[cfg(feature = "desktop")]
    {
        let _ = explicit;
        #[cfg(windows)]
        {
            DoctorCheck {
                name: DoctorCheckName::Desktop.as_str(),
                status: DoctorStatus::Ok,
                summary: "Windows UI Automation (`desktop.*`) backend compiled".to_string(),
                detail: None,
                hint: None,
                latency_ms: None,
                usage: None,
            }
        }
        #[cfg(target_os = "macos")]
        {
            DoctorCheck {
                name: DoctorCheckName::Desktop.as_str(),
                status: DoctorStatus::Ok,
                summary: "macOS AXUIElement (`desktop.*`) backend compiled".to_string(),
                detail: None,
                hint: Some(
                    "Ensure Accessibility and Screen Recording permissions are granted to your terminal."
                        .to_string(),
                ),
                latency_ms: None,
                usage: None,
            }
        }
        #[cfg(target_os = "linux")]
        {
            let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
            if has_x11 {
                DoctorCheck {
                    name: DoctorCheckName::Desktop.as_str(),
                    status: DoctorStatus::Ok,
                    summary: "Linux AT-SPI2 + X11 (`desktop.*`) backend ready (DISPLAY set)"
                        .to_string(),
                    detail: None,
                    hint: None,
                    latency_ms: None,
                    usage: None,
                }
            } else {
                DoctorCheck {
                    name: DoctorCheckName::Desktop.as_str(),
                    status: DoctorStatus::Warn,
                    summary: "Linux AT-SPI2 + X11 backend compiled, but `DISPLAY` is unset"
                        .to_string(),
                    detail: None,
                    hint: Some(
                        "Run under an X11 session or `xvfb-run` when executing `desktop.*` steps."
                            .to_string(),
                    ),
                    latency_ms: None,
                    usage: None,
                }
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            DoctorCheck {
                name: DoctorCheckName::Desktop.as_str(),
                status: DoctorStatus::Warn,
                summary: "desktop backend is not supported on this OS".to_string(),
                detail: None,
                hint: None,
                latency_ms: None,
                usage: None,
            }
        }
    }
    #[cfg(not(feature = "desktop"))]
    {
        DoctorCheck {
            name: DoctorCheckName::Desktop.as_str(),
            status: if explicit {
                DoctorStatus::Warn
            } else {
                DoctorStatus::Skipped
            },
            summary: "desktop driver not compiled into this binary".to_string(),
            detail: None,
            hint: explicit.then(|| {
                "Rebuild with `--features desktop` to enable `desktop.*` steps.".to_string()
            }),
            latency_ms: None,
            usage: None,
        }
    }
}

fn check_ocr() -> DoctorCheck {
    #[cfg(any(feature = "browser", feature = "android", feature = "desktop"))]
    {
        let (available, summary) = crate::drivers::vision::ocr::probe_local_ocr();
        DoctorCheck {
            name: DoctorCheckName::Ocr.as_str(),
            status: if available {
                DoctorStatus::Ok
            } else {
                DoctorStatus::Warn
            },
            summary,
            detail: None,
            hint: (!available).then(|| {
                "Install a platform OCR pack (Windows OCR / macOS Vision) or `tesseract` on PATH."
                    .to_string()
            }),
            latency_ms: None,
            usage: None,
        }
    }
    #[cfg(not(any(feature = "browser", feature = "android", feature = "desktop")))]
    {
        match Command::new("tesseract").arg("--version").output() {
            Ok(out) if out.status.success() => {
                let first = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .unwrap_or("tesseract")
                    .trim()
                    .to_string();
                DoctorCheck {
                    name: DoctorCheckName::Ocr.as_str(),
                    status: DoctorStatus::Ok,
                    summary: format!("tesseract CLI available ({first})"),
                    detail: None,
                    hint: None,
                    latency_ms: None,
                    usage: None,
                }
            }
            _ => DoctorCheck {
                name: DoctorCheckName::Ocr.as_str(),
                status: DoctorStatus::Skipped,
                summary:
                    "local OCR check skipped (no visual driver compiled; `tesseract` not on PATH)"
                        .to_string(),
                detail: None,
                hint: None,
                latency_ms: None,
                usage: None,
            },
        }
    }
}

fn check_model(options: &DoctorOptions, secrets: &mut Secrets) -> (DoctorCheck, Option<ExitCode>) {
    let has_env_model = std::env::var_os("DA_MODEL").is_some_and(|v| !v.is_empty());
    let has_env_hook = std::env::var_os("DA_MODEL_HOOK").is_some_and(|v| !v.is_empty());
    let has_any =
        options.model.is_some() || options.model_hook.is_some() || has_env_model || has_env_hook;

    if !has_any {
        if options.verify_model {
            return (
                DoctorCheck {
                    name: DoctorCheckName::Model.as_str(),
                    status: DoctorStatus::Error,
                    summary: "`--verify-model` requires `--model`, `--model-hook`, `DA_MODEL`, or `DA_MODEL_HOOK`".to_string(),
                    detail: None,
                    hint: Some(
                        "Pass `--model <provider::model>` or `--model-hook <executable>` alongside `--verify-model`."
                            .to_string(),
                    ),
                    latency_ms: None,
                    usage: None,
                },
                Some(ExitCode::Usage),
            );
        }
        return (
            DoctorCheck {
                name: DoctorCheckName::Model.as_str(),
                status: DoctorStatus::Ok,
                summary: "no model configured (offline 0-token default)".to_string(),
                detail: None,
                hint: Some(
                    "Pass `--model` or `--model-hook` with `--verify-model` to probe model connectivity."
                        .to_string(),
                ),
                latency_ms: None,
                usage: None,
            },
            None,
        );
    }

    let backend = match resolve_standalone_model_backend(
        options.model_hook.as_ref(),
        options.model.as_ref(),
        secrets,
    ) {
        Ok(backend) => backend,
        Err((code, _kind, message)) => {
            return (
                DoctorCheck {
                    name: DoctorCheckName::Model.as_str(),
                    status: DoctorStatus::Error,
                    summary: "model configuration is invalid".to_string(),
                    detail: Some(message),
                    hint: Some(
                        "Fix the `--model` / `--model-hook` flags or environment variables."
                            .to_string(),
                    ),
                    latency_ms: None,
                    usage: None,
                },
                Some(code),
            );
        }
    };

    if !options.verify_model {
        let summary = match &backend {
            ModelBackend::Hook(hook) => format!(
                "external model hook configured (`{}`; offline check only, pass `--verify-model` to probe)",
                hook.command
            ),
            #[cfg(feature = "ai")]
            ModelBackend::Builtin(spec) => {
                let mut env_names = BTreeSet::new();
                crate::session::model_ai::collect_env_names(spec, &mut env_names);
                let missing: Vec<String> = env_names
                    .iter()
                    .filter(|name| std::env::var_os(name).is_none_or(|v| v.is_empty()))
                    .cloned()
                    .collect();
                if missing.is_empty() {
                    format!(
                        "built-in model `{}` configured (offline check only; pass `--verify-model` to probe)",
                        spec.model
                    )
                } else {
                    return (
                        DoctorCheck {
                            name: DoctorCheckName::Model.as_str(),
                            status: DoctorStatus::Warn,
                            summary: format!(
                                "built-in model `{}` configured, but env var(s) unset: {}",
                                spec.model,
                                missing.join(", ")
                            ),
                            detail: None,
                            hint: Some(format!(
                                "Export {} before running AI exploration or `--verify-model`.",
                                missing.join(", ")
                            )),
                            latency_ms: None,
                            usage: None,
                        },
                        None,
                    );
                }
            }
            #[cfg(not(feature = "ai"))]
            ModelBackend::Builtin(spec) => {
                return (
                    DoctorCheck {
                        name: DoctorCheckName::Model.as_str(),
                        status: DoctorStatus::Error,
                        summary: format!(
                            "built-in model `{}` requested, but the `ai` feature is not compiled into this binary",
                            spec.model
                        ),
                        detail: None,
                        hint: Some(
                            "Rebuild with `--features ai` (enabled by default) or use `--model-hook`."
                                .to_string(),
                        ),
                        latency_ms: None,
                        usage: None,
                    },
                    Some(ExitCode::Environment),
                );
            }
        };
        return (
            DoctorCheck {
                name: DoctorCheckName::Model.as_str(),
                status: DoctorStatus::Ok,
                summary,
                detail: None,
                hint: None,
                latency_ms: None,
                usage: None,
            },
            None,
        );
    }

    let started = Instant::now();
    let ping_evidence = json!({ "ping": true, "source": "da doctor --verify-model" });
    let params = JudgeParams {
        session_id: "doctor-preflight",
        session_kind: "doctor",
        rubric: "Health check: respond with passed=true and a short rationale confirming connectivity.",
        snapshot: None,
        evidence: Some(&ping_evidence),
        masked_capture: None,
    };

    let outcome = match &backend {
        ModelBackend::Hook(hook) => hook_judge(hook, options.timeout_ms, params, secrets),
        #[cfg(feature = "ai")]
        ModelBackend::Builtin(spec) => {
            crate::session::model_ai::call_judge(spec, options.timeout_ms, params, secrets)
        }
        #[cfg(not(feature = "ai"))]
        ModelBackend::Builtin(_) => Err(crate::session::model_hook::HookError::Environment(
            "built-in `--model` requires the `ai` Cargo feature (enabled by default)".to_string(),
        )),
    };

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match outcome {
        Ok(res) => {
            let model_label = if res.audit.model.trim().is_empty() {
                "model-backend".to_string()
            } else {
                res.audit.model.clone()
            };
            let status = if res.passed {
                DoctorStatus::Ok
            } else {
                DoctorStatus::Warn
            };
            let probe_ms = if res.audit.latency_ms > 0 {
                res.audit.latency_ms
            } else {
                elapsed_ms
            };
            (
                DoctorCheck {
                    name: DoctorCheckName::Model.as_str(),
                    status,
                    summary: format!(
                        "model probe succeeded via `{model_label}` in {probe_ms} ms (passed={})",
                        res.passed
                    ),
                    detail: Some(res.rationale),
                    hint: None,
                    latency_ms: Some(probe_ms),
                    usage: res.audit.usage,
                },
                None,
            )
        }
        Err(err) => {
            let (code, _kind, message) = err.into_code_and_kind();
            (
                DoctorCheck {
                    name: DoctorCheckName::Model.as_str(),
                    status: DoctorStatus::Error,
                    summary: format!("model connectivity probe failed after {elapsed_ms} ms"),
                    detail: Some(message),
                    hint: Some(
                        "Verify the model name, endpoint URL, API key environment variable, or hook executable."
                            .to_string(),
                    ),
                    latency_ms: Some(elapsed_ms),
                    usage: None,
                },
                Some(code),
            )
        }
    }
}

/// Renders a [`DoctorReport`] for text or JSON standard output.
pub fn render_doctor(report: &DoctorReport, format: Format) -> Rendered {
    match format {
        Format::Json => {
            let checks: Vec<Value> = report
                .checks
                .iter()
                .map(|c| {
                    let mut obj = Map::new();
                    obj.insert("name".to_string(), json!(c.name));
                    obj.insert("status".to_string(), json!(c.status.as_str()));
                    obj.insert("summary".to_string(), json!(c.summary));
                    if let Some(detail) = &c.detail {
                        obj.insert("detail".to_string(), json!(detail));
                    }
                    if let Some(hint) = &c.hint {
                        obj.insert("hint".to_string(), json!(hint));
                    }
                    if let Some(ms) = c.latency_ms {
                        obj.insert("latency_ms".to_string(), json!(ms));
                    }
                    if let Some(usage) = &c.usage {
                        obj.insert("usage".to_string(), usage.clone());
                    }
                    Value::Object(obj)
                })
                .collect();
            let payload = json!({
                "ok": report.ok,
                "version": report.version,
                "os": report.os,
                "arch": report.arch,
                "features": report.features,
                "checks": checks,
            });
            Rendered {
                stdout: format!("{payload}\n"),
                stderr: String::new(),
            }
        }
        Format::Text => {
            let mut out = String::new();
            out.push_str(&format!(
                "da doctor {} ({}/{})\n",
                report.version, report.os, report.arch
            ));
            for check in &report.checks {
                out.push_str(&format!(
                    "[{}] {}: {}\n",
                    check.status.label(),
                    check.name,
                    check.summary
                ));
                if let Some(detail) = &check.detail
                    && !detail.is_empty()
                {
                    out.push_str(&format!("  detail: {detail}\n"));
                }
                if let Some(hint) = &check.hint {
                    out.push_str(&format!("  hint: {hint}\n"));
                }
            }
            Rendered {
                stdout: out,
                stderr: String::new(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_check_name_parses_known_and_rejects_unknown() {
        for &c in DoctorCheckName::all() {
            assert_eq!(DoctorCheckName::parse(c.as_str()), Ok(c));
        }
        assert!(DoctorCheckName::parse("nonexistent").is_err());
    }

    #[test]
    fn offline_drivers_check_succeeds_without_network() {
        let report = run_doctor(&DoctorOptions {
            checks: vec![DoctorCheckName::Drivers],
            ..DoctorOptions::default()
        });
        assert!(report.ok);
        assert_eq!(report.exit_code, ExitCode::Success);
        assert_eq!(report.checks.len(), 1);
        assert_eq!(report.checks[0].name, "drivers");
        assert_eq!(report.checks[0].status, DoctorStatus::Ok);

        let json_rendered = render_doctor(&report, Format::Json);
        let parsed: Value =
            serde_json::from_str(&json_rendered.stdout).expect("doctor json must parse");
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["checks"][0]["name"], "drivers");
    }

    #[test]
    fn verify_model_without_configuration_returns_usage_error() {
        let prev_model = std::env::var_os("DA_MODEL");
        let prev_hook = std::env::var_os("DA_MODEL_HOOK");
        if prev_model.is_some() || prev_hook.is_some() {
            return;
        }
        let report = run_doctor(&DoctorOptions {
            checks: vec![DoctorCheckName::Model],
            verify_model: true,
            ..DoctorOptions::default()
        });
        assert!(!report.ok);
        assert_eq!(report.exit_code, ExitCode::Usage);
        assert_eq!(report.checks[0].status, DoctorStatus::Error);
    }
}

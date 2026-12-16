//! Integration tests for synchronous JSON-RPC 2.0 model hooks (`#83`):
//! `model/select_ref`, `model/locate`, `model/judge`, `Secrets` scrubbing across
//! both directions of the hook boundary, input-masked viewport capture,
//! deterministic locator write-back vs `<canvas>` coordinate fallback,
//! `steps.jsonl` audit metadata, and bounded timeout/crash child cleanup.

#[cfg(feature = "http")]
use crate::support;

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use crate::support::TempDir;
use do_anything::core::registry::{
    Registry, SessionDefinition, StepDefinition, StepError, disallow_retry, no_lint_warnings,
};
use do_anything::core::session::{MaskedViewportCapture, Session, Sessions, SynthesizedTarget};
use do_anything::exit::ExitCode;
use do_anything::report::base64_encode;
use do_anything::session::export::ExportOptions;
use do_anything::session::model_hook::ModelHookSpec;
use do_anything::session::store;
use do_anything::session::{
    self, ActRequest, ExtractRequest, JudgeRequest, LocateRequest, SelectRefAction,
    SelectRefRequest, SessionRequest, StepInput,
};
use serde_json::{Value, json};

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

/// Source of a zero-dependency native Rust mock JSON-RPC 2.0 model hook binary.
const MOCK_HOOK_RS: &str = r#"
use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::thread;
use std::time::Duration;

fn parse_kv(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    map
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn main() {
    let cfg_path = env::args()
        .nth(1)
        .or_else(|| env::var("DA_MOCK_HOOK_CONFIG").ok())
        .expect("missing mock hook config path");
    let cfg_text = fs::read_to_string(&cfg_path).expect("read mock hook config");
    let cfg = parse_kv(&cfg_text);

    if let Some(pid_path) = cfg.get("pid_file") {
        let _ = fs::write(pid_path, format!("{}", std::process::id()));
    }

    let mut _held_lock = None;
    if let Some(lock_path) = cfg.get("lock_file") {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .expect("open lock file");
        file.try_lock().expect("acquire child lock");
        _held_lock = Some(file);
    }

    let mode = cfg.get("mode").map(String::as_str).unwrap_or("normal");
    if mode == "hang_before_stdin" {
        thread::sleep(Duration::from_secs(60));
        return;
    }

    let mut stdin_bytes = Vec::new();
    let _ = io::stdin().read_to_end(&mut stdin_bytes);
    let stdin_text = String::from_utf8_lossy(&stdin_bytes).into_owned();

    if let Some(req_file) = cfg.get("request_file") {
        let _ = fs::write(req_file, &stdin_bytes);
    }
    if let Some(log_file) = cfg.get("requests_log") {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_file) {
            let single = stdin_text.trim();
            let _ = writeln!(f, "{single}");
        }
    }

    match mode {
        "hang" => {
            thread::sleep(Duration::from_secs(60));
        }
        "crash" => {
            let msg = cfg.get("stderr").map(String::as_str).unwrap_or("hook crashed");
            let _ = writeln!(io::stderr(), "{msg}");
            std::process::exit(42);
        }
        "malformed" => {
            let _ = io::stdout().write_all(b"not-json-at-all{{{");
            let _ = io::stdout().flush();
        }
        "rpc_error" => {
            let msg = cfg.get("error_message").map(String::as_str).unwrap_or("hook failed");
            let line = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{{\"code\":-32001,\"message\":{}}}}}",
                json_escape(msg)
            );
            let _ = writeln!(io::stdout(), "{line}");
            let _ = io::stdout().flush();
        }
        _ => {
            let model = cfg.get("model").map(String::as_str).unwrap_or("mock-jev-v1");
            let latency_ms = cfg.get("latency_ms").map(String::as_str).unwrap_or("17");
            let confidence = cfg.get("confidence").map(String::as_str).unwrap_or("0.93");
            let trace_id = cfg.get("trace_id").map(String::as_str).unwrap_or("trace-abc-01");
            let usage_tag = cfg.get("usage_tag").map(String::as_str).unwrap_or("ok");

            let result_json = if stdin_text.contains("\"model/select_ref\"") {
                let r = cfg.get("select_ref").map(String::as_str).unwrap_or("e2");
                format!(
                    "{{\"ref\":{},\"confidence\":{confidence},\"model\":{},\"latency_ms\":{latency_ms},\"usage\":{{\"prompt_tokens\":64,\"completion_tokens\":2,\"note\":{}}},\"trace_id\":{}}}",
                    json_escape(r),
                    json_escape(model),
                    json_escape(usage_tag),
                    json_escape(trace_id),
                )
            } else if stdin_text.contains("\"model/locate\"") {
                let x = cfg.get("locate_x").map(String::as_str).unwrap_or("120");
                let y = cfg.get("locate_y").map(String::as_str).unwrap_or("45");
                format!(
                    "{{\"x\":{x},\"y\":{y},\"confidence\":{confidence},\"model\":{},\"latency_ms\":{latency_ms},\"usage\":{{\"prompt_tokens\":512,\"completion_tokens\":6,\"note\":{}}},\"trace_id\":{}}}",
                    json_escape(model),
                    json_escape(usage_tag),
                    json_escape(trace_id),
                )
            } else if stdin_text.contains("\"model/extract\"") {
                let raw_data = cfg.get("extract_data").map(String::as_str).unwrap_or("{\"ok\":true}");
                format!(
                    "{{\"data\":{raw_data},\"confidence\":{confidence},\"model\":{},\"latency_ms\":{latency_ms},\"usage\":{{\"prompt_tokens\":96,\"completion_tokens\":12,\"note\":{}}},\"trace_id\":{}}}",
                    json_escape(model),
                    json_escape(usage_tag),
                    json_escape(trace_id),
                )
            } else if stdin_text.contains("\"model/act_step\"") {
                let step_idx = stdin_text
                    .split("\"step_index\":")
                    .nth(1)
                    .map(|tail| tail.chars().take_while(|c| c.is_ascii_digit()).collect::<String>())
                    .unwrap_or_else(|| "1".to_string());
                let key = format!("act_step_{step_idx}");
                cfg.get(&key)
                    .or_else(|| cfg.get("act_step_default"))
                    .cloned()
                    .unwrap_or_else(|| {
                        format!(
                            "{{\"status\":\"done\",\"summary\":\"Goal complete\",\"reason\":\"Default done\",\"action\":null,\"confidence\":{confidence},\"model\":{},\"latency_ms\":{latency_ms}}}",
                            json_escape(model),
                        )
                    })
            } else {
                let passed = cfg.get("judge_passed").map(String::as_str).unwrap_or("true");
                let rationale = cfg.get("judge_rationale").map(String::as_str).unwrap_or("looks good");
                format!(
                    "{{\"passed\":{passed},\"rationale\":{},\"confidence\":{confidence},\"model\":{},\"latency_ms\":{latency_ms},\"usage\":{{\"prompt_tokens\":128,\"completion_tokens\":24,\"note\":{}}},\"trace_id\":{}}}",
                    json_escape(rationale),
                    json_escape(model),
                    json_escape(usage_tag),
                    json_escape(trace_id),
                )
            };

            let envelope = format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{result_json}}}");
            let _ = writeln!(io::stdout(), "{envelope}");
            let _ = io::stdout().flush();
        }
    }
}
"#;

fn mock_hook_exe() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("da-mock-hook-bin-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("create mock hook build dir");
        let src = dir.join("mock_hook.rs");
        fs::write(&src, MOCK_HOOK_RS).expect("write mock_hook.rs");
        let exe_name = if cfg!(windows) {
            "mock_hook.exe"
        } else {
            "mock_hook"
        };
        let out = dir.join(exe_name);
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let status = Command::new(rustc)
            .arg(&src)
            .arg("-O")
            .arg("-o")
            .arg(&out)
            .status()
            .expect("invoke rustc for mock_hook.rs");
        assert!(status.success(), "rustc failed to compile mock_hook.rs");
        out
    })
}

fn run_da_env(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = crate::support::da_pooled_command(da());
    cmd.current_dir(dir)
        .args(args)
        .env_remove("DA_MODEL")
        .env_remove("DA_MODEL_ADAPTER")
        .env_remove("DA_MODEL_ENDPOINT")
        .env_remove("DA_MODEL_API_KEY_ENV")
        .env_remove("DA_MODEL_REASONING_EFFORT")
        .env_remove("DA_MODEL_COORD_MODE");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to execute da")
}

fn json_stdout(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "stdout must be valid JSON ({err})\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

#[derive(Default)]
struct FakeUiSession {
    step_meta: Option<Value>,
}

fn large_masked_png() -> Vec<u8> {
    let mut buf = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    // Pad to 96 KiB so `image_base64` exceeds a typical 64 KiB OS pipe buffer.
    buf.resize(96 * 1024, 0x00);
    buf
}

impl Session for FakeUiSession {
    fn close(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn detach(&mut self) -> Result<Option<Value>, String> {
        Ok(Some(json!({ "alive": true })))
    }

    fn snapshot(
        &mut self,
        _scope_ref: Option<&str>,
        _max_depth: Option<usize>,
        _max_nodes: Option<usize>,
    ) -> Result<Option<Value>, String> {
        let secret_val = std::env::var("DA_MODEL_HOOK_SECRET").unwrap_or_default();
        Ok(Some(json!({
            "title": "Fake App",
            "tree": [
                {
                    "ref": "e1",
                    "role": "textbox",
                    "name": "Secret Input",
                    "value": format!("token={secret_val}")
                },
                {
                    "ref": "e2",
                    "role": "button",
                    "name": "Save Order"
                }
            ]
        })))
    }

    fn snapshot_after_step(&mut self) -> Result<Option<Value>, String> {
        self.snapshot(None, None, None)
    }

    fn take_step_metadata(&mut self) -> Option<Value> {
        self.step_meta.take()
    }

    fn masked_viewport_capture(&mut self) -> Result<Option<MaskedViewportCapture>, String> {
        Ok(Some(MaskedViewportCapture {
            png: large_masked_png(),
            width: 800,
            height: 600,
        }))
    }

    fn synthesize_ref(&mut self, ref_id: &str) -> Result<Option<SynthesizedTarget>, String> {
        match ref_id {
            "e1" => Ok(Some(SynthesizedTarget {
                locator: json!({ "role": "textbox", "name": "Secret Input" }),
                fragile: false,
            })),
            "e2" => Ok(Some(SynthesizedTarget {
                locator: json!({ "testid": "save-order-btn" }),
                fragile: false,
            })),
            other => Err(format!("unknown ref `{other}`")),
        }
    }

    fn synthesize_at_point(&mut self, x: f64, y: f64) -> Result<Option<SynthesizedTarget>, String> {
        // Coordinates < (400, 300) hit the addressable button; >= (400, 300) hit an opaque canvas.
        if x < 400.0 && y < 300.0 {
            Ok(Some(SynthesizedTarget {
                locator: json!({ "role": "button", "name": "Save Order" }),
                fragile: false,
            }))
        } else {
            Ok(None)
        }
    }
}

fn fake_ui_registry() -> Registry {
    let mut registry = Registry::new();
    registry
        .register_session(SessionDefinition {
            kind: "browser",
            reattach: |_handle| Ok(Box::new(FakeUiSession::default())),
            dispose_handle: |_| Ok(()),
        })
        .expect("register browser session");

    registry
        .register(StepDefinition {
            name: "browser.open",
            description: "open fake page",
            args_schema: json!({
                "type": "object",
                "required": ["url"],
                "properties": {
                    "url": { "type": "string" },
                    "token": { "type": "string" }
                }
            }),
            validate: |_| Ok(()),
            check_retry: disallow_retry,
            lint_warnings: no_lint_warnings,
            run: |args: &Value, sessions: &mut Sessions| {
                sessions
                    .get_or_create("browser", || Ok(FakeUiSession::default()))
                    .map_err(StepError::Environment)?;
                Ok(json!({ "url": args.get("url").cloned().unwrap_or(Value::Null) }))
            },
        })
        .expect("register browser.open");

    registry
        .register(StepDefinition {
            name: "browser.click",
            description: "click fake element",
            args_schema: json!({
                "type": "object",
                "properties": {
                    "testid": { "type": "string" },
                    "role": { "type": "string" },
                    "name": { "type": "string" },
                    "at": { "type": "object" }
                }
            }),
            validate: |args| {
                if args.get("ref").is_some() {
                    return Err("`ref` is not valid in case files".to_string());
                }
                Ok(())
            },
            check_retry: disallow_retry,
            lint_warnings: |args| {
                if args.get("at").is_some() {
                    vec!["explicit coordinates (`at`) are fragile across layouts".to_string()]
                } else {
                    Vec::new()
                }
            },
            run: |args: &Value, sessions: &mut Sessions| {
                let interactive = sessions.is_interactive();
                let session = sessions
                    .get_or_create("browser", || Ok(FakeUiSession::default()))
                    .map_err(StepError::Environment)?;
                if let Some(ref_id) = args.get("ref").and_then(Value::as_str) {
                    let target = session
                        .synthesize_ref(ref_id)
                        .map_err(StepError::Execution)?
                        .expect("synth ref");
                    session.step_meta = Some(json!({
                        "ref": ref_id,
                        "synthesized_locator": target.locator,
                        "fragile": target.fragile,
                    }));
                    return Ok(json!({ "clicked": true }));
                }
                if let Some(at) = args.get("at") {
                    let x = at["x"].as_f64().unwrap_or(0.0);
                    let y = at["y"].as_f64().unwrap_or(0.0);
                    if interactive && let Ok(Some(target)) = session.synthesize_at_point(x, y) {
                        session.step_meta = Some(json!({
                            "synthesized_locator": target.locator,
                            "fragile": target.fragile,
                        }));
                    }
                    return Ok(json!({
                        "x": x,
                        "y": y,
                        "viewport": { "width": 800, "height": 600 }
                    }));
                }
                Ok(json!({ "clicked": true }))
            },
        })
        .expect("register browser.click");

    registry
        .register_session_validator("browser.click", |args| {
            if args.get("ref").is_some()
                || args.get("testid").is_some()
                || args.get("role").is_some()
                || args.get("at").is_some()
            {
                Ok(())
            } else {
                Err("missing target".to_string())
            }
        })
        .expect("register session validator");

    registry
        .register(StepDefinition {
            name: "browser.type",
            description: "type into fake element",
            args_schema: json!({
                "type": "object",
                "properties": {
                    "testid": { "type": "string" },
                    "role": { "type": "string" },
                    "name": { "type": "string" },
                    "at": { "type": "object" },
                    "text": { "type": "string" }
                }
            }),
            validate: |args| {
                if args.get("ref").is_some() {
                    return Err("`ref` is not valid in case files".to_string());
                }
                if args.get("text").and_then(Value::as_str).is_none() {
                    return Err("missing `text`".to_string());
                }
                Ok(())
            },
            check_retry: disallow_retry,
            lint_warnings: no_lint_warnings,
            run: |args: &Value, sessions: &mut Sessions| {
                let interactive = sessions.is_interactive();
                let session = sessions
                    .get_or_create("browser", || Ok(FakeUiSession::default()))
                    .map_err(StepError::Environment)?;
                let typed = args["text"].as_str().unwrap_or("").to_string();
                if let Some(ref_id) = args.get("ref").and_then(Value::as_str) {
                    let target = session
                        .synthesize_ref(ref_id)
                        .map_err(StepError::Execution)?
                        .expect("synth ref");
                    session.step_meta = Some(json!({
                        "ref": ref_id,
                        "synthesized_locator": target.locator,
                        "fragile": target.fragile,
                    }));
                    return Ok(json!({ "typed": typed }));
                }
                if let Some(at) = args.get("at") {
                    let x = at["x"].as_f64().unwrap_or(0.0);
                    let y = at["y"].as_f64().unwrap_or(0.0);
                    if interactive && let Ok(Some(target)) = session.synthesize_at_point(x, y) {
                        session.step_meta = Some(json!({
                            "synthesized_locator": target.locator,
                            "fragile": target.fragile,
                        }));
                    }
                    return Ok(json!({ "typed": typed }));
                }
                Ok(json!({ "typed": typed }))
            },
        })
        .expect("register browser.type");

    registry
        .register_session_validator("browser.type", |args| {
            if args.get("text").and_then(Value::as_str).is_none() {
                return Err("missing `text`".to_string());
            }
            if args.get("ref").is_some()
                || args.get("testid").is_some()
                || args.get("role").is_some()
                || args.get("at").is_some()
            {
                Ok(())
            } else {
                Err("missing target".to_string())
            }
        })
        .expect("register browser.type session validator");

    registry
}

#[cfg(feature = "http")]
#[test]
fn cli_judge_redacts_secrets_in_both_directions_records_audit_and_omits_from_export() {
    let server = support::TestServer::start();
    let dir = TempDir::new("hook-cli-judge");
    let hook_exe = mock_hook_exe().to_str().expect("utf8 hook exe");
    let secret = "s3cr3t-judge-token-98765";

    let req_file = dir.path().join("last_request.json");
    let cfg_path = dir.write(
        "hook.cfg",
        &format!(
            "mode=normal\nrequest_file={}\njudge_passed=true\njudge_rationale=Service healthy; echoed {secret}\nmodel=vllm/qwen-judge-14b\nlatency_ms=412\nconfidence=0.96\ntrace_id=tr-{secret}-01\nusage_tag=u-{secret}\n",
            req_file.display()
        ),
    );
    let cfg_str = cfg_path.to_str().unwrap();

    // 1. Start session with persisted `--model-hook` + `--model-hook-arg`.
    let start_out = run_da_env(
        dir.path(),
        &[
            "session",
            "start",
            "--model-hook",
            hook_exe,
            "--model-hook-arg",
            cfg_str,
        ],
        &[("DA_JUDGE_SECRET", secret)],
    );
    assert_eq!(start_out.status.code(), Some(0), "{start_out:?}");
    let started = json_stdout(&start_out);
    let id = started["session_id"].as_str().unwrap().to_string();
    let session_dir = dir.path().join(started["dir"].as_str().unwrap());

    // 2. Run an HTTP step referencing `${env:DA_JUDGE_SECRET}`.
    let step_out = run_da_env(
        dir.path(),
        &[
            "session",
            "step",
            &id,
            "--step",
            &json!({
                "use": "http.request",
                "with": {
                    "method": "POST",
                    "url": server.url("/echo"),
                    "body": "${env:DA_JUDGE_SECRET}"
                },
                "expect": [{ "path": "$.status", "equals": 200 }]
            })
            .to_string(),
        ],
        &[("DA_JUDGE_SECRET", secret)],
    );
    assert_eq!(step_out.status.code(), Some(0), "{step_out:?}");

    // 3. Judge with `passed: true` (`--output json`) and `${env:DA_JUDGE_SECRET}` in rubric.
    let judge_pass = run_da_env(
        dir.path(),
        &[
            "--output",
            "json",
            "session",
            "judge",
            &id,
            "--rubric",
            "Verify payload ${env:DA_JUDGE_SECRET} returned HTTP 200",
        ],
        &[("DA_JUDGE_SECRET", secret)],
    );
    assert_eq!(judge_pass.status.code(), Some(0), "{judge_pass:?}");
    let pass_json = json_stdout(&judge_pass);
    assert_eq!(pass_json["ok"], true, "{pass_json}");
    assert_eq!(pass_json["passed"], true, "{pass_json}");
    assert_eq!(pass_json["model"], "vllm/qwen-judge-14b");
    assert_eq!(pass_json["latency_ms"], 412);
    assert_eq!(pass_json["rationale"], "Service healthy; echoed ***");
    assert_eq!(pass_json["trace_id"], "tr-***-01");
    assert_eq!(pass_json["usage"]["note"], "u-***");

    // Verify outgoing JSON-RPC request sent to the hook NEVER contained the raw secret!
    let raw_hook_stdin = fs::read_to_string(&req_file).expect("hook request file");
    assert!(
        !raw_hook_stdin.contains(secret),
        "hook stdin leaked secret: {raw_hook_stdin}"
    );
    let parsed_req: Value = serde_json::from_str(raw_hook_stdin.trim()).expect("hook req json");
    assert_eq!(parsed_req["jsonrpc"], "2.0");
    assert_eq!(parsed_req["method"], "model/judge");
    assert_eq!(
        parsed_req["params"]["rubric"],
        "Verify payload *** returned HTTP 200"
    );
    assert!(parsed_req["params"]["evidence"]["steps"].is_array());

    // 4. Judge with `--output text` and `passed: false` -> exits 1 (`TestFailure`).
    fs::write(
        &cfg_path,
        format!(
            "mode=normal\nrequest_file={}\njudge_passed=false\njudge_rationale=Missing banner for {secret}\nmodel=vllm/qwen-judge-14b\nlatency_ms=289\nconfidence=0.81\ntrace_id=tr-fail-02\n",
            req_file.display()
        ),
    )
    .expect("update hook cfg");

    let judge_fail = run_da_env(
        dir.path(),
        &[
            "--output",
            "text",
            "session",
            "judge",
            &id,
            "--rubric",
            "Check banner presence",
        ],
        &[("DA_JUDGE_SECRET", secret)],
    );
    assert_eq!(judge_fail.status.code(), Some(1), "{judge_fail:?}");
    let fail_text = String::from_utf8_lossy(&judge_fail.stdout);
    assert!(fail_text.contains("verdict: failed"), "{fail_text}");
    assert!(
        fail_text.contains("rationale: Missing banner for ***"),
        "{fail_text}"
    );
    assert!(!fail_text.contains(secret), "{fail_text}");

    // 5. Inspect `steps.jsonl`: audit fields persisted, zero raw secret anywhere!
    let steps_raw = fs::read_to_string(session_dir.join("steps.jsonl")).expect("steps.jsonl");
    assert!(
        !steps_raw.contains(secret),
        "steps.jsonl leaked secret: {steps_raw}"
    );
    let records = store::load_steps(&session_dir).expect("load_steps");
    assert_eq!(records.len(), 3);
    assert_eq!(records[1].action, "model.judge");
    assert_eq!(records[1].status, "passed");
    assert_eq!(records[1].model.as_deref(), Some("vllm/qwen-judge-14b"));
    assert_eq!(records[1].latency_ms, Some(412));
    assert_eq!(records[1].trace_id.as_deref(), Some("tr-***-01"));
    assert_eq!(
        records[1].usage,
        Some(json!({ "prompt_tokens": 128, "completion_tokens": 24, "note": "u-***" }))
    );
    assert_eq!(records[2].action, "model.judge");
    assert_eq!(records[2].status, "failed");

    // 6. Export omits `model.judge` entries and replays via `da run` with zero hook needed!
    let case_file = dir.path().join("exported.yaml");
    let export_out = run_da_env(
        dir.path(),
        &["session", "export", &id, "-o", case_file.to_str().unwrap()],
        &[("DA_JUDGE_SECRET", secret)],
    );
    assert_eq!(export_out.status.code(), Some(0), "{export_out:?}");
    let exp_json = json_stdout(&export_out);
    assert_eq!(exp_json["exported_steps"], 1, "{exp_json}");
    assert_eq!(
        exp_json["skipped_steps"].as_array().unwrap().len(),
        2,
        "{exp_json}"
    );
    let yaml = fs::read_to_string(&case_file).unwrap();
    assert!(!yaml.contains("model.judge"), "{yaml}");
    assert!(!yaml.contains("vllm"), "{yaml}");

    let lint = run_da_env(
        dir.path(),
        &["lint", case_file.to_str().unwrap()],
        &[("DA_JUDGE_SECRET", secret)],
    );
    assert_eq!(lint.status.code(), Some(0), "{lint:?}");

    let replay = run_da_env(
        dir.path(),
        &["run", case_file.to_str().unwrap(), "--no-bundle"],
        &[("DA_JUDGE_SECRET", secret)],
    );
    assert_eq!(replay.status.code(), Some(0), "{replay:?}");

    let _ = run_da_env(dir.path(), &["session", "stop", &id], &[]);
}

#[test]
fn select_ref_and_locate_write_back_deterministic_locators_and_canvas_coordinate_fallback() {
    let dir = TempDir::new("hook-select-locate");
    let sessions_dir = dir.path().join(".da/sessions");
    let registry = fake_ui_registry();
    let secret = "s3cr3t-ui-value-55555";
    // SAFETY: single-threaded env var dedicated to `DA_MODEL_HOOK_SECRET`.
    // Wait: `std::env::set_var` is `unsafe` in Rust 2024 (`#![forbid(unsafe_code)]`)!
    // Never call `std::env::set_var`; read an existing env var or pass via CLI subprocess!
    let _ = secret;

    let req_file = dir.path().join("rpc_req.json");
    let cfg_path = dir.write(
        "hook.cfg",
        &format!(
            "mode=normal\nrequest_file={}\nselect_ref=e2\nmodel=jev-0.2b\nlatency_ms=11\nconfidence=0.98\ntrace_id=jev-tr-99\n",
            req_file.display()
        ),
    );
    let hook_spec = ModelHookSpec {
        command: mock_hook_exe().to_string_lossy().into_owned(),
        args: vec![cfg_path.to_string_lossy().into_owned()],
    };

    // 1. Start session and open fake UI session.
    let started = session::handle(
        SessionRequest::Start {
            sessions_dir: sessions_dir.clone(),
            idle_timeout_ms: 60_000,
            observe: Vec::new(),
            model_hook: Some(hook_spec.clone()),
            model: None,
            plugins: Vec::new(),
            preview_frames: false,
        },
        &registry,
    );
    assert_eq!(started.exit_code, ExitCode::Success);
    let id = started.payload["session_id"].as_str().unwrap().to_string();
    let session_dir = sessions_dir.join(&id);

    let opened = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Text(
                r#"{"use":"browser.open","with":{"url":"http://127.0.0.1/app"}}"#.to_string(),
            ),
        },
        &registry,
    );
    assert_eq!(opened.exit_code, ExitCode::Success);

    // 2. Reject unknown/hallucinated `ref` from hook with `ExitCode::Environment`.
    let bad_cfg = dir.write("bad_ref.cfg", "mode=normal\nselect_ref=e999\nmodel=jev\n");
    let bad_select = session::handle(
        SessionRequest::SelectRef(SelectRefRequest {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            query: "Click Save Order".to_string(),
            scope_ref: None,
            max_depth: None,
            max_nodes: None,
            hook_override: Some(ModelHookSpec {
                command: mock_hook_exe().to_string_lossy().into_owned(),
                args: vec![bad_cfg.to_string_lossy().into_owned()],
            }),
            model_override: None,
            reasoning_effort_override: None,
            timeout_ms: 5_000,
            act: None,
        }),
        &registry,
    );
    assert_eq!(
        bad_select.exit_code,
        ExitCode::Environment,
        "{bad_select:?}"
    );

    // 3. `select_ref` picks `e2` -> subsequent `browser.click` step with `ref: e2`!
    let sel = session::handle(
        SessionRequest::SelectRef(SelectRefRequest {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            query: "Click the Save Order button".to_string(),
            scope_ref: None,
            max_depth: None,
            max_nodes: None,
            hook_override: None,
            model_override: None,
            reasoning_effort_override: None,
            timeout_ms: 5_000,
            act: Some(SelectRefAction {
                action: "browser.click".to_string(),
                with_raw: None,
                args: Vec::new(),
                save: Vec::new(),
            }),
        }),
        &registry,
    );
    assert_eq!(sel.exit_code, ExitCode::Success, "{}", sel.payload);
    assert_eq!(sel.payload["ref"], "e2");
    assert_eq!(
        sel.payload["synthesized_locator"],
        json!({ "testid": "save-order-btn" })
    );
    assert_eq!(sel.payload["model"], "jev-0.2b");
    assert_eq!(sel.payload["latency_ms"], 11);
    assert_eq!(sel.payload["trace_id"], "jev-tr-99");
    assert_eq!(sel.payload["step"]["status"], "passed");

    // 4. `locate` on HTML button `(120, 45)` with `--click` -> synthesizes `{ role: button, name: Save Order }`!
    fs::write(
        &cfg_path,
        format!(
            "mode=normal\nrequest_file={}\nlocate_x=120\nlocate_y=45\nmodel=ui-tars-1.5-7b\nlatency_ms=1821\nconfidence=0.91\ntrace_id=vlm-tr-1\n",
            req_file.display()
        ),
    )
    .unwrap();
    let loc_btn = session::handle(
        SessionRequest::Locate(LocateRequest {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            query: "Click Save Order button".to_string(),
            hook_override: None,
            model_override: None,
            reasoning_effort_override: None,
            coord_mode: None,
            deep_think: false,
            som: false,
            timeout_ms: 5_000,
            click: true,
        }),
        &registry,
    );
    assert_eq!(loc_btn.exit_code, ExitCode::Success, "{}", loc_btn.payload);
    assert_eq!(
        loc_btn.payload["synthesized_locator"],
        json!({ "role": "button", "name": "Save Order" })
    );
    assert_eq!(loc_btn.payload["fragile"], false);

    // Verify `model/locate` sent `mime_type: "image/png"`, `viewport: {width: 800, height: 600}`, and exact masked PNG base64!
    let locate_stdin: Value =
        serde_json::from_str(fs::read_to_string(&req_file).unwrap().trim()).unwrap();
    assert_eq!(locate_stdin["method"], "model/locate");
    assert_eq!(locate_stdin["params"]["mime_type"], "image/png");
    assert_eq!(
        locate_stdin["params"]["viewport"],
        json!({ "width": 800, "height": 600 })
    );
    assert_eq!(
        locate_stdin["params"]["image_base64"],
        base64_encode(&large_masked_png())
    );

    // 5. Out-of-bounds `(900, 45)` outside `800x600` fails with `ExitCode::Environment`.
    fs::write(
        &cfg_path,
        "mode=normal\nlocate_x=900\nlocate_y=45\nmodel=ui-tars\n",
    )
    .unwrap();
    let loc_oob = session::handle(
        SessionRequest::Locate(LocateRequest {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            query: "Out of bounds".to_string(),
            hook_override: None,
            model_override: None,
            reasoning_effort_override: None,
            coord_mode: None,
            deep_think: false,
            som: false,
            timeout_ms: 5_000,
            click: false,
        }),
        &registry,
    );
    assert_eq!(
        loc_oob.exit_code,
        ExitCode::Environment,
        "{}",
        loc_oob.payload
    );

    // 6. `locate` on opaque `<canvas>` `(500, 400)` with `--click` -> falls back to `at: { x: 500, y: 400, viewport: ... }`!
    fs::write(
        &cfg_path,
        "mode=normal\nlocate_x=500\nlocate_y=400\nmodel=ui-tars-1.5-7b\nlatency_ms=1905\ntrace_id=vlm-canvas\n",
    )
    .unwrap();
    let loc_canvas = session::handle(
        SessionRequest::Locate(LocateRequest {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            query: "Click canvas chart node".to_string(),
            hook_override: None,
            model_override: None,
            reasoning_effort_override: None,
            coord_mode: None,
            deep_think: false,
            som: false,
            timeout_ms: 5_000,
            click: true,
        }),
        &registry,
    );
    assert_eq!(
        loc_canvas.exit_code,
        ExitCode::Success,
        "{}",
        loc_canvas.payload
    );
    assert_eq!(loc_canvas.payload["synthesized_locator"], Value::Null);
    assert_eq!(loc_canvas.payload["fragile"], true);

    // 7. Export session -> omits `model.select_ref` and `model.locate`, writes deterministic locators for steps 1-3 and `at:` only for canvas step 4!
    let exported = session::handle(
        SessionRequest::Export {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            options: ExportOptions {
                case_name: Some("Model-assisted exploration".to_string()),
                include_reads: false,
            },
            out_path: None,
        },
        &registry,
    );
    assert_eq!(
        exported.exit_code,
        ExitCode::Success,
        "{}",
        exported.payload
    );
    assert_eq!(
        exported.payload["exported_steps"], 4,
        "{}",
        exported.payload
    );
    let fragile = exported.payload["fragile"].as_array().unwrap();
    assert_eq!(
        fragile.len(),
        1,
        "only the canvas click should be fragile: {}",
        exported.payload
    );
    assert_eq!(fragile[0]["exported_index"], 4);
    assert_eq!(fragile[0]["reason"], "explicit_coordinates");

    let yaml = exported.raw_yaml.unwrap();
    assert!(yaml.contains("testid: save-order-btn"), "{yaml}");
    assert!(yaml.contains("name: Save Order"), "{yaml}");
    assert!(yaml.contains("x: 500"), "{yaml}");
    assert!(yaml.contains("width: 800"), "{yaml}");
    assert!(!yaml.contains("model.select_ref"), "{yaml}");
    assert!(!yaml.contains("model.locate"), "{yaml}");
    assert!(!yaml.contains("ui-tars"), "{yaml}");
    assert!(!yaml.contains("jev"), "{yaml}");

    // Verify audit fields in `steps.jsonl`.
    let steps = store::load_steps(&session_dir).expect("load_steps");
    assert!(steps.iter().any(|s| s.action == "model.select_ref"
        && s.model.as_deref() == Some("jev-0.2b")
        && s.latency_ms == Some(11)));
    assert!(steps.iter().any(|s| s.action == "model.locate"
        && s.model.as_deref() == Some("ui-tars-1.5-7b")
        && s.latency_ms == Some(1821)));

    // Replay exported YAML through `core::runner` with ZERO model hook!
    let case_path = dir.write("exported.yaml", &yaml);
    let parsed_case = do_anything::core::case::load_file(&case_path).expect("load exported case");
    let mut secrets = do_anything::core::secrets::Secrets::new();
    let errors = do_anything::core::runner::preflight(
        std::slice::from_ref(&parsed_case),
        &registry,
        &mut secrets,
    );
    assert!(errors.is_empty(), "preflight errors: {errors:?}");
    let warnings = do_anything::core::runner::preflight_warnings(
        std::slice::from_ref(&parsed_case),
        &registry,
        &mut secrets,
    );
    assert_eq!(
        warnings.len(),
        1,
        "expected 1 coordinate warning for canvas step: {warnings:?}"
    );

    let outcome = do_anything::core::runner::run(
        &[parsed_case],
        &registry,
        &do_anything::core::events::EventBus::new(),
        None,
        &do_anything::core::filter::Filters::default(),
        &mut secrets,
        1,
    );
    assert!(
        outcome.is_ok(),
        "replay must pass without any model hook: {outcome:?}"
    );
}

#[test]
fn hung_crashed_and_malformed_hooks_fail_cleanly_with_zero_orphan_processes() {
    let dir = TempDir::new("hook-failures");
    let hook_exe = mock_hook_exe().to_str().expect("utf8 hook exe");
    let secret = "s3cr3t-crash-stderr-44444";

    let started = json_stdout(&run_da_env(dir.path(), &["session", "start"], &[]));
    let id = started["session_id"].as_str().unwrap().to_string();

    // 1. Missing hook configuration fails with `ExitCode::Usage` (2).
    let no_hook = run_da_env(
        dir.path(),
        &["session", "judge", &id, "--rubric", "check"],
        &[],
    );
    assert_eq!(no_hook.status.code(), Some(2), "{no_hook:?}");

    // 2. Hung hook (`mode=hang`) times out with `ExitCode::Timeout` (5) and leaves ZERO orphan child process.
    let pid_file = dir.path().join("hung.pid");
    let lock_file = dir.path().join("hung.lock");
    let hang_cfg = dir.write(
        "hang.cfg",
        &format!(
            "mode=hang\npid_file={}\nlock_file={}\n",
            pid_file.display(),
            lock_file.display()
        ),
    );
    let hang_out = run_da_env(
        dir.path(),
        &[
            "session",
            "judge",
            &id,
            "--rubric",
            "will hang",
            "--hook",
            hook_exe,
            "--hook-arg",
            hang_cfg.to_str().unwrap(),
            "--timeout-ms",
            "1000",
        ],
        &[],
    );
    assert_eq!(hang_out.status.code(), Some(5), "{hang_out:?}");
    let hang_json = json_stdout(&hang_out);
    assert_eq!(hang_json["error"]["kind"], "timeout", "{hang_json}");
    assert!(
        fs::read_to_string(&pid_file)
            .expect("hung hook must have started and written its PID")
            .trim()
            .parse::<u32>()
            .is_ok()
    );
    // Kernel file lock held by the child process must be immediately acquirable once reaped.
    let probe = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_file)
        .expect("open lock probe");
    assert!(
        probe.try_lock().is_ok(),
        "hung child process must be terminated and reaped before da returns"
    );
    let _ = probe.unlock();

    // 3. Hung hook that never reads a >64 KiB `model/locate` stdin payload also times out cleanly without deadlocking.
    let sessions_dir = dir.path().join(".da/sessions-fake");
    let registry = fake_ui_registry();
    let started_fake = session::handle(
        SessionRequest::Start {
            sessions_dir: sessions_dir.clone(),
            idle_timeout_ms: 60_000,
            observe: Vec::new(),
            model_hook: None,
            model: None,
            plugins: Vec::new(),
            preview_frames: false,
        },
        &registry,
    );
    let fake_id = started_fake.payload["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: fake_id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Text(
                r#"{"use":"browser.open","with":{"url":"http://127.0.0.1/app"}}"#.to_string(),
            ),
        },
        &registry,
    );
    let lock_file2 = dir.path().join("hang_noread.lock");
    let hang_noread_cfg = dir.write(
        "hang_noread.cfg",
        &format!(
            "mode=hang_before_stdin\nlock_file={}\n",
            lock_file2.display()
        ),
    );
    let hang_locate = session::handle(
        SessionRequest::Locate(LocateRequest {
            sessions_dir,
            id: fake_id,
            base_directory: dir.path().to_path_buf(),
            query: "Locate while child ignores stdin".to_string(),
            hook_override: Some(ModelHookSpec {
                command: hook_exe.to_string(),
                args: vec![hang_noread_cfg.to_string_lossy().into_owned()],
            }),
            model_override: None,
            reasoning_effort_override: None,
            coord_mode: None,
            deep_think: false,
            som: false,
            timeout_ms: 1000,
            click: false,
        }),
        &registry,
    );
    assert_eq!(
        hang_locate.exit_code,
        ExitCode::Timeout,
        "{}",
        hang_locate.payload
    );
    let probe2 = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_file2)
        .expect("open lock probe 2");
    assert!(
        probe2.try_lock().is_ok(),
        "unreading hung child must also be reaped"
    );
    let _ = probe2.unlock();

    // 4. Crashed hook (`exit 42` + secret in stderr) fails with `ExitCode::Environment` (4) and redacts stderr.
    let crash_cfg = dir.write(
        "crash.cfg",
        &format!("mode=crash\nstderr=fatal adapter crash token={secret}\n"),
    );
    let crash_out = run_da_env(
        dir.path(),
        &[
            "session",
            "judge",
            &id,
            "--rubric",
            "probe ${env:DA_CRASH_SECRET}",
            "--hook",
            hook_exe,
            "--hook-arg",
            crash_cfg.to_str().unwrap(),
        ],
        &[("DA_CRASH_SECRET", secret)],
    );
    assert_eq!(crash_out.status.code(), Some(4), "{crash_out:?}");
    let crash_stdout = String::from_utf8_lossy(&crash_out.stdout);
    assert!(!crash_stdout.contains(secret), "{crash_stdout}");
    let crash_json = json_stdout(&crash_out);
    assert_eq!(crash_json["error"]["kind"], "environment", "{crash_json}");
    assert!(
        crash_json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("token=***"),
        "{crash_json}"
    );

    // 5. Malformed JSON stdout and JSON-RPC error object both fail with `ExitCode::Environment` (4).
    let malformed_cfg = dir.write("malformed.cfg", "mode=malformed\n");
    let malformed_out = run_da_env(
        dir.path(),
        &[
            "session",
            "judge",
            &id,
            "--rubric",
            "check",
            "--hook",
            hook_exe,
            "--hook-arg",
            malformed_cfg.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(malformed_out.status.code(), Some(4), "{malformed_out:?}");

    let rpc_err_cfg = dir.write(
        "rpc_err.cfg",
        "mode=rpc_error\nerror_message=model server overloaded\n",
    );
    let rpc_err_out = run_da_env(
        dir.path(),
        &[
            "session",
            "judge",
            &id,
            "--rubric",
            "check",
            "--hook",
            hook_exe,
            "--hook-arg",
            rpc_err_cfg.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(rpc_err_out.status.code(), Some(4), "{rpc_err_out:?}");
    assert!(
        json_stdout(&rpc_err_out)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("model server overloaded")
    );

    let _ = run_da_env(dir.path(), &["session", "stop", &id], &[]);
}

#[test]
fn judge_screenshot_attaches_masked_png_to_hook_and_requires_visual_session() {
    let dir = TempDir::new("judge-screenshot");
    let hook_exe = mock_hook_exe().to_string_lossy().into_owned();
    let req_file = dir.path().join("judge_req.json");
    let cfg_path = dir.write(
        "judge.cfg",
        &format!(
            "mode=normal\nrequest_file={}\njudge_passed=true\njudge_rationale=Screen verified\nmodel=vlm-judge\nlatency_ms=44\n",
            req_file.display()
        ),
    );

    // 1. CLI `--screenshot` without an active visual session fails with `ExitCode::Environment` (4).
    let cli_started = json_stdout(&run_da_env(dir.path(), &["session", "start"], &[]));
    let cli_id = cli_started["session_id"].as_str().unwrap().to_string();
    let no_visual = run_da_env(
        dir.path(),
        &[
            "session",
            "judge",
            &cli_id,
            "--rubric",
            "Verify visual state",
            "--screenshot",
            "--hook",
            &hook_exe,
            "--hook-arg",
            cfg_path.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(no_visual.status.code(), Some(4), "{no_visual:?}");
    let no_visual_json = json_stdout(&no_visual);
    assert_eq!(no_visual_json["error"]["kind"], "environment");
    let _ = run_da_env(dir.path(), &["session", "stop", &cli_id], &[]);

    // 2. With FakeUiSession: `screenshot: false` omits image, `screenshot: true` attaches masked PNG + viewport.
    let sessions_dir = dir.path().join(".da/sessions-fake");
    let registry = fake_ui_registry();
    let hook_spec = ModelHookSpec {
        command: hook_exe,
        args: vec![cfg_path.to_string_lossy().into_owned()],
    };
    let started = session::handle(
        SessionRequest::Start {
            sessions_dir: sessions_dir.clone(),
            idle_timeout_ms: 60_000,
            observe: Vec::new(),
            model_hook: Some(hook_spec),
            model: None,
            plugins: Vec::new(),
            preview_frames: false,
        },
        &registry,
    );
    assert_eq!(started.exit_code, ExitCode::Success);
    let id = started.payload["session_id"].as_str().unwrap().to_string();

    let opened = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Text(
                r#"{"use":"browser.open","with":{"url":"http://127.0.0.1/app"}}"#.to_string(),
            ),
        },
        &registry,
    );
    assert_eq!(opened.exit_code, ExitCode::Success);

    let text_judge = session::handle(
        SessionRequest::Judge(JudgeRequest {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            rubric: "Text only check".to_string(),
            evidence: None,
            screenshot: false,
            hook_override: None,
            model_override: None,
            reasoning_effort_override: None,
            timeout_ms: 5_000,
        }),
        &registry,
    );
    assert_eq!(
        text_judge.exit_code,
        ExitCode::Success,
        "{}",
        text_judge.payload
    );
    let text_req: Value =
        serde_json::from_str(fs::read_to_string(&req_file).unwrap().trim()).unwrap();
    assert_eq!(text_req["method"], "model/judge");
    assert!(
        text_req["params"].get("image_base64").is_none(),
        "screenshot=false must not attach image: {text_req}"
    );

    let visual_judge = session::handle(
        SessionRequest::Judge(JudgeRequest {
            sessions_dir,
            id,
            base_directory: dir.path().to_path_buf(),
            rubric: "Visual check".to_string(),
            evidence: None,
            screenshot: true,
            hook_override: None,
            model_override: None,
            reasoning_effort_override: None,
            timeout_ms: 5_000,
        }),
        &registry,
    );
    assert_eq!(
        visual_judge.exit_code,
        ExitCode::Success,
        "{}",
        visual_judge.payload
    );
    let visual_req: Value =
        serde_json::from_str(fs::read_to_string(&req_file).unwrap().trim()).unwrap();
    assert_eq!(visual_req["method"], "model/judge");
    assert_eq!(visual_req["params"]["mime_type"], "image/png");
    assert_eq!(
        visual_req["params"]["viewport"],
        json!({ "width": 800, "height": 600 })
    );
    assert_eq!(
        visual_req["params"]["image_base64"],
        base64_encode(&large_masked_png())
    );
}

#[test]
fn hook_extract_and_act_record_deterministic_steps_and_omit_model_diagnostics() {
    let dir = TempDir::new("hook-extract-act");
    let sessions_dir = dir.path().join(".da/sessions");
    let registry = fake_ui_registry();
    let req_file = dir.path().join("extract_act_req.json");
    let cfg_path = dir.write(
        "hook.cfg",
        &format!(
            "mode=normal\nrequest_file={}\nextract_data={{\"total\":\"$42\",\"item\":\"Widget\"}}\nmodel=mock-vlm-2\nlatency_ms=31\n",
            req_file.display()
        ),
    );

    let started = session::handle(
        SessionRequest::Start {
            sessions_dir: sessions_dir.clone(),
            idle_timeout_ms: 60_000,
            observe: Vec::new(),
            model_hook: Some(ModelHookSpec {
                command: mock_hook_exe().to_string_lossy().into_owned(),
                args: vec![cfg_path.to_string_lossy().into_owned()],
            }),
            model: None,
            plugins: Vec::new(),
            preview_frames: false,
        },
        &registry,
    );
    assert_eq!(started.exit_code, ExitCode::Success);
    let id = started.payload["session_id"].as_str().unwrap().to_string();

    let opened = session::handle(
        SessionRequest::Step {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            step: StepInput::Text(
                r#"{"use":"browser.open","with":{"url":"http://127.0.0.1/app"}}"#.to_string(),
            ),
        },
        &registry,
    );
    assert_eq!(opened.exit_code, ExitCode::Success);

    // 1. `extract` with `--schema`, `--screenshot`, `--evidence`, and `--save` stores extracted var cleanly.
    let extracted = session::handle(
        SessionRequest::Extract(ExtractRequest {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            query: "Extract order total".to_string(),
            schema: Some(json!({
                "type": "object",
                "properties": {
                    "total": { "type": "string" },
                    "item": { "type": "string" }
                }
            })),
            evidence: Some(json!({ "page": "checkout" })),
            screenshot: true,
            save: Some("EXT_ORDER".to_string()),
            hook_override: None,
            model_override: None,
            reasoning_effort_override: None,
            timeout_ms: 5_000,
        }),
        &registry,
    );
    assert_eq!(
        extracted.exit_code,
        ExitCode::Success,
        "{}",
        extracted.payload
    );
    let ext_req: Value =
        serde_json::from_str(fs::read_to_string(&req_file).unwrap().trim()).unwrap();
    assert_eq!(ext_req["method"], "model/extract");
    assert_eq!(ext_req["params"]["mime_type"], "image/png");
    assert!(ext_req["params"]["schema"].is_object());
    assert_eq!(
        extracted.payload["data"],
        json!({ "total": "$42", "item": "Widget" })
    );
    let saved_str = extracted.payload["saved"]["EXT_ORDER"]
        .as_str()
        .expect("saved EXT_ORDER");
    assert_eq!(
        serde_json::from_str::<Value>(saved_str).expect("saved json"),
        json!({ "total": "$42", "item": "Widget" })
    );

    // 2. Bounded `act` executes: (1) `locate_type` -> synthesized locator, (2) `step` click by `ref`, (3) `done`.
    let act_cfg = format!(
        "mode=normal\nrequest_file={}\nmodel=mock-agent-v1\nlatency_ms=25\n\
         act_step_1={{\"status\":\"continue\",\"summary\":\"Type email visually\",\"action\":{{\"kind\":\"locate_type\",\"x\":120,\"y\":45,\"text\":\"buyer@example.com\"}},\"confidence\":0.91,\"model\":\"mock-agent-v1\",\"latency_ms\":25}}\n\
         act_step_2={{\"status\":\"continue\",\"summary\":\"Click Save ref e2\",\"action\":{{\"kind\":\"step\",\"use\":\"browser.click\",\"with\":{{\"ref\":\"e2\"}}}},\"confidence\":0.95,\"model\":\"mock-agent-v1\",\"latency_ms\":25}}\n\
         act_step_3={{\"status\":\"done\",\"summary\":\"Checkout submitted\",\"reason\":\"Save clicked cleanly\",\"action\":null,\"confidence\":0.98,\"model\":\"mock-agent-v1\",\"latency_ms\":25}}\n",
        req_file.display()
    );
    fs::write(&cfg_path, act_cfg).unwrap();

    let acted = session::handle(
        SessionRequest::Act(ActRequest {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            goal: "Fill form and submit Save Order".to_string(),
            max_steps: 5,
            evidence: None,
            screenshot: true,
            som: false,
            coord_mode: None,
            hook_override: None,
            model_override: None,
            reasoning_effort_override: None,
            timeout_ms: 5_000,
        }),
        &registry,
    );
    assert_eq!(acted.exit_code, ExitCode::Success, "{}", acted.payload);
    assert_eq!(acted.payload["status"], "done");
    assert_eq!(acted.payload["steps_taken"], 2);
    assert_eq!(
        acted.payload["executed_steps"][0]["synthesized_locator"],
        json!({ "role": "button", "name": "Save Order" })
    );
    assert_eq!(
        acted.payload["executed_steps"][1]["synthesized_locator"],
        json!({ "testid": "save-order-btn" })
    );

    // 3. `max_steps` exhaustion and explicit `failed` both exit with `TestFailure`.
    fs::write(
        &cfg_path,
        "mode=normal\nact_step_default={\"status\":\"continue\",\"summary\":\"Keep clicking\",\"action\":{\"kind\":\"step\",\"use\":\"browser.click\",\"with\":{\"ref\":\"e2\"}},\"confidence\":0.8,\"model\":\"mock-agent-v1\"}\n",
    )
    .unwrap();
    let maxed = session::handle(
        SessionRequest::Act(ActRequest {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            goal: "Loop until limit".to_string(),
            max_steps: 2,
            evidence: None,
            screenshot: false,
            som: false,
            coord_mode: None,
            hook_override: None,
            model_override: None,
            reasoning_effort_override: None,
            timeout_ms: 5_000,
        }),
        &registry,
    );
    assert_eq!(maxed.exit_code, ExitCode::TestFailure, "{maxed:?}");
    assert_eq!(maxed.payload["status"], "max_steps_exceeded");
    assert_eq!(maxed.payload["steps_taken"], 2);

    fs::write(
        &cfg_path,
        "mode=normal\nact_step_1={\"status\":\"failed\",\"summary\":\"Blocked by disabled state\",\"reason\":\"Button disabled\",\"action\":null,\"model\":\"mock-agent-v1\"}\n",
    )
    .unwrap();
    let failed_act = session::handle(
        SessionRequest::Act(ActRequest {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            base_directory: dir.path().to_path_buf(),
            goal: "Cannot complete".to_string(),
            max_steps: 3,
            evidence: None,
            screenshot: false,
            som: false,
            coord_mode: None,
            hook_override: None,
            model_override: None,
            reasoning_effort_override: None,
            timeout_ms: 5_000,
        }),
        &registry,
    );
    assert_eq!(
        failed_act.exit_code,
        ExitCode::TestFailure,
        "{failed_act:?}"
    );
    assert_eq!(failed_act.payload["status"], "failed");

    // 4. `export` strips `model.extract` & `model.act` diagnostics and emits deterministic UI steps!
    let out_case = dir.path().join("act-exported.yaml");
    let exported = session::handle(
        SessionRequest::Export {
            sessions_dir: sessions_dir.clone(),
            id: id.clone(),
            options: ExportOptions {
                case_name: Some("Act hook replay".to_string()),
                include_reads: false,
            },
            out_path: Some(out_case.clone()),
        },
        &registry,
    );
    assert_eq!(
        exported.exit_code,
        ExitCode::Success,
        "{}",
        exported.payload
    );
    let yaml = fs::read_to_string(&out_case).unwrap();
    assert!(!yaml.contains("model.extract"), "{yaml}");
    assert!(!yaml.contains("model.act"), "{yaml}");
    assert!(yaml.contains("browser.type:"), "{yaml}");
    assert!(yaml.contains("testid: save-order-btn"), "{yaml}");
    assert!(
        !yaml.contains("at:"),
        "locate_type must upgrade to synthesized locator: {yaml}"
    );
    let _ = session::handle(SessionRequest::Stop { sessions_dir, id }, &registry);
}

#[cfg(not(feature = "ai"))]
#[test]
fn builtin_model_without_ai_feature_reports_helpful_usage_error() {
    let dir = TempDir::new("no-ai-feature");
    let out = run_da_env(
        dir.path(),
        &["session", "start", "--model", "openai::gpt-4o-mini"],
        &[],
    );
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let payload = json_stdout(&out);
    assert_eq!(payload["error"]["kind"], "usage");
    let msg = payload["error"]["message"].as_str().unwrap_or("");
    assert!(msg.contains("ai") && msg.contains("--hook"), "{msg}");
}

#[cfg(feature = "ai")]
mod ai_tests {
    use super::*;
    use std::collections::{BTreeMap, VecDeque};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use do_anything::core::case;
    use do_anything::core::events::EventBus;
    use do_anything::core::filter::Filters;
    use do_anything::core::runner;
    use do_anything::core::secrets::Secrets;
    use do_anything::session::model_hook::BuiltinModelSpec;

    #[derive(Debug, Clone)]
    struct RecordedHttpRequest {
        method: String,
        target: String,
        headers: BTreeMap<String, String>,
        body: String,
    }

    #[derive(Debug, Clone)]
    struct MockReply {
        status: u16,
        reason: &'static str,
        body: String,
        delay_ms: u64,
    }

    impl MockReply {
        fn chat_json(model: &str, content: Value) -> Self {
            Self::chat_text(model, &content.to_string())
        }

        fn chat_text(model: &str, content: &str) -> Self {
            let body = json!({
                "id": "chatcmpl-mock-1",
                "object": "chat.completion",
                "created": 1700000000,
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": content,
                    },
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 17,
                    "completion_tokens": 9,
                    "total_tokens": 26
                }
            })
            .to_string();
            Self {
                status: 200,
                reason: "OK",
                body,
                delay_ms: 0,
            }
        }

        fn status_text(status: u16, reason: &'static str, message: &str) -> Self {
            Self {
                status,
                reason,
                body: json!({ "error": { "message": message, "type": "mock_error" } }).to_string(),
                delay_ms: 0,
            }
        }
    }

    struct MockModelServer {
        port: u16,
        requests: Arc<Mutex<Vec<RecordedHttpRequest>>>,
        replies: Arc<Mutex<VecDeque<MockReply>>>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockModelServer {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock model server");
            let port = listener.local_addr().expect("mock local_addr").port();
            listener
                .set_nonblocking(true)
                .expect("nonblocking mock listener");

            let requests = Arc::new(Mutex::new(Vec::new()));
            let replies = Arc::new(Mutex::new(VecDeque::new()));
            let stop = Arc::new(AtomicBool::new(false));

            let reqs_clone = Arc::clone(&requests);
            let reps_clone = Arc::clone(&replies);
            let stop_clone = Arc::clone(&stop);

            let handle = thread::spawn(move || {
                while !stop_clone.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let reqs = Arc::clone(&reqs_clone);
                            let reps = Arc::clone(&reps_clone);
                            thread::spawn(move || handle_http_conn(stream, &reqs, &reps));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                port,
                requests,
                replies,
                stop,
                handle: Some(handle),
            }
        }

        fn endpoint(&self, suffix: &str) -> String {
            format!("http://127.0.0.1:{}{}", self.port, suffix)
        }

        fn push_reply(&self, reply: MockReply) {
            self.replies.lock().unwrap().push_back(reply);
        }

        fn take_requests(&self) -> Vec<RecordedHttpRequest> {
            let mut guard = self.requests.lock().unwrap();
            std::mem::take(&mut *guard)
        }
    }

    impl Drop for MockModelServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn handle_http_conn(
        stream: TcpStream,
        requests: &Mutex<Vec<RecordedHttpRequest>>,
        replies: &Mutex<VecDeque<MockReply>>,
    ) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let mut reader = BufReader::new(match stream.try_clone() {
            Ok(s) => s,
            Err(_) => return,
        });
        let mut writer = stream;

        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("").to_string();

        let mut headers = BTreeMap::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().to_string();
                if key == "content-length" {
                    content_length = val.parse::<usize>().unwrap_or(0);
                }
                headers.insert(key, val);
            }
        }

        let mut body_bytes = vec![0u8; content_length];
        if content_length > 0 && reader.read_exact(&mut body_bytes).is_err() {
            return;
        }
        let body = String::from_utf8_lossy(&body_bytes).into_owned();
        requests.lock().unwrap().push(RecordedHttpRequest {
            method,
            target,
            headers,
            body,
        });

        let reply = replies.lock().unwrap().pop_front().unwrap_or_else(|| {
            MockReply::status_text(500, "Internal Server Error", "no mock reply queued")
        });

        if reply.delay_ms > 0 {
            thread::sleep(Duration::from_millis(reply.delay_ms));
        }

        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            reply.status,
            reply.reason,
            reply.body.len()
        );
        let _ = writer.write_all(head.as_bytes());
        let _ = writer.write_all(reply.body.as_bytes());
        let _ = writer.flush();
    }

    #[test]
    fn builtin_genai_model_cli_session_secrets_fallback_custom_adapter_and_timeout() {
        let dir = TempDir::new("ai-cli");
        let server = MockModelServer::start();
        let api_secret = "sk-live-secret-998877";
        let url_secret = "tok-url-secret-554433";
        let step_secret = "step-secret-112233";

        // 1. Start session with `--model`, `--model-endpoint` containing `${env:URL_SECRET}`, and `--model-api-key-env`.
        let endpoint_template = format!(
            "{}/v1?token=${{env:DA_TEST_URL_SECRET}}",
            server.endpoint("")
        );
        let start_out = run_da_env(
            dir.path(),
            &[
                "session",
                "start",
                "--model",
                "openai::gpt-4o-mini",
                "--model-endpoint",
                &endpoint_template,
                "--model-api-key-env",
                "DA_TEST_MODEL_KEY",
            ],
            &[
                ("DA_TEST_MODEL_KEY", api_secret),
                ("DA_TEST_URL_SECRET", url_secret),
            ],
        );
        assert_eq!(start_out.status.code(), Some(0), "{start_out:?}");
        let start_stdout = String::from_utf8_lossy(&start_out.stdout);
        assert!(!start_stdout.contains(api_secret), "{start_stdout}");
        assert!(!start_stdout.contains(url_secret), "{start_stdout}");

        let started = json_stdout(&start_out);
        let id = started["session_id"].as_str().unwrap().to_string();
        let session_dir = dir.path().join(started["dir"].as_str().unwrap());

        // `state.json` preserves template `${env:...}` and API key env var name — never raw secret values.
        let state_raw = fs::read_to_string(session_dir.join(store::STATE_FILE)).unwrap();
        assert!(!state_raw.contains(api_secret), "{state_raw}");
        assert!(!state_raw.contains(url_secret), "{state_raw}");
        assert!(state_raw.contains("DA_TEST_MODEL_KEY"), "{state_raw}");
        assert!(
            state_raw.contains("${env:DA_TEST_URL_SECRET}"),
            "{state_raw}"
        );

        // Mutual exclusion check (`--model` + `--hook` -> `ExitCode::Usage` 2).
        let conflict = run_da_env(
            dir.path(),
            &[
                "session",
                "judge",
                &id,
                "--rubric",
                "check",
                "--model",
                "openai::gpt-4o-mini",
                "--hook",
                "missing-hook",
            ],
            &[],
        );
        assert_eq!(conflict.status.code(), Some(2), "{conflict:?}");

        // 2. When `cli` is compiled in, run a CLI step carrying `${env:DA_STEP_SECRET}` first;
        // under `--no-default-features --features ai`, inject the secret via `--evidence`.
        if cfg!(feature = "cli") {
            let step_out = run_da_env(
                dir.path(),
                &[
                    "session",
                    "step",
                    &id,
                    "--step",
                    &json!({
                        "use": "cli.run",
                        "with": {
                            "command": da(),
                            "args": ["--version"],
                            "env": { "TOK": "${env:DA_STEP_SECRET}" }
                        },
                        "expect": [{ "path": "$.exit_code", "equals": 0 }]
                    })
                    .to_string(),
                ],
                &[("DA_STEP_SECRET", step_secret)],
            );
            assert_eq!(step_out.status.code(), Some(0), "{step_out:?}");
        }

        server.push_reply(MockReply::chat_json(
            "gpt-4o-mini-2026",
            json!({
                "passed": true,
                "rationale": format!("Verified cleanly without exposing {api_secret} or {step_secret}"),
                "confidence": 0.94
            }),
        ));
        let mut judge_args = vec![
            "session",
            "judge",
            &id,
            "--rubric",
            "Confirm version printed cleanly without ${env:DA_STEP_SECRET}",
        ];
        if !cfg!(feature = "cli") {
            judge_args.push("--evidence");
            judge_args.push(r#"{"tok":"${env:DA_STEP_SECRET}"}"#);
        }
        let judge_ok = run_da_env(
            dir.path(),
            &judge_args,
            &[
                ("DA_TEST_MODEL_KEY", api_secret),
                ("DA_TEST_URL_SECRET", url_secret),
                ("DA_STEP_SECRET", step_secret),
            ],
        );
        assert_eq!(judge_ok.status.code(), Some(0), "{judge_ok:?}");
        let judge_json = json_stdout(&judge_ok);
        assert_eq!(judge_json["passed"], true, "{judge_json}");
        assert_eq!(judge_json["model"], "gpt-4o-mini-2026");
        assert_eq!(judge_json["usage"]["total_tokens"], 26);
        assert_eq!(
            judge_json["rationale"],
            "Verified cleanly without exposing *** or ***"
        );

        let recorded = server.take_requests();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].method, "POST");
        assert!(
            recorded[0].target.starts_with("/v1/chat/completions"),
            "{}",
            recorded[0].target
        );
        assert_eq!(
            recorded[0].headers.get("authorization").map(String::as_str),
            Some("Bearer sk-live-secret-998877")
        );
        assert!(
            !recorded[0].body.contains(step_secret),
            "{}",
            recorded[0].body
        );
        assert!(
            !recorded[0].body.contains(api_secret),
            "{}",
            recorded[0].body
        );
        let req_json: Value = serde_json::from_str(&recorded[0].body).unwrap();
        assert_eq!(req_json["response_format"]["type"], "json_schema");

        // 3. `JsonSpec` HTTP 400 fallback + fenced JSON recovery (`passed: false` -> ExitCode::TestFailure 1).
        server.push_reply(MockReply::status_text(
            400,
            "Bad Request",
            "response_format json_schema is unsupported by mock server",
        ));
        server.push_reply(MockReply::chat_text(
            "gpt-4o-mini-2026",
            "```json\n{\"passed\":false,\"rationale\":\"Banner visible\",\"confidence\":0.75}\n```",
        ));
        let judge_fail = run_da_env(
            dir.path(),
            &["session", "judge", &id, "--rubric", "Check fallback"],
            &[
                ("DA_TEST_MODEL_KEY", api_secret),
                ("DA_TEST_URL_SECRET", url_secret),
            ],
        );
        assert_eq!(judge_fail.status.code(), Some(1), "{judge_fail:?}");
        let fail_json = json_stdout(&judge_fail);
        assert_eq!(fail_json["passed"], false, "{fail_json}");
        assert_eq!(fail_json["rationale"], "Banner visible");
        let fallback_reqs = server.take_requests();
        assert_eq!(fallback_reqs.len(), 2);
        let second_req: Value = serde_json::from_str(&fallback_reqs[1].body).unwrap();
        assert!(
            second_req.get("response_format").is_none(),
            "retry must drop response_format: {second_req}"
        );

        // 4. Slow server exceeding `--timeout-ms` returns `ExitCode::Timeout` (5).
        server.push_reply(MockReply {
            delay_ms: 1500,
            ..MockReply::chat_json("gpt-4o-mini", json!({"passed": true, "rationale": "late"}))
        });
        let timeout_out = run_da_env(
            dir.path(),
            &[
                "session",
                "judge",
                &id,
                "--rubric",
                "check timeout",
                "--timeout-ms",
                "300",
            ],
            &[
                ("DA_TEST_MODEL_KEY", api_secret),
                ("DA_TEST_URL_SECRET", url_secret),
            ],
        );
        assert_eq!(timeout_out.status.code(), Some(5), "{timeout_out:?}");
        let _ = server.take_requests();

        // 5. Missing API key env var returns `ExitCode::Environment` (4).
        let missing_key = run_da_env(
            dir.path(),
            &[
                "session",
                "judge",
                &id,
                "--rubric",
                "check missing key",
                "--model",
                "openai::gpt-4o-mini",
                "--endpoint",
                &server.endpoint("/v1"),
                "--api-key-env",
                "DA_UNSET_TEST_KEY",
            ],
            &[],
        );
        assert_eq!(missing_key.status.code(), Some(4), "{missing_key:?}");
        assert!(
            json_stdout(&missing_key)["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("DA_UNSET_TEST_KEY")
        );

        // 6. Export omits `model.judge`; disk files contain zero secrets.
        let exp_out = run_da_env(dir.path(), &["session", "export", &id, "--yaml"], &[]);
        let exported_yaml = String::from_utf8_lossy(&exp_out.stdout);
        if cfg!(feature = "cli") {
            assert_eq!(exp_out.status.code(), Some(0), "{exp_out:?}");
            assert!(exported_yaml.contains("cli.run"), "{exported_yaml}");
        } else {
            assert_eq!(exp_out.status.code(), Some(3), "{exp_out:?}");
        }
        assert!(!exported_yaml.contains("model.judge"), "{exported_yaml}");
        for entry in fs::read_dir(&session_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                let text = fs::read_to_string(&path).unwrap();
                assert!(!text.contains(api_secret), "{}", path.display());
                assert!(!text.contains(url_secret), "{}", path.display());
                assert!(!text.contains(step_secret), "{}", path.display());
            }
        }
        let _ = run_da_env(dir.path(), &["session", "stop", &id], &[]);

        // 7. Session without `--model` falls back to `DA_MODEL*` (anonymous `omlx` over `/v1`) AND `genai_1` custom protocol works!
        let bare_start = json_stdout(&run_da_env(dir.path(), &["session", "start"], &[]));
        let bare_id = bare_start["session_id"].as_str().unwrap().to_string();

        server.push_reply(MockReply::chat_json(
            "qwen-local",
            json!({"passed": true, "rationale": "Env fallback ok"}),
        ));
        let env_fallback = run_da_env(
            dir.path(),
            &["session", "judge", &bare_id, "--rubric", "Check DA_MODEL"],
            &[
                ("DA_MODEL", "qwen-local"),
                ("DA_MODEL_ADAPTER", "omlx"),
                ("DA_MODEL_ENDPOINT", &server.endpoint("/v1")),
            ],
        );
        assert_eq!(env_fallback.status.code(), Some(0), "{env_fallback:?}");
        let env_reqs = server.take_requests();
        assert_eq!(env_reqs.len(), 1);
        assert!(
            !env_reqs[0].headers.contains_key("authorization"),
            "omlx anonymous request must omit Authorization header: {:?}",
            env_reqs[0].headers
        );

        server.push_reply(MockReply::chat_json(
            "jev-custom-0.2b",
            json!({"passed": true, "rationale": "Custom genai_1 ok"}),
        ));
        let custom_proto = run_da_env(
            dir.path(),
            &[
                "session",
                "judge",
                &bare_id,
                "--rubric",
                "Check custom protocol",
                "--model",
                "genai_1::jev-custom-0.2b",
                "--endpoint",
                &server.endpoint("/v1"),
            ],
            &[],
        );
        assert_eq!(custom_proto.status.code(), Some(0), "{custom_proto:?}");
        assert_eq!(json_stdout(&custom_proto)["model"], "jev-custom-0.2b");
        let _ = run_da_env(dir.path(), &["session", "stop", &bare_id], &[]);
    }

    #[test]
    fn builtin_genai_select_ref_locate_visual_judge_and_model_free_replay() {
        let dir = TempDir::new("ai-visual-flow");
        let sessions_dir = dir.path().join(".da/sessions");
        let registry = fake_ui_registry();
        let server = Some(MockModelServer::start());
        let srv = server.as_ref().unwrap();
        let model_spec = BuiltinModelSpec {
            model: "local-vlm".to_string(),
            adapter: Some("omlx".to_string()),
            endpoint: Some(srv.endpoint("/v1")),
            api_key_env: None,
            reasoning_effort: None,
            coord_mode: None,
        };

        let started = session::handle(
            SessionRequest::Start {
                sessions_dir: sessions_dir.clone(),
                idle_timeout_ms: 60_000,
                observe: Vec::new(),
                model_hook: None,
                model: Some(model_spec),
                plugins: Vec::new(),
                preview_frames: false,
            },
            &registry,
        );
        assert_eq!(started.exit_code, ExitCode::Success);
        let id = started.payload["session_id"].as_str().unwrap().to_string();

        let opened = session::handle(
            SessionRequest::Step {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                step: StepInput::Text(
                    r#"{"use":"browser.open","with":{"url":"http://127.0.0.1/app"}}"#.to_string(),
                ),
            },
            &registry,
        );
        assert_eq!(opened.exit_code, ExitCode::Success);

        // 1. Hallucinated ref rejected cleanly; valid `e2` synthesized and clicked.
        srv.push_reply(MockReply::chat_json("jev-v1", json!({ "ref": "e999" })));
        let bad_sel = session::handle(
            SessionRequest::SelectRef(SelectRefRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                query: "Save".to_string(),
                scope_ref: None,
                max_depth: None,
                max_nodes: None,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms: 5_000,
                act: None,
            }),
            &registry,
        );
        assert_eq!(bad_sel.exit_code, ExitCode::Environment, "{bad_sel:?}");
        let _ = srv.take_requests();

        srv.push_reply(MockReply::chat_json(
            "jev-v1",
            json!({ "ref": "e2", "confidence": 0.96, "reason": "Save Order button" }),
        ));
        let ok_sel = session::handle(
            SessionRequest::SelectRef(SelectRefRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                query: "Click Save Order".to_string(),
                scope_ref: None,
                max_depth: None,
                max_nodes: None,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms: 5_000,
                act: Some(SelectRefAction {
                    action: "browser.click".to_string(),
                    with_raw: None,
                    args: Vec::new(),
                    save: Vec::new(),
                }),
            }),
            &registry,
        );
        assert_eq!(ok_sel.exit_code, ExitCode::Success, "{}", ok_sel.payload);
        assert_eq!(
            ok_sel.payload["synthesized_locator"],
            json!({ "testid": "save-order-btn" })
        );
        let _ = srv.take_requests();

        // 2. Multimodal `locate` sends `image_url` PNG data URL and synthesizes locator (or `at:` on `<canvas>`).
        srv.push_reply(MockReply::chat_json(
            "ui-tars",
            json!({ "x": 120, "y": 45, "confidence": 0.92 }),
        ));
        let ok_loc = session::handle(
            SessionRequest::Locate(LocateRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                query: "Click Save button".to_string(),
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                coord_mode: None,
                deep_think: false,
                som: false,
                timeout_ms: 5_000,
                click: true,
            }),
            &registry,
        );
        assert_eq!(ok_loc.exit_code, ExitCode::Success, "{}", ok_loc.payload);
        assert_eq!(
            ok_loc.payload["synthesized_locator"],
            json!({ "role": "button", "name": "Save Order" })
        );
        let expected_data_url = format!(
            "data:image/png;base64,{}",
            base64_encode(&large_masked_png())
        );
        let loc_reqs = srv.take_requests();
        assert_eq!(loc_reqs.len(), 1);
        assert!(
            loc_reqs[0].body.contains(&expected_data_url),
            "locate must attach masked PNG image_url data URL"
        );

        srv.push_reply(MockReply::chat_json(
            "ui-tars",
            json!({ "x": 900, "y": 45 }),
        ));
        let oob_loc = session::handle(
            SessionRequest::Locate(LocateRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                query: "Out of bounds".to_string(),
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                coord_mode: None,
                deep_think: false,
                som: false,
                timeout_ms: 5_000,
                click: false,
            }),
            &registry,
        );
        assert_eq!(oob_loc.exit_code, ExitCode::Environment, "{oob_loc:?}");
        let _ = srv.take_requests();

        // 3. Multimodal `judge` with `screenshot: true` ALSO attaches exact `image_url` data URL!
        srv.push_reply(MockReply::chat_json(
            "qwen-vl-judge",
            json!({ "passed": true, "rationale": "Screenshot matches Save Order screen" }),
        ));
        let visual_judge = session::handle(
            SessionRequest::Judge(JudgeRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                rubric: "Verify button state on screen".to_string(),
                evidence: None,
                screenshot: true,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms: 5_000,
            }),
            &registry,
        );
        assert_eq!(
            visual_judge.exit_code,
            ExitCode::Success,
            "{}",
            visual_judge.payload
        );
        let judge_reqs = srv.take_requests();
        assert_eq!(judge_reqs.len(), 1);
        assert!(
            judge_reqs[0].body.contains(&expected_data_url),
            "judge with screenshot=true must send masked PNG image_url"
        );

        // 4. Export YAML, shut down the mock model server completely, and replay deterministically!
        let out_case = dir.path().join("ai-exported.yaml");
        let exported = session::handle(
            SessionRequest::Export {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                options: ExportOptions {
                    case_name: Some("AI explored flow".to_string()),
                    include_reads: false,
                },
                out_path: Some(out_case.clone()),
            },
            &registry,
        );
        assert_eq!(
            exported.exit_code,
            ExitCode::Success,
            "{}",
            exported.payload
        );
        let _ = session::handle(SessionRequest::Stop { sessions_dir, id }, &registry);
        drop(server);

        let parsed = case::load_file(&out_case).expect("exported YAML parses");
        let mut secrets = Secrets::new();
        let preflight_errors =
            runner::preflight(std::slice::from_ref(&parsed), &registry, &mut secrets);
        assert!(preflight_errors.is_empty(), "{preflight_errors:?}");
        let replay = runner::run(
            &[parsed],
            &registry,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut secrets,
            1,
        );
        assert!(
            replay.is_ok(),
            "replay must pass deterministically after stopping mock model server: {replay:?}"
        );
    }

    #[test]
    fn builtin_genai_extract_act_and_reasoning_effort_work_end_to_end() {
        let dir = TempDir::new("ai-extract-act-effort");
        let sessions_dir = dir.path().join(".da/sessions");
        let registry = fake_ui_registry();
        let server = MockModelServer::start();

        // 1. CLI `--model-reasoning-effort low`, invalid effort rejection, per-call override, and `DA_MODEL_REASONING_EFFORT` env fallback.
        let bad_effort = run_da_env(
            dir.path(),
            &[
                "session",
                "start",
                "--model",
                "local-vlm",
                "--model-reasoning-effort",
                "turbo",
            ],
            &[],
        );
        assert_eq!(bad_effort.status.code(), Some(2), "{bad_effort:?}");
        assert_eq!(json_stdout(&bad_effort)["error"]["kind"], "usage");

        let cli_start = run_da_env(
            dir.path(),
            &[
                "session",
                "start",
                "--model",
                "openai::specai-hy/hy4",
                "--model-endpoint",
                &server.endpoint("/v1"),
                "--model-reasoning-effort",
                "low",
            ],
            &[],
        );
        assert_eq!(cli_start.status.code(), Some(0), "{cli_start:?}");
        let start_json = json_stdout(&cli_start);
        assert_eq!(start_json["model_reasoning_effort"], "low");
        let cli_id = start_json["session_id"].as_str().unwrap().to_string();
        let cli_state_raw = fs::read_to_string(
            dir.path()
                .join(start_json["dir"].as_str().unwrap())
                .join(store::STATE_FILE),
        )
        .unwrap();
        assert!(
            cli_state_raw.contains("\"reasoning_effort\": \"low\""),
            "{cli_state_raw}"
        );

        // Reject per-call `--reasoning-effort` when paired with `--hook`.
        let hook_plus_effort = run_da_env(
            dir.path(),
            &[
                "session",
                "judge",
                &cli_id,
                "--rubric",
                "check",
                "--hook",
                "mock",
                "--reasoning-effort",
                "low",
            ],
            &[],
        );
        assert_eq!(
            hook_plus_effort.status.code(),
            Some(2),
            "{hook_plus_effort:?}"
        );

        // CLI `extract` inherits `low`, supports `--schema`, `--save`, redacts `${env:...}` secrets,
        // and falls back from strict JsonSpec 400 while preserving `reasoning_effort`!
        let ext_secret = "s3cr3t-ext-value-99";
        server.push_reply(MockReply::status_text(
            400,
            "Bad Request",
            "json_schema additionalProperties is required",
        ));
        server.push_reply(MockReply::chat_json(
            "hy4",
            json!({
                "data": { "order_id": "ORD-900", "token": ext_secret },
                "confidence": 0.91
            }),
        ));
        let cli_ext = run_da_env(
            dir.path(),
            &[
                "session",
                "extract",
                &cli_id,
                "--query",
                "Extract order id without ${env:DA_EXT_CLI_SECRET}",
                "--schema",
                r#"{"type":"object","properties":{"order_id":{"type":"string"},"token":{"type":"string"}}}"#,
                "--evidence",
                r#"{"hint":"${env:DA_EXT_CLI_SECRET}"}"#,
                "--save",
                "ORDER_TOKEN",
            ],
            &[("DA_EXT_CLI_SECRET", ext_secret)],
        );
        assert_eq!(cli_ext.status.code(), Some(0), "{cli_ext:?}");
        let ext_json = json_stdout(&cli_ext);
        assert_eq!(
            ext_json["data"],
            json!({ "order_id": "ORD-900", "token": "***" })
        );
        let ext_reqs = server.take_requests();
        assert_eq!(ext_reqs.len(), 2);
        let first_body: Value = serde_json::from_str(&ext_reqs[0].body).unwrap();
        let second_body: Value = serde_json::from_str(&ext_reqs[1].body).unwrap();
        assert_eq!(first_body["reasoning_effort"], "low");
        assert_eq!(second_body["reasoning_effort"], "low");
        assert!(!ext_reqs[0].body.contains(ext_secret));
        assert!(!ext_reqs[1].body.contains(ext_secret));

        // Per-call `--reasoning-effort high` WITHOUT repeating `--model` overrides session `low` -> `high`!
        server.push_reply(MockReply::chat_json(
            "hy4",
            json!({ "data": "ready", "confidence": 0.88 }),
        ));
        let cli_ext_high = run_da_env(
            dir.path(),
            &[
                "session",
                "extract",
                &cli_id,
                "--query",
                "Extract scalar state",
                "--reasoning-effort",
                "high",
                "--save",
                "STATE_SCALAR",
            ],
            &[],
        );
        assert_eq!(cli_ext_high.status.code(), Some(0), "{cli_ext_high:?}");
        let high_json = json_stdout(&cli_ext_high);
        assert_eq!(high_json["data"], "ready");
        assert_eq!(high_json["saved"]["STATE_SCALAR"], "ready");
        let high_reqs = server.take_requests();
        assert_eq!(high_reqs.len(), 1);
        let high_body: Value = serde_json::from_str(&high_reqs[0].body).unwrap();
        assert_eq!(high_body["reasoning_effort"], "high");

        // `DA_MODEL_REASONING_EFFORT` env fallback applies when session has no configured model.
        let bare_start = json_stdout(&run_da_env(dir.path(), &["session", "start"], &[]));
        let bare_id = bare_start["session_id"].as_str().unwrap().to_string();
        server.push_reply(MockReply::chat_json(
            "hy4",
            json!({ "passed": true, "rationale": "Env effort ok" }),
        ));
        let env_effort = run_da_env(
            dir.path(),
            &["session", "judge", &bare_id, "--rubric", "Check env effort"],
            &[
                ("DA_MODEL", "openai::hy4"),
                ("DA_MODEL_ENDPOINT", &server.endpoint("/v1")),
                ("DA_MODEL_REASONING_EFFORT", "medium"),
            ],
        );
        assert_eq!(env_effort.status.code(), Some(0), "{env_effort:?}");
        let env_body: Value = serde_json::from_str(&server.take_requests()[0].body).unwrap();
        assert_eq!(env_body["reasoning_effort"], "medium");
        let _ = run_da_env(dir.path(), &["session", "stop", &bare_id], &[]);
        let _ = run_da_env(dir.path(), &["session", "stop", &cli_id], &[]);

        // 2. Full visual `act` loop via built-in `genai` (`locate_type` + `step` + `done`), followed by
        // deterministic `export` & model-free replay after server shutdown.
        let model_spec = BuiltinModelSpec {
            model: "local-vlm".to_string(),
            adapter: Some("omlx".to_string()),
            endpoint: Some(server.endpoint("/v1")),
            api_key_env: None,
            reasoning_effort: Some("low".to_string()),
            coord_mode: None,
        };
        let started = session::handle(
            SessionRequest::Start {
                sessions_dir: sessions_dir.clone(),
                idle_timeout_ms: 60_000,
                observe: Vec::new(),
                model_hook: None,
                model: Some(model_spec),
                plugins: Vec::new(),
                preview_frames: false,
            },
            &registry,
        );
        assert_eq!(started.exit_code, ExitCode::Success);
        let id = started.payload["session_id"].as_str().unwrap().to_string();

        let opened = session::handle(
            SessionRequest::Step {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                step: StepInput::Text(
                    r#"{"use":"browser.open","with":{"url":"http://127.0.0.1/app"}}"#.to_string(),
                ),
            },
            &registry,
        );
        assert_eq!(opened.exit_code, ExitCode::Success);

        server.push_reply(MockReply::chat_json(
            "local-vlm",
            json!({
                "status": "continue",
                "summary": "Type recipient via visual coordinates",
                "action": { "kind": "locate_type", "x": 120, "y": 45, "text": "vip@example.com" },
                "confidence": 0.90
            }),
        ));
        server.push_reply(MockReply::chat_json(
            "local-vlm",
            json!({
                "status": "continue",
                "summary": "Click Save Order ref e2",
                "action": { "kind": "step", "use": "browser.click", "with": { "ref": "e2" } },
                "confidence": 0.95
            }),
        ));
        server.push_reply(MockReply::chat_json(
            "local-vlm",
            json!({
                "status": "done",
                "summary": "Flow completed cleanly",
                "reason": "Typed and clicked Save Order",
                "action": null,
                "confidence": 0.99
            }),
        ));

        let acted = session::handle(
            SessionRequest::Act(ActRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                goal: "Type recipient email and submit Save Order".to_string(),
                max_steps: 5,
                evidence: None,
                screenshot: true,
                som: false,
                coord_mode: None,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms: 5_000,
            }),
            &registry,
        );
        assert_eq!(acted.exit_code, ExitCode::Success, "{}", acted.payload);
        assert_eq!(acted.payload["status"], "done");
        assert_eq!(acted.payload["steps_taken"], 2);

        let expected_data_url = format!(
            "data:image/png;base64,{}",
            base64_encode(&large_masked_png())
        );
        let act_reqs = server.take_requests();
        assert_eq!(act_reqs.len(), 3);
        for req in &act_reqs {
            assert!(
                req.body.contains(&expected_data_url),
                "act iteration with screenshot=true must attach masked PNG"
            );
            let parsed_req: Value = serde_json::from_str(&req.body).unwrap();
            assert_eq!(parsed_req["reasoning_effort"], "low");
        }

        let out_case = dir.path().join("ai-act-exported.yaml");
        let exported = session::handle(
            SessionRequest::Export {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                options: ExportOptions {
                    case_name: Some("AI act deterministic replay".to_string()),
                    include_reads: false,
                },
                out_path: Some(out_case.clone()),
            },
            &registry,
        );
        assert_eq!(
            exported.exit_code,
            ExitCode::Success,
            "{}",
            exported.payload
        );
        let _ = session::handle(
            SessionRequest::Stop {
                sessions_dir: sessions_dir.clone(),
                id,
            },
            &registry,
        );
        drop(server);

        let yaml = fs::read_to_string(&out_case).unwrap();
        assert!(!yaml.contains("model.act"), "{yaml}");
        assert!(yaml.contains("browser.type:"), "{yaml}");
        assert!(yaml.contains("testid: save-order-btn"), "{yaml}");

        let parsed = case::load_file(&out_case).expect("exported YAML parses");
        let mut secrets = Secrets::new();
        let preflight_errors =
            runner::preflight(std::slice::from_ref(&parsed), &registry, &mut secrets);
        assert!(preflight_errors.is_empty(), "{preflight_errors:?}");
        let replay = runner::run(
            &[parsed],
            &registry,
            &EventBus::new(),
            None,
            &Filters::default(),
            &mut secrets,
            1,
        );
        assert!(
            replay.is_ok(),
            "replay must pass deterministically after closing mock model server: {replay:?}"
        );

        // 3. Visual `extract` with `screenshot: true`, plus `act` failure modes (`max_steps_exceeded`, `failed`)
        // and `Secrets` redaction across `act` output.
        let server2 = MockModelServer::start();
        let visual_secret = "v1sual-act-secret-777";
        let started2 = session::handle(
            SessionRequest::Start {
                sessions_dir: sessions_dir.clone(),
                idle_timeout_ms: 60_000,
                observe: Vec::new(),
                model_hook: None,
                model: Some(BuiltinModelSpec {
                    model: "local-vlm".to_string(),
                    adapter: Some("omlx".to_string()),
                    endpoint: Some(server2.endpoint("/v1")),
                    api_key_env: None,
                    reasoning_effort: Some("low".to_string()),
                    coord_mode: None,
                }),
                plugins: Vec::new(),
                preview_frames: false,
            },
            &registry,
        );
        assert_eq!(started2.exit_code, ExitCode::Success);
        let id2 = started2.payload["session_id"].as_str().unwrap().to_string();
        let opened2 = session::handle(
            SessionRequest::Step {
                sessions_dir: sessions_dir.clone(),
                id: id2.clone(),
                base_directory: dir.path().to_path_buf(),
                step: StepInput::Text(
                    r#"{"use":"browser.open","with":{"url":"http://127.0.0.1/app"}}"#.to_string(),
                ),
            },
            &registry,
        );
        assert_eq!(opened2.exit_code, ExitCode::Success);

        server2.push_reply(MockReply::chat_json(
            "local-vlm",
            json!({ "data": { "visible": true }, "confidence": 0.92 }),
        ));
        let ext_vis = session::handle(
            SessionRequest::Extract(ExtractRequest {
                sessions_dir: sessions_dir.clone(),
                id: id2.clone(),
                base_directory: dir.path().to_path_buf(),
                query: "Inspect visual badge".to_string(),
                schema: None,
                evidence: None,
                screenshot: true,
                save: None,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms: 5_000,
            }),
            &registry,
        );
        assert_eq!(ext_vis.exit_code, ExitCode::Success, "{}", ext_vis.payload);
        assert_eq!(ext_vis.payload["screenshot"], true);
        let ext_vis_reqs = server2.take_requests();
        assert_eq!(ext_vis_reqs.len(), 1);
        assert!(ext_vis_reqs[0].body.contains(&expected_data_url));

        // `act` reaching `max_steps` returns `ExitCode::TestFailure` (1) with `status: "max_steps_exceeded"`.
        server2.push_reply(MockReply::chat_json(
            "local-vlm",
            json!({
                "status": "continue",
                "summary": "Click Save Order",
                "action": { "kind": "step", "use": "browser.click", "with": { "ref": "e2" } },
                "confidence": 0.8
            }),
        ));
        let max_act = session::handle(
            SessionRequest::Act(ActRequest {
                sessions_dir: sessions_dir.clone(),
                id: id2.clone(),
                base_directory: dir.path().to_path_buf(),
                goal: "Repeat until done".to_string(),
                max_steps: 1,
                evidence: None,
                screenshot: false,
                som: false,
                coord_mode: None,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms: 5_000,
            }),
            &registry,
        );
        assert_eq!(max_act.exit_code, ExitCode::TestFailure, "{max_act:?}");
        assert_eq!(max_act.payload["status"], "max_steps_exceeded");
        assert_eq!(max_act.payload["steps_taken"], 1);
        let _ = server2.take_requests();

        // `act` returning `status: "failed"` returns `ExitCode::TestFailure` (1) and redacts secrets.
        let _ = session::handle(
            SessionRequest::Stop {
                sessions_dir,
                id: id2,
            },
            &registry,
        );
        drop(server2);

        let cli_fail_server = MockModelServer::start();
        cli_fail_server.push_reply(MockReply::chat_json(
            "hy4",
            json!({
                "status": "failed",
                "summary": format!("Blocked while handling {visual_secret}"),
                "reason": format!("Missing field for {visual_secret}"),
                "action": null,
                "confidence": 0.7
            }),
        ));
        let fail_act_start = json_stdout(&run_da_env(
            dir.path(),
            &[
                "session",
                "start",
                "--model",
                "openai::hy4",
                "--model-endpoint",
                &cli_fail_server.endpoint("/v1"),
            ],
            &[],
        ));
        let fail_act_id = fail_act_start["session_id"].as_str().unwrap().to_string();
        let fail_act = run_da_env(
            dir.path(),
            &[
                "session",
                "act",
                &fail_act_id,
                "--goal",
                "Check ${env:DA_ACT_SECRET_CASE}",
                "--max-steps",
                "2",
            ],
            &[("DA_ACT_SECRET_CASE", visual_secret)],
        );
        assert_eq!(fail_act.status.code(), Some(1), "{fail_act:?}");
        let fail_act_json = json_stdout(&fail_act);
        assert_eq!(fail_act_json["status"], "failed");
        assert_eq!(fail_act_json["summary"], "Blocked while handling ***");
        assert_eq!(fail_act_json["reason"], "Missing field for ***");
        let _ = run_da_env(dir.path(), &["session", "stop", &fail_act_id], &[]);
    }

    #[test]
    fn wave2_coord_mode_deep_think_som_wait_for_and_freeze_context() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use do_anything::core::session::{MaskedSomCapture, MaskedSomMark};
        use do_anything::session::WaitForRequest;
        use do_anything::session::model_hook::CoordMode;

        static SNAPSHOT_CALLS: AtomicUsize = AtomicUsize::new(0);
        static CAPTURE_CALLS: AtomicUsize = AtomicUsize::new(0);
        static REGION_CALLS: AtomicUsize = AtomicUsize::new(0);
        static SOM_CALLS: AtomicUsize = AtomicUsize::new(0);
        static READY: AtomicBool = AtomicBool::new(false);

        SNAPSHOT_CALLS.store(0, Ordering::SeqCst);
        CAPTURE_CALLS.store(0, Ordering::SeqCst);
        REGION_CALLS.store(0, Ordering::SeqCst);
        SOM_CALLS.store(0, Ordering::SeqCst);
        READY.store(false, Ordering::SeqCst);

        #[derive(Default)]
        struct FakeWave2Session {
            step_meta: Option<Value>,
        }

        impl Session for FakeWave2Session {
            fn close(&mut self) -> Result<(), String> {
                Ok(())
            }

            fn detach(&mut self) -> Result<Option<Value>, String> {
                Ok(Some(json!({ "alive": true })))
            }

            fn snapshot(
                &mut self,
                _scope_ref: Option<&str>,
                _max_depth: Option<usize>,
                _max_nodes: Option<usize>,
            ) -> Result<Option<Value>, String> {
                SNAPSHOT_CALLS.fetch_add(1, Ordering::SeqCst);
                let status = if READY.load(Ordering::SeqCst) {
                    "Build #992 READY"
                } else {
                    "Compiling..."
                };
                Ok(Some(json!({
                    "title": "Wave 2 Fake",
                    "status": status,
                    "tree": [
                        { "ref": "e1", "role": "button", "name": "Retry" },
                        { "ref": "e2", "role": "status", "name": status }
                    ]
                })))
            }

            fn snapshot_after_step(&mut self) -> Result<Option<Value>, String> {
                self.snapshot(None, None, None)
            }

            fn take_step_metadata(&mut self) -> Option<Value> {
                self.step_meta.take()
            }

            fn masked_viewport_capture(&mut self) -> Result<Option<MaskedViewportCapture>, String> {
                CAPTURE_CALLS.fetch_add(1, Ordering::SeqCst);
                Ok(Some(MaskedViewportCapture {
                    png: large_masked_png(),
                    width: 1000,
                    height: 800,
                }))
            }

            fn masked_region_capture(
                &mut self,
                _x: f64,
                _y: f64,
                width: u32,
                height: u32,
                scale: f64,
            ) -> Result<Option<MaskedViewportCapture>, String> {
                REGION_CALLS.fetch_add(1, Ordering::SeqCst);
                Ok(Some(MaskedViewportCapture {
                    png: large_masked_png(),
                    width: (f64::from(width.max(1)) * scale).round().max(1.0) as u32,
                    height: (f64::from(height.max(1)) * scale).round().max(1.0) as u32,
                }))
            }

            fn masked_som_capture(&mut self) -> Result<Option<MaskedSomCapture>, String> {
                SOM_CALLS.fetch_add(1, Ordering::SeqCst);
                Ok(Some(MaskedSomCapture {
                    capture: MaskedViewportCapture {
                        png: large_masked_png(),
                        width: 1000,
                        height: 800,
                    },
                    marks: vec![
                        MaskedSomMark {
                            id: 1,
                            ref_id: Some("e1".to_string()),
                            role: "button".to_string(),
                            label: "Retry".to_string(),
                            x: 120.0,
                            y: 200.0,
                            width: 12.0,
                            height: 12.0,
                        },
                        MaskedSomMark {
                            id: 2,
                            ref_id: None,
                            role: "button".to_string(),
                            label: "Upvote".to_string(),
                            x: 200.0,
                            y: 200.0,
                            width: 10.0,
                            height: 10.0,
                        },
                    ],
                }))
            }

            fn synthesize_at_point(
                &mut self,
                x: f64,
                y: f64,
            ) -> Result<Option<SynthesizedTarget>, String> {
                if ((110.0..=145.0).contains(&x) && (190.0..=225.0).contains(&y))
                    || ((480.0..=520.0).contains(&x) && (380.0..=420.0).contains(&y))
                {
                    Ok(Some(SynthesizedTarget {
                        locator: json!({ "testid": "retry-4104" }),
                        fragile: false,
                    }))
                } else {
                    Ok(None)
                }
            }
        }

        let mut registry = Registry::new();
        registry
            .register_session(SessionDefinition {
                kind: "browser",
                reattach: |_handle| Ok(Box::new(FakeWave2Session::default())),
                dispose_handle: |_| Ok(()),
            })
            .expect("register browser");
        registry
            .register(StepDefinition {
                name: "browser.open",
                description: "open fake wave2 page",
                args_schema: json!({
                    "type": "object",
                    "required": ["url"],
                    "properties": { "url": { "type": "string" } }
                }),
                validate: |_| Ok(()),
                check_retry: disallow_retry,
                lint_warnings: no_lint_warnings,
                run: |args, sessions| {
                    sessions
                        .get_or_create("browser", || Ok(FakeWave2Session::default()))
                        .map_err(StepError::Environment)?;
                    Ok(json!({ "url": args["url"] }))
                },
            })
            .expect("register browser.open");
        registry
            .register(StepDefinition {
                name: "browser.click",
                description: "click fake wave2 target",
                args_schema: json!({
                    "type": "object",
                    "properties": {
                        "testid": { "type": "string" },
                        "at": { "type": "object" }
                    }
                }),
                validate: |_| Ok(()),
                check_retry: disallow_retry,
                lint_warnings: no_lint_warnings,
                run: |args, _sessions| Ok(json!({ "clicked": args })),
            })
            .expect("register browser.click");

        let dir = TempDir::new("wave2-model-features");
        let sessions_dir = dir.path().join(".da/sessions");
        let server = MockModelServer::start();

        // DeepSeek model name auto-infers `CoordMode::Bbox1000`.
        let started = session::handle(
            SessionRequest::Start {
                sessions_dir: sessions_dir.clone(),
                idle_timeout_ms: 60_000,
                observe: Vec::new(),
                model_hook: None,
                model: Some(BuiltinModelSpec {
                    model: "auto/deepseek-v4.1-flash".to_string(),
                    adapter: Some("omlx".to_string()),
                    endpoint: Some(server.endpoint("/v1")),
                    api_key_env: None,
                    reasoning_effort: None,
                    coord_mode: Some(CoordMode::Auto),
                }),
                plugins: Vec::new(),
                preview_frames: false,
            },
            &registry,
        );
        assert_eq!(started.exit_code, ExitCode::Success, "{}", started.payload);
        let id = started.payload["session_id"].as_str().unwrap().to_string();

        let opened = session::handle(
            SessionRequest::Step {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                step: StepInput::Text(
                    r#"{"use":"browser.open","with":{"url":"http://127.0.0.1/wave2"}}"#.to_string(),
                ),
            },
            &registry,
        );
        assert_eq!(opened.exit_code, ExitCode::Success);

        // 1. Two-stage `deep_think` locate with `Bbox1000` auto-inference -> back-maps crop to (500, 400).
        server.push_reply(MockReply::chat_json(
            "auto/deepseek-v4.1-flash",
            json!({ "bbox": [485, 485, 515, 515], "confidence": 0.72 }),
        ));
        server.push_reply(MockReply::chat_json(
            "auto/deepseek-v4.1-flash",
            json!({ "bbox": [480, 480, 520, 520], "confidence": 0.96 }),
        ));
        let dt_loc = session::handle(
            SessionRequest::Locate(LocateRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                query: "Retry icon on row 4104".to_string(),
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                coord_mode: None,
                deep_think: true,
                som: false,
                timeout_ms: 5_000,
                click: false,
            }),
            &registry,
        );
        assert_eq!(dt_loc.exit_code, ExitCode::Success, "{}", dt_loc.payload);
        assert_eq!(dt_loc.payload["deep_think"]["stages"], 2);
        assert_eq!(dt_loc.payload["deep_think"]["scale"], 2.0);
        assert_eq!(dt_loc.payload["coord_mode"], "bbox-1000");
        assert_eq!(REGION_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(
            dt_loc.payload["synthesized_locator"]["testid"],
            "retry-4104"
        );
        assert_eq!(dt_loc.payload["usage"]["prompt_tokens"], 34);
        let bbox_reqs = server.take_requests();
        assert_eq!(bbox_reqs.len(), 2);
        assert!(
            bbox_reqs[0]
                .body
                .contains("genuinely absent from the screenshot")
                && !bbox_reqs[0].body.contains("already verified in Stage 1"),
            "Stage-1 bbox-1000 prompt must use full-frame refusal wording: {}",
            bbox_reqs[0].body
        );
        assert!(
            bbox_reqs[1].body.contains("already verified in Stage 1"),
            "Stage-2 bbox-1000 prompt must use zoomed-crop refusal wording: {}",
            bbox_reqs[1].body
        );

        // 1b. Two-stage `deep_think` locate under `CoordMode::Pixels` and `CoordMode::BboxPixels`:
        // Stage 2 receives 2x raster dimensions (`900x480` for `450x240` logical crop), accepts
        // bottom-right 2x pixels (`> 1x` logical bounds), and divides back to logical viewport space.
        server.push_reply(MockReply::chat_json(
            "openai::gpt-4o",
            json!({ "x": 500, "y": 400, "confidence": 0.8 }),
        ));
        server.push_reply(MockReply::chat_json(
            "openai::gpt-4o",
            json!({ "x": 675, "y": 360, "confidence": 0.95 }),
        ));
        let dt_px = session::handle(
            SessionRequest::Locate(LocateRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                query: "Tiny icon in pixel mode".to_string(),
                hook_override: None,
                model_override: Some(BuiltinModelSpec {
                    model: "openai::gpt-4o".to_string(),
                    adapter: Some("omlx".to_string()),
                    endpoint: Some(server.endpoint("/v1")),
                    api_key_env: None,
                    reasoning_effort: None,
                    coord_mode: Some(CoordMode::Auto),
                }),
                reasoning_effort_override: None,
                coord_mode: None,
                deep_think: true,
                som: false,
                timeout_ms: 5_000,
                click: false,
            }),
            &registry,
        );
        assert_eq!(dt_px.exit_code, ExitCode::Success, "{}", dt_px.payload);
        assert_eq!(dt_px.payload["coord_mode"], "pixels");
        let crop_x = dt_px.payload["deep_think"]["crop"]["x"].as_f64().unwrap();
        let crop_y = dt_px.payload["deep_think"]["crop"]["y"].as_f64().unwrap();
        let crop_w = dt_px.payload["deep_think"]["crop"]["width"]
            .as_u64()
            .unwrap();
        let crop_h = dt_px.payload["deep_think"]["crop"]["height"]
            .as_u64()
            .unwrap();
        let img_w = dt_px.payload["deep_think"]["crop"]["image_width"]
            .as_u64()
            .unwrap();
        let img_h = dt_px.payload["deep_think"]["crop"]["image_height"]
            .as_u64()
            .unwrap();
        assert_eq!(img_w, crop_w * 2);
        assert_eq!(img_h, crop_h * 2);
        assert!(
            (dt_px.payload["x"].as_f64().unwrap() - (crop_x + 337.5)).abs() < 1e-6,
            "{}",
            dt_px.payload
        );
        assert!(
            (dt_px.payload["y"].as_f64().unwrap() - (crop_y + 180.0)).abs() < 1e-6,
            "{}",
            dt_px.payload
        );
        let px_reqs = server.take_requests();
        assert_eq!(px_reqs.len(), 2);
        assert!(
            px_reqs[0]
                .body
                .contains("genuinely absent from the screenshot")
                && !px_reqs[0].body.contains("already verified in Stage 1"),
            "Stage-1 pixel prompt must use full-frame refusal wording: {}",
            px_reqs[0].body
        );
        assert!(
            px_reqs[1].body.contains(&format!("{img_w}x{img_h}")),
            "Stage-2 pixel prompt must match 2x raster dimensions {img_w}x{img_h}: {}",
            px_reqs[1].body
        );
        assert!(
            px_reqs[1].body.contains("already verified in Stage 1"),
            "Stage-2 pixel prompt must use zoomed-crop refusal wording: {}",
            px_reqs[1].body
        );

        server.push_reply(MockReply::chat_json(
            "auto/deepseek-v4.1-flash",
            json!({ "bbox": [480, 380, 520, 420], "confidence": 0.8 }),
        ));
        server.push_reply(MockReply::chat_json(
            "auto/deepseek-v4.1-flash",
            json!({ "bbox": [665, 350, 685, 370], "confidence": 0.95 }),
        ));
        let dt_bpx = session::handle(
            SessionRequest::Locate(LocateRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                query: "Tiny icon in bbox-pixels mode".to_string(),
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                coord_mode: Some(CoordMode::BboxPixels),
                deep_think: true,
                som: false,
                timeout_ms: 5_000,
                click: false,
            }),
            &registry,
        );
        assert_eq!(dt_bpx.exit_code, ExitCode::Success, "{}", dt_bpx.payload);
        assert_eq!(dt_bpx.payload["coord_mode"], "bbox-pixels");
        let bpx_crop_x = dt_bpx.payload["deep_think"]["crop"]["x"].as_f64().unwrap();
        let bpx_crop_y = dt_bpx.payload["deep_think"]["crop"]["y"].as_f64().unwrap();
        assert!(
            (dt_bpx.payload["x"].as_f64().unwrap() - (bpx_crop_x + 337.5)).abs() < 1e-6,
            "{}",
            dt_bpx.payload
        );
        assert!(
            (dt_bpx.payload["y"].as_f64().unwrap() - (bpx_crop_y + 180.0)).abs() < 1e-6,
            "{}",
            dt_bpx.payload
        );
        let bpx_reqs = server.take_requests();
        assert_eq!(bpx_reqs.len(), 2);
        assert!(
            bpx_reqs[0]
                .body
                .contains("genuinely absent from the screenshot")
                && !bpx_reqs[0].body.contains("already verified in Stage 1"),
            "Stage-1 bbox-pixels prompt must use full-frame refusal wording: {}",
            bpx_reqs[0].body
        );
        assert!(
            bpx_reqs[1].body.contains("already verified in Stage 1"),
            "Stage-2 bbox-pixels prompt must use zoomed-crop refusal wording: {}",
            bpx_reqs[1].body
        );

        // 1c. `act` without `--screenshot` on a `bbox-1000`-auto model must NOT prompt `0..1000` or `bbox`.
        server.push_reply(MockReply::chat_json(
            "auto/deepseek-v4.1-flash",
            json!({
                "status": "done",
                "summary": "Verified snapshot without screenshot",
                "reason": "Retry button visible",
                "action": null,
                "confidence": 0.99
            }),
        ));
        let act_no_shot = session::handle(
            SessionRequest::Act(ActRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                goal: "Check Retry button".to_string(),
                max_steps: 2,
                evidence: None,
                screenshot: false,
                som: false,
                coord_mode: Some(CoordMode::Bbox1000),
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms: 5_000,
            }),
            &registry,
        );
        assert_eq!(
            act_no_shot.exit_code,
            ExitCode::Success,
            "{}",
            act_no_shot.payload
        );
        let act_no_shot_reqs = server.take_requests();
        assert_eq!(act_no_shot_reqs.len(), 1);
        assert!(
            !act_no_shot_reqs[0].body.contains("0..1000"),
            "act without screenshot must not prompt 0..1000 grid: {}",
            act_no_shot_reqs[0].body
        );
        assert!(
            !act_no_shot_reqs[0].body.contains("\\\"bbox\\\":"),
            "act without screenshot must not prompt bbox coordinates: {}",
            act_no_shot_reqs[0].body
        );

        // 2. `--som` locate resolves `som_id: 1` to exact mark center (126, 206) and synthesizes locator.
        server.push_reply(MockReply::chat_json(
            "auto/deepseek-v4.1-flash",
            json!({ "som_id": 1, "confidence": 0.98 }),
        ));
        let som_loc = session::handle(
            SessionRequest::Locate(LocateRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                query: "Retry button".to_string(),
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                coord_mode: None,
                deep_think: false,
                som: true,
                timeout_ms: 5_000,
                click: false,
            }),
            &registry,
        );
        assert_eq!(som_loc.exit_code, ExitCode::Success, "{}", som_loc.payload);
        assert_eq!(som_loc.payload["som_marks_count"], 2);
        assert_eq!(som_loc.payload["som_id"], 1);
        assert_eq!(som_loc.payload["x"], 126.0);
        assert_eq!(som_loc.payload["y"], 206.0);
        assert_eq!(SOM_CALLS.load(Ordering::SeqCst), 1);
        let som_reqs = server.take_requests();
        assert_eq!(som_reqs.len(), 1);
        assert!(som_reqs[0].body.contains("som_marks"));

        // 3. `freeze-context` reuses frozen snapshot/screenshot across `snapshot`, `extract`, `judge`, and read-only `locate`.
        let frozen = session::handle(
            SessionRequest::FreezeContext {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                screenshot: true,
            },
            &registry,
        );
        assert_eq!(frozen.exit_code, ExitCode::Success, "{}", frozen.payload);
        assert_eq!(frozen.payload["frozen"], true);
        assert_eq!(frozen.payload["has_screenshot"], true);

        let snap_before = SNAPSHOT_CALLS.load(Ordering::SeqCst);
        let cap_before = CAPTURE_CALLS.load(Ordering::SeqCst);

        let f_snap = session::handle(
            SessionRequest::Snapshot {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                scope_ref: None,
                max_depth: None,
                max_nodes: None,
            },
            &registry,
        );
        assert_eq!(f_snap.exit_code, ExitCode::Success);
        assert_eq!(f_snap.payload["from_frozen_context"], true);

        server.push_reply(MockReply::chat_json(
            "auto/deepseek-v4.1-flash",
            json!({ "data": { "state": "Compiling..." }, "confidence": 0.9 }),
        ));
        let f_ext = session::handle(
            SessionRequest::Extract(ExtractRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                query: "Read build status".to_string(),
                schema: None,
                evidence: None,
                screenshot: true,
                save: None,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms: 5_000,
            }),
            &registry,
        );
        assert_eq!(f_ext.exit_code, ExitCode::Success, "{}", f_ext.payload);
        assert_eq!(f_ext.payload["from_frozen_context"], true);

        server.push_reply(MockReply::chat_json(
            "auto/deepseek-v4.1-flash",
            json!({ "passed": true, "rationale": "Compiling badge visible", "confidence": 0.9 }),
        ));
        let f_judge = session::handle(
            SessionRequest::Judge(JudgeRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                rubric: "Is build compiling?".to_string(),
                evidence: None,
                screenshot: true,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms: 5_000,
            }),
            &registry,
        );
        assert_eq!(f_judge.exit_code, ExitCode::Success, "{}", f_judge.payload);
        assert_eq!(f_judge.payload["from_frozen_context"], true);

        server.push_reply(MockReply::chat_json(
            "auto/deepseek-v4.1-flash",
            json!({ "bbox": [120, 250, 132, 265], "confidence": 0.9 }),
        ));
        let f_loc = session::handle(
            SessionRequest::Locate(LocateRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                query: "Retry icon".to_string(),
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                coord_mode: None,
                deep_think: false,
                som: false,
                timeout_ms: 5_000,
                click: false,
            }),
            &registry,
        );
        assert_eq!(f_loc.exit_code, ExitCode::Success, "{}", f_loc.payload);
        assert_eq!(f_loc.payload["from_frozen_context"], true);
        assert_eq!(
            SNAPSHOT_CALLS.load(Ordering::SeqCst),
            snap_before,
            "frozen reads must not invoke live snapshot()"
        );
        assert_eq!(
            CAPTURE_CALLS.load(Ordering::SeqCst),
            cap_before,
            "frozen reads must not invoke live masked_viewport_capture()"
        );
        let _ = server.take_requests();

        // Any mutating `step` automatically invalidates frozen context.
        let mut_step = session::handle(
            SessionRequest::Step {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                step: StepInput::Text(
                    r#"{"use":"browser.click","with":{"testid":"retry-4104"}}"#.to_string(),
                ),
            },
            &registry,
        );
        assert_eq!(mut_step.exit_code, ExitCode::Success);
        let state_after_mut = store::load_state(&sessions_dir.join(&id)).unwrap();
        assert!(!state_after_mut.context_frozen);

        // Explicit `unfreeze-context` is idempotent.
        let unfrozen = session::handle(
            SessionRequest::UnfreezeContext {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
            },
            &registry,
        );
        assert_eq!(unfrozen.exit_code, ExitCode::Success);
        assert_eq!(unfrozen.payload["frozen"], false);

        // 4. `wait-for`: skips unchanged state via FNV-1a fingerprint, then passes when state flips.
        server.push_reply(MockReply::chat_json(
            "auto/deepseek-v4.1-flash",
            json!({ "passed": false, "rationale": "Still compiling", "confidence": 0.9 }),
        ));
        server.push_reply(MockReply::chat_json(
            "auto/deepseek-v4.1-flash",
            json!({ "passed": true, "rationale": "Build #992 READY visible", "confidence": 0.99 }),
        ));
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(380));
            READY.store(true, Ordering::SeqCst);
        });
        let waited = session::handle(
            SessionRequest::WaitFor(WaitForRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                assertion: "Build #992 READY is displayed".to_string(),
                timeout_ms: 4_000,
                interval_ms: 100,
                evidence: None,
                screenshot: false,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                call_timeout_ms: 5_000,
            }),
            &registry,
        );
        flipper.join().unwrap();
        assert_eq!(waited.exit_code, ExitCode::Success, "{}", waited.payload);
        assert_eq!(waited.payload["passed"], true);
        assert_eq!(waited.payload["checks"], 2);
        assert!(
            waited.payload["skipped_unchanged"].as_u64().unwrap_or(0) >= 1,
            "unchanged polls should skip redundant VLM calls: {}",
            waited.payload
        );
        assert_eq!(server.take_requests().len(), 2);

        // 5. `wait-for` timeout returns `ExitCode::Timeout` (5) after skipping unchanged repeats.
        READY.store(false, Ordering::SeqCst);
        server.push_reply(MockReply::chat_json(
            "auto/deepseek-v4.1-flash",
            json!({ "passed": false, "rationale": "Never ready", "confidence": 0.95 }),
        ));
        let timed_out = session::handle(
            SessionRequest::WaitFor(WaitForRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                assertion: "Impossible state".to_string(),
                timeout_ms: 350,
                interval_ms: 100,
                evidence: None,
                screenshot: false,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                call_timeout_ms: 5_000,
            }),
            &registry,
        );
        assert_eq!(
            timed_out.exit_code,
            ExitCode::Timeout,
            "{}",
            timed_out.payload
        );
        assert_eq!(timed_out.payload["checks"], 1);

        // 6. Export omits `model.wait_for` and all model diagnostic entries.
        let exported = session::handle(
            SessionRequest::Export {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                options: ExportOptions {
                    case_name: Some("Wave 2 model-free export".to_string()),
                    include_reads: false,
                },
                out_path: None,
            },
            &registry,
        );
        assert_eq!(
            exported.exit_code,
            ExitCode::Success,
            "{}",
            exported.payload
        );
        let yaml = exported.raw_yaml.unwrap();
        assert!(!yaml.contains("model.wait_for"), "{yaml}");
        assert!(!yaml.contains("model.locate"), "{yaml}");
        assert!(!yaml.contains("model.judge"), "{yaml}");
        assert!(!yaml.contains("model.extract"), "{yaml}");
        assert!(yaml.contains("testid: retry-4104"), "{yaml}");

        // 7. `wait-for` while `paused_for_human` fails with `paused_for_human` rejection.
        let paused = session::handle(
            SessionRequest::Pause {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                reason: Some("CAPTCHA".to_string()),
            },
            &registry,
        );
        assert_eq!(paused.exit_code, ExitCode::Success);
        let paused_wait = session::handle(
            SessionRequest::WaitFor(WaitForRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                assertion: "Anything".to_string(),
                timeout_ms: 500,
                interval_ms: 100,
                evidence: None,
                screenshot: false,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                call_timeout_ms: 5_000,
            }),
            &registry,
        );
        assert_eq!(
            paused_wait.exit_code,
            ExitCode::TestFailure,
            "{}",
            paused_wait.payload
        );
        assert_eq!(paused_wait.payload["error"]["kind"], "paused_for_human");

        let _ = session::handle(SessionRequest::Stop { sessions_dir, id }, &registry);
    }

    #[test]
    fn builtin_ai_locate_refusal_edge_deep_think_and_act_invalid_output_recovery() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use do_anything::session::model_hook::CoordMode;

        static REGION_CALLS: AtomicUsize = AtomicUsize::new(0);
        static CLICK_CALLS: AtomicUsize = AtomicUsize::new(0);
        REGION_CALLS.store(0, Ordering::SeqCst);
        CLICK_CALLS.store(0, Ordering::SeqCst);

        struct FakeSession;

        impl Session for FakeSession {
            fn close(&mut self) -> Result<(), String> {
                Ok(())
            }

            fn detach(&mut self) -> Result<Option<Value>, String> {
                Ok(Some(json!({ "alive": true })))
            }

            fn snapshot(
                &mut self,
                _scope_ref: Option<&str>,
                _max_depth: Option<usize>,
                _max_nodes: Option<usize>,
            ) -> Result<Option<Value>, String> {
                Ok(Some(json!({
                    "title": "Hardening Fixture",
                    "tree": [
                        { "ref": "e1", "role": "button", "name": "Submit" }
                    ]
                })))
            }

            fn snapshot_after_step(&mut self) -> Result<Option<Value>, String> {
                self.snapshot(None, None, None)
            }

            fn masked_viewport_capture(&mut self) -> Result<Option<MaskedViewportCapture>, String> {
                Ok(Some(MaskedViewportCapture {
                    png: large_masked_png(),
                    width: 1000,
                    height: 800,
                }))
            }

            fn masked_region_capture(
                &mut self,
                _x: f64,
                _y: f64,
                width: u32,
                height: u32,
                scale: f64,
            ) -> Result<Option<MaskedViewportCapture>, String> {
                REGION_CALLS.fetch_add(1, Ordering::SeqCst);
                Ok(Some(MaskedViewportCapture {
                    png: large_masked_png(),
                    width: (f64::from(width.max(1)) * scale).round().max(1.0) as u32,
                    height: (f64::from(height.max(1)) * scale).round().max(1.0) as u32,
                }))
            }

            fn synthesize_at_point(
                &mut self,
                _x: f64,
                _y: f64,
            ) -> Result<Option<SynthesizedTarget>, String> {
                Ok(Some(SynthesizedTarget {
                    locator: json!({ "testid": "corner-btn" }),
                    fragile: false,
                }))
            }
        }

        let mut registry = Registry::new();
        registry
            .register_session(SessionDefinition {
                kind: "browser",
                reattach: |_handle| Ok(Box::new(FakeSession)),
                dispose_handle: |_| Ok(()),
            })
            .unwrap();
        registry
            .register(StepDefinition {
                name: "browser.open",
                description: "fake open",
                args_schema: json!({ "type": "object" }),
                validate: |_| Ok(()),
                check_retry: disallow_retry,
                lint_warnings: no_lint_warnings,
                run: |_args, sessions| {
                    sessions
                        .get_or_create("browser", || Ok(FakeSession))
                        .map_err(StepError::Environment)?;
                    Ok(json!({ "opened": true }))
                },
            })
            .unwrap();
        registry
            .register(StepDefinition {
                name: "browser.click",
                description: "fake click",
                args_schema: json!({
                    "type": "object",
                    "properties": {
                        "ref": { "type": "string" },
                        "at": { "type": "object" }
                    }
                }),
                validate: |_| Ok(()),
                check_retry: disallow_retry,
                lint_warnings: no_lint_warnings,
                run: |_args, _sessions| {
                    CLICK_CALLS.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({ "clicked": true }))
                },
            })
            .unwrap();

        let dir = TempDir::new("hardening-fixes");
        let sessions_dir = dir.path().join("sessions");
        let server = MockModelServer::start();

        let started = session::handle(
            SessionRequest::Start {
                sessions_dir: sessions_dir.clone(),
                idle_timeout_ms: 60_000,
                observe: Vec::new(),
                model_hook: None,
                model: Some(BuiltinModelSpec {
                    model: "qwen3-vl-8b".to_string(),
                    adapter: Some("omlx".to_string()),
                    endpoint: Some(server.endpoint("/v1")),
                    api_key_env: None,
                    reasoning_effort: None,
                    coord_mode: Some(CoordMode::Auto),
                }),
                plugins: Vec::new(),
                preview_frames: false,
            },
            &registry,
        );
        assert_eq!(started.exit_code, ExitCode::Success, "{}", started.payload);
        let id = started.payload["session_id"].as_str().unwrap().to_string();

        let opened = session::handle(
            SessionRequest::Step {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                step: StepInput::Text(r#"{"use":"browser.open","with":{}}"#.to_string()),
            },
            &registry,
        );
        assert_eq!(opened.exit_code, ExitCode::Success);

        // 1a. `locate` explicit refusal (`found: false`) skips Stage-2 crop and `--click`.
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "found": false,
                "bbox": null,
                "reason": "No Delete button is visible on the page",
                "confidence": 0.94
            }),
        ));
        let refused = session::handle(
            SessionRequest::Locate(LocateRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                query: "Click the Delete button".to_string(),
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                coord_mode: None,
                deep_think: true,
                som: false,
                timeout_ms: 5_000,
                click: true,
            }),
            &registry,
        );
        assert_eq!(
            refused.exit_code,
            ExitCode::TestFailure,
            "{}",
            refused.payload
        );
        assert_eq!(refused.payload["ok"], false, "{}", refused.payload);
        assert_eq!(refused.payload["found"], false, "{}", refused.payload);
        assert_eq!(
            refused.payload["reason"],
            "No Delete button is visible on the page"
        );
        assert_eq!(refused.payload["deep_think"]["stages"], 1);
        assert_eq!(refused.payload["deep_think"]["reason"], "not_found");
        assert_eq!(REGION_CALLS.load(Ordering::SeqCst), 0);
        assert_eq!(CLICK_CALLS.load(Ordering::SeqCst), 0);
        let _ = server.take_requests();

        // 1b. Frozen-context read-only `locate` also honors `found: false`.
        let frozen = session::handle(
            SessionRequest::FreezeContext {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                screenshot: true,
            },
            &registry,
        );
        assert_eq!(frozen.exit_code, ExitCode::Success);
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "found": false,
                "bbox": null,
                "reason": "Absent in frozen frame",
                "confidence": 0.9
            }),
        ));
        let frozen_refused = session::handle(
            SessionRequest::Locate(LocateRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                query: "Ghost control".to_string(),
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                coord_mode: None,
                deep_think: false,
                som: false,
                timeout_ms: 5_000,
                click: false,
            }),
            &registry,
        );
        assert_eq!(
            frozen_refused.exit_code,
            ExitCode::TestFailure,
            "{}",
            frozen_refused.payload
        );
        assert_eq!(frozen_refused.payload["found"], false);
        assert_eq!(frozen_refused.payload["from_frozen_context"], true);
        let _ = server.take_requests();
        let _ = session::handle(
            SessionRequest::UnfreezeContext {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
            },
            &registry,
        );

        // 2a. `--deep-think` skips Stage-2 when Stage-1 bbox is already viewport-large in both axes.
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "found": true,
                "bbox": [100, 100, 700, 600],
                "reason": null,
                "confidence": 0.95
            }),
        ));
        let large_dt = session::handle(
            SessionRequest::Locate(LocateRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                query: "Main hero card".to_string(),
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                coord_mode: None,
                deep_think: true,
                som: false,
                timeout_ms: 5_000,
                click: false,
            }),
            &registry,
        );
        assert_eq!(
            large_dt.exit_code,
            ExitCode::Success,
            "{}",
            large_dt.payload
        );
        assert_eq!(large_dt.payload["found"], true);
        assert_eq!(large_dt.payload["deep_think"]["stages"], 1);
        assert_eq!(
            large_dt.payload["deep_think"]["reason"],
            "target_already_large"
        );
        assert_eq!(REGION_CALLS.load(Ordering::SeqCst), 0);
        let _ = server.take_requests();

        // 2b. Edge-clamped Stage-2 crop communicates non-centered `crop_anchor` and supports Stage-2 refusal.
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "found": true,
                "bbox": [8, 8, 28, 28],
                "reason": null,
                "confidence": 0.65
            }),
        ));
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "found": false,
                "bbox": null,
                "reason": "Corner element is a logo, not the target icon",
                "confidence": 0.92
            }),
        ));
        let edge_dt_refused = session::handle(
            SessionRequest::Locate(LocateRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                query: "Corner gear icon".to_string(),
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                coord_mode: None,
                deep_think: true,
                som: false,
                timeout_ms: 5_000,
                click: false,
            }),
            &registry,
        );
        assert_eq!(
            edge_dt_refused.exit_code,
            ExitCode::TestFailure,
            "{}",
            edge_dt_refused.payload
        );
        assert_eq!(edge_dt_refused.payload["found"], false);
        assert_eq!(edge_dt_refused.payload["deep_think"]["stages"], 2);
        assert_eq!(edge_dt_refused.payload["deep_think"]["edge_clamped"], true);
        assert_eq!(
            edge_dt_refused.payload["deep_think"]["stage2_refused"],
            true
        );
        assert_eq!(REGION_CALLS.load(Ordering::SeqCst), 1);
        let edge_reqs = server.take_requests();
        assert_eq!(edge_reqs.len(), 2);
        assert!(
            edge_reqs[1].body.contains("crop_anchor"),
            "Stage-2 payload must pass crop_anchor: {}",
            edge_reqs[1].body
        );
        assert!(
            edge_reqs[1].body.contains("NOT at the crop center"),
            "Edge-clamped Stage-2 prompt must warn target is off-center: {}",
            edge_reqs[1].body
        );

        // 3a. `act` self-corrects after malformed JSON (turn 1) and unavailable action (turn 2).
        server.push_reply(MockReply::chat_text(
            "qwen3-vl-8b",
            "Sure, I will click the submit button now!",
        ));
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "continue",
                "summary": "Try nonexistent action",
                "action": { "kind": "step", "use": "browser.nonexistent", "with": {} },
                "confidence": 0.5
            }),
        ));
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "continue",
                "summary": "Click submit button",
                "action": { "kind": "step", "use": "browser.click", "with": { "ref": "e1" } },
                "confidence": 0.9
            }),
        ));
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "done",
                "summary": "Submitted after recovering",
                "reason": "Clicked submit",
                "action": null,
                "confidence": 0.98
            }),
        ));
        let recovered = session::handle(
            SessionRequest::Act(ActRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                goal: "Click Submit".to_string(),
                max_steps: 5,
                evidence: None,
                screenshot: false,
                som: false,
                coord_mode: None,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms: 5_000,
            }),
            &registry,
        );
        assert_eq!(
            recovered.exit_code,
            ExitCode::Success,
            "{}",
            recovered.payload
        );
        assert_eq!(recovered.payload["status"], "done");
        assert_eq!(recovered.payload["steps_taken"], 1);
        assert_eq!(recovered.payload["model_calls"], 4);
        assert_eq!(recovered.payload["usage"]["total_tokens"], 104);
        assert_eq!(CLICK_CALLS.load(Ordering::SeqCst), 1);
        let act_reqs = server.take_requests();
        assert_eq!(act_reqs.len(), 4);
        assert!(
            act_reqs[1].body.contains("invalid_output"),
            "Turn 2 must see turn 1 invalid_output error in history: {}",
            act_reqs[1].body
        );
        assert!(
            act_reqs[2].body.contains("browser.nonexistent"),
            "Turn 3 must see turn 2 unavailable action error in history: {}",
            act_reqs[2].body
        );

        // 3b. Exceeding consecutive invalid-output retry cap fails with `ExitCode::Environment`.
        server.push_reply(MockReply::chat_text("qwen3-vl-8b", "not json 1"));
        server.push_reply(MockReply::chat_text("qwen3-vl-8b", "not json 2"));
        server.push_reply(MockReply::chat_text("qwen3-vl-8b", "not json 3"));
        let too_many_bad = session::handle(
            SessionRequest::Act(ActRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                goal: "Always malformed".to_string(),
                max_steps: 5,
                evidence: None,
                screenshot: false,
                som: false,
                coord_mode: None,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms: 5_000,
            }),
            &registry,
        );
        assert_eq!(
            too_many_bad.exit_code,
            ExitCode::Environment,
            "{}",
            too_many_bad.payload
        );
        assert_eq!(server.take_requests().len(), 3);

        // 3c. Transport HTTP 500 fails fast on turn 1 without consuming retry budget.
        server.push_reply(MockReply::status_text(
            500,
            "Internal Server Error",
            "upstream backend unavailable",
        ));
        let transport_fail = session::handle(
            SessionRequest::Act(ActRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                goal: "Fail fast on 500".to_string(),
                max_steps: 5,
                evidence: None,
                screenshot: false,
                som: false,
                coord_mode: None,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms: 5_000,
            }),
            &registry,
        );
        assert_eq!(
            transport_fail.exit_code,
            ExitCode::Environment,
            "{}",
            transport_fail.payload
        );
        assert_eq!(
            server.take_requests().len(),
            1,
            "HTTP 500 transport failure must fail fast without retrying"
        );

        let _ = session::handle(SessionRequest::Stop { sessions_dir, id }, &registry);
    }

    #[test]
    fn builtin_ai_act_feeds_bounded_step_results_into_history_and_omits_empty_results() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use do_anything::session::model_hook::CoordMode;

        static READ_CALLS: AtomicUsize = AtomicUsize::new(0);
        READ_CALLS.store(0, Ordering::SeqCst);

        struct ReadFakeSession;

        impl Session for ReadFakeSession {
            fn close(&mut self) -> Result<(), String> {
                Ok(())
            }

            fn detach(&mut self) -> Result<Option<Value>, String> {
                Ok(Some(json!({ "alive": true })))
            }

            fn snapshot(
                &mut self,
                _scope_ref: Option<&str>,
                _max_depth: Option<usize>,
                _max_nodes: Option<usize>,
            ) -> Result<Option<Value>, String> {
                Ok(Some(json!({
                    "title": "Copy Fixture",
                    "tree": [
                        { "ref": "e1", "role": "textbox", "name": "Source" },
                        { "ref": "e2", "role": "textbox", "name": "Target" }
                    ]
                })))
            }

            fn snapshot_after_step(&mut self) -> Result<Option<Value>, String> {
                self.snapshot(None, None, None)
            }
        }

        let mut registry = Registry::new();
        registry
            .register_session(SessionDefinition {
                kind: "browser",
                reattach: |_handle| Ok(Box::new(ReadFakeSession)),
                dispose_handle: |_| Ok(()),
            })
            .unwrap();
        registry
            .register(StepDefinition {
                name: "browser.open",
                description: "fake open",
                args_schema: json!({ "type": "object" }),
                validate: |_| Ok(()),
                check_retry: disallow_retry,
                lint_warnings: no_lint_warnings,
                run: |_args, sessions| {
                    sessions
                        .get_or_create("browser", || Ok(ReadFakeSession))
                        .map_err(StepError::Environment)?;
                    Ok(json!({}))
                },
            })
            .unwrap();
        registry
            .register(StepDefinition {
                name: "browser.read",
                description: "fake read",
                args_schema: json!({
                    "type": "object",
                    "properties": { "ref": { "type": "string" } }
                }),
                validate: |_| Ok(()),
                check_retry: disallow_retry,
                lint_warnings: no_lint_warnings,
                run: |_args, _sessions| {
                    let n = READ_CALLS.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        Ok(json!({ "text": "copied-phrase-alpha-42" }))
                    } else {
                        Ok(json!({ "text": "Z".repeat(2500) }))
                    }
                },
            })
            .unwrap();
        registry
            .register(StepDefinition {
                name: "browser.type",
                description: "fake type",
                args_schema: json!({
                    "type": "object",
                    "properties": {
                        "ref": { "type": "string" },
                        "text": { "type": "string" }
                    }
                }),
                validate: |_| Ok(()),
                check_retry: disallow_retry,
                lint_warnings: no_lint_warnings,
                run: |_args, _sessions| Ok(json!({})),
            })
            .unwrap();

        let dir = TempDir::new("act-history-result");
        let sessions_dir = dir.path().join("sessions");
        let server = MockModelServer::start();

        let started = session::handle(
            SessionRequest::Start {
                sessions_dir: sessions_dir.clone(),
                idle_timeout_ms: 60_000,
                observe: Vec::new(),
                model_hook: None,
                model: Some(BuiltinModelSpec {
                    model: "qwen3-vl-8b".to_string(),
                    adapter: Some("omlx".to_string()),
                    endpoint: Some(server.endpoint("/v1")),
                    api_key_env: None,
                    reasoning_effort: None,
                    coord_mode: Some(CoordMode::Auto),
                }),
                plugins: Vec::new(),
                preview_frames: false,
            },
            &registry,
        );
        assert_eq!(started.exit_code, ExitCode::Success, "{}", started.payload);
        let id = started.payload["session_id"].as_str().unwrap().to_string();

        let opened = session::handle(
            SessionRequest::Step {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                step: StepInput::Flags {
                    action: "browser.open".to_string(),
                    with_raw: Some("{}".to_string()),
                    args: Vec::new(),
                    save: Vec::new(),
                },
            },
            &registry,
        );
        assert_eq!(opened.exit_code, ExitCode::Success, "{}", opened.payload);

        // Turn 1: browser.read -> returns {"text":"copied-phrase-alpha-42"}
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "continue",
                "summary": "Read source textarea",
                "action": { "kind": "step", "use": "browser.read", "with": { "ref": "e1" } },
                "confidence": 0.9
            }),
        ));
        // Turn 2: browser.type -> returns {} (result omitted in history)
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "continue",
                "summary": "Type copied text",
                "action": { "kind": "step", "use": "browser.type", "with": { "ref": "e2", "text": "copied-phrase-alpha-42" } },
                "confidence": 0.9
            }),
        ));
        // Turn 3: browser.read -> returns oversized 2500-char text (must be bounded in history)
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "continue",
                "summary": "Read huge text",
                "action": { "kind": "step", "use": "browser.read", "with": { "ref": "e1" } },
                "confidence": 0.9
            }),
        ));
        // Turn 4: done
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "done",
                "summary": "Finished copying",
                "reason": "Copied text observed and typed",
                "action": null,
                "confidence": 0.98
            }),
        ));

        let acted = session::handle(
            SessionRequest::Act(ActRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                goal: "Copy text from Source into Target".to_string(),
                max_steps: 5,
                evidence: None,
                screenshot: false,
                som: false,
                coord_mode: None,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms: 5_000,
            }),
            &registry,
        );
        assert_eq!(acted.exit_code, ExitCode::Success, "{}", acted.payload);
        assert_eq!(acted.payload["status"], "done");
        assert_eq!(acted.payload["steps_taken"], 3);

        let reqs = server.take_requests();
        assert_eq!(reqs.len(), 4);

        // Extract the embedded JSON user payload from each OpenAI chat completion request.
        let extract_history = |body: &str| -> Vec<Value> {
            let parsed: Value = serde_json::from_str(body).expect("valid openai request");
            let user_text = parsed["messages"][1]["content"]
                .as_str()
                .expect("text user message");
            let payload: Value = serde_json::from_str(user_text).expect("act_step payload json");
            payload["history"]
                .as_array()
                .expect("history array")
                .clone()
        };

        let h2 = extract_history(&reqs[1].body);
        assert_eq!(h2.len(), 1);
        assert_eq!(
            h2[0]["result"]["text"], "copied-phrase-alpha-42",
            "Turn 2 must see turn 1 browser.read result in history: {h2:?}"
        );

        let h3 = extract_history(&reqs[2].body);
        assert_eq!(h3.len(), 2);
        assert!(
            h3[1].get("result").is_none(),
            "Empty {{}} result from browser.type must be omitted from history: {h3:?}"
        );

        let h4 = extract_history(&reqs[3].body);
        assert_eq!(h4.len(), 3);
        let huge_text = h4[2]["result"]["text"]
            .as_str()
            .expect("truncated text string in history");
        assert!(
            huge_text.ends_with("...") && huge_text.chars().count() <= 520,
            "Oversized browser.read result must be bounded in history (len={}): {huge_text}",
            huge_text.chars().count()
        );

        let _ = session::handle(SessionRequest::Stop { sessions_dir, id }, &registry);
    }

    #[test]
    fn builtin_ai_act_annotates_unchanged_page_repeated_errors_and_invalid_kind_hint() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use do_anything::session::model_hook::CoordMode;

        static PAGE_STATE: AtomicUsize = AtomicUsize::new(0);
        static FAIL_COUNT: AtomicUsize = AtomicUsize::new(0);
        PAGE_STATE.store(0, Ordering::SeqCst);
        FAIL_COUNT.store(0, Ordering::SeqCst);

        struct StagnationFakeSession;

        impl Session for StagnationFakeSession {
            fn close(&mut self) -> Result<(), String> {
                Ok(())
            }

            fn detach(&mut self) -> Result<Option<Value>, String> {
                Ok(Some(json!({ "alive": true })))
            }

            fn snapshot(
                &mut self,
                _scope_ref: Option<&str>,
                _max_depth: Option<usize>,
                _max_nodes: Option<usize>,
            ) -> Result<Option<Value>, String> {
                let label = match PAGE_STATE.load(Ordering::SeqCst) {
                    0 => "Idle",
                    1 => "AsyncUpdated",
                    _ => "Submitted",
                };
                Ok(Some(json!({
                    "title": label,
                    "tree": [
                        { "ref": "e1", "role": "button", "name": "Noop" },
                        { "ref": "e2", "role": "button", "name": "RealSubmit" },
                        { "ref": "e3", "role": "button", "name": "Occluded" }
                    ]
                })))
            }

            fn snapshot_after_step(&mut self) -> Result<Option<Value>, String> {
                self.snapshot(None, None, None)
            }
        }

        let mut registry = Registry::new();
        registry
            .register_session(SessionDefinition {
                kind: "browser",
                reattach: |_handle| Ok(Box::new(StagnationFakeSession)),
                dispose_handle: |_| Ok(()),
            })
            .unwrap();
        registry
            .register(StepDefinition {
                name: "browser.open",
                description: "fake open",
                args_schema: json!({ "type": "object" }),
                validate: |_| Ok(()),
                check_retry: disallow_retry,
                lint_warnings: no_lint_warnings,
                run: |_args, sessions| {
                    sessions
                        .get_or_create("browser", || Ok(StagnationFakeSession))
                        .map_err(StepError::Environment)?;
                    Ok(json!({}))
                },
            })
            .unwrap();
        registry
            .register(StepDefinition {
                name: "browser.click",
                description: "fake click",
                args_schema: json!({
                    "type": "object",
                    "properties": { "ref": { "type": "string" } }
                }),
                validate: |_| Ok(()),
                check_retry: disallow_retry,
                lint_warnings: no_lint_warnings,
                run: |args, _sessions| match args.get("ref").and_then(Value::as_str) {
                    Some("e2") => {
                        PAGE_STATE.store(2, Ordering::SeqCst);
                        Ok(json!({}))
                    }
                    Some("e3") => {
                        FAIL_COUNT.fetch_add(1, Ordering::SeqCst);
                        Err(StepError::Execution(
                            "ref `e3` was occluded by <span> \"Tu\"".to_string(),
                        ))
                    }
                    _ => Ok(json!({})),
                },
            })
            .unwrap();
        registry
            .register(StepDefinition {
                name: "browser.read",
                description: "fake read",
                args_schema: json!({
                    "type": "object",
                    "properties": { "ref": { "type": "string" } }
                }),
                validate: |_| Ok(()),
                check_retry: disallow_retry,
                lint_warnings: no_lint_warnings,
                run: |args, _sessions| {
                    if args.get("ref").and_then(Value::as_str) == Some("e_async") {
                        PAGE_STATE.store(1, Ordering::SeqCst);
                        return Ok(json!({ "text": "status-updated" }));
                    }
                    Ok(json!({ "text": "status-idle" }))
                },
            })
            .unwrap();

        let dir = TempDir::new("act-stagnation-signals");
        let sessions_dir = dir.path().join("sessions");
        let server = MockModelServer::start();

        let started = session::handle(
            SessionRequest::Start {
                sessions_dir: sessions_dir.clone(),
                idle_timeout_ms: 60_000,
                observe: Vec::new(),
                model_hook: None,
                model: Some(BuiltinModelSpec {
                    model: "qwen3-vl-8b".to_string(),
                    adapter: Some("omlx".to_string()),
                    endpoint: Some(server.endpoint("/v1")),
                    api_key_env: None,
                    reasoning_effort: None,
                    coord_mode: Some(CoordMode::Auto),
                }),
                plugins: Vec::new(),
                preview_frames: false,
            },
            &registry,
        );
        assert_eq!(started.exit_code, ExitCode::Success, "{}", started.payload);
        let id = started.payload["session_id"].as_str().unwrap().to_string();

        let opened = session::handle(
            SessionRequest::Step {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                step: StepInput::Flags {
                    action: "browser.open".to_string(),
                    with_raw: Some("{}".to_string()),
                    args: Vec::new(),
                    save: Vec::new(),
                },
            },
            &registry,
        );
        assert_eq!(opened.exit_code, ExitCode::Success, "{}", opened.payload);

        // Turn 1: shorthand invalid kind `"click"` -> self-corrects on turn 2 after concrete JSON hint.
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "continue",
                "summary": "Bad shorthand click",
                "action": { "kind": "click", "ref": "e1" },
                "confidence": 0.5
            }),
        ));
        // Turn 2: no-op click on e1 (snapshot stays Idle -> page_changed: false).
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "continue",
                "summary": "No-op click 1",
                "action": { "kind": "step", "use": "browser.click", "with": { "ref": "e1" } },
                "confidence": 0.8
            }),
        ));
        // Turn 3: second consecutive no-op click on e1 -> stronger stagnation note.
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "continue",
                "summary": "No-op click 2",
                "action": { "kind": "step", "use": "browser.click", "with": { "ref": "e1" } },
                "confidence": 0.8
            }),
        ));
        // Turn 4: read-only browser.read (snapshot stays Idle) -> must NOT emit page_changed: false.
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "continue",
                "summary": "Read status",
                "action": { "kind": "step", "use": "browser.read", "with": { "ref": "e1" } },
                "confidence": 0.9
            }),
        ));
        // Turn 5: read-only browser.read while page updates asynchronously -> resets consecutive_unchanged.
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "continue",
                "summary": "Read after async update",
                "action": { "kind": "step", "use": "browser.read", "with": { "ref": "e_async" } },
                "confidence": 0.9
            }),
        ));
        // Turn 6: no-op click on the newly updated page -> starts fresh at streak 1 (`did not change`, not `Stop repeating`).
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "continue",
                "summary": "No-op click after async update",
                "action": { "kind": "step", "use": "browser.click", "with": { "ref": "e1" } },
                "confidence": 0.8
            }),
        ));
        // Turn 7 & 8: two identical occluded click failures on e3 -> turn 9 sees strategy-switch note.
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "continue",
                "summary": "Occluded click 1",
                "action": { "kind": "step", "use": "browser.click", "with": { "ref": "e3" } },
                "confidence": 0.7
            }),
        ));
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "continue",
                "summary": "Occluded click 2",
                "action": { "kind": "step", "use": "browser.click", "with": { "ref": "e3" } },
                "confidence": 0.7
            }),
        ));
        // Turn 9: real click on e2 mutates snapshot -> Turn 10 sees NO page_changed: false.
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "continue",
                "summary": "Real submit click",
                "action": { "kind": "step", "use": "browser.click", "with": { "ref": "e2" } },
                "confidence": 0.95
            }),
        ));
        // Turn 10: done.
        server.push_reply(MockReply::chat_json(
            "qwen3-vl-8b",
            json!({
                "status": "done",
                "summary": "Submitted",
                "reason": "Title changed to Submitted",
                "action": null,
                "confidence": 0.99
            }),
        ));

        let acted = session::handle(
            SessionRequest::Act(ActRequest {
                sessions_dir: sessions_dir.clone(),
                id: id.clone(),
                base_directory: dir.path().to_path_buf(),
                goal: "Submit form".to_string(),
                max_steps: 12,
                evidence: None,
                screenshot: false,
                som: false,
                coord_mode: None,
                hook_override: None,
                model_override: None,
                reasoning_effort_override: None,
                timeout_ms: 5_000,
            }),
            &registry,
        );
        assert_eq!(acted.exit_code, ExitCode::Success, "{}", acted.payload);
        assert_eq!(acted.payload["status"], "done");
        assert_eq!(FAIL_COUNT.load(Ordering::SeqCst), 2);

        let reqs = server.take_requests();
        assert_eq!(reqs.len(), 10);

        let extract_history = |body: &str| -> Vec<Value> {
            let parsed: Value = serde_json::from_str(body).expect("valid openai request");
            let user_text = parsed["messages"][1]["content"]
                .as_str()
                .expect("text user message");
            let payload: Value = serde_json::from_str(user_text).expect("act_step payload json");
            payload["history"]
                .as_array()
                .expect("history array")
                .clone()
        };

        // Turn 2 sees concrete JSON example for invalid `kind: "click"`.
        let h2 = extract_history(&reqs[1].body);
        assert!(
            h2[0]["error"]
                .as_str()
                .unwrap_or("")
                .contains(r#"{"kind":"step","use":"browser.click""#),
            "Turn 2 invalid_output must include concrete JSON example: {:?}",
            h2[0]
        );

        // Turn 3 sees page_changed=false after first no-op click.
        let h3 = extract_history(&reqs[2].body);
        assert_eq!(h3[1]["page_changed"], false, "{:?}", h3[1]);
        assert!(
            h3[1]["note"]
                .as_str()
                .unwrap_or("")
                .contains("did not change")
        );

        // Turn 4 sees consecutive stagnation note after second no-op click.
        let h4 = extract_history(&reqs[3].body);
        assert_eq!(h4[2]["page_changed"], false, "{:?}", h4[2]);
        assert!(
            h4[2]["note"]
                .as_str()
                .unwrap_or("")
                .contains("Stop repeating"),
            "{:?}",
            h4[2]
        );

        // Turn 5 sees browser.read result WITHOUT false page_changed=false.
        let h5 = extract_history(&reqs[4].body);
        assert_eq!(h5[3]["result"]["text"], "status-idle", "{:?}", h5[3]);
        assert!(
            h5[3].get("page_changed").is_none(),
            "read-only browser.read must never emit page_changed=false: {:?}",
            h5[3]
        );

        // Turn 6 sees async-updated browser.read without page_changed=false, and streak resets.
        let h6 = extract_history(&reqs[5].body);
        assert_eq!(h6[4]["result"]["text"], "status-updated", "{:?}", h6[4]);
        assert!(h6[4].get("page_changed").is_none(), "{:?}", h6[4]);

        // Turn 7 sees first-level stagnation note (`did not change`, NOT `Stop repeating`) after async reset.
        let h7 = extract_history(&reqs[6].body);
        assert_eq!(h7[5]["page_changed"], false, "{:?}", h7[5]);
        assert!(
            h7[5]["note"]
                .as_str()
                .unwrap_or("")
                .contains("did not change")
                && !h7[5]["note"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Stop repeating"),
            "async page update during read-only turn must reset stagnation streak: {:?}",
            h7[5]
        );

        // Turn 9 sees strategy-switch note on the second identical occluded error (and none on the first).
        let h9 = extract_history(&reqs[8].body);
        assert!(h9[6].get("note").is_none(), "{:?}", h9[6]);
        assert!(
            h9[7]["note"]
                .as_str()
                .unwrap_or("")
                .contains("Switch strategy"),
            "second identical failure must emit Switch strategy note: {:?}",
            h9[7]
        );

        // Turn 10 sees NO page_changed=false after real mutating click changed snapshot title.
        let h10 = extract_history(&reqs[9].body);
        assert!(
            h10[8].get("page_changed").is_none(),
            "mutating click that changed snapshot must not set page_changed=false: {:?}",
            h10[8]
        );

        let _ = session::handle(SessionRequest::Stop { sessions_dir, id }, &registry);
    }
}

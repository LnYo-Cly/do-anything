#![cfg(all(feature = "http", feature = "cli"))]

//! End-to-end integration tests for `da session replay` (parameterized 0-token
//! skeleton replay, slice resume, human pause gating, `retry:` support, bounded
//! `--on-failure ai-heal` recovery + YAML re-export, and MCP `replay`).

#[cfg(feature = "ai")]
use std::collections::VecDeque;
#[cfg(feature = "ai")]
use std::io::Read;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
#[cfg(feature = "mcp")]
use std::process::Stdio;
use std::process::{Command, Output};
use std::sync::Arc;
#[cfg(feature = "ai")]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "da-session-replay-{}-{}-{id}",
            std::process::id(),
            label
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write(&self, name: &str, contents: &str) -> PathBuf {
        let p = self.path.join(name);
        std::fs::write(&p, contents).expect("write fixture file");
        p
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn run_da(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(da());
    cmd.current_dir(cwd).args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn da")
}

fn parse_json_stdout(output: &Output) -> Value {
    let text = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(text.trim()).unwrap_or_else(|err| {
        panic!(
            "expected JSON stdout, got error {err}\nstdout:\n{text}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// Tiny loopback HTTP app simulating an order workflow:
/// - `GET /search?shop=...&drink=...` -> 200 `{ "item_id": "item-<shop>-<drink>", "ready": true }`
/// - `GET /spec?item=...` -> 200 `{ "spec_token": "spec-ok" }`
/// - `GET /checkout?item=...&spec=...` -> 200 `{ "order_status": "placed" }`
/// - `GET /old-step` -> 404 (forces failure / AI heal)
/// - `GET /healed-step` -> sets `healed = true`, 200 `{ "ok": true, "healed": true }`
/// - `GET /after-heal` -> 200 only if `healed == true`, else 409
/// - `GET /poll-ready` -> 200 `{ "ready": false }` on 1st call, `{ "ready": true }` on 2nd+
struct OrderAppServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl OrderAppServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind app server");
        let addr = listener.local_addr().expect("local addr");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let healed = Arc::new(AtomicBool::new(false));
        let poll_hits = Arc::new(AtomicUsize::new(0));

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        Self::handle_conn(stream, &healed, &poll_hits);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            stop,
            handle: Some(handle),
        }
    }

    fn handle_conn(mut stream: TcpStream, healed: &AtomicBool, poll_hits: &AtomicUsize) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut req_line = String::new();
        if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
            return;
        }
        // Drain headers.
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            if line.trim().is_empty() {
                break;
            }
        }
        let target = req_line.split_whitespace().nth(1).unwrap_or("/");
        let (path, query) = target.split_once('?').unwrap_or((target, ""));

        let (status, body) = match path {
            "/search" => (
                "200 OK",
                json!({
                    "item_id": format!("item-{query}"),
                    "query": query,
                    "ok": true
                })
                .to_string(),
            ),
            "/spec" => (
                "200 OK",
                json!({ "spec_token": "ice-less-sugar", "query": query }).to_string(),
            ),
            "/checkout" => (
                "200 OK",
                json!({ "order_status": "placed", "query": query }).to_string(),
            ),
            "/init" => ("200 OK", json!({ "step": "init", "ok": true }).to_string()),
            "/old-step" => (
                "404 Not Found",
                json!({ "error": "endpoint renamed to /healed-step" }).to_string(),
            ),
            "/healed-step" => {
                healed.store(true, Ordering::Relaxed);
                ("200 OK", json!({ "ok": true, "healed": true }).to_string())
            }
            "/after-heal" => {
                if healed.load(Ordering::Relaxed) {
                    ("200 OK", json!({ "confirmed": true }).to_string())
                } else {
                    (
                        "409 Conflict",
                        json!({ "confirmed": false, "error": "not healed yet" }).to_string(),
                    )
                }
            }
            "/poll-ready" => {
                let n = poll_hits.fetch_add(1, Ordering::Relaxed) + 1;
                (
                    "200 OK",
                    json!({ "attempt": n, "ready": n >= 2 }).to_string(),
                )
            }
            _ => ("404 Not Found", json!({ "error": "unknown" }).to_string()),
        };

        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    }
}

impl Drop for OrderAppServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn replay_parameterized_skeleton_at_zero_tokens_with_slice_resume_and_export() {
    const SECRET_ENV: &str = "DA_REPLAY_TEST_API_SECRET";
    const SECRET_VAL: &str = "replay-secret-xyz-999";

    let app = OrderAppServer::start();
    let dir = TempDir::new("skeleton-slice");
    let sessions_dir = dir.path().join("sessions");

    let case_file = dir.write(
        "order-skeleton.yaml",
        &format!(
            r#"name: Parameterized drink order skeleton
vars:
  base: "{base}"
  shop: default_shop
  drink: default_drink
  token: "${{env:{SECRET_ENV}}}"
steps:
  - http.request:
      url: "${{base}}/search?shop=${{shop}}&drink=${{drink}}"
      headers:
        Authorization: "Bearer ${{token}}"
    expect:
      - path: $.status
        equals: 200
    save:
      item_id: $.body.item_id
  - http.request:
      url: "${{base}}/spec?item=${{item_id}}"
    expect:
      - path: $.status
        equals: 200
    save:
      spec_token: $.body.spec_token
  - http.request:
      url: "${{base}}/checkout?item=${{item_id}}&spec=${{spec_token}}"
    expect:
      - path: $.status
        equals: 200
      - path: $.body.order_status
        equals: placed
"#,
            base = app.base_url
        ),
    );

    let start = run_da(
        dir.path(),
        &[
            "session",
            "start",
            "--sessions-dir",
            sessions_dir.to_str().unwrap(),
        ],
        &[(SECRET_ENV, SECRET_VAL)],
    );
    assert_eq!(start.status.code(), Some(0));
    let session_id = parse_json_stdout(&start)["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    // 1. Replay only step 1 at 0 tokens with parameter overrides.
    let first = run_da(
        dir.path(),
        &[
            "session",
            "replay",
            "--sessions-dir",
            sessions_dir.to_str().unwrap(),
            &session_id,
            case_file.to_str().unwrap(),
            "--var",
            "shop=luckin",
            "--var",
            "drink=coconut_latte",
            "--until-step",
            "1",
        ],
        &[(SECRET_ENV, SECRET_VAL)],
    );
    assert_eq!(
        first.status.code(),
        Some(0),
        "first slice replay failed:\n{}\n{}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    let first_json = parse_json_stdout(&first);
    assert_eq!(first_json["ok"], true);
    assert_eq!(first_json["replayed_steps"], 1);
    assert_eq!(first_json["healed_steps"], 0);
    assert_eq!(first_json["next_step_index"], 2);
    assert_eq!(first_json["session_alive"], true);
    assert!(first_json["token_usage"].is_null());

    // Confirm secret never leaked to stdout or session files on disk.
    let first_stdout = String::from_utf8_lossy(&first.stdout);
    assert!(!first_stdout.contains(SECRET_VAL), "{first_stdout}");
    let session_dir = sessions_dir.join(&session_id);
    let state_text = std::fs::read_to_string(session_dir.join("state.json")).unwrap();
    let steps_text = std::fs::read_to_string(session_dir.join("steps.jsonl")).unwrap();
    assert!(!state_text.contains(SECRET_VAL), "{state_text}");
    assert!(!steps_text.contains(SECRET_VAL), "{steps_text}");
    assert!(
        steps_text.contains("\"origin\":\"replayed\""),
        "{steps_text}"
    );

    // 2. Resume steps 2..=3 inside the SAME live session using persisted saved vars.
    let second = run_da(
        dir.path(),
        &[
            "session",
            "replay",
            "--sessions-dir",
            sessions_dir.to_str().unwrap(),
            &session_id,
            case_file.to_str().unwrap(),
            "--var",
            "shop=luckin",
            "--var",
            "drink=coconut_latte",
            "--from-step",
            "2",
        ],
        &[(SECRET_ENV, SECRET_VAL)],
    );
    assert_eq!(
        second.status.code(),
        Some(0),
        "second slice replay failed:\n{}\n{}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    let second_json = parse_json_stdout(&second);
    assert_eq!(second_json["replayed_steps"], 2);
    assert_eq!(second_json["healed_steps"], 0);
    assert!(second_json.get("next_step_index").is_none());

    // 3. Export the replayed session and verify the exported YAML keeps `vars:` and replays via `da run`.
    let exported_path = dir.path().join("exported-order.yaml");
    let exp = run_da(
        dir.path(),
        &[
            "session",
            "export",
            "--sessions-dir",
            sessions_dir.to_str().unwrap(),
            &session_id,
            "-o",
            exported_path.to_str().unwrap(),
        ],
        &[(SECRET_ENV, SECRET_VAL)],
    );
    assert_eq!(
        exp.status.code(),
        Some(0),
        "export failed:\n{}",
        String::from_utf8_lossy(&exp.stdout)
    );
    let exported_yaml = std::fs::read_to_string(&exported_path).unwrap();
    assert!(exported_yaml.contains("vars:\n"), "{exported_yaml}");
    assert!(exported_yaml.contains("shop: luckin"), "{exported_yaml}");
    assert!(
        exported_yaml.contains("drink: coconut_latte"),
        "{exported_yaml}"
    );
    assert!(
        exported_yaml.contains(&format!("${{env:{SECRET_ENV}}}")),
        "{exported_yaml}"
    );
    assert!(!exported_yaml.contains(SECRET_VAL), "{exported_yaml}");

    // Stop the session, then run the exported YAML with overridden `--var` values via `da run`.
    let stop = run_da(
        dir.path(),
        &[
            "session",
            "stop",
            "--sessions-dir",
            sessions_dir.to_str().unwrap(),
            &session_id,
        ],
        &[],
    );
    assert_eq!(stop.status.code(), Some(0));

    let run_exported = run_da(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            "--no-bundle",
            exported_path.to_str().unwrap(),
            "--var",
            "shop=starbucks",
            "--var",
            "drink=americano",
        ],
        &[(SECRET_ENV, SECRET_VAL)],
    );
    assert_eq!(
        run_exported.status.code(),
        Some(0),
        "exported parameterized YAML must run cleanly with new vars:\n{}\n{}",
        String::from_utf8_lossy(&run_exported.stdout),
        String::from_utf8_lossy(&run_exported.stderr)
    );
}

#[test]
fn replay_stops_on_failure_with_resumable_step_supports_retry_and_honors_pause() {
    let app = OrderAppServer::start();
    let dir = TempDir::new("stop-retry-pause");
    let sessions_dir = dir.path().join("sessions");

    let case_file = dir.write(
        "retry-and-fail.yaml",
        &format!(
            r#"name: Retry and stop-on-failure case
vars:
  base: "{base}"
  target_path: "/old-step"
steps:
  - http.request:
      url: "${{base}}/poll-ready"
    retry:
      timeout_ms: 3000
      interval_ms: 50
      until:
        - path: $.body.ready
          equals: true
  - http.request:
      url: "${{base}}${{target_path}}"
    expect:
      - path: $.status
        equals: 200
  - http.request:
      url: "${{base}}/after-heal"
    expect:
      - path: $.status
        equals: 200
"#,
            base = app.base_url
        ),
    );

    let start = run_da(
        dir.path(),
        &[
            "session",
            "start",
            "--sessions-dir",
            sessions_dir.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(start.status.code(), Some(0));
    let session_id = parse_json_stdout(&start)["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Step 1 polls with `retry:` until ready==true; step 2 hits `/old-step` (404) and stops.
    let fail = run_da(
        dir.path(),
        &[
            "session",
            "replay",
            "--sessions-dir",
            sessions_dir.to_str().unwrap(),
            &session_id,
            case_file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(fail.status.code(), Some(1));
    let fail_json = parse_json_stdout(&fail);
    assert_eq!(fail_json["ok"], false);
    assert_eq!(fail_json["replayed_steps"], 1);
    assert_eq!(fail_json["failed_step_index"], 2);
    assert_eq!(fail_json["resumable_from_step"], 2);
    assert_eq!(fail_json["session_alive"], true);

    // Asking for `--on-failure ai-heal` without any configured model/hook fails fast.
    let no_model = run_da(
        dir.path(),
        &[
            "session",
            "replay",
            "--sessions-dir",
            sessions_dir.to_str().unwrap(),
            &session_id,
            case_file.to_str().unwrap(),
            "--from-step",
            "2",
            "--on-failure",
            "ai-heal",
        ],
        &[],
    );
    assert_ne!(no_model.status.code(), Some(0));

    // Human takeover pause must block replay until resumed.
    let pause = run_da(
        dir.path(),
        &[
            "session",
            "pause",
            "--sessions-dir",
            sessions_dir.to_str().unwrap(),
            &session_id,
            "--reason",
            "manual review",
        ],
        &[],
    );
    assert_eq!(pause.status.code(), Some(0));

    let blocked = run_da(
        dir.path(),
        &[
            "session",
            "replay",
            "--sessions-dir",
            sessions_dir.to_str().unwrap(),
            &session_id,
            case_file.to_str().unwrap(),
            "--from-step",
            "2",
            "--var",
            "target_path=/healed-step",
        ],
        &[],
    );
    assert_eq!(blocked.status.code(), Some(1));
    assert_eq!(parse_json_stdout(&blocked)["paused_for_human"], true);

    let resume = run_da(
        dir.path(),
        &[
            "session",
            "resume",
            "--sessions-dir",
            sessions_dir.to_str().unwrap(),
            &session_id,
        ],
        &[],
    );
    assert_eq!(resume.status.code(), Some(0));

    // Resume from step 2 with fixed variable and finish steps 2..=3 cleanly!
    let resumed = run_da(
        dir.path(),
        &[
            "session",
            "replay",
            "--sessions-dir",
            sessions_dir.to_str().unwrap(),
            &session_id,
            case_file.to_str().unwrap(),
            "--from-step",
            "2",
            "--var",
            "target_path=/healed-step",
        ],
        &[],
    );
    assert_eq!(
        resumed.status.code(),
        Some(0),
        "resumed replay failed:\n{}",
        String::from_utf8_lossy(&resumed.stdout)
    );
    let resumed_json = parse_json_stdout(&resumed);
    assert_eq!(resumed_json["replayed_steps"], 2);

    let _ = run_da(
        dir.path(),
        &[
            "session",
            "stop",
            "--sessions-dir",
            sessions_dir.to_str().unwrap(),
            &session_id,
        ],
        &[],
    );
}

#[cfg(feature = "ai")]
mod ai_heal_tests {
    use super::*;

    struct MockOpenAiServer {
        endpoint: String,
        requests: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockOpenAiServer {
        fn start(replies: Vec<Value>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock openai");
            let addr = listener.local_addr().expect("addr");
            listener.set_nonblocking(true).expect("nonblocking");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let requests = Arc::new(Mutex::new(Vec::new()));
            let reqs_bg = Arc::clone(&requests);
            let queue = Arc::new(Mutex::new(VecDeque::from(replies)));

            let handle = thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => Self::serve(stream, &reqs_bg, &queue),
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                endpoint: format!("http://{addr}/v1"),
                requests,
                stop,
                handle: Some(handle),
            }
        }

        fn serve(
            mut stream: TcpStream,
            requests: &Mutex<Vec<String>>,
            queue: &Mutex<VecDeque<Value>>,
        ) {
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                return;
            }
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body_buf = vec![0u8; content_len];
            if content_len > 0 {
                let _ = reader.read_exact(&mut body_buf);
            }
            requests
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&body_buf).into_owned());

            let reply = queue
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| json!({"status":"failed","summary":"empty queue","reason":"empty","action":null}));
            let content = serde_json::to_string(&reply).unwrap();
            let body = json!({
                "id": "chatcmpl-heal-1",
                "object": "chat.completion",
                "created": 1700000000,
                "model": "hy4",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": content },
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 120,
                    "completion_tokens": 35,
                    "total_tokens": 155
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    }

    impl Drop for MockOpenAiServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn replay_ai_heal_recovers_failed_step_continues_zero_token_tail_and_exports_fixed_yaml() {
        let app = OrderAppServer::start();
        let dir = TempDir::new("ai-heal-end-to-end");
        let sessions_dir = dir.path().join("sessions");

        let case_file = dir.write(
            "drifted.yaml",
            &format!(
                r#"name: Drifted workflow healed by AI
vars:
  base: "{base}"
steps:
  - http.request:
      url: "${{base}}/init"
    expect:
      - path: $.status
        equals: 200
  - http.request:
      url: "${{base}}/old-step"
    expect:
      - path: $.status
        equals: 200
  - http.request:
      url: "${{base}}/after-heal"
    expect:
      - path: $.status
        equals: 200
      - path: $.body.confirmed
        equals: true
"#,
                base = app.base_url
            ),
        );

        let mock = MockOpenAiServer::start(vec![
            json!({
                "status": "continue",
                "summary": "Call the renamed /healed-step endpoint",
                "action": {
                    "kind": "step",
                    "use": "http.request",
                    "with": { "url": format!("{}/healed-step", app.base_url) }
                },
                "confidence": 0.96
            }),
            json!({
                "status": "done",
                "summary": "Healed step 2 using /healed-step",
                "reason": "/healed-step returned 200",
                "action": null,
                "confidence": 0.99
            }),
        ]);

        let start = run_da(
            dir.path(),
            &[
                "session",
                "start",
                "--sessions-dir",
                sessions_dir.to_str().unwrap(),
                "--model",
                "openai::hy4",
                "--model-adapter",
                "omlx",
                "--model-endpoint",
                &mock.endpoint,
            ],
            &[],
        );
        assert_eq!(start.status.code(), Some(0));
        let session_id = parse_json_stdout(&start)["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        let replay = run_da(
            dir.path(),
            &[
                "session",
                "replay",
                "--sessions-dir",
                sessions_dir.to_str().unwrap(),
                &session_id,
                case_file.to_str().unwrap(),
                "--on-failure",
                "ai-heal",
                "--heal-max-steps",
                "3",
            ],
            &[],
        );
        assert_eq!(
            replay.status.code(),
            Some(0),
            "ai-heal replay must recover and finish step 3:\n{}\n{}",
            String::from_utf8_lossy(&replay.stdout),
            String::from_utf8_lossy(&replay.stderr)
        );
        let replay_json = parse_json_stdout(&replay);
        assert_eq!(replay_json["ok"], true);
        assert_eq!(replay_json["replayed_steps"], 2);
        assert_eq!(replay_json["healed_steps"], 1);
        assert_eq!(replay_json["heals"][0]["case_step"], 2);
        assert_eq!(replay_json["heals"][0]["ok"], true);
        assert_eq!(replay_json["token_usage"]["total_tokens"], 310);

        // Verify only step 2 invoked the model (2 calls total: execute + done),
        // while steps 1 and 3 ran at 0 tokens.
        assert_eq!(mock.requests.lock().unwrap().len(), 2);

        // Verify `steps.jsonl` records both `"replayed"` and `"healed"` origins.
        let steps_log =
            std::fs::read_to_string(sessions_dir.join(&session_id).join("steps.jsonl")).unwrap();
        assert!(steps_log.contains("\"origin\":\"replayed\""), "{steps_log}");
        assert!(steps_log.contains("\"origin\":\"healed\""), "{steps_log}");

        // Export healed session to a clean deterministic YAML case.
        let healed_yaml_path = dir.path().join("healed-workflow.yaml");
        let exp = run_da(
            dir.path(),
            &[
                "session",
                "export",
                "--sessions-dir",
                sessions_dir.to_str().unwrap(),
                &session_id,
                "-o",
                healed_yaml_path.to_str().unwrap(),
            ],
            &[],
        );
        assert_eq!(exp.status.code(), Some(0));
        let healed_yaml = std::fs::read_to_string(&healed_yaml_path).unwrap();
        assert!(healed_yaml.contains("/init"), "{healed_yaml}");
        assert!(healed_yaml.contains("/healed-step"), "{healed_yaml}");
        assert!(healed_yaml.contains("/after-heal"), "{healed_yaml}");
        assert!(
            !healed_yaml.contains("/old-step"),
            "failed drifted step must be omitted in favor of healed step:\n{healed_yaml}"
        );

        let _ = run_da(
            dir.path(),
            &[
                "session",
                "stop",
                "--sessions-dir",
                sessions_dir.to_str().unwrap(),
                &session_id,
            ],
            &[],
        );

        // Shut down the mock model server completely and prove the exported YAML replays at 0 tokens!
        drop(mock);
        let offline_run = run_da(
            dir.path(),
            &[
                "--output",
                "json",
                "run",
                "--no-bundle",
                healed_yaml_path.to_str().unwrap(),
            ],
            &[],
        );
        assert_eq!(
            offline_run.status.code(),
            Some(0),
            "exported healed YAML must run offline at 0 tokens:\n{}\n{}",
            String::from_utf8_lossy(&offline_run.stdout),
            String::from_utf8_lossy(&offline_run.stderr)
        );
    }
}

#[cfg(feature = "mcp")]
#[test]
fn mcp_replay_tool_executes_parameterized_case_and_keeps_session_alive() {
    let app = OrderAppServer::start();
    let dir = TempDir::new("mcp-replay");
    let case_file = dir.write(
        "mcp-case.yaml",
        &format!(
            r#"name: MCP replay case
vars:
  base: "{base}"
  shop: default
steps:
  - http.request:
      url: "${{base}}/search?shop=${{shop}}&drink=tea"
    expect:
      - path: $.status
        equals: 200
    save:
      item_id: $.body.item_id
  - http.request:
      url: "${{base}}/spec?item=${{item_id}}"
    expect:
      - path: $.status
        equals: 200
"#,
            base = app.base_url
        ),
    );

    let mut child = Command::new(da())
        .arg("mcp")
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn da mcp");
    let mut stdin = child.stdin.take().expect("mcp stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("mcp stdout"));

    fn send_mcp(
        stdin: &mut std::process::ChildStdin,
        stdout: &mut BufReader<std::process::ChildStdout>,
        msg: Value,
    ) -> Value {
        let line = serde_json::to_string(&msg).unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
        let mut resp = String::new();
        stdout.read_line(&mut resp).unwrap();
        serde_json::from_str(resp.trim()).expect("valid JSON-RPC response")
    }

    let _init = send_mcp(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0.1"}
            }
        }),
    );
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    )
    .unwrap();
    stdin.flush().unwrap();

    let started = send_mcp(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "session_start", "arguments": {} }
        }),
    );
    let session_id = started["result"]["structuredContent"]["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();

    let replayed = send_mcp(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "replay",
                "arguments": {
                    "session_id": session_id,
                    "case": case_file.to_str().unwrap(),
                    "vars": { "shop": "heytea" },
                    "until_step": 1
                }
            }
        }),
    );
    assert_eq!(replayed["result"]["isError"], false, "{replayed}");
    let content = &replayed["result"]["structuredContent"];
    assert_eq!(content["ok"], true, "{content}");
    assert_eq!(content["replayed_steps"], 1, "{content}");
    assert_eq!(content["next_step_index"], 2, "{content}");
    assert_eq!(content["session_alive"], true, "{content}");

    let _stopped = send_mcp(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "session_stop", "arguments": { "session_id": session_id } }
        }),
    );
    drop(stdin);
    let _ = child.wait();
}

#![cfg(feature = "live-preview")]

//! End-to-end tests for the loopback-only `da session daemon`: bearer/Host/Origin
//! refusal, session persistence across independent CLI/HTTP invocations, clean
//! shutdown teardown, and privacy-mode gating across resume.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use crate::support::TempDir;
use serde_json::{Value, json};

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

fn raw_http(addr: SocketAddr, request: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .expect("connect to loopback daemon");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    stream.write_all(request.as_bytes()).expect("write request");
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    let status = response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default();
    (status, body)
}

struct Daemon {
    child: Child,
    addr: SocketAddr,
    token: String,
    announcement: Value,
}

impl Daemon {
    fn start(dir: &Path) -> Self {
        let mut child = Command::new(da())
            .current_dir(dir)
            .args(["session", "daemon", "--port", "0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn da session daemon");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .expect("read daemon announcement line");
        let announcement: Value = serde_json::from_str(line.trim())
            .unwrap_or_else(|error| panic!("invalid daemon announcement ({error}): {line:?}"));
        let addr: SocketAddr = announcement["bind"]
            .as_str()
            .expect("announcement bind")
            .parse()
            .expect("bind socket address");
        let token = announcement["token"]
            .as_str()
            .expect("announcement token")
            .to_string();
        Self {
            child,
            addr,
            token,
            announcement,
        }
    }

    fn url(&self) -> String {
        format!("http://{}#token={}", self.addr, self.token)
    }

    fn request(&self, method: &str, path: &str, body: &str) -> (u16, Value) {
        let (status, raw) = raw_http(
            self.addr,
            &format!(
                "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                self.addr,
                self.token,
                body.len()
            ),
        );
        let parsed = serde_json::from_str(&raw)
            .unwrap_or_else(|error| panic!("invalid JSON from {method} {path} ({error}): {raw}"));
        (status, parsed)
    }

    fn shutdown(mut self) -> std::process::ExitStatus {
        let (status, body) = self.request("POST", "/shutdown", "");
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["shutting_down"], json!(true), "{body}");
        drop(self.child.stdin.take());
        self.child.wait().expect("wait for daemon exit")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Never leave a daemon process behind when an assertion fails early:
        // closing stdin requests the clean shutdown path.
        let _ = self.child.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_da_in(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(da());
    command.current_dir(dir).args(args);
    for (name, value) in envs {
        command.env(name, value);
    }
    command.output().expect("run da")
}

fn json_stdout(output: &Output) -> Value {
    let text = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(text.trim()).unwrap_or_else(|error| {
        panic!(
            "invalid JSON stdout ({error}): {text}\nstderr={}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

#[test]
fn daemon_enforces_loopback_host_origin_and_bearer_token() {
    let dir = TempDir::new("daemon-auth");
    let daemon = Daemon::start(dir.path());
    assert_eq!(daemon.announcement["ok"], json!(true));
    assert_eq!(daemon.announcement["daemon"], json!(true));
    assert!(
        daemon.addr.ip().is_loopback(),
        "must bind loopback: {daemon:?}",
        daemon = daemon.addr
    );

    // 1. Missing and wrong bearer tokens are rejected with 401.
    let (no_auth, _) = raw_http(
        daemon.addr,
        &format!(
            "GET /status HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            daemon.addr
        ),
    );
    assert_eq!(no_auth, 401);
    let (bad_auth, _) = raw_http(
        daemon.addr,
        &format!(
            "GET /status HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer wrong-token\r\nConnection: close\r\n\r\n",
            daemon.addr
        ),
    );
    assert_eq!(bad_auth, 401);
    let (post_no_auth, _) = raw_http(
        daemon.addr,
        &format!(
            "POST /start HTTP/1.1\r\nHost: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            daemon.addr
        ),
    );
    assert_eq!(post_no_auth, 401);

    // 2. Non-loopback Origin is refused with 403 even with a valid token (CSWSH defense).
    let (bad_origin, _) = raw_http(
        daemon.addr,
        &format!(
            "GET /status HTTP/1.1\r\nHost: {}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            daemon.addr, daemon.token
        ),
    );
    assert_eq!(bad_origin, 403);

    // 3. Non-loopback Host is refused with 403 even with a valid token (DNS rebinding defense).
    let (bad_host, _) = raw_http(
        daemon.addr,
        &format!(
            "GET /status HTTP/1.1\r\nHost: evil.example\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            daemon.token
        ),
    );
    assert_eq!(bad_host, 403);

    // 4. A valid loopback request with the bearer token succeeds.
    let (ok, body) = daemon.request("GET", "/status", "");
    assert_eq!(ok, 200, "{body}");
    assert_eq!(body["daemon"], json!(true), "{body}");
    assert_eq!(body["active_sessions"], json!([]), "{body}");

    // 5. Dropping stdin shuts the daemon down cleanly with exit 0.
    let mut child = daemon;
    drop(child.child.stdin.take());
    let status = child.child.wait().expect("wait for daemon exit");
    assert!(
        status.success(),
        "daemon must exit 0 on stdin EOF: {status:?}"
    );
}

#[cfg(feature = "http")]
mod http_tests {
    use super::*;
    use crate::support;

    #[test]
    fn daemon_keeps_sessions_across_independent_cli_and_http_calls_and_tears_down_on_shutdown() {
        let server = support::TestServer::start();
        let dir = TempDir::new("daemon-persist");
        let sessions_dir = dir.path().join(".da").join("sessions");
        let daemon = Daemon::start(dir.path());

        // 1. Start a session over HTTP; the daemon owns it across separate processes.
        let (status, started) = daemon.request("POST", "/start", r#"{"idle_timeout_ms":60000}"#);
        assert_eq!(status, 200, "{started}");
        let id = started["session_id"]
            .as_str()
            .expect("session_id")
            .to_string();

        // 2. An independent CLI invocation sees the session through `--daemon <url>`.
        let list = run_da_in(
            dir.path(),
            &[
                "--output",
                "json",
                "session",
                "--daemon",
                &daemon.url(),
                "list",
            ],
            &[],
        );
        assert_eq!(list.status.code(), Some(0), "{list:?}");
        let listed = json_stdout(&list);
        assert!(
            listed["sessions"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["id"] == json!(id))),
            "daemon session must be listed: {listed}"
        );

        // 3. Execute a step through the independent CLI process via the daemon.
        let step = run_da_in(
            dir.path(),
            &[
                "--output",
                "json",
                "session",
                "--daemon",
                &daemon.url(),
                "step",
                &id,
                "http.request",
                "--arg",
                &format!("url={}", server.url("/health")),
                "--save",
                "health=$.status",
            ],
            &[],
        );
        assert_eq!(
            step.status.code(),
            Some(0),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&step.stdout),
            String::from_utf8_lossy(&step.stderr)
        );
        let stepped = json_stdout(&step);
        assert_eq!(stepped["ok"], json!(true), "{stepped}");
        assert_eq!(stepped["step"]["status"], json!("passed"), "{stepped}");
        assert_eq!(stepped["step"]["result"]["status"], json!(200), "{stepped}");

        // 4. A second independent CLI process selected by `DA_SESSION_DAEMON` runs another step
        //    against the same persisted session (state survives across invocations).
        let env_step = run_da_in(
            dir.path(),
            &[
                "--output",
                "json",
                "session",
                "step",
                &id,
                "http.request",
                "--arg",
                &format!("url={}", server.url("/text")),
            ],
            &[("DA_SESSION_DAEMON", &daemon.url())],
        );
        assert_eq!(env_step.status.code(), Some(0), "{env_step:?}");
        assert_eq!(
            json_stdout(&env_step)["step"]["result"]["body"],
            json!("hello world")
        );

        // 5. Export over HTTP sees both daemon-executed steps.
        let (export_status, exported) =
            daemon.request("POST", "/export", &json!({ "id": id }).to_string());
        assert_eq!(export_status, 200, "{exported}");
        assert_eq!(exported["exported_steps"], json!(2), "{exported}");

        // 6. Clean shutdown stops every owned session and removes its session directory.
        let status = daemon.shutdown();
        assert!(
            status.success(),
            "daemon must exit 0 after shutdown: {status:?}"
        );
        assert!(
            !sessions_dir.join(&id).exists(),
            "shutdown must stop and remove daemon-owned session `{id}`"
        );
    }

    #[test]
    fn daemon_privacy_mode_suppresses_step_log_and_blocks_replay_until_resumed() {
        let server = support::TestServer::start();
        let dir = TempDir::new("daemon-privacy");
        let sessions_dir = dir.path().join(".da").join("sessions");
        let daemon = Daemon::start(dir.path());

        let (status, started) = daemon.request("POST", "/start", r#"{"idle_timeout_ms":60000}"#);
        assert_eq!(status, 200, "{started}");
        let id = started["session_id"]
            .as_str()
            .expect("session_id")
            .to_string();
        let session_dir = sessions_dir.join(&id);

        // Record one normal step so steps.jsonl exists before privacy is enabled.
        let (status, stepped) = daemon.request(
            "POST",
            "/step",
            &json!({ "id": id, "action": "http.request", "args": { "url": server.url("/health") } })
                .to_string(),
        );
        assert_eq!(status, 200, "{stepped}");
        let steps_path = session_dir.join("steps.jsonl");
        let steps_before = std::fs::read_to_string(&steps_path).expect("read steps.jsonl");

        // 1. Enable privacy mode over HTTP.
        let (status, privacy) = daemon.request(
            "POST",
            "/privacy",
            &json!({ "id": id, "enabled": true }).to_string(),
        );
        assert_eq!(status, 200, "{privacy}");
        assert_eq!(privacy["privacy_mode"], json!(true), "{privacy}");

        // 2. Agent steps through the CLI are refused with `privacy_mode` and write nothing.
        let blocked_step = run_da_in(
            dir.path(),
            &[
                "--output",
                "json",
                "session",
                "--daemon",
                &daemon.url(),
                "step",
                &id,
                "http.request",
                "--arg",
                &format!("url={}", server.url("/text")),
            ],
            &[],
        );
        assert_eq!(blocked_step.status.code(), Some(1), "{blocked_step:?}");
        assert_eq!(
            json_stdout(&blocked_step)["error"]["kind"],
            json!("privacy_mode"),
            "{}",
            String::from_utf8_lossy(&blocked_step.stdout)
        );
        assert_eq!(
            std::fs::read_to_string(&steps_path).expect("read steps.jsonl"),
            steps_before,
            "privacy mode must not append to steps.jsonl"
        );

        // 3. Standalone replay against the same session directory is refused as well.
        let case_file = dir.path().join("privacy-case.yaml");
        std::fs::write(
            &case_file,
            format!(
                "name: Privacy replay\nsteps:\n  - http.request:\n      url: \"{}\"\n    expect:\n      - path: $.status\n        equals: 200\n",
                server.url("/health")
            ),
        )
        .expect("write case file");
        let sessions_arg = sessions_dir.to_string_lossy().into_owned();
        let blocked_replay = run_da_in(
            dir.path(),
            &[
                "--output",
                "json",
                "session",
                "replay",
                "--sessions-dir",
                &sessions_arg,
                &id,
                case_file.to_str().expect("case path"),
            ],
            &[],
        );
        assert_eq!(blocked_replay.status.code(), Some(1), "{blocked_replay:?}");
        let replay_payload = json_stdout(&blocked_replay);
        assert_eq!(
            replay_payload["error"]["kind"],
            json!("privacy_mode"),
            "{replay_payload}"
        );
        assert_eq!(
            replay_payload["privacy_mode"],
            json!(true),
            "{replay_payload}"
        );
        assert_eq!(
            std::fs::read_to_string(&steps_path).expect("read steps.jsonl"),
            steps_before,
            "privacy mode must suppress replay step logging"
        );

        // 4. Resume clears privacy mode; replay then succeeds and records its step.
        let (status, resumed) = daemon.request("POST", "/resume", &json!({ "id": id }).to_string());
        assert_eq!(status, 200, "{resumed}");
        assert_eq!(resumed["privacy_mode"], json!(false), "{resumed}");
        let replayed = run_da_in(
            dir.path(),
            &[
                "--output",
                "json",
                "session",
                "replay",
                "--sessions-dir",
                &sessions_arg,
                &id,
                case_file.to_str().expect("case path"),
            ],
            &[],
        );
        assert_eq!(
            replayed.status.code(),
            Some(0),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&replayed.stdout),
            String::from_utf8_lossy(&replayed.stderr)
        );
        let steps_after = std::fs::read_to_string(&steps_path).expect("read steps.jsonl");
        assert!(
            steps_after.len() > steps_before.len() && steps_after.contains("/health"),
            "replay after resume must record its step: {steps_after}"
        );

        let status = daemon.shutdown();
        assert!(
            status.success(),
            "daemon must exit 0 after shutdown: {status:?}"
        );
    }

    #[cfg(feature = "browser")]
    #[test]
    fn daemon_owns_a_browser_that_survives_independent_cli_steps_until_shutdown() {
        let server = support::TestServer::start();
        let dir = TempDir::new("daemon-browser");
        let sessions_dir = dir.path().join(".da").join("sessions");
        let daemon = Daemon::start(dir.path());

        let (status, started) = daemon.request("POST", "/start", r#"{"idle_timeout_ms":60000}"#);
        assert_eq!(status, 200, "{started}");
        let id = started["session_id"]
            .as_str()
            .expect("session_id")
            .to_string();

        // Each `da` CLI process is independent; the daemon owns the Chrome it launched.
        let open = support::da_dedicated_command(da())
            .current_dir(dir.path())
            .args([
                "--output",
                "json",
                "session",
                "--daemon",
                &daemon.url(),
                "step",
                &id,
                "browser.open",
                "--arg",
                &format!("url={}", server.url("/browser/form?case=daemon")),
            ])
            .output()
            .expect("run browser.open via daemon");
        if open.status.code() != Some(0) {
            let stdout = String::from_utf8_lossy(&open.stdout);
            let stderr = String::from_utf8_lossy(&open.stderr);
            let _ = daemon.shutdown();
            if stdout.contains("could not find Chrome") || stderr.contains("could not find Chrome")
            {
                return;
            }
            panic!("browser.open via daemon failed: stdout={stdout}\nstderr={stderr}");
        }
        let opened = json_stdout(&open);
        assert_eq!(opened["step"]["status"], json!("passed"), "{opened}");

        // A different CLI process reads the live page the daemon's browser still holds.
        let read = run_da_in(
            dir.path(),
            &[
                "--output",
                "json",
                "session",
                "--daemon",
                &daemon.url(),
                "step",
                &id,
                "browser.read",
                "--arg",
                "css=#case",
            ],
            &[],
        );
        assert_eq!(
            read.status.code(),
            Some(0),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&read.stdout),
            String::from_utf8_lossy(&read.stderr)
        );
        let read_payload = json_stdout(&read);
        assert_eq!(
            read_payload["step"]["result"]["text"],
            json!("daemon"),
            "browser must survive between independent CLI invocations: {read_payload}"
        );

        let status = daemon.shutdown();
        assert!(
            status.success(),
            "daemon must exit 0 after shutting down its owned browser: {status:?}"
        );
        assert!(
            !sessions_dir.join(&id).exists(),
            "shutdown must stop and remove the browser-owning session"
        );
    }
}

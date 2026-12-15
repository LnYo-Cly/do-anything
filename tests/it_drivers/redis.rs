//! End-to-end tests for the opt-in `redis.command` step.
//!
//! Offline tests run against a tiny local RESP2 mock server over loopback so
//! every platform verifies real wire execution without external infrastructure.
//! Live Redis tests read `DA_TEST_REDIS_URL` and print why they skip when unset.

#![cfg(feature = "redis")]
#![allow(dead_code, unused_imports)]

use crate::support;

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::support::TempDir;
use serde_json::Value;

fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

fn run_da_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(da())
        .current_dir(dir)
        .args(args)
        .output()
        .expect("failed to run the da binary")
}

fn run_da_with_env(dir: &Path, args: &[&str], environment: &[(&str, &str)]) -> Output {
    let mut command = Command::new(da());
    command.current_dir(dir).args(args);
    for (name, value) in environment {
        command.env(name, value);
    }
    command.output().expect("failed to run the da binary")
}

fn exit_code(output: &Output) -> Option<i32> {
    output.status.code()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("test paths must be valid UTF-8")
}

fn messages(output: &Output) -> String {
    format!("{}{}", stdout(output), stderr(output))
}

fn run_case(dir: &TempDir, case: &str) -> Output {
    let path = dir.write("case.yaml", case);
    run_da_in(
        dir.path(),
        &["--output", "json", "run", path_str(&path), "--no-bundle"],
    )
}

/// Reads one RESP2 array command from a client stream.
fn read_resp_command(reader: &mut BufReader<TcpStream>) -> io::Result<Option<Vec<String>>> {
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Ok(None);
    }
    let header = line.trim_end_matches(['\r', '\n']);
    let Some(count_str) = header.strip_prefix('*') else {
        return Ok(None);
    };
    let count: usize = count_str
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad RESP array length"))?;
    let mut parts = Vec::with_capacity(count);
    for _ in 0..count {
        let mut len_line = String::new();
        reader.read_line(&mut len_line)?;
        let len_str = len_line
            .trim_end_matches(['\r', '\n'])
            .strip_prefix('$')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad RESP bulk length"))?;
        let byte_len: usize = len_str
            .parse()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad bulk length number"))?;
        let mut buf = vec![0u8; byte_len + 2];
        reader.read_exact(&mut buf)?;
        parts.push(String::from_utf8_lossy(&buf[..byte_len]).into_owned());
    }
    Ok(Some(parts))
}

/// Tiny local RESP2 server for deterministic offline tests across all OSes.
struct MockRespServer {
    port: u16,
    connections: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockRespServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&[String]) -> Vec<u8> + Send + Sync + 'static,
    {
        let listener =
            TcpListener::bind("127.0.0.1:0").expect("mock RESP server must bind loopback");
        let port = listener
            .local_addr()
            .expect("mock RESP server must have local addr")
            .port();
        listener
            .set_nonblocking(true)
            .expect("nonblocking accept must work");
        let connections = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let connections_bg = Arc::clone(&connections);
        let stop_bg = Arc::clone(&stop);
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        connections_bg.fetch_add(1, Ordering::SeqCst);
                        let handler = Arc::clone(&handler);
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let Ok(mut writer) = stream.try_clone() else {
                                return;
                            };
                            let mut reader = BufReader::new(stream);
                            while let Ok(Some(cmd)) = read_resp_command(&mut reader) {
                                let name = cmd
                                    .first()
                                    .map(|s| s.to_ascii_uppercase())
                                    .unwrap_or_default();
                                let reply = match name.as_str() {
                                    "CLIENT" | "SELECT" => b"+OK\r\n".to_vec(),
                                    "HELLO" => b"-ERR unknown command\r\n".to_vec(),
                                    _ => handler(&cmd),
                                };
                                if writer.write_all(&reply).is_err() || writer.flush().is_err() {
                                    break;
                                }
                            }
                        });
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            connections,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("redis://127.0.0.1:{}/0", self.port)
    }

    fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

impl Drop for MockRespServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn reads_strings_nil_integers_maps_lists_and_binary_from_resp_server() {
    let server = MockRespServer::start(|cmd| match cmd[0].to_ascii_uppercase().as_str() {
        "PING" => b"+PONG\r\n".to_vec(),
        "GET" => match cmd.get(1).map(String::as_str) {
            Some("order:42") => b"$4\r\npaid\r\n".to_vec(),
            Some("order:missing") => b"$-1\r\n".to_vec(),
            Some("order:bin") => {
                let mut resp = b"$2\r\n".to_vec();
                resp.extend_from_slice(&[0x00, 0xff]);
                resp.extend_from_slice(b"\r\n");
                resp
            }
            _ => b"$-1\r\n".to_vec(),
        },
        "TTL" => b":3599\r\n".to_vec(),
        "HGETALL" => b"*4\r\n$6\r\nstatus\r\n$4\r\npaid\r\n$8\r\nattempts\r\n$1\r\n2\r\n".to_vec(),
        "LRANGE" => b"*2\r\n$5\r\njob-1\r\n$5\r\njob-2\r\n".to_vec(),
        _ => b"-ERR unexpected command\r\n".to_vec(),
    });

    let dir = TempDir::new("redis-mock-types");
    let url = server.url();
    let case = format!(
        r#"
name: Reads Redis state with structured matchers
steps:
  - redis.command:
      url: '{url}'
      command: ping
    expect:
      - path: $.command
        equals: PING
      - path: $.type
        equals: string
      - path: $.value
        equals: PONG
  - redis.command:
      url: '{url}'
      command: GET
      args: [order:42]
    expect:
      - path: $.type
        equals: string
      - path: $.value
        equals: paid
  - redis.command:
      url: '{url}'
      command: GET
      args: [order:missing]
    expect:
      - path: $.type
        equals: nil
      - path: $.value
        equals: null
  - redis.command:
      url: '{url}'
      command: GET
      args: [order:bin]
    expect:
      - path: $.type
        equals: bytes
      - path: $.value
        equals: "00ff"
  - redis.command:
      url: '{url}'
      command: TTL
      args: [order:42]
    expect:
      - path: $.type
        equals: integer
      - path: $.value
        gt: 0
  - redis.command:
      url: '{url}'
      command: HGETALL
      args: [order:meta:42]
    expect:
      - path: $.type
        equals: map
      - path: $.value
        matches:
          status: paid
  - redis.command:
      url: '{url}'
      command: LRANGE
      args: [queue:emails, 0, -1]
    expect:
      - path: $.type
        equals: array
      - path: $.value
        length: 2
      - path: $.value
        contains: job-2
"#
    );

    let output = run_case(&dir, &case);
    assert_eq!(
        exit_code(&output),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
}

#[test]
fn retry_polls_redis_command_until_state_converges() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_bg = Arc::clone(&attempts);
    let server = MockRespServer::start(move |cmd| {
        if cmd[0].eq_ignore_ascii_case("GET") {
            let n = attempts_bg.fetch_add(1, Ordering::SeqCst) + 1;
            if n >= 3 {
                return b"$5\r\nready\r\n".to_vec();
            }
            return b"$-1\r\n".to_vec();
        }
        b"-ERR unexpected\r\n".to_vec()
    });

    let dir = TempDir::new("redis-retry");
    let url = server.url();
    let case = format!(
        r#"
name: Polls Redis until cache warms
steps:
  - redis.command:
      url: '{url}'
      command: GET
      args: [job:status]
    retry:
      timeout_ms: 5000
      interval_ms: 50
      until:
        - path: $.value
          equals: ready
    expect:
      - path: $.type
        equals: string
"#
    );

    let output = run_case(&dir, &case);
    assert_eq!(
        exit_code(&output),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        attempts.load(Ordering::SeqCst) >= 3,
        "expected at least 3 polling attempts"
    );
}

#[test]
fn refuses_write_and_admin_commands_before_connecting() {
    let server = MockRespServer::start(|_| b"+OK\r\n".to_vec());
    let dir = TempDir::new("redis-forbid-writes");
    let url = server.url();

    for cmd in [
        "SET", "DEL", "FLUSHDB", "FLUSHALL", "EVAL", "CONFIG", "SHUTDOWN", "KEYS", "BLPOP", "INCR",
        "EXPIRE", "HSET", "LPUSH", "SADD", "ZADD", "PUBLISH",
    ] {
        let case = format!(
            "name: Forbidden {cmd}\nsteps:\n  - redis.command:\n      url: '{url}'\n      command: {cmd}\n      args: [k, v]\n"
        );
        let output = run_case(&dir, &case);
        assert_eq!(
            exit_code(&output),
            Some(3),
            "`{cmd}` must fail validation with exit 3, stdout: {}",
            stdout(&output)
        );
        assert!(
            messages(&output).contains("read-only"),
            "`{cmd}` error must cite read-only policy: {}",
            messages(&output)
        );
    }

    assert_eq!(
        server.connection_count(),
        0,
        "forbidden commands must be rejected statically without opening a socket"
    );
}

#[test]
fn unreachable_redis_server_is_environment_error_without_leaking_password() {
    let dir = TempDir::new("redis-unreachable");
    let port = support::closed_port();
    let case = format!(
        r#"
name: Unreachable Redis
steps:
  - redis.command:
      url: "redis://default:s3cr3t-redis-pass@127.0.0.1:{port}/0"
      command: PING
      timeout_ms: 5000
"#
    );

    let output = run_case(&dir, &case);
    assert_eq!(exit_code(&output), Some(4), "stderr: {}", stderr(&output));
    let parsed: Value =
        serde_json::from_slice(&output.stdout).expect("stdout must contain the JSON report");
    let err_msg = parsed["cases"][0]["steps"][0]["error"]["message"]
        .as_str()
        .expect("step error message must be present");
    assert!(
        err_msg.contains("connect"),
        "expected connect error, got: {err_msg}"
    );
    assert!(
        !err_msg.contains("s3cr3t-redis-pass"),
        "error message leaked password: {err_msg}"
    );
}

#[test]
fn silent_redis_server_triggers_timeout_exit_five() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("silent listener must bind");
    let port = listener.local_addr().expect("local addr").port();
    let hold = thread::spawn(move || {
        if let Ok((_stream, _)) = listener.accept() {
            thread::sleep(Duration::from_secs(3));
        }
    });

    let dir = TempDir::new("redis-timeout");
    let case = format!(
        r#"
name: Silent Redis times out
steps:
  - redis.command:
      url: "redis://127.0.0.1:{port}/0"
      command: PING
      timeout_ms: 300
"#
    );

    let output = run_case(&dir, &case);
    let _ = hold.join();

    assert_eq!(
        exit_code(&output),
        Some(5),
        "silent server must exit 5 (timeout), stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
}

#[test]
fn redis_url_from_env_is_redacted_everywhere() {
    const SECRET: &str = "s3cr3t-DA-REDIS-9876";
    const ENV_NAME: &str = "DA_TEST_REDIS_SECRET_URL";

    let dir = TempDir::new("redis-secret");
    let port = support::closed_port();
    let bundle = dir.path().join("bundles");
    let case = r#"
name: Redacts Redis env URL
steps:
  - redis.command:
      url: ${env:DA_TEST_REDIS_SECRET_URL}
      command: PING
      timeout_ms: 5000
"#;
    let path = dir.write("case.yaml", case);
    let output = run_da_with_env(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            path_str(&path),
            "--bundle-dir",
            path_str(&bundle),
        ],
        &[(
            ENV_NAME,
            &format!("redis://default:{SECRET}@127.0.0.1:{port}/0"),
        )],
    );

    assert_eq!(exit_code(&output), Some(4), "stderr: {}", stderr(&output));
    assert!(!stdout(&output).contains(SECRET));
    assert!(!stderr(&output).contains(SECRET));
    assert!(stdout(&output).contains("***"));
}

// ---------------------------------------------------------------------------
// Real Redis 7 integration tests. Controlled by `DA_TEST_REDIS_URL`; without
// it these tests skip and print why.
// ---------------------------------------------------------------------------

fn redis_url() -> Option<String> {
    match std::env::var("DA_TEST_REDIS_URL") {
        Ok(url) if !url.trim().is_empty() => Some(url),
        _ => None,
    }
}

fn redis_or_skip(test: &str) -> Option<String> {
    match redis_url() {
        Some(url) => Some(url),
        None => {
            let _ = writeln!(
                io::stderr(),
                "skipping `{test}`: DA_TEST_REDIS_URL is not set, so there is no Redis server to query"
            );
            None
        }
    }
}

#[test]
fn live_redis_reads_real_data_structures_and_refuses_writes() {
    let Some(url) = redis_or_skip("live_redis_reads_real_data_structures_and_refuses_writes")
    else {
        return;
    };

    let prefix = format!("da:test:{}", std::process::id());
    let key_str = format!("{prefix}:order");
    let key_hash = format!("{prefix}:meta");
    let key_list = format!("{prefix}:queue");
    let key_set = format!("{prefix}:roles");
    let key_zset = format!("{prefix}:scores");

    let client = redis::Client::open(url.as_str()).expect("DA_TEST_REDIS_URL must be valid");
    let mut conn = client
        .get_connection_with_timeout(Duration::from_secs(5))
        .expect("live Redis server must accept connection");
    let _: () = redis::cmd("SET")
        .arg(&key_str)
        .arg("paid")
        .arg("EX")
        .arg(300)
        .query(&mut conn)
        .expect("SET fixture");
    let _: () = redis::cmd("HSET")
        .arg(&key_hash)
        .arg("status")
        .arg("paid")
        .arg("currency")
        .arg("USD")
        .query(&mut conn)
        .expect("HSET fixture");
    let _: () = redis::cmd("DEL")
        .arg(&key_list)
        .query(&mut conn)
        .expect("DEL list");
    let _: () = redis::cmd("RPUSH")
        .arg(&key_list)
        .arg("email-1")
        .arg("email-2")
        .query(&mut conn)
        .expect("RPUSH fixture");
    let _: () = redis::cmd("DEL")
        .arg(&key_set)
        .query(&mut conn)
        .expect("DEL set");
    let _: () = redis::cmd("SADD")
        .arg(&key_set)
        .arg("admin")
        .arg("auditor")
        .query(&mut conn)
        .expect("SADD fixture");
    let _: () = redis::cmd("ZADD")
        .arg(&key_zset)
        .arg(99.5)
        .arg("alice")
        .query(&mut conn)
        .expect("ZADD fixture");

    let dir = TempDir::new("redis-live");
    let case = format!(
        r#"
name: Live Redis state verification
steps:
  - redis.command:
      url: '{url}'
      command: GET
      args: ['{key_str}']
    expect:
      - path: $.value
        equals: paid
  - redis.command:
      url: '{url}'
      command: TTL
      args: ['{key_str}']
    expect:
      - path: $.value
        gt: 0
      - path: $.value
        lte: 300
  - redis.command:
      url: '{url}'
      command: HGETALL
      args: ['{key_hash}']
    expect:
      - path: $.type
        equals: map
      - path: $.value
        matches:
          status: paid
          currency: USD
  - redis.command:
      url: '{url}'
      command: LRANGE
      args: ['{key_list}', 0, -1]
    expect:
      - path: $.value
        length: 2
      - path: $.value
        contains: email-2
  - redis.command:
      url: '{url}'
      command: SMEMBERS
      args: ['{key_set}']
    expect:
      - path: $.value
        length: 2
      - path: $.value
        contains: admin
  - redis.command:
      url: '{url}'
      command: ZSCORE
      args: ['{key_zset}', alice]
    expect:
      - path: $.value
        equals: "99.5"
"#
    );

    let output = run_case(&dir, &case);
    assert_eq!(
        exit_code(&output),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );

    // A write command must be refused and leave the fixture untouched.
    let write_case = format!(
        "name: Write refused\nsteps:\n  - redis.command:\n      url: '{url}'\n      command: DEL\n      args: ['{key_str}']\n"
    );
    let write_out = run_case(&dir, &write_case);
    assert_eq!(exit_code(&write_out), Some(3));
    let still_there: String = redis::cmd("GET")
        .arg(&key_str)
        .query(&mut conn)
        .expect("key must remain intact");
    assert_eq!(still_there, "paid");

    // Clean up test keys.
    let _: () = redis::cmd("DEL")
        .arg(&key_str)
        .arg(&key_hash)
        .arg(&key_list)
        .arg(&key_set)
        .arg(&key_zset)
        .query(&mut conn)
        .expect("cleanup keys");
}

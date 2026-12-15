//! Offline integration tests for `da update` using a local mock HTTP server.

use std::process::Command;

#[cfg(feature = "http")]
use std::collections::BTreeMap;
#[cfg(feature = "http")]
use std::fs;
#[cfg(feature = "http")]
use std::io::{Read, Write};
#[cfg(feature = "http")]
use std::net::{SocketAddr, TcpListener};
#[cfg(feature = "http")]
use std::path::Path;
#[cfg(feature = "http")]
use std::sync::Arc;
#[cfg(feature = "http")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "http")]
use std::thread;
#[cfg(feature = "http")]
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(feature = "http")]
use do_anything::core::sha256;
#[cfg(feature = "http")]
use do_anything::exit::ExitCode;
#[cfg(feature = "http")]
use do_anything::update::{
    UpdateOptions, UpdateStatus, archive_name_for, binary_name_for, current_target_triple,
    run_update,
};

fn da_bin() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

#[test]
fn update_rejects_invalid_version_and_url_with_usage_exit_code() {
    let bad_ver = Command::new(da_bin())
        .args(["update", "--check", "--version", "not-a-semver"])
        .output()
        .expect("run da update");
    assert_eq!(bad_ver.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&bad_ver.stderr).contains("invalid version"),
        "stderr: {}",
        String::from_utf8_lossy(&bad_ver.stderr)
    );

    let bad_url = Command::new(da_bin())
        .args([
            "--output",
            "json",
            "update",
            "--check",
            "--download-url",
            "ftp://example.com",
        ])
        .output()
        .expect("run da update json");
    assert_eq!(bad_url.status.code(), Some(2));
    let parsed: serde_json::Value =
        serde_json::from_slice(&bad_url.stdout).expect("stdout must be a single JSON object");
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["error"]["kind"], "usage");
}

#[cfg(not(feature = "http"))]
#[test]
fn update_without_http_feature_returns_not_implemented() {
    let out = Command::new(da_bin())
        .args(["--output", "json", "update", "--check"])
        .output()
        .expect("run da update without http");
    assert_eq!(out.status.code(), Some(9));
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["error"]["kind"], "not_implemented");
}

#[cfg(feature = "http")]
#[derive(Clone)]
struct MockResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[cfg(feature = "http")]
struct MockServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

#[cfg(feature = "http")]
impl MockServer {
    fn start(routes: BTreeMap<String, MockResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let addr = listener.local_addr().expect("listener addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let mut req_bytes = Vec::with_capacity(512);
                        let mut chunk = [0u8; 1024];
                        while req_bytes.len() < 16 * 1024 {
                            match stream.read(&mut chunk) {
                                Ok(0) => break,
                                Ok(n) => {
                                    req_bytes.extend_from_slice(&chunk[..n]);
                                    if req_bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {
                                    continue;
                                }
                                Err(_) => break,
                            }
                        }
                        let req = String::from_utf8_lossy(&req_bytes);
                        let first_line = req.lines().next().unwrap_or("");
                        let mut parts = first_line.split_whitespace();
                        let method = parts.next().unwrap_or("GET");
                        let path = parts.next().unwrap_or("/");

                        let resp = routes.get(path).cloned().unwrap_or_else(|| MockResponse {
                            status: 404,
                            headers: vec![],
                            body: b"not found".to_vec(),
                        });
                        let reason = match resp.status {
                            200 => "OK",
                            302 => "Found",
                            404 => "Not Found",
                            _ => "Status",
                        };
                        let mut head = format!(
                            "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                            resp.status,
                            resp.body.len()
                        );
                        for (k, v) in &resp.headers {
                            head.push_str(&format!("{k}: {v}\r\n"));
                        }
                        head.push_str("\r\n");
                        let _ = stream.write_all(head.as_bytes());
                        if method != "HEAD" {
                            let _ = stream.write_all(&resp.body);
                        }
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

#[cfg(feature = "http")]
impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(feature = "http")]
fn build_test_archive(dir: &Path, tag: &str, target: &str, payload: &[u8]) -> (String, Vec<u8>) {
    let folder = format!("da-{tag}-{target}");
    let stage_root = dir.join("stage");
    let stage_folder = stage_root.join(&folder);
    fs::create_dir_all(&stage_folder).expect("create stage folder");
    let bin_path = stage_folder.join(binary_name_for(target));
    fs::write(&bin_path, payload).expect("write fake binary payload");

    let archive_name = archive_name_for(tag, target);
    let archive_path = dir.join(&archive_name);

    if archive_name.ends_with(".zip") {
        let tar_ok = Command::new("tar.exe")
            .arg("-a")
            .arg("-cf")
            .arg(&archive_path)
            .arg("-C")
            .arg(&stage_root)
            .arg(&folder)
            .status()
            .is_ok_and(|s| s.success());
        if !tar_ok {
            let status = Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    &format!(
                        "Compress-Archive -Path '{}' -DestinationPath '{}' -Force",
                        stage_folder.display(),
                        archive_path.display()
                    ),
                ])
                .status()
                .expect("compress zip with powershell");
            assert!(status.success(), "Compress-Archive must succeed");
        }
    } else {
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&archive_path)
            .arg("-C")
            .arg(&stage_root)
            .arg(&folder)
            .status()
            .expect("create tar.gz archive");
        assert!(status.success(), "tar -czf must succeed");
    }

    let bytes = fs::read(&archive_path).expect("read generated archive");
    (archive_name, bytes)
}

#[cfg(feature = "http")]
fn temp_test_dir(label: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "da-update-it-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

#[cfg(feature = "http")]
#[test]
fn update_check_reports_available_and_up_to_date_via_cli() {
    let mut routes = BTreeMap::new();
    routes.insert(
        "/releases/latest".to_string(),
        MockResponse {
            status: 302,
            headers: vec![(
                "Location".to_string(),
                "/LnYo-Cly/do-anything/releases/tag/v99.0.0".to_string(),
            )],
            body: vec![],
        },
    );
    routes.insert(
        "/releases/same".to_string(),
        MockResponse {
            status: 302,
            headers: vec![(
                "Location".to_string(),
                format!(
                    "/LnYo-Cly/do-anything/releases/tag/v{}",
                    env!("CARGO_PKG_VERSION")
                ),
            )],
            body: vec![],
        },
    );
    let server = MockServer::start(routes);

    // 1. Update available in JSON mode
    let out_avail = Command::new(da_bin())
        .args([
            "--output",
            "json",
            "update",
            "--check",
            "--releases-url",
            &server.url("/releases/latest"),
        ])
        .output()
        .expect("run da update --check json");
    assert_eq!(out_avail.status.code(), Some(0));
    let json_avail: serde_json::Value =
        serde_json::from_slice(&out_avail.stdout).expect("single JSON object");
    assert_eq!(json_avail["ok"], true);
    assert_eq!(json_avail["status"], "update_available");
    assert_eq!(json_avail["target_version"], "99.0.0");
    assert_eq!(json_avail["tag"], "v99.0.0");

    // 2. Up to date in text mode
    let out_same = Command::new(da_bin())
        .args([
            "update",
            "--check",
            "--releases-url",
            &server.url("/releases/same"),
        ])
        .output()
        .expect("run da update --check text");
    assert_eq!(out_same.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out_same.stdout);
    assert!(stdout.contains("already up to date"), "stdout: {stdout}");
}

#[cfg(feature = "http")]
#[test]
fn update_fails_closed_on_checksum_mismatch_and_preserves_existing_binary() {
    let dir = temp_test_dir("mismatch");
    let target = current_target_triple().expect("supported test target");
    let tag = "v99.1.0";
    let (archive_name, archive_bytes) =
        build_test_archive(&dir, tag, target, b"tampered-binary-payload");

    let wrong_hash = "0".repeat(64);
    let sums = format!("{wrong_hash}  {archive_name}\n");

    let mut routes = BTreeMap::new();
    routes.insert(
        format!("/download/{tag}/SHA256SUMS"),
        MockResponse {
            status: 200,
            headers: vec![],
            body: sums.into_bytes(),
        },
    );
    routes.insert(
        format!("/download/{tag}/{archive_name}"),
        MockResponse {
            status: 200,
            headers: vec![],
            body: archive_bytes,
        },
    );
    let server = MockServer::start(routes);

    let fake_exe = dir.join(binary_name_for(target));
    fs::write(&fake_exe, b"original-good-binary").expect("write original binary");

    let err = run_update(&UpdateOptions {
        version: Some(tag.to_string()),
        download_url: server.url("/download"),
        releases_url: server.url("/releases/latest"),
        target_exe: Some(fake_exe.clone()),
        target_triple: Some(target.to_string()),
        current_version: "0.1.0".to_string(),
        ..UpdateOptions::default()
    })
    .expect_err("checksum mismatch must fail closed");

    assert_eq!(err.exit_code(), ExitCode::Environment);
    assert!(
        err.message.contains("checksum mismatch"),
        "err: {}",
        err.message
    );
    assert_eq!(
        fs::read(&fake_exe).expect("read preserved binary"),
        b"original-good-binary"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(feature = "http")]
#[test]
fn update_downloads_verifies_extracts_and_replaces_binary_end_to_end() {
    let dir = temp_test_dir("e2e");
    let target = current_target_triple().expect("supported test target");
    let tag = "v99.2.0";
    let new_payload = b"verified-new-da-binary-v99.2.0";
    let (archive_name, archive_bytes) = build_test_archive(&dir, tag, target, new_payload);
    let expected_hash = sha256::hex(&archive_bytes);
    let sums = format!("{expected_hash}  {archive_name}\n");

    let mut routes = BTreeMap::new();
    routes.insert(
        "/releases/latest".to_string(),
        MockResponse {
            status: 302,
            headers: vec![(
                "Location".to_string(),
                format!("/LnYo-Cly/do-anything/releases/tag/{tag}"),
            )],
            body: vec![],
        },
    );
    routes.insert(
        format!("/download/{tag}/SHA256SUMS"),
        MockResponse {
            status: 200,
            headers: vec![],
            body: sums.into_bytes(),
        },
    );
    routes.insert(
        format!("/download/{tag}/{archive_name}"),
        MockResponse {
            status: 200,
            headers: vec![],
            body: archive_bytes,
        },
    );
    let server = MockServer::start(routes);

    let fake_exe = dir.join(binary_name_for(target));
    fs::write(&fake_exe, b"old-binary-v0.1.0").expect("write old binary");

    let outcome = run_update(&UpdateOptions {
        check_only: false,
        version: None,
        force: false,
        download_url: server.url("/download"),
        releases_url: server.url("/releases/latest"),
        target_exe: Some(fake_exe.clone()),
        target_triple: Some(target.to_string()),
        current_version: "0.1.0".to_string(),
        ..UpdateOptions::default()
    })
    .expect("end-to-end update must succeed");

    assert!(outcome.ok);
    assert_eq!(outcome.status, UpdateStatus::Updated);
    assert_eq!(outcome.target_version, "99.2.0");
    assert_eq!(outcome.tag, tag);
    assert_eq!(outcome.archive.as_deref(), Some(archive_name.as_str()));
    assert_eq!(outcome.sha256.as_deref(), Some(expected_hash.as_str()));
    assert_eq!(
        fs::read(&fake_exe).expect("read updated binary"),
        new_payload
    );

    let _ = fs::remove_dir_all(&dir);
}

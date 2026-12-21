
use std::net::TcpListener;

use super::*;

#[test]
fn the_debug_port_file_yields_the_port_and_the_browser_path() {
    assert_eq!(
        parse_devtools_active_port("41234\n/devtools/browser/abc-123\n"),
        Some((41234, "/devtools/browser/abc-123".to_string()))
    );
    assert_eq!(
        parse_devtools_active_port("\n 41234 \r\n/devtools/browser/abc\r\n"),
        Some((41234, "/devtools/browser/abc".to_string()))
    );
}

#[test]
fn an_incomplete_debug_port_file_is_ignored() {
    for text in [
        "",
        "41234\n",
        "not-a-port\n/devtools/browser/x\n",
        "1\nnot-a-path\n",
    ] {
        assert_eq!(
            parse_devtools_active_port(text),
            None,
            "`{text}` must not name a usable port"
        );
    }
}

#[test]
fn every_platform_checks_an_install_path() {
    assert!(
        !known_install_paths().is_empty(),
        "a browser install location must be checked on every supported platform"
    );
}

#[test]
fn a_headless_launch_turns_gpu_acceleration_off_and_a_visible_one_keeps_it() {
    let profile = Path::new("profile");
    let headless = launch_args(true, 1280, 800, profile);
    let visible = launch_args(false, 1280, 800, profile);

    assert!(
        headless.iter().any(|arg| arg == "--headless=new"),
        "a headless launch must ask for the new headless mode: {headless:?}"
    );
    assert!(
        headless.iter().any(|arg| arg == "--disable-gpu"),
        "a headless launch must composite in software: {headless:?}"
    );
    assert!(
        !visible.iter().any(|arg| arg == "--disable-gpu"),
        "a visible window must keep its GPU: {visible:?}"
    );
}

#[test]
fn parse_linux_effective_uid_reads_effective_uid_from_proc_status() {
    let root_status = "Name:\tda\nUmask:\t0022\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\n";
    assert_eq!(parse_linux_effective_uid(root_status), Some(0));

    let user_status = "Name:\tda\nUid:\t1000\t1000\t1000\t1000\n";
    assert_eq!(parse_linux_effective_uid(user_status), Some(1000));

    // Real UID 1000 with effective UID 0 (setuid) must report effective UID 0.
    let setuid_status = "Uid:\t1000\t0\t0\t0\n";
    assert_eq!(parse_linux_effective_uid(setuid_status), Some(0));

    assert_eq!(parse_linux_effective_uid("Name:\tda\n"), None);
    assert_eq!(parse_linux_effective_uid("Uid:\t1000\n"), None);
}

#[test]
fn container_chrome_flags_respect_linux_root_container_and_env_override() {
    // Non-Linux hosts never append Linux container flags.
    assert_eq!(
        should_use_container_chrome_flags(false, true, true, Some("1")),
        (false, false)
    );
    // Linux root (e.g. Colab or root Docker container) enables both flags by default.
    assert_eq!(
        should_use_container_chrome_flags(true, true, true, None),
        (true, true)
    );
    assert_eq!(
        should_use_container_chrome_flags(true, true, false, None),
        (true, true)
    );
    // Non-root Linux container adds `--disable-dev-shm-usage` without weakening sandbox.
    assert_eq!(
        should_use_container_chrome_flags(true, false, true, None),
        (false, true)
    );
    // Normal non-root Linux desktop/CI adds neither flag.
    assert_eq!(
        should_use_container_chrome_flags(true, false, false, None),
        (false, false)
    );
    // Explicit `DA_CHROME_NO_SANDBOX=1` enables both flags for unprivileged containers.
    assert_eq!(
        should_use_container_chrome_flags(true, false, false, Some("true")),
        (true, true)
    );
    // Explicit `DA_CHROME_NO_SANDBOX=0` suppresses `--no-sandbox` even for root.
    assert_eq!(
        should_use_container_chrome_flags(true, true, true, Some("0")),
        (false, true)
    );

    let profile = Path::new("profile");
    let root_args = launch_args_for(true, 1280, 800, profile, true, true);
    assert!(root_args.iter().any(|arg| arg == "--no-sandbox"));
    assert!(root_args.iter().any(|arg| arg == "--disable-dev-shm-usage"));

    let normal_args = launch_args_for(true, 1280, 800, profile, false, false);
    assert!(!normal_args.iter().any(|arg| arg == "--no-sandbox"));
    assert!(
        !normal_args
            .iter()
            .any(|arg| arg == "--disable-dev-shm-usage")
    );
}

#[test]
fn a_launch_keeps_the_system_proxy() {
    let profile = Path::new("profile");
    for headless in [true, false] {
        let args = launch_args(headless, 1280, 800, profile);
        for forbidden in ["--no-proxy-server", "--proxy-server", "--proxy-pac-url"] {
            assert!(
                !args.iter().any(|arg| arg.starts_with(forbidden)),
                "`{forbidden}` would break a case behind a corporate proxy: {args:?}"
            );
        }
        for required in [
            "--user-data-dir=profile",
            "--remote-debugging-port=0",
            "--no-first-run",
            "--no-default-browser-check",
            "--window-size=1280,800",
        ] {
            assert!(
                args.iter().any(|arg| arg == required),
                "a launch must keep `{required}`: {args:?}"
            );
        }
    }
}

#[test]
fn detach_clears_all_owned_fields_and_skips_release_on_drop() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind dummy debug listener");
    let port = listener.local_addr().expect("listener addr").port();
    let profile = create_profile().expect("create temp profile");
    let exe = std::env::current_exe().expect("current test binary");
    let mut child = Command::new(exe)
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn short-lived child");
    let child_pid = child.id();
    let _ = child.wait();

    // Populate both `child` and `detached_pid` to cover the Unix bug where
    // leaving `detached_pid` populated triggered Drop::release().
    let launched = Launched {
        child: Some(child),
        detached_pid: Some(child_pid),
        profile: Some(profile.clone()),
        profile_name: None,
        profile_lock: None,
        port,
        websocket_url: format!("ws://127.0.0.1:{port}/devtools/browser/test"),
    };

    // Sanity-check that Drop would run release() before detach().
    assert!(
        launched.child.is_some() && launched.detached_pid.is_some() && launched.profile.is_some()
    );

    let started = Instant::now();
    let detached = launched.detach().expect("detach returns handle");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "detach must not run Drop::release() and wait on the listening port"
    );
    assert_eq!(detached.pid, child_pid);
    assert_eq!(detached.port, port);
    assert_eq!(detached.profile, profile);
    assert!(
        profile.is_dir(),
        "detach must leave the profile directory intact on disk"
    );

    // Also check the pipe-isolated path (`child: None, detached_pid: Some(...)`).
    let launched_isolated = Launched {
        child: None,
        detached_pid: Some(child_pid),
        profile: Some(profile.clone()),
        profile_name: None,
        profile_lock: None,
        port,
        websocket_url: format!("ws://127.0.0.1:{port}/devtools/browser/test"),
    };
    let started_isolated = Instant::now();
    let detached_isolated = launched_isolated
        .detach()
        .expect("detach returns handle for detached_pid-only state");
    assert!(started_isolated.elapsed() < Duration::from_secs(2));
    assert_eq!(detached_isolated.pid, child_pid);
    assert!(profile.is_dir());

    // Incomplete state returns None and still cleans up the remaining profile on Drop.
    let incomplete = Launched {
        child: None,
        detached_pid: None,
        profile: Some(profile.clone()),
        profile_name: None,
        profile_lock: None,
        port,
        websocket_url: format!("ws://127.0.0.1:{port}/devtools/browser/test"),
    };
    assert!(incomplete.detach().is_none());
    assert!(
        !profile.exists(),
        "failed detach must leave cleanup to Drop::release()"
    );

    drop(listener);
    let _ = fs::remove_dir_all(&profile);
}

fn spawn_sleeping_process_for_profile(profile: Option<&Path>) -> Child {
    #[cfg(windows)]
    {
        let powershell = windows_system_tool(
            &["WindowsPowerShell", "v1.0", "powershell.exe"],
            "powershell.exe",
        );
        let script = match profile {
            Some(path) => format!(
                "Start-Sleep -Seconds 30 # --user-data-dir={}",
                path.display()
            ),
            None => "Start-Sleep -Seconds 30".to_string(),
        };
        Command::new(powershell)
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleeping powershell helper")
    }
    #[cfg(unix)]
    {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "i=0; while [ $i -lt 30 ]; do sleep 1; i=$((i+1)); done",
            "_",
        ]);
        if let Some(path) = profile {
            cmd.arg(format!("--user-data-dir={}", path.display()));
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleeping sh helper")
    }
}

fn synthetic_exit_status(code: u32) -> std::process::ExitStatus {
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code)
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        let raw = i32::try_from(code << 8).unwrap_or(1 << 8);
        std::process::ExitStatus::from_raw(raw)
    }
}

fn force_kill_with_runner<R>(pid: u32, profile: Option<&Path>, runner: R) -> Result<(), String>
where
    R: FnMut(&[&str]) -> std::io::Result<std::process::ExitStatus>,
{
    #[cfg(windows)]
    {
        force_kill_with(
            pid,
            profile,
            Duration::from_millis(200),
            runner,
            windows_pid_exists,
            pid_matches_profile,
        )
    }
    #[cfg(unix)]
    {
        force_kill_with(
            pid,
            profile,
            Duration::from_millis(200),
            runner,
            unix_pid_exists_for_profile,
        )
    }
}

#[test]
fn cmdline_matches_profile_respects_boundaries() {
    let profile = Path::new("/tmp/da-chrome-profile-10-0");
    assert!(cmdline_matches_profile(
        "chrome --user-data-dir=/tmp/da-chrome-profile-10-0 --headless=new",
        profile
    ));
    assert!(cmdline_matches_profile(
        "chrome\0--user-data-dir=/tmp/da-chrome-profile-10-0\0--headless=new",
        profile
    ));
    assert!(cmdline_matches_profile(
        "chrome \"--user-data-dir=/tmp/da-chrome-profile-10-0\"",
        profile
    ));
    assert!(!cmdline_matches_profile(
        "chrome --user-data-dir=/tmp/da-chrome-profile-10-00",
        profile
    ));
    assert!(!cmdline_matches_profile(
        "chrome --user-data-dir=/tmp/da-chrome-profile-10-0/sub",
        profile
    ));
}

#[test]
fn windows_pid_probe_evaluators_fail_closed_without_self_sentinel() {
    let profile = Path::new(r"G:\Temp With Spaces\da-chrome-profile-10-0");
    let self_cmd = vec![OsString::from("da.exe")];
    let matching_eq = vec![
        OsString::from(r"C:\Program Files\Google\Chrome\chrome.exe"),
        OsString::from(r"--user-data-dir=G:\Temp With Spaces\da-chrome-profile-10-0"),
    ];
    let matching_split = vec![
        OsString::from("chrome.exe"),
        OsString::from("--user-data-dir"),
        OsString::from(r"G:\Temp With Spaces\da-chrome-profile-10-0"),
    ];
    let prefix_collision = vec![
        OsString::from("chrome.exe"),
        OsString::from(r"--user-data-dir=G:\Temp With Spaces\da-chrome-profile-10-00"),
    ];
    let subpath_collision = vec![
        OsString::from("chrome.exe"),
        OsString::from(r"--user-data-dir=G:\Temp With Spaces\da-chrome-profile-10-0\sub"),
    ];

    assert_eq!(evaluate_windows_pid_exists(false, true), None);
    assert_eq!(evaluate_windows_pid_exists(false, false), None);
    assert_eq!(evaluate_windows_pid_exists(true, true), Some(true));
    assert_eq!(evaluate_windows_pid_exists(true, false), Some(false));

    assert_eq!(
        evaluate_windows_pid_match(None, Some(&matching_eq), profile),
        PidProfileMatch::Unknown
    );
    assert_eq!(
        evaluate_windows_pid_match(Some(&[]), Some(&matching_eq), profile),
        PidProfileMatch::Unknown
    );
    assert_eq!(
        evaluate_windows_pid_match(Some(&self_cmd), Some(&matching_eq), profile),
        PidProfileMatch::Matches
    );
    assert_eq!(
        evaluate_windows_pid_match(Some(&self_cmd), Some(&matching_split), profile),
        PidProfileMatch::Matches
    );
    assert_eq!(
        evaluate_windows_pid_match(Some(&self_cmd), Some(&prefix_collision), profile),
        PidProfileMatch::DoesNotMatch
    );
    assert_eq!(
        evaluate_windows_pid_match(Some(&self_cmd), Some(&subpath_collision), profile),
        PidProfileMatch::DoesNotMatch
    );
    assert_eq!(
        evaluate_windows_pid_match(Some(&self_cmd), Some(&[]), profile),
        PidProfileMatch::DoesNotMatch
    );
    assert_eq!(
        evaluate_windows_pid_match(Some(&self_cmd), None, profile),
        PidProfileMatch::DoesNotMatch
    );
}

#[test]
fn dispose_detached_kills_live_process_when_debug_port_is_closed() {
    let profile = create_profile().expect("create temp profile");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind dummy port");
    let closed_port = listener.local_addr().expect("addr").port();
    drop(listener);

    let mut child = spawn_sleeping_process_for_profile(Some(&profile));
    let pid = child.id();
    // Let the helper initialize briefly so its command line is visible to OS tools.
    thread::sleep(Duration::from_millis(300));

    let result = dispose_detached(Some(pid), Some(closed_port), Some(&profile));
    let exited = wait_for_exit(&mut child, Duration::from_secs(2));
    if exited.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let _ = fs::remove_dir_all(&profile);

    assert!(result.is_ok(), "dispose_detached failed: {result:?}");
    assert!(
        exited.is_ok(),
        "live process pid {pid} must be terminated even when debug port {closed_port} is closed"
    );
    assert!(!profile.exists(), "temp profile must be removed");
}

#[test]
fn dispose_detached_leaves_recycled_mismatched_pid_untouched() {
    let profile = create_profile().expect("create temp profile");
    let other_profile = create_profile().expect("create unrelated profile");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind dummy port");
    let closed_port = listener.local_addr().expect("addr").port();
    drop(listener);

    let mut unrelated = spawn_sleeping_process_for_profile(Some(&other_profile));
    let unrelated_pid = unrelated.id();
    thread::sleep(Duration::from_millis(300));

    let result = dispose_detached(Some(unrelated_pid), Some(closed_port), Some(&profile));
    let still_running = matches!(unrelated.try_wait(), Ok(None));
    let _ = unrelated.kill();
    let _ = unrelated.wait();
    let _ = fs::remove_dir_all(&profile);
    let _ = fs::remove_dir_all(&other_profile);

    assert!(
        result.is_ok(),
        "dispose_detached should ignore recycled mismatched pid: {result:?}"
    );
    assert!(
        still_running,
        "unrelated process pid {unrelated_pid} must not be killed"
    );
    assert!(!profile.exists(), "target temp profile must be removed");
}

#[test]
fn dispose_detached_succeeds_when_process_already_exited() {
    let profile = create_profile().expect("create temp profile");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind dummy port");
    let closed_port = listener.local_addr().expect("addr").port();
    drop(listener);

    let exe = std::env::current_exe().expect("current test binary");
    let mut child = Command::new(exe)
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn short-lived process");
    let dead_pid = child.id();
    let _ = child.wait();

    let result = dispose_detached(Some(dead_pid), Some(closed_port), Some(&profile));
    let _ = fs::remove_dir_all(&profile);

    assert!(
        result.is_ok(),
        "already-dead pid should dispose cleanly: {result:?}"
    );
    assert!(!profile.exists(), "temp profile must be removed");
}

#[test]
fn force_kill_returns_error_when_kill_command_fails_on_live_process() {
    let profile = create_profile().expect("create temp profile");
    let mut child = spawn_sleeping_process_for_profile(Some(&profile));
    let pid = child.id();
    thread::sleep(Duration::from_millis(300));

    let result = force_kill_with_runner(pid, Some(&profile), |_args| Ok(synthetic_exit_status(1)));
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&profile);

    let err = result.expect_err("failed kill on live process must return Err");
    assert!(
        err.contains(&pid.to_string()),
        "error must name surviving pid {pid}: {err}"
    );
}

#[test]
fn force_kill_returns_error_when_process_survives_zero_exit_kill() {
    let profile = create_profile().expect("create temp profile");
    let mut child = spawn_sleeping_process_for_profile(Some(&profile));
    let pid = child.id();
    thread::sleep(Duration::from_millis(300));

    let result = force_kill_with_runner(pid, Some(&profile), |_args| Ok(synthetic_exit_status(0)));
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&profile);

    let err = result.expect_err("surviving live process must return Err even after exit 0");
    assert!(
        err.contains(&pid.to_string()),
        "error must name surviving pid {pid}: {err}"
    );
}

#[test]
fn force_kill_succeeds_when_kill_command_fails_because_process_already_exited() {
    let exe = std::env::current_exe().expect("current test binary");
    let mut child = Command::new(exe)
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn short-lived process");
    let dead_pid = child.id();
    let _ = child.wait();

    let result = force_kill_with_runner(dead_pid, None, |_args| Ok(synthetic_exit_status(128)));
    assert!(
        result.is_ok(),
        "non-zero kill exit when process is already gone must succeed: {result:?}"
    );
}

#[test]
fn ownership_probe_retries_transient_unknown_and_keeps_a_final_unknown() {
    let profile = Path::new("/tmp/da-chrome-profile-4242-0");

    let mut calls = 0;
    let mut sleeps = 0;
    let mut sequence = [PidProfileMatch::Unknown, PidProfileMatch::DoesNotMatch].into_iter();
    let settled = settle_pid_profile_match_with(
        4242,
        profile,
        &mut |_, _| {
            calls += 1;
            sequence.next().unwrap_or(PidProfileMatch::DoesNotMatch)
        },
        |_| sleeps += 1,
    );
    assert_eq!(settled, PidProfileMatch::DoesNotMatch);
    assert_eq!(calls, 2, "a transient Unknown must be probed again");
    assert_eq!(sleeps, 1);

    let mut calls = 0;
    let mut sleeps = 0;
    let exhausted = settle_pid_profile_match_with(
        4242,
        profile,
        &mut |_, _| {
            calls += 1;
            PidProfileMatch::Unknown
        },
        |_| sleeps += 1,
    );
    assert_eq!(
        exhausted,
        PidProfileMatch::Unknown,
        "an ownership that stays unreadable must be reported as Unknown"
    );
    assert_eq!(calls, OWNERSHIP_PROBE_ATTEMPTS);
    assert_eq!(sleeps, OWNERSHIP_PROBE_ATTEMPTS - 1);

    let mut calls = 0;
    let mut sleeps = 0;
    let matched = settle_pid_profile_match_with(
        4242,
        profile,
        &mut |_, _| {
            calls += 1;
            PidProfileMatch::Matches
        },
        |_| sleeps += 1,
    );
    assert_eq!(matched, PidProfileMatch::Matches);
    assert_eq!(calls, 1, "a definitive answer must not be probed again");
    assert_eq!(sleeps, 0);
}

#[cfg(windows)]
#[test]
fn force_kill_probes_after_taskkill_128_and_succeeds_when_target_is_gone() {
    let profile = create_profile().expect("create temp profile");
    let mut kill_calls = 0;
    let mut exists_calls = 0;
    let mut verify_calls = 0;
    let result = force_kill_with(
        4242,
        Some(&profile),
        Duration::from_millis(50),
        |_| {
            kill_calls += 1;
            Ok(synthetic_exit_status(128))
        },
        |_| {
            exists_calls += 1;
            Some(false)
        },
        |_, _| {
            verify_calls += 1;
            PidProfileMatch::DoesNotMatch
        },
    );
    let _ = fs::remove_dir_all(&profile);

    assert!(
        result.is_ok(),
        "taskkill exit 128 followed by missing pid must succeed: {result:?}"
    );
    assert_eq!(kill_calls, 1);
    assert!(
        exists_calls >= 1,
        "pid existence must be probed after taskkill exit 128"
    );
    assert_eq!(verify_calls, 0);
}

#[cfg(windows)]
#[test]
fn force_kill_after_128_accepts_recycled_pid_that_does_not_match_profile() {
    let profile = create_profile().expect("create temp profile");
    let mut kill_calls = 0;
    let mut verify_calls = 0;
    let result = force_kill_with(
        4242,
        Some(&profile),
        Duration::from_millis(20),
        |_| {
            kill_calls += 1;
            Ok(synthetic_exit_status(128))
        },
        |_| Some(true),
        |_, _| {
            verify_calls += 1;
            PidProfileMatch::DoesNotMatch
        },
    );
    let _ = fs::remove_dir_all(&profile);

    assert!(
        result.is_ok(),
        "recycled pid after taskkill exit 128 must succeed: {result:?}"
    );
    assert_eq!(kill_calls, 1);
    assert_eq!(verify_calls, 1);
}

#[cfg(windows)]
#[test]
fn force_kill_after_128_retries_and_fails_when_same_browser_still_matches() {
    let profile = create_profile().expect("create temp profile");
    let mut kill_calls = 0;
    let result = force_kill_with(
        4242,
        Some(&profile),
        Duration::from_millis(20),
        |_| {
            kill_calls += 1;
            Ok(synthetic_exit_status(128))
        },
        |_| Some(true),
        |_, _| PidProfileMatch::Matches,
    );
    let _ = fs::remove_dir_all(&profile);

    let err = result.expect_err("surviving owned browser after 128 must fail");
    assert!(
        err.contains("4242"),
        "error must name surviving browser pid 4242: {err}"
    );
    assert_eq!(kill_calls, 2, "owned browser must be retried once");
}

#[cfg(windows)]
#[test]
fn force_kill_after_128_fails_closed_when_ownership_is_unknown() {
    let profile = create_profile().expect("create temp profile");
    let mut kill_calls = 0;
    let mut verify_calls = 0;
    let result = force_kill_with(
        4242,
        Some(&profile),
        Duration::from_millis(20),
        |_| {
            kill_calls += 1;
            Ok(synthetic_exit_status(128))
        },
        |_| Some(true),
        |_, _| {
            verify_calls += 1;
            PidProfileMatch::Unknown
        },
    );
    let pid_exists_unknown = force_kill_with(
        4242,
        Some(&profile),
        Duration::from_millis(20),
        |_| Ok(synthetic_exit_status(128)),
        |_| None,
        |_, _| PidProfileMatch::Unknown,
    );
    let _ = fs::remove_dir_all(&profile);

    let err = result.expect_err("unknown ownership after 128 must fail closed");
    assert!(
        err.contains("could not verify whether browser pid 4242 exited after taskkill"),
        "error must name unverified pid 4242: {err}"
    );
    assert_eq!(kill_calls, 1);
    assert_eq!(verify_calls, OWNERSHIP_PROBE_ATTEMPTS);
    assert!(
        pid_exists_unknown.is_err(),
        "inconclusive pid_exists after 128 must stay fail-closed"
    );
}

#[cfg(windows)]
#[test]
fn force_kill_accepts_a_visible_pid_that_no_longer_owns_the_profile() {
    let profile = create_profile().expect("create temp profile");
    let result = force_kill_with(
        4242,
        Some(&profile),
        Duration::from_millis(50),
        |_| Ok(synthetic_exit_status(0)),
        |_| Some(true),
        |_, _| PidProfileMatch::DoesNotMatch,
    );
    let _ = fs::remove_dir_all(&profile);

    assert!(
        result.is_ok(),
        "a recycled pid that no longer owns the profile must not be reported as our browser: {result:?}"
    );
}

#[cfg(windows)]
#[test]
fn force_kill_stays_fail_closed_when_ownership_cannot_be_read_after_kill() {
    let profile = create_profile().expect("create temp profile");
    let result = force_kill_with(
        4242,
        Some(&profile),
        Duration::from_millis(50),
        |_| Ok(synthetic_exit_status(0)),
        |_| Some(true),
        |_, _| PidProfileMatch::Unknown,
    );
    let _ = fs::remove_dir_all(&profile);

    let err = result.expect_err("unverifiable ownership must stay an error");
    assert!(
        err.contains("could not verify whether browser pid 4242 exited after taskkill"),
        "error must name the unverified pid instead of claiming it runs: {err}"
    );
}

#[cfg(windows)]
#[test]
fn force_kill_retries_once_when_the_owned_process_is_slow_to_exit() {
    let profile = create_profile().expect("create temp profile");
    let mut child = spawn_sleeping_process_for_profile(Some(&profile));
    let pid = child.id();
    thread::sleep(Duration::from_millis(300));

    let attempts = std::cell::Cell::new(0usize);
    let result = force_kill_with(
        pid,
        Some(&profile),
        Duration::from_millis(100),
        |_| {
            attempts.set(attempts.get() + 1);
            Ok(synthetic_exit_status(if attempts.get() == 1 {
                0
            } else {
                128
            }))
        },
        |_| Some(attempts.get() < 2),
        |_, _| PidProfileMatch::Matches,
    );
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&profile);

    assert!(
        result.is_ok(),
        "a second taskkill after which the pid disappears must succeed: {result:?}"
    );
    assert_eq!(
        attempts.get(),
        2,
        "the owned process must be signalled again once"
    );
}

#[cfg(windows)]
#[test]
fn retry_kill_after_128_succeeds_when_target_disappears() {
    let profile = create_profile().expect("create temp profile");
    let attempts = std::cell::Cell::new(0usize);
    let exists_calls = std::cell::Cell::new(0usize);
    let result = force_kill_with(
        4242,
        Some(&profile),
        Duration::from_millis(20),
        |_| {
            attempts.set(attempts.get() + 1);
            Ok(synthetic_exit_status(if attempts.get() == 1 {
                0
            } else {
                128
            }))
        },
        |_| {
            exists_calls.set(exists_calls.get() + 1);
            Some(attempts.get() < 2)
        },
        |_, _| PidProfileMatch::Matches,
    );
    let _ = fs::remove_dir_all(&profile);

    assert!(
        result.is_ok(),
        "missing target after retry exit 128 must succeed: {result:?}"
    );
    assert_eq!(attempts.get(), 2);
    assert!(exists_calls.get() >= 2);
}

#[cfg(windows)]
#[test]
fn retry_kill_after_128_accepts_recycled_pid() {
    let profile = create_profile().expect("create temp profile");
    let attempts = std::cell::Cell::new(0usize);
    let mut verify_calls = 0;
    let result = force_kill_with(
        4242,
        Some(&profile),
        Duration::from_millis(20),
        |_| {
            attempts.set(attempts.get() + 1);
            Ok(synthetic_exit_status(if attempts.get() == 1 {
                0
            } else {
                128
            }))
        },
        |_| Some(true),
        |_, _| {
            verify_calls += 1;
            if attempts.get() < 2 {
                PidProfileMatch::Matches
            } else {
                PidProfileMatch::DoesNotMatch
            }
        },
    );
    let _ = fs::remove_dir_all(&profile);

    assert!(
        result.is_ok(),
        "recycled pid after retry exit 128 must succeed: {result:?}"
    );
    assert_eq!(attempts.get(), 2);
    assert_eq!(verify_calls, 2);
}

#[cfg(windows)]
#[test]
fn retry_kill_after_128_fails_when_same_browser_still_matches() {
    let profile = create_profile().expect("create temp profile");
    let mut attempts = 0;
    let result = force_kill_with(
        4242,
        Some(&profile),
        Duration::from_millis(20),
        |_| {
            attempts += 1;
            Ok(synthetic_exit_status(if attempts == 1 { 0 } else { 128 }))
        },
        |_| Some(true),
        |_, _| PidProfileMatch::Matches,
    );
    let _ = fs::remove_dir_all(&profile);

    let err = result.expect_err("surviving owned browser after retry exit 128 must fail");
    assert!(
        err.contains("4242") && err.contains("retried"),
        "error must report surviving pid 4242 after retry: {err}"
    );
    assert_eq!(attempts, 2);
}

#[cfg(windows)]
#[test]
fn retry_kill_after_128_fails_closed_when_ownership_is_unknown() {
    let profile = create_profile().expect("create temp profile");
    let attempts = std::cell::Cell::new(0usize);
    let result = force_kill_with(
        4242,
        Some(&profile),
        Duration::from_millis(20),
        |_| {
            attempts.set(attempts.get() + 1);
            Ok(synthetic_exit_status(if attempts.get() == 1 {
                0
            } else {
                128
            }))
        },
        |_| Some(true),
        |_, _| {
            if attempts.get() < 2 {
                PidProfileMatch::Matches
            } else {
                PidProfileMatch::Unknown
            }
        },
    );
    let _ = fs::remove_dir_all(&profile);

    let err = result.expect_err("unknown ownership after retry exit 128 must fail closed");
    assert!(
        err.contains("4242") && err.contains("command line could not be read"),
        "error must report unverified ownership for pid 4242: {err}"
    );
    assert_eq!(attempts.get(), 2);
}

#[test]
fn dispose_detached_returns_error_when_debug_port_remains_open() {
    let profile = create_profile().expect("create temp profile");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind live port");
    let open_port = listener.local_addr().expect("addr").port();

    let result = dispose_detached_with(
        None,
        Some(open_port),
        Some(&profile),
        Duration::from_millis(150),
    );
    drop(listener);
    let _ = fs::remove_dir_all(&profile);

    let err = result.expect_err("open debug port after cleanup must fail");
    assert!(
        err.contains(&open_port.to_string()),
        "error must name open debug port {open_port}: {err}"
    );
}

#[test]
fn dispose_detached_propagates_termination_error_and_reports_surviving_port() {
    let profile = create_profile().expect("create temp profile");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind live port");
    let open_port = listener.local_addr().expect("addr").port();

    let mut child = spawn_sleeping_process_for_profile(Some(&profile));
    let pid = child.id();
    thread::sleep(Duration::from_millis(300));

    let kill_error = format!("could not terminate browser pid {pid}: kill -KILL exited with 1");
    let result = dispose_detached_with_kill(
        Some(pid),
        Some(open_port),
        Some(&profile),
        Duration::from_millis(100),
        |_, _| Err(kill_error.clone()),
    );
    let still_running = matches!(child.try_wait(), Ok(None));
    let _ = child.kill();
    let _ = child.wait();
    drop(listener);
    let _ = fs::remove_dir_all(&profile);

    let err = result.expect_err("a failing kill must never be reported as success");
    assert!(
        err.contains(&kill_error),
        "termination error must reach the caller: {err}"
    );
    assert!(
        err.contains(&open_port.to_string()),
        "surviving debug port must be reported too: {err}"
    );
    assert!(
        still_running,
        "the injected kill did not run, so the helper must still be alive"
    );
}

#[test]
fn dispose_detached_refuses_unverified_pid_without_profile() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind dummy port");
    let closed_port = listener.local_addr().expect("addr").port();
    drop(listener);

    let mut child = spawn_sleeping_process_for_profile(None);
    let pid = child.id();
    thread::sleep(Duration::from_millis(300));

    let result = dispose_detached_with(
        Some(pid),
        Some(closed_port),
        None,
        Duration::from_millis(100),
    );
    let still_running = matches!(child.try_wait(), Ok(None));
    let _ = child.kill();
    let _ = child.wait();

    let err = result.expect_err("an unverifiable pid must not be reported as cleaned up");
    assert!(
        err.contains(&pid.to_string()),
        "error must name the unverified pid {pid}: {err}"
    );
    assert!(
        still_running,
        "an unverified pid must not be killed because it may have been recycled"
    );
}

#[test]
fn kill_process_propagates_non_zero_termination_errors() {
    let profile = create_profile().expect("create temp profile");
    let mut calls = 0;
    let result = kill_process_with(
        4242,
        Some(&profile),
        |_, _| PidProfileMatch::Matches,
        |_, _| {
            calls += 1;
            Err("could not terminate browser pid 4242 (taskkill exited with 1)".to_string())
        },
    );
    let _ = fs::remove_dir_all(&profile);

    let err = result.expect_err("termination failure must propagate through kill_process");
    assert!(
        err.contains("taskkill exited with 1"),
        "termination error must be preserved: {err}"
    );
    assert_eq!(calls, 1, "the kill must be attempted exactly once");
}

#[test]
fn kill_process_refuses_unknown_ownership_and_skips_the_kill() {
    let profile = create_profile().expect("create temp profile");
    let mut calls = 0;
    let unknown = kill_process_with(
        4242,
        Some(&profile),
        |_, _| PidProfileMatch::Unknown,
        |_, _| {
            calls += 1;
            Ok(())
        },
    );
    assert!(
        unknown.is_err(),
        "an unverifiable command line must be an error"
    );
    assert_eq!(calls, 0, "an unverified pid must not be signalled");

    let recycled = kill_process_with(
        4242,
        Some(&profile),
        |_, _| PidProfileMatch::DoesNotMatch,
        |_, _| {
            calls += 1;
            Ok(())
        },
    );
    let _ = fs::remove_dir_all(&profile);
    assert!(
        recycled.is_ok(),
        "a recycled pid that does not own the profile is a no-op"
    );
    assert_eq!(calls, 0, "a mismatched pid must not be signalled");
}

#[test]
fn match_proc_cmdline_falls_back_when_proc_is_absent_and_checks_when_present() {
    let root = create_profile().expect("create temp proc root");
    let missing_proc = root.join("missing-proc");
    let profile = Path::new("/tmp/da-chrome-profile-42-0");

    // On systems without /proc (such as macOS), return None so callers fall back to `ps -ww`.
    assert_eq!(match_proc_cmdline(&missing_proc, 123, profile), None);

    // When /proc exists and `<pid>/cmdline` is missing, the process is gone.
    let proc_root = root.join("proc");
    fs::create_dir_all(&proc_root).expect("create proc root");
    assert_eq!(
        match_proc_cmdline(&proc_root, 123, profile),
        Some(PidProfileMatch::DoesNotMatch)
    );

    let pid_dir = proc_root.join("123");
    fs::create_dir_all(&pid_dir).expect("create pid dir");
    fs::write(
        pid_dir.join("cmdline"),
        b"/usr/bin/chrome\0--user-data-dir=/tmp/da-chrome-profile-42-0\0",
    )
    .expect("write matching cmdline");
    assert_eq!(
        match_proc_cmdline(&proc_root, 123, profile),
        Some(PidProfileMatch::Matches)
    );

    fs::write(
        pid_dir.join("cmdline"),
        b"/usr/bin/chrome\0--user-data-dir=/tmp/da-chrome-profile-42-00\0",
    )
    .expect("write mismatched cmdline");
    assert_eq!(
        match_proc_cmdline(&proc_root, 123, profile),
        Some(PidProfileMatch::DoesNotMatch)
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn validate_owned_profile_accepts_only_direct_owned_temp_children() {
    let temp_root = std::env::temp_dir();
    let valid = temp_root.join(format!("{PROFILE_PREFIX}-1234-0"));
    assert!(
        validate_owned_profile_in(&valid, &temp_root).is_ok(),
        "direct da profile child must pass: {valid:?}"
    );

    let relative = PathBuf::from(format!("{PROFILE_PREFIX}-1234-0"));
    let nested = valid.join("sub");
    let traversal = temp_root
        .join(format!("{PROFILE_PREFIX}-1234-0"))
        .join("..")
        .join("victim");
    let dot_suffix = PathBuf::from(format!("{}/.", valid.display()));
    let slash_suffix = PathBuf::from(format!("{}/", valid.display()));
    let wrong_prefix = temp_root.join("other-dir-1234-0");
    let zero_pid = temp_root.join(format!("{PROFILE_PREFIX}-0-0"));
    let missing_seq = temp_root.join(format!("{PROFILE_PREFIX}-1234"));
    let extra_suffix = temp_root.join(format!("{PROFILE_PREFIX}-1234-0-extra"));
    let non_numeric = temp_root.join(format!("{PROFILE_PREFIX}-abc-0"));
    let outside = temp_root
        .parent()
        .unwrap_or(&temp_root)
        .join(format!("{PROFILE_PREFIX}-1234-0"));

    for invalid in [
        Path::new(""),
        relative.as_path(),
        temp_root.as_path(),
        nested.as_path(),
        traversal.as_path(),
        dot_suffix.as_path(),
        slash_suffix.as_path(),
        wrong_prefix.as_path(),
        zero_pid.as_path(),
        missing_seq.as_path(),
        extra_suffix.as_path(),
        non_numeric.as_path(),
        outside.as_path(),
    ] {
        assert!(
            validate_owned_profile_in(invalid, &temp_root).is_err(),
            "unowned or non-canonical profile `{}` must be rejected",
            invalid.display()
        );
    }
}

#[test]
fn remove_profile_refuses_invalid_paths_and_symlinks_without_removing() {
    let temp_root = std::env::temp_dir();
    let valid = temp_root.join(format!("{PROFILE_PREFIX}-4321-7"));

    let mut inspect_calls = 0usize;
    let mut remove_calls = 0usize;
    for invalid in [
        temp_root.as_path(),
        Path::new("relative-dir"),
        &temp_root.join("unrelated-dir"),
        &valid.join("..").join("unrelated"),
    ] {
        let err = remove_profile_with(
            invalid,
            &temp_root,
            |_| {
                inspect_calls += 1;
                Ok(ProfileEntry::Directory)
            },
            |_| {
                remove_calls += 1;
                Ok(())
            },
        )
        .expect_err("unowned profile must be rejected before inspection or deletion");
        assert!(
            err.contains("refusing") || err.contains("empty"),
            "unexpected error: {err}"
        );
    }
    assert_eq!(inspect_calls, 0, "invalid paths must not be inspected");
    assert_eq!(
        remove_calls, 0,
        "invalid paths must never reach remove_dir_all"
    );

    let symlink_err = remove_profile_with(
        &valid,
        &temp_root,
        |_| Ok(ProfileEntry::Unsafe),
        |_| {
            remove_calls += 1;
            Ok(())
        },
    )
    .expect_err("symlinked or non-directory profile must be refused");
    assert!(symlink_err.contains("refusing"), "{symlink_err}");
    assert_eq!(remove_calls, 0, "symlinks must never reach remove_dir_all");

    assert!(
        remove_profile_with(
            &valid,
            &temp_root,
            |_| Ok(ProfileEntry::Missing),
            |_| {
                remove_calls += 1;
                Ok(())
            },
        )
        .is_ok()
    );
    assert_eq!(remove_calls, 0);

    assert!(
        remove_profile_with(
            &valid,
            &temp_root,
            |_| Ok(ProfileEntry::Directory),
            |_| {
                remove_calls += 1;
                Ok(())
            },
        )
        .is_ok()
    );
    assert_eq!(remove_calls, 1);
}

#[test]
fn kill_process_refuses_missing_or_unowned_profile_and_zero_pid_without_signaling() {
    let temp_root = std::env::temp_dir();
    let owned = temp_root.join(format!("{PROFILE_PREFIX}-4242-0"));
    let unowned = temp_root.join("not-da-profile");

    let mut verify_calls = 0usize;
    let mut kill_calls = 0usize;

    for (pid, profile) in [
        (0, Some(owned.as_path())),
        (4242, None),
        (4242, Some(unowned.as_path())),
    ] {
        let result = kill_process_in(
            pid,
            profile,
            &temp_root,
            |_, _| {
                verify_calls += 1;
                PidProfileMatch::Matches
            },
            |_, _| {
                kill_calls += 1;
                Ok(())
            },
        );
        assert!(
            result.is_err(),
            "expected refusal for pid={pid}, profile={profile:?}"
        );
    }
    assert_eq!(verify_calls, 0, "invalid inputs must not reach verify");
    assert_eq!(
        kill_calls, 0,
        "invalid inputs must never signal any process"
    );
}

#[test]
fn dispose_detached_refuses_open_port_without_profile_and_skips_kill_and_remove() {
    let temp_root = std::env::temp_dir();
    let mut kill_calls = 0usize;
    let mut remove_calls = 0usize;
    let mut verify_calls = 0usize;

    let err = dispose_detached_with_ops(
        Some(4242),
        Some(9222),
        None,
        &temp_root,
        Duration::ZERO,
        Duration::ZERO,
        |_| true,
        |_| None,
        |_| Some(true),
        |_, _| {
            verify_calls += 1;
            PidProfileMatch::Matches
        },
        |_| Ok(Vec::new()),
        |_, _| {
            kill_calls += 1;
            Ok(())
        },
        |_| {
            remove_calls += 1;
            Ok(())
        },
    )
    .expect_err("open port without profile must be rejected");
    assert!(err.contains("4242"), "{err}");
    assert_eq!(verify_calls, 0);
    assert_eq!(
        kill_calls, 0,
        "listening port alone must never authorize kill"
    );
    assert_eq!(remove_calls, 0);
}

#[test]
fn dispose_detached_skips_profile_removal_when_ownership_unconfirmed_or_cleanup_fails() {
    let temp_root = std::env::temp_dir();
    let owned = temp_root.join(format!("{PROFILE_PREFIX}-5555-1"));

    // 1. Missing pid (even with closed port and valid profile): no removal.
    let mut remove_calls = 0usize;
    let mut kill_calls = 0usize;
    assert!(
        dispose_detached_with_ops(
            None,
            Some(9222),
            Some(&owned),
            &temp_root,
            Duration::ZERO,
            Duration::ZERO,
            |_| false,
            |_| None,
            |_| Some(false),
            |_, _| PidProfileMatch::DoesNotMatch,
            |_| Ok(Vec::new()),
            |_, _| {
                kill_calls += 1;
                Ok(())
            },
            |_| {
                remove_calls += 1;
                Ok(())
            },
        )
        .is_err()
    );
    assert_eq!(kill_calls, 0);
    assert_eq!(remove_calls, 0);

    // 2. Open port + mismatched pid: no kill and no removal.
    assert!(
        dispose_detached_with_ops(
            Some(4242),
            Some(9222),
            Some(&owned),
            &temp_root,
            Duration::ZERO,
            Duration::ZERO,
            |_| true,
            |_| None,
            |_| Some(true),
            |_, _| PidProfileMatch::DoesNotMatch,
            |_| Ok(Vec::new()),
            |_, _| {
                kill_calls += 1;
                Ok(())
            },
            |_| {
                remove_calls += 1;
                Ok(())
            },
        )
        .is_err()
    );
    assert_eq!(kill_calls, 0);
    assert_eq!(remove_calls, 0);

    // 3. Closed port + Unknown ownership: no kill and no removal.
    assert!(
        dispose_detached_with_ops(
            Some(4242),
            Some(9222),
            Some(&owned),
            &temp_root,
            Duration::ZERO,
            Duration::ZERO,
            |_| false,
            |_| None,
            |_| Some(true),
            |_, _| PidProfileMatch::Unknown,
            |_| Ok(Vec::new()),
            |_, _| {
                kill_calls += 1;
                Ok(())
            },
            |_| {
                remove_calls += 1;
                Ok(())
            },
        )
        .is_err()
    );
    assert_eq!(kill_calls, 0);
    assert_eq!(remove_calls, 0);

    // 4. Open port + Matches + kill fails: no removal.
    assert!(
        dispose_detached_with_ops(
            Some(4242),
            Some(9222),
            Some(&owned),
            &temp_root,
            Duration::ZERO,
            Duration::ZERO,
            |_| true,
            |_| None,
            |_| Some(true),
            |_, _| PidProfileMatch::Matches,
            |_| Ok(Vec::new()),
            |_, _| {
                kill_calls += 1;
                Err("kill failed".to_string())
            },
            |_| {
                remove_calls += 1;
                Ok(())
            },
        )
        .is_err()
    );
    assert_eq!(kill_calls, 1);
    assert_eq!(remove_calls, 0);

    // 5. Closed port + live unrelated (recycled) pid (DoesNotMatch): no kill, removes owned profile.
    kill_calls = 0;
    remove_calls = 0;
    assert!(
        dispose_detached_with_ops(
            Some(4242),
            Some(9222),
            Some(&owned),
            &temp_root,
            Duration::ZERO,
            Duration::ZERO,
            |_| false,
            |_| None,
            |_| Some(true),
            |_, _| PidProfileMatch::DoesNotMatch,
            |_| Ok(Vec::new()),
            |_, _| {
                kill_calls += 1;
                Ok(())
            },
            |_| {
                remove_calls += 1;
                Ok(())
            },
        )
        .is_ok()
    );
    assert_eq!(kill_calls, 0);
    assert_eq!(remove_calls, 1);
}

#[test]
fn verify_launched_process_before_close_requires_matching_ownership_on_open_port() {
    let temp_root = std::env::temp_dir();
    let owned = temp_root.join(format!("{PROFILE_PREFIX}-5555-2"));

    assert_eq!(
        verify_launched_process_before_close_with(
            4242,
            9222,
            &owned,
            &temp_root,
            |_, _| PidProfileMatch::Matches,
            |_| true,
        ),
        Ok(true)
    );
    assert!(
        verify_launched_process_before_close_with(
            4242,
            9222,
            &owned,
            &temp_root,
            |_, _| PidProfileMatch::Unknown,
            |_| true,
        )
        .is_err()
    );
    let mismatch_open = verify_launched_process_before_close_with(
        4242,
        9222,
        &owned,
        &temp_root,
        |_, _| PidProfileMatch::DoesNotMatch,
        |_| true,
    )
    .expect_err("listening port with mismatched pid must refuse Browser.close");
    assert!(mismatch_open.contains("9222") && mismatch_open.contains("4242"));

    assert_eq!(
        verify_launched_process_before_close_with(
            4242,
            9222,
            &owned,
            &temp_root,
            |_, _| PidProfileMatch::DoesNotMatch,
            |_| false,
        ),
        Ok(false)
    );
}

struct IsolatedProfileFixture {
    path: PathBuf,
}

impl IsolatedProfileFixture {
    fn new(label: &str) -> Self {
        static FIXTURE_COUNTER: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        fs::create_dir_all(&base).expect("create base temp directory");
        let pid = std::process::id();
        for _ in 0..PROFILE_CREATE_ATTEMPTS {
            let seq = FIXTURE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("da-launch-fixture-{label}-{pid}-{seq}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Self { path: candidate },
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    panic!(
                        "could not create isolated fixture `{}`: {error}",
                        candidate.display()
                    );
                }
            }
        }
        panic!("could not allocate isolated fixture `{label}`");
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for IsolatedProfileFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn create_profile_retries_after_already_exists_and_protects_existing_entries() {
    let fixture = IsolatedProfileFixture::new("collision");
    let pid = 42420;
    let counter = AtomicU64::new(0);

    let dir_collision = fixture.path().join(format!("{PROFILE_PREFIX}-{pid}-0"));
    let nested_dir = dir_collision.join("nested");
    fs::create_dir_all(&nested_dir).expect("create colliding directory");
    let dir_sentinel = nested_dir.join("sentinel.txt");
    fs::write(&dir_sentinel, "keep-existing-dir").expect("write dir sentinel");

    let file_collision = fixture.path().join(format!("{PROFILE_PREFIX}-{pid}-1"));
    fs::write(&file_collision, "keep-existing-file").expect("write colliding file");

    let empty_dir_collision = fixture.path().join(format!("{PROFILE_PREFIX}-{pid}-2"));
    fs::create_dir(&empty_dir_collision).expect("create colliding empty directory");

    let created = create_profile_in(fixture.path(), pid, &counter)
        .expect("collision on -0..-2 must advance to -3");
    assert_eq!(
        created,
        fixture.path().join(format!("{PROFILE_PREFIX}-{pid}-3"))
    );
    assert!(created.is_dir(), "created profile must be a directory");
    assert_eq!(
        fs::read_dir(&created)
            .expect("read created profile")
            .count(),
        0,
        "created profile must be empty"
    );
    assert!(
        validate_owned_profile_in(&created, fixture.path()).is_ok(),
        "created profile must satisfy ownership validation"
    );
    assert_eq!(counter.load(Ordering::Relaxed), 4);

    let next = create_profile_in(fixture.path(), pid, &counter)
        .expect("subsequent creation must advance to -4");
    assert_eq!(
        next,
        fixture.path().join(format!("{PROFILE_PREFIX}-{pid}-4"))
    );
    assert_eq!(counter.load(Ordering::Relaxed), 5);

    // Removing the newly created profile must leave colliding entries untouched.
    remove_profile_with(&created, fixture.path(), inspect_profile_entry, |path| {
        fs::remove_dir_all(path)
    })
    .expect("remove newly created profile");
    assert!(!created.exists());
    assert_eq!(
        fs::read_to_string(&dir_sentinel).expect("dir sentinel must remain intact"),
        "keep-existing-dir"
    );
    assert!(file_collision.is_file());
    assert_eq!(
        fs::read_to_string(&file_collision).expect("file sentinel must remain intact"),
        "keep-existing-file"
    );
    assert!(empty_dir_collision.is_dir());
}

#[test]
fn create_profile_fails_after_finite_limit_on_repeated_already_exists() {
    let fixture = IsolatedProfileFixture::new("finite-limit");
    let pid = 7777;
    let counter = AtomicU64::new(0);

    for seq in 0..PROFILE_CREATE_ATTEMPTS {
        let entry = fixture.path().join(format!("{PROFILE_PREFIX}-{pid}-{seq}"));
        fs::create_dir(&entry).expect("create colliding dir");
    }
    let sentinel = fixture
        .path()
        .join(format!("{PROFILE_PREFIX}-{pid}-0"))
        .join("keep.txt");
    fs::write(&sentinel, "do-not-delete").expect("write sentinel");

    let err = create_profile_in(fixture.path(), pid, &counter)
        .expect_err("exhausting finite retry limit must fail");
    assert!(
        err.contains(&PROFILE_CREATE_ATTEMPTS.to_string()),
        "error must report finite attempt limit {PROFILE_CREATE_ATTEMPTS}: {err}"
    );
    assert_eq!(
        counter.load(Ordering::Relaxed),
        PROFILE_CREATE_ATTEMPTS as u64,
        "counter must stop after exact attempt limit"
    );
    assert!(
        !fixture
            .path()
            .join(format!("{PROFILE_PREFIX}-{pid}-{PROFILE_CREATE_ATTEMPTS}"))
            .exists(),
        "must not probe past finite limit"
    );
    assert_eq!(
        fs::read_to_string(&sentinel).expect("existing sentinel must remain intact"),
        "do-not-delete"
    );
}

#[test]
fn create_profile_propagates_non_already_exists_errors_without_retrying() {
    let fixture = IsolatedProfileFixture::new("other-errors");
    let pid = 8888;
    let counter = AtomicU64::new(0);

    let colliding_file = fixture.path().join(format!("{PROFILE_PREFIX}-{pid}-0"));
    fs::write(&colliding_file, "keep-file").expect("write colliding file");

    let mut immediate_calls = 0usize;
    let immediate_counter = AtomicU64::new(0);
    let immediate_err = create_profile_in_with(
        fixture.path(),
        pid,
        &immediate_counter,
        PROFILE_CREATE_ATTEMPTS,
        |_| {
            immediate_calls += 1;
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "immediate denial",
            ))
        },
    )
    .expect_err("non-AlreadyExists error on first attempt must propagate immediately");
    assert_eq!(immediate_calls, 1);
    assert_eq!(immediate_counter.load(Ordering::Relaxed), 1);
    assert!(
        immediate_err.contains("immediate denial"),
        "{immediate_err}"
    );
    assert_eq!(
        fs::read_to_string(&colliding_file).expect("colliding file must remain intact"),
        "keep-file"
    );

    let mut calls = 0usize;
    let err = create_profile_in_with(
        fixture.path(),
        pid,
        &counter,
        PROFILE_CREATE_ATTEMPTS,
        |path| {
            calls += 1;
            if calls == 1 {
                fs::create_dir(path)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected permission denied",
                ))
            }
        },
    )
    .expect_err("non-AlreadyExists error must propagate immediately");
    assert_eq!(calls, 2, "must stop immediately on non-AlreadyExists error");
    assert_eq!(counter.load(Ordering::Relaxed), 2);
    assert!(
        err.contains(&format!("{PROFILE_PREFIX}-{pid}-1"))
            && err.contains("injected permission denied"),
        "error must name path and root cause: {err}"
    );
    assert_eq!(
        fs::read_to_string(&colliding_file).expect("colliding file must remain intact"),
        "keep-file"
    );
    assert!(
        !fixture
            .path()
            .join(format!("{PROFILE_PREFIX}-{pid}-1"))
            .exists()
    );

    let blocking_root = fixture.path().join("not-a-directory");
    fs::write(&blocking_root, "root-file").expect("write blocking root file");
    let root_counter = AtomicU64::new(0);
    let root_err = create_profile_in(&blocking_root, pid, &root_counter)
        .expect_err("non-directory temp_root must fail before creating profiles");
    assert_eq!(root_counter.load(Ordering::Relaxed), 0);
    assert!(root_err.contains("not-a-directory"), "{root_err}");
    assert_eq!(
        fs::read_to_string(&blocking_root).expect("blocking file must remain intact"),
        "root-file"
    );

    let zero_pid_counter = AtomicU64::new(0);
    assert!(create_profile_in(fixture.path(), 0, &zero_pid_counter).is_err());
    assert_eq!(zero_pid_counter.load(Ordering::Relaxed), 0);

    let zero_limit_counter = AtomicU64::new(0);
    assert!(
        create_profile_in_with(fixture.path(), pid, &zero_limit_counter, 0, |_| Ok(())).is_err()
    );
    assert_eq!(zero_limit_counter.load(Ordering::Relaxed), 0);
}

#[test]
fn dispose_detached_reports_surviving_profile_devtools_port_when_handle_port_is_closed() {
    let profile = create_profile().expect("create temp profile");
    let closed_listener = TcpListener::bind("127.0.0.1:0").expect("bind dummy port");
    let closed_port = closed_listener.local_addr().expect("addr").port();
    drop(closed_listener);

    let live_listener = TcpListener::bind("127.0.0.1:0").expect("bind live devtools port");
    let real_port = live_listener.local_addr().expect("addr").port();
    fs::write(
        profile.join("DevToolsActivePort"),
        format!("{real_port}\n/devtools/browser/test\n"),
    )
    .expect("write DevToolsActivePort");

    let mut dead = Command::new(std::env::current_exe().expect("current exe"))
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn dead helper");
    let dead_pid = dead.id();
    let _ = dead.wait();

    let result = dispose_detached(Some(dead_pid), Some(closed_port), Some(&profile));
    let profile_survived = profile.exists();
    drop(live_listener);
    let _ = fs::remove_dir_all(&profile);

    let err = result.expect_err(
            "dispose_detached must report surviving profile DevToolsActivePort even when handle port is closed",
        );
    assert!(
        err.contains(&real_port.to_string()),
        "error must name surviving real port {real_port}: {err}"
    );
    assert!(
        profile_survived,
        "temp profile must not be deleted while its DevToolsActivePort listener is still open"
    );
}

#[test]
fn dispose_detached_kills_surviving_owned_sibling_when_handle_port_is_closed() {
    let profile = create_profile().expect("create temp profile");
    let closed_listener = TcpListener::bind("127.0.0.1:0").expect("bind dummy port");
    let closed_port = closed_listener.local_addr().expect("addr").port();
    drop(closed_listener);

    let mut primary = spawn_sleeping_process_for_profile(Some(&profile));
    let mut child_helper = spawn_sleeping_process_for_profile(Some(&profile));
    let primary_pid = primary.id();
    thread::sleep(Duration::from_millis(300));

    let result = dispose_detached(Some(primary_pid), Some(closed_port), Some(&profile));
    let primary_exited = wait_for_exit(&mut primary, Duration::from_secs(2));
    let helper_exited = wait_for_exit(&mut child_helper, Duration::from_secs(2));
    if primary_exited.is_err() {
        let _ = primary.kill();
        let _ = primary.wait();
    }
    if helper_exited.is_err() {
        let _ = child_helper.kill();
        let _ = child_helper.wait();
    }
    let _ = fs::remove_dir_all(&profile);

    assert!(result.is_ok(), "dispose_detached failed: {result:?}");
    assert!(
        primary_exited.is_ok(),
        "primary owned process must be terminated"
    );
    assert!(
        helper_exited.is_ok(),
        "surviving owned process sharing the temporary profile must also be terminated"
    );
}

#[test]
fn dispose_detached_with_ops_verifies_profile_port_and_surviving_owned_processes() {
    let temp_root = std::env::temp_dir();
    let owned = temp_root.join(format!("{PROFILE_PREFIX}-7777-0"));

    // 1. Stale closed handle port + live profile DevTools port + Matches -> kills and closes real port.
    let real_port_open = std::cell::Cell::new(true);
    let mut killed = Vec::new();
    let mut removed = 0usize;
    let res = dispose_detached_with_ops(
        Some(7777),
        Some(9001),
        Some(&owned),
        &temp_root,
        Duration::from_millis(50),
        Duration::ZERO,
        |port| port == 9222 && real_port_open.get(),
        |_| Some(9222),
        |_| Some(true),
        |_, _| PidProfileMatch::Matches,
        |_| Ok(Vec::new()),
        |pid, _| {
            killed.push(pid);
            real_port_open.set(false);
            Ok(())
        },
        |_| {
            removed += 1;
            Ok(())
        },
    );
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(killed, vec![7777]);
    assert_eq!(removed, 1);

    // 2. Stale closed handle port + live profile port stays open after kill -> error, profile kept.
    let mut removed = 0usize;
    let err = dispose_detached_with_ops(
        Some(7777),
        Some(9001),
        Some(&owned),
        &temp_root,
        Duration::ZERO,
        Duration::ZERO,
        |port| port == 9222,
        |_| Some(9222),
        |_| Some(true),
        |_, _| PidProfileMatch::Matches,
        |_| Ok(Vec::new()),
        |_, _| Ok(()),
        |_| {
            removed += 1;
            Ok(())
        },
    )
    .expect_err("surviving profile port after kill must fail");
    assert!(err.contains("9222"), "{err}");
    assert_eq!(removed, 0);

    // 3. Confirmed pid ownership + surviving owned child refuses to exit -> error naming child pid, profile kept.
    let mut removed = 0usize;
    let mut killed = Vec::new();
    let err = dispose_detached_with_ops(
        Some(7777),
        Some(9001),
        Some(&owned),
        &temp_root,
        Duration::ZERO,
        Duration::ZERO,
        |_| false,
        |_| None,
        |_| Some(true),
        |_, _| PidProfileMatch::Matches,
        |_| Ok(vec![8888]),
        |pid, _| {
            killed.push(pid);
            Ok(())
        },
        |_| {
            removed += 1;
            Ok(())
        },
    )
    .expect_err("surviving owned child after cleanup must fail");
    assert!(err.contains("8888"), "{err}");
    assert!(killed.contains(&8888), "{killed:?}");
    assert_eq!(removed, 0);

    // 4. Unconfirmed pid (DoesNotMatch) + surviving owned profile process -> refuses kill and keeps profile.
    let mut removed = 0usize;
    let mut killed = Vec::new();
    let err = dispose_detached_with_ops(
        Some(7777),
        Some(9001),
        Some(&owned),
        &temp_root,
        Duration::ZERO,
        Duration::ZERO,
        |_| false,
        |_| None,
        |_| Some(false),
        |_, _| PidProfileMatch::DoesNotMatch,
        |_| Ok(vec![9999]),
        |pid, _| {
            killed.push(pid);
            Ok(())
        },
        |_| {
            removed += 1;
            Ok(())
        },
    )
    .expect_err("unconfirmed pid with active owned process must refuse removal");
    assert!(err.contains("9999"), "{err}");
    assert!(
        killed.is_empty(),
        "unconfirmed ownership must never kill any pid"
    );
    assert_eq!(removed, 0);
}

#[test]
fn singleton_lock_and_profile_port_helpers_validate_and_parse() {
    assert_eq!(parse_singleton_lock_target("runnervm-12345"), Some(12345));
    assert_eq!(parse_singleton_lock_target("host-with-dashes-42"), Some(42));
    assert_eq!(parse_singleton_lock_target("host-0"), None);
    assert_eq!(parse_singleton_lock_target("invalid"), None);

    let profile = create_profile().expect("create temp profile");
    assert_eq!(read_profile_devtools_port(&profile), None);
    fs::write(
        profile.join("DevToolsActivePort"),
        "41234\n/devtools/browser/abc\n",
    )
    .expect("write DevToolsActivePort");
    assert_eq!(read_profile_devtools_port(&profile), Some(41234));
    fs::write(profile.join("DevToolsActivePort"), "invalid\n").expect("write malformed port");
    assert_eq!(read_profile_devtools_port(&profile), None);
    let _ = fs::remove_dir_all(&profile);
}

#[test]
fn proc_pid_exists_distinguishes_exiting_process_zombie_and_recycled_pid() {
    let fixture = IsolatedProfileFixture::new("proc-exit");
    let missing_proc = fixture.path().join("missing-proc");
    let profile = Path::new("/tmp/da-chrome-profile-42-0");
    assert_eq!(
        proc_pid_exists_for_profile(&missing_proc, 123, profile),
        None
    );

    let proc_root = fixture.path().join("proc");
    fs::create_dir_all(&proc_root).expect("create proc root");
    assert_eq!(
        proc_pid_exists_for_profile(&proc_root, 123, profile),
        Some(Some(false))
    );

    let pid_dir = proc_root.join("123");
    fs::create_dir_all(&pid_dir).expect("create pid dir");
    // Live matching cmdline -> Some(Some(true))
    fs::write(
        pid_dir.join("cmdline"),
        b"/opt/google/chrome/chrome\0--user-data-dir=/tmp/da-chrome-profile-42-0\0",
    )
    .expect("write matching cmdline");
    assert_eq!(
        proc_pid_exists_for_profile(&proc_root, 123, profile),
        Some(Some(true))
    );

    // Empty cmdline while state is 'S' (still in kernel do_exit teardown) -> Some(Some(true))
    fs::write(pid_dir.join("cmdline"), b"").expect("write empty cmdline");
    fs::write(pid_dir.join("stat"), "123 (chrome) S 1 123 123 0 -1 0\n").expect("write S stat");
    assert_eq!(
        proc_pid_exists_for_profile(&proc_root, 123, profile),
        Some(Some(true))
    );

    // Empty cmdline while state is 'Z' (zombie) -> Some(Some(false))
    fs::write(pid_dir.join("stat"), "123 (chrome) Z 1 123 123 0 -1 0\n").expect("write Z stat");
    assert_eq!(
        proc_pid_exists_for_profile(&proc_root, 123, profile),
        Some(Some(false))
    );

    // Recycled PID with non-empty unrelated cmdline -> Some(Some(false))
    fs::write(pid_dir.join("cmdline"), b"/usr/bin/sleep\x0030\0").expect("write unrelated cmdline");
    assert_eq!(
        proc_pid_exists_for_profile(&proc_root, 123, profile),
        Some(Some(false))
    );
}

#[test]
fn scan_proc_profile_pids_finds_live_owned_processes_and_skips_zombies_and_self() {
    let fixture = IsolatedProfileFixture::new("proc-scan");
    let missing = fixture.path().join("no-proc");
    let profile = Path::new("/tmp/da-chrome-profile-42-0");
    assert_eq!(
        scan_proc_profile_pids(&missing, profile, 999).expect("missing proc"),
        None
    );

    let proc_root = fixture.path().join("proc");
    fs::create_dir_all(proc_root.join("101")).unwrap();
    fs::write(proc_root.join("101/stat"), "101 (chrome) S 1 101 101\n").unwrap();
    fs::write(
        proc_root.join("101/cmdline"),
        b"/opt/google/chrome/chrome\0--user-data-dir=/tmp/da-chrome-profile-42-0\0",
    )
    .unwrap();

    fs::create_dir_all(proc_root.join("102")).unwrap();
    fs::write(proc_root.join("102/stat"), "102 (chrome) S 101 101 101\n").unwrap();
    fs::write(
        proc_root.join("102/cmdline"),
        b"/opt/google/chrome/chrome\0--type=utility\0--user-data-dir=/tmp/da-chrome-profile-42-0\0",
    )
    .unwrap();

    // Zombie matching profile must be skipped.
    fs::create_dir_all(proc_root.join("103")).unwrap();
    fs::write(proc_root.join("103/stat"), "103 (chrome) Z 1 101 101\n").unwrap();
    fs::write(
        proc_root.join("103/cmdline"),
        b"/opt/google/chrome/chrome\0--user-data-dir=/tmp/da-chrome-profile-42-0\0",
    )
    .unwrap();

    // Prefix-extended profile must not match.
    fs::create_dir_all(proc_root.join("104")).unwrap();
    fs::write(proc_root.join("104/stat"), "104 (chrome) S 1 104 104\n").unwrap();
    fs::write(
        proc_root.join("104/cmdline"),
        b"/opt/google/chrome/chrome\0--user-data-dir=/tmp/da-chrome-profile-42-00\0",
    )
    .unwrap();

    // Self pid must be skipped.
    fs::create_dir_all(proc_root.join("999")).unwrap();
    fs::write(proc_root.join("999/stat"), "999 (da) R 1 999 999\n").unwrap();
    fs::write(
        proc_root.join("999/cmdline"),
        b"da\0--user-data-dir=/tmp/da-chrome-profile-42-0\0",
    )
    .unwrap();

    let found = scan_proc_profile_pids(&proc_root, profile, 999)
        .expect("scan proc")
        .expect("proc exists");
    assert_eq!(found, vec![101, 102]);
}

#[test]
fn unix_ps_parsers_filter_zombies_self_and_match_profile() {
    let profile = Path::new("/tmp/da-chrome-profile-42-0");
    assert_eq!(
        parse_ps_stat_and_args("  Ss   /Applications/Google Chrome --user-data-dir=x "),
        Some(("Ss", "/Applications/Google Chrome --user-data-dir=x "))
    );
    assert_eq!(parse_ps_stat_and_args("Z"), Some(("Z", "")));

    let ps_all = "\
  101 S    /usr/bin/chrome --user-data-dir=/tmp/da-chrome-profile-42-0 --headless=new\n\
  102 S    /usr/bin/chrome --type=gpu --user-data-dir=/tmp/da-chrome-profile-42-0\n\
  103 Z+   /usr/bin/chrome --user-data-dir=/tmp/da-chrome-profile-42-0\n\
  104 S    /usr/bin/chrome --user-data-dir=/tmp/da-chrome-profile-42-00\n\
  999 R    da --user-data-dir=/tmp/da-chrome-profile-42-0\n";
    assert_eq!(parse_ps_profile_pids(ps_all, profile, 999), vec![101, 102]);
}

#[test]
fn collect_matching_windows_pids_filters_self_matches_exact_profile_and_fails_closed() {
    let profile = Path::new(r"G:\Temp\da-chrome-profile-42-0");
    let a = vec![
        OsString::from(r"C:\Program Files\Google\Chrome\chrome.exe"),
        OsString::from(r"--user-data-dir=G:\Temp\da-chrome-profile-42-0"),
    ];
    let b = vec![
        OsString::from(r"C:\Program Files\Google\Chrome\chrome.exe"),
        OsString::from("--type=utility"),
        OsString::from(r"--user-data-dir=G:\Temp\da-chrome-profile-42-0"),
    ];
    let c = vec![
        OsString::from(r"C:\Program Files\Google\Chrome\chrome.exe"),
        OsString::from(r"--user-data-dir=G:\Temp\da-chrome-profile-42-00"),
    ];
    let self_args = vec![
        OsString::from("da.exe"),
        OsString::from(r"--user-data-dir=G:\Temp\da-chrome-profile-42-0"),
    ];
    let entries: Vec<(u32, &[OsString])> = vec![
        (0, a.as_slice()),
        (102, b.as_slice()),
        (101, a.as_slice()),
        (102, b.as_slice()),
        (103, c.as_slice()),
        (999, self_args.as_slice()),
    ];
    assert_eq!(
        collect_matching_windows_pids(999, true, entries.iter().copied(), profile)
            .expect("healthy snapshot must return matching pids"),
        vec![101, 102]
    );
    let err = collect_matching_windows_pids(999, false, entries, profile)
        .expect_err("missing self sentinel must fail closed");
    assert!(
        err.contains("could not inspect running processes"),
        "unexpected error: {err}"
    );
}

#[cfg(windows)]
#[test]
fn windows_sysinfo_probes_inspect_self_and_child_profile() {
    assert_eq!(windows_pid_exists(std::process::id()), Some(true));
    assert_eq!(windows_pid_exists(u32::MAX), Some(false));

    let profile = create_profile().expect("create temp profile");
    let other_profile = create_profile().expect("create unrelated temp profile");
    let mut child = spawn_sleeping_process_for_profile(Some(&profile));
    let pid = child.id();

    // Wait briefly for the spawned helper to become visible to Win32 process queries.
    let mut matched = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if windows_pid_matches_profile(pid, &profile) == PidProfileMatch::Matches {
            matched = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(matched, "expected sysinfo to match spawned child pid {pid}");
    assert_eq!(
        windows_pid_matches_profile(pid, &other_profile),
        PidProfileMatch::DoesNotMatch
    );
    assert_eq!(
        find_profile_pids_windows(&profile).expect("scan matching profile"),
        vec![pid]
    );
    assert!(
        find_profile_pids_windows(&other_profile)
            .expect("scan unrelated profile")
            .is_empty()
    );

    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(windows_pid_exists(pid), Some(false));
    assert_eq!(
        windows_pid_matches_profile(pid, &profile),
        PidProfileMatch::DoesNotMatch
    );
    let _ = fs::remove_dir_all(&profile);
    let _ = fs::remove_dir_all(&other_profile);
}

#[test]
fn abort_removes_profile_without_waiting_for_exit_timeout() {
    let profile = create_profile().expect("must create temporary profile");
    fs::write(profile.join("marker.txt"), b"temp").expect("must write marker");
    let launched = Launched {
        child: None,
        detached_pid: None,
        profile: Some(profile.clone()),
        profile_name: None,
        profile_lock: None,
        port: 0,
        websocket_url: String::new(),
    };
    let started = Instant::now();
    launched.abort().expect("abort must remove profile");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "abort must not sleep EXIT_TIMEOUT"
    );
    assert!(!profile.exists(), "abort must remove profile directory");
}

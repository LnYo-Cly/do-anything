//! Detached browser processes that survive across CLI calls.

use super::*;

/// Metadata describing a detached Chrome process that survives across CLI calls.
pub struct DetachedProcess {
    pub pid: u32,
    pub profile: PathBuf,
    pub profile_name: Option<String>,
    pub port: u16,
    pub websocket_url: String,
}

/// Ensures a detached browser process is terminated and its temporary profile
/// directory is removed.
///
/// When `port` is no longer listening (because `Browser.close` closed the
/// socket first, the handle's port is stale, or the browser crashed), any live
/// process at `pid` is still verified against `profile` before termination so
/// a recycled PID belonging to an unrelated process is left untouched.
pub fn dispose_detached(
    pid: Option<u32>,
    port: Option<u16>,
    profile: Option<&Path>,
) -> Result<(), String> {
    dispose_detached_with(pid, port, profile, EXIT_TIMEOUT)
}

/// Ensures a detached browser process using a named persistent profile is
/// terminated and its profile lock is released without deleting the directory.
pub fn dispose_detached_named(
    pid: Option<u32>,
    port: Option<u16>,
    profile: Option<&Path>,
    profile_name: &str,
) -> Result<(), String> {
    dispose_detached_named_with(pid, port, profile, profile_name, EXIT_TIMEOUT)
}

/// Named-profile disposal with an explicit wait, so a failed launch can abort
/// without waiting `EXIT_TIMEOUT`.
pub fn dispose_detached_named_with(
    pid: Option<u32>,
    port: Option<u16>,
    profile: Option<&Path>,
    profile_name: &str,
    exit_timeout: Duration,
) -> Result<(), String> {
    let result = dispose_detached_with_validator(
        pid,
        port,
        profile,
        |path| validate_named_profile_path(path, profile_name),
        exit_timeout,
        default_grace_window(),
        is_port_listening,
        read_profile_devtools_port,
        default_pid_exists,
        pid_matches_profile,
        default_find_profile_pids,
        force_kill_pid,
        |_| Ok(()),
    );
    if result.is_ok()
        && let Some(path) = profile
    {
        release_detached_profile_lock(path, profile_name);
    }
    result
}

pub(crate) fn dispose_detached_with(
    pid: Option<u32>,
    port: Option<u16>,
    profile: Option<&Path>,
    exit_timeout: Duration,
) -> Result<(), String> {
    dispose_detached_with_ops(
        pid,
        port,
        profile,
        &std::env::temp_dir(),
        exit_timeout,
        default_grace_window(),
        is_port_listening,
        read_profile_devtools_port,
        default_pid_exists,
        pid_matches_profile,
        default_find_profile_pids,
        force_kill_pid,
        remove_profile,
    )
}

/// [`dispose_detached_with`] with termination injected so a test can prove that
/// a failing or non-zero kill reaches the caller instead of being swallowed.
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "test seam for termination error propagation")
)]
pub(crate) fn dispose_detached_with_kill<K>(
    pid: Option<u32>,
    port: Option<u16>,
    profile: Option<&Path>,
    exit_timeout: Duration,
    kill: K,
) -> Result<(), String>
where
    K: FnMut(u32, Option<&Path>) -> Result<(), String>,
{
    dispose_detached_with_ops(
        pid,
        port,
        profile,
        &std::env::temp_dir(),
        exit_timeout,
        default_grace_window(),
        is_port_listening,
        read_profile_devtools_port,
        default_pid_exists,
        pid_matches_profile,
        default_find_profile_pids,
        kill,
        remove_profile,
    )
}

pub(crate) fn default_grace_window() -> Duration {
    #[cfg(windows)]
    {
        Duration::from_millis(250)
    }
    #[cfg(unix)]
    {
        Duration::from_millis(500)
    }
    #[cfg(not(any(windows, unix)))]
    {
        Duration::ZERO
    }
}

pub(crate) fn default_pid_exists(pid: u32) -> Option<bool> {
    #[cfg(windows)]
    {
        windows_pid_exists(pid)
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        None
    }
}

pub(crate) fn read_profile_devtools_port(profile: &Path) -> Option<u16> {
    let port_file = profile.join("DevToolsActivePort");
    let meta = fs::symlink_metadata(&port_file).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let text = fs::read_to_string(&port_file).ok()?;
    parse_devtools_active_port(&text).map(|(port, _)| port)
}

#[cfg(any(unix, test))]
pub(crate) fn parse_singleton_lock_target(target: &str) -> Option<u32> {
    let (_, pid_str) = target.trim().rsplit_once('-')?;
    let pid = pid_str.parse::<u32>().ok()?;
    (pid > 0).then_some(pid)
}

#[cfg(unix)]
pub(crate) fn read_singleton_lock_pid(profile: &Path) -> Option<u32> {
    let target = fs::read_link(profile.join("SingletonLock")).ok()?;
    parse_singleton_lock_target(target.to_str()?)
}

pub(crate) fn resolve_detached_browser_pid(spawned_pid: u32, profile: &Path) -> u32 {
    #[cfg(unix)]
    {
        if let Some(lock_pid) = read_singleton_lock_pid(profile)
            && lock_pid != spawned_pid
            && pid_matches_profile(lock_pid, profile) == PidProfileMatch::Matches
        {
            return lock_pid;
        }
        spawned_pid
    }
    #[cfg(not(unix))]
    {
        let _ = profile;
        spawned_pid
    }
}

pub(crate) fn default_find_profile_pids(profile: &Path) -> Result<Vec<u32>, String> {
    #[cfg(unix)]
    {
        find_profile_pids_unix(profile)
    }
    #[cfg(windows)]
    {
        find_profile_pids_windows(profile)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = profile;
        Ok(Vec::new())
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal callback seam for pure unit tests without touching real processes or disk"
)]
pub(crate) fn dispose_detached_with_ops<P, Dp, E, V, Fp, K, R>(
    pid: Option<u32>,
    port: Option<u16>,
    profile: Option<&Path>,
    temp_root: &Path,
    exit_timeout: Duration,
    grace_window: Duration,
    port_listening: P,
    read_profile_port: Dp,
    pid_exists: E,
    verify: V,
    find_profile_pids: Fp,
    kill: K,
    remove_dir: R,
) -> Result<(), String>
where
    P: FnMut(u16) -> bool,
    Dp: FnMut(&Path) -> Option<u16>,
    E: FnMut(u32) -> Option<bool>,
    V: FnMut(u32, &Path) -> PidProfileMatch,
    Fp: FnMut(&Path) -> Result<Vec<u32>, String>,
    K: FnMut(u32, Option<&Path>) -> Result<(), String>,
    R: FnMut(&Path) -> Result<(), String>,
{
    dispose_detached_with_validator(
        pid,
        port,
        profile,
        |path| validate_owned_profile_in(path, temp_root),
        exit_timeout,
        grace_window,
        port_listening,
        read_profile_port,
        pid_exists,
        verify,
        find_profile_pids,
        kill,
        remove_dir,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal callback seam shared between temporary and named persistent profile cleanup"
)]
pub(crate) fn dispose_detached_with_validator<Val, P, Dp, E, V, Fp, K, R>(
    pid: Option<u32>,
    port: Option<u16>,
    profile: Option<&Path>,
    validate_profile: Val,
    exit_timeout: Duration,
    grace_window: Duration,
    mut port_listening: P,
    mut read_profile_port: Dp,
    mut pid_exists: E,
    mut verify: V,
    mut find_profile_pids: Fp,
    mut kill: K,
    mut remove_dir: R,
) -> Result<(), String>
where
    Val: FnOnce(&Path) -> Result<(), String>,
    P: FnMut(u16) -> bool,
    Dp: FnMut(&Path) -> Option<u16>,
    E: FnMut(u32) -> Option<bool>,
    V: FnMut(u32, &Path) -> PidProfileMatch,
    Fp: FnMut(&Path) -> Result<Vec<u32>, String>,
    K: FnMut(u32, Option<&Path>) -> Result<(), String>,
    R: FnMut(&Path) -> Result<(), String>,
{
    let Some(profile) = profile else {
        return Err(match pid {
            Some(pid) => format!(
                "could not verify or terminate browser pid {pid}: the session handle has no profile path"
            ),
            None => "could not verify detached browser: the session handle has no profile path"
                .to_string(),
        });
    };
    validate_profile(profile)?;
    if pid == Some(0) {
        return Err("could not verify or terminate browser pid 0: invalid pid".to_string());
    }

    let mut errors = Vec::new();
    let deadline = Instant::now() + exit_timeout;

    let mut handle_port_open = port.is_some_and(&mut port_listening);
    if let Some(port) = port
        && handle_port_open
    {
        while port_listening(port) && Instant::now() < deadline {
            thread::sleep(POLL_INTERVAL);
        }
        handle_port_open = port_listening(port);
    }

    let profile_port = read_profile_port(profile).filter(|p| Some(*p) != port);
    let profile_port_open = profile_port.is_some_and(&mut port_listening);
    let any_port_open = handle_port_open || profile_port_open;

    let mut kill_attempted = false;
    let mut ownership_confirmed = false;
    let mut killed_primary_pid = None;
    match pid {
        Some(pid) if any_port_open => match verify(pid, profile) {
            PidProfileMatch::Matches => {
                ownership_confirmed = true;
                kill_attempted = true;
                killed_primary_pid = Some(pid);
                if let Err(err) = kill(pid, Some(profile)) {
                    errors.push(err);
                }
            }
            PidProfileMatch::Unknown => {
                errors.push(format!(
                    "could not verify command line for browser pid {pid} before termination"
                ));
            }
            PidProfileMatch::DoesNotMatch => {
                errors.push(format!(
                    "could not confirm ownership of browser pid {pid} for listening debug port"
                ));
            }
        },
        Some(pid) => {
            let outcome = ensure_profile_process_stopped_with(
                pid,
                profile,
                grace_window,
                &mut errors,
                &mut pid_exists,
                &mut verify,
                &mut kill,
            );
            ownership_confirmed = outcome.ownership_confirmed;
            kill_attempted = outcome.kill_attempted;
            if outcome.kill_attempted {
                killed_primary_pid = Some(pid);
            }
        }
        None => {
            errors.push("could not confirm browser process ownership: missing pid".to_string());
        }
    }

    if ownership_confirmed {
        cleanup_remaining_profile_pids(
            profile,
            exit_timeout,
            grace_window,
            killed_primary_pid,
            &mut kill_attempted,
            &mut errors,
            &mut find_profile_pids,
            &mut kill,
        );
    } else if errors.is_empty() {
        verify_no_unconfirmed_profile_pids(
            profile,
            grace_window,
            &mut errors,
            &mut find_profile_pids,
        );
    }

    let settle_window = if kill_attempted || ownership_confirmed {
        exit_timeout.min(Duration::from_secs(2))
    } else {
        Duration::ZERO
    };
    let mut tracked_ports = Vec::new();
    if let Some(p) = port {
        tracked_ports.push(p);
    }
    if let Some(p) = profile_port
        && !tracked_ports.contains(&p)
    {
        tracked_ports.push(p);
    }
    for tracked_port in tracked_ports {
        if port_listening(tracked_port) && !settle_window.is_zero() {
            let socket_deadline = Instant::now() + settle_window;
            let mut swept_during_settle = false;
            while port_listening(tracked_port) && Instant::now() < socket_deadline {
                thread::sleep(POLL_INTERVAL);
                if port_listening(tracked_port) && ownership_confirmed && !swept_during_settle {
                    swept_during_settle = true;
                    cleanup_remaining_profile_pids(
                        profile,
                        Duration::ZERO,
                        Duration::ZERO,
                        killed_primary_pid,
                        &mut kill_attempted,
                        &mut errors,
                        &mut find_profile_pids,
                        &mut kill,
                    );
                }
            }
        }
        if port_listening(tracked_port) {
            errors.push(format!(
                "browser debug port {tracked_port} is still listening after cleanup"
            ));
        }
    }

    if errors.is_empty()
        && let Some(pid) = pid
        && let Err(err) = remove_dir(profile)
    {
        match verify(pid, profile) {
            PidProfileMatch::Matches => {
                if let Err(kill_err) = kill(pid, Some(profile)) {
                    errors.push(kill_err);
                }
                cleanup_remaining_profile_pids(
                    profile,
                    exit_timeout,
                    Duration::ZERO,
                    Some(pid),
                    &mut kill_attempted,
                    &mut errors,
                    &mut find_profile_pids,
                    &mut kill,
                );
                if errors.is_empty()
                    && let Err(retry_err) = remove_dir(profile)
                {
                    errors.push(retry_err);
                }
            }
            PidProfileMatch::Unknown => {
                errors.push(format!(
                    "could not verify command line for browser pid {pid} before cleanup retry"
                ));
                errors.push(err);
            }
            PidProfileMatch::DoesNotMatch => {
                errors.push(err);
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

pub(crate) fn poll_remaining_profile_pids<Fp>(
    profile: &Path,
    settle_window: Duration,
    skip_pid: Option<u32>,
    errors: &mut Vec<String>,
    find_profile_pids: &mut Fp,
) -> Option<Vec<u32>>
where
    Fp: FnMut(&Path) -> Result<Vec<u32>, String>,
{
    let mut read_filtered = || match find_profile_pids(profile) {
        Ok(pids) => Ok(pids
            .into_iter()
            .filter(|candidate| Some(*candidate) != skip_pid)
            .collect::<Vec<_>>()),
        Err(err) => {
            errors.push(err);
            Err(())
        }
    };
    let mut remaining = read_filtered().ok()?;
    if !remaining.is_empty() && !settle_window.is_zero() {
        let settle = Instant::now() + settle_window;
        while !remaining.is_empty() && Instant::now() < settle {
            thread::sleep(POLL_INTERVAL);
            remaining = read_filtered().ok()?;
        }
    }
    Some(remaining)
}

#[allow(
    clippy::too_many_arguments,
    reason = "shared helper for bounded profile-owned process cleanup after pid ownership is confirmed"
)]
pub(crate) fn cleanup_remaining_profile_pids<Fp, K>(
    profile: &Path,
    exit_timeout: Duration,
    grace_window: Duration,
    skip_pid: Option<u32>,
    kill_attempted: &mut bool,
    errors: &mut Vec<String>,
    find_profile_pids: &mut Fp,
    kill: &mut K,
) where
    Fp: FnMut(&Path) -> Result<Vec<u32>, String>,
    K: FnMut(u32, Option<&Path>) -> Result<(), String>,
{
    let settle_window = if *kill_attempted {
        Duration::ZERO
    } else {
        grace_window.min(Duration::from_millis(300))
    };
    let Some(targets) =
        poll_remaining_profile_pids(profile, settle_window, skip_pid, errors, find_profile_pids)
    else {
        return;
    };
    if targets.is_empty() {
        return;
    }

    for extra_pid in &targets {
        *kill_attempted = true;
        if let Err(err) = kill(*extra_pid, Some(profile)) {
            errors.push(err);
        }
    }

    let wait_budget = exit_timeout.min(Duration::from_secs(1));
    let Some(surviving) =
        poll_remaining_profile_pids(profile, wait_budget, skip_pid, errors, find_profile_pids)
    else {
        return;
    };
    if !surviving.is_empty() {
        errors.push(format!(
            "browser process(es) {:?} for temporary profile `{}` are still running after cleanup",
            surviving,
            profile.display()
        ));
    }
}

pub(crate) fn verify_no_unconfirmed_profile_pids<Fp>(
    profile: &Path,
    grace_window: Duration,
    errors: &mut Vec<String>,
    find_profile_pids: &mut Fp,
) where
    Fp: FnMut(&Path) -> Result<Vec<u32>, String>,
{
    let Some(remaining) =
        poll_remaining_profile_pids(profile, grace_window, None, errors, find_profile_pids)
    else {
        return;
    };
    if !remaining.is_empty() {
        errors.push(format!(
            "could not confirm browser process ownership while process(es) {:?} for temporary profile `{}` remain active",
            remaining,
            profile.display()
        ));
    }
}

pub(crate) fn verify_launched_process_before_close(
    pid: u32,
    port: u16,
    profile: &Path,
) -> Result<bool, String> {
    verify_launched_process_before_close_with(
        pid,
        port,
        profile,
        &std::env::temp_dir(),
        pid_matches_profile,
        is_port_listening,
    )
}

pub(crate) fn verify_named_process_before_close(
    pid: u32,
    port: u16,
    profile: &Path,
    profile_name: &str,
) -> Result<bool, String> {
    verify_process_before_close_with_validator(
        pid,
        port,
        profile,
        |path| validate_named_profile_path(path, profile_name),
        pid_matches_profile,
        is_port_listening,
    )
}

pub(crate) fn verify_launched_process_before_close_with<V, P>(
    pid: u32,
    port: u16,
    profile: &Path,
    temp_root: &Path,
    verify: V,
    port_open: P,
) -> Result<bool, String>
where
    V: FnMut(u32, &Path) -> PidProfileMatch,
    P: FnMut(u16) -> bool,
{
    verify_process_before_close_with_validator(
        pid,
        port,
        profile,
        |path| validate_owned_profile_in(path, temp_root),
        verify,
        port_open,
    )
}

pub(crate) fn verify_process_before_close_with_validator<Val, V, P>(
    pid: u32,
    port: u16,
    profile: &Path,
    validate_profile: Val,
    mut verify: V,
    mut port_open: P,
) -> Result<bool, String>
where
    Val: FnOnce(&Path) -> Result<(), String>,
    V: FnMut(u32, &Path) -> PidProfileMatch,
    P: FnMut(u16) -> bool,
{
    if pid == 0 {
        return Err("could not verify browser pid 0 before closing".to_string());
    }
    validate_profile(profile)?;
    match verify(pid, profile) {
        PidProfileMatch::Matches => Ok(true),
        PidProfileMatch::Unknown => Err(format!(
            "could not verify command line for browser pid {pid} before closing port {port}"
        )),
        PidProfileMatch::DoesNotMatch => {
            if port_open(port) {
                Err(format!(
                    "refusing to close browser on port {port}: pid {pid} does not match temporary profile `{}`",
                    profile.display()
                ))
            } else {
                Ok(false)
            }
        }
    }
}

pub(crate) fn configure_detached(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }
}

pub(crate) fn is_port_listening(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok()
}

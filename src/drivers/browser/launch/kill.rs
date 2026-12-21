//! Stopping an owned browser process, with ownership checks.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PidProfileMatch {
    Matches,
    DoesNotMatch,
    Unknown,
}

pub(crate) struct StopCheckOutcome {
    pub(crate) ownership_confirmed: bool,
    pub(crate) kill_attempted: bool,
}

/// Checks whether a process `pid` is still alive and owns `--user-data-dir=<profile>`
/// after its debug port stopped listening, allowing a short grace window for a
/// clean post-`Browser.close` exit before force-killing.
pub(crate) fn ensure_profile_process_stopped_with<E, V, K>(
    pid: u32,
    profile: &Path,
    grace_window: Duration,
    errors: &mut Vec<String>,
    pid_exists: &mut E,
    verify: &mut V,
    kill: &mut K,
) -> StopCheckOutcome
where
    E: FnMut(u32) -> Option<bool>,
    V: FnMut(u32, &Path) -> PidProfileMatch,
    K: FnMut(u32, Option<&Path>) -> Result<(), String>,
{
    #[cfg(windows)]
    {
        match pid_exists(pid) {
            Some(false) => {
                return StopCheckOutcome {
                    ownership_confirmed: false,
                    kill_attempted: false,
                };
            }
            // Give a closing browser a brief window to exit cleanly after closing
            // its debug port, polling so we return immediately once it exits.
            Some(true) if !grace_window.is_zero() => {
                let grace_deadline = Instant::now() + grace_window;
                loop {
                    let remaining = grace_deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    thread::sleep(POLL_INTERVAL.min(remaining));
                    match pid_exists(pid) {
                        Some(false) => {
                            return StopCheckOutcome {
                                ownership_confirmed: false,
                                kill_attempted: false,
                            };
                        }
                        Some(true) => {}
                        None => break,
                    }
                }
            }
            Some(true) | None => {}
        }
        match verify(pid, profile) {
            PidProfileMatch::DoesNotMatch => StopCheckOutcome {
                ownership_confirmed: false,
                kill_attempted: false,
            },
            PidProfileMatch::Matches => {
                if let Err(err) = kill(pid, Some(profile)) {
                    errors.push(err);
                }
                StopCheckOutcome {
                    ownership_confirmed: true,
                    kill_attempted: true,
                }
            }
            PidProfileMatch::Unknown => {
                errors.push(format!(
                    "could not verify command line for surviving browser pid {pid}"
                ));
                StopCheckOutcome {
                    ownership_confirmed: false,
                    kill_attempted: false,
                }
            }
        }
    }
    #[cfg(unix)]
    {
        let _ = pid_exists;
        match verify(pid, profile) {
            PidProfileMatch::DoesNotMatch => {
                return StopCheckOutcome {
                    ownership_confirmed: false,
                    kill_attempted: false,
                };
            }
            PidProfileMatch::Unknown => {
                errors.push(format!(
                    "could not verify command line for surviving browser pid {pid}"
                ));
                return StopCheckOutcome {
                    ownership_confirmed: false,
                    kill_attempted: false,
                };
            }
            PidProfileMatch::Matches => {}
        }
        let grace_deadline = Instant::now() + grace_window;
        while Instant::now() < grace_deadline {
            thread::sleep(Duration::from_millis(50));
            match verify(pid, profile) {
                PidProfileMatch::DoesNotMatch => {
                    return StopCheckOutcome {
                        ownership_confirmed: true,
                        kill_attempted: false,
                    };
                }
                PidProfileMatch::Matches => {}
                PidProfileMatch::Unknown => {
                    errors.push(format!(
                        "could not verify command line for surviving browser pid {pid}"
                    ));
                    return StopCheckOutcome {
                        ownership_confirmed: true,
                        kill_attempted: false,
                    };
                }
            }
        }
        if let Err(err) = kill(pid, Some(profile)) {
            errors.push(err);
        }
        StopCheckOutcome {
            ownership_confirmed: true,
            kill_attempted: true,
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (pid, profile, grace_window, errors, pid_exists, verify, kill);
        StopCheckOutcome {
            ownership_confirmed: false,
            kill_attempted: false,
        }
    }
}

pub(crate) fn kill_process(pid: u32, profile: Option<&Path>) -> Result<(), String> {
    kill_process_with_validator(
        pid,
        profile,
        |path| validate_owned_profile_in(path, &std::env::temp_dir()),
        pid_matches_profile,
        force_kill_pid,
    )
}

pub(crate) fn kill_named_process(pid: u32, profile: &Path, name: &str) -> Result<(), String> {
    kill_process_with_validator(
        pid,
        Some(profile),
        |path| validate_named_profile_path(path, name),
        pid_matches_profile,
        force_kill_pid,
    )
}

/// [`kill_process`] with ownership verification and termination injected.
///
/// The real [`pid_matches_profile`] refuses to signal a pid whose command line
/// does not name `profile`; that is what keeps a recycled pid safe. This seam
/// exists so a test can prove both halves of that contract without depending on
/// the host having a kill utility that fails on demand.
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "test seam for ownership verification")
)]
pub(crate) fn kill_process_with<V, K>(
    pid: u32,
    profile: Option<&Path>,
    verify: V,
    kill: K,
) -> Result<(), String>
where
    V: FnMut(u32, &Path) -> PidProfileMatch,
    K: FnMut(u32, Option<&Path>) -> Result<(), String>,
{
    kill_process_with_validator(
        pid,
        profile,
        |path| validate_owned_profile_in(path, &std::env::temp_dir()),
        verify,
        kill,
    )
}

#[cfg_attr(not(test), allow(dead_code, reason = "used by kill_process_in tests"))]
pub(crate) fn kill_process_in<V, K>(
    pid: u32,
    profile: Option<&Path>,
    temp_root: &Path,
    verify: V,
    kill: K,
) -> Result<(), String>
where
    V: FnMut(u32, &Path) -> PidProfileMatch,
    K: FnMut(u32, Option<&Path>) -> Result<(), String>,
{
    kill_process_with_validator(
        pid,
        profile,
        |path| validate_owned_profile_in(path, temp_root),
        verify,
        kill,
    )
}

pub(crate) fn kill_process_with_validator<Val, V, K>(
    pid: u32,
    profile: Option<&Path>,
    validate_profile: Val,
    mut verify: V,
    mut kill: K,
) -> Result<(), String>
where
    Val: FnOnce(&Path) -> Result<(), String>,
    V: FnMut(u32, &Path) -> PidProfileMatch,
    K: FnMut(u32, Option<&Path>) -> Result<(), String>,
{
    if pid == 0 {
        return Err("could not terminate browser pid 0: invalid pid".to_string());
    }
    let Some(profile) = profile else {
        return Err(format!(
            "could not verify or terminate browser pid {pid}: the session handle has no profile path"
        ));
    };
    validate_profile(profile)?;
    match verify(pid, profile) {
        PidProfileMatch::Matches => {}
        PidProfileMatch::DoesNotMatch => return Ok(()),
        PidProfileMatch::Unknown => {
            return Err(format!(
                "could not verify command line for browser pid {pid} before termination"
            ));
        }
    }
    kill(pid, Some(profile))
}

pub(crate) fn force_kill_pid(pid: u32, profile: Option<&Path>) -> Result<(), String> {
    #[cfg(windows)]
    {
        force_kill_with(
            pid,
            profile,
            Duration::from_secs(10),
            run_windows_taskkill,
            windows_pid_exists,
            pid_matches_profile,
        )
    }
    #[cfg(unix)]
    {
        force_kill_with(
            pid,
            profile,
            Duration::from_secs(2),
            run_unix_kill,
            unix_pid_exists_for_profile,
        )
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (pid, profile);
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) fn run_windows_taskkill(args: &[&str]) -> std::io::Result<std::process::ExitStatus> {
    let taskkill = windows_system_tool(&["taskkill.exe"], "taskkill");
    Command::new(taskkill)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
}

/// How often the ownership probe is retried after `taskkill` before the
/// termination is reported as unverified.
#[cfg(any(windows, test))]
pub(crate) const OWNERSHIP_PROBE_ATTEMPTS: usize = 3;

/// Pause between ownership probes when the previous one was inconclusive.
#[cfg(any(windows, test))]
pub(crate) const OWNERSHIP_PROBE_INTERVAL: Duration = Duration::from_millis(150);

/// Resolves a pid's ownership after `taskkill`, retrying a probe that could not
/// read the command line (a transient OS process-inspection failure under load).
///
/// A definitive [`PidProfileMatch::DoesNotMatch`] proves the recorded pid now
/// belongs to another process, so the browser that owned the profile is gone.
/// An ownership that stays [`PidProfileMatch::Unknown`] is returned as such so
/// the caller can stay fail-closed.
#[cfg(windows)]
pub(crate) fn settle_pid_profile_match(
    pid: u32,
    profile: &Path,
    verify: &mut impl FnMut(u32, &Path) -> PidProfileMatch,
) -> PidProfileMatch {
    settle_pid_profile_match_with(pid, profile, verify, thread::sleep)
}

#[cfg(any(windows, test))]
pub(crate) fn settle_pid_profile_match_with(
    pid: u32,
    profile: &Path,
    verify: &mut impl FnMut(u32, &Path) -> PidProfileMatch,
    mut sleep: impl FnMut(Duration),
) -> PidProfileMatch {
    let mut last = PidProfileMatch::Unknown;
    for attempt in 0..OWNERSHIP_PROBE_ATTEMPTS {
        last = verify(pid, profile);
        if last != PidProfileMatch::Unknown {
            return last;
        }
        if attempt + 1 < OWNERSHIP_PROBE_ATTEMPTS {
            sleep(OWNERSHIP_PROBE_INTERVAL);
        }
    }
    last
}

/// Polls `pid_exists` up to `timeout`, returning early once the pid is gone.
#[cfg(windows)]
pub(crate) fn poll_pid_exit<E>(pid: u32, timeout: Duration, pid_exists: &mut E) -> Option<bool>
where
    E: FnMut(u32) -> Option<bool>,
{
    let deadline = Instant::now() + timeout;
    loop {
        match pid_exists(pid) {
            Some(false) => return Some(false),
            Some(true) if Instant::now() < deadline => thread::sleep(POLL_INTERVAL),
            other => return other,
        }
    }
}

#[cfg(windows)]
pub(crate) fn force_kill_with<R, E, V>(
    pid: u32,
    profile: Option<&Path>,
    wait_timeout: Duration,
    mut run_taskkill: R,
    mut pid_exists: E,
    mut verify: V,
) -> Result<(), String>
where
    R: FnMut(&[&str]) -> std::io::Result<std::process::ExitStatus>,
    E: FnMut(u32) -> Option<bool>,
    V: FnMut(u32, &Path) -> PidProfileMatch,
{
    let pid_str = pid.to_string();
    let status = run_taskkill(&["/PID", &pid_str, "/T", "/F"])
        .map_err(|error| format!("could not terminate browser pid {pid}: {error}"))?;

    // Do not trust `taskkill` exit 128 without probing: a `/T` tree walk can
    // report "process not found" when a child exits mid-walk while the root
    // browser still runs or Windows has already reused the pid.
    // Poll until the pid disappears or the deadline passes, then let the
    // command-line ownership probe decide whether it is still our browser.
    match poll_pid_exit(pid, wait_timeout, &mut pid_exists) {
        Some(false) => Ok(()),
        Some(true) => {
            let Some(path) = profile else {
                return Err(format!(
                    "could not verify whether browser pid {pid} exited after taskkill (`{status}`): the handle has no profile path"
                ));
            };
            match settle_pid_profile_match(pid, path, &mut verify) {
                // A recycled pid now belongs to an unrelated process; the
                // browser that owned this profile is gone.
                PidProfileMatch::DoesNotMatch => Ok(()),
                PidProfileMatch::Unknown => Err(format!(
                    "could not verify whether browser pid {pid} exited after taskkill (`{status}`): its command line could not be read"
                )),
                PidProfileMatch::Matches => retry_kill_owned_process(
                    pid,
                    path,
                    wait_timeout,
                    &status,
                    &mut run_taskkill,
                    &mut pid_exists,
                    &mut verify,
                ),
            }
        }
        None => {
            if status.success() {
                Ok(())
            } else {
                Err(format!(
                    "could not terminate browser pid {pid} (taskkill exited with {status})"
                ))
            }
        }
    }
}

/// Terminates a pid that still matches the recorded profile after the first
/// `taskkill`, bounded to one extra attempt and a short wait. Fail-closed: a
/// process that is still visible and still owns the profile, or whose command
/// line cannot be verified, is an error.
#[cfg(windows)]
pub(crate) fn retry_kill_owned_process<R, E, V>(
    pid: u32,
    profile: &Path,
    wait_timeout: Duration,
    first_status: &std::process::ExitStatus,
    run_taskkill: &mut R,
    pid_exists: &mut E,
    verify: &mut V,
) -> Result<(), String>
where
    R: FnMut(&[&str]) -> std::io::Result<std::process::ExitStatus>,
    E: FnMut(u32) -> Option<bool>,
    V: FnMut(u32, &Path) -> PidProfileMatch,
{
    let pid_str = pid.to_string();
    let retry = run_taskkill(&["/PID", &pid_str, "/T", "/F"])
        .map_err(|error| format!("could not terminate browser pid {pid}: {error}"))?;
    match poll_pid_exit(pid, wait_timeout.min(Duration::from_secs(1)), pid_exists) {
        Some(false) => Ok(()),
        Some(true) => match settle_pid_profile_match(pid, profile, verify) {
            PidProfileMatch::DoesNotMatch => Ok(()),
            PidProfileMatch::Unknown => Err(format!(
                "could not verify whether browser pid {pid} exited after taskkill was retried (first taskkill: {first_status}; retry: {retry}): its command line could not be read"
            )),
            PidProfileMatch::Matches => Err(format!(
                "could not terminate browser pid {pid}: process is still running after taskkill was retried (first taskkill: {first_status}; retry: {retry})"
            )),
        },
        None => Err(format!(
            "could not verify whether browser pid {pid} exited after taskkill was retried (first taskkill: {first_status}; retry: {retry})"
        )),
    }
}

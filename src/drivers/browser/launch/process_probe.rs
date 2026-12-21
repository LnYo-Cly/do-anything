//! Cross-platform process identity probes.

use super::*;

#[cfg(unix)]
pub(crate) fn unix_pid_exists_for_profile(pid: u32, profile: Option<&Path>) -> Option<bool> {
    let Some(path) = profile else {
        return Some(is_unix_pid_alive(pid));
    };
    if let Some(status) = proc_pid_exists_for_profile(Path::new("/proc"), pid, path) {
        return status;
    }
    if let Ok(output) = Command::new("ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "stat=,args="])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            if let Some((stat, args)) = parse_ps_stat_and_args(&text) {
                if stat.chars().next().is_some_and(is_dead_or_zombie_state) {
                    return Some(false);
                }
                if !args.is_empty() {
                    return Some(cmdline_matches_profile(args, path));
                }
                return Some(true);
            }
            return Some(is_unix_pid_alive(pid));
        }
        if !is_unix_pid_alive(pid) {
            return Some(false);
        }
        return None;
    }
    if !is_unix_pid_alive(pid) {
        Some(false)
    } else {
        None
    }
}

#[cfg(unix)]
pub(crate) fn force_kill_with<R, A>(
    pid: u32,
    profile: Option<&Path>,
    wait_timeout: Duration,
    mut run_kill: R,
    mut is_alive: A,
) -> Result<(), String>
where
    R: FnMut(&[&str]) -> std::io::Result<std::process::ExitStatus>,
    A: FnMut(u32, Option<&Path>) -> Option<bool>,
{
    // Signals target the browser pid itself, never `-pid`. A detached Chrome is
    // a group leader, but a handle can also point at a browser that was started
    // before that (or at a helper that never got its own group), and `kill -TERM
    // -<pid>` then either fails with ESRCH or reaches an unrelated group. The
    // per-pid form (`kill -TERM <pid>`, `kill -KILL <pid>`, `kill -0 <pid>`) is
    // the form that passed the Linux and macOS CI runs and the repeated browser
    // suite; Chrome tears down its own helper processes when the browser exits.
    let pid_str = pid.to_string();
    let term_status = run_kill(&["-TERM", &pid_str])
        .map_err(|error| format!("could not terminate browser pid {pid}: {error}"))?;
    if !term_status.success() && is_alive(pid, profile) == Some(false) {
        return Ok(());
    }

    let term_deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < term_deadline {
        if is_alive(pid, profile) == Some(false) {
            return Ok(());
        }
        thread::sleep(POLL_INTERVAL);
    }

    let kill_status = run_kill(&["-KILL", &pid_str])
        .map_err(|error| format!("could not terminate browser pid {pid}: {error}"))?;
    if !kill_status.success() {
        if is_alive(pid, profile) == Some(false) {
            return Ok(());
        }
        return Err(format!(
            "could not terminate browser pid {pid} (kill -KILL exited with {kill_status})"
        ));
    }

    let kill_deadline = Instant::now() + wait_timeout;
    loop {
        match is_alive(pid, profile) {
            Some(false) => return Ok(()),
            Some(true) if Instant::now() < kill_deadline => {
                thread::sleep(POLL_INTERVAL);
            }
            Some(true) => {
                return Err(format!(
                    "could not terminate browser pid {pid}: process is still running after SIGKILL"
                ));
            }
            None if Instant::now() < kill_deadline => {
                thread::sleep(POLL_INTERVAL);
            }
            None => {
                return Err(format!(
                    "could not verify whether browser pid {pid} exited after SIGKILL"
                ));
            }
        }
    }
}

pub(crate) fn pid_matches_profile(pid: u32, profile: &Path) -> PidProfileMatch {
    #[cfg(windows)]
    {
        windows_pid_matches_profile(pid, profile)
    }
    #[cfg(unix)]
    {
        unix_pid_matches_profile(pid, profile)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (pid, profile);
        PidProfileMatch::DoesNotMatch
    }
}

pub(crate) fn cmdline_matches_profile(cmdline: &str, profile: &Path) -> bool {
    let needle = profile.to_string_lossy();
    if needle.is_empty() {
        return false;
    }
    #[cfg(windows)]
    let haystack_owned = cmdline.to_lowercase();
    #[cfg(windows)]
    let needle_owned = needle.to_lowercase();
    #[cfg(windows)]
    let (haystack, target) = (haystack_owned.as_str(), needle_owned.as_str());
    #[cfg(not(windows))]
    let (haystack, target) = (cmdline, needle.as_ref());

    let mut start = 0;
    while let Some(offset) = haystack[start..].find(target) {
        let match_start = start + offset;
        let end = match_start + target.len();
        let prev_is_boundary = haystack[..match_start]
            .chars()
            .next_back()
            .is_none_or(|ch| {
                ch == '=' || ch == '\0' || ch == '"' || ch == '\'' || ch.is_whitespace()
            });
        let next_is_boundary = haystack[end..]
            .chars()
            .next()
            .is_none_or(|ch| ch == '\0' || ch == '"' || ch == '\'' || ch.is_whitespace());
        if prev_is_boundary && next_is_boundary {
            return true;
        }
        let step = haystack[match_start..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        start = match_start + step;
    }
    false
}

#[cfg(windows)]
pub(crate) fn windows_system_tool(parts: &[&str], fallback: &str) -> PathBuf {
    let Some(root) = std::env::var_os("SystemRoot") else {
        return PathBuf::from(fallback);
    };
    let mut path = PathBuf::from(root).join("System32");
    for part in parts {
        path = path.join(part);
    }
    if path.is_file() {
        path
    } else {
        PathBuf::from(fallback)
    }
}

#[cfg(windows)]
pub(crate) fn windows_pid_exists(pid: u32) -> Option<bool> {
    let self_pid = Pid::from_u32(std::process::id());
    let target_pid = Pid::from_u32(pid);
    let mut sys = System::new();
    let query = if target_pid == self_pid {
        vec![self_pid]
    } else {
        vec![target_pid, self_pid]
    };
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&query),
        true,
        ProcessRefreshKind::nothing(),
    );
    evaluate_windows_pid_exists(
        sys.process(self_pid).is_some(),
        sys.process(target_pid).is_some(),
    )
}

#[cfg(windows)]
pub(crate) fn windows_pid_matches_profile(pid: u32, profile: &Path) -> PidProfileMatch {
    let self_pid = Pid::from_u32(std::process::id());
    let target_pid = Pid::from_u32(pid);
    let mut sys = System::new();
    let query = if target_pid == self_pid {
        vec![self_pid]
    } else {
        vec![target_pid, self_pid]
    };
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&query),
        true,
        ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
    );
    evaluate_windows_pid_match(
        sys.process(self_pid).map(sysinfo::Process::cmd),
        sys.process(target_pid).map(sysinfo::Process::cmd),
        profile,
    )
}

#[cfg(unix)]
pub(crate) fn is_unix_pid_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(any(unix, test))]
pub(crate) fn match_proc_cmdline(
    proc_root: &Path,
    pid: u32,
    profile: &Path,
) -> Option<PidProfileMatch> {
    if !proc_root.is_dir() {
        return None;
    }
    let proc_cmdline = proc_root.join(pid.to_string()).join("cmdline");
    match fs::read(&proc_cmdline) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            Some(if cmdline_matches_profile(&text, profile) {
                PidProfileMatch::Matches
            } else {
                PidProfileMatch::DoesNotMatch
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Some(PidProfileMatch::DoesNotMatch)
        }
        Err(_) => None,
    }
}

#[cfg(unix)]
pub(crate) fn unix_pid_matches_profile(pid: u32, profile: &Path) -> PidProfileMatch {
    if let Some(matched) = match_proc_cmdline(Path::new("/proc"), pid, profile) {
        return matched;
    }
    if let Ok(output) = Command::new("ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "args="])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            return if cmdline_matches_profile(&text, profile) {
                PidProfileMatch::Matches
            } else {
                PidProfileMatch::DoesNotMatch
            };
        }
        if !is_unix_pid_alive(pid) {
            return PidProfileMatch::DoesNotMatch;
        }
        return PidProfileMatch::Unknown;
    }
    if !is_unix_pid_alive(pid) {
        PidProfileMatch::DoesNotMatch
    } else {
        PidProfileMatch::Unknown
    }
}

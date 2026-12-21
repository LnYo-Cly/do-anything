//! Unix process discovery and kill helpers.

use super::*;

#[cfg(unix)]
pub(crate) fn run_unix_kill(args: &[&str]) -> std::io::Result<std::process::ExitStatus> {
    Command::new("kill")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
}

#[cfg(any(unix, test))]
pub(crate) fn parse_proc_stat_state(stat_text: &str) -> Option<char> {
    let (_, rest) = stat_text.rsplit_once(')')?;
    rest.trim_start().chars().next()
}

#[cfg(any(unix, test))]
pub(crate) fn is_dead_or_zombie_state(state: char) -> bool {
    matches!(state, 'Z' | 'X' | 'x')
}

#[cfg(any(unix, test))]
pub(crate) fn proc_pid_exists_for_profile(
    proc_root: &Path,
    pid: u32,
    profile: &Path,
) -> Option<Option<bool>> {
    if !proc_root.is_dir() {
        return None;
    }
    let pid_dir = proc_root.join(pid.to_string());
    match fs::read(pid_dir.join("cmdline")) {
        Ok(bytes) if !bytes.is_empty() => {
            let text = String::from_utf8_lossy(&bytes);
            Some(Some(cmdline_matches_profile(&text, profile)))
        }
        Ok(_) => {
            // During Linux `do_exit()`, `exit_mm()` clears `/proc/<pid>/cmdline`
            // before sibling threads finish `exit_files()` (closing open sockets).
            // Treat a non-zombie process with an empty cmdline as still exiting.
            match fs::read_to_string(pid_dir.join("stat")) {
                Ok(stat) => {
                    let zombie = parse_proc_stat_state(&stat).is_some_and(is_dead_or_zombie_state);
                    Some(Some(!zombie))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(Some(false)),
                Err(_) => Some(None),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(Some(false)),
        Err(_) => Some(None),
    }
}

#[cfg(any(unix, test))]
pub(crate) fn parse_ps_stat_and_args(stdout: &str) -> Option<(&str, &str)> {
    let line = stdout
        .lines()
        .find(|line| !line.trim().is_empty())?
        .trim_start();
    match line.find(char::is_whitespace) {
        Some(idx) => Some((&line[..idx], line[idx..].trim_start())),
        None => Some((line, "")),
    }
}

#[cfg(any(unix, test))]
pub(crate) fn scan_proc_profile_pids(
    proc_root: &Path,
    profile: &Path,
    self_pid: u32,
) -> Result<Option<Vec<u32>>, String> {
    if !proc_root.is_dir() {
        return Ok(None);
    }
    let entries = fs::read_dir(proc_root).map_err(|error| {
        format!(
            "could not inspect `{}` for temporary browser profile `{}`: {error}",
            proc_root.display(),
            profile.display()
        )
    })?;
    let mut pids = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(pid) = file_name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == 0 || pid == self_pid {
            continue;
        }
        let pid_dir = entry.path();
        if let Ok(stat) = fs::read_to_string(pid_dir.join("stat"))
            && parse_proc_stat_state(&stat).is_some_and(is_dead_or_zombie_state)
        {
            continue;
        }
        let Ok(bytes) = fs::read(pid_dir.join("cmdline")) else {
            continue;
        };
        if bytes.is_empty() {
            continue;
        }
        let cmdline = String::from_utf8_lossy(&bytes);
        if cmdline_matches_profile(&cmdline, profile) {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids.dedup();
    Ok(Some(pids))
}

#[cfg(any(unix, test))]
pub(crate) fn parse_ps_profile_pids(stdout: &str, profile: &Path, self_pid: u32) -> Vec<u32> {
    let mut pids = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let Some(pid_end) = trimmed.find(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = trimmed[..pid_end].parse::<u32>() else {
            continue;
        };
        if pid == 0 || pid == self_pid {
            continue;
        }
        let after_pid = trimmed[pid_end..].trim_start();
        let Some(stat_end) = after_pid.find(char::is_whitespace) else {
            continue;
        };
        let stat = &after_pid[..stat_end];
        if stat.chars().next().is_some_and(is_dead_or_zombie_state) {
            continue;
        }
        let args = after_pid[stat_end..].trim_start();
        if cmdline_matches_profile(args, profile) {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

#[cfg(unix)]
pub(crate) fn find_profile_pids_unix(profile: &Path) -> Result<Vec<u32>, String> {
    if let Some(pids) = scan_proc_profile_pids(Path::new("/proc"), profile, std::process::id())? {
        return Ok(pids);
    }
    let output = Command::new("ps")
        .args(["-ww", "-A", "-o", "pid=,stat=,args="])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map_err(|error| {
            format!(
                "could not inspect running processes for temporary profile `{}`: {error}",
                profile.display()
            )
        })?;
    if !output.status.success() {
        return Err(format!(
            "could not inspect running processes for temporary profile `{}` (`ps` exited with {})",
            profile.display(),
            output.status
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_ps_profile_pids(&stdout, profile, std::process::id()))
}

#[cfg(any(windows, test))]
pub(crate) fn cmdline_args_match_profile(args: &[OsString], profile: &Path) -> bool {
    if args.is_empty() {
        return false;
    }
    let mut joined = String::new();
    for (idx, arg) in args.iter().enumerate() {
        if idx > 0 {
            joined.push('\0');
        }
        joined.push_str(&arg.to_string_lossy());
    }
    cmdline_matches_profile(&joined, profile)
}

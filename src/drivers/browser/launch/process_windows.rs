//! Windows process discovery helpers.

use super::*;

#[cfg(any(windows, test))]
pub(crate) fn evaluate_windows_pid_exists(
    self_present: bool,
    target_present: bool,
) -> Option<bool> {
    if !self_present {
        return None;
    }
    Some(target_present)
}

#[cfg(any(windows, test))]
pub(crate) fn evaluate_windows_pid_match(
    self_cmd: Option<&[OsString]>,
    target_cmd: Option<&[OsString]>,
    profile: &Path,
) -> PidProfileMatch {
    // Fail closed if the OS process snapshot or `ProcessCommandLineInformation`
    // could not even inspect our own process.
    if self_cmd.is_none_or(<[OsString]>::is_empty) {
        return PidProfileMatch::Unknown;
    }
    match target_cmd {
        Some(args) if cmdline_args_match_profile(args, profile) => PidProfileMatch::Matches,
        Some(_) | None => PidProfileMatch::DoesNotMatch,
    }
}

#[cfg(any(windows, test))]
pub(crate) fn collect_matching_windows_pids<'a>(
    self_pid: u32,
    self_cmd_ok: bool,
    entries: impl IntoIterator<Item = (u32, &'a [OsString])>,
    profile: &Path,
) -> Result<Vec<u32>, String> {
    if !self_cmd_ok {
        return Err(format!(
            "could not inspect running processes for temporary profile `{}`",
            profile.display()
        ));
    }
    let mut pids: Vec<u32> = entries
        .into_iter()
        .filter_map(|(pid, args)| {
            if pid == 0 || pid == self_pid {
                return None;
            }
            cmdline_args_match_profile(args, profile).then_some(pid)
        })
        .collect();
    pids.sort_unstable();
    pids.dedup();
    Ok(pids)
}

#[cfg(windows)]
pub(crate) fn find_profile_pids_windows(profile: &Path) -> Result<Vec<u32>, String> {
    if !profile.exists() {
        return Ok(Vec::new());
    }
    let self_pid = std::process::id();
    let self_key = Pid::from_u32(self_pid);
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
    );
    let self_cmd_ok = sys
        .process(self_key)
        .is_some_and(|process| !process.cmd().is_empty());
    collect_matching_windows_pids(
        self_pid,
        self_cmd_ok,
        sys.processes()
            .iter()
            .map(|(pid, process)| (pid.as_u32(), process.cmd())),
        profile,
    )
}

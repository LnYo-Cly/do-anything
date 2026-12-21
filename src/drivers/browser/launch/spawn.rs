//! Starts the browser process and cleans up a failed launch.

use super::*;

pub(crate) fn spawn_direct(
    executable: &Path,
    profile: &Path,
    args: &[String],
    detached: bool,
    remove_on_error: bool,
) -> Result<Child, String> {
    let mut command = Command::new(executable);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if detached {
        configure_detached(&mut command);
    }
    command.spawn().map_err(|error| {
        let base = format!(
            "could not start `{}`: {error}; set `DA_CHROME` to the Chrome or Chromium executable",
            executable.display()
        );
        let cleanup = if remove_on_error {
            remove_profile(profile).err()
        } else {
            None
        };
        append_cleanup_error(base, cleanup)
    })
}

#[cfg(windows)]
pub(crate) fn spawn_windows_isolated(
    executable: &Path,
    profile: &Path,
    args: &[String],
    remove_on_error: bool,
) -> Result<u32, String> {
    let arg_line = args
        .iter()
        .map(|arg| quote_win_arg(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let powershell = windows_system_tool(
        &["WindowsPowerShell", "v1.0", "powershell.exe"],
        "powershell.exe",
    );

    let output = Command::new(&powershell)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$p = Start-Process -FilePath $env:DA_LAUNCH_EXE -ArgumentList $env:DA_LAUNCH_ARGS -WindowStyle Hidden -PassThru; Write-Output $p.Id",
        ])
        .env("DA_LAUNCH_EXE", executable)
        .env("DA_LAUNCH_ARGS", &arg_line)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| {
            let base = format!(
                "could not start `{}`: {error}; set `DA_CHROME` to the Chrome or Chromium executable",
                executable.display()
            );
            let cleanup = if remove_on_error {
                remove_profile(profile).err()
            } else {
                None
            };
            append_cleanup_error(base, cleanup)
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let base = format!(
            "could not start `{}`: {stderr}; set `DA_CHROME` to the Chrome or Chromium executable",
            executable.display()
        );
        let cleanup = if remove_on_error {
            remove_profile(profile).err()
        } else {
            None
        };
        return Err(append_cleanup_error(base, cleanup));
    }

    let pid_text = String::from_utf8_lossy(&output.stdout);
    pid_text.trim().parse::<u32>().map_err(|error| {
        let base = format!(
            "could not read pid for `{}`: {error} (`{}`)",
            executable.display(),
            pid_text.trim()
        );
        let cleanup = if remove_on_error {
            remove_profile(profile).err()
        } else {
            None
        };
        append_cleanup_error(base, cleanup)
    })
}

#[cfg(windows)]
pub(crate) fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Immediately kills a child process that has not yet exited and reaps it.
pub(crate) fn kill_child_now(child: &mut Child) -> Result<(), String> {
    let watch_error = match child.try_wait() {
        Ok(Some(_)) => return Ok(()),
        Ok(None) => None,
        Err(error) => Some(error),
    };
    if let Err(kill_error) = child.kill().and_then(|()| child.wait().map(drop)) {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return Ok(());
        }
        return Err(match watch_error {
            Some(watch_err) => format!(
                "could not watch ({watch_err}) or kill the browser after startup failed: {kill_error}"
            ),
            None => format!("the browser could not be killed after startup failed: {kill_error}"),
        });
    }
    Ok(())
}

/// Kills a failed launch's browser process and removes its temporary profile.
pub(crate) fn cleanup_failed_launch(
    child: Option<&mut Child>,
    detached_pid: Option<u32>,
    profile: &Path,
    profile_name: Option<&str>,
) -> Option<String> {
    let mut errors = Vec::new();
    if let Some(c) = child {
        if let Err(error) = kill_child_now(c) {
            errors.push(error);
        }
    } else if let Some(pid) = detached_pid {
        let kill_result = match profile_name {
            Some(name) => kill_named_process(pid, profile, name),
            None => kill_process(pid, Some(profile)),
        };
        if let Err(error) = kill_result {
            errors.push(error);
        }
    }
    // A named persistent profile belongs to the caller and is never removed,
    // even when the launch that opened it failed.
    if profile_name.is_none()
        && let Err(error) = remove_profile(profile)
    {
        errors.push(error);
    }
    if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    }
}

/// Appends any cleanup error to a launch failure message.
pub(crate) fn append_cleanup_error(message: String, cleanup_error: Option<String>) -> String {
    match cleanup_error {
        Some(cleanup) => format!("{message}; cleanup failed: {cleanup}"),
        None => message,
    }
}

/// Waits for `child` to exit, polling until `timeout` passes.
pub(crate) fn wait_for_exit(child: &mut Child, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL_INTERVAL),
            Ok(None) => return Err("the process was still running".to_string()),
            Err(error) => return Err(format!("could not watch the process: {error}")),
        }
    }
}

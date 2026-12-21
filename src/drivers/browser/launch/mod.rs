//! Finds and starts the Chrome-family browser one case drives.
//!
//! The browser is ordinary Chrome, Chromium or Edge that is already installed;
//! nothing is downloaded. It runs with a fresh temporary profile and the
//! debugger bound to a port the operating system chooses, so two cases that run
//! at the same time cannot share a profile or a port.
//!
//! [`Launched::shutdown`] asks the browser to close through CDP, waits for the
//! process, kills it when the deadline passes and removes the profile. The
//! `Drop` impl repeats that best effort when a case never reached its close
//! path, so no browser survives the run.

use std::collections::BTreeSet;
#[cfg(any(windows, test))]
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
#[cfg(windows)]
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use super::cdp::Deadline;

mod detached;
mod discovery;
mod kill;
mod launch_flags;
mod process_probe;
mod process_unix;
// Every item in `process_windows` is `cfg(any(windows, test))`, so on other
// targets the module and its re-export would be empty and warn as unused.
#[cfg(any(windows, test))]
mod process_windows;
mod profile_lock;
mod profile_path;
mod spawn;

#[cfg(test)]
mod tests;

pub use self::detached::*;
pub(crate) use self::discovery::*;
pub(crate) use self::kill::*;
pub(crate) use self::launch_flags::*;
pub(crate) use self::process_probe::*;
pub(crate) use self::process_unix::*;
#[cfg(any(windows, test))]
pub(crate) use self::process_windows::*;
pub use self::profile_lock::*;
pub(crate) use self::profile_path::*;
pub(crate) use self::spawn::*;

/// A browser process started for one case.
pub struct Launched {
    child: Option<Child>,
    detached_pid: Option<u32>,
    profile: Option<PathBuf>,
    profile_name: Option<String>,
    profile_lock: Option<NamedProfileLock>,
    port: u16,
    websocket_url: String,
}

impl Launched {
    /// Starts the browser in a pipe-isolated manner when `detached` is `true`
    /// so Windows callers capturing CLI stdout/stderr do not block after `da` exits.
    #[allow(
        dead_code,
        reason = "convenience entry point kept alongside profile-aware launch"
    )]
    pub fn launch_with_mode(
        headless: bool,
        width: u32,
        height: u32,
        deadline: Deadline,
        detached: bool,
    ) -> Result<Self, String> {
        Self::launch_with_mode_and_profile(headless, width, height, deadline, detached, None)
    }

    /// Starts the browser with either an ephemeral temporary profile or a named
    /// persistent profile directory under `.da/profiles/<name>`.
    pub fn launch_with_mode_and_profile(
        headless: bool,
        width: u32,
        height: u32,
        deadline: Deadline,
        detached: bool,
        profile_name: Option<&str>,
    ) -> Result<Self, String> {
        let executable = find_browser()?;
        let (profile, mut profile_lock) = match profile_name {
            Some(name) => {
                let lock = NamedProfileLock::acquire(name)?;
                (lock.profile_dir().to_path_buf(), Some(lock))
            }
            None => (create_profile()?, None),
        };
        let owned_name = profile_name.map(str::to_string);
        let cleanup_profile = |lock: Option<NamedProfileLock>, path: &Path| {
            if owned_name.is_none() {
                let _ = remove_profile(path);
            }
            drop(lock);
        };

        let mut args = launch_args(headless, width, height, &profile);
        args.push("about:blank".to_string());

        #[cfg(windows)]
        let (mut child, detached_pid) = if detached {
            match spawn_windows_isolated(&executable, &profile, &args, owned_name.is_none()) {
                Ok(pid) => (None, Some(pid)),
                Err(err) => {
                    cleanup_profile(profile_lock.take(), &profile);
                    return Err(err);
                }
            }
        } else {
            match spawn_direct(&executable, &profile, &args, detached, owned_name.is_none()) {
                Ok(c) => (Some(c), None),
                Err(err) => {
                    cleanup_profile(profile_lock.take(), &profile);
                    return Err(err);
                }
            }
        };
        #[cfg(not(windows))]
        let (mut child, detached_pid) =
            match spawn_direct(&executable, &profile, &args, detached, owned_name.is_none()) {
                Ok(c) => (Some(c), None),
                Err(err) => {
                    cleanup_profile(profile_lock.take(), &profile);
                    return Err(err);
                }
            };

        let port_file = profile.join("DevToolsActivePort");
        loop {
            if let Some(child_ref) = child.as_mut() {
                match child_ref.try_wait() {
                    Ok(Some(status)) => {
                        let cleanup = cleanup_failed_launch(
                            Some(child_ref),
                            None,
                            &profile,
                            owned_name.as_deref(),
                        );
                        drop(profile_lock.take());
                        let base = format!(
                            "`{}` exited with {status} before it was ready; set `DA_CHROME` to the Chrome or Chromium executable",
                            executable.display()
                        );
                        return Err(append_cleanup_error(base, cleanup));
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let cleanup = cleanup_failed_launch(
                            Some(child_ref),
                            None,
                            &profile,
                            owned_name.as_deref(),
                        );
                        drop(profile_lock.take());
                        return Err(append_cleanup_error(
                            format!("could not watch the browser process: {error}"),
                            cleanup,
                        ));
                    }
                }
            }

            if let Ok(text) = fs::read_to_string(&port_file)
                && let Some((port, path)) = parse_devtools_active_port(&text)
            {
                return Ok(Self {
                    child,
                    detached_pid,
                    profile: Some(profile),
                    profile_name: owned_name,
                    profile_lock,
                    port,
                    websocket_url: format!("ws://127.0.0.1:{port}{path}"),
                });
            }

            if deadline.passed() {
                let cleanup = cleanup_failed_launch(
                    child.as_mut(),
                    detached_pid,
                    &profile,
                    owned_name.as_deref(),
                );
                drop(profile_lock.take());
                let base = format!(
                    "the browser did not report a debugging port within {} ms; set `DA_CHROME` to the Chrome or Chromium executable",
                    deadline.timeout_ms()
                );
                return Err(append_cleanup_error(base, cleanup));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// The debug port the browser is listening on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The OS process ID of the launched browser process, if known.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id).or(self.detached_pid)
    }

    /// The browser's DevTools WebSocket URL.
    pub fn websocket_url(&self) -> &str {
        &self.websocket_url
    }

    /// Releases local ownership of the process and profile without closing Chrome
    /// so a later `da session` command can reconnect to it.
    pub fn detach(mut self) -> Option<DetachedProcess> {
        if self.profile.is_none() || (self.child.is_none() && self.detached_pid.is_none()) {
            return None;
        }
        let profile = self.profile.take()?;
        let profile_name = self.profile_name.take();
        let child_pid = self.child.take().map(|child| child.id());
        let detached_pid = self.detached_pid.take();
        let spawned_pid = child_pid.or(detached_pid)?;
        let pid = resolve_detached_browser_pid(spawned_pid, &profile);
        if let Some(mut lock) = self.profile_lock.take() {
            let _ = lock.mark_detached(pid, self.port);
            drop(lock);
        }
        Some(DetachedProcess {
            pid,
            profile,
            profile_name,
            port: self.port,
            websocket_url: self.websocket_url.clone(),
        })
    }

    /// Waits for the process to exit, kills it when it does not, and removes
    /// the temporary profile (named persistent profiles are always kept).
    pub fn shutdown(mut self) -> Result<(), String> {
        self.release_with_wait(true)
    }

    /// Immediately kills the process (for failed startups where `Browser.close`
    /// was never sent) and removes the temporary profile without waiting `EXIT_TIMEOUT`.
    pub fn abort(mut self) -> Result<(), String> {
        self.release_with_wait(false)
    }

    /// Releases what is left. Called once by [`Self::shutdown`], [`Self::abort`],
    /// or [`Drop`].
    fn release_with_wait(&mut self, wait_graceful: bool) -> Result<(), String> {
        let mut errors = Vec::new();
        let persistent_name = self.profile_name.take();
        if let Some(mut child) = self.child.take() {
            if wait_graceful {
                // A browser that is slow to exit (seen on loaded CI runners) is
                // still released once killing it succeeds; only a browser that
                // cannot be stopped is a close error.
                if let Err(error) = wait_for_exit(&mut child, EXIT_TIMEOUT)
                    && let Err(kill_error) = child.kill().and_then(|()| child.wait().map(drop))
                {
                    errors.push(format!(
                        "the browser did not exit within {} ms after `Browser.close` ({error}) and could not be killed: {kill_error}",
                        EXIT_TIMEOUT.as_millis()
                    ));
                }
            } else if let Err(kill_error) = kill_child_now(&mut child) {
                errors.push(kill_error);
            }
        } else if let Some(pid) = self.detached_pid.take() {
            let profile = self.profile.take();
            let exit_timeout = if wait_graceful {
                EXIT_TIMEOUT
            } else {
                Duration::ZERO
            };
            let res = match persistent_name.as_deref() {
                Some(name) => dispose_detached_named_with(
                    Some(pid),
                    Some(self.port),
                    profile.as_deref(),
                    name,
                    exit_timeout,
                ),
                None => dispose_detached_with(
                    Some(pid),
                    Some(self.port),
                    profile.as_deref(),
                    exit_timeout,
                ),
            };
            if let Err(err) = res {
                errors.push(err);
            }
        }
        if let Some(profile) = self.profile.take()
            && persistent_name.is_none()
            && let Err(error) = remove_profile(&profile)
        {
            errors.push(error);
        }
        drop(self.profile_lock.take());
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

impl Drop for Launched {
    fn drop(&mut self) {
        if self.child.is_some() || self.detached_pid.is_some() || self.profile.is_some() {
            let _ = self.release_with_wait(true);
        }
    }
}

//! Creates temporary profiles and finds an installed browser.

use super::*;

/// Maximum number of counter values tried when creating an exclusive temporary
/// browser profile directory after `AlreadyExists` collisions.
pub(crate) const PROFILE_CREATE_ATTEMPTS: usize = 256;

/// Creates an empty profile directory with a unique name.
pub(crate) fn create_profile() -> Result<PathBuf, String> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    create_profile_in(&std::env::temp_dir(), std::process::id(), &COUNTER)
}

pub(crate) fn create_profile_in(
    temp_root: &Path,
    pid: u32,
    counter: &AtomicU64,
) -> Result<PathBuf, String> {
    create_profile_in_with(temp_root, pid, counter, PROFILE_CREATE_ATTEMPTS, |path| {
        fs::create_dir(path)
    })
}

pub(crate) fn create_profile_in_with<C>(
    temp_root: &Path,
    pid: u32,
    counter: &AtomicU64,
    max_attempts: usize,
    mut create_dir: C,
) -> Result<PathBuf, String>
where
    C: FnMut(&Path) -> std::io::Result<()>,
{
    if pid == 0 {
        return Err("could not create temporary browser profile: invalid pid 0".to_string());
    }
    if max_attempts == 0 {
        return Err(format!(
            "could not create a unique temporary browser profile under `{}`: zero attempts allowed",
            temp_root.display()
        ));
    }
    fs::create_dir_all(temp_root).map_err(|error| {
        format!(
            "could not prepare temporary directory `{}`: {error}",
            temp_root.display()
        )
    })?;
    for _ in 0..max_attempts {
        let seq = counter.fetch_add(1, Ordering::Relaxed);
        let path = temp_root.join(format!("{PROFILE_PREFIX}-{pid}-{seq}"));
        match create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "could not create the temporary browser profile `{}`: {error}",
                    path.display()
                ));
            }
        }
    }
    Err(format!(
        "could not create a unique temporary browser profile under `{}` after {max_attempts} attempts",
        temp_root.display()
    ))
}

/// Reads the port and browser path Chrome writes to `DevToolsActivePort`.
pub(crate) fn parse_devtools_active_port(text: &str) -> Option<(u16, String)> {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let port = lines.next()?.trim().parse::<u16>().ok()?;
    let path = lines.next()?.trim().to_string();
    if !path.starts_with('/') {
        return None;
    }
    Some((port, path))
}

/// The browser executable to start.
/// Resolves the Chrome/Chromium executable path using `DA_CHROME`, standard
/// install paths, and `PATH` without launching a browser process.
pub(crate) fn probe_browser() -> Result<PathBuf, String> {
    find_browser()
}

/// Finds the Chrome or Chromium binary on the machine.
///
/// `DA_CHROME` wins, then the usual install locations, then the program names
/// on `PATH`. Every failure names `DA_CHROME`, because that is the one thing the
/// user can set.
pub(crate) fn find_browser() -> Result<PathBuf, String> {
    if let Some(value) = std::env::var_os("DA_CHROME")
        && !value.is_empty()
    {
        let path = PathBuf::from(value);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!(
            "`DA_CHROME` points to `{}`, which is not a file; set `DA_CHROME` to the Chrome or Chromium executable",
            path.display()
        ));
    }
    if let Some(path) = known_install_paths()
        .into_iter()
        .find(|candidate| candidate.is_file())
    {
        return Ok(path);
    }
    for name in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "chrome",
    ] {
        if let Some(path) = find_on_path(name) {
            return Ok(path);
        }
    }
    Err(
        "could not find Chrome or Chromium: no `DA_CHROME`, no install location and no program on `PATH` matched; set `DA_CHROME` to the Chrome or Chromium executable"
            .to_string(),
    )
}

/// The usual per-platform install locations, in preference order.
pub(crate) fn known_install_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    #[cfg(target_os = "windows")]
    {
        for variable in ["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"] {
            let Some(root) = std::env::var_os(variable) else {
                continue;
            };
            let root = PathBuf::from(root);
            paths.push(root.join("Google/Chrome/Application/chrome.exe"));
            paths.push(root.join("Chromium/Application/chrome.exe"));
            paths.push(root.join("Microsoft/Edge/Application/msedge.exe"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        paths.push(PathBuf::from(
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        ));
        paths.push(PathBuf::from(
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ));
        if let Some(home) = std::env::var_os("HOME") {
            paths.push(
                PathBuf::from(home)
                    .join("Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
            );
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for path in [
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/snap/bin/chromium",
        ] {
            paths.push(PathBuf::from(path));
        }
    }
    paths
}

/// Finds `name`, or `name.exe` on Windows, in one of the `PATH` directories.
pub(crate) fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|directory| {
        [directory.join(name), directory.join(format!("{name}.exe"))]
            .into_iter()
            .find(|candidate| candidate.is_file())
    })
}

//! Launch arguments, including container and root detection.

use super::*;

/// The switches that start the browser for one case, before `about:blank`.
///
/// A headless launch turns GPU acceleration off, and that has a cost: the page is
/// composited in software and WebGL falls back to a software ANGLE renderer
/// (WARP, or SwiftShader where ANGLE asks for one), so a GPU-heavy page draws more
/// slowly than on the hardware path and its pixels can differ. It buys CPU for the
/// machine that runs the cases, which is what issue #59 is about: with four cases
/// on one CPU the GPU process spent 8.4 s of that core on a hardware GPU and
/// 8.8-9.3 s on the software one, and next to it the browser processes could not
/// write their first navigation request until the 30 s navigation budget was gone.
/// With this switch the same GPU process used 0.8 s and 1.0-1.4 s, the whole tree
/// used 25-40% less CPU, and ten of ten starved runs finished on both hosts where
/// six of ten (hardware) and three of ten (software) had failed. A visible window
/// keeps its GPU. No switch here touches the system proxy, so a case behind a
/// corporate proxy still reaches its pages.
/// Parses the effective user ID (`euid`) from Linux `/proc/self/status` contents.
///
/// The `Uid:` line carries `real effective saved filesystem` tab-separated IDs.
pub(crate) fn parse_linux_effective_uid(proc_status: &str) -> Option<u32> {
    for line in proc_status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut parts = rest.split_whitespace();
            let _real = parts.next()?;
            let effective = parts.next()?;
            return effective.parse::<u32>().ok();
        }
    }
    None
}

pub(crate) fn parse_env_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Decides whether to append `--no-sandbox` and `--disable-dev-shm-usage` for Chromium.
///
/// On non-Linux hosts both flags stay off. On Linux, running as `root` (`euid == 0`)
/// requires `--no-sandbox` for Chromium to start at all unless the user explicitly
/// sets `DA_CHROME_NO_SANDBOX=0`, and containers (or `root` / explicit `DA_CHROME_NO_SANDBOX=1`)
/// enable `--disable-dev-shm-usage` to avoid small 64 MiB `/dev/shm` tab crashes.
pub(crate) fn should_use_container_chrome_flags(
    is_linux: bool,
    is_root: bool,
    in_container: bool,
    env_no_sandbox: Option<&str>,
) -> (bool, bool) {
    if !is_linux {
        return (false, false);
    }
    let env_override = env_no_sandbox.and_then(parse_env_bool);
    let add_no_sandbox = env_override.unwrap_or(is_root);
    let add_disable_dev_shm = is_root || in_container || env_override == Some(true);
    (add_no_sandbox, add_disable_dev_shm)
}

pub(crate) fn detect_container_chrome_flags() -> (bool, bool) {
    let is_linux = cfg!(target_os = "linux");
    if !is_linux {
        return (false, false);
    }
    let is_root = fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| parse_linux_effective_uid(&text))
        .is_some_and(|euid| euid == 0);
    let in_container =
        Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists();
    let env_override = std::env::var(CHROME_NO_SANDBOX_ENV).ok();
    should_use_container_chrome_flags(true, is_root, in_container, env_override.as_deref())
}

pub(crate) fn launch_args_for(
    headless: bool,
    width: u32,
    height: u32,
    profile: &Path,
    add_no_sandbox: bool,
    add_disable_dev_shm: bool,
) -> Vec<String> {
    let mut args = vec![
        format!("--user-data-dir={}", profile.display()),
        "--remote-debugging-port=0".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        format!("--window-size={width},{height}"),
    ];
    if headless {
        args.push("--headless=new".to_string());
        args.push("--disable-gpu".to_string());
    }
    if add_no_sandbox {
        args.push("--no-sandbox".to_string());
    }
    if add_disable_dev_shm {
        args.push("--disable-dev-shm-usage".to_string());
    }
    args
}

pub(crate) fn launch_args(headless: bool, width: u32, height: u32, profile: &Path) -> Vec<String> {
    let (add_no_sandbox, add_disable_dev_shm) = detect_container_chrome_flags();
    launch_args_for(
        headless,
        width,
        height,
        profile,
        add_no_sandbox,
        add_disable_dev_shm,
    )
}

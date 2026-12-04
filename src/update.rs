//! Self-updater for the `da` binary (`da update`).
//!
//! Resolves releases via GitHub Releases redirect discovery (avoiding rate-limited
//! API endpoints), downloads `SHA256SUMS` and the platform archive, verifies the
//! FIPS 180-4 SHA-256 digest with [`crate::core::sha256::hex`], extracts the
//! binary using platform archive tools, and replaces the executable atomically.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::exit::ExitCode;

/// Default URL whose HTTP redirect target identifies the latest release tag.
pub const DEFAULT_RELEASES_URL: &str = "https://github.com/LnYo-Cly/do-anything/releases/latest";

/// Default base URL holding versioned release archives and `SHA256SUMS`.
pub const DEFAULT_DOWNLOAD_URL: &str = "https://github.com/LnYo-Cly/do-anything/releases/download";

/// Environment variable overriding [`DEFAULT_DOWNLOAD_URL`], matching `install.sh` and `install.ps1`.
pub const ENV_DOWNLOAD_URL: &str = "DA_DOWNLOAD_URL";

/// Environment variable overriding [`DEFAULT_RELEASES_URL`].
pub const ENV_RELEASES_URL: &str = "DA_RELEASES_URL";

/// Default HTTP timeout for release discovery and asset downloads (60 seconds).
pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;

#[cfg(feature = "http")]
const MAX_REDIRECT_HOPS: usize = 5;
#[cfg(feature = "http")]
const MAX_CHECKSUMS_BYTES: u64 = 1024 * 1024;
#[cfg(feature = "http")]
const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;

/// Configuration for [`run_update`].
#[derive(Debug, Clone)]
pub struct UpdateOptions {
    /// When true, check for updates and report status without modifying the binary.
    pub check_only: bool,
    /// Optional explicit tag or version to install (for example `v0.2.0` or `0.2.0`).
    pub version: Option<String>,
    /// When true, install even if the current version is already at or ahead of the target.
    pub force: bool,
    /// Base URL for downloading `<version>/<archive>` and `<version>/SHA256SUMS`.
    pub download_url: String,
    /// URL whose redirect resolves the latest release tag when `version` is `None`.
    pub releases_url: String,
    /// Executable path to replace. Defaults to [`std::env::current_exe`] when `None`.
    pub target_exe: Option<PathBuf>,
    /// Target triple override (for example `x86_64-unknown-linux-musl`). Defaults to the host target.
    pub target_triple: Option<String>,
    /// Current binary version string. Defaults to `env!("CARGO_PKG_VERSION")`.
    pub current_version: String,
    /// HTTP timeout in milliseconds for each request.
    pub timeout_ms: u64,
}

impl Default for UpdateOptions {
    fn default() -> Self {
        Self {
            check_only: false,
            version: None,
            force: false,
            download_url: std::env::var(ENV_DOWNLOAD_URL)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_DOWNLOAD_URL.to_string()),
            releases_url: std::env::var(ENV_RELEASES_URL)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_RELEASES_URL.to_string()),
            target_exe: None,
            target_triple: None,
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
        }
    }
}

/// High-level state returned by [`run_update`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStatus {
    /// Current version is already up to date with the target release.
    UpToDate,
    /// A newer release is available (`--check` mode).
    UpdateAvailable,
    /// Target release was downloaded, verified, and installed.
    Updated,
}

/// Machine-readable result of [`run_update`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateOutcome {
    /// Always `true` on success; mirrors the CLI JSON envelope.
    pub ok: bool,
    /// Whether an update was available, installed, or unnecessary.
    pub status: UpdateStatus,
    /// Installed version before the update ran.
    pub current_version: String,
    /// Target release version without a leading `v`.
    pub target_version: String,
    /// Target release tag including the leading `v`.
    pub tag: String,
    /// Release target triple (for example `x86_64-pc-windows-msvc`).
    pub target: String,
    /// Archive filename downloaded when installing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive: Option<String>,
    /// Verified lowercase SHA-256 hex digest of the downloaded archive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Path of the replaced binary when status is [`UpdateStatus::Updated`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_path: Option<String>,
    /// Human-readable summary line.
    pub message: String,
}

/// Category of an [`UpdateError`], mapped directly to [`ExitCode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateErrorKind {
    /// Invalid CLI arguments or configuration (`ExitCode::Usage`).
    Usage,
    /// Network, verification, extraction, or filesystem failure (`ExitCode::Environment`).
    Environment,
    /// HTTP request timed out (`ExitCode::Timeout`).
    Timeout,
    /// Binary built without the `http` cargo feature (`ExitCode::NotImplemented`).
    NotImplemented,
}

impl UpdateErrorKind {
    /// Stable lowercase kind name for JSON error payloads.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Usage => "usage",
            Self::Environment => "environment",
            Self::Timeout => "timeout",
            Self::NotImplemented => "not_implemented",
        }
    }

    /// Maps this error kind to the documented CLI [`ExitCode`].
    pub fn exit_code(self) -> ExitCode {
        match self {
            Self::Usage => ExitCode::Usage,
            Self::Environment => ExitCode::Environment,
            Self::Timeout => ExitCode::Timeout,
            Self::NotImplemented => ExitCode::NotImplemented,
        }
    }
}

/// Error returned by [`run_update`] or its helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateError {
    /// Error category determining the CLI exit code.
    pub kind: UpdateErrorKind,
    /// Actionable human-readable description.
    pub message: String,
}

impl UpdateError {
    /// Creates a usage error (`ExitCode::Usage`).
    pub fn usage(message: impl Into<String>) -> Self {
        Self {
            kind: UpdateErrorKind::Usage,
            message: message.into(),
        }
    }

    /// Creates an environment error (`ExitCode::Environment`).
    pub fn environment(message: impl Into<String>) -> Self {
        Self {
            kind: UpdateErrorKind::Environment,
            message: message.into(),
        }
    }

    /// Creates a timeout error (`ExitCode::Timeout`).
    pub fn timeout(message: impl Into<String>) -> Self {
        Self {
            kind: UpdateErrorKind::Timeout,
            message: message.into(),
        }
    }

    /// Creates a not-implemented error (`ExitCode::NotImplemented`).
    pub fn not_implemented(message: impl Into<String>) -> Self {
        Self {
            kind: UpdateErrorKind::NotImplemented,
            message: message.into(),
        }
    }

    /// Returns the CLI [`ExitCode`] corresponding to this error.
    pub fn exit_code(&self) -> ExitCode {
        self.kind.exit_code()
    }
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for UpdateError {}

/// Parsed Semantic Version (`major.minor.patch[-prerelease]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    /// Major version component.
    pub major: u64,
    /// Minor version component.
    pub minor: u64,
    /// Patch version component.
    pub patch: u64,
    /// Optional prerelease label (without the leading `-`).
    pub prerelease: Option<String>,
}

impl SemVer {
    /// Parses a version string such as `0.2.0`, `v0.2.0`, or `v0.2.0-rc.1`.
    pub fn parse(raw: &str) -> Result<Self, UpdateError> {
        let trimmed = raw.trim();
        let without_v = trimmed.strip_prefix('v').unwrap_or(trimmed);
        let (core, prerelease) = match without_v.split_once('-') {
            Some((core, pre)) => {
                if pre.is_empty()
                    || !pre
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
                {
                    return Err(UpdateError::usage(format!(
                        "invalid version `{raw}`: expected `X.Y.Z` or `vX.Y.Z`"
                    )));
                }
                (core, Some(pre.to_string()))
            }
            None => (without_v, None),
        };

        let mut parts = core.split('.');
        let (Some(maj), Some(min), Some(pat), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(UpdateError::usage(format!(
                "invalid version `{raw}`: expected `X.Y.Z` or `vX.Y.Z`"
            )));
        };

        let parse_num = |part: &str| -> Result<u64, UpdateError> {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(UpdateError::usage(format!(
                    "invalid version `{raw}`: expected numeric `X.Y.Z`"
                )));
            }
            part.parse::<u64>().map_err(|_| {
                UpdateError::usage(format!("invalid version `{raw}`: version number overflow"))
            })
        };

        Ok(Self {
            major: parse_num(maj)?,
            minor: parse_num(min)?,
            patch: parse_num(pat)?,
            prerelease,
        })
    }

    /// Formats the canonical `vX.Y.Z[-prerelease]` tag string.
    pub fn tag(&self) -> String {
        format!("v{self}")
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.prerelease {
            Some(pre) => write!(f, "{}.{}.{}-{pre}", self.major, self.minor, self.patch),
            None => write!(f, "{}.{}.{}", self.major, self.minor, self.patch),
        }
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let base =
            (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch));
        if base != std::cmp::Ordering::Equal {
            return base;
        }
        match (&self.prerelease, &other.prerelease) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(a), Some(b)) => compare_prerelease(a, b),
        }
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_prerelease(a: &str, b: &str) -> std::cmp::Ordering {
    for (pa, pb) in a.split('.').zip(b.split('.')) {
        let ord = match (pa.parse::<u64>(), pb.parse::<u64>()) {
            (Ok(na), Ok(nb)) => na.cmp(&nb),
            (Ok(_), Err(_)) => std::cmp::Ordering::Less,
            (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
            (Err(_), Err(_)) => pa.cmp(pb),
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    a.split('.').count().cmp(&b.split('.').count())
}

/// Returns the official release target triple for the current host platform.
pub fn current_target_triple() -> Result<&'static str, UpdateError> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-musl"),
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("windows", "x86_64") => Ok("x86_64-pc-windows-msvc"),
        ("windows", "aarch64") => Ok("aarch64-pc-windows-msvc"),
        (os, arch) => Err(UpdateError::environment(format!(
            "unsupported platform `{os}/{arch}`; build from source with cargo instead"
        ))),
    }
}

/// Builds the release archive filename for `tag` and `target`.
pub fn archive_name_for(tag: &str, target: &str) -> String {
    let ext = if is_windows_target(target) {
        "zip"
    } else {
        "tar.gz"
    };
    format!("da-{tag}-{target}.{ext}")
}

/// Returns the executable filename inside a release archive for `target`.
pub fn binary_name_for(target: &str) -> &'static str {
    if is_windows_target(target) {
        "da.exe"
    } else {
        "da"
    }
}

fn is_windows_target(target: &str) -> bool {
    target.contains("windows")
}

/// Parses a `SHA256SUMS` document into a map of `filename -> lowercase_sha256_hex`.
pub fn parse_sha256sums(content: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let (Some(digest), Some(raw_name)) = (parts.next(), parts.next()) else {
            continue;
        };
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let name = raw_name.trim_start_matches('*');
        if !name.is_empty() {
            map.insert(name.to_string(), digest.to_ascii_lowercase());
        }
    }
    map
}

/// Extracts a `v...` release tag from a redirect URL such as
/// `https://github.com/LnYo-Cly/do-anything/releases/tag/v0.2.0`.
pub fn extract_tag_from_release_url(url: &str) -> Option<String> {
    let without_fragment = url.split('#').next().unwrap_or(url);
    let without_query = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    let trimmed = without_query.trim_end_matches('/');
    let (_, after_tag) = trimmed.rsplit_once("/tag/")?;
    if after_tag.is_empty() || after_tag.contains('/') {
        return None;
    }
    if SemVer::parse(after_tag).is_ok() {
        Some(if after_tag.starts_with('v') {
            after_tag.to_string()
        } else {
            format!("v{after_tag}")
        })
    } else {
        None
    }
}

/// Validates HTTP(S) URL arguments before performing network I/O.
fn validate_http_url(flag: &str, url: &str) -> Result<(), UpdateError> {
    let trimmed = url.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Ok(())
    } else {
        Err(UpdateError::usage(format!(
            "`{flag}` must start with `http://` or `https://`, found `{url}`"
        )))
    }
}

/// Executes `da update` according to `options`.
pub fn run_update(options: &UpdateOptions) -> Result<UpdateOutcome, UpdateError> {
    validate_http_url("--download-url", &options.download_url)?;
    validate_http_url("--releases-url", &options.releases_url)?;

    let current = SemVer::parse(&options.current_version)?;
    let requested_version = match &options.version {
        Some(raw) => Some(SemVer::parse(raw)?),
        None => None,
    };
    let target = match &options.target_triple {
        Some(explicit) if !explicit.trim().is_empty() => explicit.trim().to_string(),
        _ => current_target_triple()?.to_string(),
    };

    #[cfg(not(feature = "http"))]
    {
        let _ = (current, requested_version, target);
        Err(UpdateError::not_implemented(
            "`da update` requires the `http` cargo feature; rebuild with `--features http` or update with install.sh / install.ps1",
        ))
    }

    #[cfg(feature = "http")]
    {
        run_update_http(options, &current, requested_version, &target)
    }
}

#[cfg(feature = "http")]
fn run_update_http(
    options: &UpdateOptions,
    current: &SemVer,
    requested_version: Option<SemVer>,
    target: &str,
) -> Result<UpdateOutcome, UpdateError> {
    let target_ver = match requested_version {
        Some(ver) => ver,
        None => {
            let latest_tag = resolve_latest_tag(&options.releases_url, options.timeout_ms)?;
            SemVer::parse(&latest_tag)?
        }
    };
    let tag = target_ver.tag();
    let is_explicit_version = options.version.is_some();

    if !options.force && target_ver <= *current && !(is_explicit_version && target_ver != *current)
    {
        return Ok(UpdateOutcome {
            ok: true,
            status: UpdateStatus::UpToDate,
            current_version: current.to_string(),
            target_version: target_ver.to_string(),
            tag,
            target: target.to_string(),
            archive: None,
            sha256: None,
            installed_path: None,
            message: format!("da {current} is already up to date (latest: {target_ver})."),
        });
    }

    if options.check_only {
        return Ok(UpdateOutcome {
            ok: true,
            status: UpdateStatus::UpdateAvailable,
            current_version: current.to_string(),
            target_version: target_ver.to_string(),
            tag: tag.clone(),
            target: target.to_string(),
            archive: Some(archive_name_for(&tag, target)),
            sha256: None,
            installed_path: None,
            message: format!(
                "Update available: da {current} -> {target_ver} ({tag}). Run `da update` to install."
            ),
        });
    }

    let base_url = format!("{}/{tag}", options.download_url.trim_end_matches('/'));
    let checksums_url = format!("{base_url}/SHA256SUMS");
    let checksums_bytes = http_get_bytes(&checksums_url, options.timeout_ms, MAX_CHECKSUMS_BYTES)?;
    let checksums_text = String::from_utf8(checksums_bytes).map_err(|_| {
        UpdateError::environment(format!(
            "downloaded `{checksums_url}` is not valid UTF-8; aborting update"
        ))
    })?;
    let sums = parse_sha256sums(&checksums_text);

    let (resolved_target, archive_name, expected_sha256) =
        select_archive_checksum(&sums, &tag, target)?;
    let archive_url = format!("{base_url}/{archive_name}");
    let archive_bytes = http_get_bytes(&archive_url, options.timeout_ms, MAX_ARCHIVE_BYTES)?;

    let actual_sha256 = crate::core::sha256::hex(&archive_bytes);
    if actual_sha256 != expected_sha256 {
        return Err(UpdateError::environment(format!(
            "SHA-256 checksum mismatch for `{archive_name}` (expected {expected_sha256}, got {actual_sha256}); nothing was installed"
        )));
    }

    let temp_dir = TempDirGuard::new("da-update")?;
    let archive_path = temp_dir.path().join(&archive_name);
    fs::write(&archive_path, &archive_bytes).map_err(|error| {
        UpdateError::environment(format!(
            "could not write downloaded archive `{}`: {error}",
            archive_path.display()
        ))
    })?;

    let extracted_bin = extract_binary(&archive_path, temp_dir.path(), &tag, &resolved_target)?;

    let install_target = match &options.target_exe {
        Some(path) => path.clone(),
        None => std::env::current_exe().map_err(|error| {
            UpdateError::environment(format!(
                "could not locate the current `da` executable: {error}"
            ))
        })?,
    };

    replace_executable(&install_target, &extracted_bin)?;

    let installed_display = install_target.display().to_string();
    Ok(UpdateOutcome {
        ok: true,
        status: UpdateStatus::Updated,
        current_version: current.to_string(),
        target_version: target_ver.to_string(),
        tag,
        target: resolved_target,
        archive: Some(archive_name),
        sha256: Some(actual_sha256),
        installed_path: Some(installed_display.clone()),
        message: format!("Updated da {current} -> {target_ver} at {installed_display}."),
    })
}

#[cfg(feature = "http")]
fn select_archive_checksum(
    sums: &BTreeMap<String, String>,
    tag: &str,
    preferred_target: &str,
) -> Result<(String, String, String), UpdateError> {
    let mut candidates = vec![preferred_target.to_string()];
    // Match `install.ps1`: Windows ARM64 can fall back to x86_64 emulation if needed.
    if preferred_target == "aarch64-pc-windows-msvc" {
        candidates.push("x86_64-pc-windows-msvc".to_string());
    }
    for candidate in candidates {
        let archive = archive_name_for(tag, &candidate);
        if let Some(expected) = sums.get(&archive) {
            return Ok((candidate, archive, expected.clone()));
        }
    }
    let expected_archive = archive_name_for(tag, preferred_target);
    Err(UpdateError::environment(format!(
        "SHA256SUMS for {tag} has no entry for `{expected_archive}`; refusing unverified install"
    )))
}

#[cfg(feature = "http")]
fn resolve_latest_tag(releases_url: &str, timeout_ms: u64) -> Result<String, UpdateError> {
    if let Some(tag) = extract_tag_from_release_url(releases_url) {
        return Ok(tag);
    }

    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(std::time::Duration::from_millis(timeout_ms)))
        .build();
    let agent: ureq::Agent = config.into();
    let user_agent = format!(
        "da-updater/{} (https://github.com/LnYo-Cly/do-anything)",
        env!("CARGO_PKG_VERSION")
    );

    let mut current_url = releases_url.to_string();
    for _ in 0..MAX_REDIRECT_HOPS {
        let response = agent
            .head(&current_url)
            .header("User-Agent", &user_agent)
            .call()
            .map_err(|err| classify_ureq_error(&current_url, err))?;

        let status = response.status().as_u16();
        let response = if status == 405 {
            agent
                .get(&current_url)
                .header("User-Agent", &user_agent)
                .call()
                .map_err(|err| classify_ureq_error(&current_url, err))?
        } else {
            response
        };

        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let Some(location) = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
            else {
                return Err(UpdateError::environment(format!(
                    "redirect from `{current_url}` did not include a `Location` header; pass `--version vX.Y.Z` explicitly"
                )));
            };
            let next_url = resolve_redirect_url(&current_url, location)?;
            if let Some(tag) = extract_tag_from_release_url(&next_url) {
                return Ok(tag);
            }
            current_url = next_url;
            continue;
        }

        if status >= 400 {
            return Err(UpdateError::environment(format!(
                "could not resolve latest release from `{current_url}` (HTTP {status}); pass `--version vX.Y.Z` or set `{ENV_DOWNLOAD_URL}`"
            )));
        }

        return Err(UpdateError::environment(format!(
            "could not determine the latest release tag from `{current_url}` (HTTP {status}); pass `--version vX.Y.Z` explicitly"
        )));
    }

    Err(UpdateError::environment(format!(
        "too many redirects while resolving `{releases_url}`; pass `--version vX.Y.Z` explicitly"
    )))
}

#[cfg(feature = "http")]
fn resolve_redirect_url(base_url: &str, location: &str) -> Result<String, UpdateError> {
    let loc = location.trim();
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return Ok(loc.to_string());
    }
    if !loc.starts_with('/') {
        return Err(UpdateError::environment(format!(
            "unsupported relative redirect location `{loc}` from `{base_url}`"
        )));
    }
    let Some(scheme_idx) = base_url.find("://") else {
        return Err(UpdateError::environment(format!(
            "could not parse redirect base `{base_url}`"
        )));
    };
    let after_scheme = &base_url[scheme_idx + 3..];
    let authority = after_scheme.split('/').next().unwrap_or(after_scheme);
    let scheme = &base_url[..scheme_idx];
    Ok(format!("{scheme}://{authority}{loc}"))
}

#[cfg(feature = "http")]
fn http_get_bytes(url: &str, timeout_ms: u64, limit_bytes: u64) -> Result<Vec<u8>, UpdateError> {
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(MAX_REDIRECT_HOPS as u32)
        .timeout_global(Some(std::time::Duration::from_millis(timeout_ms)))
        .build();
    let agent: ureq::Agent = config.into();
    let user_agent = format!(
        "da-updater/{} (https://github.com/LnYo-Cly/do-anything)",
        env!("CARGO_PKG_VERSION")
    );

    let response = agent
        .get(url)
        .header("User-Agent", &user_agent)
        .call()
        .map_err(|err| classify_ureq_error(url, err))?;

    let status = response.status().as_u16();
    if status != 200 {
        return Err(UpdateError::environment(format!(
            "could not download `{url}` (HTTP {status})"
        )));
    }

    response
        .into_body()
        .with_config()
        .limit(limit_bytes)
        .read_to_vec()
        .map_err(|err| classify_ureq_error(url, err))
}

#[cfg(feature = "http")]
fn classify_ureq_error(url: &str, error: ureq::Error) -> UpdateError {
    match error {
        ureq::Error::Timeout(_) => {
            UpdateError::timeout(format!("request to `{url}` timed out: {error}"))
        }
        ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::TimedOut => {
            UpdateError::timeout(format!("request to `{url}` timed out: {io}"))
        }
        other => UpdateError::environment(format!("request to `{url}` failed: {other}")),
    }
}

/// Extracts `da-{tag}-{target}/da[.exe]` from a verified `.tar.gz` or `.zip` archive.
pub fn extract_binary(
    archive_path: &Path,
    dest_dir: &Path,
    tag: &str,
    target: &str,
) -> Result<PathBuf, UpdateError> {
    let is_zip = archive_path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"));

    if is_zip {
        extract_zip(archive_path, dest_dir)?;
    } else {
        let output = Command::new("tar")
            .arg("-xzf")
            .arg(archive_path)
            .arg("-C")
            .arg(dest_dir)
            .output()
            .map_err(|error| {
                UpdateError::environment(format!(
                    "failed to invoke `tar` to extract `{}`: {error}",
                    archive_path.display()
                ))
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(UpdateError::environment(format!(
                "`tar` failed to extract `{}`: {}",
                archive_path.display(),
                stderr.trim()
            )));
        }
    }

    let expected_rel = PathBuf::from(format!("da-{tag}-{target}")).join(binary_name_for(target));
    let candidate = dest_dir.join(&expected_rel);
    if !candidate.is_file() {
        return Err(UpdateError::environment(format!(
            "extracted archive is missing expected binary `{}`",
            expected_rel.display()
        )));
    }

    let canonical_root = fs::canonicalize(dest_dir).map_err(|error| {
        UpdateError::environment(format!("could not canonicalize temp directory: {error}"))
    })?;
    let canonical_bin = fs::canonicalize(&candidate).map_err(|error| {
        UpdateError::environment(format!("could not canonicalize extracted binary: {error}"))
    })?;
    if !canonical_bin.starts_with(&canonical_root) {
        return Err(UpdateError::environment(
            "extracted binary resolves outside the temporary staging directory; aborting",
        ));
    }

    let metadata = fs::metadata(&canonical_bin).map_err(|error| {
        UpdateError::environment(format!("could not inspect extracted binary: {error}"))
    })?;
    if metadata.len() == 0 {
        return Err(UpdateError::environment(
            "extracted binary is empty; aborting update",
        ));
    }

    Ok(canonical_bin)
}

fn extract_zip(archive_path: &Path, dest_dir: &Path) -> Result<(), UpdateError> {
    #[cfg(windows)]
    {
        // Windows 10 1803+ and Windows 11 ship bsdtar (`tar.exe`), which handles `.zip`
        // archives directly and starts much faster than PowerShell.
        if let Ok(output) = Command::new("tar.exe")
            .arg("-xf")
            .arg(archive_path)
            .arg("-C")
            .arg(dest_dir)
            .output()
            && output.status.success()
        {
            return Ok(());
        }

        let ps_archive = escape_ps_single_quoted(&archive_path.display().to_string());
        let ps_dest = escape_ps_single_quoted(&dest_dir.display().to_string());
        let script = format!(
            "Expand-Archive -LiteralPath '{ps_archive}' -DestinationPath '{ps_dest}' -Force"
        );
        let output = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .map_err(|error| {
                UpdateError::environment(format!(
                    "failed to extract `{}` with `tar.exe` or PowerShell: {error}",
                    archive_path.display()
                ))
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(UpdateError::environment(format!(
                "PowerShell Expand-Archive failed for `{}`: {}",
                archive_path.display(),
                stderr.trim()
            )));
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        if let Ok(output) = Command::new("unzip")
            .arg("-q")
            .arg("-o")
            .arg(archive_path)
            .arg("-d")
            .arg(dest_dir)
            .output()
            && output.status.success()
        {
            return Ok(());
        }
        let output = Command::new("tar")
            .arg("-xf")
            .arg(archive_path)
            .arg("-C")
            .arg(dest_dir)
            .output()
            .map_err(|error| {
                UpdateError::environment(format!(
                    "failed to extract zip `{}` with `unzip` or `tar`: {error}",
                    archive_path.display()
                ))
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(UpdateError::environment(format!(
                "could not extract zip `{}`: {}",
                archive_path.display(),
                stderr.trim()
            )));
        }
        Ok(())
    }
}

#[cfg(windows)]
fn escape_ps_single_quoted(value: &str) -> String {
    value.replace('\'', "''")
}

/// Atomically replaces `target_exe` with `staged_binary`.
///
/// On Unix, stages a sibling file with `0755` permissions and performs an atomic
/// `rename`. On Windows, moves the running binary aside to `<exe>.old`, moves the
/// staged binary into place, and rolls back if the second rename fails.
pub fn replace_executable(target_exe: &Path, staged_binary: &Path) -> Result<(), UpdateError> {
    let parent = target_exe.parent().ok_or_else(|| {
        UpdateError::environment(format!(
            "executable path `{}` has no parent directory",
            target_exe.display()
        ))
    })?;
    fs::create_dir_all(parent).map_err(|error| {
        UpdateError::environment(format!(
            "could not create install directory `{}`: {error}",
            parent.display()
        ))
    })?;

    let file_name = target_exe
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            UpdateError::environment(format!(
                "executable path `{}` has no valid file name",
                target_exe.display()
            ))
        })?;

    let nonce = unique_nonce();
    let staged_sibling = parent.join(format!(".{file_name}.update-{nonce}.new"));
    fs::copy(staged_binary, &staged_sibling).map_err(|error| {
        UpdateError::environment(format!(
            "could not stage new binary in `{}` (check write permissions): {error}",
            parent.display()
        ))
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        if let Err(error) = fs::set_permissions(&staged_sibling, perms) {
            let _ = fs::remove_file(&staged_sibling);
            return Err(UpdateError::environment(format!(
                "could not set executable permissions on `{}`: {error}",
                staged_sibling.display()
            )));
        }
        if let Err(error) = fs::rename(&staged_sibling, target_exe) {
            let _ = fs::remove_file(&staged_sibling);
            return Err(UpdateError::environment(format!(
                "could not replace `{}`: {error}",
                target_exe.display()
            )));
        }
        Ok(())
    }

    #[cfg(windows)]
    {
        let backup = parent.join(format!("{file_name}.old"));
        // Clean up any leftover backup from a previous self-update.
        let _ = fs::remove_file(&backup);

        let moved_existing = if target_exe.exists() {
            if let Err(error) = fs::rename(target_exe, &backup) {
                let _ = fs::remove_file(&staged_sibling);
                return Err(UpdateError::environment(format!(
                    "could not move existing binary `{}` aside (check write permissions): {error}",
                    target_exe.display()
                )));
            }
            true
        } else {
            false
        };

        if let Err(error) = fs::rename(&staged_sibling, target_exe) {
            let _ = fs::remove_file(&staged_sibling);
            if moved_existing {
                let _ = fs::rename(&backup, target_exe);
            }
            return Err(UpdateError::environment(format!(
                "could not move new binary into `{}`: {error}",
                target_exe.display()
            )));
        }

        // Best-effort removal: succeeds when replacing a non-running file; on a
        // running Windows executable, the `.old` file is cleaned on the next update.
        let _ = fs::remove_file(&backup);
        Ok(())
    }
}

fn unique_nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

#[cfg(feature = "http")]
struct TempDirGuard {
    path: PathBuf,
}

#[cfg(feature = "http")]
impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, UpdateError> {
        let base = std::env::temp_dir();
        for attempt in 0..8u32 {
            let candidate = base.join(format!("{prefix}-{}-{attempt}", unique_nonce()));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(UpdateError::environment(format!(
                        "could not create temporary directory `{}`: {err}",
                        candidate.display()
                    )));
                }
            }
        }
        Err(UpdateError::environment(
            "could not allocate a unique temporary staging directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(feature = "http")]
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_compares_semver_with_and_without_v_and_prerelease() {
        let v010 = SemVer::parse("v0.1.0").expect("v0.1.0 must parse");
        let v011 = SemVer::parse("0.1.1").expect("0.1.1 must parse");
        let v020_rc1 = SemVer::parse("v0.2.0-rc.1").expect("rc.1 must parse");
        let v020_rc2 = SemVer::parse("v0.2.0-rc.2").expect("rc.2 must parse");
        let v020 = SemVer::parse("0.2.0").expect("0.2.0 must parse");

        assert!(v010 < v011);
        assert!(v011 < v020_rc1);
        assert!(v020_rc1 < v020_rc2);
        assert!(v020_rc2 < v020);
        assert_eq!(v020.tag(), "v0.2.0");
        assert_eq!(v020_rc1.tag(), "v0.2.0-rc.1");

        assert!(SemVer::parse("not-a-version").is_err());
        assert!(SemVer::parse("1.2").is_err());
        assert!(SemVer::parse("1.2.3-").is_err());
    }

    #[test]
    fn parses_gnu_and_binary_sha256sums_lines() {
        let good = "a".repeat(64);
        let upper = "B".repeat(64);
        let text = format!(
            "# comment\n\
             {good}  da-v0.2.0-x86_64-unknown-linux-musl.tar.gz\n\
             {upper} *da-v0.2.0-x86_64-pc-windows-msvc.zip\n\
             short-hash  ignored.zip\n"
        );
        let map = parse_sha256sums(&text);
        assert_eq!(map.len(), 2);
        assert_eq!(
            map.get("da-v0.2.0-x86_64-unknown-linux-musl.tar.gz"),
            Some(&good)
        );
        assert_eq!(
            map.get("da-v0.2.0-x86_64-pc-windows-msvc.zip"),
            Some(&"b".repeat(64))
        );
    }

    #[test]
    fn extracts_release_tag_from_redirect_urls() {
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/LnYo-Cly/do-anything/releases/tag/v0.2.0"
            ),
            Some("v0.2.0".to_string())
        );
        assert_eq!(
            extract_tag_from_release_url("http://127.0.0.1:8080/releases/tag/v1.0.0-rc.1?foo=bar"),
            Some("v1.0.0-rc.1".to_string())
        );
        assert_eq!(
            extract_tag_from_release_url("https://github.com/LnYo-Cly/do-anything/releases/latest"),
            None
        );
    }

    #[test]
    fn archive_and_binary_names_match_release_workflow() {
        assert_eq!(
            archive_name_for("v0.2.0", "x86_64-unknown-linux-musl"),
            "da-v0.2.0-x86_64-unknown-linux-musl.tar.gz"
        );
        assert_eq!(
            archive_name_for("v0.2.0", "aarch64-apple-darwin"),
            "da-v0.2.0-aarch64-apple-darwin.tar.gz"
        );
        assert_eq!(
            archive_name_for("v0.2.0", "x86_64-pc-windows-msvc"),
            "da-v0.2.0-x86_64-pc-windows-msvc.zip"
        );
        assert_eq!(binary_name_for("x86_64-unknown-linux-musl"), "da");
        assert_eq!(binary_name_for("x86_64-pc-windows-msvc"), "da.exe");
    }

    #[test]
    fn replaces_existing_executable_safely_in_temp_directory() {
        let dir = std::env::temp_dir().join(format!("da-replace-test-{}", unique_nonce()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let target_name = if cfg!(windows) { "da.exe" } else { "da" };
        let existing = dir.join(target_name);
        let staged = dir.join("staged.bin");
        fs::write(&existing, b"old-binary-v0.1.0").expect("write old");
        fs::write(&staged, b"new-binary-v0.2.0").expect("write new");

        replace_executable(&existing, &staged).expect("replace executable");

        let bytes = fs::read(&existing).expect("read replaced");
        assert_eq!(bytes, b"new-binary-v0.2.0");
        let _ = fs::remove_dir_all(&dir);
    }
}

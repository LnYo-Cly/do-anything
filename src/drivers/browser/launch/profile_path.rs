//! Validates and removes profile directories.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProfileEntry {
    Missing,
    Directory,
    Unsafe,
}

/// Validates that `profile` is a safe named persistent profile directory
/// matching `name` without traversal, symlinks, or non-canonical segments.
pub(crate) fn validate_named_profile_path(profile: &Path, name: &str) -> Result<(), String> {
    validate_profile_name(name)?;
    let raw = profile
        .to_str()
        .ok_or_else(|| "named browser profile path must be valid UTF-8".to_string())?;
    if raw.is_empty() {
        return Err("named browser profile path must not be empty".to_string());
    }
    if !profile.is_absolute() {
        return Err(format!(
            "refusing unsafe named browser profile `{raw}`: path must be absolute"
        ));
    }
    if raw.ends_with('/')
        || raw.ends_with('\\')
        || raw.ends_with("/.")
        || raw.ends_with("\\.")
        || raw.contains("/./")
        || raw.contains("\\.\\")
        || raw.contains("/.\\")
        || raw.contains("\\./")
    {
        return Err(format!(
            "refusing unsafe named browser profile `{raw}`: path must be canonical"
        ));
    }
    if profile
        .components()
        .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(format!(
            "refusing unsafe named browser profile `{raw}`: path must not contain `.` or `..`"
        ));
    }
    if profile.file_name().and_then(|n| n.to_str()) != Some(name) {
        return Err(format!(
            "refusing unsafe named browser profile `{raw}`: directory name does not match `{name}`"
        ));
    }
    match fs::symlink_metadata(profile) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_dir() => Err(format!(
            "refusing unsafe named browser profile `{raw}`: expected a regular directory"
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "could not inspect named browser profile `{raw}`: {error}"
        )),
    }
}

/// Pure validator checking that `profile` is a direct `da-chrome-profile-<pid>-<seq>`
/// child directory of `temp_root`, with no traversal or non-canonical segments.
pub(crate) fn validate_owned_profile_in(profile: &Path, temp_root: &Path) -> Result<(), String> {
    let raw = profile
        .to_str()
        .ok_or_else(|| "browser profile path must be valid UTF-8".to_string())?;
    if raw.is_empty() {
        return Err("browser profile path must not be empty".to_string());
    }
    if !profile.is_absolute() || !temp_root.is_absolute() {
        return Err(format!(
            "refusing unowned browser profile `{raw}`: path must be absolute"
        ));
    }
    if raw.ends_with('/')
        || raw.ends_with('\\')
        || raw.ends_with("/.")
        || raw.ends_with("\\.")
        || raw.contains("/./")
        || raw.contains("\\.\\")
        || raw.contains("/.\\")
        || raw.contains("\\./")
    {
        return Err(format!(
            "refusing unowned browser profile `{raw}`: path must be canonical"
        ));
    }
    if profile
        .components()
        .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(format!(
            "refusing unowned browser profile `{raw}`: path must not contain `.` or `..`"
        ));
    }

    let temp_components: Vec<Component<'_>> = temp_root.components().collect();
    let profile_components: Vec<Component<'_>> = profile.components().collect();
    if profile_components.len() != temp_components.len() + 1 {
        return Err(format!(
            "refusing unowned browser profile `{raw}`: expected a direct child of `{}`",
            temp_root.display()
        ));
    }
    if !profile_components[..temp_components.len()]
        .iter()
        .zip(temp_components.iter())
        .all(|(left, right)| same_path_component(*left, *right))
    {
        return Err(format!(
            "refusing unowned browser profile `{raw}`: outside temporary root `{}`",
            temp_root.display()
        ));
    }

    let Some(Component::Normal(dir_name)) = profile_components.last() else {
        return Err(format!(
            "refusing unowned browser profile `{raw}`: invalid directory name"
        ));
    };
    let Some(dir_name) = dir_name.to_str() else {
        return Err(format!(
            "refusing unowned browser profile `{raw}`: non-UTF-8 directory name"
        ));
    };
    if !is_owned_profile_dir_name(dir_name) {
        return Err(format!(
            "refusing unowned browser profile `{raw}`: directory name `{dir_name}` is not owned by `da`"
        ));
    }
    Ok(())
}

pub(crate) fn same_path_component(left: Component<'_>, right: Component<'_>) -> bool {
    #[cfg(windows)]
    match (left, right) {
        (Component::RootDir, Component::RootDir) => true,
        (Component::Prefix(a), Component::Prefix(b)) => a
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy()),
        (Component::Normal(a), Component::Normal(b)) => a
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy()),
        _ => false,
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

pub(crate) fn is_owned_profile_dir_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(PROFILE_PREFIX) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix('-') else {
        return false;
    };
    let Some((pid_part, seq_part)) = rest.split_once('-') else {
        return false;
    };
    !pid_part.is_empty()
        && pid_part.bytes().all(|byte| byte.is_ascii_digit())
        && pid_part.parse::<u32>().is_ok_and(|pid| pid > 0)
        && !seq_part.is_empty()
        && seq_part.bytes().all(|byte| byte.is_ascii_digit())
        && seq_part.parse::<u64>().is_ok()
}

pub(crate) fn inspect_profile_entry(path: &Path) -> Result<ProfileEntry, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                Ok(ProfileEntry::Unsafe)
            } else {
                Ok(ProfileEntry::Directory)
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(ProfileEntry::Missing),
        Err(error) => Err(format!(
            "could not inspect temporary browser profile `{}`: {error}",
            path.display()
        )),
    }
}

/// Removes the temporary profile after validating ownership and rejecting symlinks,
/// retrying while Windows releases its handles.
pub(crate) fn remove_profile(profile: &Path) -> Result<(), String> {
    remove_profile_with(
        profile,
        &std::env::temp_dir(),
        inspect_profile_entry,
        |path| fs::remove_dir_all(path),
    )
}

pub(crate) fn remove_profile_with<I, R>(
    profile: &Path,
    temp_root: &Path,
    mut inspect_entry: I,
    mut remove_dir_all: R,
) -> Result<(), String>
where
    I: FnMut(&Path) -> Result<ProfileEntry, String>,
    R: FnMut(&Path) -> std::io::Result<()>,
{
    validate_owned_profile_in(profile, temp_root)?;
    match inspect_entry(profile)? {
        ProfileEntry::Missing => return Ok(()),
        ProfileEntry::Unsafe => {
            return Err(format!(
                "refusing to remove unowned or non-directory browser profile `{}`",
                profile.display()
            ));
        }
        ProfileEntry::Directory => {}
    }

    let mut last = None;
    for _ in 0..40 {
        match remove_dir_all(profile) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                last = Some(error);
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
    let error = last.map_or_else(|| "unknown error".to_string(), |error| error.to_string());
    Err(format!(
        "could not remove the temporary browser profile `{}`: {error}",
        profile.display()
    ))
}

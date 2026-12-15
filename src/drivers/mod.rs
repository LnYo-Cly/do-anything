//! Built-in drivers and observers.
//!
//! Each driver and observer registers through [`crate::core::registry`], the
//! same way an external one would.

use crate::core::registry::Registry;

#[cfg(feature = "android")]
pub mod android;
#[cfg(feature = "browser")]
pub mod browser;
#[cfg(feature = "cli")]
pub mod cli;
#[cfg(feature = "db")]
pub mod db;
#[cfg(feature = "desktop")]
pub mod desktop;
#[cfg(feature = "fs")]
pub mod fs;
#[cfg(feature = "http")]
pub mod http;
#[cfg(feature = "log")]
pub mod log;
#[cfg(feature = "proc")]
pub mod proc;
#[cfg(feature = "redis")]
pub mod redis;
#[cfg(feature = "shell")]
pub mod shell;
#[cfg(any(feature = "browser", feature = "android", feature = "desktop"))]
pub mod vision;

/// Registers every driver enabled at build time.
pub fn register(registry: &mut Registry) -> Result<(), String> {
    #[cfg(feature = "android")]
    {
        android::register(registry)?;
    }
    #[cfg(feature = "browser")]
    {
        browser::register(registry)?;
    }
    #[cfg(feature = "cli")]
    {
        cli::register(registry)?;
    }
    #[cfg(feature = "db")]
    {
        db::register(registry)?;
    }
    #[cfg(feature = "desktop")]
    {
        desktop::register(registry)?;
    }
    #[cfg(feature = "http")]
    {
        http::register(registry)?;
    }
    #[cfg(feature = "proc")]
    {
        proc::register(registry)?;
    }
    #[cfg(feature = "redis")]
    {
        redis::register(registry)?;
    }
    #[cfg(feature = "shell")]
    {
        shell::register(registry)?;
    }
    #[cfg(feature = "ai")]
    {
        crate::run_ai::register_schema_steps(registry)?;
    }
    #[cfg(not(any(
        feature = "ai",
        feature = "android",
        feature = "browser",
        feature = "cli",
        feature = "db",
        feature = "desktop",
        feature = "http",
        feature = "proc",
        feature = "redis",
        feature = "shell"
    )))]
    {
        let _ = registry;
    }
    Ok(())
}

/// Registers every observer enabled at build time.
pub fn register_observers(registry: &mut Registry) -> Result<(), String> {
    #[cfg(feature = "fs")]
    {
        fs::register(registry)?;
    }
    #[cfg(feature = "log")]
    {
        log::register(registry)?;
    }
    #[cfg(not(any(feature = "fs", feature = "log")))]
    {
        let _ = registry;
    }
    Ok(())
}

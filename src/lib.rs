//! Library target for `do-anything` and its `da` binary.
//!
//! For embedded Rust tests (`cargo test`), start with the fluent facade in
//! [`sdk`] (`Da`, `CaseBuilder`, `StepBuilder`, and `LiveSession`). The
//! command-line entry point lives in `src/main.rs`.

#[cfg(feature = "live-preview")]
pub mod browser_bridge;
pub mod compare;
pub mod core;
pub mod doctor;
pub mod drivers;
pub mod exit;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod optimize;
#[cfg(feature = "live-preview")]
pub mod playground;
#[cfg(feature = "plugin")]
pub mod plugin;
pub mod record;
pub mod repair;
pub mod report;
pub mod run_ai;
pub mod sdk;
#[cfg(feature = "desktop")]
pub mod sdk_desktop;
pub mod session;
#[cfg(feature = "live-preview")]
pub mod studio;
pub mod update;
pub mod workspace;

/// Dialect identifier of the case file schema.
///
/// It lives here rather than in `core` because the layering guard in
/// `tests/architecture.rs` refuses the `http` prefix anywhere under
/// `src/core/`, and this identifier begins with it. The value names a
/// specification; it is not a test target.
pub const CASE_SCHEMA_DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";

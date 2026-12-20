//! Consolidated integration test crate (`it_sessions`) sharing one compiled
//! `tests/support/mod.rs` and one link step to cut build and CI latency.

#[path = "../support/mod.rs"]
mod support;

mod allow_ai;
mod browser_session;
mod daemon;
mod live_preview;
mod mcp;
mod model_hooks;
mod optimize;
mod playground_bridge;
mod repair;
mod session_cli;
mod session_hybrid;
mod session_replay;
mod sessions;
mod shadow_dom;
mod studio;
mod vision_cross_driver;

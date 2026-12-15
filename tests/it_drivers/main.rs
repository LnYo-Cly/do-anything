//! Consolidated integration test crate (`it_drivers`) sharing one compiled
//! `tests/support/mod.rs` and one link step to cut build and CI latency.

#[path = "../support/mod.rs"]
mod support;

mod android;
mod db;
mod desktop_primitives;
mod http_device_plugin;
mod mobile_plugins;
mod plugin;
mod redis;
mod shell;

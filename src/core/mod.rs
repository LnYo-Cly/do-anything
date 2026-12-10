//! Domain-neutral engine.
//!
//! This module holds the case model, the step registry, the event bus, the
//! runner, assertions and result rendering. It never mentions a concrete test
//! target: concrete steps are registered by the caller through
//! [`registry::Registry`]. A test in `tests/architecture.rs` enforces that.

pub mod assert;
pub mod bundle;
pub mod case;
pub mod data;
pub mod events;
pub mod filter;
pub mod lock;
pub mod observer;
pub mod output;
pub mod paths;
pub mod registry;
pub mod repeat;
pub mod report;
pub mod runner;
pub mod schema;
pub mod secrets;
pub mod session;
pub mod sha256;
pub mod strength;

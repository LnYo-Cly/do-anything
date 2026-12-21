//! Consolidated integration test crate (`it_core`) sharing one compiled
//! `tests/support/mod.rs` and one link step to cut build and CI latency.

#[path = "../support/mod.rs"]
mod support;

mod cli;
mod compare;
mod data_batch;
mod doctor;
mod filter;
mod finally;
mod fs_watch;
mod hooks;
mod jobs;
mod lint;
mod manifest;
mod observers;
mod on_overlay;
mod optional;
mod proc;
mod record;
mod repeat;
mod repeat_failures;
mod report;
mod retry;
mod run_controls;
mod sdk;
mod selection;
mod self_suite;
mod traceability;
mod update;
mod vars;
mod workspace;

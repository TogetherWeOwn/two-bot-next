#![cfg(test)]
//! Scheduler dispatch around the Events single-flight entry point.
//!
//! `Context::run_tick` is the one routing call the `serve` closure makes:
//! Events ticks go through the shared `JobGate` (a held gate skips at once
//! with `Ok` and no fetch), while every other kind runs direct via
//! `run_once` and never touches the gate. Same offline doubles as the
//! `JobGate` acceptance suite (mock REST, lazy refused pool). Unlike that
//! protected file, this dispatch layer is owned here and may change with it.

#[allow(dead_code)]
const GUILD: &str = "2222";

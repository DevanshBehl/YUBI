//! Yubi Problem 3: deterministic in-process LOB simulator with an adversarially
//! robust market-making agent. See `YUBI_MM_SPEC.md`.
//!
//! Modules are added milestone by milestone (spec §12).

pub mod agent;
pub mod bench;
pub mod config;
pub mod engine;
pub mod estimators;
pub mod ledger;
pub mod metrics;
pub mod replay;
pub mod report;
pub mod risk;
pub mod sim;
pub mod toxicity;

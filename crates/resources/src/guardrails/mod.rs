//! Guardrails pipeline: linear-time input/output inspection, PII redaction,
//! prompt-injection blocking, metadata-only hit tracking, and rolling user/app lockouts.

pub mod admin;
pub(crate) mod cache;
mod card_scan;
pub mod engine;
mod hits;
pub(crate) mod output;
mod patterns;
pub(crate) mod prepared;
pub mod runtime;
mod structured_json;
mod tool_json;

#[cfg(test)]
mod eval_table_cases;
#[cfg(test)]
mod eval_table_tests;

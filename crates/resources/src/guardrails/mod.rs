//! Guardrails pipeline: linear-time input/output inspection, PII redaction,
//! prompt-injection blocking, metadata-only hit tracking, and rolling user/app lockouts.

pub mod admin;
pub mod engine;
pub(crate) mod output;
mod patterns;
pub mod runtime;
mod structured_json;
mod tool_json;

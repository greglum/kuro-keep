//! Guardrails pipeline: linear-time input/output inspection, PII redaction,
//! prompt-injection blocking, metadata-only hit tracking, and rolling user/app lockouts.

pub mod admin;
pub mod engine;
mod patterns;
pub mod runtime;
pub(crate) mod stream;

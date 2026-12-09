#![allow(clippy::unwrap_used)] // Test setup failures should panic.
//! Consolidated integration test binary for the `resources` crate.

mod common;

mod admission_race;
mod anthropic_conformance;
mod cohere_conformance;
mod connection_pricing;
mod connection_secret_files;
mod connections;
mod contract;
mod corpus_grants;
mod corpus_ingestion;
mod corpus_ingestion_retention;
mod corpus_ingestion_safety;
mod decide;
mod gemini_conformance;
mod ledger_confirmation;
mod openai_conformance;
mod paid;
mod paid_failures;
mod paid_limits;
mod paid_recovery;
mod search_authz_revalidation;
mod search_conformance;
mod search_managed;
mod sql_admin;
mod sql_mssql;
mod sql_mysql;
mod sql_vector;
mod usage;

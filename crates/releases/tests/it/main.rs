//! Consolidated integration test binary for `releases` (MW_TEST_DATABASE_URL).

mod preview_security_support;
mod support;

mod activation_time;
mod disk_full;
mod egress;
mod pool_close;
mod preview_security;
mod protected_fetch_site;
mod releases;
mod restart;
mod retention;
mod upload_failures;

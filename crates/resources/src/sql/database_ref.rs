//! Scope of a SQL or vector resource's `database_url` reference. An operator picks the reference,
//! and the resource then connects to the host named in its value, so the reference must not
//! reach an arbitrary host file or environment variable: environment references must be
//! `env:MW_*`, and file references must name a file inside `/run/secrets` (compose secrets) or
//! `connection_secrets_dir`, read under the connection-secret rules (`connection/secrets.rs`: a
//! regular file of at most 16 KiB, no symlink anywhere below the directory). The control
//! database URL and OIDC secret refusal (`ResourceConfig::check_database_ref`) still applies.

use std::path::{Path, PathBuf};

use kernel::{
    Kernel,
    secret::{Secret, SecretRef},
};

use crate::connection::secrets;

const ENV_PREFIX: &str = "MW_";
const RUN_SECRETS: &str = "/run/secrets";

pub const OUT_OF_SCOPE: &str =
    "database_url must be env:MW_* or a file inside /run/secrets or connection_secrets_dir";

/// The lexical rule, checked before any read: `Ok(None)` for an in-scope environment
/// reference, `Ok(Some(dir))` for a file reference and the directory it is read under.
fn scope(r: &SecretRef, secrets_dir: &Path) -> Result<Option<PathBuf>, &'static str> {
    match r {
        SecretRef::Env(n) if n.len() > ENV_PREFIX.len() && n.starts_with(ENV_PREFIX) => Ok(None),
        SecretRef::Env(_) => Err(OUT_OF_SCOPE),
        SecretRef::File(p) => [Path::new(RUN_SECRETS), secrets_dir]
            .into_iter()
            .find(|dir| {
                Path::new(p)
                    .strip_prefix(dir)
                    .is_ok_and(|rest| !rest.as_os_str().is_empty())
            })
            .map(|dir| Some(dir.to_owned()))
            .ok_or(OUT_OF_SCOPE),
    }
}

/// Check a reference on save. A file that does not exist yet is accepted; one that exists must
/// already satisfy the read rules.
pub async fn check(r: &SecretRef, kernel: &Kernel) -> Result<(), &'static str> {
    match scope(r, &kernel.config.connection_secrets_dir)? {
        None => Ok(()),
        Some(dir) => secrets::check(r, &dir).await,
    }
}

/// Read a `database_url` under the scope rules. Errors are fixed text.
pub async fn resolve(r: &SecretRef, kernel: &Kernel) -> Result<Secret, &'static str> {
    match scope(r, &kernel.config.connection_secrets_dir)? {
        None => r
            .resolve_blocking_pool()
            .await
            .map_err(|_| "resource credential is unset"),
        Some(dir) => secrets::resolve(r, &dir).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scope_is_mw_env_or_the_two_secret_directories() {
        let dir = Path::new("/etc/middleware/connections");
        let r = |s: &str| SecretRef::try_from(s.to_owned()).expect("reference");
        for ok in [
            "env:MW_FACTS_READER_URL",
            "file:/run/secrets/sql_reader_url",
            "file:/etc/middleware/connections/facts-reader",
        ] {
            assert!(scope(&r(ok), dir).is_ok(), "{ok}");
        }
        for bad in [
            "env:DATABASE_URL",
            "env:MW_",
            "file:/etc/passwd",
            "file:/run/secrets",
            "file:/run/secrets-other/x",
            "file:/etc/middleware/connections",
        ] {
            assert_eq!(scope(&r(bad), dir), Err(OUT_OF_SCOPE), "{bad}");
        }
    }
}

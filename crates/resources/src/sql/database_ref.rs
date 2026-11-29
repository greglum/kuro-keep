//! Scope of a SQL or vector resource's `database_url` reference. An operator picks the reference,
//! and the resource then connects to the host named in its value, so the reference must not
//! reach an arbitrary host file or environment variable: environment references must be
//! `env:KUROKEEP_*` (or legacy `env:KUROGATE_*` / `env:MW_*`), and file references must name a file inside `/run/secrets` (compose secrets) or
//! `connection_secrets_dir`, read under the connection-secret rules (`connection/secrets.rs`: a
//! regular file of at most 16 KiB, no symlink anywhere below the directory). The control
//! database URL and OIDC secret refusal (`ResourceConfig::check_database_ref`) still applies.

use std::path::{Path, PathBuf};

use kernel::{
    Kernel,
    secret::{Secret, SecretRef},
};

use crate::connection::secrets;

const ENV_PREFIXES: &[&str] = &["KUROKEEP_", "KUROGATE_", "MW_"];
const RUN_SECRETS: &str = "/run/secrets";

pub const OUT_OF_SCOPE: &str = "database_url must be env:KUROKEEP_* (or legacy env:KUROGATE_* / env:MW_*) or a file inside /run/secrets or connection_secrets_dir";

/// The lexical rule, checked before any read: `Ok(None)` for an in-scope environment
/// reference, `Ok(Some(dir))` for a file reference and the directory it is read under.
fn scope(r: &SecretRef, secrets_dir: &Path) -> Result<Option<PathBuf>, &'static str> {
    match r {
        SecretRef::Env(n)
            if ENV_PREFIXES
                .iter()
                .any(|prefix| n.len() > prefix.len() && n.starts_with(prefix)) =>
        {
            Ok(None)
        }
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

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Compare two PostgreSQL connection strings (URL or libpq `key=value`) by canonical
/// `(host, port, database, username)` so query parameters (`application_name`, `sslmode`) or
/// alternate spellings cannot disguise the control database role as a separate writer.
pub fn same_pg_identity(a: &str, b: &str) -> bool {
    fn norm_host(h: &str) -> String {
        let lower = h.trim().to_ascii_lowercase();
        match lower.as_str() {
            "" | "localhost" | "127.0.0.1" | "::1" | "[::1]" => "loopback".to_owned(),
            _ => lower,
        }
    }
    fn parse_pg(raw: &str) -> Option<(String, u16, String, String)> {
        let t = raw.trim();
        if let Ok(u) = url::Url::parse(t)
            && matches!(u.scheme(), "postgres" | "postgresql")
        {
            let mut host = norm_host(u.host_str().unwrap_or("localhost"));
            let mut port = u.port().unwrap_or(5432);
            let mut db = percent_decode(u.path().trim_start_matches('/'));
            let mut user = percent_decode(u.username());
            for (k, v) in u.query_pairs() {
                match k.as_ref() {
                    "host" | "hostaddr" => host = norm_host(&v),
                    "port" => {
                        if let Ok(p) = v.parse() {
                            port = p;
                        }
                    }
                    "dbname" => db = v.into_owned(),
                    "user" => user = v.into_owned(),
                    _ => {}
                }
            }
            return Some((host, port, db, user));
        }
        let mut host = String::new();
        let mut port = 5432u16;
        let mut db = String::new();
        let mut user = String::new();
        let mut matched = false;
        for token in t.split_whitespace() {
            if let Some((k, v)) = token.split_once('=') {
                let val = v.trim_matches('\'').trim_matches('"');
                match k {
                    "host" | "hostaddr" => {
                        host = val.to_owned();
                        matched = true;
                    }
                    "port" => {
                        if let Ok(p) = val.parse() {
                            port = p;
                            matched = true;
                        }
                    }
                    "dbname" => {
                        db = val.to_owned();
                        matched = true;
                    }
                    "user" => {
                        user = val.to_owned();
                        matched = true;
                    }
                    _ => {}
                }
            }
        }
        matched.then(|| (norm_host(&host), port, db, user))
    }
    matches!((parse_pg(a), parse_pg(b)), (Some(x), Some(y)) if x == y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scope_is_kurokeep_or_legacy_env_or_the_two_secret_directories() {
        let dir = Path::new("/etc/middleware/connections");
        let r = |s: &str| SecretRef::try_from(s.to_owned()).expect("reference");
        for ok in [
            "env:KUROKEEP_FACTS_READER_URL",
            "env:KUROGATE_FACTS_READER_URL",
            "env:MW_FACTS_READER_URL",
            "file:/run/secrets/sql_reader_url",
            "file:/etc/middleware/connections/facts-reader",
        ] {
            assert!(scope(&r(ok), dir).is_ok(), "{ok}");
        }
        for bad in [
            "env:DATABASE_URL",
            "env:KUROKEEP_",
            "env:KUROGATE_",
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

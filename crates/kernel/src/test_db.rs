//! Test-only database bootstrap shared by the crates' integration harnesses
//! (`features = ["test-support"]` in dev-dependencies).

use std::env::VarError;

use sqlx::{Connection, PgConnection};

/// Resolve the test database URL (`KUROKEEP_TEST_DATABASE_URL` > `MW_TEST_DATABASE_URL` > `default`).
pub fn test_database_url(default: &str) -> String {
    test_database_url_with(default, |k| std::env::var(k))
}

/// Injectable-lookup variant of [`test_database_url`] for deterministic unit tests.
pub fn test_database_url_with(default: &str, lookup: impl FnMut(&str) -> Result<String, VarError>) -> String {
    crate::env::env_var_chain_with(&["KUROKEEP_TEST_DATABASE_URL", "MW_TEST_DATABASE_URL"], lookup)
        .unwrap_or_else(|| default.to_owned())
}

/// Create a per-harness database on the same disposable PostgreSQL server.
pub async fn create_isolated_database(url: &str, name: &str) -> String {
    let url = with_database(&url::Url::parse(url).expect("test database URL"), name);
    create_database(url.as_str(), false).await;
    url.into()
}

/// Point `url` at database `name`. SQLx applies a `dbname` query parameter after the path,
/// so drop it to keep the path authoritative.
fn with_database(url: &url::Url, name: &str) -> url::Url {
    let mut url = url.clone();
    let query: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key != "dbname")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    url.set_path(name);
    url
}

/// Create the database named by `url` through the server's `postgres` database, dropping it
/// first when `recreate`. The name must be a plain identifier. A database-name conflict is
/// accepted in either mode. Other `CREATE DATABASE` errors cause a panic with the original error.
pub async fn create_database(url: &str, recreate: bool) {
    let parsed = url::Url::parse(url).expect("test database URL");
    assert!(
        !parsed.query_pairs().any(|(key, _)| key == "dbname"),
        "test database URL must name its database in the path, not a dbname parameter"
    );
    let name = parsed.path().trim_start_matches('/');
    assert!(
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "test database name must be a plain identifier: {name:?}"
    );
    let admin_url = with_database(&parsed, "postgres");
    let mut admin = PgConnection::connect(admin_url.as_str())
        .await
        .expect("connect to the postgres database");
    if recreate {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"
        )))
        .execute(&mut admin)
        .await
        .expect("drop the test database");
    }
    if let Err(error) = sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
        .execute(&mut admin)
        .await
        && !error
            .as_database_error()
            .is_some_and(|db| match db.code().as_deref() {
                Some("42P04") => true,
                Some("23505") => db.constraint() == Some("pg_database_datname_index"),
                _ => false,
            })
    {
        panic!("create test database {name:?}: {error:?}");
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use sqlx::postgres::PgConnectOptions;

    #[test]
    fn generated_name_overrides_dbname_parameter() {
        let base =
            url::Url::parse("postgres://u:p@localhost:5432/placeholder?dbname=postgres&sslmode=disable")
                .expect("url");
        let url = super::with_database(&base, "mw_isolated");
        let options = PgConnectOptions::from_str(url.as_str()).expect("options");
        assert_eq!(options.get_database(), Some("mw_isolated"));
        assert_eq!(url.query(), Some("sslmode=disable"));
    }

    #[test]
    fn test_database_url_prefers_kurokeep_over_mw_and_skips_blank() {
        let lookup = |pairs: &[(&str, &str)]| {
            let map: std::collections::HashMap<String, String> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            move |k: &str| map.get(k).cloned().ok_or(std::env::VarError::NotPresent)
        };
        assert_eq!(
            super::test_database_url_with(
                "postgres://default",
                lookup(&[
                    ("KUROKEEP_TEST_DATABASE_URL", "postgres://kurokeep"),
                    ("MW_TEST_DATABASE_URL", "postgres://mw"),
                ]),
            ),
            "postgres://kurokeep"
        );
        assert_eq!(
            super::test_database_url_with(
                "postgres://default",
                lookup(&[
                    ("KUROKEEP_TEST_DATABASE_URL", "   "),
                    ("MW_TEST_DATABASE_URL", "postgres://mw"),
                ]),
            ),
            "postgres://mw"
        );
        assert_eq!(
            super::test_database_url_with("postgres://default", lookup(&[])),
            "postgres://default"
        );
    }
}

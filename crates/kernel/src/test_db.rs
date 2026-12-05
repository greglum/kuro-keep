//! Test-only database bootstrap shared by the crates' integration harnesses
//! (`features = ["test-support"]` in dev-dependencies).

use sqlx::{Connection, PgConnection};

/// Create a fresh database on the same test server for one harness instance.
pub async fn create_isolated_database(server_url: &str) -> String {
    let mut url = url::Url::parse(server_url).expect("test database URL");
    url.set_path(&format!("/mw_harness_{}", uuid::Uuid::new_v4().simple()));
    create_database(url.as_str(), false).await;
    url.into()
}

/// Create the database named by `url` through the server's `postgres` database, dropping it
/// first when `recreate`. The name must be a plain identifier. A database-name conflict is
/// accepted in either mode. Other `CREATE DATABASE` errors cause a panic with the original error.
pub async fn create_database(url: &str, recreate: bool) {
    let parsed = url::Url::parse(url).expect("test database URL");
    let name = parsed.path().trim_start_matches('/');
    assert!(
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "test database name must be a plain identifier: {name:?}"
    );
    let mut admin_url = parsed.clone();
    admin_url.set_path("/postgres");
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

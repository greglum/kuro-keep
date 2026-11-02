//! Recovery sets: a `pg_dump --format=custom` of the control database taken on an exported
//! snapshot, a tar of every validated release directory that snapshot references, and
//! `recovery-manifest.json` with digests. Restore is an operator procedure (docs/RECOVERY.md).

use std::{
    collections::BTreeMap,
    fs::File,
    io::BufWriter,
    path::{Path, PathBuf},
};

use kernel::Kernel;
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use percent_encoding::percent_decode_str;

use crate::{hash::digest_file, manifest::FileEntry};

const MANIFEST: &str = "recovery-manifest.json";
const DUMP: &str = "control.dump";
const ARTIFACTS: &str = "artifacts.tar";
/// Longest a `pg_dump` may run before it is killed. The control database is small; a dump that
/// runs this long is stuck, and it holds the snapshot transaction open. It sits inside the host
/// job's 30-minute deadline (deploy/host/backup.sh), whose signal ends `docker compose exec` but
/// is not relied on to stop the process inside the container, with room left for the artifact tar.
const PG_DUMP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20 * 60);

#[derive(Debug, Serialize, Deserialize)]
pub struct RecoveryManifest {
    pub format: u32,
    /// Start of the snapshot transaction (UTC, RFC 3339). Revocations from this time on must
    /// be re-applied after a restore.
    pub snapshot_at: String,
    pub snapshot_id: String,
    pub migration_version: Option<i64>,
    pub parts: BTreeMap<String, FileEntry>,
    pub releases: Vec<(String, String)>,
    pub active: BTreeMap<String, Option<String>>,
}

/// The connection URI for `pg_dump --dbname`, with the password removed (it goes through
/// `PGPASSWORD`, so it never appears in a process listing). Every other URI parameter, such as a
/// socket `host`, `sslrootcert` or `options`, passes through for libpq to interpret.
fn pg_target(database_url: &str) -> Result<(String, Option<String>), String> {
    let mut u = url::Url::parse(database_url).map_err(|_| "database_url is not a postgres URL".to_owned())?;
    let decode = |s: &str| percent_decode_str(s).decode_utf8_lossy().into_owned();
    let mut password = u.password().map(decode);
    let pairs: Vec<(String, String)> = u
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if let Some((_, p)) = pairs.iter().find(|(k, _)| k == "password") {
        password = Some(p.clone());
    }
    u.set_password(None)
        .map_err(|_| "database_url cannot carry credentials".to_owned())?;
    u.set_query(None);
    let kept: Vec<_> = pairs.iter().filter(|(k, _)| k != "password").collect();
    if !kept.is_empty() {
        u.query_pairs_mut().extend_pairs(kept);
    }
    Ok((u.into(), password))
}

/// Write a recovery set into `out_dir`, which must be empty or absent.
pub async fn backup(kernel: &Kernel, out_dir: &Path) -> Result<PathBuf, String> {
    tokio::fs::create_dir_all(out_dir)
        .await
        .map_err(|e| e.to_string())?;
    let mut entries = tokio::fs::read_dir(out_dir).await.map_err(|e| e.to_string())?;
    if entries.next_entry().await.map_err(|e| e.to_string())?.is_some() {
        return Err(format!("{} is not empty", out_dir.display()));
    }
    let url = kernel
        .config
        .database_url
        .resolve_blocking_pool()
        .await
        .map_err(|e| e.to_string())?;
    let (dbname, password) = pg_target(url.expose())?;
    let db = |e: sqlx::Error| format!("backup query failed: {e}");
    // Hold a repeatable-read snapshot open while pg_dump reads the same snapshot, so the dump
    // and the release list below describe one moment.
    let mut tx = kernel.db.begin().await.map_err(db)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    // `now()` is the transaction start, just before the snapshot: the safe time from which to
    // re-apply revocations after a restore.
    let (snapshot, snapshot_at): (String, OffsetDateTime) =
        sqlx::query_as("SELECT pg_export_snapshot(), now()")
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
    let releases: Vec<(String, String)> = sqlx::query_as(
        "SELECT app_id, release_id FROM releases WHERE state = 'validated' ORDER BY app_id, release_id",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    let active: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT id, active_release FROM apps ORDER BY id")
            .fetch_all(&mut *tx)
            .await
            .map_err(db)?;
    let migration_version: Option<i64> =
        sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations WHERE success")
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
    let pg_dump = std::env::var("MW_PG_DUMP").unwrap_or_else(|_| "pg_dump".into());
    let mut child = tokio::process::Command::new(pg_dump)
        .args([
            "--format=custom",
            "--no-password",
            "--snapshot",
            &snapshot,
            "--dbname",
            &dbname,
            "--file",
        ])
        .arg(out_dir.join(DUMP))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .envs(password.map(|p| ("PGPASSWORD", p)))
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot run pg_dump: {e}"))?;
    let status = match tokio::time::timeout(PG_DUMP_TIMEOUT, child.wait()).await {
        Ok(status) => status.map_err(|e| format!("cannot run pg_dump: {e}"))?,
        Err(_) => {
            let _ = child.kill().await;
            return Err(format!(
                "pg_dump did not finish within {} minutes",
                PG_DUMP_TIMEOUT.as_secs() / 60
            ));
        }
    };
    tx.commit().await.map_err(db)?;
    if !status.success() {
        return Err(format!("pg_dump failed with {status}"));
    }
    let artifacts_dir = kernel.config.artifacts_dir.clone();
    let out = out_dir.to_path_buf();
    let list = releases.clone();
    let parts = tokio::task::spawn_blocking(move || -> Result<BTreeMap<String, FileEntry>, String> {
        let io = |e: std::io::Error| format!("artifact tar failed: {e}");
        let mut tar = tar::Builder::new(BufWriter::new(File::create(out.join(ARTIFACTS)).map_err(io)?));
        tar.follow_symlinks(false);
        for (app, release) in &list {
            tar.append_dir_all(format!("{app}/{release}"), artifacts_dir.join(app).join(release))
                .map_err(io)?;
        }
        tar.into_inner().map_err(io)?;
        let mut parts = BTreeMap::new();
        for name in [DUMP, ARTIFACTS] {
            parts.insert(name.to_owned(), digest_file(&out.join(name)).map_err(io)?);
        }
        Ok(parts)
    })
    .await
    .map_err(|e| e.to_string())??;
    let manifest = RecoveryManifest {
        format: 1,
        snapshot_at: snapshot_at.format(&Rfc3339).map_err(|e| e.to_string())?,
        snapshot_id: snapshot,
        migration_version,
        parts,
        releases,
        active: active.into_iter().collect(),
    };
    let path = out_dir.join(MANIFEST);
    let text = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    tokio::fs::write(&path, text).await.map_err(|e| e.to_string())?;
    Ok(path)
}

/// Recompute every part's digest and size against the recovery manifest.
pub fn verify_backup(dir: &Path) -> Result<RecoveryManifest, String> {
    let text = std::fs::read(dir.join(MANIFEST)).map_err(|e| format!("cannot read {MANIFEST}: {e}"))?;
    let manifest: RecoveryManifest =
        serde_json::from_slice(&text).map_err(|e| format!("invalid {MANIFEST}: {e}"))?;
    if manifest.format != 1 || ![DUMP, ARTIFACTS].iter().all(|p| manifest.parts.contains_key(*p)) {
        return Err(format!("{MANIFEST} is incomplete"));
    }
    for (name, want) in &manifest.parts {
        if name.contains('/') || name.starts_with('.') {
            return Err(format!("{MANIFEST} names an invalid part {name:?}"));
        }
        let got = digest_file(&dir.join(name)).map_err(|e| format!("{name}: {e}"))?;
        if &got != want {
            return Err(format!("{name} does not match its recorded digest"));
        }
    }
    Ok(manifest)
}

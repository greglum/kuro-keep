//! Recovery sets: a `pg_dump --format=custom` of the control database taken on an exported
//! snapshot, a tar of every validated release directory that snapshot references, and
//! `recovery-manifest.json` with digests. This image has no PostgreSQL client: the host runs
//! `pg_dump` in the postgres container on the exported snapshot (deploy/host/recovery.sh).
//! Restore is docs/RECOVERY.md.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use kernel::Kernel;
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{hash::digest_file, manifest::FileEntry};

const MANIFEST: &str = "recovery-manifest.json";
const DUMP: &str = "control.dump";
const ARTIFACTS: &str = "artifacts.tar";
/// Longest the host may take to write `control.dump` and confirm it. The control database is
/// small; a dump that runs this long is stuck, and it holds the snapshot transaction open. It
/// sits inside the host job's 30-minute deadline (deploy/host/backup.sh), whose signal ends
/// `docker compose exec` but is not relied on to stop the process inside the container, with
/// room left for the artifact tar.
const DUMP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20 * 60);
/// First bytes of every `pg_dump --format=custom` archive.
const DUMP_MAGIC: &[u8] = b"PGDMP";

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

/// Write a recovery set into `out_dir`, which must be empty or absent.
///
/// Two steps with the host: once the snapshot is exported this prints `snapshot <id> <database>`
/// on stdout (the database is the live one, which a promoted restore changes)
/// and waits for one line on stdin. Meanwhile the host writes `control.dump` into `out_dir` from
/// `pg_dump --snapshot <id>` and then sends `done`. Anything else, or nothing within
/// [`DUMP_TIMEOUT`], fails the backup.
pub async fn backup(kernel: &Kernel, out_dir: &Path) -> Result<PathBuf, String> {
    tokio::fs::create_dir_all(out_dir)
        .await
        .map_err(|e| e.to_string())?;
    let mut entries = tokio::fs::read_dir(out_dir).await.map_err(|e| e.to_string())?;
    if entries.next_entry().await.map_err(|e| e.to_string())?.is_some() {
        return Err(format!("{} is not empty", out_dir.display()));
    }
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
    let (snapshot, database, snapshot_at): (String, String, OffsetDateTime) =
        sqlx::query_as("SELECT pg_export_snapshot(), current_database(), now()")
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
    let mut stdout = std::io::stdout();
    writeln!(stdout, "snapshot {snapshot} {database}")
        .and_then(|()| stdout.flush())
        .map_err(|e| format!("cannot print the snapshot id: {e}"))?;
    // A plain thread, not the blocking pool: after a timeout it stays parked on stdin, and the
    // process must still be free to exit.
    let (send, confirmed) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = send.send(std::io::stdin().read_line(&mut line).map(|_| line));
    });
    let confirmed = tokio::time::timeout(DUMP_TIMEOUT, confirmed).await;
    tx.commit().await.map_err(db)?;
    match confirmed {
        Ok(Ok(Ok(line))) if line.trim_end() == "done" => {}
        Err(_) => {
            return Err(format!(
                "no dump confirmed within {} minutes",
                DUMP_TIMEOUT.as_secs() / 60
            ));
        }
        _ => return Err("the host did not confirm the dump; the set is incomplete".into()),
    }
    let mut magic = [0u8; DUMP_MAGIC.len()];
    File::open(out_dir.join(DUMP))
        .and_then(|mut f| f.read_exact(&mut magic))
        .map_err(|e| format!("{DUMP}: {e}"))?;
    if magic != DUMP_MAGIC {
        return Err(format!("{DUMP} is not a pg_dump custom-format archive"));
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
        let file = finish_tar(tar).map_err(io)?;
        file.sync_all().map_err(io)?;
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

/// Finish a tar archive and flush its `BufWriter` so write or flush errors are returned instead
/// of silently ignored on drop.
fn finish_tar<W: std::io::Write>(tar: tar::Builder<BufWriter<W>>) -> std::io::Result<W> {
    let mut writer = tar.into_inner()?;
    writer.flush()?;
    writer.into_inner().map_err(std::io::IntoInnerError::into_error)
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

#[cfg(test)]
mod tests {
    use std::io::{self, BufWriter, Write};

    use super::finish_tar;

    #[derive(Debug)]
    struct FailingFlushWriter;

    impl Write for FailingFlushWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("enospc"))
        }
    }

    #[test]
    fn finish_tar_returns_flush_error() {
        let mut tar = tar::Builder::new(BufWriter::new(FailingFlushWriter));
        let mut header = tar::Header::new_gnu();
        let data = b"hello";
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, "a.txt", &data[..])
            .expect("append tar entry");

        let err = finish_tar(tar).expect_err("flush error must propagate");
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert_eq!(err.to_string(), "enospc");
    }
}

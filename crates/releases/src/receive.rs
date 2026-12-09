//! Archive intake for release staging: stream an upload body to its staging file, or check a
//! file already on the host, against the compressed size limit and the upload deadlines.

use std::{io::SeekFrom, path::Path as FsPath, time::Duration};

use futures::StreamExt;
use kernel::{ApiError, Code};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use crate::upload::{Failure, reject};

/// Archive bytes per second an upload must average, so a trickle cannot hold its staging file and
/// admission permit for days: the 1 GiB default limit gets about 17 minutes.
const MIN_UPLOAD_RATE: u64 = 1 << 20;

/// The whole-body deadline: the compressed limit at `MIN_UPLOAD_RATE`, never below the request
/// timeout.
pub(crate) fn upload_deadline(limit: u64, request_timeout_secs: u64) -> Duration {
    Duration::from_secs((limit / MIN_UPLOAD_RATE).max(request_timeout_secs))
}

/// Open an on-disk release archive once and apply the same regular-file and compressed-size rules
/// enforced by `receive`, keeping the open handle so hashing and extraction inspect one inode.
pub(crate) async fn open_file(path: &FsPath, limit: u64) -> Result<std::fs::File, Failure> {
    use rustix::fs::{Mode, OFlags};

    let owned = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let fd = rustix::fs::open(
            &owned,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| reject("the archive file could not be read", None))?;
        let file = std::fs::File::from(fd);
        let meta = file
            .metadata()
            .map_err(|_| reject("the archive file could not be read", None))?;
        if !meta.is_file() {
            return Err(reject("the archive is not a regular file", None));
        }
        if meta.len() > limit {
            return Err(reject("archive exceeds the compressed size limit", None));
        }
        if meta.len() == 0 {
            return Err(reject("the upload is empty", None));
        }
        Ok(file)
    })
    .await
    .map_err(ApiError::internal)?
}

/// A staging file the server could not create or write is the server's fault, not the archive's:
/// a full disk, a quota or the process file-size limit is `storage_pressure`, anything else
/// `internal`. Neither records a `rejected` row.
pub(crate) fn staging_failed(e: std::io::Error) -> Failure {
    use std::io::ErrorKind;
    tracing::error!(error = %e, "staging write failed");
    let code = match e.kind() {
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::FileTooLarge => Code::StoragePressure,
        _ => Code::Internal,
    };
    Failure::Internal(ApiError::new(code))
}

/// Stream the request body to `file`, refusing more than `limit` bytes, a read that stalls for
/// longer than `idle`, or a body still arriving after `max_duration`. Upload is outside the request
/// timeout, so these limits are what free its admission permit when a client stops or trickles.
pub(crate) async fn receive(
    body: axum::body::Body,
    mut file: tokio::fs::File,
    limit: u64,
    idle: Duration,
    max_duration: Duration,
) -> Result<std::fs::File, Failure> {
    let deadline = tokio::time::Instant::now() + max_duration;
    let mut stream = body.into_data_stream();
    let mut total = 0u64;
    loop {
        let wake = deadline.min(tokio::time::Instant::now() + idle);
        let next = tokio::time::timeout_at(wake, stream.next()).await.map_err(|_| {
            if wake == deadline {
                reject(
                    format!("the upload took longer than {} seconds", max_duration.as_secs()),
                    None,
                )
            } else {
                reject("the upload stalled", None)
            }
        })?;
        let Some(chunk) = next else { break };
        let chunk = chunk.map_err(|_| reject("the upload was interrupted", None))?;
        total += chunk.len() as u64;
        if total > limit {
            return Err(reject("archive exceeds the compressed size limit", None));
        }
        file.write_all(&chunk).await.map_err(staging_failed)?;
    }
    file.flush().await.map_err(staging_failed)?;
    if total == 0 {
        return Err(reject("the upload is empty", None));
    }
    file.seek(SeekFrom::Start(0)).await.map_err(staging_failed)?;
    Ok(file.into_std().await)
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};

    use kernel::Code;

    use super::staging_failed;
    use crate::upload::Failure;

    fn code(kind: ErrorKind) -> Option<Code> {
        match staging_failed(Error::from(kind)) {
            Failure::Internal(e) => Some(e.code),
            Failure::Rejected { .. } => None,
        }
    }

    /// A full disk, quota or file-size limit is `storage_pressure`; any other write failure is `internal`. Neither
    /// is a rejection of the archive.
    #[test]
    fn a_full_disk_is_storage_pressure() {
        assert_eq!(code(ErrorKind::StorageFull), Some(Code::StoragePressure));
        assert_eq!(code(ErrorKind::QuotaExceeded), Some(Code::StoragePressure));
        assert_eq!(code(ErrorKind::FileTooLarge), Some(Code::StoragePressure));
        assert_eq!(code(ErrorKind::PermissionDenied), Some(Code::Internal));
    }
}

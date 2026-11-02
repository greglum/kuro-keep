//! Archive extraction. Entries are read with the `tar` crate but never unpacked by it: each path
//! is normalized and checked, only regular files and directories are accepted, and file bytes
//! are copied by hand while they are hashed and counted against the configured limits. Nothing
//! from the upload is ever executed.

use std::{
    cell::Cell,
    collections::{BTreeMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    rc::Rc,
};

use kernel::Code;

use crate::{
    hash::hash_copy,
    manifest::{FileEntry, MANIFEST_FILE, MAX_MANIFEST_BYTES, Manifest, valid_rel_path, valid_release_id},
    receive::staging_failed,
    upload::Failure,
};

/// Tar bytes allowed per entry beyond its file data: the header block plus a long name or PAX
/// record within `upload_max_path_len`.
const HEADER_ALLOWANCE: u64 = 1536;
/// End-of-archive blocks and record padding.
const TRAILER_ALLOWANCE: u64 = 64 * 1024;
const OVER_BUDGET: &str = "archive headers or data exceed the size limit";

/// Counts decompressed tar bytes and fails once they pass a budget that grows only when a
/// regular file's data is accepted. The `tar` crate reads GNU long names and PAX records whole
/// inside `entries()`, before any of our checks, so this reader is what bounds them.
struct Budgeted<R> {
    inner: R,
    read: u64,
    allowed: Rc<Cell<u64>>,
}

impl<R: Read> Read for Budgeted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.allowed.get().saturating_sub(self.read);
        if left == 0 {
            return Err(io::Error::other(OVER_BUDGET));
        }
        let cap = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..cap])?;
        self.read += n as u64;
        Ok(n)
    }
}

pub struct Limits {
    pub max_files: usize,
    pub max_unpacked: u64,
    pub max_path_len: usize,
}

pub struct Extracted {
    pub manifest: Manifest,
    pub files: BTreeMap<String, FileEntry>,
    pub unpacked_bytes: u64,
}

/// A safe, user-facing rejection reason.
pub type Reject = String;

/// Why extraction stopped: the archive's fault (`422`, recorded as a rejected upload), or a
/// write into the staging directory that failed, which is the server's.
pub enum ExtractError {
    Rejected(Reject),
    Write(io::Error),
}

impl ExtractError {
    /// The upload outcome: a rejection naming `release` and `digest`, or `storage_pressure` /
    /// `internal` for a failed write, the same as a failed staging-file write.
    pub(crate) fn into_failure(self, release: Option<String>, digest: &str) -> Failure {
        match self {
            Self::Rejected(reason) => Failure::Rejected {
                code: Code::ValidationFailed,
                reason,
                release,
                digest: Some(digest.to_owned()),
            },
            Self::Write(e) => staging_failed(e),
        }
    }
}

/// An extracted file that remembers whether a write to it failed, so `hash_copy`'s one error can
/// be told apart from a read of the archive.
struct Dest {
    file: File,
    failed: bool,
}

impl Write for Dest {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let r = self.file.write(buf);
        self.failed |= r.is_err();
        r
    }
    fn flush(&mut self) -> io::Result<()> {
        let r = self.file.flush();
        self.failed |= r.is_err();
        r
    }
}

/// Normalize a raw archive path: strip `./`, collapse empty and `.` segments, refuse absolute
/// paths, `..` and anything `valid_rel_path` rejects.
pub fn normalize(raw: &[u8], max_len: usize) -> Result<Option<String>, Reject> {
    let s = std::str::from_utf8(raw).map_err(|_| "archive path is not UTF-8".to_owned())?;
    if s.starts_with('/') {
        return Err("archive contains an absolute path".into());
    }
    let mut parts = Vec::new();
    for seg in s.split('/') {
        match seg {
            "" | "." => {}
            ".." => return Err("archive contains a parent-directory path".into()),
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Ok(None);
    }
    let joined = parts.join("/");
    if !valid_rel_path(&joined, max_len) {
        return Err("archive contains an invalid or too long path".into());
    }
    Ok(Some(joined))
}

fn sniff_gzip(path: &Path) -> io::Result<bool> {
    let mut magic = [0u8; 2];
    let n = File::open(path)?.read(&mut magic)?;
    Ok(n == 2 && magic == [0x1f, 0x8b])
}

/// Extract `archive` into the empty directory `dest`, then compare it with its manifest.
pub fn extract(archive: &Path, dest: &Path, app: &str, limits: &Limits) -> Result<Extracted, ExtractError> {
    let mut write_error = None;
    unpack(archive, dest, app, limits, &mut write_error).map_err(|reason| match write_error {
        Some(e) => ExtractError::Write(e),
        None => ExtractError::Rejected(reason),
    })
}

/// `extract`, with a failed write into `dest` stored in `write_error` (its returned reason is
/// then a placeholder never shown).
fn unpack(
    archive: &Path,
    dest: &Path,
    app: &str,
    limits: &Limits,
    write_error: &mut Option<io::Error>,
) -> Result<Extracted, Reject> {
    let mut write_failed = |e: io::Error| -> Reject {
        *write_error = Some(e);
        "staging write failed".into()
    };
    let io_reject = |e: io::Error| -> Reject {
        if e.to_string().contains(OVER_BUDGET) {
            return OVER_BUDGET.into();
        }
        tracing::warn!(error = %e, "archive read failed");
        "archive could not be read as tar or tar.gz".into()
    };
    let file = File::open(archive).map_err(io_reject)?;
    let inner: Box<dyn Read> = if sniff_gzip(archive).map_err(io_reject)? {
        Box::new(flate2::read::GzDecoder::new(BufReader::new(file)))
    } else {
        Box::new(BufReader::new(file))
    };
    let max_entries = limits.max_files as u64;
    let allowed = Rc::new(Cell::new(max_entries * HEADER_ALLOWANCE + TRAILER_ALLOWANCE));
    let mut tar = tar::Archive::new(Budgeted {
        inner,
        read: 0,
        allowed: allowed.clone(),
    });
    let mut seen_entries = 0usize;
    let mut files: BTreeMap<String, FileEntry> = BTreeMap::new();
    let mut lower: HashSet<String> = HashSet::new();
    let mut dirs: HashSet<String> = HashSet::new();
    let mut unpacked: u64 = 0;
    for entry in tar.entries().map_err(io_reject)? {
        let mut entry = entry.map_err(io_reject)?;
        seen_entries += 1;
        if seen_entries > limits.max_files {
            return Err("archive has more entries than the file limit".into());
        }
        let kind = entry.header().entry_type();
        if kind == tar::EntryType::XGlobalHeader {
            continue;
        }
        let raw = entry.path_bytes().into_owned();
        let Some(path) = normalize(&raw, limits.max_path_len)? else {
            if kind.is_dir() {
                continue;
            }
            return Err("archive contains an empty path".into());
        };
        if kind.is_dir() {
            if files.contains_key(&path) {
                return Err(format!("archive path {path:?} is both a file and a directory"));
            }
            dirs.insert(path);
            if dirs.len() > limits.max_files {
                return Err("archive has more directories than the file limit".into());
            }
            continue;
        }
        if kind != tar::EntryType::Regular {
            return Err(format!(
                "archive entry {path:?} is not a regular file (links and devices are refused)"
            ));
        }
        if files.contains_key(&path) {
            return Err(format!("archive contains {path:?} more than once"));
        }
        if !lower.insert(path.to_lowercase()) {
            return Err(format!("archive path {path:?} differs from another only by case"));
        }
        if dirs.contains(&path) {
            return Err(format!("archive path {path:?} is both a file and a directory"));
        }
        let mut ancestor = path.as_str();
        while let Some((parent, _)) = ancestor.rsplit_once('/') {
            if files.contains_key(parent) {
                return Err(format!("archive path {parent:?} is both a file and a directory"));
            }
            dirs.insert(parent.to_owned());
            ancestor = parent;
        }
        if dirs.len() > limits.max_files {
            return Err("archive has more directories than the file limit".into());
        }
        if files.len() + 1 > limits.max_files {
            return Err("archive has more files than the limit".into());
        }
        let declared = entry.header().size().map_err(io_reject)?;
        if unpacked.saturating_add(declared) > limits.max_unpacked {
            return Err("archive unpacks to more bytes than the limit".into());
        }
        // Data plus its padding to the next 512-byte block may now be read.
        allowed.set(allowed.get().saturating_add(declared.div_ceil(512) * 512));
        let target = dest.join(&path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(&mut write_failed)?;
        }
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(&mut write_failed)?;
        let mut out = Dest { file, failed: false };
        let got = match hash_copy(&mut (&mut entry).take(declared), &mut out) {
            Ok(got) => got,
            Err(e) if out.failed => return Err(write_failed(e)),
            Err(e) => return Err(io_reject(e)),
        };
        if got.size != declared {
            return Err(format!("archive entry {path:?} is truncated"));
        }
        unpacked += got.size;
        files.insert(path, got);
    }
    let manifest = read_manifest(dest, &mut files)?;
    if manifest.files.len() > limits.max_files {
        return Err(format!("manifest lists more than {} files", limits.max_files));
    }
    manifest.validate(app, limits.max_path_len)?;
    compare(&manifest, &files)?;
    Ok(Extracted {
        manifest,
        files,
        unpacked_bytes: unpacked,
    })
}

fn read_manifest(dest: &Path, files: &mut BTreeMap<String, FileEntry>) -> Result<Manifest, Reject> {
    match files.remove(MANIFEST_FILE) {
        None => return Err("archive has no manifest.json at its root".into()),
        Some(m) if m.size > MAX_MANIFEST_BYTES => {
            return Err(format!(
                "manifest.json is larger than {} MiB",
                MAX_MANIFEST_BYTES >> 20
            ));
        }
        Some(_) => {}
    }
    let text =
        fs::read(dest.join(MANIFEST_FILE)).map_err(|_| "manifest.json could not be read".to_owned())?;
    serde_json::from_slice(&text).map_err(|e| {
        // serde_json messages name fields and positions only, never file contents.
        format!("manifest.json is invalid: {e}")
    })
}

/// The release id a rejected archive's manifest names, when its extracted `manifest.json` is a
/// small regular file that parses, names this app and carries a valid release id. Display only:
/// it lets the release list show which release a rejected upload was.
///
/// The manifest is untrusted and may be up to `MAX_MANIFEST_BYTES`, so it is streamed into a
/// two-field struct: other fields are skipped without being built, and memory stays near the
/// size of the two strings. (Parsing into `serde_json::Value` turned 32 KB of gzip holding
/// `[0,0,...]` into about 574 MB of resident memory.)
pub fn named_release(dest: &Path, app: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Named {
        app: String,
        release: String,
    }
    let path = dest.join(MANIFEST_FILE);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
        return None;
    }
    let reader = BufReader::new(File::open(path).ok()?.take(MAX_MANIFEST_BYTES));
    let named: Named = serde_json::from_reader(reader).ok()?;
    (named.app == app && valid_release_id(&named.release)).then_some(named.release)
}

/// The archive must contain exactly the manifest's files, with matching sizes and digests.
fn compare(manifest: &Manifest, files: &BTreeMap<String, FileEntry>) -> Result<(), Reject> {
    for (path, want) in &manifest.files {
        match files.get(path) {
            None => return Err(format!("manifest lists {path:?} but the archive lacks it")),
            Some(got) if got.size != want.size => {
                return Err(format!("size of {path:?} does not match the manifest"));
            }
            Some(got) if got.sha256 != want.sha256 => {
                return Err(format!("sha256 of {path:?} does not match the manifest"));
            }
            Some(_) => {}
        }
    }
    if let Some(extra) = files.keys().find(|p| !manifest.files.contains_key(*p)) {
        return Err(format!("archive file {extra:?} is not listed in the manifest"));
    }
    Ok(())
}

/// Make every file under `dir` read-only. Directories stay writable by the service user so an
/// operator can remove a retired release.
pub fn make_read_only(dir: &Path) -> io::Result<()> {
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d)? {
            let e = e?;
            let ft = e.file_type()?;
            if ft.is_dir() {
                stack.push(e.path());
            } else if ft.is_file() {
                let mut perms = e.metadata()?.permissions();
                perms.set_readonly(true);
                fs::set_permissions(e.path(), perms)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::{ExtractError, Limits, extract, normalize};

    /// A destination the server cannot write is its own fault, never "could not be read".
    #[test]
    fn a_failed_destination_write_is_not_an_archive_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("a.tar");
        let mut tar = tar::Builder::new(std::fs::File::create(&archive).unwrap());
        let mut header = tar::Header::new_gnu();
        header.set_size(2);
        header.set_cksum();
        tar.append_data(&mut header, "a.txt", &b"hi"[..]).unwrap();
        tar.finish().unwrap();
        let dest = dir.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o555)).unwrap();
        let limits = Limits {
            max_files: 10,
            max_unpacked: 1024,
            max_path_len: 255,
        };
        let got = extract(&archive, &dest, "app", &limits);
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(got, Err(ExtractError::Write(_))));
        // A full disk during extraction is `storage_pressure`, as for the staging file.
        let full = ExtractError::Write(std::io::Error::from(std::io::ErrorKind::StorageFull));
        assert!(matches!(
            full.into_failure(None, "d"),
            crate::upload::Failure::Internal(e) if e.code == kernel::Code::StoragePressure
        ));
    }

    #[test]
    fn normalize_refuses_traversal_and_absolute_paths() {
        let parent = Err("archive contains a parent-directory path".to_owned());
        assert_eq!(normalize(b"../evil", 255), parent);
        assert_eq!(normalize(b"a/../b", 255), parent);
        assert_eq!(
            normalize(b"/abs", 255),
            Err("archive contains an absolute path".to_owned())
        );
        assert_eq!(normalize(b"./a//./b.js", 255), Ok(Some("a/b.js".to_owned())));
        // A name past the filesystem's per-name limit is an archive fault, not a write error.
        let long = format!("{}/x.js", "a".repeat(256));
        assert!(normalize(long.as_bytes(), 512).is_err());
    }
}

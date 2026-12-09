//! Archive extraction. Entries are read with the `tar` crate but never unpacked by it: each path
//! is normalized and checked, only regular files and directories are accepted, and file bytes
//! are copied by hand while they are hashed and counted against the configured limits. Nothing
//! from the upload is ever executed.

use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    rc::Rc,
};

use kernel::Code;
use sha2::{Digest, Sha256};

use crate::{
    hash::hash_copy,
    manifest::{FileEntry, MANIFEST_FILE, MAX_MANIFEST_BYTES, Manifest, valid_rel_path, valid_release_id},
    receive::staging_failed,
    upload::Failure,
};

/// Tar bytes allowed per entry beyond its file data: the header block plus a long name or PAX
/// record within `UPLOAD_MAX_PATH_LEN`.
const HEADER_ALLOWANCE: u64 = 1536;
/// End-of-archive blocks and record padding.
const TRAILER_ALLOWANCE: u64 = 64 * 1024;
const OVER_BUDGET: &str = "archive headers or data exceed the size limit";
const OVER_COMPRESSED: &str = "archive exceeds the compressed size limit";

/// Streams compressed archive bytes through a single `Sha256` hasher while enforcing `max_bytes`.
struct HashingBounded<R> {
    inner: R,
    hasher: Sha256,
    bytes: u64,
    max_bytes: u64,
    exceeded: bool,
    io_error: Option<io::Error>,
}

impl<R: Read> HashingBounded<R> {
    fn new(inner: R, max_bytes: u64) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes: 0,
            max_bytes,
            exceeded: false,
            io_error: None,
        }
    }

    fn drain_to_eof(&mut self) {
        if self.exceeded || self.io_error.is_some() {
            return;
        }
        let mut buf = [0u8; 64 * 1024];
        loop {
            match self.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }

    fn take_io_error(&mut self) -> Option<io::Error> {
        self.io_error.take()
    }

    fn finalize_hex(self) -> String {
        hex::encode(self.hasher.finalize())
    }
}

impl<R: Read> Read for HashingBounded<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.exceeded {
            return Err(io::Error::other(OVER_COMPRESSED));
        }
        if self.io_error.is_some() {
            return Err(io::Error::other("archive read failed"));
        }
        let allow = self
            .max_bytes
            .saturating_sub(self.bytes)
            .saturating_add(1)
            .min(buf.len() as u64) as usize;
        match self.inner.read(&mut buf[..allow]) {
            Ok(0) => Ok(0),
            Ok(n) => {
                if self.bytes.saturating_add(n as u64) > self.max_bytes {
                    self.exceeded = true;
                    return Err(io::Error::other(OVER_COMPRESSED));
                }
                self.hasher.update(&buf[..n]);
                self.bytes += n as u64;
                Ok(n)
            }
            Err(e) => {
                let copy = io::Error::new(e.kind(), e.to_string());
                self.io_error = Some(copy);
                Err(e)
            }
        }
    }
}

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
    pub max_compressed: u64,
}

pub struct Extracted {
    pub manifest: Manifest,
    pub files: BTreeMap<String, FileEntry>,
    pub unpacked_bytes: u64,
}

/// A safe, user-facing rejection reason.
pub type Reject = String;

/// Why extraction stopped: the archive's fault (`422`, recorded as a rejected upload), a
/// write into the staging directory that failed, or a read I/O failure on the source file.
pub enum ExtractError {
    Rejected { reason: Reject, digest: Option<String> },
    Write(io::Error),
    Read(io::Error),
}

impl ExtractError {
    /// The upload outcome: a rejection naming `release` and optional `digest`, `storage_pressure` /
    /// `internal` for a failed staging write, or `internal` for an archive read error.
    pub(crate) fn into_failure(self, release: Option<String>) -> Failure {
        match self {
            Self::Rejected { reason, digest } => Failure::Rejected {
                code: Code::ValidationFailed,
                reason,
                release,
                digest,
            },
            Self::Write(e) => staging_failed(e),
            Self::Read(e) => Failure::Internal(kernel::ApiError::internal(e)),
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

/// Hash and extract `file` in a single pass into the empty directory `dest`, enforcing
/// `limits.max_compressed` and draining to EOF so the SHA-256 covers the full archive inode.
pub fn extract(
    file: File,
    dest: &Path,
    app: &str,
    limits: &Limits,
) -> Result<(Extracted, String), ExtractError> {
    let mut hashing = HashingBounded::new(file, limits.max_compressed);
    let mut magic = [0u8; 2];
    let mut n_magic = 0usize;
    while n_magic < magic.len() {
        match hashing.read(&mut magic[n_magic..]) {
            Ok(0) => break,
            Ok(n) => n_magic += n,
            Err(_) => break,
        }
    }
    if hashing.exceeded {
        return Err(ExtractError::Rejected {
            reason: OVER_COMPRESSED.into(),
            digest: None,
        });
    }
    if let Some(e) = hashing.take_io_error() {
        return Err(ExtractError::Read(e));
    }
    if n_magic == 0 {
        return Err(ExtractError::Rejected {
            reason: "the upload is empty".into(),
            digest: None,
        });
    }
    let is_gzip = n_magic == 2 && magic == [0x1f, 0x8b];
    let mut write_error = None;
    let extract_result = {
        let chained = io::Cursor::new(magic).take(n_magic as u64).chain(&mut hashing);
        let inner: Box<dyn Read> = if is_gzip {
            Box::new(flate2::read::GzDecoder::new(BufReader::new(chained)))
        } else {
            Box::new(BufReader::new(chained))
        };
        unpack_reader(inner, dest, app, limits, &mut write_error)
    };
    if let Some(e) = write_error {
        return Err(ExtractError::Write(e));
    }
    hashing.drain_to_eof();
    if hashing.exceeded {
        return Err(ExtractError::Rejected {
            reason: OVER_COMPRESSED.into(),
            digest: None,
        });
    }
    if let Some(e) = hashing.take_io_error() {
        return Err(ExtractError::Read(e));
    }
    let digest = hashing.finalize_hex();
    match extract_result {
        Ok(extracted) => Ok((extracted, digest)),
        Err(reason) => Err(ExtractError::Rejected {
            reason,
            digest: Some(digest),
        }),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    File,
    Dir,
}

/// Tracks normalized paths by case-folded key across regular files, explicit directories, and
/// implicit ancestor directories so case-only collisions and file/directory conflicts are rejected
/// before any filesystem write.
fn fold_case_key(path: &str) -> String {
    if path.is_ascii() {
        return path.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        // Latin small dotless i stays distinct from ASCII 'I'/'i' under Unicode default case folding.
        if ch == '\u{0131}' {
            out.push('\u{0131}');
            continue;
        }
        for u1 in ch.to_uppercase() {
            for l1 in u1.to_lowercase() {
                for u2 in l1.to_uppercase() {
                    out.extend(u2.to_lowercase());
                }
            }
        }
    }
    out
}

struct SeenPaths {
    entries: HashMap<String, (String, EntryKind)>,
    dirs: usize,
    max_dirs: usize,
}

impl SeenPaths {
    fn new(max_dirs: usize) -> Self {
        Self {
            entries: HashMap::new(),
            dirs: 0,
            max_dirs,
        }
    }

    fn record_dir(&mut self, path: &str) -> Result<(), Reject> {
        let key = fold_case_key(path);
        match self.entries.get(&key) {
            Some((existing, EntryKind::Dir)) if existing == path => Ok(()),
            Some((existing, EntryKind::File)) if existing == path => {
                Err(format!("archive path {path:?} is both a file and a directory"))
            }
            Some(_) => Err(format!("archive path {path:?} differs from another only by case")),
            None => {
                if self.dirs + 1 > self.max_dirs {
                    return Err("archive has more directories than the file limit".into());
                }
                self.dirs += 1;
                self.entries.insert(key, (path.to_owned(), EntryKind::Dir));
                Ok(())
            }
        }
    }

    fn record_ancestors(&mut self, path: &str) -> Result<(), Reject> {
        for (idx, _) in path.match_indices('/') {
            self.record_dir(&path[..idx])?;
        }
        Ok(())
    }

    fn record_dir_entry(&mut self, path: &str) -> Result<(), Reject> {
        self.record_ancestors(path)?;
        self.record_dir(path)
    }

    fn record_file(&mut self, path: &str) -> Result<(), Reject> {
        let key = fold_case_key(path);
        match self.entries.get(&key) {
            Some((existing, EntryKind::File)) if existing == path => {
                Err(format!("archive contains {path:?} more than once"))
            }
            Some((existing, EntryKind::Dir)) if existing == path => {
                Err(format!("archive path {path:?} is both a file and a directory"))
            }
            Some(_) => Err(format!("archive path {path:?} differs from another only by case")),
            None => {
                self.record_ancestors(path)?;
                self.entries.insert(key, (path.to_owned(), EntryKind::File));
                Ok(())
            }
        }
    }
}

/// `extract`, with a failed write into `dest` stored in `write_error` (its returned reason is
/// then a placeholder never shown).
fn unpack_reader(
    inner: Box<dyn Read + '_>,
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
        let msg = e.to_string();
        if msg.contains(OVER_COMPRESSED) {
            return OVER_COMPRESSED.into();
        }
        if msg.contains(OVER_BUDGET) {
            return OVER_BUDGET.into();
        }
        tracing::warn!(error = %e, "archive read failed");
        "archive could not be read as tar or tar.gz".into()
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
    let mut seen = SeenPaths::new(limits.max_files);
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
            seen.record_dir_entry(&path)?;
            continue;
        }
        if kind != tar::EntryType::Regular {
            return Err(format!(
                "archive entry {path:?} is not a regular file (links and devices are refused)"
            ));
        }
        seen.record_file(&path)?;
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
#[path = "archive_tests.rs"]
mod tests;

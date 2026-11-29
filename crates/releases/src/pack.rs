//! Generic release packer: walk a built frontend directory, write `manifest.json` with digests,
//! and produce a deterministic `.tar.gz` (sorted paths, zero timestamps and owners, fixed modes).
//! Symlinks are refused, and so are dotfiles other than `.well-known/`, so a stray `.env` or
//! `.git` never ships.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::{
    hash::hash_copy,
    manifest::{CacheRule, FileEntry, MANIFEST_FILE, MAX_MANIFEST_BYTES, Manifest, Routing},
};

const MAX_PATH_LEN: usize = 512;

/// Routing and serving hints the app's build adapter emits; files come from the directory.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PackSpec {
    #[serde(default = "default_entry")]
    entry: String,
    #[serde(default)]
    routing: Routing,
    #[serde(default)]
    stable_paths: Vec<String>,
    #[serde(default)]
    cache: Vec<CacheRule>,
    #[serde(default)]
    cross_origin_resource: Vec<String>,
}

fn default_entry() -> String {
    "index.html".into()
}

#[derive(Debug)]
pub struct PackSummary {
    pub files: usize,
    pub unpacked_bytes: u64,
    pub archive_sha256: String,
}

fn allowed_name(name: &str) -> bool {
    !name.starts_with('.') || name == ".well-known"
}

#[cfg(unix)]
type DirRoot = rustix::fd::OwnedFd;
#[cfg(not(unix))]
type DirRoot = std::path::PathBuf;

/// Open the build root directory as a handle. Do not pass `O_NOFOLLOW` for the root itself
/// because system temp paths on macOS (`/var/folders/...`) traverse OS symlinks.
#[cfg(unix)]
fn open_dir_root(dir: &Path) -> io::Result<rustix::fd::OwnedFd> {
    use rustix::fs::{CWD, Mode, OFlags, openat};

    openat(
        CWD,
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)
}

#[cfg(not(unix))]
fn open_dir_root(dir: &Path) -> io::Result<std::path::PathBuf> {
    if !fs::metadata(dir)?.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a directory"));
    }
    Ok(dir.to_path_buf())
}

/// Open a regular file under `root` one segment at a time without following symlinks or blocking
/// on FIFOs or devices.
#[cfg(unix)]
fn open_regular_under(root: &rustix::fd::OwnedFd, key: &str) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, openat};

    if key.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty path"));
    }
    let mut cur: Option<rustix::fd::OwnedFd> = None;
    let mut parts = key.split('/').peekable();
    while let Some(seg) = parts.next() {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid path segment",
            ));
        }
        let parent = cur.as_ref().unwrap_or(root);
        if parts.peek().is_some() {
            let fd = openat(
                parent,
                seg,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(io::Error::from)?;
            cur = Some(fd);
        } else {
            let fd = openat(
                parent,
                seg,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(io::Error::from)?;
            let file = File::from(fd);
            if !file.metadata()?.file_type().is_file() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
            }
            return Ok(file);
        }
    }
    Err(io::Error::new(io::ErrorKind::InvalidInput, "empty path"))
}

#[cfg(not(unix))]
fn open_regular_under(root: &Path, key: &str) -> io::Result<File> {
    if key.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty path"));
    }
    let mut cur = root.to_path_buf();
    for seg in key.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid path segment",
            ));
        }
        cur.push(seg);
        if fs::symlink_metadata(&cur)?.file_type().is_symlink() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "symlink refused"));
        }
    }
    let file = File::open(&cur)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(file)
}

#[cfg(unix)]
fn walk_unix(
    dir_fd: rustix::fd::BorrowedFd<'_>,
    rel: &str,
    out: &mut BTreeMap<String, FileEntry>,
) -> Result<(), String> {
    use rustix::{
        fd::AsFd as _,
        fs::{Dir, Mode, OFlags, openat},
        io::Errno,
    };

    let mut names = Vec::new();
    let dir = Dir::read_from(dir_fd).map_err(|e| format!("cannot read directory: {}", io::Error::from(e)))?;
    for entry in dir {
        let entry = entry.map_err(|e| format!("cannot read directory: {}", io::Error::from(e)))?;
        let raw = entry.file_name().to_bytes();
        if raw == b"." || raw == b".." {
            continue;
        }
        let name = std::str::from_utf8(raw).map_err(|_| "file names must be UTF-8".to_owned())?;
        names.push(name.to_owned());
    }
    names.sort();

    for name in names {
        let key = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if !allowed_name(&name) {
            return Err(format!("refusing dotfile {key:?}; only .well-known/ may ship"));
        }
        let fd = match openat(
            dir_fd,
            name.as_str(),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::LOOP) => return Err(format!("refusing symlink {key:?}")),
            Err(e) => return Err(format!("{key}: {}", io::Error::from(e))),
        };
        let mut file = File::from(fd);
        let ft = file.metadata().map_err(|e| format!("{key}: {e}"))?.file_type();
        if ft.is_dir() {
            walk_unix(file.as_fd(), &key, out)?;
        } else if ft.is_file() {
            if key == MANIFEST_FILE {
                return Err("the build already contains manifest.json at its root".into());
            }
            let entry = hash_copy(&mut io::BufReader::new(&mut file), &mut io::sink())
                .map_err(|e| format!("{key}: {e}"))?;
            out.insert(key, entry);
        } else {
            return Err(format!("refusing special file {key:?}"));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn walk(root_fd: &DirRoot, rel: &str, out: &mut BTreeMap<String, FileEntry>) -> Result<(), String> {
    use rustix::fd::AsFd as _;

    walk_unix(root_fd.as_fd(), rel, out)
}

#[cfg(not(unix))]
fn walk(root: &DirRoot, rel: &str, out: &mut BTreeMap<String, FileEntry>) -> Result<(), String> {
    let dir = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let mut entries: Vec<_> = fs::read_dir(&dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e
            .file_name()
            .into_string()
            .map_err(|_| "file names must be UTF-8".to_owned())?;
        let key = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if !allowed_name(&name) {
            return Err(format!("refusing dotfile {key:?}; only .well-known/ may ship"));
        }
        let ft = e.file_type().map_err(|e| e.to_string())?;
        if ft.is_symlink() {
            return Err(format!("refusing symlink {key:?}"));
        } else if ft.is_dir() {
            walk(root, &key, out)?;
        } else if ft.is_file() {
            if key == MANIFEST_FILE {
                return Err("the build already contains manifest.json at its root".into());
            }
            let mut f = open_regular_under(root, &key).map_err(|e| format!("{key}: {e}"))?;
            let entry = hash_copy(&mut io::BufReader::new(&mut f), &mut io::sink())
                .map_err(|e| format!("{key}: {e}"))?;
            out.insert(key, entry);
        } else {
            return Err(format!("refusing special file {key:?}"));
        }
    }
    Ok(())
}

fn header(size: u64) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Regular);
    h.set_size(size);
    h.set_mode(0o644);
    h.set_mtime(0);
    h.set_uid(0);
    h.set_gid(0);
    h
}

struct VerifyReader<'a, R> {
    inner: io::Take<&'a mut R>,
    read: u64,
    hasher: Sha256,
}

impl<'a, R: Read> VerifyReader<'a, R> {
    fn new(reader: &'a mut R, limit: u64) -> Self {
        Self {
            inner: reader.take(limit),
            read: 0,
            hasher: Sha256::new(),
        }
    }
}

impl<R: Read> Read for VerifyReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
            self.read += n as u64;
        }
        Ok(n)
    }
}

struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
}

impl<W> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn finish(self) -> (W, String) {
        (self.inner, hex::encode(self.hasher.finalize()))
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn create_temp_archive(out: &Path) -> Result<(PathBuf, File), String> {
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;

        opts.mode(0o600);
    }
    for _ in 0..8 {
        let nonce = hex::encode(rand::random::<[u8; 8]>());
        let candidate = parent.join(format!(".kurokeep-pack-{nonce}.tmp"));
        match opts.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "cannot create temporary archive {}: {e}",
                    candidate.display()
                ));
            }
        }
    }
    Err(format!(
        "cannot allocate temporary archive alongside {}",
        out.display()
    ))
}

#[cfg(unix)]
fn apply_dest_permissions(file: &File, out: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    match fs::symlink_metadata(out) {
        Ok(meta) if meta.file_type().is_file() => {
            let mode = meta.permissions().mode() & 0o666;
            file.set_permissions(fs::Permissions::from_mode(mode))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(not(unix))]
fn apply_dest_permissions(_file: &File, _out: &Path) -> io::Result<()> {
    Ok(())
}

fn write_archive_inner(
    root_fd: &DirRoot,
    manifest: &Manifest,
    manifest_bytes: &[u8],
    file: File,
    out: &Path,
) -> Result<String, String> {
    let io = |e: io::Error| format!("cannot write {}: {e}", out.display());
    let hw = HashingWriter::new(BufWriter::new(file));
    let gz = flate2::GzBuilder::new()
        .mtime(0)
        .write(hw, flate2::Compression::default());
    let mut tar = tar::Builder::new(gz);
    tar.append_data(
        &mut header(manifest_bytes.len() as u64),
        MANIFEST_FILE,
        manifest_bytes,
    )
    .map_err(io)?;
    for (key, entry) in &manifest.files {
        let mut f = open_regular_under(root_fd, key).map_err(|e| format!("{key}: {e}"))?;
        let (bytes_read, digest) = {
            let mut reader = VerifyReader::new(&mut f, entry.size);
            let append_res = tar.append_data(&mut header(entry.size), key, &mut reader);
            if reader.read != entry.size && append_res.as_ref().is_err_and(|e| e.raw_os_error().is_none()) {
                return Err(format!("{key} was truncated during packing"));
            }
            append_res.map_err(io)?;
            (reader.read, hex::encode(reader.hasher.finalize()))
        };
        if bytes_read != entry.size {
            return Err(format!("{key} was truncated during packing"));
        }
        let mut extra = [0u8; 1];
        let grew = loop {
            match f.read(&mut extra) {
                Ok(n) => break n > 0,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("{key}: {e}")),
            }
        };
        if grew {
            return Err(format!("{key} grew during packing"));
        }
        if digest != entry.sha256 {
            return Err(format!("{key} digest changed during packing"));
        }
    }
    let gz = tar.into_inner().map_err(io)?;
    let mut hw = gz.finish().map_err(io)?;
    hw.flush().map_err(io)?;
    let (bw, digest) = hw.finish();
    let file = bw.into_inner().map_err(|e| io(e.into_error()))?;
    apply_dest_permissions(&file, out).map_err(io)?;
    file.sync_all().map_err(io)?;
    Ok(digest)
}

fn write_archive(
    root_fd: &DirRoot,
    manifest: &Manifest,
    manifest_bytes: &[u8],
    out: &Path,
) -> Result<String, String> {
    let io = |e: io::Error| format!("cannot write {}: {e}", out.display());
    let (tmp_path, tmp_file) = create_temp_archive(out)?;
    let mut guard = TempFileGuard(Some(tmp_path.clone()));
    let digest = write_archive_inner(root_fd, manifest, manifest_bytes, tmp_file, out)?;
    fs::rename(&tmp_path, out).map_err(io)?;
    guard.disarm();
    Ok(digest)
}

/// Pack `dir` as release `release` of `app`, with routing from the JSON spec at `spec_path`,
/// into the archive `out`. The manifest is validated with the same rules the server applies.
pub fn pack(
    dir: &Path,
    app: &str,
    release: &str,
    spec_path: &Path,
    out: &Path,
) -> Result<PackSummary, String> {
    let spec: PackSpec = serde_json::from_slice(
        &fs::read(spec_path).map_err(|e| format!("cannot read {}: {e}", spec_path.display()))?,
    )
    .map_err(|e| format!("invalid pack spec: {e}"))?;
    let root_fd = open_dir_root(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let mut files = BTreeMap::new();
    walk(&root_fd, "", &mut files)?;
    let manifest = Manifest {
        schema: 1,
        app: app.to_owned(),
        release: release.to_owned(),
        base: format!("/_r/{release}/"),
        entry: spec.entry,
        files,
        routing: spec.routing,
        stable_paths: spec.stable_paths,
        cache: spec.cache,
        cross_origin_resource: spec.cross_origin_resource,
    };
    manifest.validate(app, MAX_PATH_LEN)?;
    // The archive holds the manifest as well; the server counts every entry.
    let max_files = kernel::config::Limits::default().upload_max_files;
    if manifest.files.len() + 1 > max_files {
        return Err(format!(
            "{} files is more than the default upload limit of {} entries, manifest included",
            manifest.files.len(),
            max_files
        ));
    }
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    if manifest_bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(format!(
            "manifest.json would be {} bytes, more than the {} MiB the server accepts",
            manifest_bytes.len(),
            MAX_MANIFEST_BYTES >> 20
        ));
    }
    let archive_sha256 = write_archive(&root_fd, &manifest, &manifest_bytes, out)?;
    Ok(PackSummary {
        files: manifest.files.len(),
        unpacked_bytes: manifest.files.values().map(|f| f.size).sum(),
        archive_sha256,
    })
}

#[cfg(test)]
#[path = "pack_tests.rs"]
mod tests;

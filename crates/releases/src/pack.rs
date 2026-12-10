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

use crate::manifest::{CacheRule, MANIFEST_FILE, MAX_MANIFEST_BYTES, Manifest, Routing};

mod build_tree;

use build_tree::{DirRoot, open_dir_root, open_regular_under, walk};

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
    hasher: Sha256,
}

impl<'a, R: Read> VerifyReader<'a, R> {
    fn new(reader: &'a mut R, limit: u64) -> Self {
        Self {
            inner: reader.take(limit),
            hasher: Sha256::new(),
        }
    }

    fn finish(self) -> (u64, String) {
        (self.inner.limit(), hex::encode(self.hasher.finalize()))
    }
}

impl<R: Read> Read for VerifyReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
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

fn output_parent(out: &Path) -> &Path {
    out.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn check_output_outside_build(dir: &Path, out: &Path) -> Result<(), String> {
    if out.as_os_str().is_empty() {
        return Err("output path must not be empty".into());
    }
    let canonical_dir = fs::canonicalize(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let inside_err = || {
        format!(
            "output path {} must be outside the build directory {}",
            out.display(),
            dir.display()
        )
    };
    let parent = output_parent(out);
    match fs::canonicalize(parent) {
        Ok(canonical_parent) => {
            if canonical_parent.starts_with(&canonical_dir) {
                return Err(inside_err());
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            for ancestor in parent.ancestors().skip(1) {
                let candidate = if ancestor.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    ancestor
                };
                match fs::canonicalize(candidate) {
                    Ok(canonical_ancestor) => {
                        if canonical_ancestor.starts_with(&canonical_dir) {
                            return Err(inside_err());
                        }
                        break;
                    }
                    Err(ae) if ae.kind() == io::ErrorKind::NotFound => continue,
                    Err(ae) => return Err(format!("cannot inspect output path {}: {ae}", out.display())),
                }
            }
        }
        Err(e) => return Err(format!("cannot inspect output path {}: {e}", out.display())),
    }
    match fs::canonicalize(out) {
        Ok(canonical_out) => {
            if canonical_out.starts_with(&canonical_dir) {
                return Err(inside_err());
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot inspect output path {}: {e}", out.display())),
    }
    Ok(())
}

fn create_temp_archive(out: &Path) -> Result<(PathBuf, File), String> {
    let parent = output_parent(out);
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
        let mut reader = VerifyReader::new(&mut f, entry.size);
        let append_res = tar.append_data(&mut header(entry.size), key, &mut reader);
        let (remaining, digest) = reader.finish();
        match append_res {
            Ok(()) if remaining == 0 => {}
            Err(e) if remaining == 0 || e.raw_os_error().is_some() => return Err(io(e)),
            _ => return Err(format!("{key} was truncated during packing")),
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
    check_output_outside_build(dir, out)?;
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

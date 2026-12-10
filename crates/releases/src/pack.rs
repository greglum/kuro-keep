//! Generic release packer: walk a built frontend directory, write `manifest.json` with digests,
//! and produce a deterministic `.tar.gz` (sorted paths, zero timestamps and owners, fixed modes).
//! Symlinks are refused, and so are dotfiles other than `.well-known/`, so a stray `.env` or
//! `.git` never ships.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, BufWriter, Read, Write},
    path::Path,
};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::manifest::{CacheRule, MANIFEST_FILE, MAX_MANIFEST_BYTES, Manifest, Routing};

mod build_tree;
mod output;

use build_tree::{DirRoot, open_dir_root, open_regular_under, walk};
use output::{OutputDest, open_output_dest};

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

fn write_archive_inner(
    root_fd: &DirRoot,
    manifest: &Manifest,
    manifest_bytes: &[u8],
    file: File,
    dest: &OutputDest,
) -> Result<String, String> {
    let io = |e: io::Error| format!("cannot write {}: {e}", dest.display());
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
    dest.apply_dest_permissions(&file).map_err(io)?;
    file.sync_all().map_err(io)?;
    Ok(digest)
}

fn write_archive_to(
    root_fd: &DirRoot,
    walked_dirs: &BTreeSet<(u64, u64)>,
    manifest: &Manifest,
    manifest_bytes: &[u8],
    dest: &OutputDest,
) -> Result<String, String> {
    dest.ensure_outside_build(root_fd, walked_dirs)?;
    let (guard, tmp_file) = dest.create_temp()?;
    let digest = write_archive_inner(root_fd, manifest, manifest_bytes, tmp_file, dest)?;
    dest.commit_temp(root_fd, walked_dirs, guard)?;
    Ok(digest)
}

#[cfg(test)]
fn write_archive(
    root_fd: &DirRoot,
    manifest: &Manifest,
    manifest_bytes: &[u8],
    out: &Path,
) -> Result<String, String> {
    let dest = open_output_dest(root_fd, Path::new("."), out)?;
    write_archive_to(root_fd, &BTreeSet::new(), manifest, manifest_bytes, &dest)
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
    let dest = open_output_dest(&root_fd, dir, out)?;
    let mut files = BTreeMap::new();
    let mut walked_dirs = BTreeSet::new();
    walk(&root_fd, "", &mut files, &mut walked_dirs)?;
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
    let archive_sha256 = write_archive_to(&root_fd, &walked_dirs, &manifest, &manifest_bytes, &dest)?;
    Ok(PackSummary {
        files: manifest.files.len(),
        unpacked_bytes: manifest.files.values().map(|f| f.size).sum(),
        archive_sha256,
    })
}

#[cfg(test)]
#[path = "pack_output_tests.rs"]
mod output_tests;
#[cfg(test)]
#[path = "pack_tests.rs"]
mod tests;

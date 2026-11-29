//! Generic release packer: walk a built frontend directory, write `manifest.json` with digests,
//! and produce a deterministic `.tar.gz` (sorted paths, zero timestamps and owners, fixed modes).
//! Symlinks are refused, and so are dotfiles other than `.well-known/`, so a stray `.env` or
//! `.git` never ships.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufWriter, Read, Write},
    path::Path,
};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::{
    hash::{digest_file, hash_copy},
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

fn walk(
    root: &Path,
    root_fd: &DirRoot,
    rel: &str,
    out: &mut BTreeMap<String, FileEntry>,
) -> Result<(), String> {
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
            walk(root, root_fd, &key, out)?;
        } else if ft.is_file() {
            if key == MANIFEST_FILE {
                return Err("the build already contains manifest.json at its root".into());
            }
            let mut f = open_regular_under(root_fd, &key).map_err(|e| format!("{key}: {e}"))?;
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

fn write_archive_inner(
    root_fd: &DirRoot,
    manifest: &Manifest,
    manifest_bytes: &[u8],
    file: File,
    out: &Path,
) -> Result<(), String> {
    let io = |e: io::Error| format!("cannot write {}: {e}", out.display());
    let gz = flate2::GzBuilder::new()
        .mtime(0)
        .write(BufWriter::new(file), flate2::Compression::default());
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
    gz.finish().map_err(io)?.flush().map_err(io)?;
    Ok(())
}

fn write_archive(dir: &Path, manifest: &Manifest, manifest_bytes: &[u8], out: &Path) -> Result<(), String> {
    let root_fd = open_dir_root(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let io = |e: io::Error| format!("cannot write {}: {e}", out.display());
    let file = File::create(out).map_err(io)?;
    if let Err(err) = write_archive_inner(&root_fd, manifest, manifest_bytes, file, out) {
        let _ = fs::remove_file(out);
        return Err(err);
    }
    Ok(())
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
    walk(dir, &root_fd, "", &mut files)?;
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
    write_archive(dir, &manifest, &manifest_bytes, out)?;
    let io = |e: io::Error| format!("cannot write {}: {e}", out.display());
    Ok(PackSummary {
        files: manifest.files.len(),
        unpacked_bytes: manifest.files.values().map(|f| f.size).sum(),
        archive_sha256: digest_file(out).map_err(io)?.sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walk_manifest(dir: &Path) -> (Manifest, Vec<u8>) {
        let root_fd = open_dir_root(dir).expect("open root");
        let mut files = BTreeMap::new();
        walk(dir, &root_fd, "", &mut files).expect("walk");
        let manifest = Manifest {
            schema: 1,
            app: "demo".into(),
            release: "v1".into(),
            base: "/_r/v1/".into(),
            entry: "index.html".into(),
            files,
            routing: Routing::default(),
            stable_paths: Vec::new(),
            cache: Vec::new(),
            cross_origin_resource: Vec::new(),
        };
        manifest.validate("demo", MAX_PATH_LEN).expect("valid manifest");
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).expect("serialize manifest");
        (manifest, manifest_bytes)
    }

    fn write_fixture_build(dir: &Path) {
        fs::create_dir_all(dir.join("sub")).expect("mkdir sub");
        fs::create_dir_all(dir.join(".well-known")).expect("mkdir .well-known");
        fs::write(dir.join("index.html"), b"<html>hello</html>").expect("write index");
        fs::write(dir.join("sub/app.js"), b"console.log('hi');").expect("write app.js");
        fs::write(dir.join(".well-known/security.txt"), b"Contact: security\n").expect("write well-known");
    }

    #[test]
    fn pack_succeeds_and_walk_rejects_dotfiles_and_symlinks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build = tmp.path().join("build");
        write_fixture_build(&build);
        let spec = tmp.path().join("spec.json");
        fs::write(&spec, "{}").expect("write spec");
        let out = tmp.path().join("out.tar.gz");

        let summary = pack(&build, "demo", "v1", &spec, &out).expect("pack succeeds");
        assert_eq!(summary.files, 3);
        assert!(out.exists());
        assert_eq!(
            summary.archive_sha256,
            digest_file(&out).expect("digest archive").sha256
        );

        let dot_build = tmp.path().join("dot-build");
        write_fixture_build(&dot_build);
        fs::write(dot_build.join(".env"), b"SECRET=1").expect("write dotfile");
        let dot_out = tmp.path().join("dot.tar.gz");
        let err = pack(&dot_build, "demo", "v1", &spec, &dot_out).expect_err("reject dotfile");
        assert!(err.contains(".env"), "{err}");
        assert!(!dot_out.exists());

        #[cfg(unix)]
        {
            let sym_build = tmp.path().join("sym-build");
            write_fixture_build(&sym_build);
            let outside = tmp.path().join("outside.txt");
            fs::write(&outside, b"outside").expect("write outside");
            std::os::unix::fs::symlink(&outside, sym_build.join("leak.txt")).expect("symlink");
            let sym_out = tmp.path().join("sym.tar.gz");
            let err = pack(&sym_build, "demo", "v1", &spec, &sym_out).expect_err("reject symlink");
            assert!(err.contains("symlink"), "{err}");
            assert!(!sym_out.exists());
        }
    }

    #[test]
    fn write_archive_rejects_same_length_overwrite_and_removes_out() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build = tmp.path().join("build");
        write_fixture_build(&build);
        let (manifest, manifest_bytes) = walk_manifest(&build);

        fs::write(build.join("index.html"), b"<html>world</html>").expect("overwrite same len");
        let out = tmp.path().join("overwrite.tar.gz");
        let err = write_archive(&build, &manifest, &manifest_bytes, &out).expect_err("reject modified bytes");
        assert!(err.contains("digest changed"), "{err}");
        assert!(!out.exists());
    }

    #[test]
    fn write_archive_rejects_truncation_and_removes_out() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build = tmp.path().join("build");
        write_fixture_build(&build);
        let (manifest, manifest_bytes) = walk_manifest(&build);

        fs::write(build.join("index.html"), b"<html>").expect("truncate");
        let out = tmp.path().join("truncated.tar.gz");
        let err = write_archive(&build, &manifest, &manifest_bytes, &out).expect_err("reject truncated file");
        assert!(err.contains("truncated"), "{err}");
        assert!(!out.exists());
    }

    #[test]
    fn write_archive_rejects_growth_and_removes_out() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build = tmp.path().join("build");
        write_fixture_build(&build);
        let (manifest, manifest_bytes) = walk_manifest(&build);

        fs::write(build.join("index.html"), b"<html>hello</html>!").expect("grow");
        let out = tmp.path().join("grew.tar.gz");
        let err = write_archive(&build, &manifest, &manifest_bytes, &out).expect_err("reject grown file");
        assert!(err.contains("grew"), "{err}");
        assert!(!out.exists());
    }

    #[cfg(unix)]
    #[test]
    fn write_archive_rejects_swapped_file_symlink_and_removes_out() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build = tmp.path().join("build");
        write_fixture_build(&build);
        let (manifest, manifest_bytes) = walk_manifest(&build);

        let target = tmp.path().join("same-bytes.html");
        fs::write(&target, b"<html>hello</html>").expect("write target");
        let path = build.join("index.html");
        fs::remove_file(&path).expect("remove original");
        std::os::unix::fs::symlink(&target, &path).expect("swap symlink");

        let out = tmp.path().join("file-symlink.tar.gz");
        let err = write_archive(&build, &manifest, &manifest_bytes, &out).expect_err("reject file symlink");
        assert!(err.contains("index.html"), "{err}");
        assert!(!out.exists());
    }

    #[cfg(unix)]
    #[test]
    fn write_archive_rejects_swapped_subdir_symlink_and_removes_out() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build = tmp.path().join("build");
        write_fixture_build(&build);
        let (manifest, manifest_bytes) = walk_manifest(&build);

        let target_dir = tmp.path().join("target-sub");
        fs::create_dir_all(&target_dir).expect("mkdir target sub");
        fs::write(target_dir.join("app.js"), b"console.log('hi');").expect("write target app.js");
        let sub = build.join("sub");
        fs::remove_dir_all(&sub).expect("remove sub");
        std::os::unix::fs::symlink(&target_dir, &sub).expect("swap sub symlink");

        let out = tmp.path().join("dir-symlink.tar.gz");
        let err = write_archive(&build, &manifest, &manifest_bytes, &out).expect_err("reject subdir symlink");
        assert!(err.contains("sub/app.js"), "{err}");
        assert!(!out.exists());
    }
}

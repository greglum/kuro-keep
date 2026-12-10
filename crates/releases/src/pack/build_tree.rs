//! Build-tree traversal and symlink-safe file opening for release packing.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io,
    path::Path,
};

use crate::{
    hash::hash_copy,
    manifest::{FileEntry, MANIFEST_FILE},
};

#[cfg(unix)]
pub(super) type DirRoot = rustix::fd::OwnedFd;
#[cfg(not(unix))]
pub(super) type DirRoot = std::path::PathBuf;

fn child_key(rel: &str, name: &str) -> Result<String, String> {
    let key = if rel.is_empty() {
        name.to_owned()
    } else {
        format!("{rel}/{name}")
    };
    if name.starts_with('.') && name != ".well-known" {
        return Err(format!("refusing dotfile {key:?}; only .well-known/ may ship"));
    }
    Ok(key)
}

enum EntryKind {
    Dir,
    File,
}

fn classify_entry(key: &str, ft: fs::FileType) -> Result<EntryKind, String> {
    if ft.is_symlink() {
        Err(format!("refusing symlink {key:?}"))
    } else if ft.is_dir() {
        Ok(EntryKind::Dir)
    } else if ft.is_file() {
        if key == MANIFEST_FILE {
            return Err("the build already contains manifest.json at its root".into());
        }
        Ok(EntryKind::File)
    } else {
        Err(format!("refusing special file {key:?}"))
    }
}

fn record_file(key: String, mut file: File, out: &mut BTreeMap<String, FileEntry>) -> Result<(), String> {
    let entry =
        hash_copy(&mut io::BufReader::new(&mut file), &mut io::sink()).map_err(|e| format!("{key}: {e}"))?;
    out.insert(key, entry);
    Ok(())
}

/// Open the build root directory as a handle. Do not pass `O_NOFOLLOW` for the root itself
/// because system temp paths on macOS (`/var/folders/...`) traverse OS symlinks.
#[cfg(unix)]
pub(super) fn open_dir_root(dir: &Path) -> io::Result<DirRoot> {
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
pub(super) fn open_dir_root(dir: &Path) -> io::Result<DirRoot> {
    if !fs::metadata(dir)?.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a directory"));
    }
    Ok(dir.to_path_buf())
}

fn validate_segment(seg: &str) -> io::Result<()> {
    if seg.is_empty() || seg == "." || seg == ".." {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid path segment",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn open_no_follow(root: &DirRoot, key: &str) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, openat};

    let mut cur: Option<rustix::fd::OwnedFd> = None;
    let mut parts = key.split('/').peekable();
    while let Some(seg) = parts.next() {
        validate_segment(seg)?;
        let parent = cur.as_ref().unwrap_or(root);
        let is_dir = parts.peek().is_some();
        let flags = if is_dir {
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
        } else {
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
        };
        let fd = openat(parent, seg, flags, Mode::empty()).map_err(io::Error::from)?;
        if is_dir {
            cur = Some(fd);
        } else {
            return Ok(File::from(fd));
        }
    }
    Err(io::Error::new(io::ErrorKind::InvalidInput, "empty path"))
}

#[cfg(not(unix))]
fn open_no_follow(root: &DirRoot, key: &str) -> io::Result<File> {
    let mut cur = root.to_path_buf();
    for seg in key.split('/') {
        validate_segment(seg)?;
        cur.push(seg);
        if fs::symlink_metadata(&cur)?.file_type().is_symlink() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "symlink refused"));
        }
    }
    File::open(&cur)
}

/// Open a regular file under `root` one segment at a time without following symlinks
/// (and without blocking on FIFOs or devices on Unix).
pub(super) fn open_regular_under(root: &DirRoot, key: &str) -> io::Result<File> {
    if key.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty path"));
    }
    let file = open_no_follow(root, key)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(file)
}

#[cfg(unix)]
pub(super) fn dir_id(fd: rustix::fd::BorrowedFd<'_>) -> io::Result<(u64, u64)> {
    let st = rustix::fs::fstat(fd).map_err(io::Error::from)?;
    #[allow(clippy::unnecessary_cast)]
    Ok((st.st_dev as u64, st.st_ino as u64))
}

/// Walk the build directory in sorted order and record digests for every regular file.
#[cfg(unix)]
pub(super) fn walk(
    dir: &DirRoot,
    rel: &str,
    out: &mut BTreeMap<String, FileEntry>,
    visited_dirs: &mut BTreeSet<(u64, u64)>,
) -> Result<(), String> {
    use rustix::{
        fd::{AsFd as _, OwnedFd},
        fs::{Dir, Mode, OFlags, openat},
        io::Errno,
    };

    let dir_fd = dir.as_fd();
    let id = dir_id(dir_fd).map_err(|e| format!("cannot inspect directory: {e}"))?;
    visited_dirs.insert(id);
    let mut names = Vec::new();
    let entries =
        Dir::read_from(dir_fd).map_err(|e| format!("cannot read directory: {}", io::Error::from(e)))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read directory: {}", io::Error::from(e)))?;
        let raw = entry.file_name().to_bytes();
        if raw != b"." && raw != b".." {
            let name = std::str::from_utf8(raw).map_err(|_| "file names must be UTF-8".to_owned())?;
            names.push(name.to_owned());
        }
    }
    names.sort();

    for name in names {
        let key = child_key(rel, &name)?;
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
        let file = File::from(fd);
        let ft = file.metadata().map_err(|e| format!("{key}: {e}"))?.file_type();
        match classify_entry(&key, ft)? {
            EntryKind::Dir => walk(&OwnedFd::from(file), &key, out, visited_dirs)?,
            EntryKind::File => record_file(key, file, out)?,
        }
    }
    Ok(())
}

/// Walk the build directory in sorted order and record digests for every regular file.
#[cfg(not(unix))]
pub(super) fn walk(
    root: &DirRoot,
    rel: &str,
    out: &mut BTreeMap<String, FileEntry>,
    visited_dirs: &mut BTreeSet<(u64, u64)>,
) -> Result<(), String> {
    let _ = visited_dirs;
    walk_inner(root, rel, out)
}

#[cfg(not(unix))]
fn walk_inner(root: &DirRoot, rel: &str, out: &mut BTreeMap<String, FileEntry>) -> Result<(), String> {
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
        let key = child_key(rel, &name)?;
        let ft = e.file_type().map_err(|e| e.to_string())?;
        match classify_entry(&key, ft)? {
            EntryKind::Dir => walk_inner(root, &key, out)?,
            EntryKind::File => {
                let file = open_regular_under(root, &key).map_err(|e| format!("{key}: {e}"))?;
                record_file(key, file, out)?;
            }
        }
    }
    Ok(())
}

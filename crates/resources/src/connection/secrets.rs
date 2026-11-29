//! Connection credential scope. A connection sends its credential to an operator-chosen host,
//! so a reference must not reach the control database URL, the OIDC client secret or any other
//! host secret: environment references must be `env:KUROKEEP_CONN_*` (or legacy
//! `env:KUROGATE_CONN_*` / `env:MW_CONN_*`), and file references must name
//! a regular file of at most 16 KiB (`kernel::secret::MAX_FILE_BYTES`) inside
//! `connection_secrets_dir`. Trimming follows `kernel::secret::trimmed`; only the path rules
//! differ: host secrets follow symlinks (secret mounts can be links), connection secrets never.
//!
//! A file is opened relative to a handle on the canonical directory, one component at a time,
//! and no component may be a symlink (`O_NOFOLLOW` at every step), so swapping a subdirectory
//! or the file for a symlink between check and open is refused rather than followed. Each
//! component is checked with a no-follow `fstatat` before it is opened, so a device node or a
//! FIFO is never opened, and the open handle must be the same device and inode that was
//! checked. A missing component means "not set yet". Deployment rule: the directory and
//! everything inside it are root-owned and not writable by the middleware user; hard links
//! inside it are the operator's responsibility, since a hard link is indistinguishable from
//! the file it names. Errors and `set` answer only inside that scope, so neither is an
//! existence oracle outside it. Values are read once per client; a rotated key takes effect
//! after any connection edit or a restart.

use std::{
    io::Read,
    os::fd::{AsFd, OwnedFd},
    path::{Component, Path, PathBuf},
};

use kernel::secret::{MAX_FILE_BYTES, Secret, SecretRef, trimmed};
use rustix::{
    fs::{AtFlags, FileType, Mode, OFlags, Stat},
    io::Errno,
};

pub const ENV_PREFIX: &str = "KUROKEEP_CONN_";
const ENV_PREFIXES: &[&str] = &[ENV_PREFIX, "KUROGATE_CONN_", "MW_CONN_"];

const OUT_OF_SCOPE: &str = "connection secrets must be env:KUROKEEP_CONN_* (or legacy env:KUROGATE_CONN_* / env:MW_CONN_*) or a file inside connection_secrets_dir";
const NOT_A_SMALL_FILE: &str =
    "connection secret files must be regular files of at most 16 KiB, with no symlink in the path";
const UNREADABLE: &str = "connection credential file is unreadable";

/// The lexical rule, checked before any filesystem access.
fn in_scope(r: &SecretRef, dir: &Path) -> bool {
    match r {
        SecretRef::Env(n) => ENV_PREFIXES
            .iter()
            .any(|prefix| n.len() > prefix.len() && n.starts_with(prefix)),
        SecretRef::File(p) => components(Path::new(p), dir).is_some(),
    }
}

/// The path below `dir`, as plain names: `None` for a path outside it, the directory itself,
/// or one with `..` (or anything else that is not a plain name).
fn components<'a>(path: &'a Path, dir: &Path) -> Option<Vec<&'a std::ffi::OsStr>> {
    let rest = path.strip_prefix(dir).ok()?;
    let names: Option<Vec<_>> = rest
        .components()
        .map(|c| match c {
            Component::Normal(n) => Some(n),
            _ => None,
        })
        .collect();
    names.filter(|n| !n.is_empty())
}

/// An open failure: a missing component is `None` (not set yet); a symlink (`ELOOP`) or a
/// non-directory where a directory belongs (`ENOTDIR`) breaks the file rule.
fn open_err(e: Errno) -> Result<Option<Vec<u8>>, &'static str> {
    match e {
        Errno::NOENT => Ok(None),
        Errno::LOOP | Errno::NOTDIR | Errno::MLINK => Err(NOT_A_SMALL_FILE),
        _ => Err(UNREADABLE),
    }
}

fn kind(st: &Stat) -> FileType {
    FileType::from_raw_mode(st.st_mode)
}

fn same(a: &Stat, b: &Stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}

/// Read an in-scope file under the rules above. Blocking: call through `read_file`.
/// `Ok(None)`: the file, or a directory on its path, does not exist (yet).
fn read_blocking(path: &Path, dir: &Path) -> Result<Option<Vec<u8>>, &'static str> {
    let names = components(path, dir).ok_or(OUT_OF_SCOPE)?;
    let Some((last, parents)) = names.split_last() else {
        return Err(OUT_OF_SCOPE);
    };
    let base = match std::fs::canonicalize(dir) {
        Ok(base) => base,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(UNREADABLE),
    };
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut cur: OwnedFd = match rustix::fs::open(&base, dir_flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(e) => return open_err(e),
    };
    for name in parents {
        let flags = dir_flags | OFlags::NOFOLLOW;
        cur = match rustix::fs::openat(cur.as_fd(), *name, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(e) => return open_err(e),
        };
    }
    // Checked before opening: opening a device or a FIFO could have side effects or block.
    let checked = match rustix::fs::statat(cur.as_fd(), *last, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(e) => return open_err(e),
    };
    if kind(&checked) != FileType::RegularFile || checked.st_size as u64 > MAX_FILE_BYTES {
        return Err(NOT_A_SMALL_FILE);
    }
    // NONBLOCK and NOCTTY: a FIFO or terminal swapped in since the check neither waits for a
    // writer nor becomes the controlling terminal; the handle check below then refuses it.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let fd = match rustix::fs::openat(cur.as_fd(), *last, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(e) => return open_err(e),
    };
    let opened = rustix::fs::fstat(&fd).map_err(|_| UNREADABLE)?;
    if !same(&opened, &checked)
        || kind(&opened) != FileType::RegularFile
        || opened.st_size as u64 > MAX_FILE_BYTES
    {
        return Err(NOT_A_SMALL_FILE);
    }
    let mut buf = Vec::new();
    std::fs::File::from(fd)
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|_| UNREADABLE)?;
    if buf.len() as u64 > MAX_FILE_BYTES {
        return Err(NOT_A_SMALL_FILE);
    }
    Ok(Some(buf))
}

/// `read_blocking` off the async runtime.
async fn read_file(path: &Path, dir: &Path) -> Result<Option<Vec<u8>>, &'static str> {
    let (path, dir): (PathBuf, PathBuf) = (path.to_owned(), dir.to_owned());
    tokio::task::spawn_blocking(move || read_blocking(&path, &dir))
        .await
        .map_err(|_| UNREADABLE)?
}

/// Check a reference when a connection is saved. A file that does not exist yet is accepted
/// (it shows `set: false`); one that exists must already satisfy the read rules.
pub async fn check(r: &SecretRef, dir: &Path) -> Result<(), &'static str> {
    if !in_scope(r, dir) {
        return Err(OUT_OF_SCOPE);
    }
    match r {
        SecretRef::Env(_) => Ok(()),
        SecretRef::File(p) => read_file(Path::new(p), dir).await.map(|_| ()),
    }
}

/// Read a connection credential under the scope rules. Errors are fixed text.
pub async fn resolve(r: &SecretRef, dir: &Path) -> Result<Secret, &'static str> {
    if !in_scope(r, dir) {
        return Err(OUT_OF_SCOPE);
    }
    let value = match r {
        SecretRef::Env(n) => std::env::var(n).map_err(|_| "connection credential is unset")?,
        SecretRef::File(p) => {
            let buf = read_file(Path::new(p), dir)
                .await?
                .ok_or("connection credential file is missing")?;
            String::from_utf8(buf).map_err(|_| "connection credential is not UTF-8")?
        }
    };
    let value = trimmed(&value).ok_or("connection credential is empty")?;
    Ok(Secret::new(value.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(s: &str) -> SecretRef {
        SecretRef::try_from(s.to_owned()).expect("reference")
    }

    #[test]
    fn the_lexical_scope_is_kurokeep_or_legacy_conn_env_or_the_directory() {
        let dir = Path::new("/etc/middleware/connections");
        assert!(in_scope(&r("env:KUROKEEP_CONN_OPENAI"), dir));
        assert!(in_scope(&r("env:KUROGATE_CONN_OPENAI"), dir));
        assert!(in_scope(&r("env:MW_CONN_OPENAI"), dir));
        assert!(in_scope(&r("file:/etc/middleware/connections/openai"), dir));
        assert!(in_scope(&r("file:/etc/middleware/connections/team/openai"), dir));
        for bad in [
            "env:DATABASE_URL",
            "env:KUROKEEP_CONN_",
            "env:KUROGATE_CONN_",
            "env:MW_CONN_",
            "env:KUROKEEP_OTHER",
            "env:KUROGATE_OTHER",
            "file:/etc/middleware/connections",
            "file:/etc/middleware/connections/",
            "file:/etc/middleware/connections-other/x",
            "file:/etc/middleware/oidc",
        ] {
            assert!(!in_scope(&r(bad), dir), "{bad}");
        }
        // `SecretRef` refuses `..` already; the walk refuses it again on its own.
        for bad in [
            "/etc/middleware/connections/../oidc",
            "/etc/middleware/connections/a/../../oidc",
        ] {
            assert!(components(Path::new(bad), dir).is_none(), "{bad}");
        }
    }

    /// Device nodes are refused before they are opened: `/dev/zero` would never end and
    /// `/dev/null` reads empty. Uses `/dev` as the directory, so no root is needed.
    #[test]
    fn device_nodes_are_refused_without_opening() {
        for dev in ["/dev/null", "/dev/zero"] {
            assert_eq!(
                read_blocking(Path::new(dev), Path::new("/dev")),
                Err(NOT_A_SMALL_FILE),
                "{dev}"
            );
        }
        assert_eq!(
            read_blocking(Path::new("/dev/mw-no-such-node"), Path::new("/dev")),
            Ok(None)
        );
    }
}

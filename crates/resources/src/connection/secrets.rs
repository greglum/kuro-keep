//! Connection credential scope. A connection sends its credential to an operator-chosen host,
//! so a reference must not reach the control database URL, the OIDC client secret or any other
//! host secret: environment references must be `env:MW_CONN_*`, and file references must name
//! a regular file of at most 16 KiB inside `connection_secrets_dir`. The path must resolve
//! inside that directory, its last component must not be a symlink, and the file actually
//! opened must be the one checked (same device and inode), so a swap between check and open
//! is refused. Errors and `set` answer only inside that scope, so neither is an existence
//! oracle outside it. Values are read once per client; a rotated key takes effect after any
//! connection edit or a restart.

use std::{
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use kernel::secret::{Secret, SecretRef};
use rustix::fs::{Mode, OFlags};

pub const ENV_PREFIX: &str = "MW_CONN_";
pub const MAX_BYTES: u64 = 16 * 1024;

const OUT_OF_SCOPE: &str = "connection secrets must be env:MW_CONN_* or a file inside connection_secrets_dir";
const NOT_A_SMALL_FILE: &str = "connection secret files must be regular files of at most 16 KiB";
const UNREADABLE: &str = "connection credential file is unreadable";

/// The lexical rule, checked before any filesystem access.
fn in_scope(r: &SecretRef, dir: &Path) -> bool {
    match r {
        SecretRef::Env(n) => n.len() > ENV_PREFIX.len() && n.starts_with(ENV_PREFIX),
        SecretRef::File(p) => {
            let p = Path::new(p);
            p.starts_with(dir) && p != dir
        }
    }
}

/// Read an in-scope file under the rules above. Blocking: call through `read_file`.
/// `Ok(None)`: the file does not exist (yet).
fn read_blocking(path: &Path, dir: &Path) -> Result<Option<Vec<u8>>, &'static str> {
    let real = match std::fs::canonicalize(path) {
        Ok(real) => real,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(NOT_A_SMALL_FILE),
    };
    let dir = std::fs::canonicalize(dir).map_err(|_| OUT_OF_SCOPE)?;
    if !real.starts_with(&dir) {
        return Err(OUT_OF_SCOPE);
    }
    // Checked before opening: opening a device could have side effects.
    let meta = std::fs::metadata(&real).map_err(|_| NOT_A_SMALL_FILE)?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Err(NOT_A_SMALL_FILE);
    }
    // The checked path, not `real`: a symlink as the last component fails here (ELOOP), and a
    // FIFO swapped in since the check opens without waiting for a writer.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = rustix::fs::open(path, flags, Mode::empty()).map_err(|e| {
        if e == rustix::io::Errno::LOOP {
            NOT_A_SMALL_FILE
        } else {
            UNREADABLE
        }
    })?;
    let file = std::fs::File::from(fd);
    let opened = file.metadata().map_err(|_| UNREADABLE)?;
    let same = opened.dev() == meta.dev() && opened.ino() == meta.ino();
    if !same || !opened.is_file() || opened.len() > MAX_BYTES {
        return Err(NOT_A_SMALL_FILE);
    }
    let mut buf = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|_| UNREADABLE)?;
    if buf.len() as u64 > MAX_BYTES {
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
    let value = value.trim_end_matches(['\n', '\r']);
    if value.is_empty() {
        return Err("connection credential is empty");
    }
    Ok(Secret::new(value.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(s: &str) -> SecretRef {
        SecretRef::try_from(s.to_owned()).expect("reference")
    }

    #[test]
    fn the_lexical_scope_is_mw_conn_env_or_the_directory() {
        let dir = Path::new("/etc/middleware/connections");
        assert!(in_scope(&r("env:MW_CONN_OPENAI"), dir));
        assert!(in_scope(&r("file:/etc/middleware/connections/openai"), dir));
        for bad in [
            "env:DATABASE_URL",
            "env:MW_CONN_",
            "file:/etc/middleware/connections",
            "file:/etc/middleware/connections-other/x",
            "file:/etc/middleware/oidc",
        ] {
            assert!(!in_scope(&r(bad), dir), "{bad}");
        }
    }
}

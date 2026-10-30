//! The one SHA-256 loop: copy a stream while hashing and counting it.

use std::{
    fs::File,
    io::{self, BufReader, Read, Write},
    path::Path,
};

use sha2::{Digest, Sha256};

use crate::manifest::FileEntry;

pub fn hash_copy(src: &mut impl Read, dst: &mut impl Write) -> io::Result<FileEntry> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        dst.write_all(&buf[..n])?;
        size += n as u64;
    }
    dst.flush()?;
    Ok(FileEntry {
        sha256: hex::encode(hasher.finalize()),
        size,
    })
}

pub fn digest_file(path: &Path) -> io::Result<FileEntry> {
    hash_copy(&mut BufReader::new(File::open(path)?), &mut io::sink())
}

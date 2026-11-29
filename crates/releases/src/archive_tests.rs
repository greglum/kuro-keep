use std::{collections::BTreeMap, os::unix::fs::PermissionsExt};

use sha2::{Digest, Sha256};

use super::{ExtractError, Limits, extract, normalize};
use crate::manifest::{FileEntry, Manifest};

#[derive(Clone, Copy)]
enum Entry<'a> {
    File(&'a str, &'a [u8]),
    Dir(&'a str),
}

fn limits() -> Limits {
    Limits {
        max_files: 20,
        max_unpacked: 64 * 1024,
        max_path_len: 255,
    }
}

fn manifest_bytes(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut map = BTreeMap::new();
    for (path, data) in files {
        map.insert(
            (*path).to_owned(),
            FileEntry {
                sha256: hex::encode(Sha256::digest(data)),
                size: data.len() as u64,
            },
        );
    }
    let entry = files
        .first()
        .map_or_else(|| "index.html".to_owned(), |(p, _)| (*p).to_owned());
    serde_json::to_vec(&Manifest {
        schema: 1,
        app: "app".into(),
        release: "r1".into(),
        base: "/_r/r1/".into(),
        entry,
        files: map,
        routing: Default::default(),
        stable_paths: Vec::new(),
        cache: Vec::new(),
        cross_origin_resource: Vec::new(),
    })
    .expect("serialize test manifest")
}

fn write_tar(path: &std::path::Path, entries: &[Entry<'_>]) {
    let mut b = tar::Builder::new(std::fs::File::create(path).expect("create tar file"));
    for e in entries {
        let mut h = tar::Header::new_gnu();
        match e {
            Entry::File(name, data) => {
                h.set_entry_type(tar::EntryType::Regular);
                h.set_size(data.len() as u64);
                h.set_mode(0o644);
                h.set_cksum();
                b.append_data(&mut h, name, *data).expect("append tar file entry");
            }
            Entry::Dir(name) => {
                h.set_entry_type(tar::EntryType::Directory);
                h.set_size(0);
                h.set_mode(0o755);
                h.set_cksum();
                b.append_data(&mut h, name, &[][..])
                    .expect("append tar dir entry");
            }
        }
    }
    b.finish().expect("finish tar");
}

fn assert_rejected(entries: &[Entry<'_>], needle: &str) {
    let dir = tempfile::tempdir().expect("create tempdir");
    let archive = dir.path().join("case.tar");
    let dest = dir.path().join("dest");
    std::fs::create_dir(&dest).expect("create dest");
    let manifest = manifest_bytes(&[("index.html", b"ok")]);
    let mut all = Vec::with_capacity(entries.len() + 1);
    all.push(Entry::File("manifest.json", &manifest));
    all.extend_from_slice(entries);
    write_tar(&archive, &all);
    match extract(&archive, &dest, "app", &limits()) {
        Err(ExtractError::Rejected(reason)) => {
            assert!(
                reason.contains(needle),
                "expected rejection containing {needle:?}, got {reason:?}"
            );
        }
        Err(ExtractError::Write(e)) => panic!("expected rejection, got write error: {e}"),
        Ok(_) => panic!("expected rejection, got Ok"),
    }
}

/// A destination the server cannot write is its own fault, never "could not be read".
#[test]
fn a_failed_destination_write_is_not_an_archive_rejection() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let archive = dir.path().join("a.tar");
    write_tar(&archive, &[Entry::File("a.txt", b"hi")]);
    let dest = dir.path().join("dest");
    std::fs::create_dir(&dest).expect("create dest");
    std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o555)).expect("chmod read-only");
    let got = extract(&archive, &dest, "app", &limits());
    std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755)).expect("restore writable mode");
    assert!(matches!(got, Err(ExtractError::Write(_))));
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

#[test]
fn rejects_file_and_dir_case_collisions() {
    assert_rejected(
        &[Entry::File("Assets/a.js", b"a"), Entry::File("assets", b"b")],
        "only by case",
    );
    assert_rejected(
        &[Entry::File("assets", b"b"), Entry::File("Assets/a.js", b"a")],
        "only by case",
    );
    assert_rejected(
        &[Entry::Dir("Assets"), Entry::File("assets", b"b")],
        "only by case",
    );
    assert_rejected(
        &[Entry::File("assets", b"b"), Entry::Dir("Assets")],
        "only by case",
    );
    assert_rejected(
        &[Entry::Dir("Assets"), Entry::File("assets/a.js", b"a")],
        "only by case",
    );
    assert_rejected(
        &[Entry::File("assets/a.js", b"a"), Entry::Dir("Assets")],
        "only by case",
    );
}

#[test]
fn rejects_dir_and_dir_case_collisions() {
    assert_rejected(&[Entry::Dir("Assets"), Entry::Dir("assets")], "only by case");
    assert_rejected(
        &[Entry::File("Assets/a.js", b"a"), Entry::File("assets/b.js", b"b")],
        "only by case",
    );
    assert_rejected(
        &[Entry::File("assets/Sub/a.js", b"a"), Entry::Dir("assets/sub")],
        "only by case",
    );
}

#[test]
fn rejects_ancestor_file_and_subdir_collisions() {
    assert_rejected(
        &[Entry::File("foo", b"x"), Entry::Dir("foo/sub")],
        "both a file and a directory",
    );
    assert_rejected(
        &[Entry::Dir("foo/sub"), Entry::File("foo", b"x")],
        "both a file and a directory",
    );
    assert_rejected(&[Entry::File("Foo", b"x"), Entry::Dir("foo/sub")], "only by case");
    assert_rejected(&[Entry::Dir("Foo/sub"), Entry::File("foo", b"x")], "only by case");
    assert_rejected(
        &[Entry::File("foo", b"x"), Entry::File("foo/sub/a.js", b"a")],
        "both a file and a directory",
    );
    assert_rejected(
        &[Entry::File("Foo", b"x"), Entry::File("foo/sub/a.js", b"a")],
        "only by case",
    );
}

#[test]
fn allows_repeated_identical_case_directories() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let archive = dir.path().join("ok.tar");
    let dest = dir.path().join("dest");
    std::fs::create_dir(&dest).expect("create dest");
    let manifest = manifest_bytes(&[("assets/a.js", b"a"), ("assets/b.js", b"b")]);
    write_tar(
        &archive,
        &[
            Entry::File("manifest.json", &manifest),
            Entry::Dir("assets/"),
            Entry::Dir("assets/"),
            Entry::File("assets/a.js", b"a"),
            Entry::File("assets/b.js", b"b"),
            Entry::Dir("assets"),
        ],
    );
    let extracted = match extract(&archive, &dest, "app", &limits()) {
        Ok(ok) => ok,
        Err(ExtractError::Rejected(reason)) => panic!("unexpected rejection: {reason}"),
        Err(ExtractError::Write(e)) => panic!("unexpected write error: {e}"),
    };
    assert_eq!(extracted.files.len(), 2);
}

#[test]
fn rejects_unicode_case_collisions() {
    assert_rejected(&[Entry::Dir("Σ"), Entry::Dir("ς")], "only by case");
    assert_rejected(&[Entry::Dir("aΣ"), Entry::Dir("aς")], "only by case");
    assert_rejected(
        &[Entry::File("ß/index.html", b"a"), Entry::Dir("SS")],
        "only by case",
    );
    assert_rejected(&[Entry::File("ẞ/a.js", b"a"), Entry::Dir("ss")], "only by case");
    assert_rejected(
        &[Entry::File("\u{212a}.txt", b"a"), Entry::File("k.txt", b"b")],
        "only by case",
    );
    assert_rejected(
        &[Entry::File("straße.txt", b"a"), Entry::File("STRASSE.txt", b"b")],
        "only by case",
    );
}

#[test]
fn allows_unicode_distinct_dotless_i_and_ascii_i() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let archive = dir.path().join("distinct.tar");
    let dest = dir.path().join("dest");
    std::fs::create_dir(&dest).expect("create dest");
    let manifest = manifest_bytes(&[("ı.txt", b"dotless"), ("i.txt", b"ascii")]);
    write_tar(
        &archive,
        &[
            Entry::File("manifest.json", &manifest),
            Entry::File("ı.txt", b"dotless"),
            Entry::File("i.txt", b"ascii"),
        ],
    );
    let extracted = match extract(&archive, &dest, "app", &limits()) {
        Ok(ok) => ok,
        Err(ExtractError::Rejected(reason)) => panic!("unexpected rejection: {reason}"),
        Err(ExtractError::Write(e)) => panic!("unexpected write error: {e}"),
    };
    assert_eq!(extracted.files.len(), 2);
}

use std::{collections::BTreeMap, io::Write, os::unix::fs::PermissionsExt};

use sha2::{Digest, Sha256};

use super::{ExtractError, Limits, extract, normalize};
use crate::manifest::{FileEntry, Manifest};

const PAST_READAHEAD: usize = 24 * 1024;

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
        max_compressed: 64 * 1024,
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
    let file = std::fs::File::open(&archive).expect("open test tar");
    match extract(file, &dest, "app", &limits()) {
        Err(ExtractError::Rejected { reason, .. }) => {
            assert!(
                reason.contains(needle),
                "expected rejection containing {needle:?}, got {reason:?}"
            );
        }
        Err(ExtractError::Write(e)) => panic!("expected rejection, got write error: {e}"),
        Err(ExtractError::Read(e)) => panic!("expected rejection, got read error: {e}"),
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
    let file = std::fs::File::open(&archive).expect("open test tar");
    let got = extract(file, &dest, "app", &limits());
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
    let file = std::fs::File::open(&archive).expect("open test tar");
    let (extracted, _) = match extract(file, &dest, "app", &limits()) {
        Ok(ok) => ok,
        Err(ExtractError::Rejected { reason, .. }) => panic!("unexpected rejection: {reason}"),
        Err(ExtractError::Write(e)) => panic!("unexpected write error: {e}"),
        Err(ExtractError::Read(e)) => panic!("unexpected read error: {e}"),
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
    let file = std::fs::File::open(&archive).expect("open test tar");
    let (extracted, _) = match extract(file, &dest, "app", &limits()) {
        Ok(ok) => ok,
        Err(ExtractError::Rejected { reason, .. }) => panic!("unexpected rejection: {reason}"),
        Err(ExtractError::Write(e)) => panic!("unexpected write error: {e}"),
        Err(ExtractError::Read(e)) => panic!("unexpected read error: {e}"),
    };
    assert_eq!(extracted.files.len(), 2);
}

#[test]
fn extract_hashes_full_tar_and_gzip_including_trailing_bytes() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let manifest_r1 = manifest_bytes(&[("index.html", b"hello")]);

    let tar_path = dir.path().join("r1.tar");
    write_tar(
        &tar_path,
        &[
            Entry::File("manifest.json", &manifest_r1),
            Entry::File("index.html", b"hello"),
        ],
    );
    let mut tar_bytes = std::fs::read(&tar_path).expect("read tar");
    tar_bytes.extend_from_slice(&[0xAB; PAST_READAHEAD]);
    std::fs::write(&tar_path, &tar_bytes).expect("rewrite tar with trailing padding");
    let want_tar_digest = hex::encode(Sha256::digest(&tar_bytes));

    let opened_tar = std::fs::File::open(&tar_path).expect("open r1 tar");
    // Overwrite the path after opening so we prove extract+hash stay pinned to the opened inode.
    let manifest_r2 = serde_json::to_vec(&Manifest {
        schema: 1,
        app: "app".into(),
        release: "r2".into(),
        base: "/_r/r2/".into(),
        entry: "index.html".into(),
        files: BTreeMap::from([(
            "index.html".into(),
            FileEntry {
                sha256: hex::encode(Sha256::digest(b"replacement")),
                size: 11,
            },
        )]),
        routing: Default::default(),
        stable_paths: Vec::new(),
        cache: Vec::new(),
        cross_origin_resource: Vec::new(),
    })
    .expect("serialize r2 manifest");
    let swap_path = dir.path().join("r2.tar");
    write_tar(
        &swap_path,
        &[
            Entry::File("manifest.json", &manifest_r2),
            Entry::File("index.html", b"replacement"),
        ],
    );
    std::fs::rename(&swap_path, &tar_path).expect("atomic rename replacement");

    let dest_tar = dir.path().join("dest_tar");
    std::fs::create_dir(&dest_tar).expect("create dest_tar");
    let (extracted, digest) = match extract(opened_tar, &dest_tar, "app", &limits()) {
        Ok(ok) => ok,
        Err(ExtractError::Rejected { reason, .. }) => panic!("unexpected rejection: {reason}"),
        Err(ExtractError::Write(e)) => panic!("unexpected write error: {e}"),
        Err(ExtractError::Read(e)) => panic!("unexpected read error: {e}"),
    };
    assert_eq!(extracted.manifest.release, "r1");
    assert_eq!(digest, want_tar_digest);

    let gz_path = dir.path().join("r1.tar.gz");
    let mut gz_encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz_encoder
        .write_all(&tar_bytes[..tar_bytes.len() - PAST_READAHEAD])
        .expect("compress tar");
    let mut gz_bytes = gz_encoder.finish().expect("finish gzip");
    gz_bytes.extend_from_slice(&[0xCD; PAST_READAHEAD]);
    std::fs::write(&gz_path, &gz_bytes).expect("write gzip");
    let want_gz_digest = hex::encode(Sha256::digest(&gz_bytes));

    let dest_gz = dir.path().join("dest_gz");
    std::fs::create_dir(&dest_gz).expect("create dest_gz");
    let opened_gz = std::fs::File::open(&gz_path).expect("open gzip");
    let (extracted_gz, digest_gz) = match extract(opened_gz, &dest_gz, "app", &limits()) {
        Ok(ok) => ok,
        Err(ExtractError::Rejected { reason, .. }) => panic!("unexpected rejection: {reason}"),
        Err(ExtractError::Write(e)) => panic!("unexpected write error: {e}"),
        Err(ExtractError::Read(e)) => panic!("unexpected read error: {e}"),
    };
    assert_eq!(extracted_gz.manifest.release, "r1");
    assert_eq!(digest_gz, want_gz_digest);
}

#[test]
fn extract_rejects_archive_exceeding_compressed_limit_including_trailing_growth() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let manifest = manifest_bytes(&[("index.html", b"hi")]);
    let tar_path = dir.path().join("grow.tar");
    write_tar(
        &tar_path,
        &[
            Entry::File("manifest.json", &manifest),
            Entry::File("index.html", b"hi"),
        ],
    );
    let base_len = std::fs::metadata(&tar_path).expect("tar meta").len();
    let mut raw = std::fs::read(&tar_path).expect("read base tar");
    raw.extend_from_slice(&vec![0xEF; PAST_READAHEAD]);
    std::fs::write(&tar_path, &raw).expect("write padded tar");

    let mut lim = limits();
    lim.max_compressed = base_len + 16 * 1024;
    let dest = dir.path().join("dest");
    std::fs::create_dir(&dest).expect("create dest");
    let opened = std::fs::File::open(&tar_path).expect("open oversized tar");
    match extract(opened, &dest, "app", &lim) {
        Err(ExtractError::Rejected { reason, digest }) => {
            assert!(
                reason.contains("compressed size limit"),
                "unexpected reason: {reason:?}"
            );
            assert_eq!(digest, None);
        }
        Err(ExtractError::Write(e)) => panic!("unexpected write error: {e}"),
        Err(ExtractError::Read(e)) => panic!("unexpected read error: {e}"),
        Ok(_) => panic!("expected compressed size rejection"),
    }
}

#[test]
fn extract_rejects_empty_file_and_records_full_digest_on_rejected_archive() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let empty_path = dir.path().join("empty.tar");
    std::fs::write(&empty_path, b"").expect("write empty");
    let dest_empty = dir.path().join("dest_empty");
    std::fs::create_dir(&dest_empty).expect("create dest_empty");
    match extract(
        std::fs::File::open(&empty_path).expect("open empty"),
        &dest_empty,
        "app",
        &limits(),
    ) {
        Err(ExtractError::Rejected { reason, digest }) => {
            assert_eq!(reason, "the upload is empty");
            assert_eq!(digest, None);
        }
        Err(ExtractError::Write(e)) => panic!("unexpected write error: {e}"),
        Err(ExtractError::Read(e)) => panic!("unexpected read error: {e}"),
        Ok(_) => panic!("expected empty rejection"),
    }

    let bad_path = dir.path().join("bad.tar");
    write_tar(&bad_path, &[Entry::File("index.html", b"no manifest")]);
    let mut bad_bytes = std::fs::read(&bad_path).expect("read bad tar");
    bad_bytes.extend_from_slice(&[0x55; PAST_READAHEAD]);
    std::fs::write(&bad_path, &bad_bytes).expect("rewrite bad tar");
    let want_digest = hex::encode(Sha256::digest(&bad_bytes));

    let dest_bad = dir.path().join("dest_bad");
    std::fs::create_dir(&dest_bad).expect("create dest_bad");
    match extract(
        std::fs::File::open(&bad_path).expect("open bad"),
        &dest_bad,
        "app",
        &limits(),
    ) {
        Err(ExtractError::Rejected { reason, digest }) => {
            assert!(reason.contains("manifest.json"), "{reason}");
            assert_eq!(digest.as_deref(), Some(want_digest.as_str()));
        }
        Err(ExtractError::Write(e)) => panic!("unexpected write error: {e}"),
        Err(ExtractError::Read(e)) => panic!("unexpected read error: {e}"),
        Ok(_) => panic!("expected manifest rejection"),
    }
}

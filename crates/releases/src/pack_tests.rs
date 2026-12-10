use crate::hash::digest_file;

use super::*;

fn walk_manifest(dir: &Path) -> (DirRoot, Manifest, Vec<u8>) {
    let root_fd = open_dir_root(dir).expect("open root");
    let mut files = BTreeMap::new();
    walk(&root_fd, "", &mut files).expect("walk");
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
    (root_fd, manifest, manifest_bytes)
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

#[cfg(unix)]
#[test]
fn walk_rejects_symlink_to_empty_dir() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let build = tmp.path().join("build");
    write_fixture_build(&build);
    let empty_target = tmp.path().join("empty-target");
    fs::create_dir_all(&empty_target).expect("mkdir empty target");
    std::os::unix::fs::symlink(&empty_target, build.join("assets")).expect("symlink dir");
    let spec = tmp.path().join("spec.json");
    fs::write(&spec, "{}").expect("write spec");
    let out = tmp.path().join("dir-symlink-walk.tar.gz");

    let err = pack(&build, "demo", "v1", &spec, &out).expect_err("reject dir symlink");
    assert!(err.contains("symlink"), "{err}");
    assert!(!out.exists());
}

#[cfg(unix)]
#[test]
fn write_archive_uses_retained_root_fd_after_root_rename() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let build = tmp.path().join("build");
    write_fixture_build(&build);
    let (root_fd, manifest, manifest_bytes) = walk_manifest(&build);

    let moved = tmp.path().join("build-moved");
    fs::rename(&build, &moved).expect("rename build root");
    let decoy = tmp.path().join("decoy-empty");
    fs::create_dir_all(&decoy).expect("mkdir decoy");
    std::os::unix::fs::symlink(&decoy, &build).expect("replace root path with symlink");

    let out = tmp.path().join("retained-root.tar.gz");
    let digest = write_archive(&root_fd, &manifest, &manifest_bytes, &out).expect("pack via retained fd");
    assert!(out.exists());
    assert_eq!(digest, digest_file(&out).expect("digest archive").sha256);
}

#[test]
fn write_archive_preserves_existing_out_and_cleans_temp_on_failure() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let build = tmp.path().join("build");
    write_fixture_build(&build);
    let (root_fd, manifest, manifest_bytes) = walk_manifest(&build);

    let out = tmp.path().join("existing.tar.gz");
    fs::write(&out, b"existing-good-archive").expect("write existing archive");
    fs::write(build.join("index.html"), b"<html>world</html>").expect("mutate index.html");

    let dir_entries = |p: &Path| -> std::collections::BTreeSet<std::ffi::OsString> {
        fs::read_dir(p)
            .expect("read tmpdir")
            .map(|e| e.expect("dir entry").file_name())
            .collect()
    };
    let before = dir_entries(tmp.path());

    let err = write_archive(&root_fd, &manifest, &manifest_bytes, &out).expect_err("reject modified bytes");
    assert!(err.contains("digest changed"), "{err}");
    assert_eq!(
        fs::read(&out).expect("read preserved archive"),
        b"existing-good-archive"
    );
    let after = dir_entries(tmp.path());
    assert_eq!(after, before, "leftover or missing entries after failed pack");
}

#[test]
fn write_archive_rejects_same_length_overwrite_and_removes_out() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let build = tmp.path().join("build");
    write_fixture_build(&build);
    let (root_fd, manifest, manifest_bytes) = walk_manifest(&build);

    fs::write(build.join("index.html"), b"<html>world</html>").expect("overwrite same len");
    let out = tmp.path().join("overwrite.tar.gz");
    let err = write_archive(&root_fd, &manifest, &manifest_bytes, &out).expect_err("reject modified bytes");
    assert!(err.contains("digest changed"), "{err}");
    assert!(!out.exists());
}

#[test]
fn write_archive_rejects_truncation_and_removes_out() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let build = tmp.path().join("build");
    write_fixture_build(&build);
    let (root_fd, manifest, manifest_bytes) = walk_manifest(&build);

    fs::write(build.join("index.html"), b"<html>").expect("truncate");
    let out = tmp.path().join("truncated.tar.gz");
    let err = write_archive(&root_fd, &manifest, &manifest_bytes, &out).expect_err("reject truncated file");
    assert!(err.contains("truncated"), "{err}");
    assert!(!out.exists());
}

#[test]
fn write_archive_rejects_growth_and_removes_out() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let build = tmp.path().join("build");
    write_fixture_build(&build);
    let (root_fd, manifest, manifest_bytes) = walk_manifest(&build);

    fs::write(build.join("index.html"), b"<html>hello</html>!").expect("grow");
    let out = tmp.path().join("grew.tar.gz");
    let err = write_archive(&root_fd, &manifest, &manifest_bytes, &out).expect_err("reject grown file");
    assert!(err.contains("grew"), "{err}");
    assert!(!out.exists());
}

#[cfg(unix)]
#[test]
fn write_archive_rejects_swapped_file_symlink_and_removes_out() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let build = tmp.path().join("build");
    write_fixture_build(&build);
    let (root_fd, manifest, manifest_bytes) = walk_manifest(&build);

    let target = tmp.path().join("same-bytes.html");
    fs::write(&target, b"<html>hello</html>").expect("write target");
    let path = build.join("index.html");
    fs::remove_file(&path).expect("remove original");
    std::os::unix::fs::symlink(&target, &path).expect("swap symlink");

    let out = tmp.path().join("file-symlink.tar.gz");
    let err = write_archive(&root_fd, &manifest, &manifest_bytes, &out).expect_err("reject file symlink");
    assert!(err.contains("index.html"), "{err}");
    assert!(!out.exists());
}

#[cfg(unix)]
#[test]
fn write_archive_rejects_swapped_subdir_symlink_and_removes_out() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let build = tmp.path().join("build");
    write_fixture_build(&build);
    let (root_fd, manifest, manifest_bytes) = walk_manifest(&build);

    let target_dir = tmp.path().join("target-sub");
    fs::create_dir_all(&target_dir).expect("mkdir target sub");
    fs::write(target_dir.join("app.js"), b"console.log('hi');").expect("write target app.js");
    let sub = build.join("sub");
    fs::remove_dir_all(&sub).expect("remove sub");
    std::os::unix::fs::symlink(&target_dir, &sub).expect("swap sub symlink");

    let out = tmp.path().join("dir-symlink.tar.gz");
    let err = write_archive(&root_fd, &manifest, &manifest_bytes, &out).expect_err("reject subdir symlink");
    assert!(err.contains("sub/app.js"), "{err}");
    assert!(!out.exists());
}

#[cfg(unix)]
#[test]
fn pack_preserves_private_mode_on_replace_and_restricts_new_archive() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = tempfile::tempdir().expect("tempdir");
    let build = tmp.path().join("build");
    write_fixture_build(&build);
    let spec = tmp.path().join("spec.json");
    fs::write(&spec, "{}").expect("write spec");

    let fresh_out = tmp.path().join("fresh.tar.gz");
    pack(&build, "demo", "v1", &spec, &fresh_out).expect("fresh pack");
    let fresh_mode = fs::metadata(&fresh_out).expect("fresh meta").permissions().mode() & 0o777;
    assert_eq!(fresh_mode, 0o600);

    let private_out = tmp.path().join("private.tar.gz");
    fs::write(&private_out, b"old-private").expect("write private dest");
    fs::set_permissions(&private_out, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    let summary = pack(&build, "demo", "v1", &spec, &private_out).expect("replace private");
    let private_mode = fs::metadata(&private_out)
        .expect("private meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(private_mode, 0o600);
    assert_eq!(
        summary.archive_sha256,
        digest_file(&private_out).expect("digest private").sha256
    );

    let group_out = tmp.path().join("group.tar.gz");
    fs::write(&group_out, b"old-group").expect("write group dest");
    fs::set_permissions(&group_out, fs::Permissions::from_mode(0o640)).expect("chmod 0640");
    pack(&build, "demo", "v1", &spec, &group_out).expect("replace 0640");
    let group_mode = fs::metadata(&group_out).expect("group meta").permissions().mode() & 0o777;
    assert_eq!(group_mode, 0o640);
}

#[test]
fn pack_supports_255_byte_output_basename() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let build = tmp.path().join("build");
    write_fixture_build(&build);
    let spec = tmp.path().join("spec.json");
    fs::write(&spec, "{}").expect("write spec");

    let long_name = format!("{}.tar.gz", "a".repeat(248));
    assert_eq!(long_name.len(), 255);
    let out = tmp.path().join(&long_name);
    let summary = pack(&build, "demo", "v1", &spec, &out).expect("pack 255-byte name");
    assert!(out.exists());
    assert_eq!(
        summary.archive_sha256,
        digest_file(&out).expect("digest long name").sha256
    );
}

#[test]
fn pack_rejects_output_inside_build_tree_and_allows_adjacent_output() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let build = tmp.path().join("build");
    write_fixture_build(&build);
    let spec = tmp.path().join("spec.json");
    fs::write(&spec, "{}").expect("write spec");

    // Existing entry point must survive untouched without writing temp files.
    let existing_html = build.join("index.html");
    let err = pack(&build, "demo", "v1", &spec, &existing_html).expect_err("reject existing build file");
    assert!(err.contains("outside the build directory"), "{err}");
    assert_eq!(
        fs::read(&existing_html).expect("read index"),
        b"<html>hello</html>"
    );

    // New archive paths at the root, inside subdirectories, nonexistent subdirectories, or the dir itself fail before walking.
    let root_archive = build.join("release.tar.gz");
    for candidate in [
        root_archive.clone(),
        build.join("sub/release.tar.gz"),
        build.join("missing/nested/release.tar.gz"),
        build.clone(),
        build.join("."),
    ] {
        let err =
            pack(&build, "demo", "v1", &spec, &candidate).expect_err("reject destination inside build tree");
        assert!(
            err.contains("outside the build directory"),
            "{}: {err}",
            candidate.display()
        );
    }
    assert!(!root_archive.exists());
    assert!(!build.join("sub/release.tar.gz").exists());

    // Destination check runs before walking (so forbidden dotfiles do not mask the output error).
    fs::write(build.join(".env"), b"SECRET=1").expect("write dotfile");
    let err = pack(&build, "demo", "v1", &spec, &root_archive)
        .expect_err("reject build destination before walking");
    assert!(err.contains("outside the build directory"), "{err}");
    fs::remove_file(build.join(".env")).expect("remove dotfile");

    #[cfg(unix)]
    {
        let alias = tmp.path().join("build-alias");
        std::os::unix::fs::symlink(&build, &alias).expect("symlink build root");
        let via_alias = alias.join("release.tar.gz");
        let err = pack(&build, "demo", "v1", &spec, &via_alias).expect_err("reject aliased root out");
        assert!(err.contains("outside the build directory"), "{err}");
        assert!(!root_archive.exists());

        let sub_alias = tmp.path().join("sub-alias");
        std::os::unix::fs::symlink(build.join("sub"), &sub_alias).expect("symlink build sub");
        let err = pack(&build, "demo", "v1", &spec, &sub_alias.join("release.tar.gz"))
            .expect_err("reject aliased sub out");
        assert!(err.contains("outside the build directory"), "{err}");
        assert!(!build.join("sub/release.tar.gz").exists());

        let err =
            pack(&alias, "demo", "v1", &spec, &root_archive).expect_err("reject aliased dir vs real out");
        assert!(err.contains("outside the build directory"), "{err}");
        assert!(!root_archive.exists());
    }

    // Sibling path sharing the directory name prefix succeeds cleanly.
    let adjacent_dir = tmp.path().join("build-out");
    fs::create_dir_all(&adjacent_dir).expect("mkdir adjacent dir");
    let adjacent_out = adjacent_dir.join("release.tar.gz");
    let summary = pack(&build, "demo", "v1", &spec, &adjacent_out).expect("pack into adjacent dir");
    assert!(adjacent_out.exists());
    assert_eq!(
        summary.archive_sha256,
        digest_file(&adjacent_out).expect("digest adjacent").sha256
    );
}

#[cfg(unix)]
#[test]
fn write_archive_to_uses_validated_output_dir_fd_after_parent_symlink_retarget() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let build = tmp.path().join("build");
    write_fixture_build(&build);
    let out_dir = tmp.path().join("out-dir");
    fs::create_dir_all(&out_dir).expect("mkdir out_dir");
    let out_link = tmp.path().join("out-link");
    std::os::unix::fs::symlink(&out_dir, &out_link).expect("symlink out_link -> out_dir");

    let root_fd = open_dir_root(&build).expect("open root");
    let link_dest = out_link.join("index.html");
    let dest = open_output_dest(&root_fd, &build, &link_dest).expect("open validated out_dir fd");
    let mut files = BTreeMap::new();
    walk(&root_fd, "", &mut files).expect("walk");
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

    // Retarget out_link into build between validation and write_archive_to; the retained parent fd
    // still writes into out_dir and leaves build/index.html untouched.
    fs::remove_file(&out_link).expect("remove out_link");
    std::os::unix::fs::symlink(&build, &out_link).expect("retarget out_link -> build");
    let digest = write_archive_to(&root_fd, &manifest, &manifest_bytes, &dest)
        .expect("retained output dir fd ignores retargeted parent symlink");
    assert_eq!(
        fs::read(build.join("index.html")).expect("read index"),
        b"<html>hello</html>"
    );
    let actual_out = out_dir.join("index.html");
    assert!(actual_out.exists());
    assert_eq!(
        digest,
        digest_file(&actual_out).expect("digest written archive").sha256
    );

    // Moving the validated output directory itself inside the build tree before commit fails safely.
    let movable_dir = tmp.path().join("movable-out");
    fs::create_dir_all(&movable_dir).expect("mkdir movable_dir");
    let moved_dest =
        open_output_dest(&root_fd, &build, &movable_dir.join("index.html")).expect("open movable_dir fd");
    let relocated = build.join("moved-into-build");
    fs::rename(&movable_dir, &relocated).expect("move output dir inside build tree");
    let err = write_archive_to(&root_fd, &manifest, &manifest_bytes, &moved_dest)
        .expect_err("reject output dir moved inside build tree before commit");
    assert!(err.contains("outside the build directory"), "{err}");
    assert!(!relocated.join("index.html").exists());
    let temp_leftovers: Vec<_> = fs::read_dir(&relocated)
        .expect("read relocated dir")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert!(temp_leftovers.is_empty(), "temp file leaked: {temp_leftovers:?}");
}

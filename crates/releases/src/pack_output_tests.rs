use crate::hash::digest_file;

use super::{
    tests::{manifest_from_files, write_fixture_build},
    *,
};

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
        build.join("sub/.."),
        std::path::PathBuf::from(format!("{}/", build.display())),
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

    // Directory markers must not normalize onto an existing regular file.
    let outside_file = tmp.path().join("existing-outside.tar.gz");
    fs::write(&outside_file, b"keep-me").expect("write outside file");
    for marker in [
        outside_file.join("."),
        std::path::PathBuf::from(format!("{}/", outside_file.display())),
    ] {
        let err = pack(&build, "demo", "v1", &spec, &marker).expect_err("reject file dir marker");
        assert!(err.contains("must name a file"), "{}: {err}", marker.display());
        assert_eq!(fs::read(&outside_file).expect("read outside file"), b"keep-me");
    }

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
    use std::os::unix::fs::PermissionsExt as _;

    use rustix::fd::AsFd as _;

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
    let mut walked_dirs = BTreeSet::new();
    walk(&root_fd, "", &mut files, &mut walked_dirs).expect("walk");
    for expected_dir in [&build, &build.join("sub"), &build.join(".well-known")] {
        let expected_fd = open_dir_root(expected_dir).expect("open walked dir");
        let id = build_tree::dir_id(expected_fd.as_fd()).expect("stat walked dir");
        assert!(
            walked_dirs.contains(&id),
            "missing walked dir {}",
            expected_dir.display()
        );
    }
    let (manifest, manifest_bytes) = manifest_from_files(files);

    // Retarget out_link into build between validation and write_archive_to; the retained parent fd
    // still writes into out_dir and leaves build/index.html untouched.
    fs::remove_file(&out_link).expect("remove out_link");
    std::os::unix::fs::symlink(&build, &out_link).expect("retarget out_link -> build");
    let digest = write_archive_to(&root_fd, &walked_dirs, &manifest, &manifest_bytes, &dest)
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

    // Moving the validated output directory inside the build tree is rejected before creating a temp file.
    let movable_dir = tmp.path().join("movable-out");
    fs::create_dir_all(&movable_dir).expect("mkdir movable_dir");
    let moved_dest =
        open_output_dest(&root_fd, &build, &movable_dir.join("index.html")).expect("open movable_dir fd");
    let relocated = build.join("moved-into-build");
    fs::rename(&movable_dir, &relocated).expect("move output dir inside build tree");
    fs::set_permissions(&relocated, fs::Permissions::from_mode(0o500)).expect("chmod 0500 relocated");
    let err = write_archive_to(&root_fd, &walked_dirs, &manifest, &manifest_bytes, &moved_dest)
        .expect_err("reject output dir moved inside build tree before create_temp");
    fs::set_permissions(&relocated, fs::Permissions::from_mode(0o700)).expect("restore 0700 relocated");
    assert!(err.contains("outside the build directory"), "{err}");
    assert!(!relocated.join("index.html").exists());
    assert!(
        fs::read_dir(&relocated)
            .expect("read relocated dir")
            .next()
            .is_none(),
        "unexpected file created in relocated dir"
    );

    // Moving the output directory inside the build tree after temp creation fails at commit_temp.
    let movable2 = tmp.path().join("movable-commit");
    fs::create_dir_all(&movable2).expect("mkdir movable2");
    let movable2_dest =
        open_output_dest(&root_fd, &build, &movable2.join("index.html")).expect("open movable2 fd");
    let (guard, _tmp_file) = movable2_dest.create_temp().expect("create temp outside build");
    let relocated2 = build.join("moved-before-commit");
    fs::rename(&movable2, &relocated2).expect("move movable2 inside build tree");
    let err = movable2_dest
        .commit_temp(&root_fd, &walked_dirs, guard)
        .expect_err("reject output dir moved inside build tree before commit_temp");
    assert!(err.contains("outside the build directory"), "{err}");
    assert!(!relocated2.join("index.html").exists());
    assert!(
        fs::read_dir(&relocated2)
            .expect("read relocated2 dir")
            .next()
            .is_none(),
        "temp file leaked after commit_temp rejection"
    );

    // Simulated bind mount: a walked ancestor id blocks output outside root_fd's .. chain.
    let mounted_alias = tmp.path().join("bind-mounted-sub");
    let mounted_nested = mounted_alias.join("nested");
    fs::create_dir_all(&mounted_nested).expect("mkdir mounted_nested");
    let mount_dest =
        open_output_dest(&root_fd, &build, &mounted_nested.join("out.tar.gz")).expect("open mount_dest");
    let alias_fd = open_dir_root(&mounted_alias).expect("open mounted_alias");
    let mut simulated_walked = walked_dirs.clone();
    simulated_walked.insert(build_tree::dir_id(alias_fd.as_fd()).expect("stat mounted_alias"));
    fs::set_permissions(&mounted_nested, fs::Permissions::from_mode(0o500)).expect("chmod 0500 mounted");
    let err = write_archive_to(
        &root_fd,
        &simulated_walked,
        &manifest,
        &manifest_bytes,
        &mount_dest,
    )
    .expect_err("reject output under walked dir id");
    fs::set_permissions(&mounted_nested, fs::Permissions::from_mode(0o700)).expect("restore 0700 mounted");
    assert!(err.contains("outside the build directory"), "{err}");
}

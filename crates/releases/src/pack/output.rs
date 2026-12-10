//! Validated output directory handle and atomic archive replacement for release packing.

use std::path::Path;

fn output_parent(out: &Path) -> &Path {
    out.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn inside_build_err(out: &Path, dir: &Path) -> String {
    format!(
        "output path {} must be outside the build directory {}",
        out.display(),
        dir.display()
    )
}

fn ends_with_dir_marker(out: &Path) -> bool {
    let bytes = out.as_os_str().as_encoded_bytes();
    let is_sep = |b: u8| b == b'/' || (cfg!(windows) && b == b'\\');
    if bytes.last().copied().is_some_and(is_sep) {
        return true;
    }
    bytes == b"."
        || bytes == b".."
        || (bytes.len() >= 2 && is_sep(bytes[bytes.len() - 2]) && bytes[bytes.len() - 1] == b'.')
        || (bytes.len() >= 3 && is_sep(bytes[bytes.len() - 3]) && &bytes[bytes.len() - 2..] == b"..")
}

#[cfg(unix)]
mod imp {
    use std::{
        collections::BTreeSet,
        ffi::OsString,
        fs::{self, File},
        io,
        os::unix::fs::PermissionsExt as _,
        path::{Path, PathBuf},
    };

    use rustix::{
        fd::{AsFd as _, BorrowedFd, OwnedFd},
        fs::{AtFlags, CWD, FileType, Mode, OFlags, openat, renameat, statat, unlinkat},
        io::Errno,
    };

    use super::{ends_with_dir_marker, inside_build_err, output_parent};
    use crate::pack::build_tree::{DirRoot, dir_id};

    pub(in crate::pack) struct OutputDest {
        parent_fd: OwnedFd,
        file_name: OsString,
        display_path: PathBuf,
        build_display: PathBuf,
    }

    pub(in crate::pack) struct TempArchive<'a> {
        parent_fd: BorrowedFd<'a>,
        name: Option<OsString>,
    }

    impl Drop for TempArchive<'_> {
        fn drop(&mut self) {
            if let Some(name) = self.name.take() {
                let _ = unlinkat(self.parent_fd, &name, AtFlags::empty());
            }
        }
    }

    fn dir_inside(
        dir_fd: BorrowedFd<'_>,
        mut is_blocked: impl FnMut((u64, u64)) -> bool,
    ) -> io::Result<bool> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let mut owned: Option<OwnedFd> = None;
        let mut cur_id = dir_id(dir_fd)?;
        loop {
            if is_blocked(cur_id) {
                return Ok(true);
            }
            let cur = owned.as_ref().map_or(dir_fd, |fd| fd.as_fd());
            let parent = openat(cur, "..", flags, Mode::empty()).map_err(io::Error::from)?;
            let parent_id = dir_id(parent.as_fd())?;
            if parent_id == cur_id {
                return Ok(false);
            }
            cur_id = parent_id;
            owned = Some(parent);
        }
    }

    fn dir_inside_root(dir_fd: BorrowedFd<'_>, root_fd: BorrowedFd<'_>) -> io::Result<bool> {
        let root = dir_id(root_fd)?;
        dir_inside(dir_fd, |id| id == root)
    }

    fn reject_missing_parent_inside_root(
        root_fd: &DirRoot,
        dir: &Path,
        out: &Path,
        parent: &Path,
    ) -> Result<(), String> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        for ancestor in parent.ancestors().skip(1) {
            let candidate = if ancestor.as_os_str().is_empty() {
                Path::new(".")
            } else {
                ancestor
            };
            match openat(CWD, candidate, flags, Mode::empty()) {
                Ok(fd) => {
                    if dir_inside_root(fd.as_fd(), root_fd.as_fd())
                        .map_err(|e| format!("cannot inspect output path {}: {e}", out.display()))?
                    {
                        return Err(inside_build_err(out, dir));
                    }
                    break;
                }
                Err(Errno::NOENT) => continue,
                Err(e) => {
                    return Err(format!(
                        "cannot inspect output path {}: {}",
                        out.display(),
                        io::Error::from(e)
                    ));
                }
            }
        }
        Err(format!(
            "cannot open output directory {}: {}",
            parent.display(),
            io::Error::from(Errno::NOENT)
        ))
    }

    pub(in crate::pack) fn open_output_dest(
        root_fd: &DirRoot,
        dir: &Path,
        out: &Path,
    ) -> Result<OutputDest, String> {
        if out.as_os_str().is_empty() {
            return Err("output path must not be empty".into());
        }
        let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let file_name = if ends_with_dir_marker(out) {
            None
        } else {
            out.file_name().map(ToOwned::to_owned)
        };
        let Some(file_name) = file_name else {
            if let Ok(fd) = openat(CWD, out, dir_flags, Mode::empty())
                && dir_inside_root(fd.as_fd(), root_fd.as_fd()).unwrap_or(false)
            {
                return Err(inside_build_err(out, dir));
            }
            return Err(format!("output path {} must name a file", out.display()));
        };
        let parent = output_parent(out);
        let parent_fd = match openat(CWD, parent, dir_flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => {
                reject_missing_parent_inside_root(root_fd, dir, out, parent)?;
                unreachable!()
            }
            Err(e) => {
                return Err(format!(
                    "cannot inspect output path {}: {}",
                    out.display(),
                    io::Error::from(e)
                ));
            }
        };
        if dir_inside_root(parent_fd.as_fd(), root_fd.as_fd())
            .map_err(|e| format!("cannot inspect output path {}: {e}", out.display()))?
        {
            return Err(inside_build_err(out, dir));
        }

        match statat(parent_fd.as_fd(), &file_name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => {}
            Ok(st) => match FileType::from_raw_mode(st.st_mode) {
                FileType::Directory => {
                    let child_fd = openat(
                        parent_fd.as_fd(),
                        &file_name,
                        dir_flags | OFlags::NOFOLLOW,
                        Mode::empty(),
                    )
                    .map_err(|e| {
                        format!(
                            "cannot inspect output path {}: {}",
                            out.display(),
                            io::Error::from(e)
                        )
                    })?;
                    if dir_inside_root(child_fd.as_fd(), root_fd.as_fd())
                        .map_err(|e| format!("cannot inspect output path {}: {e}", out.display()))?
                    {
                        return Err(inside_build_err(out, dir));
                    }
                    return Err(format!("output path {} is a directory", out.display()));
                }
                FileType::Symlink => match statat(parent_fd.as_fd(), &file_name, AtFlags::empty()) {
                    Err(Errno::NOENT) => {}
                    Ok(target) if FileType::from_raw_mode(target.st_mode) == FileType::Directory => {
                        let target_fd = openat(parent_fd.as_fd(), &file_name, dir_flags, Mode::empty())
                            .map_err(|e| {
                                format!(
                                    "cannot inspect output path {}: {}",
                                    out.display(),
                                    io::Error::from(e)
                                )
                            })?;
                        if dir_inside_root(target_fd.as_fd(), root_fd.as_fd())
                            .map_err(|e| format!("cannot inspect output path {}: {e}", out.display()))?
                        {
                            return Err(inside_build_err(out, dir));
                        }
                        return Err(format!("output path {} is a directory", out.display()));
                    }
                    Ok(_) => {
                        if let Ok(resolved) = fs::canonicalize(out)
                            && let Some(resolved_parent) = resolved.parent()
                            && let Ok(rp_fd) = openat(CWD, resolved_parent, dir_flags, Mode::empty())
                            && dir_inside_root(rp_fd.as_fd(), root_fd.as_fd()).unwrap_or(false)
                        {
                            return Err(inside_build_err(out, dir));
                        }
                    }
                    Err(e) => {
                        return Err(format!(
                            "cannot inspect output path {}: {}",
                            out.display(),
                            io::Error::from(e)
                        ));
                    }
                },
                _ => {}
            },
            Err(e) => {
                return Err(format!(
                    "cannot inspect output path {}: {}",
                    out.display(),
                    io::Error::from(e)
                ));
            }
        }

        Ok(OutputDest {
            parent_fd,
            file_name,
            display_path: out.to_path_buf(),
            build_display: dir.to_path_buf(),
        })
    }

    impl OutputDest {
        pub(in crate::pack) fn display(&self) -> std::path::Display<'_> {
            self.display_path.display()
        }

        pub(in crate::pack) fn create_temp(&self) -> Result<(TempArchive<'_>, File), String> {
            let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
            let mode = Mode::RUSR | Mode::WUSR;
            for _ in 0..8 {
                let nonce = hex::encode(rand::random::<[u8; 8]>());
                let name = OsString::from(format!(".kurokeep-pack-{nonce}.tmp"));
                match openat(self.parent_fd.as_fd(), &name, flags, mode) {
                    Ok(fd) => {
                        return Ok((
                            TempArchive {
                                parent_fd: self.parent_fd.as_fd(),
                                name: Some(name),
                            },
                            File::from(fd),
                        ));
                    }
                    Err(Errno::EXIST) => continue,
                    Err(e) => {
                        return Err(format!(
                            "cannot create temporary archive beside {}: {}",
                            self.display_path.display(),
                            io::Error::from(e)
                        ));
                    }
                }
            }
            Err(format!(
                "cannot allocate temporary archive alongside {}",
                self.display_path.display()
            ))
        }

        pub(in crate::pack) fn apply_dest_permissions(&self, file: &File) -> io::Result<()> {
            match statat(self.parent_fd.as_fd(), &self.file_name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => {
                    #[allow(clippy::unnecessary_cast)]
                    let mode = (st.st_mode as u32) & 0o666;
                    file.set_permissions(fs::Permissions::from_mode(mode))
                }
                Ok(_) => Ok(()),
                Err(Errno::NOENT) => Ok(()),
                Err(e) => Err(io::Error::from(e)),
            }
        }

        pub(in crate::pack) fn ensure_outside_build(
            &self,
            root_fd: &DirRoot,
            walked_dirs: &BTreeSet<(u64, u64)>,
        ) -> Result<(), String> {
            let root_id = dir_id(root_fd.as_fd()).map_err(|e| {
                format!(
                    "cannot verify build directory {}: {e}",
                    self.build_display.display()
                )
            })?;
            let inside = dir_inside(self.parent_fd.as_fd(), |id| {
                id == root_id || walked_dirs.contains(&id)
            })
            .map_err(|e| {
                format!(
                    "cannot verify output directory {}: {e}",
                    self.display_path.display()
                )
            })?;
            if inside {
                return Err(inside_build_err(&self.display_path, &self.build_display));
            }
            Ok(())
        }

        pub(in crate::pack) fn commit_temp(
            &self,
            root_fd: &DirRoot,
            walked_dirs: &BTreeSet<(u64, u64)>,
            mut temp: TempArchive<'_>,
        ) -> Result<(), String> {
            // POSIX has no atomic ancestry-checked renameat; rechecking before temp creation
            // and before rename closes the walk and archive-write windows.
            self.ensure_outside_build(root_fd, walked_dirs)?;
            let Some(temp_name) = temp.name.as_ref() else {
                return Err(format!(
                    "cannot write {}: missing temporary archive",
                    self.display()
                ));
            };
            renameat(
                self.parent_fd.as_fd(),
                temp_name,
                self.parent_fd.as_fd(),
                &self.file_name,
            )
            .map_err(|e| format!("cannot write {}: {}", self.display(), io::Error::from(e)))?;
            temp.name = None;
            Ok(())
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use std::{
        collections::BTreeSet,
        fs::{self, File},
        io,
        path::{Path, PathBuf},
    };

    use super::{ends_with_dir_marker, inside_build_err, output_parent};
    use crate::pack::build_tree::DirRoot;

    pub(in crate::pack) struct OutputDest {
        out_path: PathBuf,
        build_display: PathBuf,
    }

    pub(in crate::pack) struct TempArchive<'a> {
        path: Option<PathBuf>,
        _marker: std::marker::PhantomData<&'a ()>,
    }

    impl Drop for TempArchive<'_> {
        fn drop(&mut self) {
            if let Some(path) = self.path.take() {
                let _ = fs::remove_file(path);
            }
        }
    }

    fn check_outside_canonical(canonical_dir: &Path, dir: &Path, out: &Path) -> Result<(), String> {
        let parent = output_parent(out);
        match fs::canonicalize(parent) {
            Ok(canonical_parent) => {
                if canonical_parent.starts_with(canonical_dir) {
                    return Err(inside_build_err(out, dir));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                for ancestor in parent.ancestors().skip(1) {
                    let candidate = if ancestor.as_os_str().is_empty() {
                        Path::new(".")
                    } else {
                        ancestor
                    };
                    match fs::canonicalize(candidate) {
                        Ok(canonical_ancestor) => {
                            if canonical_ancestor.starts_with(canonical_dir) {
                                return Err(inside_build_err(out, dir));
                            }
                            break;
                        }
                        Err(ae) if ae.kind() == io::ErrorKind::NotFound => continue,
                        Err(ae) => return Err(format!("cannot inspect output path {}: {ae}", out.display())),
                    }
                }
            }
            Err(e) => return Err(format!("cannot inspect output path {}: {e}", out.display())),
        }
        match fs::canonicalize(out) {
            Ok(canonical_out) => {
                if canonical_out.starts_with(canonical_dir) {
                    return Err(inside_build_err(out, dir));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot inspect output path {}: {e}", out.display())),
        }
        Ok(())
    }

    pub(in crate::pack) fn open_output_dest(
        root_fd: &DirRoot,
        dir: &Path,
        out: &Path,
    ) -> Result<OutputDest, String> {
        if out.as_os_str().is_empty() {
            return Err("output path must not be empty".into());
        }
        let canonical_dir =
            fs::canonicalize(root_fd).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
        check_outside_canonical(&canonical_dir, dir, out)?;
        if ends_with_dir_marker(out) || out.file_name().is_none() {
            return Err(format!("output path {} must name a file", out.display()));
        }
        Ok(OutputDest {
            out_path: out.to_path_buf(),
            build_display: dir.to_path_buf(),
        })
    }

    impl OutputDest {
        pub(in crate::pack) fn display(&self) -> std::path::Display<'_> {
            self.out_path.display()
        }

        pub(in crate::pack) fn create_temp(&self) -> Result<(TempArchive<'_>, File), String> {
            let parent = output_parent(&self.out_path);
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            for _ in 0..8 {
                let nonce = hex::encode(rand::random::<[u8; 8]>());
                let candidate = parent.join(format!(".kurokeep-pack-{nonce}.tmp"));
                match opts.open(&candidate) {
                    Ok(file) => {
                        return Ok((
                            TempArchive {
                                path: Some(candidate),
                                _marker: std::marker::PhantomData,
                            },
                            file,
                        ));
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => {
                        return Err(format!(
                            "cannot create temporary archive {}: {e}",
                            candidate.display()
                        ));
                    }
                }
            }
            Err(format!(
                "cannot allocate temporary archive alongside {}",
                self.out_path.display()
            ))
        }

        pub(in crate::pack) fn apply_dest_permissions(&self, _file: &File) -> io::Result<()> {
            Ok(())
        }

        pub(in crate::pack) fn ensure_outside_build(
            &self,
            root_fd: &DirRoot,
            _walked_dirs: &BTreeSet<(u64, u64)>,
        ) -> Result<(), String> {
            let canonical_dir = fs::canonicalize(root_fd)
                .map_err(|e| format!("cannot verify {}: {e}", self.build_display.display()))?;
            check_outside_canonical(&canonical_dir, &self.build_display, &self.out_path)
        }

        pub(in crate::pack) fn commit_temp(
            &self,
            root_fd: &DirRoot,
            walked_dirs: &BTreeSet<(u64, u64)>,
            mut temp: TempArchive<'_>,
        ) -> Result<(), String> {
            self.ensure_outside_build(root_fd, walked_dirs)?;
            let Some(tmp_path) = temp.path.as_ref() else {
                return Err(format!(
                    "cannot write {}: missing temporary archive",
                    self.display()
                ));
            };
            fs::rename(tmp_path, &self.out_path)
                .map_err(|e| format!("cannot write {}: {e}", self.display()))?;
            temp.path = None;
            Ok(())
        }
    }
}

pub(super) use imp::{OutputDest, open_output_dest};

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
        fs::rename(tmp_path, &self.out_path).map_err(|e| format!("cannot write {}: {e}", self.display()))?;
        temp.path = None;
        Ok(())
    }
}

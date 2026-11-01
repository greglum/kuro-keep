//! Generic release packer: walk a built frontend directory, write `manifest.json` with digests,
//! and produce a deterministic `.tar.gz` (sorted paths, zero timestamps and owners, fixed modes).
//! Symlinks are refused, and so are dotfiles other than `.well-known/`, so a stray `.env` or
//! `.git` never ships.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufWriter, Read, Write},
    path::Path,
};

use serde::Deserialize;

use crate::{
    hash::digest_file,
    manifest::{CacheRule, FileEntry, MANIFEST_FILE, MAX_MANIFEST_BYTES, Manifest, Routing},
};

const MAX_PATH_LEN: usize = 512;

/// Routing and serving hints the app's build adapter emits; files come from the directory.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PackSpec {
    #[serde(default = "default_entry")]
    entry: String,
    #[serde(default)]
    routing: Routing,
    #[serde(default)]
    stable_paths: Vec<String>,
    #[serde(default)]
    cache: Vec<CacheRule>,
    #[serde(default)]
    cross_origin_resource: Vec<String>,
}

fn default_entry() -> String {
    "index.html".into()
}

#[derive(Debug)]
pub struct PackSummary {
    pub files: usize,
    pub unpacked_bytes: u64,
    pub archive_sha256: String,
}

fn allowed_name(name: &str) -> bool {
    !name.starts_with('.') || name == ".well-known"
}

fn walk(root: &Path, rel: &str, out: &mut BTreeMap<String, FileEntry>) -> Result<(), String> {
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
        let key = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if !allowed_name(&name) {
            return Err(format!("refusing dotfile {key:?}; only .well-known/ may ship"));
        }
        let ft = e.file_type().map_err(|e| e.to_string())?;
        if ft.is_symlink() {
            return Err(format!("refusing symlink {key:?}"));
        } else if ft.is_dir() {
            walk(root, &key, out)?;
        } else if ft.is_file() {
            if key == MANIFEST_FILE {
                return Err("the build already contains manifest.json at its root".into());
            }
            out.insert(
                key.clone(),
                digest_file(&root.join(&key)).map_err(|e| format!("{key}: {e}"))?,
            );
        } else {
            return Err(format!("refusing special file {key:?}"));
        }
    }
    Ok(())
}

fn header(size: u64) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Regular);
    h.set_size(size);
    h.set_mode(0o644);
    h.set_mtime(0);
    h.set_uid(0);
    h.set_gid(0);
    h
}

/// Pack `dir` as release `release` of `app`, with routing from the JSON spec at `spec_path`,
/// into the archive `out`. The manifest is validated with the same rules the server applies.
pub fn pack(
    dir: &Path,
    app: &str,
    release: &str,
    spec_path: &Path,
    out: &Path,
) -> Result<PackSummary, String> {
    let spec: PackSpec = serde_json::from_slice(
        &fs::read(spec_path).map_err(|e| format!("cannot read {}: {e}", spec_path.display()))?,
    )
    .map_err(|e| format!("invalid pack spec: {e}"))?;
    let mut files = BTreeMap::new();
    walk(dir, "", &mut files)?;
    let manifest = Manifest {
        schema: 1,
        app: app.to_owned(),
        release: release.to_owned(),
        base: format!("/_r/{release}/"),
        entry: spec.entry,
        files,
        routing: spec.routing,
        stable_paths: spec.stable_paths,
        cache: spec.cache,
        cross_origin_resource: spec.cross_origin_resource,
    };
    manifest.validate(app, MAX_PATH_LEN)?;
    // The archive holds the manifest as well; the server counts every entry.
    let max_files = kernel::config::Limits::default().upload_max_files;
    if manifest.files.len() + 1 > max_files {
        return Err(format!(
            "{} files is more than the default upload limit of {} entries, manifest included",
            manifest.files.len(),
            max_files
        ));
    }
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    if manifest_bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(format!(
            "manifest.json would be {} bytes, more than the {} MiB the server accepts",
            manifest_bytes.len(),
            MAX_MANIFEST_BYTES >> 20
        ));
    }
    let io = |e: io::Error| format!("cannot write {}: {e}", out.display());
    let file = File::create(out).map_err(io)?;
    let gz = flate2::GzBuilder::new()
        .mtime(0)
        .write(BufWriter::new(file), flate2::Compression::default());
    let mut tar = tar::Builder::new(gz);
    tar.append_data(
        &mut header(manifest_bytes.len() as u64),
        MANIFEST_FILE,
        manifest_bytes.as_slice(),
    )
    .map_err(io)?;
    for (key, entry) in &manifest.files {
        let f = File::open(dir.join(key)).map_err(io)?;
        tar.append_data(&mut header(entry.size), key, f.take(entry.size))
            .map_err(io)?;
    }
    let gz = tar.into_inner().map_err(io)?;
    gz.finish().map_err(io)?.flush().map_err(io)?;
    Ok(PackSummary {
        files: manifest.files.len(),
        unpacked_bytes: manifest.files.values().map(|f| f.size).sum(),
        archive_sha256: digest_file(out).map_err(io)?.sha256,
    })
}

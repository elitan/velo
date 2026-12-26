//! A backup as two files in one folder: `data.pack`, the checkpoint's pages in order, and
//! `manifest.json`, which describes and checksums it.
//!
//! Older backups hold one file per 4 KB page instead, in the object-store layout of
//! [`crate::tiering`]. They are still read, but no longer written.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use kvist_store::{KvistStore, PAGE_SIZE, StoreConfig};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::manager::sync_dir;
use crate::tiering::{TierError, TierResult};

const DATA_FILE: &str = "data.pack";
const MANIFEST_FILE: &str = "manifest.json";
const FORMAT: &str = "kvist-pack-1";
const CHUNK_PAGES: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PackManifest {
    format: String,
    backup_id: String,
    page_size: u64,
    generation: u64,
    total_pages: u64,
    /// SHA-256 over the text `data.pack`, a zero byte and the pack.
    sha256: String,
}

#[derive(Debug, Clone)]
pub struct PackReport {
    pub total_pages: u64,
    /// The same as [`crate::sha256_path`] of the folder, computed while writing it.
    pub sha256: String,
}

/// True if `dir` holds a backup in this format.
pub fn is_pack(dir: &Path) -> bool {
    dir.join(MANIFEST_FILE).is_file()
}

/// Write the current checkpoint of `store` into the new folder `dir`, and make it durable.
///
/// `check` gets the size in bytes first, and then 0 before every chunk. An error from it stops the
/// backup. The caller removes the folder if this fails.
pub fn write_pack(
    store: &KvistStore,
    backup_id: &str,
    dir: &Path,
    check: &dyn Fn(u64) -> std::io::Result<()>,
) -> TierResult<PackReport> {
    let checkpoint = store.read_checkpoint()?;
    let total_pages = checkpoint.total_pages();
    check(total_pages * PAGE_SIZE as u64)?;
    std::fs::create_dir_all(dir)?;

    // `sha256_path` hashes the name, a zero byte and the contents of every file, sorted by name.
    let mut hasher = Sha256::new();
    hasher.update(DATA_FILE.as_bytes());
    hasher.update([0]);
    let mut file = create_private(&dir.join(DATA_FILE))?;
    let mut buf = vec![0u8; CHUNK_PAGES * PAGE_SIZE];
    let mut page = 0;
    while page < total_pages {
        check(0)?;
        let pages = (total_pages - page).min(CHUNK_PAGES as u64);
        let chunk = &mut buf[..pages as usize * PAGE_SIZE];
        checkpoint.read_pages_checked(page, chunk)?;
        hasher.update(&*chunk);
        file.write_all(chunk)?;
        page += pages;
    }
    file.sync_all()?;

    let manifest = PackManifest {
        format: FORMAT.to_string(),
        backup_id: backup_id.to_string(),
        page_size: PAGE_SIZE as u64,
        generation: checkpoint.generation(),
        total_pages,
        sha256: hex(hasher.clone()),
    };
    let json =
        serde_json::to_vec_pretty(&manifest).map_err(|e| TierError::Manifest(e.to_string()))?;
    let mut file = create_private(&dir.join(MANIFEST_FILE))?;
    file.write_all(&json)?;
    file.sync_all()?;
    sync_dir(dir)?;

    hasher.update(MANIFEST_FILE.as_bytes());
    hasher.update([0]);
    hasher.update(&json);
    Ok(PackReport {
        total_pages,
        sha256: hex(hasher),
    })
}

/// Copy a pack into a new database folder and open it. Nothing is opened unless the whole pack has
/// the size and checksum that its manifest promises.
///
/// Fails if `target_dir` already has a database. `check` gets the size in bytes before anything is
/// written, and then 0 before every chunk. An error from it stops the restore.
pub fn restore_pack(
    dir: &Path,
    backup_id: &str,
    target_dir: &Path,
    check: &dyn Fn(u64) -> std::io::Result<()>,
) -> TierResult<KvistStore> {
    let bad = |reason: String| TierError::Manifest(format!("damaged backup: {reason}"));
    let manifest: PackManifest = serde_json::from_slice(&std::fs::read(dir.join(MANIFEST_FILE))?)
        .map_err(|e| bad(e.to_string()))?;
    if manifest.format != FORMAT || manifest.page_size != PAGE_SIZE as u64 {
        return Err(TierError::Manifest(format!(
            "backup format {:?} with {} byte pages is not supported by this version",
            manifest.format, manifest.page_size
        )));
    }
    if manifest.backup_id != backup_id {
        return Err(bad(format!("it belongs to backup {}", manifest.backup_id)));
    }
    let mut src = File::open(dir.join(DATA_FILE))?;
    let (size, expected) = (
        src.metadata()?.len(),
        manifest.total_pages.checked_mul(PAGE_SIZE as u64),
    );
    if Some(size) != expected {
        return Err(bad(format!(
            "{DATA_FILE} has {size} bytes instead of {} pages",
            manifest.total_pages
        )));
    }

    std::fs::create_dir_all(target_dir)?;
    for name in ["kvist.data", "kvist.wal"] {
        let path = target_dir.join(name);
        if path.try_exists()? {
            let taken = format!("{} already exists", path.display());
            return Err(std::io::Error::new(ErrorKind::AlreadyExists, taken).into());
        }
    }
    check(size)?;
    let mut hasher = Sha256::new();
    hasher.update(DATA_FILE.as_bytes());
    hasher.update([0]);
    let mut dst = create_private(&target_dir.join("kvist.data"))?;
    let mut buf = vec![0u8; CHUNK_PAGES * PAGE_SIZE];
    loop {
        let n = match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        check(0)?;
        hasher.update(&buf[..n]);
        dst.write_all(&buf[..n])?;
    }
    if hex(hasher) != manifest.sha256 {
        return Err(bad(format!("{DATA_FILE} does not match its checksum")));
    }
    dst.sync_all()?;
    Ok(KvistStore::open(target_dir, StoreConfig::default())?)
}

/// Create or replace a file that other users can't read: a backup holds every branch.
fn create_private(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(path)
}

fn hex(hasher: Sha256) -> String {
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

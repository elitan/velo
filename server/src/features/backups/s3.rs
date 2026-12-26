//! Off-site S3 / Cloudflare R2 / MinIO backup and WAL archive replication
//! built on `northstack::Storage`'s AWS Signature V4 client.

use std::path::Path;

use anyhow::{Context, bail};
use northstack::{S3Config, Storage};
use uuid::Uuid;

use crate::db::BackupPolicy;

fn env_first(keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Returns true when S3 access key & secret key are configured in environment variables.
pub fn s3_credentials_configured() -> bool {
    env_first(&[
        "KVIST_S3_ACCESS_KEY_ID",
        "S3_ACCESS_KEY_ID",
        "AWS_ACCESS_KEY_ID",
    ])
    .is_some()
        && env_first(&[
            "KVIST_S3_SECRET_ACCESS_KEY",
            "S3_SECRET_ACCESS_KEY",
            "AWS_SECRET_ACCESS_KEY",
        ])
        .is_some()
}

/// Build an S3 `northstack::Storage` handle from a project's `BackupPolicy` + env credentials.
/// Returns `Ok(None)` when `policy.s3_enabled` is false.
pub fn resolve_s3_storage(policy: &BackupPolicy) -> Result<Option<Storage>, String> {
    if !policy.s3_enabled {
        return Ok(None);
    }

    let bucket = policy
        .s3_bucket
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "S3 backup target is enabled, but s3Bucket is not configured".to_string())?;

    let region = if policy.s3_region.trim().is_empty() {
        "auto".to_string()
    } else {
        policy.s3_region.trim().to_string()
    };

    let endpoint = match policy
        .s3_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(ep) => ep.to_string(),
        None if region != "auto" => format!("https://s3.{region}.amazonaws.com"),
        None => {
            return Err(
                "S3 backup target requires s3Endpoint (e.g. https://<account>.r2.cloudflarestorage.com) or an AWS region".into(),
            );
        }
    };

    let access_key_id = env_first(&[
        "KVIST_S3_ACCESS_KEY_ID",
        "S3_ACCESS_KEY_ID",
        "AWS_ACCESS_KEY_ID",
    ])
    .ok_or_else(|| {
        "Missing S3 access key: set KVIST_S3_ACCESS_KEY_ID (or S3_ACCESS_KEY_ID / AWS_ACCESS_KEY_ID)"
            .to_string()
    })?;

    let secret_access_key = env_first(&[
        "KVIST_S3_SECRET_ACCESS_KEY",
        "S3_SECRET_ACCESS_KEY",
        "AWS_SECRET_ACCESS_KEY",
    ])
    .ok_or_else(|| {
        "Missing S3 secret key: set KVIST_S3_SECRET_ACCESS_KEY (or S3_SECRET_ACCESS_KEY / AWS_SECRET_ACCESS_KEY)"
            .to_string()
    })?;

    let prefix = policy.s3_prefix.trim().trim_matches('/').to_string();

    Ok(Some(Storage::s3(S3Config {
        endpoint,
        bucket: bucket.to_string(),
        region,
        access_key_id,
        secret_access_key,
        prefix,
    })))
}

pub fn backup_s3_key(project_id: Uuid, backup_id: Uuid) -> String {
    format!("{project_id}/archives/{backup_id}.kvistbk")
}

pub fn wal_s3_key(project_id: Uuid, segment_name: &str) -> String {
    format!("{project_id}/wal/{segment_name}")
}

const VAULT_BUNDLE_MAGIC: &[u8; 8] = b"KVISTBK1";

fn collect_vault_files(
    root: &Path,
    cur: &Path,
    out: &mut Vec<(String, std::path::PathBuf)>,
) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(cur)? {
        let entry = entry?;
        let path = entry.path();
        let meta = entry.metadata()?;
        if meta.is_dir() {
            collect_vault_files(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .with_context(|| format!("stripping prefix from {}", path.display()))?;
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join("/");
            out.push((rel_str, path));
        }
    }
    Ok(())
}

/// Deterministically pack a local backup vault directory into a single portable binary bundle.
pub fn pack_vault_dir(dir: &Path) -> anyhow::Result<Vec<u8>> {
    let mut files = Vec::new();
    collect_vault_files(dir, dir, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = Vec::new();
    out.extend_from_slice(VAULT_BUNDLE_MAGIC);
    let count = u32::try_from(files.len()).context("too many files in backup vault")?;
    out.extend_from_slice(&count.to_le_bytes());

    for (rel, path) in files {
        let rel_bytes = rel.as_bytes();
        let rel_len = u32::try_from(rel_bytes.len()).context("backup file path too long")?;
        let data = std::fs::read(&path)
            .with_context(|| format!("reading backup file {}", path.display()))?;
        out.extend_from_slice(&rel_len.to_le_bytes());
        out.extend_from_slice(rel_bytes);
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
        out.extend_from_slice(&data);
    }
    Ok(out)
}

/// Unpack a binary vault bundle into `dest` atomically (rejecting path traversal).
pub fn unpack_vault_dir(bytes: &[u8], dest: &Path) -> anyhow::Result<()> {
    if bytes.len() < 12 || &bytes[..8] != VAULT_BUNDLE_MAGIC {
        bail!("invalid KvistDB backup bundle header");
    }
    let count = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let mut pos = 12usize;

    let parent = dest
        .parent()
        .ok_or_else(|| anyhow::anyhow!("backup destination has no parent dir"))?;
    std::fs::create_dir_all(parent)?;
    let stage = parent.join(format!(
        ".{}.s3unpack-{}-{}",
        dest.file_name().and_then(|n| n.to_str()).unwrap_or("vault"),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&stage)?;

    let unpack_res: anyhow::Result<()> = (|| {
        for _ in 0..count {
            if pos + 4 > bytes.len() {
                bail!("truncated backup bundle path length");
            }
            let rel_len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            if pos + rel_len + 8 > bytes.len() {
                bail!("truncated backup bundle entry header");
            }
            let rel = std::str::from_utf8(&bytes[pos..pos + rel_len])
                .context("non-UTF8 path in backup bundle")?;
            pos += rel_len;
            let data_len = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap()) as usize;
            pos += 8;
            if pos + data_len > bytes.len() {
                bail!("truncated backup bundle payload for '{rel}'");
            }
            let payload = &bytes[pos..pos + data_len];
            pos += data_len;

            if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') {
                bail!("invalid relative path '{rel}' in backup bundle");
            }
            let mut target = stage.clone();
            for comp in rel.split('/') {
                if comp.is_empty() || comp == "." || comp == ".." {
                    bail!("unsafe path component in backup bundle: '{rel}'");
                }
                target.push(comp);
            }
            if let Some(p) = target.parent() {
                std::fs::create_dir_all(p)?;
            }
            std::fs::write(&target, payload)?;
        }
        if pos != bytes.len() {
            bail!("trailing bytes in backup bundle");
        }
        Ok(())
    })();

    if let Err(err) = unpack_res {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(err);
    }

    if dest.exists() {
        let _ = std::fs::remove_dir_all(dest);
    }
    std::fs::rename(&stage, dest)?;
    Ok(())
}

/// Pack and upload a local backup vault directory (or single file) to S3.
pub async fn upload_backup_dir_to_s3(
    storage: &Storage,
    local_path: &Path,
    key: &str,
) -> anyhow::Result<u64> {
    let path_owned = local_path.to_path_buf();
    let bytes = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<u8>> {
        if path_owned.is_dir() {
            pack_vault_dir(&path_owned)
        } else {
            Ok(std::fs::read(&path_owned)?)
        }
    })
    .await
    .context("backup vault pack task panicked")??;
    let len = bytes.len() as u64;
    storage
        .put(key, &bytes, "application/octet-stream")
        .await
        .with_context(|| format!("uploading backup vault to S3 key {key}"))?;
    Ok(len)
}

/// Download and unpack a backup vault bundle from S3 into `local_dir`.
/// Returns `Ok(true)` if downloaded, or `Ok(false)` if the object does not exist in S3.
pub async fn download_backup_dir_from_s3(
    storage: &Storage,
    key: &str,
    local_dir: &Path,
) -> anyhow::Result<bool> {
    let Some(obj) = storage
        .get(key)
        .await
        .with_context(|| format!("downloading backup vault from S3 key {key}"))?
    else {
        return Ok(false);
    };
    let dest = local_dir.to_path_buf();
    let bytes = obj.bytes;
    tokio::task::spawn_blocking(move || unpack_vault_dir(&bytes, &dest))
        .await
        .context("backup vault unpack task panicked")??;
    Ok(true)
}

pub async fn upload_backup_to_s3(
    storage: &Storage,
    local_path: &Path,
    key: &str,
) -> anyhow::Result<()> {
    let bytes = tokio::fs::read(local_path)
        .await
        .with_context(|| format!("reading local backup archive {}", local_path.display()))?;
    storage
        .put(key, &bytes, "application/gzip")
        .await
        .with_context(|| format!("uploading backup archive to S3 key {key}"))?;
    Ok(())
}

/// Download a backup archive from S3 to `local_path` atomically. Returns `Ok(true)` if downloaded,
/// or `Ok(false)` if the object does not exist in S3.
pub async fn download_backup_from_s3(
    storage: &Storage,
    key: &str,
    local_path: &Path,
) -> anyhow::Result<bool> {
    let Some(obj) = storage
        .get(key)
        .await
        .with_context(|| format!("downloading backup archive from S3 key {key}"))?
    else {
        return Ok(false);
    };
    if let Some(parent) = local_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let tmp = local_path.with_extension("tar.gz.s3tmp");
    tokio::fs::write(&tmp, &obj.bytes).await?;
    tokio::fs::rename(&tmp, local_path).await?;
    Ok(true)
}

pub async fn delete_backup_from_s3(storage: &Storage, key: &str) -> anyhow::Result<()> {
    storage
        .delete(key)
        .await
        .with_context(|| format!("deleting S3 backup key {key}"))?;
    Ok(())
}

/// Upload any local WAL segments that have not yet been replicated to S3.
/// Returns the number of newly uploaded WAL files.
pub async fn sync_wal_dir_to_s3(
    storage: &Storage,
    project_id: Uuid,
    wal_dir: &Path,
) -> anyhow::Result<u64> {
    if !wal_dir.exists() {
        return Ok(0);
    }

    let remote_prefix = format!("{project_id}/wal/");
    let existing_remote: std::collections::HashSet<String> = storage
        .list(&remote_prefix)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|o| o.key)
        .collect();

    let mut uploaded = 0u64;
    let mut entries = tokio::fs::read_dir(wal_dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name.ends_with(".tmp") {
            continue;
        }
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let key = wal_s3_key(project_id, &name);
        if existing_remote.contains(&key) {
            continue;
        }
        let bytes = tokio::fs::read(entry.path()).await?;
        storage
            .put(&key, &bytes, "application/octet-stream")
            .await
            .with_context(|| format!("uploading WAL segment {name} to S3"))?;
        uploaded += 1;
    }

    Ok(uploaded)
}

/// Ensure any WAL segments present in S3 but absent locally are downloaded into `wal_dir`
/// before running PITR recovery.
pub async fn hydrate_missing_wal_from_s3(
    storage: &Storage,
    project_id: Uuid,
    wal_dir: &Path,
) -> anyhow::Result<u64> {
    tokio::fs::create_dir_all(wal_dir).await?;
    let remote_prefix = format!("{project_id}/wal/");
    let remote_objects = storage.list(&remote_prefix).await?;
    let mut downloaded = 0u64;

    for obj in remote_objects {
        let Some(filename) = obj.key.rsplit('/').next() else {
            continue;
        };
        if filename.is_empty() || filename.contains("..") {
            continue;
        }
        let local_path = wal_dir.join(filename);
        if local_path.exists() {
            continue;
        }
        if let Some(data) = storage.get(&obj.key).await? {
            let tmp = wal_dir.join(format!(".{filename}.s3tmp"));
            tokio::fs::write(&tmp, &data.bytes).await?;
            tokio::fs::rename(&tmp, &local_path).await?;
            downloaded += 1;
        }
    }

    Ok(downloaded)
}

/// Verify S3 bucket connectivity and credentials with a lightweight prefix listing.
pub async fn test_s3_connectivity(storage: &Storage) -> anyhow::Result<usize> {
    let items = storage.list("").await?;
    if items.len() > usize::MAX - 1 {
        bail!("unexpected object count");
    }
    Ok(items.len())
}

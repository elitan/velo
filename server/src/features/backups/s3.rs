//! Off-site S3 / Cloudflare R2 / MinIO backup and WAL archive replication
//! built on `northstack::Storage`'s AWS Signature V4 client.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use chrono::Utc;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use hmac::{Hmac, KeyInit, Mac};
use kvist_db::{check_disk_space, sha256_path, verify_backup_sha256};
use northstack::{S3Config, Storage};
use reqwest::Method;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::db::BackupPolicy;
use crate::state::KvistRuntimeConfig;

/// Maximum uncompressed bytes accepted when unpacking an S3 tar.gz backup archive (64 GiB).
const MAX_UNPACKED_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
/// Maximum number of file entries accepted in a single backup archive.
const MAX_ARCHIVE_ENTRIES: usize = 500_000;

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
    let access_key_id = env_first(&[
        "KVIST_S3_ACCESS_KEY_ID",
        "S3_ACCESS_KEY_ID",
        "AWS_ACCESS_KEY_ID",
    ]);
    let secret_access_key = env_first(&[
        "KVIST_S3_SECRET_ACCESS_KEY",
        "S3_SECRET_ACCESS_KEY",
        "AWS_SECRET_ACCESS_KEY",
    ]);
    resolve_s3_storage_with_credentials(
        policy,
        access_key_id.as_deref(),
        secret_access_key.as_deref(),
        true,
    )
}

/// Build an S3 `northstack::Storage` handle using credentials from `KvistRuntimeConfig`.
///
/// When `require_enabled` is `true`, returns `Ok(None)` if `policy.s3_enabled` is false.
/// When `require_enabled` is `false` (for restoring, verifying, or deleting an existing S3 backup
/// after replication was later turned off), resolves the bucket whenever `s3_bucket` and credentials
/// are configured.
pub fn resolve_s3_storage_with_config(
    policy: &BackupPolicy,
    config: &KvistRuntimeConfig,
    require_enabled: bool,
) -> Result<Option<Storage>, String> {
    resolve_s3_storage_with_credentials(
        policy,
        config.s3_access_key_id.as_deref(),
        config.s3_secret_access_key.as_deref(),
        require_enabled,
    )
}

/// The bucket and credentials of a project. `require_enabled` only changes the message for a missing
/// bucket: it is `true` for new backups, and `false` for backups that are already in S3.
pub fn resolve_s3_config(
    policy: &BackupPolicy,
    config: &KvistRuntimeConfig,
    require_enabled: bool,
) -> Result<S3Config, String> {
    s3_config_with_credentials(
        policy,
        config.s3_access_key_id.as_deref(),
        config.s3_secret_access_key.as_deref(),
        require_enabled,
    )
}

fn resolve_s3_storage_with_credentials(
    policy: &BackupPolicy,
    access_key_id: Option<&str>,
    secret_access_key: Option<&str>,
    require_enabled: bool,
) -> Result<Option<Storage>, String> {
    if require_enabled && !policy.s3_enabled {
        return Ok(None);
    }
    s3_config_with_credentials(policy, access_key_id, secret_access_key, require_enabled)
        .map(|cfg| Some(Storage::s3(cfg)))
}

fn s3_config_with_credentials(
    policy: &BackupPolicy,
    access_key_id: Option<&str>,
    secret_access_key: Option<&str>,
    require_enabled: bool,
) -> Result<S3Config, String> {
    let bucket = policy
        .s3_bucket
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            if require_enabled {
                "S3 backup target is enabled, but s3Bucket is not configured".to_string()
            } else {
                "S3 bucket is not configured in the project's backup policy".to_string()
            }
        })?;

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

    let access_key_id = access_key_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .ok_or_else(|| {
            "Missing S3 access key: set KVIST_S3_ACCESS_KEY_ID (or S3_ACCESS_KEY_ID / AWS_ACCESS_KEY_ID)"
                .to_string()
        })?;

    let secret_access_key = secret_access_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .ok_or_else(|| {
            "Missing S3 secret key: set KVIST_S3_SECRET_ACCESS_KEY (or S3_SECRET_ACCESS_KEY / AWS_SECRET_ACCESS_KEY)"
                .to_string()
        })?;

    let prefix = policy.s3_prefix.trim().trim_matches('/').to_string();

    Ok(S3Config {
        endpoint,
        bucket: bucket.to_string(),
        region,
        access_key_id,
        secret_access_key,
        prefix,
    })
}

pub fn backup_s3_key(project_id: Uuid, backup_id: Uuid) -> String {
    format!("{project_id}/archives/{backup_id}.kvistbk")
}

pub fn wal_s3_key(project_id: Uuid, segment_name: &str) -> String {
    format!("{project_id}/wal/{segment_name}")
}

/// Slowest upload or download that is still allowed, in bytes per second (128 kbit/s).
const MIN_BYTES_PER_SEC: u64 = 16 * 1024;
/// What every upload or download gets on top of that.
const GRACE: Duration = Duration::from_secs(60);

fn transfer_limit(grace: Duration, bytes: u64) -> Duration {
    grace + Duration::from_secs(bytes / MIN_BYTES_PER_SEC)
}

/// Upload a local backup vault directory (packed as a deterministic `.tar.gz`) or regular file to S3.
pub async fn upload_backup_to_s3(
    s3: &S3Config,
    local_path: &Path,
    key: &str,
    stopped: impl Fn() -> bool + Send + 'static,
) -> anyhow::Result<()> {
    let path = local_path.to_path_buf();
    let (bytes, sha256) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let bytes = if std::fs::metadata(&path)?.is_dir() {
            pack_dir_to_tar_gz(&path, &stopped)?
        } else {
            std::fs::read(&path)?
        };
        let sha256 = hex::encode(Sha256::digest(&bytes));
        Ok((bytes, sha256))
    })
    .await
    .context("packing backup task failed")?
    .with_context(|| format!("reading local backup archive {}", local_path.display()))?;

    put_object(s3, key, bytes, &sha256)
        .await
        .with_context(|| format!("uploading backup archive to S3 key {key}"))
}

/// Like `northstack::Storage::put`, which gives up after 60 s: too short for a large backup on a slow
/// line. This one allows time in proportion to the size.
async fn put_object(s3: &S3Config, key: &str, bytes: Vec<u8>, sha256: &str) -> anyhow::Result<()> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(transfer_limit(GRACE, bytes.len() as u64))
        .build()?;
    let res = signed_request(&client, s3, Method::PUT, key, sha256)?
        .header(reqwest::header::CONTENT_TYPE, "application/gzip")
        .body(bytes)
        .send()
        .await?;
    let status = res.status();
    if !status.is_success() {
        let body = res.text().await.unwrap_or_default();
        bail!("S3 PUT failed ({status}): {body}");
    }
    Ok(())
}

/// Like `northstack::Storage::get`, which gives up after 60 s: a backup that took longer to upload
/// could never be restored. This one allows time in proportion to the size, and `grace` for every wait
/// without any data.
async fn get_object(s3: &S3Config, key: &str, grace: Duration) -> anyhow::Result<Option<Vec<u8>>> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(grace)
        .build()?;
    let no_body = hex::encode(Sha256::digest(b""));
    let res = signed_request(&client, s3, Method::GET, key, &no_body)?
        .send()
        .await?;
    let status = res.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        let body = res.text().await.unwrap_or_default();
        bail!("S3 GET failed ({status}): {body}");
    }
    let limit = transfer_limit(grace, res.content_length().unwrap_or(0));
    let bytes = tokio::time::timeout(limit, res.bytes())
        .await
        .with_context(|| format!("the download took more than {} s", limit.as_secs()))??;
    Ok(Some(bytes.into()))
}

/// A request for an object, signed for a body with this SHA-256.
fn signed_request(
    client: &reqwest::Client,
    s3: &S3Config,
    method: Method,
    key: &str,
    sha256: &str,
) -> anyhow::Result<reqwest::RequestBuilder> {
    // A presigned URL has the exact address `Storage` uses for this key. Only the path is needed.
    let mut url = Storage::s3(s3.clone())
        .presign_get(key, Duration::from_secs(1))?
        .context("S3 storage has no URL")?
        .parse::<reqwest::Url>()?;
    url.set_query(None);
    let amz_date = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let authorization = authorization(s3, &method, &url, &amz_date, sha256)?;
    Ok(client
        .request(method, url)
        .header("x-amz-date", amz_date)
        .header("x-amz-content-sha256", sha256)
        .header(reqwest::header::AUTHORIZATION, authorization))
}

/// The AWS Signature V4 `Authorization` header of a request without query parameters.
fn authorization(
    s3: &S3Config,
    method: &Method,
    url: &reqwest::Url,
    amz_date: &str,
    sha256: &str,
) -> anyhow::Result<String> {
    let host = match (
        url.host_str().context("S3 endpoint has no host")?,
        url.port(),
    ) {
        (host, Some(port)) => format!("{host}:{port}"),
        (host, None) => host.to_string(),
    };
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";
    let request = format!(
        "{method}\n{}\n\nhost:{host}\nx-amz-content-sha256:{sha256}\nx-amz-date:{amz_date}\n\n{signed_headers}\n{sha256}",
        url.path()
    );
    let day = &amz_date[..8];
    let scope = format!("{day}/{}/s3/aws4_request", s3.region);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex::encode(Sha256::digest(request.as_bytes()))
    );
    let secret = format!("AWS4{}", s3.secret_access_key);
    let key = [day, &s3.region, "s3", "aws4_request"]
        .iter()
        .fold(secret.into_bytes(), |key, part| hmac(&key, part));
    let signature = hex::encode(hmac(&key, &to_sign));
    Ok(format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        s3.access_key_id
    ))
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// Download a backup archive from S3 to `local_path` atomically. Returns `Ok(true)` if downloaded,
/// or `Ok(false)` if the object does not exist in S3.
pub async fn download_backup_from_s3(
    s3: &S3Config,
    key: &str,
    local_path: &Path,
) -> anyhow::Result<bool> {
    hydrate_backup_from_s3(s3, key, local_path, None).await
}

/// Error returned when a backup downloaded from S3 fails its recorded SHA-256 checksum.
#[derive(Debug)]
pub struct S3ChecksumMismatchError(pub String);

impl std::fmt::Display for S3ChecksumMismatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for S3ChecksumMismatchError {}

/// Download a backup archive from S3 into a staging temp path, optionally verify its SHA-256
/// digest BEFORE touching `local_path`, and atomically move it into `local_path`.
///
/// Returns `Ok(true)` when hydrated (or already present after a benign concurrent race). A copy in
/// `local_path` that does not have the digest is replaced.
/// Returns `Ok(false)` when the object does not exist in S3.
pub async fn hydrate_backup_from_s3(
    s3: &S3Config,
    key: &str,
    local_path: &Path,
    expected_sha256: Option<&str>,
) -> anyhow::Result<bool> {
    let Some(bytes) = get_object(s3, key, GRACE)
        .await
        .with_context(|| format!("downloading backup archive from S3 key {key}"))?
    else {
        return Ok(false);
    };

    let parent = local_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid local backup path {}", local_path.display()))?;
    tokio::fs::create_dir_all(parent).await?;

    let base_name = local_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("backup");
    let nonce = Uuid::now_v7();
    let staging = parent.join(format!(".{base_name}.s3tmp-{nonce}"));

    let unpack_result = stage_downloaded_payload(bytes, &staging).await;
    if let Err(err) = unpack_result {
        cleanup_path(&staging).await;
        return Err(err);
    }

    if let Some(expected) = expected_sha256.map(str::trim).filter(|s| !s.is_empty())
        && let Err(err) = verify_backup_sha256(&staging, expected).await
    {
        cleanup_path(&staging).await;
        return Err(S3ChecksumMismatchError(err.to_string()).into());
    }

    // Two callers that find the same damaged copy must not replace each other's good one.
    static REPLACING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _replacing = REPLACING.lock().await;
    let damaged = parent.join(format!(".{base_name}.damaged-{nonce}"));
    if tokio::fs::try_exists(local_path).await.unwrap_or(false) {
        let intact = match expected_sha256.map(str::trim).filter(|s| !s.is_empty()) {
            Some(expected) => verify_backup_sha256(local_path, expected).await.is_ok(),
            None => true,
        };
        if intact {
            cleanup_path(&staging).await;
            return Ok(true);
        }
        if let Err(err) = tokio::fs::rename(local_path, &damaged).await {
            cleanup_path(&staging).await;
            return Err(err)
                .with_context(|| format!("replacing damaged backup {}", local_path.display()));
        }
    }
    let moved = tokio::fs::rename(&staging, local_path).await;
    if moved.is_err() {
        let _ = tokio::fs::rename(&damaged, local_path).await;
        cleanup_path(&staging).await;
    }
    moved.with_context(|| format!("moving hydrated S3 backup into {}", local_path.display()))?;
    cleanup_path(&damaged).await;

    Ok(true)
}

/// Download a backup from S3 into an ephemeral staging directory, compute its SHA-256 checksum,
/// and delete the temporary copy. Returns `Ok(None)` if the object does not exist in S3.
pub async fn sha256_backup_in_s3(
    s3: &S3Config,
    key: &str,
    staging_parent: &Path,
) -> anyhow::Result<Option<String>> {
    let Some(bytes) = get_object(s3, key, GRACE)
        .await
        .with_context(|| format!("downloading backup archive from S3 key {key}"))?
    else {
        return Ok(None);
    };

    tokio::fs::create_dir_all(staging_parent).await?;
    let staging = staging_parent.join(format!(".verify-{}.s3tmp", Uuid::now_v7()));
    let res = async {
        stage_downloaded_payload(bytes, &staging).await?;
        let digest = sha256_path(&staging)
            .await
            .map_err(|e| anyhow::anyhow!("computing SHA-256 of S3 backup: {e}"))?;
        Ok::<String, anyhow::Error>(digest)
    }
    .await;
    cleanup_path(&staging).await;
    res.map(Some)
}

async fn stage_downloaded_payload(bytes: Vec<u8>, staging: &Path) -> anyhow::Result<()> {
    let is_tar_gz = is_tar_gz_archive(&bytes);
    if is_tar_gz {
        let dest = staging.to_path_buf();
        let room = {
            let dest = dest.clone();
            move |size| -> anyhow::Result<()> { Ok(check_disk_space(&dest, size)?) }
        };
        tokio::task::spawn_blocking(move || unpack_tar_gz_to_dir(&bytes, &dest, &room))
            .await
            .context("unpacking S3 backup archive task failed")??;
    } else {
        check_disk_space(staging, bytes.len() as u64)?;
        tokio::fs::write(staging, &bytes).await?;
    }
    Ok(())
}

async fn cleanup_path(path: &Path) {
    let _ = tokio::fs::remove_dir_all(path).await;
    let _ = tokio::fs::remove_file(path).await;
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

// ---------------------------------------------------------------------------
// Deterministic POSIX ustar `.tar.gz` packing & hardened unpacking
// ---------------------------------------------------------------------------

fn collect_dir_files_sorted(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            bail!("refusing to archive symlink {}", path.display());
        }
        if meta.is_dir() {
            collect_dir_files_sorted(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            validate_archive_rel_path(&rel)?;
            out.push((rel, path));
        }
    }
    Ok(())
}

fn validate_archive_rel_path(rel: &str) -> anyhow::Result<()> {
    ensure!(!rel.is_empty(), "archive entry path must not be empty");
    ensure!(
        !rel.starts_with('/') && !rel.ends_with('/') && !rel.contains('\\') && !rel.contains('\0'),
        "invalid archive entry path {rel:?}"
    );
    for seg in rel.split('/') {
        ensure!(
            !seg.is_empty() && seg != "." && seg != "..",
            "unsafe archive entry path {rel:?}"
        );
    }
    Ok(())
}

fn split_ustar_path(rel: &str) -> anyhow::Result<(String, String)> {
    if rel.len() <= 100 {
        return Ok((String::new(), rel.to_string()));
    }
    // Split on the rightmost '/' that keeps name <= 100 and prefix <= 155.
    for (idx, sep) in rel.rmatch_indices('/') {
        let prefix = &rel[..idx];
        let name = &rel[idx + sep.len()..];
        if !name.is_empty() && name.len() <= 100 && prefix.len() <= 155 {
            return Ok((prefix.to_string(), name.to_string()));
        }
    }
    bail!("archive entry path exceeds POSIX ustar length limit: {rel}");
}

fn write_octal_field(field: &mut [u8], value: u64) -> anyhow::Result<()> {
    let width = field.len().saturating_sub(1);
    let formatted = format!("{value:0width$o}");
    ensure!(
        formatted.len() <= width,
        "tar header octal field overflow for value {value}"
    );
    field[..width].copy_from_slice(formatted.as_bytes());
    field[width] = 0;
    Ok(())
}

/// Eleven octal digits, or for 8 GiB and more the binary form that GNU tar and others use.
fn write_size_field(field: &mut [u8], size: u64) -> anyhow::Result<()> {
    if size < 1 << 33 {
        return write_octal_field(field, size);
    }
    field.fill(0);
    field[0] = 0x80;
    let start = field.len() - 8;
    field[start..].copy_from_slice(&size.to_be_bytes());
    Ok(())
}

fn parse_size_field(field: &[u8]) -> anyhow::Result<u64> {
    if field[0] != 0x80 {
        return parse_octal_field(field);
    }
    let (high, low) = field.split_at(field.len() - 8);
    ensure!(
        high[1..].iter().all(|&b| b == 0),
        "tar entry size is too large"
    );
    Ok(u64::from_be_bytes(low.try_into()?))
}

fn build_ustar_header(rel_path: &str, size: u64) -> anyhow::Result<[u8; 512]> {
    let (prefix, name) = split_ustar_path(rel_path)?;
    let mut header = [0u8; 512];
    header[..name.len()].copy_from_slice(name.as_bytes());
    write_octal_field(&mut header[100..108], 0o644)?;
    write_octal_field(&mut header[108..116], 0)?;
    write_octal_field(&mut header[116..124], 0)?;
    write_size_field(&mut header[124..136], size)?;
    write_octal_field(&mut header[136..148], 0)?;
    // Checksum field must be 8 ASCII spaces during calculation.
    header[148..156].fill(b' ');
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    if !prefix.is_empty() {
        header[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    }

    let checksum: u64 = header.iter().map(|&b| u64::from(b)).sum();
    let chk = format!("{checksum:06o}\0 ");
    header[148..156].copy_from_slice(chk.as_bytes());
    Ok(header)
}

fn pack_dir_to_tar_gz(dir: &Path, stopped: &dyn Fn() -> bool) -> anyhow::Result<Vec<u8>> {
    let mut files = Vec::new();
    collect_dir_files_sorted(dir, dir, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    ensure!(
        files.len() <= MAX_ARCHIVE_ENTRIES,
        "backup vault exceeds maximum entry limit ({MAX_ARCHIVE_ENTRIES})"
    );

    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    let mut buf = [0u8; 64 * 1024];
    let mut total_bytes = 0u64;

    for (rel, abs) in files {
        let size = std::fs::metadata(&abs)?.len();
        total_bytes = total_bytes
            .checked_add(size)
            .filter(|&n| n <= MAX_UNPACKED_ARCHIVE_BYTES)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "backup vault exceeds maximum archive size ({MAX_UNPACKED_ARCHIVE_BYTES} bytes)"
                )
            })?;
        let header = build_ustar_header(&rel, size)?;
        gz.write_all(&header)?;

        let mut file = std::fs::File::open(&abs)?;
        let mut written = 0u64;
        loop {
            ensure!(!stopped(), "the backup was stopped");
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            gz.write_all(&buf[..n])?;
            written += n as u64;
        }
        ensure!(
            written == size,
            "file {} changed size while archiving",
            abs.display()
        );

        let rem = (size % 512) as usize;
        if rem != 0 {
            let pad = [0u8; 512];
            gz.write_all(&pad[..512 - rem])?;
        }
    }

    // Two 512-byte zero blocks mark end-of-archive.
    gz.write_all(&[0u8; 1024])?;
    let finished = gz.finish()?;
    Ok(finished)
}

fn is_tar_gz_archive(bytes: &[u8]) -> bool {
    if bytes.len() < 2 || bytes[0] != 0x1f || bytes[1] != 0x8b {
        return false;
    }
    let mut decoder = GzDecoder::new(bytes);
    let mut first_block = [0u8; 512];
    if decoder.read_exact(&mut first_block).is_err() {
        return false;
    }
    &first_block[257..262] == b"ustar"
}

fn parse_cstr_field(field: &[u8]) -> anyhow::Result<&str> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end]).context("non-UTF-8 tar header field")
}

fn parse_octal_field(field: &[u8]) -> anyhow::Result<u64> {
    let s = parse_cstr_field(field)?.trim();
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).with_context(|| format!("invalid octal tar header field {s:?}"))
}

fn verify_tar_checksum(header: &[u8; 512]) -> anyhow::Result<()> {
    let expected = parse_octal_field(&header[148..156])?;
    let mut computed = 0u64;
    for (idx, &b) in header.iter().enumerate() {
        let val = if (148..156).contains(&idx) { b' ' } else { b };
        computed += u64::from(val);
    }
    ensure!(
        computed == expected,
        "corrupt tar header checksum (expected {expected:o}, got {computed:o})"
    );
    Ok(())
}

/// `room` gets the size of every file before it is written. An error from it stops the unpacking: the
/// live databases are on the same disk.
fn unpack_tar_gz_to_dir(
    bytes: &[u8],
    dest_dir: &Path,
    room: &dyn Fn(u64) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(dest_dir)?;
    let mut decoder = GzDecoder::new(bytes);
    let mut total_bytes = 0u64;
    let mut entry_count = 0usize;
    let mut copy_buf = [0u8; 64 * 1024];

    loop {
        let mut header = [0u8; 512];
        let mut read_so_far = 0usize;
        while read_so_far < 512 {
            let n = decoder.read(&mut header[read_so_far..])?;
            if n == 0 {
                if read_so_far == 0 {
                    return Ok(());
                }
                bail!("truncated tar header in S3 backup archive");
            }
            read_so_far += n;
        }

        if header.iter().all(|&b| b == 0) {
            // Drain remaining zero-padding blocks up to a small cap until gzip EOF so `GzDecoder`
            // verifies the gzip CRC32/ISIZE trailer without allowing a trailing decompression bomb.
            const MAX_TRAILING_ZERO_BYTES: usize = 64 * 1024;
            let mut trailing_total = 0usize;
            let mut tail_buf = [0u8; 4096];
            loop {
                let n = decoder
                    .read(&mut tail_buf)
                    .context("gzip stream/CRC verification failed at end of S3 backup archive")?;
                if n == 0 {
                    break;
                }
                ensure!(
                    tail_buf[..n].iter().all(|&b| b == 0),
                    "unexpected non-zero data after tar end-of-archive marker"
                );
                trailing_total += n;
                ensure!(
                    trailing_total <= MAX_TRAILING_ZERO_BYTES,
                    "excessive trailing zero padding in S3 backup archive"
                );
            }
            break;
        }

        verify_tar_checksum(&header)?;
        entry_count += 1;
        ensure!(
            entry_count <= MAX_ARCHIVE_ENTRIES,
            "S3 backup archive exceeds maximum entry count ({MAX_ARCHIVE_ENTRIES})"
        );

        let name = parse_cstr_field(&header[0..100])?;
        let prefix = parse_cstr_field(&header[345..500])?;
        let rel_path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        let typeflag = header[156];
        let size = parse_size_field(&header[124..136])?;

        match typeflag {
            b'5' => {
                ensure!(
                    size == 0,
                    "tar directory entry {rel_path:?} must have zero size (got {size})"
                );
                let trimmed = rel_path.trim_end_matches('/');
                if !trimmed.is_empty() {
                    validate_archive_rel_path(trimmed)?;
                    std::fs::create_dir_all(dest_dir.join(trimmed))?;
                }
            }
            b'0' | 0 => {
                validate_archive_rel_path(&rel_path)?;
                total_bytes = total_bytes
                    .checked_add(size)
                    .ok_or_else(|| anyhow::anyhow!("archive size overflow"))?;
                ensure!(
                    total_bytes <= MAX_UNPACKED_ARCHIVE_BYTES,
                    "S3 backup archive exceeds maximum unpacked size"
                );
                room(size)?;

                let out_path = dest_dir.join(&rel_path);
                if let Some(parent) = out_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut out_file = std::fs::File::create(&out_path)?;
                let mut remaining = size;
                while remaining > 0 {
                    let to_read = remaining.min(copy_buf.len() as u64) as usize;
                    decoder
                        .read_exact(&mut copy_buf[..to_read])
                        .context("truncated file data in S3 backup archive")?;
                    out_file.write_all(&copy_buf[..to_read])?;
                    remaining -= to_read as u64;
                }
                out_file.flush()?;
            }
            other => {
                bail!("unsupported tar entry type 0x{other:02x} for {rel_path:?}");
            }
        }

        let rem = (size % 512) as usize;
        if rem != 0 {
            let mut pad = [0u8; 512];
            decoder
                .read_exact(&mut pad[..512 - rem])
                .context("truncated tar padding in S3 backup archive")?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unpack(bytes: &[u8], dest_dir: &Path) -> anyhow::Result<()> {
        unpack_tar_gz_to_dir(bytes, dest_dir, &|_| Ok(()))
    }

    #[test]
    fn tar_gz_roundtrip_and_path_traversal_rejection() {
        let src = tempfile::tempdir().unwrap();
        let nested = src.path().join("bk-123").join("pages");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(src.path().join("bk-123/manifest.json"), br#"{"ok":true}"#).unwrap();
        std::fs::write(nested.join("deadbeef.pg"), vec![0xAB; 4096]).unwrap();

        let archive = pack_dir_to_tar_gz(src.path(), &|| false).unwrap();
        assert!(is_tar_gz_archive(&archive));

        let dst = tempfile::tempdir().unwrap();
        unpack(&archive, dst.path()).unwrap();

        assert_eq!(
            std::fs::read(dst.path().join("bk-123/manifest.json")).unwrap(),
            br#"{"ok":true}"#
        );
        assert_eq!(
            std::fs::read(dst.path().join("bk-123/pages/deadbeef.pg")).unwrap(),
            vec![0xAB; 4096]
        );

        // Craft a malicious tar containing `../escape.txt` and ensure unpack rejects it.
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        let mut evil = [0u8; 512];
        evil[..13].copy_from_slice(b"../escape.txt");
        write_octal_field(&mut evil[100..108], 0o644).unwrap();
        write_octal_field(&mut evil[124..136], 0).unwrap();
        evil[148..156].fill(b' ');
        evil[156] = b'0';
        evil[257..263].copy_from_slice(b"ustar\0");
        evil[263..265].copy_from_slice(b"00");
        let chk: u64 = evil.iter().map(|&b| u64::from(b)).sum();
        evil[148..156].copy_from_slice(format!("{chk:06o}\0 ").as_bytes());
        gz.write_all(&evil).unwrap();
        gz.write_all(&[0u8; 1024]).unwrap();
        let evil_bytes = gz.finish().unwrap();

        let evil_dst = tempfile::tempdir().unwrap();
        assert!(unpack(&evil_bytes, evil_dst.path()).is_err());
    }

    #[test]
    fn tar_gz_long_ustar_paths_empty_files_bad_dir_size_and_corrupt_crc() {
        // 1. Long USTAR path (>100 bytes using prefix) and 0-byte empty file roundtrip.
        let src = tempfile::tempdir().unwrap();
        let deep_rel = format!(
            "{}/{}/manifest_entry_file_with_long_name.pg",
            "a".repeat(60),
            "b".repeat(55)
        );
        assert!(deep_rel.len() > 100);
        let deep_abs = src.path().join(&deep_rel);
        std::fs::create_dir_all(deep_abs.parent().unwrap()).unwrap();
        std::fs::write(&deep_abs, b"long-path-payload").unwrap();
        std::fs::write(src.path().join("empty.bin"), b"").unwrap();

        let archive = pack_dir_to_tar_gz(src.path(), &|| false).unwrap();
        let dst = tempfile::tempdir().unwrap();
        unpack(&archive, dst.path()).unwrap();
        assert_eq!(
            std::fs::read(dst.path().join(&deep_rel)).unwrap(),
            b"long-path-payload"
        );
        assert_eq!(std::fs::read(dst.path().join("empty.bin")).unwrap(), b"");

        // 2. Corrupting the gzip CRC32 trailer must be rejected!
        let mut corrupt_crc = archive.clone();
        let last = corrupt_crc.len() - 5;
        corrupt_crc[last] ^= 0xFF;
        let corrupt_dst = tempfile::tempdir().unwrap();
        assert!(
            unpack(&corrupt_crc, corrupt_dst.path()).is_err(),
            "corrupted gzip CRC32 trailer must fail unpack"
        );

        // 3. Directory entry with non-zero size must be rejected!
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        let mut bad_dir = [0u8; 512];
        bad_dir[..4].copy_from_slice(b"dir/");
        write_octal_field(&mut bad_dir[100..108], 0o755).unwrap();
        write_octal_field(&mut bad_dir[124..136], 12).unwrap();
        bad_dir[148..156].fill(b' ');
        bad_dir[156] = b'5';
        bad_dir[257..263].copy_from_slice(b"ustar\0");
        bad_dir[263..265].copy_from_slice(b"00");
        let chk: u64 = bad_dir.iter().map(|&b| u64::from(b)).sum();
        bad_dir[148..156].copy_from_slice(format!("{chk:06o}\0 ").as_bytes());
        gz.write_all(&bad_dir).unwrap();
        gz.write_all(&[0u8; 1024]).unwrap();
        let bad_dir_bytes = gz.finish().unwrap();
        let bad_dir_dst = tempfile::tempdir().unwrap();
        assert!(
            unpack(&bad_dir_bytes, bad_dir_dst.path()).is_err(),
            "directory entry with non-zero size must fail unpack"
        );
    }

    /// The first 300 ms play the part of the 60 s in production.
    #[tokio::test]
    async fn slow_downloads_get_the_time_they_need() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const GRACE: Duration = Duration::from_millis(300);

        // Sends `chunks` parts of `size` bytes, one every 100 ms, and then nothing more.
        let download = async |status: &'static str, length: usize, size: usize, chunks: usize| {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                let (mut conn, _) = listener.accept().await.unwrap();
                let _ = conn.read(&mut [0; 4096]).await;
                let head = format!("HTTP/1.1 {status}\r\ncontent-length: {length}\r\n\r\n");
                let _ = conn.write_all(head.as_bytes()).await;
                for _ in 0..chunks {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let _ = conn.write_all(&vec![7; size]).await;
                }
                std::future::pending::<()>().await;
            });
            let s3 = S3Config {
                endpoint,
                bucket: "b".into(),
                region: "auto".into(),
                access_key_id: "key".into(),
                secret_access_key: "secret".into(),
                prefix: String::new(),
            };
            let get = get_object(&s3, "k", GRACE);
            tokio::time::timeout(Duration::from_secs(10), get)
                .await
                .expect("an answer")
        };

        // 48 KiB in 800 ms: more than the 300 ms, but enough for its size.
        let slow = download("200 OK", 48 * 1024, 6 * 1024, 8).await.unwrap();
        assert_eq!(slow, Some(vec![7; 48 * 1024]));
        assert_eq!(download("404 Not Found", 0, 0, 0).await.unwrap(), None);
        for (what, res) in [
            ("nothing more comes", download("200 OK", 1000, 100, 1).await),
            ("too slow", download("200 OK", 1000, 1, 100).await),
            ("refused", download("403 Forbidden", 0, 0, 0).await),
        ] {
            res.expect_err(what);
        }
        assert_eq!(
            transfer_limit(super::GRACE, 1 << 30),
            Duration::from_secs(60 + 65_536)
        );
    }

    #[test]
    fn unpacking_stops_before_a_file_that_does_not_fit() {
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a"), [1; 1000]).unwrap();
        std::fs::write(src.path().join("b"), [2; 5000]).unwrap();
        let archive = pack_dir_to_tar_gz(src.path(), &|| false).unwrap();
        let dst = tempfile::tempdir().unwrap();
        let room = |size: u64| {
            ensure!(size <= 4000, "disk full");
            Ok(())
        };
        let err = unpack_tar_gz_to_dir(&archive, dst.path(), &room).unwrap_err();
        assert_eq!(err.to_string(), "disk full");
        assert!(dst.path().join("a").exists());
        assert!(!dst.path().join("b").exists());
    }

    #[test]
    fn tar_header_holds_sizes_beyond_the_octal_limit() {
        for size in [0, 4096, (1 << 33) - 1, 1 << 33, 40 << 30] {
            let header = build_ustar_header("data.pack", size).unwrap();
            verify_tar_checksum(&header).unwrap();
            assert_eq!(parse_size_field(&header[124..136]).unwrap(), size);
        }
    }

    /// Our own requests must be signed exactly like those of `northstack::Storage`, for the same address.
    #[tokio::test]
    async fn signatures_match_northstack() {
        type Request = (Method, String, axum::http::HeaderMap, Vec<u8>);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Request>::new()));
        let log = seen.clone();
        let app = axum::Router::new().fallback(
            move |method: Method,
                  uri: axum::http::Uri,
                  headers: axum::http::HeaderMap,
                  body: axum::body::Bytes| {
                log.lock()
                    .unwrap()
                    .push((method, uri.to_string(), headers, body.to_vec()));
                async { "" }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let s3 = S3Config {
            endpoint: format!("http://{}/", listener.local_addr().unwrap()),
            bucket: "bucket".into(),
            region: "eu-north-1".into(),
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            prefix: "my backups/åäö+1".into(),
        };
        tokio::spawn(async move { axum::serve(listener, app).await });

        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"payload").unwrap();
        upload_backup_to_s3(&s3, file.path(), "p/archives/b.tar.gz", || false)
            .await
            .unwrap();
        get_object(&s3, "p/archives/b.tar.gz", GRACE).await.unwrap();
        let northstack = Storage::s3(s3.clone());
        northstack
            .put("p/archives/b.tar.gz", b"payload", "application/gzip")
            .await
            .unwrap();
        northstack.get("p/archives/b.tar.gz").await.unwrap();

        let seen = seen.lock().unwrap();
        let [our_put, our_get, put, get] = &seen[..] else {
            panic!("expected four requests")
        };
        for (ours, theirs) in [(our_put, put), (our_get, get)] {
            assert_eq!(
                (&ours.0, &ours.1, &ours.3),
                (&theirs.0, &theirs.1, &theirs.3)
            );
            for (method, uri, headers, _) in [ours, theirs] {
                let header = |name: &str| headers[name].to_str().unwrap();
                let url = format!("{}{uri}", s3.endpoint.trim_end_matches('/'));
                let expected = authorization(
                    &s3,
                    method,
                    &url.parse().unwrap(),
                    header("x-amz-date"),
                    header("x-amz-content-sha256"),
                );
                assert_eq!(header("authorization"), expected.unwrap());
            }
        }
    }
}

//! End-to-end integration tests for:
//! 1. Real S3/R2 off-site backup upload, failure handling, S3-only verification,
//!    S3-only restore (both `new_branch` and `restore_in_place` with local vault AND snapshot deleted),
//!    S3 checksum tamper rejection, and S3 object deletion using a local mock HTTP S3 server.
//! 2. Split proxy bind address (`KVIST_PROXY_HOST`/`KVIST_PROXY_PORT`) vs public URI host/port
//!    (`KVIST_PROXY_PUBLIC_HOST`/`KVIST_PROXY_PUBLIC_PORT`), including wildcard & IPv6 handling.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use kvist_db::KvistDbManager;
use kvist_proxy::BranchRouteTable;
use northstack::testing::Client;
use northstack::{ErrorCode, Realtime};
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::RwLock;

use server::db::{BackupStatus, BackupStorage};
use server::features::api_keys::types::ListApiKeysOutput;
use server::features::backups::types::{
    CreateBackupOutput, DeleteBackupOutput, ListBackupsOutput, RecoveryOutput, TestS3Output,
    VerifyBackupOutput,
};
use server::features::branches::types::{CreateBranchOutput, ListBranchesOutput};
use server::features::explorer::types::RunSqlOutput;
use server::features::projects::types::CreateProjectOutput;
use server::features::system::types::SystemOverview;
use server::ops::build_connection_info;
use server::{AppState, KvistRuntimeConfig, MIGRATOR};

#[derive(Default)]
struct MockS3State {
    objects: RwLock<BTreeMap<String, Vec<u8>>>,
    fail_puts: AtomicBool,
}

#[derive(Deserialize)]
struct ListQuery {
    prefix: Option<String>,
}

fn check_sigv4(headers: &HeaderMap) -> Result<(), (StatusCode, &'static str)> {
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !auth.starts_with("AWS4-HMAC-SHA256 ") {
        return Err((StatusCode::FORBIDDEN, "missing SigV4 Authorization header"));
    }
    if headers.get("x-amz-date").is_none() || headers.get("x-amz-content-sha256").is_none() {
        return Err((StatusCode::FORBIDDEN, "missing x-amz-* headers"));
    }
    Ok(())
}

async fn s3_list_bucket(
    State(state): State<Arc<MockS3State>>,
    AxumPath(_bucket): AxumPath<String>,
    Query(query): Query<ListQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(err) = check_sigv4(&headers) {
        return err.into_response();
    }
    let prefix = query.prefix.unwrap_or_default();
    let map = state.objects.read().await;
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">"#,
    );
    for (key, bytes) in map.iter() {
        if key.starts_with(&prefix) {
            xml.push_str(&format!(
                "<Contents><Key>{key}</Key><Size>{}</Size><LastModified>2026-12-26T00:00:00Z</LastModified></Contents>",
                bytes.len()
            ));
        }
    }
    xml.push_str("</ListBucketResult>");
    (StatusCode::OK, [("content-type", "application/xml")], xml).into_response()
}

async fn s3_put_object(
    State(state): State<Arc<MockS3State>>,
    AxumPath((_bucket, key)): AxumPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if let Err(err) = check_sigv4(&headers) {
        return err.into_response();
    }
    if state.fail_puts.load(Ordering::SeqCst) {
        return (StatusCode::INTERNAL_SERVER_ERROR, "simulated S3 outage").into_response();
    }
    state.objects.write().await.insert(key, body.to_vec());
    StatusCode::OK.into_response()
}

async fn s3_get_object(
    State(state): State<Arc<MockS3State>>,
    AxumPath((_bucket, key)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(err) = check_sigv4(&headers) {
        return err.into_response();
    }
    match state.objects.read().await.get(&key).cloned() {
        Some(bytes) => (
            StatusCode::OK,
            [("content-type", "application/gzip")],
            bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn s3_delete_object(
    State(state): State<Arc<MockS3State>>,
    AxumPath((_bucket, key)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(err) = check_sigv4(&headers) {
        return err.into_response();
    }
    state.objects.write().await.remove(&key);
    StatusCode::NO_CONTENT.into_response()
}

async fn start_mock_s3() -> (String, Arc<MockS3State>) {
    let state = Arc::new(MockS3State::default());
    let app = Router::new()
        .route("/{bucket}", get(s3_list_bucket))
        .route(
            "/{bucket}/{*key}",
            get(s3_get_object)
                .put(s3_put_object)
                .delete(s3_delete_object),
        )
        .with_state(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), state)
}

#[tokio::test]
async fn s3_backup_upload_failure_handling_and_s3_only_restore_end_to_end() {
    let (s3_endpoint, mock_s3) = start_mock_s3().await;

    let db = northstack::testing::db(&MIGRATOR).await;
    let tmp = tempfile::tempdir().unwrap();
    let kvistdb = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
    let routes = Arc::new(BranchRouteTable::new());
    let realtime = Realtime::new().allow_anonymous();

    let cfg = KvistRuntimeConfig {
        auth_required: false,
        s3_access_key_id: Some("AKIAKVISTMOCK".into()),
        s3_secret_access_key: Some("kvist-mock-secret-key".into()),
        ..KvistRuntimeConfig::default()
    };

    let state = AppState::new(
        db.pool(),
        Arc::clone(&kvistdb),
        routes,
        realtime.clone(),
        cfg,
    );
    let router = server::build_with_options(realtime, false).router(
        state,
        db.pool(),
        Duration::from_secs(30),
    );
    let client = Client::new(router);

    let proj: CreateProjectOutput = client
        .call("projects.create", &json!({ "name": "Offsite" }))
        .await
        .unwrap();
    let root_id = proj.root_branch.id;

    // Seed data on `main` before taking our S3 backup.
    let _: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": root_id,
                "sql": "CREATE TABLE items (id INT PRIMARY KEY, label TEXT); INSERT INTO items VALUES (1, 'v1-backed-up');",
                "confirmProtectedWrite": true
            }),
        )
        .await
        .unwrap();

    // Configure S3 backup policy pointing at our local mock HTTP S3 server.
    let _: serde_json::Value = client
        .call(
            "backups.updatePolicy",
            &json!({
                "projectId": proj.project.id,
                "pitrRetentionHours": 168,
                "backupRetentionDays": 30,
                "scheduleIntervalHours": 0,
                "s3Enabled": true,
                "s3Endpoint": s3_endpoint,
                "s3Bucket": "kvist-test-bucket",
                "s3Region": "us-east-1",
                "s3Prefix": "prod-backups"
            }),
        )
        .await
        .unwrap();

    let test_res: TestS3Output = client
        .call("backups.testS3", &json!({ "projectId": proj.project.id }))
        .await
        .unwrap();
    assert!(test_res.ok, "testS3 should succeed: {}", test_res.message);

    // 1. Simulate S3 upload failure (even with pinned=true) -> returns Internal (500),
    //    records unpinned Failed row with expires_at, cleans up local vault & snapshot!
    mock_s3.fail_puts.store(true, Ordering::SeqCst);
    let fail_err = client
        .call::<_, CreateBackupOutput>(
            "backups.create",
            &json!({ "projectId": proj.project.id, "name": "will-fail-s3", "pinned": true }),
        )
        .await
        .unwrap_err();
    assert_eq!(fail_err.code, ErrorCode::Internal);
    mock_s3.fail_puts.store(false, Ordering::SeqCst);

    let listed_after_fail: ListBackupsOutput = client
        .call("backups.list", &json!({ "projectId": proj.project.id }))
        .await
        .unwrap();
    assert_eq!(listed_after_fail.backups.len(), 1);
    let failed_bk = &listed_after_fail.backups[0];
    assert_eq!(failed_bk.status, BackupStatus::Failed);
    assert_eq!(failed_bk.storage_backend, BackupStorage::S3);
    assert!(failed_bk.s3_key.is_none());
    assert!(!failed_bk.pinned, "failed S3 backups must never be pinned");
    assert!(
        failed_bk.expires_at.is_some(),
        "failed S3 backups must have a bounded expiration so retention pruning cleans them up"
    );
    assert!(
        failed_bk
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("S3 backup upload failed"))
    );
    let failed_vault_dir =
        kvistdb.backup_vault_dir(&proj.project.id.to_string(), &failed_bk.id.to_string());
    assert!(
        !failed_vault_dir.exists(),
        "failed S3 backup must clean up local vault directory"
    );
    assert!(
        mock_s3.objects.read().await.is_empty(),
        "mock S3 should contain no objects after failed upload"
    );

    // 2. Real S3 upload succeeds -> records BackupStorage::S3 + s3_key and stores tar.gz in mock S3.
    let created: CreateBackupOutput = client
        .call(
            "backups.create",
            &json!({ "projectId": proj.project.id, "name": "s3-golden" }),
        )
        .await
        .unwrap();
    assert_eq!(created.backup.status, BackupStatus::Ready);
    assert_eq!(created.backup.storage_backend, BackupStorage::S3);
    let s3_key = created
        .backup
        .s3_key
        .clone()
        .expect("S3 backup must record s3_key");
    let expected_sha = created
        .backup
        .sha256
        .clone()
        .expect("S3 backup must record sha256");
    let full_mock_key = format!("prod-backups/{s3_key}");
    assert!(
        mock_s3.objects.read().await.contains_key(&full_mock_key),
        "expected uploaded object at {full_mock_key}, found keys: {:?}",
        mock_s3.objects.read().await.keys().collect::<Vec<_>>()
    );

    // Mutate `main` so we can prove restore brings back exact pre-mutation data.
    let _: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": root_id,
                "sql": "UPDATE items SET label = 'mutated-on-main' WHERE id = 1; INSERT INTO items VALUES (2, 'extra-after-backup');",
                "confirmProtectedWrite": true
            }),
        )
        .await
        .unwrap();

    // 3. Delete BOTH the local vault directory AND the local CoW snapshot (`_bk_<id>`)!
    let vault_dir =
        kvistdb.backup_vault_dir(&proj.project.id.to_string(), &created.backup.id.to_string());
    tokio::fs::remove_dir_all(&vault_dir).await.unwrap();
    kvistdb
        .delete_snapshot(
            &proj.project.id.to_string(),
            &format!("_bk_{}", created.backup.id),
        )
        .unwrap();
    assert!(!vault_dir.exists());

    // 3a. `backups.verify` works on an S3-only backup without leaving local files behind.
    let verified: VerifyBackupOutput = client
        .call("backups.verify", &json!({ "id": created.backup.id }))
        .await
        .unwrap();
    assert!(verified.valid);
    assert_eq!(verified.sha256, expected_sha);
    assert!(
        !vault_dir.exists(),
        "backups.verify should verify S3 backup in an ephemeral staging directory"
    );

    // 3b. Simulate KVIST_DATA_DIR relocation (stale archive_path in SQLite) + S3-only restore
    //     to a new branch -> must hydrate into the current canonical backup_vault_dir and cold-recover!
    sqlx::query(r#"UPDATE backups SET archive_path = $1 WHERE id = $2"#)
        .bind("/nonexistent-old-host/data/kvist/backups/stale")
        .bind(created.backup.id)
        .execute(&db.pool())
        .await
        .unwrap();

    let recovered_new: RecoveryOutput = client
        .call(
            "backups.recoverFromBackup",
            &json!({
                "backupId": created.backup.id,
                "mode": "new_branch",
                "newBranchName": "from-s3-cold"
            }),
        )
        .await
        .unwrap();
    assert!(
        vault_dir.exists(),
        "recoverFromBackup should hydrate the local backup vault into the current KVIST_DATA_DIR"
    );

    let new_branch_rows: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": recovered_new.branch.branch.id,
                "sql": "SELECT id, label FROM items ORDER BY id"
            }),
        )
        .await
        .unwrap();
    assert_eq!(new_branch_rows.result.row_count, 1);
    assert_eq!(new_branch_rows.result.rows[0][0].as_deref(), Some("1"));
    assert_eq!(
        new_branch_rows.result.rows[0][1].as_deref(),
        Some("v1-backed-up")
    );

    // 4. S3-only restore IN-PLACE even after `s3Enabled` is later toggled off in policy!
    tokio::fs::remove_dir_all(&vault_dir).await.unwrap();
    kvistdb
        .delete_snapshot(
            &proj.project.id.to_string(),
            &format!("_bk_{}", created.backup.id),
        )
        .unwrap();
    let _: serde_json::Value = client
        .call(
            "backups.updatePolicy",
            &json!({
                "projectId": proj.project.id,
                "pitrRetentionHours": 168,
                "backupRetentionDays": 30,
                "scheduleIntervalHours": 0,
                "s3Enabled": false,
                "s3Endpoint": s3_endpoint,
                "s3Bucket": "kvist-test-bucket",
                "s3Region": "us-east-1",
                "s3Prefix": "prod-backups"
            }),
        )
        .await
        .unwrap();

    // Unprotect `main` so restore_in_place is permitted.
    let _: serde_json::Value = client
        .call(
            "branches.setProtected",
            &json!({ "id": root_id, "protected": false }),
        )
        .await
        .unwrap();

    let _: RecoveryOutput = client
        .call(
            "backups.recoverFromBackup",
            &json!({
                "backupId": created.backup.id,
                "mode": "restore_in_place",
                "targetBranchId": root_id
            }),
        )
        .await
        .unwrap();

    let main_rows: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": root_id,
                "sql": "SELECT id, label FROM items ORDER BY id"
            }),
        )
        .await
        .unwrap();
    assert_eq!(main_rows.result.row_count, 1);
    assert_eq!(main_rows.result.rows[0][1].as_deref(), Some("v1-backed-up"));

    // 5. Tampering with the S3 object must fail checksum verification and NOT leave a poisoned local vault.
    tokio::fs::remove_dir_all(&vault_dir).await.unwrap();
    let original_s3_bytes = mock_s3
        .objects
        .read()
        .await
        .get(&full_mock_key)
        .unwrap()
        .clone();
    mock_s3.objects.write().await.insert(
        full_mock_key.clone(),
        b"tampered-not-a-valid-backup".to_vec(),
    );

    let tamper_err = client
        .call::<_, RecoveryOutput>(
            "backups.recoverFromBackup",
            &json!({
                "backupId": created.backup.id,
                "mode": "new_branch",
                "newBranchName": "tampered-s3"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(tamper_err.code, ErrorCode::Conflict);
    assert!(
        tamper_err.message.contains("checksum mismatch"),
        "expected checksum mismatch, got: {}",
        tamper_err.message
    );
    assert!(
        !vault_dir.exists(),
        "tampered S3 download must not be moved into local archive_path"
    );

    // Restore valid bytes and verify `backups.delete` removes the object from S3 as well.
    mock_s3
        .objects
        .write()
        .await
        .insert(full_mock_key.clone(), original_s3_bytes);
    let del: DeleteBackupOutput = client
        .call("backups.delete", &json!({ "id": created.backup.id }))
        .await
        .unwrap();
    assert!(del.deleted);
    assert!(
        !mock_s3.objects.read().await.contains_key(&full_mock_key),
        "backups.delete should delete the off-site S3 object"
    );

    // 6. S3-only cold restore of a NON-`main` branch (`feat-branch`) verifies snapshot fidelity
    //    (must recover `feat-branch`'s data, never silently falling back to `main`), and
    //    `projects.delete` cleans up remaining S3 backup objects.
    let _: serde_json::Value = client
        .call(
            "backups.updatePolicy",
            &json!({
                "projectId": proj.project.id,
                "pitrRetentionHours": 168,
                "backupRetentionDays": 30,
                "scheduleIntervalHours": 0,
                "s3Enabled": true,
                "s3Endpoint": s3_endpoint,
                "s3Bucket": "kvist-test-bucket",
                "s3Region": "us-east-1",
                "s3Prefix": "prod-backups"
            }),
        )
        .await
        .unwrap();

    let feat: CreateBranchOutput = client
        .call(
            "branches.create",
            &json!({ "projectId": proj.project.id, "name": "feat-branch" }),
        )
        .await
        .unwrap();
    let _: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": feat.branch.branch.id,
                "sql": "UPDATE items SET label = 'only-on-feat-branch' WHERE id = 1;"
            }),
        )
        .await
        .unwrap();

    let feat_bk: CreateBackupOutput = client
        .call(
            "backups.create",
            &json!({
                "projectId": proj.project.id,
                "branchId": feat.branch.branch.id,
                "name": "feat-s3-backup"
            }),
        )
        .await
        .unwrap();
    let feat_s3_key = format!("prod-backups/{}", feat_bk.backup.s3_key.as_deref().unwrap());
    assert!(mock_s3.objects.read().await.contains_key(&feat_s3_key));

    let feat_vault =
        kvistdb.backup_vault_dir(&proj.project.id.to_string(), &feat_bk.backup.id.to_string());
    tokio::fs::remove_dir_all(&feat_vault).await.unwrap();
    kvistdb
        .delete_snapshot(
            &proj.project.id.to_string(),
            &format!("_bk_{}", feat_bk.backup.id),
        )
        .unwrap();

    let feat_restored: RecoveryOutput = client
        .call(
            "backups.recoverFromBackup",
            &json!({
                "backupId": feat_bk.backup.id,
                "mode": "new_branch",
                "newBranchName": "feat-from-s3"
            }),
        )
        .await
        .unwrap();
    let feat_rows: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": feat_restored.branch.branch.id,
                "sql": "SELECT label FROM items WHERE id = 1"
            }),
        )
        .await
        .unwrap();
    assert_eq!(feat_rows.result.row_count, 1);
    assert_eq!(
        feat_rows.result.rows[0][0].as_deref(),
        Some("only-on-feat-branch")
    );

    // Deleting the project must also clean up its off-site S3 backup objects.
    let _: serde_json::Value = client
        .call("projects.delete", &json!({ "id": proj.project.id }))
        .await
        .unwrap();
    assert!(
        !mock_s3.objects.read().await.contains_key(&feat_s3_key),
        "projects.delete should clean up off-site S3 backups"
    );

    kvistdb.shutdown_all().await;
}

#[tokio::test]
async fn s3_backup_rejects_missing_credentials_cleanly() {
    let db = northstack::testing::db(&MIGRATOR).await;
    let tmp = tempfile::tempdir().unwrap();
    let kvistdb = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
    let routes = Arc::new(BranchRouteTable::new());
    let realtime = Realtime::new().allow_anonymous();

    let cfg = KvistRuntimeConfig {
        auth_required: false,
        s3_access_key_id: None,
        s3_secret_access_key: None,
        ..KvistRuntimeConfig::default()
    };

    let state = AppState::new(
        db.pool(),
        Arc::clone(&kvistdb),
        routes,
        realtime.clone(),
        cfg,
    );
    let router = server::build_with_options(realtime, false).router(
        state,
        db.pool(),
        Duration::from_secs(30),
    );
    let client = Client::new(router);

    let proj: CreateProjectOutput = client
        .call("projects.create", &json!({ "name": "NoCreds" }))
        .await
        .unwrap();

    let _: serde_json::Value = client
        .call(
            "backups.updatePolicy",
            &json!({
                "projectId": proj.project.id,
                "pitrRetentionHours": 24,
                "backupRetentionDays": 7,
                "scheduleIntervalHours": 0,
                "s3Enabled": true,
                "s3Endpoint": "http://127.0.0.1:9999",
                "s3Bucket": "my-bucket",
                "s3Region": "auto",
                "s3Prefix": "kvist"
            }),
        )
        .await
        .unwrap();

    let err = client
        .call::<_, CreateBackupOutput>(
            "backups.create",
            &json!({ "projectId": proj.project.id, "name": "missing-creds" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::BadRequest);
    assert!(
        err.message.contains("KVIST_S3_ACCESS_KEY_ID"),
        "expected missing access key guidance, got: {}",
        err.message
    );

    kvistdb.shutdown_all().await;
}

#[tokio::test]
async fn proxy_bind_vs_public_host_and_port_uris_and_api_keys_flag() {
    // 1. Unit checks for wildcard fallback, explicit public host/port, and IPv6 formatting
    let default_cfg = KvistRuntimeConfig {
        proxy_host: "127.0.0.1".into(),
        proxy_port: 54320,
        proxy_public_host: None,
        proxy_public_port: None,
        ..KvistRuntimeConfig::default()
    };
    assert_eq!(
        default_cfg.proxy_bind_addr().unwrap(),
        "127.0.0.1:54320".parse().unwrap()
    );
    assert_eq!(default_cfg.effective_proxy_public_host(), "127.0.0.1");
    assert_eq!(default_cfg.effective_proxy_public_port(), 54320);

    let wildcard_v4 = KvistRuntimeConfig {
        proxy_host: "0.0.0.0".into(),
        proxy_port: 54320,
        proxy_public_host: None,
        proxy_public_port: None,
        ..KvistRuntimeConfig::default()
    };
    assert_eq!(
        wildcard_v4.proxy_bind_addr().unwrap(),
        "0.0.0.0:54320".parse().unwrap()
    );
    assert_eq!(wildcard_v4.effective_proxy_public_host(), "localhost");
    let info_v4 = build_connection_info(
        &wildcard_v4,
        "default",
        "main",
        "postgres",
        true,
        Some("pw".into()),
        1,
    );
    assert_eq!(info_v4.proxy_host, "localhost");
    assert!(info_v4.uri.contains("@localhost:54320/postgres"));
    assert!(!info_v4.uri.contains("0.0.0.0"));

    let wildcard_v6 = KvistRuntimeConfig {
        proxy_host: "::".into(),
        proxy_port: 54320,
        proxy_public_host: None,
        proxy_public_port: None,
        ..KvistRuntimeConfig::default()
    };
    assert_eq!(
        wildcard_v6.proxy_bind_addr().unwrap(),
        "[::]:54320".parse().unwrap()
    );
    assert_eq!(wildcard_v6.effective_proxy_public_host(), "localhost");

    let explicit_v6 = KvistRuntimeConfig {
        proxy_host: "::".into(),
        proxy_port: 54320,
        proxy_public_host: Some("[::1]".into()),
        proxy_public_port: Some(5432),
        ..KvistRuntimeConfig::default()
    };
    assert_eq!(explicit_v6.effective_proxy_public_host(), "::1");
    let info_v6 = build_connection_info(
        &explicit_v6,
        "default",
        "main",
        "postgres",
        true,
        Some("pw".into()),
        1,
    );
    assert_eq!(info_v6.proxy_host, "::1");
    assert!(info_v6.uri.contains("@[::1]:5432/postgres"));

    let zero_public_port = KvistRuntimeConfig {
        proxy_host: "0.0.0.0".into(),
        proxy_port: 54320,
        proxy_public_host: Some("db.example.com".into()),
        proxy_public_port: Some(0),
        ..KvistRuntimeConfig::default()
    };
    assert_eq!(zero_public_port.effective_proxy_public_port(), 54320);

    let dns_in_bind = KvistRuntimeConfig {
        proxy_host: "db.example.com".into(),
        proxy_port: 54320,
        ..KvistRuntimeConfig::default()
    };
    assert!(dns_in_bind.proxy_bind_addr().is_err());

    // 2. End-to-end RPC check: Docker/K8s config (`0.0.0.0:54320` bind, `db.acme.internal:5432` public)
    let db = northstack::testing::db(&MIGRATOR).await;
    let tmp = tempfile::tempdir().unwrap();
    let kvistdb = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
    let routes = Arc::new(BranchRouteTable::new());
    let realtime = Realtime::new().allow_anonymous();

    let cfg = KvistRuntimeConfig {
        auth_required: false,
        allow_open_api: false,
        proxy_host: "0.0.0.0".into(),
        proxy_port: 54320,
        proxy_public_host: Some("db.acme.internal".into()),
        proxy_public_port: Some(5432),
        ..KvistRuntimeConfig::default()
    };
    assert_eq!(
        cfg.proxy_bind_addr().unwrap(),
        "0.0.0.0:54320".parse().unwrap()
    );

    let state = AppState::new(
        db.pool(),
        Arc::clone(&kvistdb),
        routes,
        realtime.clone(),
        cfg,
    );
    let router = server::build_with_options(realtime, false).router(
        state,
        db.pool(),
        Duration::from_secs(30),
    );
    let client = Client::new(router);

    let proj: CreateProjectOutput = client
        .call("projects.create", &json!({ "name": "Docker" }))
        .await
        .unwrap();

    // Connection URIs from branches.list use public host & port, not 0.0.0.0!
    let overview: SystemOverview = client.call("system.overview", &()).await.unwrap();
    assert_eq!(overview.proxy_host, "db.acme.internal");
    assert_eq!(overview.proxy_port, 5432);
    assert_eq!(overview.proxy_bind_host, "0.0.0.0");
    assert_eq!(overview.proxy_bind_port, 54320);

    let branches: ListBranchesOutput = client
        .call("branches.list", &json!({ "projectId": proj.project.id }))
        .await
        .unwrap();
    let root_view = branches
        .branches
        .iter()
        .find(|b| b.branch.id == proj.root_branch.id)
        .expect("root branch view");
    assert_eq!(root_view.connection.proxy_host, "db.acme.internal");
    assert_eq!(root_view.connection.proxy_port, 5432);
    assert!(
        root_view.connection.uri.contains("@db.acme.internal:5432/"),
        "branch URI should use public host/port, got: {}",
        root_view.connection.uri
    );
    assert!(
        root_view
            .connection
            .neon_uri
            .contains("@db.acme.internal:5432/"),
        "neon URI should use public host/port, got: {}",
        root_view.connection.neon_uri
    );
    assert!(!root_view.connection.uri.contains("0.0.0.0"));

    let keys: ListApiKeysOutput = client.call("apiKeys.list", &()).await.unwrap();
    assert!(!keys.allow_open_api);

    kvistdb.shutdown_all().await;
}

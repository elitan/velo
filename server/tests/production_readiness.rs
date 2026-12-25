//! End-to-end production-readiness integration tests covering:
//! - Dashboard/RPC authentication, first-run admin bootstrap, fail-closed REST API
//! - Protected-branch SQL write guardrails, audit logging, and SQL row-limit truncation
//! - Per-branch crash-safe durability (`fsync=on`)
//! - Backup SHA-256 checksum integrity verification & tamper rejection
//! - Prometheus `/metrics` auth & exposition + `/api/v1/health`
//! - Orphan slot/snapshot garbage collection
//! - HMAC-SHA256 signed alert webhook delivery

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use hmac::{Hmac, Mac};
use northstack::testing::Client;
use northstack::{ErrorCode, Realtime};
use serde_json::json;
use sha2::Sha256;
use tokio::net::TcpListener;
use tower::ServiceExt;
use kvist_engine::{EngineConfig, MAX_SQL_ROWS, OrphanGcReport, KvistEngine};
use kvist_proxy::BranchRouteTable;

use server::alerts::{AlertSeverity, send_alert};
use server::features::backups::types::{CreateBackupOutput, RecoveryOutput, VerifyBackupOutput};
use server::features::branches::types::{BranchView, CreateBranchOutput};
use server::features::explorer::types::RunSqlOutput;
use server::features::projects::types::CreateProjectOutput;
use server::features::system::types::{
    AuthStatusOutput, ListAuditLogsOutput, SetupAdminOutput, SystemOverview,
};
use server::{AppState, MIGRATOR, KvistRuntimeConfig};

#[tokio::test]
async fn auth_fail_closed_guardrails_durability_checksums_metrics_and_gc() {
    let db = northstack::testing::db(&MIGRATOR).await;
    let tmp = tempfile::tempdir().unwrap();
    let engine = Arc::new(KvistEngine::new(EngineConfig::new(tmp.path())).unwrap());
    let routes = Arc::new(BranchRouteTable::new());
    let realtime = Realtime::new();

    let cfg = KvistRuntimeConfig {
        auth_required: true,
        allow_open_api: false,
        metrics_token: Some("prom-secret-token".into()),
        ..KvistRuntimeConfig::default()
    };

    let state = AppState::new(
        db.pool(),
        Arc::clone(&engine),
        routes,
        realtime.clone(),
        cfg,
    );
    let router = server::build_with_options(realtime, false).router(
        state,
        db.pool(),
        Duration::from_secs(30),
    );
    let client = Client::new(router.clone());

    // 1. Unauthenticated RPC is rejected with 401 UNAUTHORIZED
    let err = client
        .call::<_, serde_json::Value>("projects.list", &())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Unauthorized);

    // 2. REST API fails CLOSED with 401 even when zero API keys exist
    let rest_unauth = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/branches")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rest_unauth.status(), StatusCode::UNAUTHORIZED);

    // 3. Prometheus /metrics requires auth when auth_required = true
    let metrics_unauth = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(metrics_unauth.status(), StatusCode::UNAUTHORIZED);

    // 4. Public authStatus reports first-run state -> setupAdmin creates initial admin -> second call fails 403
    let status: AuthStatusOutput = client.call("system.authStatus", &()).await.unwrap();
    assert!(status.auth_required);
    assert!(!status.has_users);
    assert!(!status.signed_in);

    let admin: SetupAdminOutput = client
        .call(
            "system.setupAdmin",
            &json!({
                "email": "admin@kvist.dev",
                "password": "super-secret-password",
                "name": "Kvist Admin"
            }),
        )
        .await
        .unwrap();
    assert_eq!(admin.email, "admin@kvist.dev");

    let second_admin_err = client
        .call::<_, SetupAdminOutput>(
            "system.setupAdmin",
            &json!({
                "email": "attacker@kvist.dev",
                "password": "super-secret-password"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(second_admin_err.code, ErrorCode::Forbidden);

    // 5. Log in -> authenticated RPC calls succeed!
    let _: serde_json::Value = client
        .call(
            "auth.login",
            &json!({
                "email": "admin@kvist.dev",
                "password": "super-secret-password"
            }),
        )
        .await
        .unwrap();

    let authed_status: AuthStatusOutput = client.call("system.authStatus", &()).await.unwrap();
    assert!(authed_status.signed_in);
    assert_eq!(authed_status.user_email.as_deref(), Some("admin@kvist.dev"));

    let proj: CreateProjectOutput = client
        .call("projects.create", &json!({ "name": "Prod" }))
        .await
        .unwrap();
    let root_id = proj.root_branch.id;

    // 6. Protected branch write guard + audit trail + SQL row truncation
    let _: BranchView = client
        .call(
            "branches.setProtected",
            &json!({ "id": root_id, "protected": true }),
        )
        .await
        .unwrap();

    // Read-only SELECT succeeds without confirmation
    let ro: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({ "branchId": root_id, "sql": "SELECT 1 AS ok" }),
        )
        .await
        .unwrap();
    assert_eq!(ro.result.row_count, 1);
    assert!(!ro.result.truncated);

    // Mutating SQL on protected branch is blocked without confirmProtectedWrite
    let blocked = client
        .call::<_, RunSqlOutput>(
            "explorer.runSql",
            &json!({ "branchId": root_id, "sql": "CREATE TABLE guarded (id INT)" }),
        )
        .await
        .unwrap_err();
    assert_eq!(blocked.code, ErrorCode::Forbidden);

    // Same query with confirmProtectedWrite=true succeeds and is audited
    let _: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": root_id,
                "sql": "CREATE TABLE guarded (id INT)",
                "confirmProtectedWrite": true
            }),
        )
        .await
        .unwrap();

    // Large result set is capped at MAX_SQL_ROWS and sets truncated=true
    let capped: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": root_id,
                "sql": format!("SELECT generate_series(1, {}) AS n", MAX_SQL_ROWS + 200)
            }),
        )
        .await
        .unwrap();
    assert_eq!(capped.result.row_count, MAX_SQL_ROWS);
    assert!(capped.result.truncated);

    // 7. Per-branch durability: durable=true -> fsync=on; default child -> fsync=off -> setDurable(true) -> fsync=on
    let durable_branch: CreateBranchOutput = client
        .call(
            "branches.create",
            &json!({
                "projectId": proj.project.id,
                "name": "staging",
                "durable": true
            }),
        )
        .await
        .unwrap();
    assert!(durable_branch.branch.branch.durable);
    let fsync_staging: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({ "branchId": durable_branch.branch.branch.id, "sql": "SHOW fsync" }),
        )
        .await
        .unwrap();
    assert_eq!(fsync_staging.result.rows[0][0].as_deref(), Some("on"));

    let fast_branch: CreateBranchOutput = client
        .call(
            "branches.create",
            &json!({
                "projectId": proj.project.id,
                "name": "preview"
            }),
        )
        .await
        .unwrap();
    assert!(!fast_branch.branch.branch.durable);
    let fsync_preview_before: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({ "branchId": fast_branch.branch.branch.id, "sql": "SHOW fsync" }),
        )
        .await
        .unwrap();
    assert_eq!(
        fsync_preview_before.result.rows[0][0].as_deref(),
        Some("off")
    );

    let upgraded: BranchView = client
        .call(
            "branches.setDurable",
            &json!({ "id": fast_branch.branch.branch.id, "durable": true }),
        )
        .await
        .unwrap();
    assert!(upgraded.branch.durable);
    let fsync_preview_after: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({ "branchId": fast_branch.branch.branch.id, "sql": "SHOW fsync" }),
        )
        .await
        .unwrap();
    assert_eq!(fsync_preview_after.result.rows[0][0].as_deref(), Some("on"));

    // 8. Backup SHA-256 checksum recorded, verified, and tamper-checked on restore
    let created_bk: CreateBackupOutput = client
        .call(
            "backups.create",
            &json!({ "projectId": proj.project.id, "name": "checksum-test" }),
        )
        .await
        .unwrap();
    let sha = created_bk
        .backup
        .sha256
        .as_deref()
        .expect("backup should record sha256");
    assert_eq!(sha.len(), 64);

    let verified: VerifyBackupOutput = client
        .call("backups.verify", &json!({ "id": created_bk.backup.id }))
        .await
        .unwrap();
    assert!(verified.valid);
    assert_eq!(verified.sha256, sha);

    // Tamper with archive on disk -> verify returns valid=false and restore fails cleanly!
    let archive_path = engine.backup_archive_path(
        &proj.project.id.to_string(),
        &created_bk.backup.id.to_string(),
    );
    let mut bytes = tokio::fs::read(&archive_path).await.unwrap();
    bytes[0] ^= 0xff;
    tokio::fs::write(&archive_path, &bytes).await.unwrap();

    let tampered: VerifyBackupOutput = client
        .call("backups.verify", &json!({ "id": created_bk.backup.id }))
        .await
        .unwrap();
    assert!(!tampered.valid);

    let tamper_restore_err = client
        .call::<_, RecoveryOutput>(
            "backups.recoverFromBackup",
            &json!({
                "backupId": created_bk.backup.id,
                "mode": "new_branch",
                "newBranchName": "should-fail"
            }),
        )
        .await
        .unwrap_err();
    assert!(
        tamper_restore_err.message.contains("checksum mismatch"),
        "expected checksum mismatch error, got: {}",
        tamper_restore_err.message
    );

    // 9. Orphan storage GC removes unreferenced slots & snapshots without touching live ones
    let orphan_slot = engine.slot_dir_path("orphan-slot-test");
    let orphan_snap = engine.data_dir().join("snapshots").join("orphan-snap-test");
    tokio::fs::create_dir_all(&orphan_slot).await.unwrap();
    tokio::fs::create_dir_all(&orphan_snap).await.unwrap();
    tokio::fs::write(orphan_slot.join("junk.bin"), b"12345678")
        .await
        .unwrap();

    let gc: OrphanGcReport = client.call("system.gcOrphans", &()).await.unwrap();
    assert_eq!(gc.removed_slots, 1);
    assert_eq!(gc.removed_snapshots, 1);
    assert!(!orphan_slot.exists());
    assert!(!orphan_snap.exists());

    // 10. System overview, audit logs, Prometheus /metrics, and /api/v1/health
    let overview: SystemOverview = client.call("system.overview", &()).await.unwrap();
    assert!(overview.auth_required);
    assert!(overview.disk_available_bytes.is_some());

    let audit: ListAuditLogsOutput = client
        .call("system.auditLogs", &json!({ "limit": 50 }))
        .await
        .unwrap();
    assert!(
        audit
            .logs
            .iter()
            .any(|l| l.action == "explorer.sql_protected"),
        "expected explorer.sql_protected audit entry"
    );
    assert!(
        audit.logs.iter().any(|l| l.action == "auth.setup_admin"),
        "expected auth.setup_admin audit entry"
    );

    let metrics_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header("authorization", "Bearer prom-secret-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(metrics_resp.status(), StatusCode::OK);
    let metrics_body = axum::body::to_bytes(metrics_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let metrics_text = String::from_utf8_lossy(&metrics_body);
    assert!(metrics_text.contains("kvist_branches_total{state=\"running\"}"));
    assert!(metrics_text.contains("kvist_disk_available_bytes"));

    let health_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_resp.status(), StatusCode::OK);

    engine.shutdown_all().await;
}

#[tokio::test]
async fn alert_webhook_delivers_signed_hmac_payload() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (tx, rx) = tokio::sync::oneshot::channel::<(String, Vec<u8>)>();
    let tx = Arc::new(tokio::sync::Mutex::new(Some(tx)));

    let app = axum::Router::new().route(
        "/hook",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let tx = Arc::clone(&tx);
                async move {
                    let sig = headers
                        .get("x-kvist-signature-256")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    if let Some(sender) = tx.lock().await.take() {
                        let _ = sender.send((sig, body.to_vec()));
                    }
                    StatusCode::OK
                }
            },
        ),
    );

    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let cfg = KvistRuntimeConfig {
        alert_webhook_url: Some(format!("http://{addr}/hook")),
        alert_webhook_secret: Some("webhook-signing-secret".into()),
        ..KvistRuntimeConfig::default()
    };

    send_alert(
        &cfg,
        AlertSeverity::Critical,
        "backup.scheduled_failed",
        "Test alert message",
        json!({ "project": "prod" }),
    )
    .await;

    let (sig_header, body) = tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .expect("timed out waiting for alert webhook")
        .unwrap();

    let mut mac = Hmac::<Sha256>::new_from_slice(b"webhook-signing-secret").unwrap();
    mac.update(&body);
    let expected = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
    assert_eq!(sig_header, expected);

    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["event"], "backup.scheduled_failed");
    assert_eq!(parsed["severity"], "critical");
    assert_eq!(parsed["metadata"]["project"], "prod");
}

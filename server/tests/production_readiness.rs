//! End-to-end production-readiness integration tests on native KvistDB covering:
//! - Dashboard/RPC authentication, first-run admin bootstrap, fail-closed REST API
//! - Protected-branch SQL write guardrails, audit logging, and SQL row-limit truncation
//! - Backup SHA-256 checksum integrity verification & tamper rejection
//! - Prometheus `/metrics` auth & exposition + `/api/v1/health`
//! - HMAC-SHA256 signed alert webhook delivery

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use kvist_db::{KvistDbManager, MAX_SQL_ROWS, OrphanGcReport};
use kvist_proxy::BranchRouteTable;
use northstack::testing::Client;
use northstack::{ErrorCode, Realtime};
use serde_json::json;
use sha2::Sha256;
use tokio::net::TcpListener;
use tower::ServiceExt;

use server::alerts::{AlertSeverity, send_alert};
use server::features::backups::types::{CreateBackupOutput, RecoveryOutput, VerifyBackupOutput};
use server::features::branches::types::BranchView;
use server::features::explorer::types::RunSqlOutput;
use server::features::projects::types::CreateProjectOutput;
use server::features::system::types::{
    AuthStatusOutput, ListAuditLogsOutput, SetupAdminOutput, SystemOverview,
};
use server::{AppState, KvistRuntimeConfig, MIGRATOR};

#[tokio::test]
async fn auth_fail_closed_guardrails_checksums_metrics_and_gc() {
    let db = northstack::testing::db(&MIGRATOR).await;
    let tmp = tempfile::tempdir().unwrap();
    let kvistdb = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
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

    // 4. Public authStatus -> setupAdmin -> second call fails 403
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

    let ro: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({ "branchId": root_id, "sql": "SELECT 1 AS ok" }),
        )
        .await
        .unwrap();
    assert_eq!(ro.result.row_count, 1);
    assert!(!ro.result.truncated);

    let blocked = client
        .call::<_, RunSqlOutput>(
            "explorer.runSql",
            &json!({ "branchId": root_id, "sql": "CREATE TABLE guarded (id INT)" }),
        )
        .await
        .unwrap_err();
    assert_eq!(blocked.code, ErrorCode::Forbidden);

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

    let capped: RunSqlOutput = client
        .call(
            "explorer.runSql",
            &json!({
                "branchId": root_id,
                "sql": format!("SELECT i AS n FROM generate_series(1, {}) AS i", MAX_SQL_ROWS + 200)
            }),
        )
        .await
        .unwrap();
    assert_eq!(capped.result.row_count, MAX_SQL_ROWS);
    assert!(capped.result.truncated);

    // 7. Backup SHA-256 checksum recorded, verified, and tamper-checked on restore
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

    // Tamper with a file inside the vault directory -> verify returns valid=false and restore fails!
    let vault_dir = kvistdb.backup_vault_dir(
        &proj.project.id.to_string(),
        &created_bk.backup.id.to_string(),
    );
    tokio::fs::write(vault_dir.join("tampered.bin"), b"corrupted")
        .await
        .unwrap();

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

    // 8. Orphan GC RPC works cleanly on KvistDB
    let gc: OrphanGcReport = client.call("system.gcOrphans", &()).await.unwrap();
    assert_eq!(gc.removed_slots, 0);

    // 9. System overview, audit logs, Prometheus /metrics, and /api/v1/health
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

    kvistdb.shutdown_all().await;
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

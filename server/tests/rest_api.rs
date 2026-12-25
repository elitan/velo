//! Integration tests for Kvist's public `/api/v1/*` REST API and Bearer API key auth.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use kvist_db::KvistDbManager;
use kvist_proxy::BranchRouteTable;
use northstack::Realtime;
use northstack::testing::Client;
use serde_json::json;
use tower::ServiceExt;

use server::features::api_keys::types::CreateApiKeyOutput;
use server::features::projects::types::CreateProjectOutput;
use server::{AppState, KvistRuntimeConfig, MIGRATOR};

#[tokio::test]
async fn rest_api_enforces_bearer_keys_and_manages_branches() {
    let db = northstack::testing::db(&MIGRATOR).await;
    let tmp = tempfile::tempdir().unwrap();
    let kvistdb = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
    let routes = Arc::new(BranchRouteTable::new());
    let realtime = Realtime::new().allow_anonymous();
    let state = AppState::new(
        db.pool(),
        Arc::clone(&kvistdb),
        routes,
        realtime.clone(),
        KvistRuntimeConfig::default(),
    );
    let router =
        server::build_with_realtime(realtime).router(state, db.pool(), Duration::from_secs(30));
    let rpc = Client::new(router.clone());

    // Create initial project via RPC
    let _proj: CreateProjectOutput = rpc
        .call("projects.create", &json!({ "name": "Prod" }))
        .await
        .unwrap();

    // OpenAPI spec is always readable
    let spec_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(spec_resp.status(), StatusCode::OK);

    // Create an API key -> REST API now enforces Bearer auth!
    let key: CreateApiKeyOutput = rpc
        .call("apiKeys.create", &json!({ "name": "CI Runner" }))
        .await
        .unwrap();

    let unauth = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/branches")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Unknown parent returns 404 instead of silently branching from root
    let bad_parent = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/branches")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", key.token))
                .body(Body::from(r#"{"name":"pr-bad","parent":"does-not-exist"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_parent.status(), StatusCode::NOT_FOUND);

    // Authenticated POST /api/v1/branches creates a branch!
    let created = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/branches")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", key.token))
                .body(Body::from(r#"{"name":"pr-99","ttlHours":2}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);

    // Authenticated GET /api/v1/branches/pr-99?project=prod finds it (and ?project=unknown returns 404)
    let fetched = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/branches/pr-99?project=prod")
                .header("authorization", format!("Bearer {}", key.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fetched.status(), StatusCode::OK);

    // Native KvistDB metrics & schema-diff over REST
    let metrics_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/branches/pr-99/metrics?project=prod")
                .header("authorization", format!("Bearer {}", key.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(metrics_resp.status(), StatusCode::OK);

    let diff_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/branches/pr-99/schema-diff?project=prod")
                .header("authorization", format!("Bearer {}", key.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(diff_resp.status(), StatusCode::OK);

    let wrong_project = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/branches/pr-99?project=nope")
                .header("authorization", format!("Bearer {}", key.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_project.status(), StatusCode::NOT_FOUND);

    // Authenticated DELETE /api/v1/branches/pr-99 removes it
    let deleted = router
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/branches/pr-99")
                .header("authorization", format!("Bearer {}", key.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);

    // Revoking key rejects subsequent requests
    let _: serde_json::Value = rpc
        .call("apiKeys.revoke", &json!({ "id": key.key.id }))
        .await
        .unwrap();
    let _key2: CreateApiKeyOutput = rpc
        .call("apiKeys.create", &json!({ "name": "Backup Key" }))
        .await
        .unwrap();
    let rejected = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/branches")
                .header("authorization", format!("Bearer {}", key.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);

    kvistdb.shutdown_all().await;
}

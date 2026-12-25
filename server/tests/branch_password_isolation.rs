//! End-to-end integration tests for per-branch SCRAM-SHA-256 database passwords, strict branch
//! isolation, password rotation, and delete/recreate credential + session invalidation across the
//! full Kvist server (`server/` + `kvist-proxy` + `kvist-db` + `kvist-wire`).

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use kvist_db::KvistDbManager;
use kvist_proxy::{BranchLifecycleController, BranchRouteTable, ProxyConfig, ProxyServer};
use northstack::Realtime;
use northstack::testing::Client;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_postgres::{AsyncMessage, NoTls};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use server::controller::ControlPlaneLifecycleController;
use server::db::BranchEventType;
use server::features::api_keys::types::CreateApiKeyOutput;
use server::features::branches::types::{
    BranchView, CreateBranchOutput, ListEventsOutput, ResetBranchOutput, RotateBranchPasswordOutput,
};
use server::features::explorer::types::RunSqlOutput;
use server::features::projects::types::CreateProjectOutput;
use server::features::system::types::{ListAuditLogsOutput, SystemOverview};
use server::ops::BranchConnectionInfo;
use server::{AppState, KvistRuntimeConfig, MIGRATOR};

async fn pg_connect(url: &str) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
    let (client, conn) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(conn);
    Ok(client)
}

async fn pg_query_text(client: &tokio_postgres::Client, sql: &str) -> String {
    client
        .query_one(sql, &[])
        .await
        .unwrap()
        .get::<_, String>(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn per_branch_password_isolation_rotation_and_recreate_invalidation() {
    let tmp = tempfile::tempdir().unwrap();
    let test_db = northstack::testing::db(&MIGRATOR).await;
    let kvistdb = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
    let routes = Arc::new(BranchRouteTable::new());
    let realtime = Realtime::new().allow_anonymous();

    // Bind a real single-port PostgreSQL wire proxy on an ephemeral port
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_port = proxy_addr.port();

    let cfg = KvistRuntimeConfig {
        proxy_host: "127.0.0.1".into(),
        proxy_port,
        auth_required: false,
        db_auth_disabled: false,
        ..KvistRuntimeConfig::default()
    };

    let state = AppState::new(
        test_db.pool(),
        Arc::clone(&kvistdb),
        Arc::clone(&routes),
        realtime.clone(),
        cfg,
    );

    let lifecycle: Arc<dyn BranchLifecycleController> = Arc::new(ControlPlaneLifecycleController {
        db: test_db.pool(),
        kvistdb: Arc::clone(&kvistdb),
        realtime: realtime.clone(),
    });
    let proxy_shutdown = CancellationToken::new();
    let proxy_server = ProxyServer::new(
        ProxyConfig {
            bind_addr: proxy_addr,
            freeze_after: None,
            stop_after: None,
            idle_check_interval: Duration::from_secs(60),
            require_branch_auth: true,
            ..ProxyConfig::default()
        },
        Arc::clone(&routes),
        lifecycle,
    );
    let ps = proxy_shutdown.clone();
    tokio::spawn(async move {
        let _ = proxy_server.serve_listener(proxy_listener, ps).await;
    });

    let router = server::build_with_realtime(realtime).router(
        state,
        test_db.pool(),
        Duration::from_secs(30),
    );
    let rpc = Client::new(router.clone());

    // 1. System overview confirms per-branch passwords are active
    let ov: SystemOverview = rpc.call("system.overview", &()).await.unwrap();
    assert!(ov.postgres_password_required);

    // 2. Create two projects + branches (`main`, `agent-a`, `agent-b` in Alpha; `main` in Beta)
    let alpha: CreateProjectOutput = rpc
        .call("projects.create", &json!({ "name": "Alpha" }))
        .await
        .unwrap();
    let beta: CreateProjectOutput = rpc
        .call("projects.create", &json!({ "name": "Beta" }))
        .await
        .unwrap();

    // Check file permissions on disk (0700 dir, 0600 secret)
    #[cfg(unix)]
    {
        let pdir = kvistdb.project_dir(&alpha.project.id.to_string());
        let dir_mode = std::fs::metadata(&pdir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let secret_mode = std::fs::metadata(pdir.join("kvistdb.secret"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(secret_mode, 0o600);
        for fname in ["kvist.data", "kvist.wal"] {
            let fpath = pdir.join(fname);
            if fpath.exists() {
                let fmode = std::fs::metadata(&fpath).unwrap().permissions().mode() & 0o777;
                assert_eq!(
                    fmode,
                    0o600,
                    "{} should be 0600 on first start",
                    fpath.display()
                );
            }
        }
    }

    let alpha_main_pw = alpha
        .connection
        .password
        .clone()
        .expect("alpha main password");
    let beta_main_pw = beta
        .connection
        .password
        .clone()
        .expect("beta main password");
    assert_ne!(alpha_main_pw, beta_main_pw);

    // Seed sentinel data on Alpha main & Beta main through the proxy using each branch's URI
    let alpha_main_pg = pg_connect(&alpha.connection.uri).await.unwrap();
    alpha_main_pg
        .batch_execute(
            "CREATE TABLE secret_box (id INT PRIMARY KEY, label TEXT NOT NULL);
             INSERT INTO secret_box VALUES (1, 'alpha-main');",
        )
        .await
        .unwrap();

    let beta_main_pg = pg_connect(&beta.connection.uri).await.unwrap();
    beta_main_pg
        .batch_execute(
            "CREATE TABLE secret_box (id INT PRIMARY KEY, label TEXT NOT NULL);
             INSERT INTO secret_box VALUES (1, 'beta-main');",
        )
        .await
        .unwrap();

    // Create `agent-a` and `agent-b` in Alpha
    let agent_a: CreateBranchOutput = rpc
        .call(
            "branches.create",
            &json!({ "projectId": alpha.project.id, "name": "agent-a" }),
        )
        .await
        .unwrap();
    let agent_b: CreateBranchOutput = rpc
        .call(
            "branches.create",
            &json!({ "projectId": alpha.project.id, "name": "agent-b" }),
        )
        .await
        .unwrap();

    let pw_a = agent_a
        .branch
        .connection
        .password
        .clone()
        .expect("agent-a password");
    let pw_b = agent_b
        .branch
        .connection
        .password
        .clone()
        .expect("agent-b password");
    assert_ne!(pw_a, alpha_main_pw);
    assert_ne!(pw_b, alpha_main_pw);
    assert_ne!(pw_a, pw_b);

    // Mutate `agent-a` and `agent-b` independently via their copyable URIs (both standard & Neon)
    let pg_a = pg_connect(&agent_a.branch.connection.uri).await.unwrap();
    pg_a.batch_execute("UPDATE secret_box SET label = 'from-agent-a' WHERE id = 1;")
        .await
        .unwrap();
    let pg_a_neon = pg_connect(&agent_a.branch.connection.neon_uri)
        .await
        .unwrap();
    assert_eq!(
        pg_query_text(&pg_a_neon, "SELECT label FROM secret_box WHERE id = 1").await,
        "from-agent-a"
    );

    let pg_b = pg_connect(&agent_b.branch.connection.uri).await.unwrap();
    pg_b.batch_execute("UPDATE secret_box SET label = 'from-agent-b' WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(
        pg_query_text(&pg_b, "SELECT label FROM secret_box WHERE id = 1").await,
        "from-agent-b"
    );
    assert_eq!(
        pg_query_text(&alpha_main_pg, "SELECT label FROM secret_box WHERE id = 1").await,
        "alpha-main"
    );

    // 3. Strict branch isolation: `agent-a`'s password CANNOT reach `main`, `agent-b`, Beta, or enumerate missing branches!
    for forbidden_url in [
        // Default route (-> alpha main)
        format!("postgresql://postgres:{pw_a}@127.0.0.1:{proxy_port}/postgres?sslmode=disable"),
        // Explicit @main and @alpha/main
        format!(
            "postgresql://postgres%40main:{pw_a}@127.0.0.1:{proxy_port}/postgres?sslmode=disable"
        ),
        format!(
            "postgresql://postgres%40alpha%2Fmain:{pw_a}@127.0.0.1:{proxy_port}/postgres?sslmode=disable"
        ),
        // Neon options / kvist.branch targeting main
        format!(
            "postgresql://postgres:{pw_a}@127.0.0.1:{proxy_port}/postgres?sslmode=disable&options=endpoint%3Dmain"
        ),
        format!(
            "postgresql://postgres:{pw_a}@127.0.0.1:{proxy_port}/postgres?sslmode=disable&options=-c%20kvist.branch%3Dmain"
        ),
        format!(
            "postgresql://postgres:{pw_a}@127.0.0.1:{proxy_port}/postgres?sslmode=disable&options=--kvist.branch%3Dmain"
        ),
        // Sibling branch `agent-b`
        format!(
            "postgresql://postgres%40agent-b:{pw_a}@127.0.0.1:{proxy_port}/postgres?sslmode=disable"
        ),
        format!(
            "postgresql://postgres:{pw_a}@127.0.0.1:{proxy_port}/postgres?sslmode=disable&options=endpoint%3Dalpha%2Fagent-b"
        ),
        // Other project `beta/main`
        format!(
            "postgresql://postgres%40beta%2Fmain:{pw_a}@127.0.0.1:{proxy_port}/postgres?sslmode=disable"
        ),
        // Non-existent branch -> must also return 28P01 (no branch enumeration!)
        format!(
            "postgresql://postgres%40does-not-exist:{pw_a}@127.0.0.1:{proxy_port}/postgres?sslmode=disable"
        ),
    ] {
        let err = pg_connect(&forbidden_url)
            .await
            .err()
            .unwrap_or_else(|| panic!("expected rejection for {forbidden_url}"));
        assert_eq!(
            err.code().map(|c| c.code()),
            Some("28P01"),
            "expected 28P01 for {forbidden_url}, got: {err}"
        );
    }

    // No-password connection is also rejected
    assert!(
        pg_connect(&format!(
            "postgresql://postgres%40agent-a@127.0.0.1:{proxy_port}/postgres?sslmode=disable"
        ))
        .await
        .is_err()
    );

    // Direct loopback connection to `agent-a`'s backend port trying to switch to `main` is rejected!
    let a_backend_port = kvistdb
        .get_handle(&agent_a.branch.branch.id.to_string())
        .unwrap()
        .port;
    let direct_err = pg_connect(&format!(
        "postgresql://postgres%40main:{pw_a}@127.0.0.1:{a_backend_port}/postgres"
    ))
    .await
    .expect_err("pinned backend listener must reject cross-branch route");
    assert_eq!(direct_err.code().map(|c| c.code()), Some("28P01"));

    // 4. Branch reset keeps the same password and connection string
    let reset_out: ResetBranchOutput = rpc
        .call("branches.reset", &json!({ "id": agent_a.branch.branch.id }))
        .await
        .unwrap();
    assert_eq!(
        reset_out.branch.connection.password.as_deref(),
        Some(pw_a.as_str())
    );
    assert_eq!(
        pg_query_text(
            &pg_connect(&agent_a.branch.connection.uri).await.unwrap(),
            "SELECT label FROM secret_box WHERE id = 1"
        )
        .await,
        "alpha-main"
    );

    // 5. Rotate `agent-a`'s password via RPC: revokes active session, rejects old password, accepts new!
    let open_a = pg_connect(&agent_a.branch.connection.uri).await.unwrap();
    assert_eq!(
        pg_query_text(&open_a, "SELECT label FROM secret_box WHERE id = 1").await,
        "alpha-main"
    );

    let rotated_a: RotateBranchPasswordOutput = rpc
        .call(
            "branches.rotatePassword",
            &json!({ "id": agent_a.branch.branch.id }),
        )
        .await
        .unwrap();
    let pw_a_v2 = rotated_a
        .branch
        .connection
        .password
        .clone()
        .expect("v2 password");
    assert_eq!(rotated_a.branch.branch.password_version, 2);
    assert!(rotated_a.branch.branch.password_rotated_at.is_some());
    assert_ne!(pw_a_v2, pw_a);

    // Existing open connection to `agent-a` is terminated!
    assert!(open_a.query_one("SELECT 1", &[]).await.is_err());
    // Old password rejected with 28P01
    let old_a_err = pg_connect(&agent_a.branch.connection.uri)
        .await
        .expect_err("old password must fail after rotation");
    assert_eq!(old_a_err.code().map(|c| c.code()), Some("28P01"));
    // New password works!
    let open_a_v2 = pg_connect(&rotated_a.branch.connection.uri).await.unwrap();
    assert_eq!(
        pg_query_text(&open_a_v2, "SELECT label FROM secret_box WHERE id = 1").await,
        "alpha-main"
    );
    // Sibling branch `agent-b` and `main` sessions were NOT disrupted!
    assert_eq!(
        pg_query_text(&pg_b, "SELECT label FROM secret_box WHERE id = 1").await,
        "from-agent-b"
    );
    assert_eq!(
        pg_query_text(&alpha_main_pg, "SELECT label FROM secret_box WHERE id = 1").await,
        "alpha-main"
    );
    // Dashboard SQL explorer seamlessly authenticates with the rotated password
    let sql_res: RunSqlOutput = rpc
        .call(
            "explorer.runSql",
            &json!({ "branchId": agent_a.branch.branch.id, "sql": "SELECT label FROM secret_box WHERE id = 1;" }),
        )
        .await
        .unwrap();
    assert_eq!(sql_res.result.rows[0][0].as_deref(), Some("alpha-main"));

    // Event + audit log recorded
    let events: ListEventsOutput = rpc
        .call(
            "branches.events",
            &json!({ "branchId": agent_a.branch.branch.id, "limit": 10 }),
        )
        .await
        .unwrap();
    assert!(
        events
            .events
            .iter()
            .any(|e| e.event_type == BranchEventType::PasswordRotated)
    );
    let audits: ListAuditLogsOutput = rpc
        .call("system.auditLogs", &json!({ "limit": 20 }))
        .await
        .unwrap();
    assert!(
        audits
            .logs
            .iter()
            .any(|l| l.action == "branches.rotate_password" && l.target == "agent-a")
    );

    // 6. REST API `/api/v1/branches/{slug}/connection` & `/rotate-password` (even on protected `main`!)
    let api_key: CreateApiKeyOutput = rpc
        .call("apiKeys.create", &json!({ "name": "Rotation CI" }))
        .await
        .unwrap();

    let conn_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/branches/main/connection?project=alpha")
                .header("authorization", format!("Bearer {}", api_key.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(conn_resp.status(), StatusCode::OK);
    let conn_bytes = axum::body::to_bytes(conn_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let conn_info: BranchConnectionInfo = serde_json::from_slice(&conn_bytes).unwrap();
    assert_eq!(conn_info.password.as_deref(), Some(alpha_main_pw.as_str()));

    let rot_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/branches/main/rotate-password?project=alpha")
                .header("authorization", format!("Bearer {}", api_key.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rot_resp.status(), StatusCode::OK);
    let rot_bytes = axum::body::to_bytes(rot_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let rot_json: serde_json::Value = serde_json::from_slice(&rot_bytes).unwrap();
    let main_new_uri = rot_json["connection"]["uri"].as_str().unwrap().to_string();
    assert_eq!(rot_json["connection"]["passwordVersion"], 2);
    // Old main connection dropped & old main password rejected
    assert!(alpha_main_pg.query_one("SELECT 1", &[]).await.is_err());
    assert_eq!(
        pg_connect(&alpha.connection.uri)
            .await
            .err()
            .unwrap()
            .code()
            .map(|c| c.code()),
        Some("28P01")
    );
    // New main password works!
    let main_v2_pg = pg_connect(&main_new_uri).await.unwrap();
    assert_eq!(
        pg_query_text(&main_v2_pg, "SELECT label FROM secret_box WHERE id = 1").await,
        "alpha-main"
    );

    // 7. Stop branch -> rotate password while stopped -> wake-on-connect enforces v3!
    let _: BranchView = rpc
        .call("branches.stop", &json!({ "id": agent_a.branch.branch.id }))
        .await
        .unwrap();
    let rotated_a_v3: RotateBranchPasswordOutput = rpc
        .call(
            "branches.rotatePassword",
            &json!({ "id": agent_a.branch.branch.id }),
        )
        .await
        .unwrap();
    let pw_a_v3 = rotated_a_v3
        .branch
        .connection
        .password
        .clone()
        .expect("v3 password");
    assert_eq!(rotated_a_v3.branch.branch.password_version, 3);
    assert_ne!(pw_a_v3, pw_a_v2);

    assert_eq!(
        pg_connect(&rotated_a.branch.connection.uri)
            .await
            .err()
            .unwrap()
            .code()
            .map(|c| c.code()),
        Some("28P01")
    );
    let open_a_v3 = pg_connect(&rotated_a_v3.branch.connection.uri)
        .await
        .unwrap();
    assert_eq!(
        pg_query_text(&open_a_v3, "SELECT label FROM secret_box WHERE id = 1").await,
        "alpha-main"
    );

    // 8. Delete & recreate `agent-a`: retires permanent branch ID, invalidates ALL old credentials AND active sessions (both query & idle LISTEN)!
    let old_store_id = kvistdb
        .store_branch_id(&alpha.project.id.to_string(), "agent-a")
        .unwrap()
        .expect("old store branch id");

    let (listen_client, mut listen_conn) =
        tokio_postgres::connect(&rotated_a_v3.branch.connection.uri, NoTls)
            .await
            .unwrap();
    let listen_task = tokio::spawn(async move {
        let mut stream = std::future::poll_fn(move |cx| listen_conn.poll_message(cx));
        while let Some(item) = (&mut stream).await {
            match item {
                Ok(AsyncMessage::Notification(_)) | Ok(_) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    });
    listen_client
        .batch_execute("LISTEN kvist_reactive;")
        .await
        .unwrap();

    // Delete `agent-a`
    let _: serde_json::Value = rpc
        .call(
            "branches.delete",
            &json!({ "id": agent_a.branch.branch.id }),
        )
        .await
        .unwrap();

    // Idle LISTEN connection is disconnected immediately
    let listen_res = tokio::time::timeout(Duration::from_secs(3), listen_task)
        .await
        .expect("idle LISTEN session must disconnect on branch delete")
        .unwrap();
    assert!(
        listen_res.is_err(),
        "expected error on deleted branch LISTEN connection"
    );
    assert!(open_a_v3.query_one("SELECT 1", &[]).await.is_err());

    // Recreate `agent-a` with the exact same name!
    let recreated_a: CreateBranchOutput = rpc
        .call(
            "branches.create",
            &json!({ "projectId": alpha.project.id, "name": "agent-a" }),
        )
        .await
        .unwrap();
    let new_store_id = kvistdb
        .store_branch_id(&alpha.project.id.to_string(), "agent-a")
        .unwrap()
        .expect("new store branch id");
    assert!(
        new_store_id > old_store_id,
        "recreated branch must get a strictly newer permanent store branch_id ({new_store_id} > {old_store_id})"
    );
    let pw_a_recreated = recreated_a
        .branch
        .connection
        .password
        .clone()
        .expect("recreated password");
    assert_ne!(pw_a_recreated, pw_a);
    assert_ne!(pw_a_recreated, pw_a_v2);
    assert_ne!(pw_a_recreated, pw_a_v3);

    // None of the old `agent-a` URIs or open connections can touch the recreated branch!
    assert!(
        open_a_v3
            .query_one("SELECT * FROM secret_box", &[])
            .await
            .is_err()
    );
    for stale_uri in [
        &agent_a.branch.connection.uri,
        &rotated_a.branch.connection.uri,
        &rotated_a_v3.branch.connection.uri,
    ] {
        let err = pg_connect(stale_uri)
            .await
            .expect_err("stale password must not open recreated branch");
        assert_eq!(err.code().map(|c| c.code()), Some("28P01"));
    }

    // The recreated branch's new URI works cleanly!
    let fresh_a = pg_connect(&recreated_a.branch.connection.uri)
        .await
        .unwrap();
    assert_eq!(
        pg_query_text(&fresh_a, "SELECT label FROM secret_box WHERE id = 1").await,
        "alpha-main"
    );

    // 9. Stale wake with the retired store_branch_id MUST NOT bind a listener to the recreated branch!
    assert!(
        kvistdb
            .ensure_branch_port(
                &alpha.project.id.to_string(),
                &agent_a.branch.branch.id.to_string(),
                "agent-a",
                1,
                Some(old_store_id),
            )
            .await
            .is_err()
    );

    // 10. Idle LISTEN connection is also immediately disconnected on password rotation!
    let (rot_listen_client, mut rot_listen_conn) =
        tokio_postgres::connect(&recreated_a.branch.connection.uri, NoTls)
            .await
            .unwrap();
    let rot_listen_task = tokio::spawn(async move {
        let mut stream = std::future::poll_fn(move |cx| rot_listen_conn.poll_message(cx));
        while let Some(item) = (&mut stream).await {
            item?;
        }
        Ok::<(), tokio_postgres::Error>(())
    });
    rot_listen_client
        .batch_execute("LISTEN kvist_reactive;")
        .await
        .unwrap();

    // Concurrent rotations (5 parallel calls) serialize cleanly and advance monotonically to v6!
    let mut rot_futs = Vec::new();
    for _ in 0..5 {
        let c = rpc.clone();
        let bid = recreated_a.branch.branch.id;
        rot_futs.push(tokio::spawn(async move {
            c.call::<_, RotateBranchPasswordOutput>(
                "branches.rotatePassword",
                &json!({ "id": bid }),
            )
            .await
            .unwrap()
        }));
    }
    let mut max_rot: Option<RotateBranchPasswordOutput> = None;
    for f in rot_futs {
        let res = f.await.unwrap();
        if max_rot.as_ref().is_none_or(|cur| {
            res.branch.branch.password_version > cur.branch.branch.password_version
        }) {
            max_rot = Some(res);
        }
    }
    let final_a = max_rot.unwrap();
    assert_eq!(final_a.branch.branch.password_version, 6);

    let rot_listen_res = tokio::time::timeout(Duration::from_secs(3), rot_listen_task)
        .await
        .expect("idle LISTEN session must disconnect on password rotation")
        .unwrap();
    assert!(rot_listen_res.is_err());

    assert_eq!(
        pg_connect(&recreated_a.branch.connection.uri)
            .await
            .expect_err("pre-rotation password must fail")
            .code()
            .map(|c| c.code()),
        Some("28P01")
    );
    assert_eq!(
        pg_query_text(
            &pg_connect(&final_a.branch.connection.uri).await.unwrap(),
            "SELECT label FROM secret_box WHERE id = 1"
        )
        .await,
        "alpha-main"
    );

    // 11. REST /connection percent-encodes tricky database names safely, rejects invalid ones (400),
    // and returns 404 for unknown branches!
    let tricky_db_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(
                    "/api/v1/branches/main/connection?project=alpha&database=app%20%22%3F%26%C3%A9",
                )
                .header("authorization", format!("Bearer {}", api_key.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tricky_db_resp.status(), StatusCode::OK);
    let tricky_bytes = axum::body::to_bytes(tricky_db_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let tricky_info: BranchConnectionInfo = serde_json::from_slice(&tricky_bytes).unwrap();
    assert!(
        tricky_info.uri.contains("/app%20%22%3F%26%C3%A9?sslmode="),
        "expected percent-encoded database in URI: {}",
        tricky_info.uri
    );
    assert!(
        tricky_info.psql_command.starts_with("psql '") && tricky_info.psql_command.ends_with('\''),
        "expected single-quoted psql command: {}",
        tricky_info.psql_command
    );

    let too_long_db = "a".repeat(200);
    let bad_db_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/branches/main/connection?project=alpha&database={too_long_db}"
                ))
                .header("authorization", format!("Bearer {}", api_key.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_db_resp.status(), StatusCode::BAD_REQUEST);

    let missing_conn_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/branches/nope/connection?project=alpha")
                .header("authorization", format!("Bearer {}", api_key.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_conn_resp.status(), StatusCode::NOT_FOUND);

    // 12. Deleting the default project (Alpha) immediately promotes Beta's short URIs & default route!
    let _: serde_json::Value = rpc
        .call("projects.delete", &json!({ "id": alpha.project.id }))
        .await
        .unwrap();
    let beta_short_uri = format!(
        "postgresql://postgres%40main:{beta_main_pw}@127.0.0.1:{proxy_port}/postgres?sslmode=disable"
    );
    assert_eq!(
        pg_query_text(
            &pg_connect(&beta_short_uri).await.unwrap(),
            "SELECT label FROM secret_box WHERE id = 1"
        )
        .await,
        "beta-main"
    );

    // 13. Full restart persistence: shut down manager + proxy, boot fresh manager + reconcile_on_startup!
    proxy_shutdown.cancel();
    kvistdb.shutdown_all().await;

    let kvistdb2 = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
    let routes2 = Arc::new(BranchRouteTable::new());
    let realtime2 = Realtime::new().allow_anonymous();
    let proxy_listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr2 = proxy_listener2.local_addr().unwrap();
    let proxy_port2 = proxy_addr2.port();
    let cfg2 = KvistRuntimeConfig {
        proxy_host: "127.0.0.1".into(),
        proxy_port: proxy_port2,
        auth_required: false,
        db_auth_disabled: false,
        ..KvistRuntimeConfig::default()
    };
    let state2 = AppState::new(
        test_db.pool(),
        Arc::clone(&kvistdb2),
        Arc::clone(&routes2),
        realtime2.clone(),
        cfg2,
    );
    server::ops::reconcile_on_startup(&state2).await.unwrap();

    let lifecycle2: Arc<dyn BranchLifecycleController> =
        Arc::new(ControlPlaneLifecycleController {
            db: test_db.pool(),
            kvistdb: Arc::clone(&kvistdb2),
            realtime: realtime2.clone(),
        });
    let proxy_shutdown2 = CancellationToken::new();
    let proxy_server2 = ProxyServer::new(
        ProxyConfig {
            bind_addr: proxy_addr2,
            freeze_after: None,
            stop_after: None,
            idle_check_interval: Duration::from_secs(60),
            require_branch_auth: true,
            ..ProxyConfig::default()
        },
        Arc::clone(&routes2),
        lifecycle2,
    );
    let ps2 = proxy_shutdown2.clone();
    tokio::spawn(async move {
        let _ = proxy_server2.serve_listener(proxy_listener2, ps2).await;
    });

    // Beta's persisted main password works immediately across restart!
    let beta_after_restart = format!(
        "postgresql://postgres%40main:{beta_main_pw}@127.0.0.1:{proxy_port2}/postgres?sslmode=disable"
    );
    assert_eq!(
        pg_query_text(
            &pg_connect(&beta_after_restart).await.unwrap(),
            "SELECT label FROM secret_box WHERE id = 1"
        )
        .await,
        "beta-main"
    );

    proxy_shutdown2.cancel();
    kvistdb2.shutdown_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn db_auth_disabled_mode_omits_passwords_and_blocks_rotation() {
    let tmp = tempfile::tempdir().unwrap();
    let test_db = northstack::testing::db(&MIGRATOR).await;
    let kvistdb = Arc::new(
        KvistDbManager::new(tmp.path())
            .unwrap()
            .with_auth_enabled(false),
    );
    let routes = Arc::new(BranchRouteTable::new());
    let realtime = Realtime::new().allow_anonymous();
    let cfg = KvistRuntimeConfig {
        auth_required: false,
        db_auth_disabled: true,
        ..KvistRuntimeConfig::default()
    };
    let state = AppState::new(
        test_db.pool(),
        Arc::clone(&kvistdb),
        routes,
        realtime.clone(),
        cfg,
    );
    let router = server::build_with_realtime(realtime).router(
        state,
        test_db.pool(),
        Duration::from_secs(30),
    );
    let rpc = Client::new(router);

    let ov: SystemOverview = rpc.call("system.overview", &()).await.unwrap();
    assert!(!ov.postgres_password_required);

    let proj: CreateProjectOutput = rpc
        .call("projects.create", &json!({ "name": "DevMode" }))
        .await
        .unwrap();
    assert!(proj.connection.password.is_none());

    let rot_err = rpc
        .call::<_, RotateBranchPasswordOutput>(
            "branches.rotatePassword",
            &json!({ "id": proj.root_branch.id }),
        )
        .await
        .expect_err("rotation must fail when db auth is disabled");
    assert_eq!(rot_err.code, northstack::ErrorCode::BadRequest);

    kvistdb.shutdown_all().await;
}

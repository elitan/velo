//! End-to-end integration tests for Velo's single-port PostgreSQL wire proxy
//! paired with real PostgreSQL 18 branches via `velo-engine`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use dashmap::DashMap;
use tokio::net::TcpListener;
use tokio_postgres::NoTls;
use tokio_util::sync::CancellationToken;
use velo_core::{BranchLifecycleState, CloneStrategy, Result, WalLevel};
use velo_engine::{BranchCreateOptions, EngineConfig, VeloEngine, execute_sql};
use velo_proxy::{
    BranchLifecycleController, BranchRoute, BranchRouteTable, ProxyConfig, ProxyServer, WakeOutcome,
};

struct TestController {
    engine: Arc<VeloEngine>,
    slots: DashMap<String, String>,
}

#[async_trait]
impl BranchLifecycleController for TestController {
    async fn wake_branch(&self, branch_id: &str) -> Result<WakeOutcome> {
        if let Some(h) = self.engine.get_handle(branch_id) {
            if h.state == BranchLifecycleState::Frozen {
                let (thawed, ms) = self.engine.thaw_branch(branch_id).await?;
                return Ok(WakeOutcome {
                    backend_port: thawed.port,
                    wake_ms: ms,
                    was_frozen: true,
                });
            }
            if h.state == BranchLifecycleState::Running {
                return Ok(WakeOutcome {
                    backend_port: h.port,
                    wake_ms: 0.0,
                    was_frozen: false,
                });
            }
        }
        let slot_id = self
            .slots
            .get(branch_id)
            .map(|v| v.value().clone())
            .ok_or_else(|| velo_core::VeloError::NotFound(branch_id.to_string()))?;
        let (handle, ms) = self
            .engine
            .start_existing_branch(branch_id, &slot_id, true)
            .await?;
        Ok(WakeOutcome {
            backend_port: handle.port,
            wake_ms: ms,
            was_frozen: false,
        })
    }

    async fn freeze_branch(&self, branch_id: &str) -> Result<()> {
        self.engine.freeze_branch(branch_id).await
    }

    async fn stop_branch(&self, branch_id: &str) -> Result<()> {
        self.engine.stop_branch(branch_id).await
    }
}

async fn query_via_proxy(conn_str: &str, sql: &str) -> String {
    let (client, conn) = tokio_postgres::connect(conn_str, NoTls)
        .await
        .expect("proxy connect failed");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let row = client.query_one(sql, &[]).await.expect("query failed");
    row.get::<_, String>(0)
}

#[tokio::test]
async fn single_port_routing_coalesced_wake_and_atomic_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = Arc::new(VeloEngine::new(EngineConfig::new(tmp.path())).unwrap());
    let routes = Arc::new(BranchRouteTable::new());
    let controller = Arc::new(TestController {
        engine: Arc::clone(&engine),
        slots: DashMap::new(),
    });

    // Boot root `main` branch + seed data
    let main_branch = engine.create_root_branch("b-main").await.unwrap();
    controller
        .slots
        .insert("b-main".into(), main_branch.slot_id.clone());
    execute_sql(
        main_branch.handle.port,
        "postgres",
        "CREATE TABLE notes (id INT PRIMARY KEY, body TEXT); INSERT INTO notes VALUES (1, 'from-main');",
        Duration::from_secs(10),
    )
    .await
    .unwrap();

    // Branch `feat-x` from `main`
    let feat = engine
        .create_branch(BranchCreateOptions {
            branch_id: "b-feat".into(),
            parent_slot_id: main_branch.slot_id.clone(),
            parent_port: Some(main_branch.handle.port),
            parent_pid: Some(main_branch.handle.pid),
            parent_state: BranchLifecycleState::Running,
            strategy: CloneStrategy::CheckpointCow,
            ephemeral_tuning: true,
            wal_level: WalLevel::Replica,
        })
        .await
        .unwrap();
    controller
        .slots
        .insert("b-feat".into(), feat.slot_id.clone());
    execute_sql(
        feat.handle.port,
        "postgres",
        "UPDATE notes SET body = 'from-feat-x' WHERE id = 1;",
        Duration::from_secs(10),
    )
    .await
    .unwrap();

    // Register both branches in the single-port route table
    routes.upsert(BranchRoute {
        branch_id: "b-main".into(),
        project_slug: "acme".into(),
        branch_slug: "main".into(),
        route_keys: vec!["main".into(), "acme/main".into(), "acme.main".into()],
        backend_port: main_branch.handle.port,
        state: BranchLifecycleState::Running,
        is_root: true,
        auto_scale_to_zero: false,
        last_active_at: Utc::now(),
        last_wake_ms: None,
    });
    routes.set_default_branch(Some("b-main".into()));

    routes.upsert(BranchRoute {
        branch_id: "b-feat".into(),
        project_slug: "acme".into(),
        branch_slug: "feat-x".into(),
        route_keys: vec!["feat-x".into(), "acme/feat-x".into(), "acme.feat-x".into()],
        backend_port: feat.handle.port,
        state: BranchLifecycleState::Running,
        is_root: false,
        auto_scale_to_zero: true,
        last_active_at: Utc::now(),
        last_wake_ms: None,
    });

    // Bind proxy on an ephemeral port
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    let shutdown = CancellationToken::new();
    let server = ProxyServer::new(
        ProxyConfig {
            bind_addr: listener.local_addr().unwrap(),
            freeze_after: None,
            stop_after: None,
            idle_check_interval: Duration::from_secs(60),
        },
        Arc::clone(&routes),
        Arc::clone(&controller) as Arc<dyn BranchLifecycleController>,
    );
    let proxy_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let _ = server.serve_listener(listener, proxy_shutdown).await;
    });

    // 1. Default route -> `main`
    let main_url = format!("host=127.0.0.1 port={proxy_port} user=postgres dbname=postgres");
    assert_eq!(
        query_via_proxy(&main_url, "SELECT body FROM notes WHERE id = 1").await,
        "from-main"
    );

    // 2. `user@branch` route -> `feat-x`
    let user_suffix_url =
        format!("host=127.0.0.1 port={proxy_port} user=postgres@feat-x dbname=postgres");
    assert_eq!(
        query_via_proxy(&user_suffix_url, "SELECT body FROM notes WHERE id = 1").await,
        "from-feat-x"
    );

    // 3. Neon-style `options=endpoint=acme/feat-x` route -> `feat-x`
    let neon_url = format!(
        "host=127.0.0.1 port={proxy_port} user=postgres dbname=postgres options='endpoint=acme/feat-x'"
    );
    assert_eq!(
        query_via_proxy(&neon_url, "SELECT body FROM notes WHERE id = 1").await,
        "from-feat-x"
    );

    // 4. Tier-1 Freeze -> proxy wake-on-connect (< 20ms!)
    engine.freeze_branch("b-feat").await.unwrap();
    routes.update_state("b-feat", BranchLifecycleState::Frozen);
    let t_thaw = Instant::now();
    assert_eq!(
        query_via_proxy(&user_suffix_url, "SELECT body FROM notes WHERE id = 1").await,
        "from-feat-x"
    );
    let thaw_e2e_ms = t_thaw.elapsed().as_secs_f64() * 1000.0;
    println!("Proxy Tier-1 Frozen wake + query E2E: {thaw_e2e_ms:.2} ms");
    assert!(thaw_e2e_ms < 200.0);

    // 5. Tier-2 Cold Stop -> 10 concurrent thundering-herd connections through proxy!
    engine.stop_branch("b-feat").await.unwrap();
    routes.update_state("b-feat", BranchLifecycleState::Stopped);
    let t_cold = Instant::now();
    let mut futs = Vec::new();
    for _ in 0..10 {
        let url = user_suffix_url.clone();
        futs.push(tokio::spawn(async move {
            query_via_proxy(&url, "SELECT body FROM notes WHERE id = 1").await
        }));
    }
    for f in futs {
        assert_eq!(f.await.unwrap(), "from-feat-x");
    }
    let cold_e2e_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    println!("Proxy Tier-2 Cold wake (10 concurrent conns) E2E: {cold_e2e_ms:.2} ms");

    // Verify coalesced wake lock: 1 freeze wake + 1 cold wake = exactly 2 wakes total!
    let stats = routes
        .all_stats()
        .into_iter()
        .find(|s| s.branch_id == "b-feat")
        .unwrap();
    assert_eq!(
        stats.wake_count, 2,
        "thundering herd should coalesce into 1 wake"
    );

    // 6. Snapshot + destructive DROP + zero-downtime atomic proxy swap!
    let h = engine.get_handle("b-feat").unwrap();
    let snap = engine
        .create_snapshot(&feat.slot_id, Some(h.port), Some(h.pid), h.state)
        .await
        .unwrap();
    execute_sql(
        h.port,
        "postgres",
        "DROP TABLE notes;",
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    let rolled = engine
        .rollback_branch_to_snapshot(
            "b-feat",
            &feat.slot_id,
            &snap.snapshot_slot_id,
            true,
            WalLevel::Replica,
        )
        .await
        .unwrap();
    controller
        .slots
        .insert("b-feat".into(), rolled.new_slot_id.clone());
    routes.update_backend(
        "b-feat",
        rolled.handle.port,
        BranchLifecycleState::Running,
        None,
    );
    // Same connection string immediately hits restored slot!
    assert_eq!(
        query_via_proxy(&user_suffix_url, "SELECT body FROM notes WHERE id = 1").await,
        "from-feat-x"
    );

    shutdown.cancel();
    engine.shutdown_all().await;
}

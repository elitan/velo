use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kvist_db::KvistDbManager;
use kvist_engine::{EngineConfig, KvistEngine, StorageKind};
use kvist_proxy::{BranchLifecycleController, BranchRouteTable, ProxyConfig, ProxyServer};
use northstack::Realtime;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use server::controller::ControlPlaneLifecycleController;
use server::ops::reconcile_on_startup;
use server::security::seed_admin_from_env;
use server::state::EngineMode;
use server::{AppState, KvistRuntimeConfig};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let runtime_cfg = KvistRuntimeConfig::from_env();
    let realtime = if runtime_cfg.auth_required {
        Realtime::new()
    } else {
        Realtime::new().allow_anonymous()
    };
    let rt_for_state = realtime.clone();

    let engine_holder: Arc<tokio::sync::Mutex<Option<Arc<KvistEngine>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let kvistdb_holder: Arc<tokio::sync::Mutex<Option<Arc<KvistDbManager>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let engine_for_shutdown = Arc::clone(&engine_holder);
    let kvistdb_for_shutdown = Arc::clone(&kvistdb_holder);
    let proxy_task_holder: Arc<tokio::sync::Mutex<Option<JoinHandle<()>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let proxy_task_for_shutdown = Arc::clone(&proxy_task_holder);
    let proxy_shutdown = CancellationToken::new();
    let proxy_shutdown_for_run = proxy_shutdown.clone();
    let allow_signup = runtime_cfg.allow_signup;
    let runtime_cfg_for_run = runtime_cfg.clone();

    let result = server::build_with_options(realtime, allow_signup)
        .run(move |pool, _config| {
            let rt = rt_for_state.clone();
            let engine_holder = Arc::clone(&engine_holder);
            let kvistdb_holder = Arc::clone(&kvistdb_holder);
            let proxy_task_holder = Arc::clone(&proxy_task_holder);
            let proxy_cancel = proxy_shutdown_for_run.clone();
            let runtime_cfg = runtime_cfg_for_run;

            async move {
                // Optional headless initial admin bootstrap from KVIST_ADMIN_EMAIL + KVIST_ADMIN_PASSWORD
                seed_admin_from_env(&pool).await?;
                let data_dir = PathBuf::from(
                    std::env::var("KVIST_DATA_DIR").unwrap_or_else(|_| "data/kvist".into()),
                );
                let routes = Arc::new(BranchRouteTable::new());

                let (state, lifecycle_engine, lifecycle_kvistdb) = match EngineMode::from_env() {
                    Some(EngineMode::KvistDb) => {
                        tracing::info!(
                            "starting Kvist with native KvistDB Rust CoW engine (KVIST_ENGINE=kvistdb)"
                        );
                        let rt_hook = rt.clone();
                        let vdb = Arc::new(KvistDbManager::new(&data_dir)?.with_commit_hook(
                            move |project_id, branch, cid| {
                                rt_hook.invalidate("explorer");
                                rt_hook.publish(
                                    "kvist.commit",
                                    &serde_json::json!({
                                        "projectId": project_id,
                                        "branch": branch,
                                        "commitId": cid.0,
                                    }),
                                );
                            },
                        ));
                        *kvistdb_holder.lock().await = Some(Arc::clone(&vdb));
                        let st = AppState::new_kvistdb(
                            pool.clone(),
                            Arc::clone(&vdb),
                            Arc::clone(&routes),
                            rt.clone(),
                            runtime_cfg.clone(),
                        );
                        (st, None, Some(vdb))
                    }
                    Some(EngineMode::Postgres) => {
                        let storage_kind = StorageKind::parse(
                            &std::env::var("KVIST_STORAGE").unwrap_or_else(|_| "auto".into()),
                        );
                        let mut eng_cfg = EngineConfig::new(data_dir);
                        eng_cfg.storage_kind = storage_kind;
                        let engine = Arc::new(KvistEngine::new(eng_cfg)?);
                        *engine_holder.lock().await = Some(Arc::clone(&engine));
                        let st = AppState::new(
                            pool.clone(),
                            Arc::clone(&engine),
                            Arc::clone(&routes),
                            rt.clone(),
                            runtime_cfg.clone(),
                        );
                        (st, Some(engine), None)
                    }
                    None => {
                        // Auto-detect: use Postgres if installed, otherwise seamlessly boot KvistDB!
                        let storage_kind = StorageKind::parse(
                            &std::env::var("KVIST_STORAGE").unwrap_or_else(|_| "auto".into()),
                        );
                        let mut eng_cfg = EngineConfig::new(&data_dir);
                        eng_cfg.storage_kind = storage_kind;
                        match KvistEngine::new(eng_cfg) {
                            Ok(eng) => {
                                let engine = Arc::new(eng);
                                *engine_holder.lock().await = Some(Arc::clone(&engine));
                                let st = AppState::new(
                                    pool.clone(),
                                    Arc::clone(&engine),
                                    Arc::clone(&routes),
                                    rt.clone(),
                                    runtime_cfg.clone(),
                                );
                                (st, Some(engine), None)
                            }
                            Err(err) => {
                                tracing::info!(
                                    reason = %err,
                                    "PostgreSQL not found; starting native KvistDB Rust CoW engine automatically"
                                );
                                let rt_hook = rt.clone();
                                let vdb = Arc::new(KvistDbManager::new(&data_dir)?.with_commit_hook(
                                    move |project_id, branch, cid| {
                                        rt_hook.invalidate("explorer");
                                        rt_hook.publish(
                                            "kvist.commit",
                                            &serde_json::json!({
                                                "projectId": project_id,
                                                "branch": branch,
                                                "commitId": cid.0,
                                            }),
                                        );
                                    },
                                ));
                                *kvistdb_holder.lock().await = Some(Arc::clone(&vdb));
                                let st = AppState::new_kvistdb(
                                    pool.clone(),
                                    Arc::clone(&vdb),
                                    Arc::clone(&routes),
                                    rt.clone(),
                                    runtime_cfg.clone(),
                                );
                                (st, None, Some(vdb))
                            }
                        }
                    }
                };

                // Reconcile persisted branches, GC orphan slots/snapshots, and bootstrap initial project if empty.
                reconcile_on_startup(&state).await?;

                // Start the embedded single-port PostgreSQL wire-protocol proxy inside the same binary.
                // KvistDB branches are 64-bit DAG pointers (0 KB idle RAM), so idle auto-freeze is only
                // needed for external PostgreSQL processes.
                let bind_addr: SocketAddr =
                    format!("{}:{}", runtime_cfg.proxy_host, runtime_cfg.proxy_port).parse()?;
                let is_kvistdb = lifecycle_kvistdb.is_some();
                let proxy_cfg = ProxyConfig {
                    bind_addr,
                    freeze_after: if !is_kvistdb && runtime_cfg.freeze_timeout_secs > 0 {
                        Some(Duration::from_secs(runtime_cfg.freeze_timeout_secs))
                    } else {
                        None
                    },
                    stop_after: if !is_kvistdb && runtime_cfg.idle_timeout_secs > 0 {
                        Some(Duration::from_secs(runtime_cfg.idle_timeout_secs))
                    } else {
                        None
                    },
                    idle_check_interval: Duration::from_secs(5),
                    tls: runtime_cfg.proxy_tls_config(),
                    max_connections: runtime_cfg.proxy_max_connections,
                    max_connections_per_branch: runtime_cfg.proxy_max_connections_per_branch,
                    drain_timeout: Duration::from_secs(runtime_cfg.shutdown_drain_secs),
                };

                let lifecycle: Arc<dyn BranchLifecycleController> =
                    Arc::new(ControlPlaneLifecycleController {
                        db: pool.clone(),
                        engine: lifecycle_engine,
                        kvistdb: lifecycle_kvistdb,
                        realtime: rt.clone(),
                    });
                let proxy = ProxyServer::new(proxy_cfg, Arc::clone(&routes), lifecycle);

                let handle = tokio::spawn(async move {
                    if let Err(err) = proxy.run(proxy_cancel).await {
                        tracing::error!(error = %err, "kvist postgres proxy exited with error");
                    }
                });
                *proxy_task_holder.lock().await = Some(handle);

                Ok(state)
            }
        })
        .await;

    // Gracefully drain active proxy connections before stopping database branch processes.
    proxy_shutdown.cancel();
    if let Some(handle) = proxy_task_for_shutdown.lock().await.take() {
        let _ = tokio::time::timeout(
            Duration::from_secs(runtime_cfg.shutdown_drain_secs + 2),
            handle,
        )
        .await;
    }
    if let Some(engine) = engine_for_shutdown.lock().await.take() {
        engine.shutdown_all().await;
    }
    if let Some(vdb) = kvistdb_for_shutdown.lock().await.take() {
        vdb.shutdown_all().await;
    }

    result
}

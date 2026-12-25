use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use northstack::Realtime;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use velo_engine::{EngineConfig, StorageKind, VeloEngine};
use velo_proxy::{BranchLifecycleController, BranchRouteTable, ProxyConfig, ProxyServer};

use server::controller::ControlPlaneLifecycleController;
use server::ops::reconcile_on_startup;
use server::security::seed_admin_from_env;
use server::{AppState, VeloRuntimeConfig};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let runtime_cfg = VeloRuntimeConfig::from_env();
    let realtime = if runtime_cfg.auth_required {
        Realtime::new()
    } else {
        Realtime::new().allow_anonymous()
    };
    let rt_for_state = realtime.clone();

    let engine_holder: Arc<tokio::sync::Mutex<Option<Arc<VeloEngine>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let engine_for_shutdown = Arc::clone(&engine_holder);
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
            let proxy_task_holder = Arc::clone(&proxy_task_holder);
            let proxy_cancel = proxy_shutdown_for_run.clone();
            let runtime_cfg = runtime_cfg_for_run;

            async move {
                // Optional headless initial admin bootstrap from VELO_ADMIN_EMAIL + VELO_ADMIN_PASSWORD
                seed_admin_from_env(&pool).await?;

                let data_dir = PathBuf::from(
                    std::env::var("VELO_DATA_DIR").unwrap_or_else(|_| "data/velo".into()),
                );
                let storage_kind = StorageKind::parse(
                    &std::env::var("VELO_STORAGE").unwrap_or_else(|_| "auto".into()),
                );
                let mut eng_cfg = EngineConfig::new(data_dir);
                eng_cfg.storage_kind = storage_kind;

                let engine = Arc::new(VeloEngine::new(eng_cfg)?);
                *engine_holder.lock().await = Some(Arc::clone(&engine));

                let routes = Arc::new(BranchRouteTable::new());
                let state = AppState::new(
                    pool.clone(),
                    Arc::clone(&engine),
                    Arc::clone(&routes),
                    rt.clone(),
                    runtime_cfg.clone(),
                );

                // Reconcile persisted branches, GC orphan slots/snapshots, and bootstrap initial project if empty.
                reconcile_on_startup(&state).await?;

                // Start the embedded single-port PostgreSQL wire-protocol proxy inside the same binary.
                let bind_addr: SocketAddr =
                    format!("{}:{}", runtime_cfg.proxy_host, runtime_cfg.proxy_port).parse()?;
                let proxy_cfg = ProxyConfig {
                    bind_addr,
                    freeze_after: if runtime_cfg.freeze_timeout_secs > 0 {
                        Some(Duration::from_secs(runtime_cfg.freeze_timeout_secs))
                    } else {
                        None
                    },
                    stop_after: if runtime_cfg.idle_timeout_secs > 0 {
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
                        engine: Arc::clone(&engine),
                        realtime: rt.clone(),
                    });
                let proxy = ProxyServer::new(proxy_cfg, Arc::clone(&routes), lifecycle);

                let handle = tokio::spawn(async move {
                    if let Err(err) = proxy.run(proxy_cancel).await {
                        tracing::error!(error = %err, "velo postgres proxy exited with error");
                    }
                });
                *proxy_task_holder.lock().await = Some(handle);

                Ok(state)
            }
        })
        .await;

    // Gracefully drain active proxy connections before stopping PostgreSQL branch processes.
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

    result
}

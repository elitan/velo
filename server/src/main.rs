use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use northstack::Realtime;
use tokio_util::sync::CancellationToken;
use velo_engine::{EngineConfig, StorageKind, VeloEngine};
use velo_proxy::{BranchLifecycleController, BranchRouteTable, ProxyConfig, ProxyServer};

use server::controller::ControlPlaneLifecycleController;
use server::ops::reconcile_on_startup;
use server::{AppState, VeloRuntimeConfig};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let realtime = Realtime::new().allow_anonymous();
    let rt_for_state = realtime.clone();

    let engine_holder: Arc<tokio::sync::Mutex<Option<Arc<VeloEngine>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let engine_for_shutdown = Arc::clone(&engine_holder);
    let proxy_shutdown = CancellationToken::new();
    let proxy_shutdown_for_run = proxy_shutdown.clone();

    let result = server::build_with_realtime(realtime)
        .run(move |pool, _config| {
            let rt = rt_for_state.clone();
            let engine_holder = Arc::clone(&engine_holder);
            let proxy_cancel = proxy_shutdown_for_run.clone();

            async move {
                let runtime_cfg = VeloRuntimeConfig::default();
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

                // Reconcile persisted branches and bootstrap initial default project if empty.
                reconcile_on_startup(&state).await?;

                // Start the embedded single-port PostgreSQL wire-protocol proxy inside the same binary!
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
                };

                let lifecycle: Arc<dyn BranchLifecycleController> =
                    Arc::new(ControlPlaneLifecycleController {
                        db: pool.clone(),
                        engine: Arc::clone(&engine),
                        realtime: rt.clone(),
                    });
                let proxy = ProxyServer::new(proxy_cfg, Arc::clone(&routes), lifecycle);

                tokio::spawn(async move {
                    if let Err(err) = proxy.run(proxy_cancel).await {
                        tracing::error!(error = %err, "velo postgres proxy exited with error");
                    }
                });

                Ok(state)
            }
        })
        .await;

    // Cleanly stop proxy and every PostgreSQL branch process on shutdown
    proxy_shutdown.cancel();
    if let Some(engine) = engine_for_shutdown.lock().await.take() {
        engine.shutdown_all().await;
    }

    result
}

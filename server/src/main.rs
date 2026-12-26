use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kvist_db::KvistDbManager;
use kvist_proxy::{BranchLifecycleController, BranchRouteTable, ProxyConfig, ProxyServer};
use northstack::Realtime;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use server::commit_feed::{self, CommitFeed};
use server::controller::ControlPlaneLifecycleController;
use server::ops::reconcile_on_startup;
use server::security::{redact_old_audit_logs, seed_admin_from_env};
use server::{AppState, KvistRuntimeConfig};

fn main() -> anyhow::Result<()> {
    let runtime_cfg = KvistRuntimeConfig::from_env();
    kvist_db::server_runtime(runtime_cfg.proxy_max_connections)?.block_on(run(runtime_cfg))
}

async fn run(runtime_cfg: KvistRuntimeConfig) -> anyhow::Result<()> {
    let realtime = if runtime_cfg.auth_required {
        Realtime::new()
    } else {
        Realtime::new().allow_anonymous()
    };
    let rt_for_state = realtime.clone();

    let kvistdb_holder: Arc<tokio::sync::Mutex<Option<Arc<KvistDbManager>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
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
            let kvistdb_holder = Arc::clone(&kvistdb_holder);
            let proxy_task_holder = Arc::clone(&proxy_task_holder);
            let proxy_cancel = proxy_shutdown_for_run.clone();
            let runtime_cfg = runtime_cfg_for_run;

            async move {
                // Optional headless initial admin bootstrap from KVIST_ADMIN_EMAIL + KVIST_ADMIN_PASSWORD
                seed_admin_from_env(&pool).await?;
                redact_old_audit_logs(&pool).await?;

                let data_dir = PathBuf::from(
                    std::env::var("KVIST_DATA_DIR").unwrap_or_else(|_| "data/kvist".into()),
                );
                let routes = Arc::new(BranchRouteTable::new());

                tracing::info!("starting Kvist with native KvistDB Rust CoW engine");
                // One task publishes commits for as long as the server runs.
                let commits = Arc::new(CommitFeed::default());
                tokio::spawn({
                    let (commits, rt, stop) =
                        (Arc::clone(&commits), rt.clone(), proxy_cancel.clone());
                    async move {
                        stop.run_until_cancelled(
                            commits.run(|batch| rt.publish(commit_feed::EVENT, &batch)),
                        )
                        .await;
                    }
                });
                let kdb = Arc::new(
                    KvistDbManager::new(&data_dir)?
                        .with_auth_enabled(!runtime_cfg.db_auth_disabled)
                        .with_slow_query_threshold(runtime_cfg.slow_query_threshold())
                        .with_commit_hook(move |project_id, branch, cid| {
                            commits.record(project_id, branch, cid.0);
                        }),
                );
                *kvistdb_holder.lock().await = Some(Arc::clone(&kdb));

                let state = AppState::new(
                    pool.clone(),
                    Arc::clone(&kdb),
                    Arc::clone(&routes),
                    rt.clone(),
                    runtime_cfg.clone(),
                );

                // Reconcile persisted branches and bootstrap initial project if empty.
                reconcile_on_startup(&state).await?;

                // Start the embedded single-port PostgreSQL-wire proxy inside the same binary.
                // KvistDB branches are 64-bit DAG pointers (0 KB idle RAM), so idle auto-freeze is unnecessary.
                let bind_addr: SocketAddr = runtime_cfg.proxy_bind_addr().map_err(|err| {
                    anyhow::anyhow!(
                        "invalid proxy bind address '{}:{}' ({err}). KVIST_PROXY_HOST must be a bind IP (e.g. 127.0.0.1 or 0.0.0.0); use KVIST_PROXY_PUBLIC_HOST for a DNS hostname",
                        runtime_cfg.proxy_host,
                        runtime_cfg.proxy_port
                    )
                })?;
                let proxy_cfg = ProxyConfig {
                    bind_addr,
                    freeze_after: None,
                    stop_after: if runtime_cfg.idle_timeout_secs > 0 {
                        Some(Duration::from_secs(runtime_cfg.idle_timeout_secs))
                    } else {
                        None
                    },
                    idle_check_interval: Duration::from_secs(5),
                    tls: runtime_cfg.proxy_tls_config(),
                    tls_reload_interval: Duration::from_secs(runtime_cfg.proxy_tls_reload_secs),
                    max_connections: runtime_cfg.proxy_max_connections,
                    max_connections_per_branch: runtime_cfg.proxy_max_connections_per_branch,
                    drain_timeout: Duration::from_secs(runtime_cfg.shutdown_drain_secs),
                    require_branch_auth: !runtime_cfg.db_auth_disabled,
                };

                let lifecycle: Arc<dyn BranchLifecycleController> =
                    Arc::new(ControlPlaneLifecycleController {
                        db: pool.clone(),
                        kvistdb: kdb,
                        realtime: rt.clone(),
                    });
                let proxy = ProxyServer::new(proxy_cfg, Arc::clone(&routes), lifecycle);

                let handle = tokio::spawn(async move {
                    if let Err(err) = proxy.run(proxy_cancel).await {
                        tracing::error!(error = %err, "kvist wire proxy exited with error");
                    }
                });
                *proxy_task_holder.lock().await = Some(handle);

                Ok(state)
            }
        })
        .await;

    // Gracefully drain active proxy connections before checkpointing KvistDB stores.
    proxy_shutdown.cancel();
    if let Some(handle) = proxy_task_for_shutdown.lock().await.take() {
        let _ = tokio::time::timeout(
            Duration::from_secs(runtime_cfg.shutdown_drain_secs + 2),
            handle,
        )
        .await;
    }
    // A long restore or backup stops now. Nothing of it is visible yet, and the next start cleans up.
    if let Some(kdb) = kvistdb_for_shutdown.lock().await.as_ref() {
        kdb.stop_long_work();
    }
    server::lifecycle::wait_for_work(Duration::from_secs(runtime_cfg.shutdown_drain_secs)).await;
    if let Some(kdb) = kvistdb_for_shutdown.lock().await.take() {
        kdb.shutdown_all().await;
    }

    result
}

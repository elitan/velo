use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use kvist_core::{BranchLifecycleState, KvistError, Result};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use crate::protocol::{RouteResolution, encode_pg_error, read_startup_message};
use crate::router::BranchRouteTable;

#[derive(Debug, Clone)]
pub struct ProxyConfig {
    pub bind_addr: SocketAddr,
    /// Tier-1 scale-to-zero: freeze idle branch to 0% CPU (< 2ms wake). `None` disables Tier-1.
    pub freeze_after: Option<Duration>,
    /// Tier-2 scale-to-zero: cleanly stop idle branch to 0 MB RAM (~70ms wake). `None` disables Tier-2.
    pub stop_after: Option<Duration>,
    pub idle_check_interval: Duration,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:54320".parse().unwrap(),
            freeze_after: Some(Duration::from_secs(60)),
            stop_after: Some(Duration::from_secs(300)),
            idle_check_interval: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone)]
pub struct WakeOutcome {
    pub backend_port: u16,
    pub wake_ms: f64,
    pub was_frozen: bool,
}

/// Callback interface implemented by the control plane / engine to wake, freeze, and stop branches.
#[async_trait]
pub trait BranchLifecycleController: Send + Sync {
    async fn wake_branch(&self, branch_id: &str) -> Result<WakeOutcome>;
    async fn freeze_branch(&self, branch_id: &str) -> Result<()>;
    async fn stop_branch(&self, branch_id: &str) -> Result<()>;
}

/// Single-port PostgreSQL wire-protocol proxy server.
pub struct ProxyServer {
    config: ProxyConfig,
    routes: Arc<BranchRouteTable>,
    controller: Arc<dyn BranchLifecycleController>,
}

impl ProxyServer {
    pub fn new(
        config: ProxyConfig,
        routes: Arc<BranchRouteTable>,
        controller: Arc<dyn BranchLifecycleController>,
    ) -> Self {
        Self {
            config,
            routes,
            controller,
        }
    }

    pub fn routes(&self) -> &Arc<BranchRouteTable> {
        &self.routes
    }

    /// Bind the TCP listener and run accept + idle reaper loops until `shutdown` fires.
    pub async fn run(&self, shutdown: CancellationToken) -> Result<SocketAddr> {
        let listener = TcpListener::bind(self.config.bind_addr)
            .await
            .map_err(|e| {
                KvistError::Proxy(format!(
                    "failed to bind Postgres proxy on {}: {e}",
                    self.config.bind_addr
                ))
            })?;
        let local_addr = listener.local_addr()?;
        tracing::info!(%local_addr, "kvist postgres wire proxy listening");

        self.serve_listener(listener, shutdown).await?;
        Ok(local_addr)
    }

    /// Serve an already-bound `TcpListener` (handy for tests binding to port 0).
    pub async fn serve_listener(
        &self,
        listener: TcpListener,
        shutdown: CancellationToken,
    ) -> Result<()> {
        let reaper_routes = Arc::clone(&self.routes);
        let reaper_ctrl = Arc::clone(&self.controller);
        let reaper_cfg = self.config.clone();
        let reaper_shutdown = shutdown.clone();

        tokio::spawn(async move {
            run_idle_reaper(reaper_routes, reaper_ctrl, reaper_cfg, reaper_shutdown).await;
        });

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    tracing::info!("kvist postgres wire proxy shutting down");
                    return Ok(());
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, peer)) => {
                            let routes = Arc::clone(&self.routes);
                            let controller = Arc::clone(&self.controller);
                            tokio::spawn(async move {
                                if let Err(err) = handle_client(stream, routes, controller).await {
                                    tracing::debug!(%peer, error = %err, "proxy connection ended with error");
                                }
                            });
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "proxy accept error");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }
        }
    }
}

struct ActiveConnGuard {
    routes: Arc<BranchRouteTable>,
    branch_id: String,
}

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.routes.mark_conn_end(&self.branch_id);
    }
}

async fn handle_client(
    mut client: TcpStream,
    routes: Arc<BranchRouteTable>,
    controller: Arc<dyn BranchLifecycleController>,
) -> Result<()> {
    let _ = client.set_nodelay(true);

    let Some(startup) =
        tokio::time::timeout(Duration::from_secs(10), read_startup_message(&mut client))
            .await
            .map_err(|_| KvistError::Proxy("client startup handshake timed out".into()))??
    else {
        return Ok(());
    };

    let route_token = match &startup.route {
        RouteResolution::Options(t) | RouteResolution::UserSuffix(t) => Some(t.as_str()),
        RouteResolution::Default => None,
    };

    let Some(route) = routes.resolve(route_token) else {
        let requested = route_token.unwrap_or("<default>");
        let err_pkt = encode_pg_error(
            "3D000",
            &format!(
                "Kvist branch '{requested}' was not found. Check branch slug or create it first."
            ),
        );
        let _ = client.write_all(&err_pkt).await;
        return Ok(());
    };

    let branch_id = route.branch_id.clone();
    routes.mark_conn_start(&branch_id);
    let _guard = ActiveConnGuard {
        routes: Arc::clone(&routes),
        branch_id: branch_id.clone(),
    };

    let backend_port = ensure_branch_awake(&branch_id, &routes, &controller, false).await;
    let backend_port = match backend_port {
        Ok(port) => port,
        Err(err) => {
            let err_pkt = encode_pg_error("57P03", &format!("Kvist failed to wake branch: {err}"));
            let _ = client.write_all(&err_pkt).await;
            return Err(err);
        }
    };

    let mut backend = match connect_backend(backend_port).await {
        Ok(s) => s,
        Err(_) => {
            // Backend may have just crashed or swapped — force a coalesced wake & retry once.
            match ensure_branch_awake(&branch_id, &routes, &controller, true).await {
                Ok(new_port) => connect_backend(new_port).await?,
                Err(err) => {
                    let err_pkt = encode_pg_error(
                        "57P03",
                        &format!("Kvist branch backend unavailable: {err}"),
                    );
                    let _ = client.write_all(&err_pkt).await;
                    return Err(err);
                }
            }
        }
    };
    let _ = backend.set_nodelay(true);

    // Forward the rewritten v3 StartupMessage cleanly to upstream PostgreSQL.
    backend
        .write_all(&startup.rewritten_bytes)
        .await
        .map_err(|e| KvistError::Proxy(format!("failed forwarding startup packet: {e}")))?;

    let _ = tokio::io::copy_bidirectional(&mut client, &mut backend).await;
    Ok(())
}

/// Coalesced wake-on-connect: if 50 connections hit a frozen/stopped branch at once,
/// only one wakes Postgres while the rest await the branch's mutex and reuse the ready port.
async fn ensure_branch_awake(
    branch_id: &str,
    routes: &Arc<BranchRouteTable>,
    controller: &Arc<dyn BranchLifecycleController>,
    force: bool,
) -> Result<u16> {
    if !force
        && let Some(current) = routes.get_by_id(branch_id)
        && current.state == BranchLifecycleState::Running
        && current.backend_port > 0
    {
        return Ok(current.backend_port);
    }

    let lock = routes
        .wake_lock(branch_id)
        .ok_or_else(|| KvistError::NotFound(format!("branch {branch_id} disappeared")))?;
    let _guard = lock.lock().await;

    // Double-check after acquiring lock — another concurrent connection may have woken it!
    if !force
        && let Some(current) = routes.get_by_id(branch_id)
        && current.state == BranchLifecycleState::Running
        && current.backend_port > 0
    {
        return Ok(current.backend_port);
    }

    let outcome = controller.wake_branch(branch_id).await?;
    routes.update_backend(
        branch_id,
        outcome.backend_port,
        BranchLifecycleState::Running,
        Some(outcome.wake_ms),
    );
    tracing::info!(
        branch_id,
        port = outcome.backend_port,
        wake_ms = outcome.wake_ms,
        was_frozen = outcome.was_frozen,
        "woke branch on incoming connection"
    );
    Ok(outcome.backend_port)
}

async fn connect_backend(port: u16) -> Result<TcpStream> {
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
        .await
        .map_err(|_| {
            KvistError::Proxy(format!("timed out connecting to backend 127.0.0.1:{port}"))
        })?
        .map_err(|e| {
            KvistError::Proxy(format!(
                "failed connecting to backend 127.0.0.1:{port}: {e}"
            ))
        })
}

async fn run_idle_reaper(
    routes: Arc<BranchRouteTable>,
    controller: Arc<dyn BranchLifecycleController>,
    config: ProxyConfig,
    shutdown: CancellationToken,
) {
    let mut ticker = tokio::time::interval(config.idle_check_interval);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = ticker.tick() => {
                let now = Utc::now();
                for (route, active) in routes.idle_candidates() {
                    if !route.auto_scale_to_zero || active > 0 {
                        continue;
                    }
                    let Ok(idle) = (now - route.last_active_at).to_std() else {
                        continue;
                    };

                    // Tier-2: Full stop (0 MB RAM)
                    if let Some(stop_after) = config.stop_after
                        && idle >= stop_after
                            && matches!(
                                route.state,
                                BranchLifecycleState::Running | BranchLifecycleState::Frozen
                            )
                        {
                            let bid = route.branch_id.clone();
                            let ctrl = Arc::clone(&controller);
                            let r = Arc::clone(&routes);
                            tokio::spawn(async move {
                                if let Some(lock) = r.wake_lock(&bid) {
                                    let _g = lock.lock().await;
                                    // Re-check active connections and idle duration under lock
                                    if r.active_connections(&bid) == 0
                                        && let Some(curr) = r.get_by_id(&bid)
                                        && (Utc::now() - curr.last_active_at)
                                            .to_std()
                                            .map(|d| d >= stop_after)
                                            .unwrap_or(false)
                                        && matches!(
                                            curr.state,
                                            BranchLifecycleState::Running | BranchLifecycleState::Frozen
                                        )
                                        && ctrl.stop_branch(&bid).await.is_ok()
                                    {
                                        r.update_state(&bid, BranchLifecycleState::Stopped);
                                        tracing::info!(branch_id = %bid, "tier-2 auto-stopped idle branch");
                                    }
                                }
                            });
                            continue;
                        }

                    // Tier-1: Freeze (0% CPU, < 2ms wake)
                    if let Some(freeze_after) = config.freeze_after
                        && idle >= freeze_after && route.state == BranchLifecycleState::Running {
                            let bid = route.branch_id.clone();
                            let ctrl = Arc::clone(&controller);
                            let r = Arc::clone(&routes);
                            tokio::spawn(async move {
                                if let Some(lock) = r.wake_lock(&bid) {
                                    let _g = lock.lock().await;
                                    if r.active_connections(&bid) == 0
                                        && let Some(curr) = r.get_by_id(&bid)
                                        && (Utc::now() - curr.last_active_at)
                                            .to_std()
                                            .map(|d| d >= freeze_after)
                                            .unwrap_or(false)
                                        && curr.state == BranchLifecycleState::Running
                                        && ctrl.freeze_branch(&bid).await.is_ok()
                                    {
                                        r.update_state(&bid, BranchLifecycleState::Frozen);
                                        tracing::info!(branch_id = %bid, "tier-1 auto-froze idle branch");
                                    }
                                }
                            });
                        }
                }
            }
        }
    }
}

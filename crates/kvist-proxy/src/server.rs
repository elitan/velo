use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use dashmap::DashMap;
use kvist_core::{BranchLifecycleState, KvistError, Result};
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;

use crate::protocol::{
    CancelRequest, HandshakeStep, KeySniffingStream, RouteResolution, encode_pg_error,
    read_handshake_step, reject_unknown_branch_scram,
};
use crate::router::BranchRouteTable;
use crate::sni::route_key_from_sni;

/// Optional TLS termination settings for PostgreSQL `SSLRequest` connections.
#[derive(Debug, Clone)]
pub struct ProxyTlsConfig {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    /// When true, plaintext v3 `StartupMessage` without `SSLRequest` is rejected with SQLSTATE 28000.
    pub require_tls: bool,
    /// Optional base domain for SNI branch routing (e.g. `db.example.com` -> `pr-42.db.example.com`).
    pub sni_base_domain: Option<String>,
}

impl ProxyTlsConfig {
    pub fn load_acceptor(&self) -> Result<TlsAcceptor> {
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&self.cert_path)
            .map_err(|e| {
                KvistError::Proxy(format!(
                    "failed reading TLS cert {}: {e}",
                    self.cert_path.display()
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| {
                KvistError::Proxy(format!(
                    "invalid PEM certificate in {}: {e}",
                    self.cert_path.display()
                ))
            })?;

        if certs.is_empty() {
            return Err(KvistError::Proxy(format!(
                "no certificates found in {}",
                self.cert_path.display()
            )));
        }

        let key = PrivateKeyDer::from_pem_file(&self.key_path).map_err(|e| {
            KvistError::Proxy(format!(
                "failed reading TLS private key {}: {e}",
                self.key_path.display()
            ))
        })?;

        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_cfg = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| KvistError::Proxy(format!("TLS protocol config error: {e}")))?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| KvistError::Proxy(format!("invalid TLS cert/key pair: {e}")))?;

        Ok(TlsAcceptor::from(Arc::new(server_cfg)))
    }
}

#[derive(Debug, Clone)]
pub struct ProxyConfig {
    pub bind_addr: SocketAddr,
    /// Tier-1 scale-to-zero: freeze idle branch to 0% CPU (< 2ms wake). `None` disables Tier-1.
    pub freeze_after: Option<Duration>,
    /// Tier-2 scale-to-zero: cleanly stop idle branch to 0 MB RAM (~70ms wake). `None` disables Tier-2.
    pub stop_after: Option<Duration>,
    pub idle_check_interval: Duration,
    /// Optional TLS termination on PostgreSQL `SSLRequest`.
    pub tls: Option<ProxyTlsConfig>,
    /// Maximum concurrent TCP connections accepted by the proxy globally.
    pub max_connections: usize,
    /// Maximum concurrent TCP connections allowed to a single branch.
    pub max_connections_per_branch: usize,
    /// Grace period on shutdown to let active queries drain before returning.
    pub drain_timeout: Duration,
    /// When true (default), unknown branch routes run a dummy SCRAM-SHA-256 handshake and reject
    /// with SQLSTATE `28P01` so clients cannot enumerate existing branches.
    pub require_branch_auth: bool,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:54320".parse().unwrap(),
            freeze_after: Some(Duration::from_secs(60)),
            stop_after: Some(Duration::from_secs(300)),
            idle_check_interval: Duration::from_secs(5),
            tls: None,
            max_connections: 1024,
            max_connections_per_branch: 256,
            drain_timeout: Duration::from_secs(5),
            require_branch_auth: true,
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

struct SharedProxyRuntime {
    routes: Arc<BranchRouteTable>,
    controller: Arc<dyn BranchLifecycleController>,
    /// Maps `(backend_pid, secret_key) -> backend_port` for `CancelRequest` forwarding.
    cancel_keys: DashMap<(i32, i32), u16>,
    tls_acceptor: Option<TlsAcceptor>,
    require_tls: bool,
    sni_base_domain: Option<String>,
    global_semaphore: Arc<Semaphore>,
    max_connections_per_branch: usize,
    require_branch_auth: bool,
    in_flight: AtomicUsize,
    drain_notify: Notify,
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
        tracing::info!(
            %local_addr,
            tls = self.config.tls.is_some(),
            max_connections = self.config.max_connections,
            "kvist postgres wire proxy listening"
        );

        self.serve_listener(listener, shutdown).await?;
        Ok(local_addr)
    }

    /// Serve an already-bound `TcpListener` (handy for tests binding to port 0).
    pub async fn serve_listener(
        &self,
        listener: TcpListener,
        shutdown: CancellationToken,
    ) -> Result<()> {
        let (tls_acceptor, require_tls, sni_base_domain) = match &self.config.tls {
            Some(tls_cfg) => (
                Some(tls_cfg.load_acceptor()?),
                tls_cfg.require_tls,
                tls_cfg.sni_base_domain.clone(),
            ),
            None => (None, false, None),
        };

        let runtime = Arc::new(SharedProxyRuntime {
            routes: Arc::clone(&self.routes),
            controller: Arc::clone(&self.controller),
            cancel_keys: DashMap::new(),
            tls_acceptor,
            require_tls,
            sni_base_domain,
            global_semaphore: Arc::new(Semaphore::new(self.config.max_connections.max(1))),
            max_connections_per_branch: self.config.max_connections_per_branch.max(1),
            require_branch_auth: self.config.require_branch_auth,
            in_flight: AtomicUsize::new(0),
            drain_notify: Notify::new(),
        });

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
                    let active = runtime.in_flight.load(Ordering::SeqCst);
                    if active > 0 && !self.config.drain_timeout.is_zero() {
                        tracing::info!(
                            active,
                            timeout_ms = self.config.drain_timeout.as_millis(),
                            "kvist postgres wire proxy draining active connections"
                        );
                        let _ = tokio::time::timeout(self.config.drain_timeout, async {
                            while runtime.in_flight.load(Ordering::SeqCst) > 0 {
                                runtime.drain_notify.notified().await;
                            }
                        })
                        .await;
                    }
                    tracing::info!("kvist postgres wire proxy stopped");
                    return Ok(());
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((mut stream, peer)) => {
                            let Ok(permit) = Arc::clone(&runtime.global_semaphore).try_acquire_owned() else {
                                tracing::warn!(%peer, "proxy rejected connection: global max_connections reached");
                                tokio::spawn(async move {
                                    let _ = reject_before_startup(
                                        &mut stream,
                                        "53300",
                                        "Kvist proxy max_connections limit reached. Try again shortly.",
                                    )
                                    .await;
                                });
                                continue;
                            };

                            let rt = Arc::clone(&runtime);
                            rt.in_flight.fetch_add(1, Ordering::SeqCst);
                            tokio::spawn(async move {
                                let _task_guard = InFlightGuard {
                                    runtime: Arc::clone(&rt),
                                    _permit: permit,
                                };
                                if let Err(err) = handle_client(stream, rt).await {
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

struct InFlightGuard {
    runtime: Arc<SharedProxyRuntime>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.runtime.in_flight.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.runtime.drain_notify.notify_waiters();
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

struct CancelKeyGuard {
    runtime: Arc<SharedProxyRuntime>,
    key: std::sync::Mutex<Option<(i32, i32)>>,
}

impl Drop for CancelKeyGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.key.lock()
            && let Some(k) = g.take()
        {
            self.runtime.cancel_keys.remove(&k);
        }
    }
}

/// Read the client's initial packet so `psql`/`tokio-postgres` cleanly parses the FATAL ErrorResponse
/// even if the client first sent `SSLRequest`.
async fn reject_before_startup(
    client: &mut TcpStream,
    sqlstate: &str,
    message: &str,
) -> Result<()> {
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        if let Ok(HandshakeStep::SslRequested) = read_handshake_step(client).await {
            let _ = client.write_all(b"N").await;
            let _ = read_handshake_step(client).await;
        }
    })
    .await;
    let err_pkt = encode_pg_error(sqlstate, message);
    let _ = client.write_all(&err_pkt).await;
    Ok(())
}

async fn handle_client(mut client: TcpStream, runtime: Arc<SharedProxyRuntime>) -> Result<()> {
    let _ = client.set_nodelay(true);

    // Step 1: negotiate optional TLS via PostgreSQL `SSLRequest`
    let first = tokio::time::timeout(Duration::from_secs(10), read_handshake_step(&mut client))
        .await
        .map_err(|_| KvistError::Proxy("client startup handshake timed out".into()))??;

    match first {
        HandshakeStep::Eof => Ok(()),
        HandshakeStep::Cancel(cancel) => forward_cancel_request(&runtime, cancel).await,
        HandshakeStep::SslRequested => {
            if let Some(ref acceptor) = runtime.tls_acceptor {
                client
                    .write_all(b"S")
                    .await
                    .map_err(|e| KvistError::Proxy(format!("failed accepting SSL: {e}")))?;
                let mut tls_stream =
                    tokio::time::timeout(Duration::from_secs(10), acceptor.accept(client))
                        .await
                        .map_err(|_| KvistError::Proxy("TLS handshake timed out".into()))?
                        .map_err(|e| KvistError::Proxy(format!("TLS handshake failed: {e}")))?;
                let sni = tls_stream.get_ref().1.server_name().map(ToOwned::to_owned);

                let next = tokio::time::timeout(
                    Duration::from_secs(10),
                    read_handshake_step(&mut tls_stream),
                )
                .await
                .map_err(|_| KvistError::Proxy("post-TLS startup handshake timed out".into()))??;

                match next {
                    HandshakeStep::Eof => Ok(()),
                    HandshakeStep::Cancel(cancel) => forward_cancel_request(&runtime, cancel).await,
                    HandshakeStep::Startup(startup) => {
                        proxy_startup_stream(tls_stream, startup, sni, runtime).await
                    }
                    HandshakeStep::SslRequested => Err(KvistError::Proxy(
                        "unexpected repeated SSLRequest inside TLS stream".into(),
                    )),
                }
            } else {
                client
                    .write_all(b"N")
                    .await
                    .map_err(|e| KvistError::Proxy(format!("failed declining SSL: {e}")))?;
                let next =
                    tokio::time::timeout(Duration::from_secs(10), read_handshake_step(&mut client))
                        .await
                        .map_err(|_| {
                            KvistError::Proxy("client startup handshake timed out".into())
                        })??;
                match next {
                    HandshakeStep::Eof => Ok(()),
                    HandshakeStep::Cancel(cancel) => forward_cancel_request(&runtime, cancel).await,
                    HandshakeStep::Startup(startup) => {
                        proxy_startup_stream(client, startup, None, runtime).await
                    }
                    HandshakeStep::SslRequested => {
                        Err(KvistError::Proxy("unexpected repeated SSLRequest".into()))
                    }
                }
            }
        }
        HandshakeStep::Startup(startup) => {
            if runtime.require_tls {
                let err_pkt = encode_pg_error(
                    "28000",
                    "TLS is required by Kvist proxy. Reconnect with sslmode=require.",
                );
                let _ = client.write_all(&err_pkt).await;
                return Ok(());
            }
            proxy_startup_stream(client, startup, None, runtime).await
        }
    }
}

async fn forward_cancel_request(runtime: &SharedProxyRuntime, cancel: CancelRequest) -> Result<()> {
    let Some(entry) = runtime.cancel_keys.get(&(cancel.pid, cancel.secret_key)) else {
        tracing::debug!(
            pid = cancel.pid,
            "ignoring CancelRequest for unknown backend key"
        );
        return Ok(());
    };
    let backend_port = *entry.value();
    drop(entry);

    let mut backend = connect_backend(backend_port).await?;
    backend
        .write_all(&cancel.raw_bytes)
        .await
        .map_err(|e| KvistError::Proxy(format!("failed forwarding CancelRequest: {e}")))?;
    let _ = backend.flush().await;
    tracing::debug!(
        pid = cancel.pid,
        backend_port,
        "forwarded PostgreSQL CancelRequest to branch backend"
    );
    Ok(())
}

async fn proxy_startup_stream<S>(
    mut client: S,
    startup: crate::protocol::ParsedStartup,
    sni: Option<String>,
    runtime: Arc<SharedProxyRuntime>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Only derive a branch route from TLS SNI when `sni_base_domain` is explicitly configured;
    // otherwise TLS to `db.example.com` would misroute the default branch to a branch named `"db"`.
    let sni_route = runtime.sni_base_domain.as_deref().and_then(|base| {
        sni.as_deref()
            .and_then(|host| route_key_from_sni(host, Some(base)))
    });

    let route_token = match &startup.route {
        RouteResolution::Options(t) | RouteResolution::UserSuffix(t) => Some(t.as_str()),
        RouteResolution::Default => sni_route.as_deref(),
    };

    let Some(route) = runtime.routes.resolve(route_token) else {
        if runtime.require_branch_auth {
            let _ = reject_unknown_branch_scram(&mut client, &startup.user).await;
            return Ok(());
        }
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

    if runtime.routes.active_connections(&branch_id) as usize >= runtime.max_connections_per_branch
    {
        tracing::warn!(
            branch = %route.branch_slug,
            limit = runtime.max_connections_per_branch,
            "proxy rejected connection: branch max_connections reached"
        );
        let msg = if runtime.require_branch_auth {
            "Kvist proxy connection limit reached. Try again shortly.".to_string()
        } else {
            format!(
                "Kvist branch '{}' reached max_connections ({}).",
                route.branch_slug, runtime.max_connections_per_branch
            )
        };
        let err_pkt = encode_pg_error("53300", &msg);
        let _ = client.write_all(&err_pkt).await;
        return Ok(());
    }

    runtime.routes.mark_conn_start(&branch_id);
    let _guard = ActiveConnGuard {
        routes: Arc::clone(&runtime.routes),
        branch_id: branch_id.clone(),
    };

    let backend_port =
        ensure_branch_awake(&branch_id, &runtime.routes, &runtime.controller, false).await;
    let mut active_port = match backend_port {
        Ok(port) => port,
        Err(err) => {
            tracing::warn!(branch = %route.branch_slug, error = %err, "proxy failed to wake branch");
            let msg = if runtime.require_branch_auth {
                "Kvist database backend temporarily unavailable.".to_string()
            } else {
                format!("Kvist failed to wake branch: {err}")
            };
            let err_pkt = encode_pg_error("57P03", &msg);
            let _ = client.write_all(&err_pkt).await;
            return Err(err);
        }
    };

    let mut backend = match connect_backend(active_port).await {
        Ok(s) => s,
        Err(_) => {
            match ensure_branch_awake(&branch_id, &runtime.routes, &runtime.controller, true).await
            {
                Ok(new_port) => {
                    active_port = new_port;
                    connect_backend(new_port).await?
                }
                Err(err) => {
                    tracing::warn!(branch = %route.branch_slug, error = %err, "proxy branch backend unavailable");
                    let msg = if runtime.require_branch_auth {
                        "Kvist database backend temporarily unavailable.".to_string()
                    } else {
                        format!("Kvist branch backend unavailable: {err}")
                    };
                    let err_pkt = encode_pg_error("57P03", &msg);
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

    // Passively sniff BackendKeyData ('K') so CancelRequest packets can be routed to `active_port`.
    let cancel_guard = Arc::new(CancelKeyGuard {
        runtime: Arc::clone(&runtime),
        key: std::sync::Mutex::new(None),
    });
    let cancel_guard_cb = Arc::clone(&cancel_guard);
    let runtime_cb = Arc::clone(&runtime);
    let mut wrapped_client = KeySniffingStream::new(client, move |pid, secret_key| {
        runtime_cb
            .cancel_keys
            .insert((pid, secret_key), active_port);
        if let Ok(mut g) = cancel_guard_cb.key.lock() {
            *g = Some((pid, secret_key));
        }
    });

    let _ = tokio::io::copy_bidirectional(&mut wrapped_client, &mut backend).await;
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

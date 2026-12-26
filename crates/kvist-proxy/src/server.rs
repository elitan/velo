use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use dashmap::DashMap;
use kvist_core::{BranchLifecycleState, KvistError, Result};
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;

use crate::protocol::{
    CancelRequest, HandshakeStep, KeySniffingStream, MAX_STARTUP_LEN, RouteResolution,
    encode_pg_error, read_handshake_step, reject_unknown_branch_scram, startup_with_client_addr,
};
use crate::router::{BranchRouteTable, ConnStart};
use crate::sni::route_key_from_sni;

/// How long a client may take to notice that its session has ended. After that the proxy hangs up.
const LINGER: Duration = Duration::from_secs(3);

/// If a client takes no data for this long, look whether its session has ended.
const STALLED: Duration = Duration::from_secs(5);

/// How long a client may take to read the last answers of a session that has ended.
const LAST_ANSWERS: Duration = Duration::from_secs(30);

/// How many clients above `max_connections` are told why they are turned away, at the same time.
/// All others are just disconnected.
const MAX_REJECTIONS: usize = 64;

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
        let (acceptor, _) = self.load_acceptor_with_fingerprint()?;
        Ok(acceptor)
    }

    pub(crate) fn load_acceptor_with_fingerprint(&self) -> Result<(TlsAcceptor, [u8; 32])> {
        let cert_bytes = std::fs::read(&self.cert_path).map_err(|e| {
            KvistError::Proxy(format!(
                "failed reading TLS cert {}: {e}",
                self.cert_path.display()
            ))
        })?;
        let key_bytes = std::fs::read(&self.key_path).map_err(|e| {
            KvistError::Proxy(format!(
                "failed reading TLS private key {}: {e}",
                self.key_path.display()
            ))
        })?;
        let fingerprint = fingerprint_pem_pair(&cert_bytes, &key_bytes);
        let acceptor = self.build_acceptor_from_bytes(&cert_bytes, &key_bytes)?;
        Ok((acceptor, fingerprint))
    }

    pub(crate) fn build_acceptor_from_bytes(
        &self,
        cert_bytes: &[u8],
        key_bytes: &[u8],
    ) -> Result<TlsAcceptor> {
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_bytes)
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

        let key = PrivateKeyDer::from_pem_slice(key_bytes).map_err(|e| {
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

fn fingerprint_pem_pair(cert_bytes: &[u8], key_bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update((cert_bytes.len() as u64).to_le_bytes());
    hasher.update(cert_bytes);
    hasher.update((key_bytes.len() as u64).to_le_bytes());
    hasher.update(key_bytes);
    hasher.finalize().into()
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
    /// Periodic interval to check TLS cert/key files for live certificate rotation.
    /// Set to `Duration::ZERO` to disable periodic checks (`SIGHUP` still triggers reload on Unix).
    pub tls_reload_interval: Duration,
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
            tls_reload_interval: Duration::from_secs(30),
            max_connections: 1024,
            max_connections_per_branch: 256,
            drain_timeout: Duration::from_secs(5),
            require_branch_auth: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WakeOutcome {
    pub wake_ms: f64,
    pub was_frozen: bool,
}

/// Callback interface implemented by the control plane / engine to connect to, wake, freeze, and
/// stop branches.
#[async_trait]
pub trait BranchLifecycleController: Send + Sync {
    /// Open a connection to the Postgres server of a branch, which runs in this process. Fails if
    /// the branch is not running.
    fn connect_branch(&self, branch_id: &str) -> Result<DuplexStream>;
    async fn wake_branch(&self, branch_id: &str) -> Result<WakeOutcome>;
    async fn freeze_branch(&self, branch_id: &str) -> Result<()>;
    async fn stop_branch(&self, branch_id: &str) -> Result<()>;
}

struct SharedProxyRuntime {
    routes: Arc<BranchRouteTable>,
    controller: Arc<dyn BranchLifecycleController>,
    /// Maps `(backend_pid, secret_key) -> branch_id` for `CancelRequest` forwarding.
    cancel_keys: DashMap<(i32, i32), String>,
    tls_acceptor: Option<Arc<RwLock<TlsAcceptor>>>,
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
        let (tls_acceptor, initial_tls_fp, require_tls, sni_base_domain) = match &self.config.tls {
            Some(tls_cfg) => {
                let (acceptor, fp) = tls_cfg.load_acceptor_with_fingerprint()?;
                (
                    Some(Arc::new(RwLock::new(acceptor))),
                    Some(fp),
                    tls_cfg.require_tls,
                    tls_cfg.sni_base_domain.clone(),
                )
            }
            None => (None, None, false, None),
        };

        if let (Some(tls_cfg), Some(acceptor_lock), Some(fp)) = (
            self.config.tls.clone(),
            tls_acceptor.clone(),
            initial_tls_fp,
        ) {
            // Register SIGHUP synchronously before entering the accept loop so signals arriving
            // right after startup cannot race with task scheduling.
            #[cfg(unix)]
            let sighup =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();
            let reload_interval = self.config.tls_reload_interval;
            let reload_shutdown = shutdown.clone();
            tokio::spawn(async move {
                run_tls_reloader(
                    tls_cfg,
                    acceptor_lock,
                    fp,
                    reload_interval,
                    #[cfg(unix)]
                    sighup,
                    reload_shutdown,
                )
                .await;
            });
        }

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
        let rejections = Arc::new(Semaphore::new(MAX_REJECTIONS));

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
                            loop {
                                // Listen before looking, or the last connection can end in between.
                                let mut ended = std::pin::pin!(runtime.drain_notify.notified());
                                ended.as_mut().enable();
                                if runtime.in_flight.load(Ordering::SeqCst) == 0 {
                                    break;
                                }
                                ended.await;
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
                                let Ok(rejection) = Arc::clone(&rejections).try_acquire_owned() else {
                                    continue;
                                };
                                tokio::spawn(async move {
                                    let _rejection = rejection;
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
    turn_away(client, sqlstate, message).await;
    Ok(())
}

/// Tell a client why it can't log in. One that does not read must not keep its connection slot:
/// what it was sent before, like the answer to its protocol options, can fill the buffers.
async fn turn_away<S: AsyncWrite + Unpin>(client: &mut S, sqlstate: &str, message: &str) {
    let error = encode_pg_error(sqlstate, message);
    let _ = tokio::time::timeout(LINGER, client.write_all(&error)).await;
}

/// Notice clients whose machine or network disappeared without a word: within two minutes if they
/// were idle. If data was on its way, the system decides for how long to send it again.
fn detect_dead_peer(client: &TcpStream) -> std::io::Result<()> {
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(10))
        .with_retries(6);
    SockRef::from(client).set_tcp_keepalive(&keepalive)
}

async fn handle_client(mut client: TcpStream, runtime: Arc<SharedProxyRuntime>) -> Result<()> {
    let _ = client.set_nodelay(true);
    if let Err(err) = detect_dead_peer(&client) {
        tracing::debug!(error = %err, "failed to enable TCP keepalive");
    }
    let peer = client.peer_addr().ok();

    // Step 1: negotiate optional TLS via PostgreSQL `SSLRequest`
    let first = tokio::time::timeout(Duration::from_secs(10), read_handshake_step(&mut client))
        .await
        .map_err(|_| KvistError::Proxy("client startup handshake timed out".into()))??;

    match first {
        HandshakeStep::Eof => Ok(()),
        HandshakeStep::Cancel(cancel) => forward_cancel_request(&runtime, cancel).await,
        HandshakeStep::SslRequested => {
            let acceptor = runtime
                .tls_acceptor
                .as_ref()
                .map(|lock| lock.read().unwrap_or_else(|e| e.into_inner()).clone());
            if let Some(acceptor) = acceptor {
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
                        proxy_startup_stream(tls_stream, peer, startup, sni, runtime).await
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
                        proxy_startup_stream(client, peer, startup, None, runtime).await
                    }
                    HandshakeStep::SslRequested => {
                        Err(KvistError::Proxy("unexpected repeated SSLRequest".into()))
                    }
                }
            }
        }
        HandshakeStep::Startup(startup) => {
            if runtime.require_tls {
                turn_away(
                    &mut client,
                    "28000",
                    "TLS is required by Kvist proxy. Reconnect with sslmode=require.",
                )
                .await;
                return Ok(());
            }
            proxy_startup_stream(client, peer, startup, None, runtime).await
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
    let branch_id = entry.value().clone();
    drop(entry);

    let mut backend = runtime.controller.connect_branch(&branch_id)?;
    backend
        .write_all(&cancel.raw_bytes)
        .await
        .map_err(|e| KvistError::Proxy(format!("failed forwarding CancelRequest: {e}")))?;
    let _ = backend.flush().await;
    tracing::debug!(
        pid = cancel.pid,
        branch_id,
        "forwarded PostgreSQL CancelRequest to branch backend"
    );
    Ok(())
}

async fn proxy_startup_stream<S>(
    mut client: S,
    peer: Option<SocketAddr>,
    startup: crate::protocol::ParsedStartup,
    sni: Option<String>,
    runtime: Arc<SharedProxyRuntime>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // The rewritten packet can be longer than the one of the client. Look at it before the branch:
    // if only the server of a branch refused it, clients could tell which branches exist.
    let packet = match &peer {
        Some(addr) => startup_with_client_addr(&startup.rewritten_bytes, addr),
        None => startup.rewritten_bytes,
    };
    if packet.len() > MAX_STARTUP_LEN {
        return Err(KvistError::Proxy(format!(
            "startup packet too long for a branch: {}",
            packet.len()
        )));
    }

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
        turn_away(
            &mut client,
            "3D000",
            &format!(
                "Kvist branch '{requested}' was not found. Check branch slug or create it first."
            ),
        )
        .await;
        return Ok(());
    };

    let branch_id = route.branch_id.clone();

    let started = (runtime.routes).try_conn_start(&branch_id, runtime.max_connections_per_branch);
    let ConnStart::Counted(_guard) = started else {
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
        turn_away(&mut client, "53300", &msg).await;
        return Ok(());
    };

    let mut backend = match open_backend(&branch_id, &runtime).await {
        Ok(stream) => stream,
        Err(err) => {
            tracing::warn!(branch = %route.branch_slug, error = %err, "proxy failed to wake branch");
            let msg = if runtime.require_branch_auth {
                "Kvist database backend temporarily unavailable.".to_string()
            } else {
                format!("Kvist failed to wake branch: {err}")
            };
            turn_away(&mut client, "57P03", &msg).await;
            return Err(err);
        }
    };

    // Forward the rewritten v3 StartupMessage cleanly to upstream PostgreSQL.
    backend
        .write_all(&packet)
        .await
        .map_err(|e| KvistError::Proxy(format!("failed forwarding startup packet: {e}")))?;

    // Passively sniff BackendKeyData ('K') so CancelRequest packets can be routed to this branch.
    let cancel_guard = Arc::new(CancelKeyGuard {
        runtime: Arc::clone(&runtime),
        key: std::sync::Mutex::new(None),
    });
    let cancel_guard_cb = Arc::clone(&cancel_guard);
    let runtime_cb = Arc::clone(&runtime);
    let mut wrapped_client = KeySniffingStream::new(client, move |pid, secret_key| {
        runtime_cb
            .cancel_keys
            .insert((pid, secret_key), branch_id.clone());
        if let Ok(mut g) = cancel_guard_cb.key.lock() {
            *g = Some((pid, secret_key));
        }
    });

    relay(&mut wrapped_client, backend).await;
    Ok(())
}

/// Why nothing more comes from the client.
enum NoMoreRequests {
    /// It may still want the answers.
    ClientDone,
    ClientLost,
    /// Its last answers may still be on their way.
    BackendGone,
}

/// Copy in both directions until the session is over.
///
/// It is over when the backend closes it, whatever the client does then: one that never hangs up,
/// or never reads, must not keep its connection slot. It is not over when only the client stops
/// sending.
pub(crate) async fn relay<C: AsyncRead + AsyncWrite + Unpin>(
    client: &mut C,
    backend: DuplexStream,
) {
    let (mut from_client, mut to_client) = tokio::io::split(client);
    let (mut from_backend, mut to_backend) = tokio::io::split(backend);
    // The client did not take an answer for a while.
    let stalled = Notify::new();

    {
        let mut requests = std::pin::pin!(async {
            let mut buf = vec![0; 8 * 1024];
            loop {
                let read = tokio::select! {
                    read = from_client.read(&mut buf) => read,
                    // Writing nothing only fails if the other side is gone.
                    () = stalled.notified() => match to_backend.write(&[]).await {
                        Ok(_) => continue,
                        Err(_) => return NoMoreRequests::BackendGone,
                    },
                };
                let len = match read {
                    Ok(0) => break,
                    Ok(len) => len,
                    Err(_) => return NoMoreRequests::ClientLost,
                };
                if to_backend.write_all(&buf[..len]).await.is_err() {
                    return NoMoreRequests::BackendGone;
                }
            }
            let _ = to_backend.shutdown().await;
            NoMoreRequests::ClientDone
        });
        let mut answers = std::pin::pin!(async {
            let mut buf = vec![0; 8 * 1024];
            loop {
                let len = match from_backend.read(&mut buf).await {
                    Ok(0) | Err(_) => return true,
                    Ok(len) => len,
                };
                let mut sending = std::pin::pin!(async {
                    to_client.write_all(&buf[..len]).await?;
                    to_client.flush().await
                });
                let sent = loop {
                    match tokio::time::timeout(STALLED, &mut sending).await {
                        Ok(sent) => break sent,
                        Err(_) => stalled.notify_one(),
                    }
                };
                if sent.is_err() {
                    return false;
                }
            }
        });
        let client_is_there = tokio::select! {
            sent = &mut answers => sent,
            why = &mut requests => match why {
                NoMoreRequests::ClientDone => answers.await,
                NoMoreRequests::ClientLost => false,
                NoMoreRequests::BackendGone => {
                    tokio::time::timeout(LAST_ANSWERS, answers).await.unwrap_or(false)
                }
            },
        };
        if !client_is_there {
            return;
        }
    }

    // Closing a socket with unread data would throw away what the client did not read yet.
    let _ = tokio::time::timeout(LINGER, async {
        to_client.shutdown().await?;
        tokio::io::copy(&mut from_client, &mut tokio::io::sink()).await
    })
    .await;
}

/// Connect to a branch, waking it first if necessary.
async fn open_backend(branch_id: &str, runtime: &SharedProxyRuntime) -> Result<DuplexStream> {
    let (routes, controller) = (&runtime.routes, &runtime.controller);
    ensure_branch_awake(branch_id, routes, controller, false).await?;
    if let Ok(stream) = controller.connect_branch(branch_id) {
        return Ok(stream);
    }
    // It was stopped without the route table knowing.
    ensure_branch_awake(branch_id, routes, controller, true).await?;
    controller.connect_branch(branch_id)
}

/// Coalesced wake-on-connect: if 50 connections hit a frozen/stopped branch at once,
/// only one wakes Postgres while the rest await the branch's mutex.
async fn ensure_branch_awake(
    branch_id: &str,
    routes: &Arc<BranchRouteTable>,
    controller: &Arc<dyn BranchLifecycleController>,
    force: bool,
) -> Result<()> {
    if !force
        && let Some(current) = routes.get_by_id(branch_id)
        && current.state == BranchLifecycleState::Running
    {
        return Ok(());
    }

    let lock = routes
        .wake_lock(branch_id)
        .ok_or_else(|| KvistError::NotFound(format!("branch {branch_id} disappeared")))?;
    let _guard = lock.lock().await;

    if !force
        && let Some(current) = routes.get_by_id(branch_id)
        && current.state == BranchLifecycleState::Running
    {
        return Ok(());
    }

    let outcome = controller.wake_branch(branch_id).await?;
    routes.mark_running(branch_id, Some(outcome.wake_ms));
    tracing::info!(
        branch_id,
        wake_ms = outcome.wake_ms,
        was_frozen = outcome.was_frozen,
        "woke branch on incoming connection"
    );
    Ok(())
}

async fn reload_tls_if_changed(
    tls_cfg: &ProxyTlsConfig,
    acceptor_lock: &Arc<RwLock<TlsAcceptor>>,
    last_fingerprint: &mut [u8; 32],
    force: bool,
) {
    let cert_bytes = match tokio::fs::read(&tls_cfg.cert_path).await {
        Ok(b) => b,
        Err(err) => {
            tracing::warn!(
                cert = %tls_cfg.cert_path.display(),
                error = %err,
                "TLS cert reload failed reading certificate file; keeping previous certificate"
            );
            return;
        }
    };
    let key_bytes = match tokio::fs::read(&tls_cfg.key_path).await {
        Ok(b) => b,
        Err(err) => {
            tracing::warn!(
                key = %tls_cfg.key_path.display(),
                error = %err,
                "TLS cert reload failed reading private key file; keeping previous certificate"
            );
            return;
        }
    };

    let fp = fingerprint_pem_pair(&cert_bytes, &key_bytes);
    if !force && fp == *last_fingerprint {
        return;
    }

    match tls_cfg.build_acceptor_from_bytes(&cert_bytes, &key_bytes) {
        Ok(next_acceptor) => {
            {
                let mut guard = acceptor_lock.write().unwrap_or_else(|e| e.into_inner());
                *guard = next_acceptor;
            }
            *last_fingerprint = fp;
            tracing::info!(
                cert = %tls_cfg.cert_path.display(),
                key = %tls_cfg.key_path.display(),
                forced = force,
                "reloaded proxy TLS certificate"
            );
        }
        Err(err) => {
            tracing::warn!(
                cert = %tls_cfg.cert_path.display(),
                key = %tls_cfg.key_path.display(),
                error = %err,
                "TLS cert reload failed validation (mid-write or mismatched pair); keeping previous valid certificate"
            );
        }
    }
}

async fn run_tls_reloader(
    tls_cfg: ProxyTlsConfig,
    acceptor_lock: Arc<RwLock<TlsAcceptor>>,
    mut last_fingerprint: [u8; 32],
    reload_interval: Duration,
    #[cfg(unix)] mut sighup: Option<tokio::signal::unix::Signal>,
    shutdown: CancellationToken,
) {
    let mut ticker = if !reload_interval.is_zero() {
        let mut interval = tokio::time::interval(reload_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await; // consume immediate first tick
        Some(interval)
    } else {
        None
    };

    loop {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                Some(()) = async {
                    match sighup.as_mut() {
                        Some(sig) => sig.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    reload_tls_if_changed(&tls_cfg, &acceptor_lock, &mut last_fingerprint, true).await;
                }
                _ = async {
                    match ticker.as_mut() {
                        Some(t) => t.tick().await,
                        None => std::future::pending().await,
                    }
                } => {
                    reload_tls_if_changed(&tls_cfg, &acceptor_lock, &mut last_fingerprint, false).await;
                }
            }
        }
        #[cfg(not(unix))]
        {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = async {
                    match ticker.as_mut() {
                        Some(t) => t.tick().await,
                        None => std::future::pending().await,
                    }
                } => {
                    reload_tls_if_changed(&tls_cfg, &acceptor_lock, &mut last_fingerprint, false).await;
                }
            }
        }
    }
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
                            let (routes, ctrl) = (Arc::clone(&routes), Arc::clone(&controller));
                            tokio::spawn(async move {
                                let bid = &route.branch_id;
                                let stopped = BranchLifecycleState::Stopped;
                                park_if_idle(&routes, bid, stop_after, stopped, ctrl.stop_branch(bid)).await;
                            });
                            continue;
                        }

                    // Tier-1: Freeze (0% CPU, < 2ms wake)
                    if let Some(freeze_after) = config.freeze_after
                        && idle >= freeze_after && route.state == BranchLifecycleState::Running {
                            let (routes, ctrl) = (Arc::clone(&routes), Arc::clone(&controller));
                            tokio::spawn(async move {
                                let bid = &route.branch_id;
                                let frozen = BranchLifecycleState::Frozen;
                                park_if_idle(&routes, bid, freeze_after, frozen, ctrl.freeze_branch(bid)).await;
                            });
                        }
                }
            }
        }
    }
}

/// Freeze or stop a branch with `work`, unless somebody uses it.
async fn park_if_idle(
    routes: &BranchRouteTable,
    branch_id: &str,
    idle_for: Duration,
    parked: BranchLifecycleState,
    work: impl Future<Output = Result<()>>,
) {
    let Some(lock) = routes.wake_lock(branch_id) else {
        return;
    };
    let _guard = lock.lock().await;
    let Some(before) = routes.park_if_idle(branch_id, idle_for, parked) else {
        return;
    };
    match work.await {
        Ok(()) => tracing::info!(branch_id, state = ?parked, "parked idle branch"),
        Err(err) => {
            tracing::warn!(branch_id, state = ?parked, error = %err, "failed to park idle branch");
            routes.unpark(branch_id, parked, before);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_client_that_never_reads_does_not_keep_a_session_that_ended() {
        let (client, mut proxy_side) = tokio::io::duplex(1_024);
        let (proxy_backend, mut backend) = tokio::io::duplex(64 * 1024);
        let relayed = tokio::spawn(async move { relay(&mut proxy_side, proxy_backend).await });
        // More than fits into the first buffer, so some of it stays in the second.
        backend.write_all(&[7; 50_000]).await.unwrap();
        drop(backend);
        let ended = tokio::time::timeout(Duration::from_secs(60), relayed).await;
        assert!(ended.is_ok(), "the session holds its slot");
        drop(client);
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_may_take_a_long_break_during_an_answer() {
        let (client, mut proxy_side) = tokio::io::duplex(1_024);
        let (proxy_backend, mut backend) = tokio::io::duplex(64 * 1024);
        let relayed = tokio::spawn(async move { relay(&mut proxy_side, proxy_backend).await });
        let (mut from_proxy, mut to_proxy) = tokio::io::split(client);
        to_proxy.write_all(b"query").await.unwrap();
        let session = tokio::spawn(async move {
            backend.write_all(&vec![7; 500_000]).await.unwrap();
            let mut asked = [0; 5];
            backend.read_exact(&mut asked).await.unwrap();
            asked
        });
        tokio::time::sleep(Duration::from_secs(3_600)).await;
        let mut answer = Vec::new();
        from_proxy.read_to_end(&mut answer).await.unwrap();
        assert!(answer == vec![7; 500_000], "{} bytes", answer.len());
        assert_eq!(&session.await.unwrap(), b"query");
        drop((from_proxy, to_proxy));
        relayed.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_never_reads_is_turned_away() {
        let (_client, mut proxy_side) = tokio::io::duplex(16);
        let turned_away = turn_away(&mut proxy_side, "53300", "too many connections");
        let ended = tokio::time::timeout(Duration::from_secs(60), turned_away).await;
        assert!(ended.is_ok(), "it holds its slot");
    }

    #[tokio::test]
    async fn a_dead_peer_is_noticed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).await;
        let (accepted, _) = listener.accept().await.unwrap();
        detect_dead_peer(&accepted).unwrap();
        let socket = SockRef::from(&accepted);
        assert!(socket.keepalive().unwrap());
        assert_eq!(socket.tcp_keepalive_time().unwrap().as_secs(), 60);
        assert_eq!(socket.tcp_keepalive_interval().unwrap().as_secs(), 10);
        assert_eq!(socket.tcp_keepalive_retries().unwrap(), 6);
    }
}

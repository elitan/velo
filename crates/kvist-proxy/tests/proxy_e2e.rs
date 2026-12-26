//! End-to-end integration tests for Kvist's single-port PostgreSQL wire proxy
//! paired with native Rust KvistDB branches via `kvist-db`, including per-branch SCRAM-SHA-256
//! password isolation and anti-enumeration checks.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use dashmap::DashMap;
use kvist_core::{BranchLifecycleState, Result};
use kvist_db::{KvistDbManager, execute_sql};
use kvist_proxy::{
    BranchLifecycleController, BranchRoute, BranchRouteTable, ProxyConfig, ProxyServer,
    ProxyTlsConfig, WakeOutcome,
};
use kvist_wire::auth::MAX_SASL_MESSAGE_LEN;
use rustls_pki_types::pem::PemObject;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio_postgres::NoTls;
use tokio_util::sync::{CancellationToken, DropGuard};

struct TestController {
    kvistdb: Arc<KvistDbManager>,
    project_id: String,
    slugs: DashMap<String, String>,
    versions: DashMap<String, u64>,
}

#[async_trait]
impl BranchLifecycleController for TestController {
    fn connect_branch(&self, branch_id: &str) -> Result<DuplexStream> {
        self.kvistdb.connect_branch(branch_id)
    }

    async fn wake_branch(&self, branch_id: &str) -> Result<WakeOutcome> {
        let slug = self
            .slugs
            .get(branch_id)
            .map(|v| v.value().clone())
            .ok_or_else(|| kvist_core::KvistError::NotFound(branch_id.to_string()))?;
        let ver = self
            .versions
            .get(branch_id)
            .map(|v| *v.value())
            .unwrap_or(1);
        let (_, wake_ms) =
            self.kvistdb
                .ensure_branch_running(&self.project_id, branch_id, &slug, ver, None)?;
        Ok(WakeOutcome {
            wake_ms,
            was_frozen: false,
        })
    }

    async fn freeze_branch(&self, _branch_id: &str) -> Result<()> {
        Ok(())
    }

    async fn stop_branch(&self, branch_id: &str) -> Result<()> {
        self.kvistdb.stop_branch(branch_id);
        Ok(())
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
    let kvistdb = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
    let routes = Arc::new(BranchRouteTable::new());
    let controller = Arc::new(TestController {
        kvistdb: Arc::clone(&kvistdb),
        project_id: "proj-acme".into(),
        slugs: DashMap::new(),
        versions: DashMap::new(),
    });

    // Boot root `main` branch + seed data
    let main_branch = kvistdb
        .create_root_branch("proj-acme", "b-main")
        .await
        .unwrap();
    let main_pw = main_branch.password.clone().expect("main password");
    controller.slugs.insert("b-main".into(), "main".into());
    execute_sql(
        &kvistdb.backend("b-main").unwrap(),
        "postgres",
        Some(&main_pw),
        "CREATE TABLE notes (id INT PRIMARY KEY, body TEXT); INSERT INTO notes VALUES (1, 'from-main');",
        Duration::from_secs(10),
    )
    .await
    .unwrap();

    // Branch `feat-x` from `main` in microseconds!
    let feat = kvistdb
        .create_branch("proj-acme", "b-feat", "feat-x", "main")
        .await
        .unwrap();
    let feat_pw = feat.password.clone().expect("feat password");
    assert_ne!(main_pw, feat_pw);
    controller.slugs.insert("b-feat".into(), "feat-x".into());
    execute_sql(
        &kvistdb.backend("b-feat").unwrap(),
        "postgres",
        Some(&feat_pw),
        "UPDATE notes SET body = 'from-feat-x' WHERE id = 1;",
        Duration::from_secs(10),
    )
    .await
    .unwrap();

    routes.upsert(BranchRoute {
        branch_id: "b-main".into(),
        project_slug: "acme".into(),
        branch_slug: "main".into(),
        route_keys: vec!["main".into(), "acme/main".into(), "acme.main".into()],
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
        state: BranchLifecycleState::Running,
        is_root: false,
        auto_scale_to_zero: true,
        last_active_at: Utc::now(),
        last_wake_ms: None,
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    let shutdown = CancellationToken::new();
    let server = ProxyServer::new(
        ProxyConfig {
            bind_addr: listener.local_addr().unwrap(),
            freeze_after: None,
            stop_after: None,
            idle_check_interval: Duration::from_secs(60),
            ..ProxyConfig::default()
        },
        Arc::clone(&routes),
        Arc::clone(&controller) as Arc<dyn BranchLifecycleController>,
    );
    let proxy_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let _ = server.serve_listener(listener, proxy_shutdown).await;
    });

    // 1. Default route -> `main` with main's password
    let main_url = format!(
        "host=127.0.0.1 port={proxy_port} user=postgres password={main_pw} dbname=postgres"
    );
    assert_eq!(
        query_via_proxy(&main_url, "SELECT body FROM notes WHERE id = 1").await,
        "from-main"
    );

    // 2. `user@branch` route -> `feat-x` with feat-x's password
    let user_suffix_url = format!(
        "host=127.0.0.1 port={proxy_port} user=postgres@feat-x password={feat_pw} dbname=postgres"
    );
    assert_eq!(
        query_via_proxy(&user_suffix_url, "SELECT body FROM notes WHERE id = 1").await,
        "from-feat-x"
    );

    // 3. Neon-style `options=endpoint=acme/feat-x` route -> `feat-x`
    let neon_url = format!(
        "host=127.0.0.1 port={proxy_port} user=postgres password={feat_pw} dbname=postgres options='endpoint=acme/feat-x'"
    );
    assert_eq!(
        query_via_proxy(&neon_url, "SELECT body FROM notes WHERE id = 1").await,
        "from-feat-x"
    );

    // 3b. Cross-branch credential rejection & anti-enumeration (unknown branch -> 28P01, not 3D000!)
    for bad_url in [
        format!(
            "host=127.0.0.1 port={proxy_port} user=postgres password={feat_pw} dbname=postgres"
        ),
        format!(
            "host=127.0.0.1 port={proxy_port} user=postgres@main password={feat_pw} dbname=postgres"
        ),
        format!(
            "host=127.0.0.1 port={proxy_port} user=postgres@feat-x password={main_pw} dbname=postgres"
        ),
        format!(
            "host=127.0.0.1 port={proxy_port} user=postgres@no-such-branch password={feat_pw} dbname=postgres"
        ),
        format!(
            "host=127.0.0.1 port={proxy_port} user=postgres password={feat_pw} dbname=postgres options='-ckvist.branch=main'"
        ),
    ] {
        let err = tokio_postgres::connect(&bad_url, NoTls)
            .await
            .err()
            .expect("cross-branch or unknown-branch password must be rejected");
        assert_eq!(err.code().map(|c| c.code()), Some("28P01"), "{bad_url}");
    }

    // 4. Stop the branch -> 10 concurrent thundering-herd connections through proxy!
    kvistdb.stop_branch("b-feat");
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
    println!("Proxy KvistDB wake (10 concurrent conns) E2E: {cold_e2e_ms:.2} ms");

    let stats = routes
        .all_stats()
        .into_iter()
        .find(|s| s.branch_id == "b-feat")
        .unwrap();
    assert_eq!(
        stats.wake_count, 1,
        "thundering herd should coalesce into 1 wake"
    );

    // 5. CoW Snapshot + destructive DROP + zero-downtime instant rollback!
    kvistdb
        .create_snapshot("proj-acme", "snap-before-drop", "feat-x")
        .unwrap();
    execute_sql(
        &kvistdb.backend("b-feat").unwrap(),
        "postgres",
        Some(&feat_pw),
        "DROP TABLE notes;",
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    kvistdb
        .rollback_branch_to_snapshot("proj-acme", "feat-x", "snap-before-drop")
        .unwrap();
    assert_eq!(
        query_via_proxy(&user_suffix_url, "SELECT body FROM notes WHERE id = 1").await,
        "from-feat-x"
    );

    shutdown.cancel();
    kvistdb.shutdown_all().await;
}

#[tokio::test]
async fn proxy_tls_sni_and_connection_limits() {
    let tmp = tempfile::tempdir().unwrap();
    let kvistdb = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
    let routes = Arc::new(BranchRouteTable::new());
    let controller = Arc::new(TestController {
        kvistdb: Arc::clone(&kvistdb),
        project_id: "proj-acme".into(),
        slugs: DashMap::new(),
        versions: DashMap::new(),
    });

    let main_branch = kvistdb
        .create_root_branch("proj-acme", "b-main")
        .await
        .unwrap();
    let main_pw = main_branch.password.clone().expect("main password");
    controller.slugs.insert("b-main".into(), "main".into());
    routes.upsert(BranchRoute {
        branch_id: "b-main".into(),
        project_slug: "acme".into(),
        branch_slug: "main".into(),
        route_keys: vec!["main".into(), "acme/main".into(), "acme.main".into()],
        state: BranchLifecycleState::Running,
        is_root: true,
        auto_scale_to_zero: false,
        last_active_at: Utc::now(),
        last_wake_ms: None,
    });
    routes.set_default_branch(Some("b-main".into()));

    // 1. Per-branch max_connections = 1
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    let shutdown = CancellationToken::new();
    let server = ProxyServer::new(
        ProxyConfig {
            bind_addr: listener.local_addr().unwrap(),
            freeze_after: None,
            stop_after: None,
            idle_check_interval: Duration::from_secs(60),
            max_connections: 10,
            max_connections_per_branch: 1,
            ..ProxyConfig::default()
        },
        Arc::clone(&routes),
        Arc::clone(&controller) as Arc<dyn BranchLifecycleController>,
    );
    let ps = shutdown.clone();
    tokio::spawn(async move {
        let _ = server.serve_listener(listener, ps).await;
    });

    let conn_str = format!(
        "host=127.0.0.1 port={proxy_port} user=postgres password={main_pw} dbname=postgres"
    );
    let (client, conn) = tokio_postgres::connect(&conn_str, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let second_err = tokio_postgres::connect(&conn_str, NoTls)
        .await
        .err()
        .expect("second connection should exceed max_connections_per_branch");
    assert_eq!(
        second_err.code().map(|c| c.code()),
        Some("53300"),
        "expected 53300, got: {second_err}"
    );
    assert!(
        !second_err.to_string().contains("main"),
        "pre-auth 53300 must not leak branch slug when require_branch_auth=true: {second_err}"
    );

    // 1b. Unknown branch vs existing branch malformed SASL / bad proof emit BYTE-FOR-BYTE identical ErrorResponse!
    async fn capture_malformed_sasl_error(proxy_port: u16, user: &str) -> Vec<u8> {
        let mut s = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        let startup = kvist_proxy::protocol::encode_v3_startup(&[
            ("user".into(), user.into()),
            ("database".into(), "postgres".into()),
        ]);
        s.write_all(&startup).await.unwrap();
        // Read AuthenticationSASL ('R')
        let mut hdr = [0u8; 5];
        s.read_exact(&mut hdr).await.unwrap();
        assert_eq!(hdr[0], b'R');
        let rlen = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        let mut rbody = vec![0u8; rlen - 4];
        s.read_exact(&mut rbody).await.unwrap();
        // Send malformed SASLInitialResponse ('p') with unsupported mechanism
        let bad_payload = b"PLAIN\0\0\0\0\x04test";
        let mut msg = vec![b'p'];
        msg.extend_from_slice(&((bad_payload.len() + 4) as u32).to_be_bytes());
        msg.extend_from_slice(bad_payload);
        s.write_all(&msg).await.unwrap();
        // Read ErrorResponse ('E')
        let mut ehdr = [0u8; 5];
        s.read_exact(&mut ehdr).await.unwrap();
        assert_eq!(ehdr[0], b'E');
        let elen = u32::from_be_bytes([ehdr[1], ehdr[2], ehdr[3], ehdr[4]]) as usize;
        let mut ebody = vec![0u8; elen - 4];
        s.read_exact(&mut ebody).await.unwrap();
        let mut full = ehdr.to_vec();
        full.extend_from_slice(&ebody);
        full
    }

    drop(client);
    // Allow ActiveConnGuard to decrement active_connections before probing existing branch
    tokio::time::sleep(Duration::from_millis(50)).await;
    let real_err_frame = capture_malformed_sasl_error(proxy_port, "postgres@main").await;
    let missing_err_frame = capture_malformed_sasl_error(proxy_port, "postgres@no-such").await;
    assert_eq!(
        real_err_frame, missing_err_frame,
        "unknown branch and real branch must return byte-for-byte identical auth error frames"
    );
    shutdown.cancel();

    // 2. TLS (`SSLRequest` -> 'S' -> TLS handshake -> SNI routing) + require_tls enforcement
    let cert_path = tmp.path().join("server.crt");
    let key_path = tmp.path().join("server.key");
    let status = std::process::Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            key_path.to_str().unwrap(),
            "-out",
            cert_path.to_str().unwrap(),
            "-days",
            "1",
            "-subj",
            "/CN=main.db.kvist.local",
            "-addext",
            "basicConstraints=CA:FALSE",
            "-addext",
            "subjectAltName=DNS:main.db.kvist.local",
        ])
        .status()
        .expect("openssl required for TLS proxy test");
    assert!(status.success(), "openssl cert generation failed");

    let tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls_port = tls_listener.local_addr().unwrap().port();
    let tls_shutdown = CancellationToken::new();
    let tls_server = ProxyServer::new(
        ProxyConfig {
            bind_addr: tls_listener.local_addr().unwrap(),
            freeze_after: None,
            stop_after: None,
            idle_check_interval: Duration::from_secs(60),
            tls: Some(ProxyTlsConfig {
                cert_path: cert_path.clone(),
                key_path: key_path.clone(),
                require_tls: true,
                sni_base_domain: Some("db.kvist.local".into()),
            }),
            ..ProxyConfig::default()
        },
        Arc::clone(&routes),
        Arc::clone(&controller) as Arc<dyn BranchLifecycleController>,
    );
    let ts = tls_shutdown.clone();
    tokio::spawn(async move {
        let _ = tls_server.serve_listener(tls_listener, ts).await;
    });

    let plain_url =
        format!("host=127.0.0.1 port={tls_port} user=postgres password={main_pw} dbname=postgres");
    let plain_err = tokio_postgres::connect(&plain_url, NoTls)
        .await
        .err()
        .expect("plaintext should be rejected when require_tls=true");
    assert_eq!(
        plain_err.code().map(|c| c.code()),
        Some("28000"),
        "expected 28000, got: {plain_err}"
    );

    let mut tcp = TcpStream::connect(("127.0.0.1", tls_port)).await.unwrap();
    let mut ssl_req = [0u8; 8];
    ssl_req[0..4].copy_from_slice(&8u32.to_be_bytes());
    ssl_req[4..8].copy_from_slice(&80877103u32.to_be_bytes());
    tcp.write_all(&ssl_req).await.unwrap();
    let mut reply = [0u8; 1];
    tcp.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply[0], b'S', "proxy should accept SSLRequest with 'S'");

    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pki_types::CertificateDer::pem_file_iter(&cert_path)
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap()
    {
        roots.add(cert).unwrap();
    }
    #[allow(deprecated)]
    let client_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));
    let server_name =
        rustls_pki_types::ServerName::try_from("main.db.kvist.local".to_string()).unwrap();
    let mut tls_stream = connector.connect(server_name, tcp).await.unwrap();

    let startup = kvist_proxy::protocol::encode_v3_startup(&[
        ("user".into(), "postgres".into()),
        ("database".into(), "postgres".into()),
    ]);
    tls_stream.write_all(&startup).await.unwrap();
    let mut header = [0u8; 9];
    tls_stream.read_exact(&mut header).await.unwrap();
    assert_eq!(
        header[0], b'R',
        "expected AuthenticationSASL ('R') over TLS + SNI route"
    );
    let auth_code = i32::from_be_bytes([header[5], header[6], header[7], header[8]]);
    assert_eq!(
        auth_code, 10,
        "expected SCRAM-SHA-256 SASL challenge (code 10) over TLS + SNI route"
    );

    tls_shutdown.cancel();
    kvistdb.shutdown_all().await;
}

fn generate_self_signed_cert(cert_path: &std::path::Path, key_path: &std::path::Path, cn: &str) {
    let status = std::process::Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            key_path.to_str().unwrap(),
            "-out",
            cert_path.to_str().unwrap(),
            "-days",
            "1",
            "-subj",
            &format!("/CN={cn}"),
            "-addext",
            "basicConstraints=CA:FALSE",
            "-addext",
            &format!("subjectAltName=DNS:{cn}"),
        ])
        .status()
        .expect("openssl required for TLS reload test");
    assert!(status.success(), "openssl cert generation failed");
}

async fn tls_connect(
    proxy_port: u16,
    trust_cert_path: &std::path::Path,
    sni: &str,
) -> std::result::Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    let mut tcp = TcpStream::connect(("127.0.0.1", proxy_port))
        .await
        .map_err(|e| e.to_string())?;
    let mut ssl_req = [0u8; 8];
    ssl_req[0..4].copy_from_slice(&8u32.to_be_bytes());
    ssl_req[4..8].copy_from_slice(&80877103u32.to_be_bytes());
    tcp.write_all(&ssl_req).await.map_err(|e| e.to_string())?;
    let mut reply = [0u8; 1];
    tcp.read_exact(&mut reply)
        .await
        .map_err(|e| e.to_string())?;
    if reply[0] != b'S' {
        return Err(format!("expected 'S', got {:?}", reply[0]));
    }

    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pki_types::CertificateDer::pem_file_iter(trust_cert_path)
        .map_err(|e| e.to_string())?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?
    {
        roots.add(cert).map_err(|e| e.to_string())?;
    }
    #[allow(deprecated)]
    let client_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| e.to_string())?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));
    let server_name =
        rustls_pki_types::ServerName::try_from(sni.to_string()).map_err(|e| e.to_string())?;
    connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| e.to_string())
}

async fn fetch_proxy_peer_cert_der(
    proxy_port: u16,
    trust_cert_path: &std::path::Path,
    sni: &str,
) -> std::result::Result<Vec<u8>, String> {
    let tls_stream = tls_connect(proxy_port, trust_cert_path, sni).await?;
    let peer = tls_stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|c| c.first())
        .ok_or_else(|| "missing peer certificate".to_string())?;
    Ok(peer.as_ref().to_vec())
}

#[tokio::test]
async fn proxy_live_tls_cert_reload_and_mid_write_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let kvistdb = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
    let routes = Arc::new(BranchRouteTable::new());
    let controller = Arc::new(TestController {
        kvistdb: Arc::clone(&kvistdb),
        project_id: "proj-tls".into(),
        slugs: DashMap::new(),
        versions: DashMap::new(),
    });

    let cert_a = tmp.path().join("cert_a.pem");
    let key_a = tmp.path().join("key_a.pem");
    generate_self_signed_cert(&cert_a, &key_a, "db.reload.local");

    let cert_b = tmp.path().join("cert_b.pem");
    let key_b = tmp.path().join("key_b.pem");
    generate_self_signed_cert(&cert_b, &key_b, "db.reload.local");

    let der_a = rustls_pki_types::CertificateDer::pem_file_iter(&cert_a)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .as_ref()
        .to_vec();
    let der_b = rustls_pki_types::CertificateDer::pem_file_iter(&cert_b)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .as_ref()
        .to_vec();
    assert_ne!(der_a, der_b);

    let active_cert = tmp.path().join("active.crt");
    let active_key = tmp.path().join("active.key");
    std::fs::copy(&cert_a, &active_cert).unwrap();
    std::fs::copy(&key_a, &active_key).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    let shutdown = CancellationToken::new();
    let server = ProxyServer::new(
        ProxyConfig {
            bind_addr: listener.local_addr().unwrap(),
            freeze_after: None,
            stop_after: None,
            idle_check_interval: Duration::from_secs(60),
            tls: Some(ProxyTlsConfig {
                cert_path: active_cert.clone(),
                key_path: active_key.clone(),
                require_tls: true,
                sni_base_domain: None,
            }),
            tls_reload_interval: Duration::from_millis(50),
            ..ProxyConfig::default()
        },
        Arc::clone(&routes),
        Arc::clone(&controller) as Arc<dyn BranchLifecycleController>,
    );
    let ps = shutdown.clone();
    tokio::spawn(async move {
        let _ = server.serve_listener(listener, ps).await;
    });

    // 1. Initial connection presents cert A.
    let presented_1 = fetch_proxy_peer_cert_der(proxy_port, &cert_a, "db.reload.local")
        .await
        .expect("initial TLS handshake with cert A should succeed");
    assert_eq!(presented_1, der_a);

    // 2. Mid-write / mismatched cert+key failure: overwrite ONLY cert with cert B while key is still key A!
    std::fs::copy(&cert_b, &active_cert).unwrap();
    tokio::time::sleep(Duration::from_millis(160)).await;

    // Must safely keep serving cert A without crashing or breaking connections!
    let presented_mid = fetch_proxy_peer_cert_der(proxy_port, &cert_a, "db.reload.local")
        .await
        .expect("proxy must retain previous valid cert A on mid-write mismatch");
    assert_eq!(presented_mid, der_a);

    // 3. Complete the rotation by writing matching key B -> next reload tick swaps live to cert B!
    std::fs::copy(&key_b, &active_key).unwrap();
    let mut swapped = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(der) = fetch_proxy_peer_cert_der(proxy_port, &cert_b, "db.reload.local").await
            && der == der_b
        {
            swapped = true;
            break;
        }
    }
    assert!(
        swapped,
        "proxy should live-reload to cert B without restarting"
    );

    shutdown.cancel();
    kvistdb.shutdown_all().await;
}

#[tokio::test]
async fn broken_tls_files_and_rotation_do_not_disturb_clients() {
    const NAME: &str = "db.reload.local";
    let tmp = tempfile::tempdir().unwrap();
    let path = |name: &str| tmp.path().join(name);
    generate_self_signed_cert(&path("a.crt"), &path("a.key"), NAME);
    generate_self_signed_cert(&path("b.crt"), &path("b.key"), NAME);
    let (cert, key) = (path("live.crt"), path("live.key"));
    std::fs::copy(path("a.crt"), &cert).unwrap();
    std::fs::copy(path("a.key"), &key).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let shutdown = CancellationToken::new();
    let server = ProxyServer::new(
        ProxyConfig {
            freeze_after: None,
            stop_after: None,
            tls: Some(ProxyTlsConfig {
                cert_path: cert.clone(),
                key_path: key.clone(),
                require_tls: true,
                sni_base_domain: None,
            }),
            tls_reload_interval: Duration::from_millis(10),
            ..ProxyConfig::default()
        },
        Arc::new(BranchRouteTable::new()),
        Arc::new(TestController {
            kvistdb: Arc::new(KvistDbManager::new(tmp.path()).unwrap()),
            project_id: "proj-tls".into(),
            slugs: DashMap::new(),
            versions: DashMap::new(),
        }),
    );
    let stopped = shutdown.clone();
    tokio::spawn(async move { server.serve_listener(listener, stopped).await });

    let mut old_client = tls_connect(port, &path("a.crt"), NAME).await.unwrap();

    for file in [&cert, &key] {
        let good = std::fs::read(file).unwrap();
        let cut_off = &good[..good.len() / 2];
        for bad in [
            None,
            Some(&b""[..]),
            Some(b"not a certificate"),
            Some(cut_off),
        ] {
            match bad {
                None => std::fs::remove_file(file).unwrap(),
                Some(bad) => std::fs::write(file, bad).unwrap(),
            }
            // Time for a few reloads.
            tokio::time::sleep(Duration::from_millis(60)).await;
            let served = tls_connect(port, &path("a.crt"), NAME).await;
            assert!(served.is_ok(), "{} as {bad:?}", file.display());
        }
        std::fs::write(file, good).unwrap();
    }

    std::fs::copy(path("b.crt"), &cert).unwrap();
    std::fs::copy(path("b.key"), &key).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while tls_connect(port, &path("b.crt"), NAME).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the new certificate is served, also after all those failures");

    // A client from before the rotation can go on. It is asked for a password, like for any branch.
    let startup = kvist_proxy::protocol::encode_v3_startup(&[
        ("user".into(), "nobody".into()),
        ("database".into(), "no-such-branch".into()),
    ]);
    old_client.write_all(&startup).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(10), old_client.read_u8()).await;
    assert_eq!(reply.unwrap().unwrap(), b'R');

    shutdown.cancel();
}

#[cfg(unix)]
#[tokio::test]
async fn proxy_live_tls_cert_reload_on_sighup() {
    let tmp = tempfile::tempdir().unwrap();
    let kvistdb = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
    let routes = Arc::new(BranchRouteTable::new());
    let controller = Arc::new(TestController {
        kvistdb: Arc::clone(&kvistdb),
        project_id: "proj-tls-hup".into(),
        slugs: DashMap::new(),
        versions: DashMap::new(),
    });

    // Ensure Tokio's SIGHUP handler is registered before any signal is sent.
    let _sighup_guard =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).unwrap();

    let cert_a = tmp.path().join("cert_a.pem");
    let key_a = tmp.path().join("key_a.pem");
    generate_self_signed_cert(&cert_a, &key_a, "db.sighup.local");

    let cert_b = tmp.path().join("cert_b.pem");
    let key_b = tmp.path().join("key_b.pem");
    generate_self_signed_cert(&cert_b, &key_b, "db.sighup.local");

    let der_a = rustls_pki_types::CertificateDer::pem_file_iter(&cert_a)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .as_ref()
        .to_vec();
    let der_b = rustls_pki_types::CertificateDer::pem_file_iter(&cert_b)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .as_ref()
        .to_vec();

    let active_cert = tmp.path().join("active.crt");
    let active_key = tmp.path().join("active.key");
    std::fs::copy(&cert_a, &active_cert).unwrap();
    std::fs::copy(&key_a, &active_key).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    let shutdown = CancellationToken::new();
    let server = ProxyServer::new(
        ProxyConfig {
            bind_addr: listener.local_addr().unwrap(),
            freeze_after: None,
            stop_after: None,
            idle_check_interval: Duration::from_secs(60),
            tls: Some(ProxyTlsConfig {
                cert_path: active_cert.clone(),
                key_path: active_key.clone(),
                require_tls: true,
                sni_base_domain: None,
            }),
            // Disable periodic polling so reload can ONLY happen via SIGHUP.
            tls_reload_interval: Duration::ZERO,
            ..ProxyConfig::default()
        },
        Arc::clone(&routes),
        Arc::clone(&controller) as Arc<dyn BranchLifecycleController>,
    );
    let ps = shutdown.clone();
    tokio::spawn(async move {
        let _ = server.serve_listener(listener, ps).await;
    });

    let presented_1 = fetch_proxy_peer_cert_der(proxy_port, &cert_a, "db.sighup.local")
        .await
        .expect("initial TLS handshake should present cert A");
    assert_eq!(presented_1, der_a);

    // `serve_listener` registers SIGHUP synchronously before entering the accept loop, so once
    // the initial handshake completes the signal receiver is guaranteed to be active.
    std::fs::copy(&cert_b, &active_cert).unwrap();
    std::fs::copy(&key_b, &active_key).unwrap();

    let pid = std::process::id().to_string();
    let status = std::process::Command::new("kill")
        .args(["-HUP", &pid])
        .status()
        .expect("failed to send SIGHUP");
    assert!(status.success());

    let mut swapped = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(der) = fetch_proxy_peer_cert_der(proxy_port, &cert_b, "db.sighup.local").await
            && der == der_b
        {
            swapped = true;
            break;
        }
    }
    assert!(
        swapped,
        "proxy should live-reload to cert B upon SIGHUP even when periodic polling is disabled"
    );

    shutdown.cancel();
    kvistdb.shutdown_all().await;
}

fn frame(kind: u8, body: &[u8]) -> Vec<u8> {
    let len = (body.len() as u32 + 4).to_be_bytes();
    [&[kind], &len[..], body].concat()
}

/// A `SASLInitialResponse` with this client-first-message.
fn sasl_initial(client_first: &[u8]) -> Vec<u8> {
    let len = (client_first.len() as i32).to_be_bytes();
    frame(b'p', &[b"SCRAM-SHA-256\0", &len[..], client_first].concat())
}

/// The same, with a username that makes the length field of the message exactly `len`.
fn sasl_initial_of_len(len: usize) -> Vec<u8> {
    let user = "u".repeat(len - 4 - 14 - 4 - "n,,n=,r=abc".len());
    let message = sasl_initial(format!("n,,n={user},r=abc").as_bytes());
    assert_eq!(message.len(), len + 1);
    message
}

/// Starts a login as `user`, and reads the request to authenticate.
async fn start_login(port: u16, user: &str) -> TcpStream {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let startup = kvist_proxy::protocol::encode_v3_startup(&[("user".into(), user.into())]);
    s.write_all(&startup).await.unwrap();
    let mut request = [0; 24];
    s.read_exact(&mut request).await.unwrap();
    assert_eq!(&request, b"R\0\0\0\x17\0\0\0\x0aSCRAM-SHA-256\0\0");
    s
}

/// Everything a client gets to see after it sent `messages`, one line per answer. What the
/// server picked at random is cut out.
async fn login_answers(port: u16, user: &str, messages: &[u8]) -> Vec<String> {
    let mut s = start_login(port, user).await;
    // The server may hang up before it read everything.
    let _ = s.write_all(messages).await;
    let mut seen = Vec::new();
    loop {
        let mut header = [0; 5];
        let read = tokio::time::timeout(Duration::from_secs(20), s.read_exact(&mut header));
        if let Err(e) = read.await.expect("no answer") {
            seen.push(format!("end: {:?}", e.kind()));
            return seen;
        }
        let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
        let mut body = vec![0; len - 4];
        s.read_exact(&mut body).await.unwrap();
        let mut text = String::from_utf8(body).unwrap();
        if header[0] == b'R' {
            // "<nonce of the server>,s=<salt>,i=4096"
            let random = text.split_off(text.len() - (24 + 3 + 24 + 7));
            assert_eq!((&random[24..27], &random[51..]), (",s=", ",i=4096"));
        }
        seen.push(format!("{} {text:?}", header[0] as char));
    }
}

/// A proxy in front of the branch `main`, on this port until the guard is dropped.
async fn proxy_with_main_branch(
    dir: &std::path::Path,
    tls: Option<ProxyTlsConfig>,
) -> (u16, DropGuard) {
    let kvistdb = Arc::new(KvistDbManager::new(dir).unwrap());
    kvistdb.create_root_branch("proj", "b-main").await.unwrap();
    let routes = Arc::new(BranchRouteTable::new());
    routes.upsert(BranchRoute {
        branch_id: "b-main".into(),
        project_slug: "acme".into(),
        branch_slug: "main".into(),
        route_keys: vec!["main".into()],
        state: BranchLifecycleState::Running,
        is_root: true,
        auto_scale_to_zero: false,
        last_active_at: Utc::now(),
        last_wake_ms: None,
    });
    let controller = Arc::new(TestController {
        kvistdb,
        project_id: "proj".into(),
        slugs: DashMap::from_iter([("b-main".to_string(), "main".to_string())]),
        versions: DashMap::new(),
    });
    let config = ProxyConfig {
        freeze_after: None,
        stop_after: None,
        tls,
        ..ProxyConfig::default()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    let server = ProxyServer::new(config, routes, controller);
    tokio::spawn(async move { server.serve_listener(listener, stopped).await });
    (port, stop.drop_guard())
}

/// Nobody can find out which branches exist by sending odd logins: the proxy itself answers for
/// a branch that does not exist, and must do so exactly like the server of a branch.
#[tokio::test]
async fn odd_logins_do_not_tell_which_branches_exist() {
    let tmp = tempfile::tempdir().unwrap();
    let (port, _stop) = proxy_with_main_branch(tmp.path(), None).await;

    const KIB: usize = 1024;
    let end = "end: UnexpectedEof".to_string();
    let error = "E \"SFATAL\\0VFATAL\\0C28P01\\0Mpassword authentication failed for user \\\"postgres\\\"\\0\\0\"";
    let refused = vec![error.to_string(), end.clone()];
    let hung_up = vec![end.clone()];
    let challenged = |nonce: &str| {
        let challenge = format!("R {:?}", format!("\0\0\0\x0br={nonce}"));
        vec![challenge, error.to_string(), end.clone()]
    };
    let bad_final = frame(b'p', b"c=biws,r=abc,p=AAAA");

    let mut cases: Vec<(String, Vec<u8>, Vec<String>)> = Vec::new();
    for (first, expected) in [
        // Fine, apart from the proof.
        (&b"n,,n=,r=abc"[..], challenged("abc")),
        (b"y,,n=postgres,r=abc", challenged("abc")),
        (b"n,,r=abc", challenged("abc")),
        (b"n,,n=\xc3\xa9,r=a=b/+", challenged("a=b/+")),
        (b"n,,n=,r=abc,x=1,x=2,,y", challenged("abc")),
        // Nonces
        (b"n,,n=,r=a,r=b", refused.clone()),
        (b"n,,n=,r=a,r=a", refused.clone()),
        (b"n,,n=,r=a,r=", refused.clone()),
        (b"n,,n=,r=a,x=1,r=b", refused.clone()),
        (b"n,,n=", refused.clone()),
        (b"n,,n=,R=abc", refused.clone()),
        (b"n,,n=,r=", refused.clone()),
        (b"n,,n=,r=a\x01", refused.clone()),
        (b"n,,n=,r=a\0", refused.clone()),
        (b"n,,n=,r=a b", refused.clone()),
        (b"n,,n=,r=\xc3\xa9", refused.clone()),
        (b"n,,n=,r=\xff", refused.clone()),
        // GS2 headers
        (b"", refused.clone()),
        (b"n,,", refused.clone()),
        (b"n,", refused.clone()),
        (b"n=,r=abc", refused.clone()),
        (b",,n=,r=abc", refused.clone()),
        (b"x,,n=,r=abc", refused.clone()),
        (b"N,,n=,r=abc", refused.clone()),
        (b"n,a=admin,,n=,r=abc", refused.clone()),
        (b"n,a=admin,n=,r=abc", refused.clone()),
        (b"p=tls-unique,,n=,r=abc", refused.clone()),
        (b"p=tls-server-end-point,,n=,r=abc", refused.clone()),
        (b"\xc3\xa9,,n=,r=abc", refused.clone()),
    ] {
        let name = String::from_utf8_lossy(first).into_owned();
        cases.push((name, sasl_initial(first), expected));
    }
    for (body, expected) in [
        (&b""[..], &refused),
        (b"SCRAM-SHA-256", &refused),
        (b"SCRAM-SHA-256\0", &refused),
        (b"SCRAM-SHA-256\0\0\0\0", &refused),
        (b"SCRAM-SHA-256\0\xff\xff\xff\xff", &refused),
        (b"SCRAM-SHA-256\0\0\0\0\x0cn,,n=,r=abc", &refused),
        (
            b"SCRAM-SHA-256\0\0\0\0\x0bn,,n=,r=abc,r=d",
            &challenged("abc"),
        ),
        (b"SCRAM-SHA-256-PLUS\0\0\0\0\x0bn,,n=,r=abc", &refused),
        (b"\xff\0\0\0\0\x0bn,,n=,r=abc", &refused),
    ] {
        let name = format!("body {:?}", String::from_utf8_lossy(body));
        cases.push((name, frame(b'p', body), expected.clone()));
    }
    cases.push((
        "a query".into(),
        frame(b'Q', b"SELECT 1\0"),
        hung_up.clone(),
    ));
    cases.push(("length 3".into(), b"p\0\0\0\x03".to_vec(), hung_up.clone()));
    for (len, fits) in [
        (16 * KIB, true),
        (16 * KIB + 1, true),
        (MAX_SASL_MESSAGE_LEN, true),
        (MAX_SASL_MESSAGE_LEN + 1, false),
        (2 * MAX_SASL_MESSAGE_LEN, false),
    ] {
        let abc = challenged("abc");
        let expected = if fits { &abc } else { &hung_up };
        cases.push((
            format!("first message, length {len}"),
            sasl_initial_of_len(len),
            expected.clone(),
        ));
        let expected = if fits {
            &abc[..]
        } else {
            &[abc[0].clone(), end.clone()]
        };
        cases.push((
            format!("last message, length {len}"),
            [
                sasl_initial(b"n,,n=,r=abc"),
                frame(b'p', &vec![b'x'; len - 4]),
            ]
            .concat(),
            expected.to_vec(),
        ));
    }
    assert_eq!(MAX_SASL_MESSAGE_LEN, 64 * KIB);

    let mut wrong = Vec::new();
    for (name, mut messages, expected) in cases {
        messages.extend(&bad_final);
        let known = login_answers(port, "postgres@main", &messages).await;
        let unknown = login_answers(port, "postgres@no-such", &messages).await;
        if known != expected || unknown != expected {
            wrong.push(format!(
                "{name}\n  expected {expected:?}\n  known    {known:?}\n  unknown  {unknown:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    // Even a message of the wrong kind is read to its end first.
    for user in ["postgres@main", "postgres@no-such"] {
        let mut s = start_login(port, user).await;
        s.write_all(b"Q\0\0\0\x08").await.unwrap();
        let early = tokio::time::timeout(Duration::from_millis(100), s.read_u8()).await;
        assert!(early.is_err(), "{user}: {early:?}");
        s.write_all(b"abcd").await.unwrap();
        let end = tokio::time::timeout(Duration::from_secs(20), s.read_u8()).await;
        assert!(end.expect("still open").is_err(), "{user}");
    }

    // A client that stops sending still gets the answer.
    for user in ["postgres@main", "postgres@no-such"] {
        let mut s = start_login(port, user).await;
        s.write_all(&sasl_initial(b"n,,n=,r=abc")).await.unwrap();
        s.shutdown().await.unwrap();
        let mut answer = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(20), s.read_to_end(&mut answer));
        read.await.expect("still open").unwrap();
        assert!(
            answer[5..].starts_with(b"\0\0\0\x0br=abc"),
            "{user}: {answer:?}"
        );
    }
}

/// A startup packet whose parameters need not be UTF-8.
fn startup_packet(user: &str, params: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
    let mut body = 196_608u32.to_be_bytes().to_vec();
    body.extend([b"user\0", user.as_bytes(), b"\0"].concat());
    for (name, value) in params {
        body.extend([name, &b"\0"[..], value, b"\0"].concat());
    }
    body.push(0);
    [&(body.len() as u32 + 4).to_be_bytes()[..], &body].concat()
}

/// Everything a client gets to see if it sends nothing but this startup packet, and how the
/// connection ends.
async fn startup_answers<S>(mut s: S, packet: &[u8]) -> (Vec<u8>, std::io::Result<()>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    s.write_all(packet).await.unwrap();
    // Fails if the proxy already hung up.
    let _ = s.shutdown().await;
    let mut answers = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(20), s.read_to_end(&mut answers));
    let end = read.await.expect("still open").map(|_| ());
    (answers, end)
}

/// The same for startup packets: the proxy reads them before it looks for the branch, and passes
/// them on only to a branch that exists.
#[tokio::test]
async fn odd_startups_do_not_tell_which_branches_exist() {
    let tmp = tempfile::tempdir().unwrap();
    let (cert, key) = (tmp.path().join("tls.crt"), tmp.path().join("tls.key"));
    generate_self_signed_cert(&cert, &key, "db.odd.local");
    let tls = ProxyTlsConfig {
        cert_path: cert.clone(),
        key_path: key,
        require_tls: false,
        sni_base_domain: None,
    };
    let (port, _stop) = proxy_with_main_branch(tmp.path(), Some(tls)).await;

    let login = b"R\0\0\0\x17\0\0\0\x0aSCRAM-SHA-256\0\0";
    let unknown_options = |names: &[&str]| {
        let mut body = [0i32.to_be_bytes(), (names.len() as i32).to_be_bytes()].concat();
        names
            .iter()
            .for_each(|n| body.extend([n.as_bytes(), b"\0"].concat()));
        [&frame(b'v', &body)[..], login].concat()
    };
    let refused = Vec::new;

    // Parameters besides the user, and the answer.
    type Case<'a> = (String, Vec<(&'a [u8], Vec<u8>)>, Vec<u8>);
    let mut cases: Vec<Case> = Vec::new();
    for (names, answer) in [
        (&[][..], login.to_vec()),
        (&["_pq_.x"][..], unknown_options(&["_pq_.x"])),
        (
            &["_pq_.b", "application_name", "_pq_.a", "_pq_.b"],
            unknown_options(&["_pq_.b", "_pq_.a", "_pq_.b"]),
        ),
        (&["_pq_."], unknown_options(&["_pq_."])),
        (&["_pq_", "_PQ_.x", "x_pq_.x"], login.to_vec()),
    ] {
        let params = names.iter().map(|n| (n.as_bytes(), b"1".to_vec()));
        cases.push((format!("{names:?}"), params.collect(), answer));
    }
    cases.push((
        "an option that is not UTF-8".into(),
        vec![(b"_pq_.\xff", b"\xff".to_vec())],
        unknown_options(&["_pq_.\u{fffd}"]),
    ));

    // The server of a branch gets the packet without the name of the branch, but with the address
    // of the client, and takes up to 16 KiB. The port of the client has four or five digits.
    const MAX: usize = 16 * 1024;
    let added = "kvist.client_addr\x00127.0.0.1:50000\0".len() - "@main".len();
    let empty = startup_packet("postgres@main", &[(b"x", Vec::new())]).len();
    for (len, fits) in [
        (MAX - added - 1, true),
        (MAX - added, true),
        (MAX - added + 2, false),
        (MAX, false),
        (MAX + 1, false),
    ] {
        let answer = if fits { login.to_vec() } else { refused() };
        let filler = vec![b'a'; len - empty];
        cases.push((format!("length {len}"), vec![(b"x", filler)], answer));
    }
    // Every byte that is not UTF-8 becomes three.
    for (len, answer) in [(5_000, login.to_vec()), (6_000, refused())] {
        cases.push((
            format!("{len} bytes that are not UTF-8"),
            vec![(b"x", vec![0xff; len])],
            answer,
        ));
    }
    // The server of a branch never gets these.
    cases.push((
        "a long address".into(),
        vec![(b"kvist.client_addr", vec![b'1'; 16_300])],
        login.to_vec(),
    ));
    cases.push((
        "a long option".into(),
        vec![(b"_pq_.x", vec![b'1'; 16_300])],
        unknown_options(&["_pq_.x"]),
    ));

    let mut wrong = Vec::new();
    for (name, params, expected) in cases {
        for encrypted in [false, true] {
            let mut seen = Vec::new();
            for user in ["postgres@main", "postgres@nope"] {
                let packet = startup_packet(user, &params);
                seen.push(if encrypted {
                    let s = tls_connect(port, &cert, "db.odd.local").await.unwrap();
                    startup_answers(s, &packet).await
                } else {
                    let s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                    startup_answers(s, &packet).await
                });
            }
            let ends: Vec<_> = seen.iter().map(|(_, end)| end.as_ref().err()).collect();
            // How exactly it fails depends on whether the goodbye of the client or the end of the
            // connection comes first.
            let same_end = ends[0].is_none() == ends[1].is_none();
            if !same_end || seen.iter().any(|(answers, _)| *answers != expected) {
                let show = |b: &[u8]| b.escape_ascii().to_string();
                wrong.push(format!(
                    "{name}, encrypted: {encrypted}\n  expected {}\n  known    {} {:?}\n  unknown  {} {:?}",
                    show(&expected),
                    show(&seen[0].0),
                    ends[0],
                    show(&seen[1].0),
                    ends[1],
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

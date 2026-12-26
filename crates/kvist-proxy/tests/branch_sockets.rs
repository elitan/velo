//! Branches are served within the process. Only the proxy listens on a port.
//!
//! The only test in this file, because it counts the sockets of the whole process.
#![cfg(unix)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use kvist_core::{BranchLifecycleState, Result};
use kvist_db::KvistDbManager;
use kvist_proxy::{
    BranchLifecycleController, BranchRoute, BranchRouteTable, ProxyConfig, ProxyServer, WakeOutcome,
};
use tokio::io::DuplexStream;
use tokio::net::TcpListener;
use tokio_postgres::{Client, NoTls};
use tokio_util::sync::CancellationToken;

const PROJECT: &str = "proj";
const BRANCHES: usize = 60;

struct Controller(Arc<KvistDbManager>);

#[async_trait]
impl BranchLifecycleController for Controller {
    fn connect_branch(&self, branch_id: &str) -> Result<DuplexStream> {
        self.0.connect_branch(branch_id)
    }

    async fn wake_branch(&self, branch_id: &str) -> Result<WakeOutcome> {
        // Every branch has its id as its name.
        let (_, wake_ms) =
            (self.0).ensure_branch_running(PROJECT, branch_id, branch_id, 1, None)?;
        Ok(WakeOutcome {
            wake_ms,
            was_frozen: false,
        })
    }

    async fn freeze_branch(&self, _: &str) -> Result<()> {
        Ok(())
    }

    async fn stop_branch(&self, branch_id: &str) -> Result<()> {
        self.0.stop_branch(branch_id);
        Ok(())
    }
}

/// How many internet sockets of this process have a port, but are not connected to anything.
///
/// Those are the listening ones. `SO_ACCEPTCONN` would say so directly, but not on macOS.
fn listening_sockets() -> usize {
    type GetName =
        unsafe extern "C" fn(libc::c_int, *mut libc::sockaddr, *mut libc::socklen_t) -> libc::c_int;
    let port = |get: GetName, fd: i32| {
        // SAFETY: All zeros is a valid `sockaddr_storage`.
        let mut addr: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut len = size_of_val(&addr) as libc::socklen_t;
        // SAFETY: `addr` has room for `len` bytes. If `fd` is not a socket, the call just fails.
        let res = unsafe { get(fd, (&raw mut addr).cast(), &raw mut len) };
        let family = i32::from(addr.ss_family);
        if res != 0 || (family != libc::AF_INET && family != libc::AF_INET6) {
            return None;
        }
        // SAFETY: `sockaddr_in` fits into `sockaddr_storage`, and IPv6 has the port in the same place.
        let addr = unsafe { &*(&raw const addr).cast::<libc::sockaddr_in>() };
        Some(addr.sin_port).filter(|&port| port != 0)
    };
    (0..4096)
        .filter(|&fd| {
            port(libc::getsockname, fd).is_some() && port(libc::getpeername, fd).is_none()
        })
        .count()
}

async fn connect(port: u16, branch: &str, password: &str) -> Client {
    let (client, conn) = tokio_postgres::Config::new()
        .host("127.0.0.1")
        .port(port)
        .user(format!("postgres@{branch}"))
        .password(password)
        .dbname("postgres")
        .connect(NoTls)
        .await
        .unwrap_or_else(|e| panic!("{branch}: {e:?}"));
    tokio::spawn(conn);
    client
}

// Queries block their thread, so with a single one nobody could cancel them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn branches_do_not_listen_on_sockets() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
    let routes = Arc::new(BranchRouteTable::new());

    let before = listening_sockets();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    assert_eq!(listening_sockets(), before + 1, "the count works");

    let port = listener.local_addr().unwrap().port();
    let shutdown = CancellationToken::new();
    let proxy = ProxyServer::new(
        ProxyConfig {
            bind_addr: listener.local_addr().unwrap(),
            ..ProxyConfig::default()
        },
        Arc::clone(&routes),
        Arc::new(Controller(Arc::clone(&db))),
    );
    let stop = shutdown.clone();
    tokio::spawn(async move { proxy.serve_listener(listener, stop).await });

    let mut branches = Vec::new();
    for i in 0..BRANCHES {
        let (id, created) = if i == 0 {
            (
                "main".to_string(),
                db.create_root_branch(PROJECT, "main").await,
            )
        } else {
            let id = format!("b{i}");
            let created = db.create_branch(PROJECT, &id, &id, "main").await;
            (id, created)
        };
        routes.upsert(BranchRoute {
            branch_id: id.clone(),
            project_slug: PROJECT.into(),
            branch_slug: id.clone(),
            route_keys: vec![id.clone()],
            state: BranchLifecycleState::Running,
            is_root: i == 0,
            auto_scale_to_zero: false,
            last_active_at: chrono::Utc::now(),
            last_wake_ms: None,
        });
        branches.push((id, created.unwrap().password.unwrap()));
    }
    assert_eq!(listening_sockets(), before + 1, "all branches are running");

    // Every client gets to its own branch, also with all of them connected at once.
    let connecting: Vec<_> = (branches.iter().cloned())
        .map(|(id, password)| {
            tokio::spawn(async move {
                let client = connect(port, &id, &password).await;
                let sql = format!("CREATE TABLE me (id TEXT); INSERT INTO me VALUES ('{id}')");
                client.batch_execute(&sql).await.unwrap();
                client
            })
        })
        .collect();
    let mut clients = Vec::new();
    for client in connecting {
        clients.push(client.await.unwrap());
    }
    for ((id, _), client) in branches.iter().zip(&clients) {
        let row = client.query_one("SELECT id FROM me", &[]).await.unwrap();
        assert_eq!(row.get::<_, &str>(0), id);
    }
    assert_eq!(listening_sockets(), before + 1, "all branches are in use");

    // A cancel request finds the branch of the connection it belongs to. The query waits for a
    // lock, which takes no memory, and fails with another code if it never gets cancelled.
    let holder = connect(port, &branches[7].0, &branches[7].1).await;
    let lock = "BEGIN; UPDATE me SET id = 'locked'";
    holder.batch_execute(lock).await.unwrap();
    clients[7]
        .batch_execute("SET lock_timeout = '10s'")
        .await
        .unwrap();
    let cancel = clients[7].cancel_token();
    let keep_cancelling = async {
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel.cancel_query(NoTls).await.unwrap();
        }
    };
    let err = tokio::select! {
        res = clients[7].batch_execute("UPDATE me SET id = 'waits'") => res.unwrap_err(),
        () = keep_cancelling => unreachable!(),
    };
    assert_eq!(err.code().unwrap().code(), "57014", "{err:?}");
    holder.batch_execute("ROLLBACK").await.unwrap();
    drop(holder);

    // Stopping a branch ends its sessions and no others. The next client starts it again.
    let (id, password) = &branches[7];
    db.stop_branch(id);
    routes.update_state(id, BranchLifecycleState::Stopped);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !clients[7].is_closed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the session ends with its branch");
    clients[8]
        .query_one("SELECT id FROM me", &[])
        .await
        .unwrap();
    let client = connect(port, id, password).await;
    let row = client.query_one("SELECT id FROM me", &[]).await.unwrap();
    assert_eq!(row.get::<_, &str>(0), id);

    // Also if the proxy still believes that the branch is running.
    db.stop_branch(id);
    let client = connect(port, id, password).await;
    client.query_one("SELECT id FROM me", &[]).await.unwrap();
    // The sockets of the sessions that ended take a moment to close.
    for _ in 0..500 {
        if listening_sockets() == before + 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(listening_sockets(), before + 1, "after restarts");

    shutdown.cancel();
    db.shutdown_all().await;
}

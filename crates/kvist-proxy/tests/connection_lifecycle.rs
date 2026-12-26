//! Clients and backends that hang up, stall or misbehave, and routes that change under them.
//!
//! The backend is a fake, so that a test decides what it sends and when it closes.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use kvist_core::{BranchLifecycleState, KvistError, Result};
use kvist_proxy::protocol::encode_v3_startup;
use kvist_proxy::{
    BranchLifecycleController, BranchRoute, BranchRouteTable, ProxyConfig, ProxyServer, WakeOutcome,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::{CancellationToken, DropGuard};

const LONG: Duration = Duration::from_secs(20);

/// Hands the backend side of every connection to the test.
struct FakeBackends {
    opened: mpsc::UnboundedSender<DuplexStream>,
    running: AtomicBool,
    wakes: AtomicUsize,
    stops: AtomicUsize,
    /// If set, stopping a branch says so on the first one, and then waits for the second one.
    slow_stop: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
}

#[async_trait]
impl BranchLifecycleController for FakeBackends {
    fn connect_branch(&self, branch_id: &str) -> Result<DuplexStream> {
        if !self.running.load(Ordering::SeqCst) {
            return Err(KvistError::Runtime(format!("{branch_id} is not running")));
        }
        let (proxy, backend) = tokio::io::duplex(64 * 1024);
        self.opened.send(backend).unwrap();
        Ok(proxy)
    }

    async fn wake_branch(&self, _: &str) -> Result<WakeOutcome> {
        self.wakes.fetch_add(1, Ordering::SeqCst);
        self.running.store(true, Ordering::SeqCst);
        Ok(WakeOutcome {
            wake_ms: 0.1,
            was_frozen: false,
        })
    }

    async fn freeze_branch(&self, _: &str) -> Result<()> {
        Ok(())
    }

    async fn stop_branch(&self, _: &str) -> Result<()> {
        let slow = self.slow_stop.lock().unwrap().take();
        if let Some((stopping, go_on)) = slow {
            stopping.notify_one();
            go_on.notified().await;
        }
        self.running.store(false, Ordering::SeqCst);
        self.stops.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct Proxy {
    port: u16,
    routes: Arc<BranchRouteTable>,
    backends: Arc<FakeBackends>,
    opened: mpsc::UnboundedReceiver<DuplexStream>,
    _stop: DropGuard,
}

impl Proxy {
    async fn start(config: ProxyConfig) -> Self {
        let routes = Arc::new(BranchRouteTable::new());
        routes.upsert(route("b1"));
        let (tx, opened) = mpsc::unbounded_channel();
        let backends = Arc::new(FakeBackends {
            opened: tx,
            running: AtomicBool::new(true),
            wakes: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            slow_stop: Mutex::new(None),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let controller = Arc::clone(&backends) as Arc<dyn BranchLifecycleController>;
        let server = ProxyServer::new(config, Arc::clone(&routes), controller);
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        tokio::spawn(async move { server.serve_listener(listener, stopped).await });
        Self {
            port,
            routes,
            backends,
            opened,
            _stop: stop.drop_guard(),
        }
    }

    async fn tcp(&self) -> TcpStream {
        TcpStream::connect(("127.0.0.1", self.port)).await.unwrap()
    }

    /// A client whose startup packet arrived at the backend.
    async fn connect(&mut self) -> (TcpStream, DuplexStream) {
        let mut client = self.tcp().await;
        client.write_all(&startup("b1")).await.unwrap();
        let mut backend = within(self.opened.recv()).await.unwrap();
        let len = within(backend.read_u32()).await.unwrap() as usize;
        within(backend.read_exact(&mut vec![0; len - 4]))
            .await
            .unwrap();
        (client, backend)
    }

    async fn wait_until_free(&self) {
        within(async {
            while self.routes.active_connections("b1") > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    }
}

fn no_scaling() -> ProxyConfig {
    ProxyConfig {
        freeze_after: None,
        stop_after: None,
        ..ProxyConfig::default()
    }
}

fn route(id: &str) -> BranchRoute {
    BranchRoute {
        branch_id: id.into(),
        project_slug: "p".into(),
        branch_slug: id.into(),
        route_keys: vec![id.into()],
        state: BranchLifecycleState::Running,
        is_root: false,
        auto_scale_to_zero: true,
        last_active_at: chrono::Utc::now(),
        last_wake_ms: None,
    }
}

fn startup(branch: &str) -> Vec<u8> {
    encode_v3_startup(&[
        ("user".into(), format!("postgres@{branch}")),
        ("database".into(), "postgres".into()),
    ])
    .to_vec()
}

async fn within<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(LONG, work).await.expect("it hangs")
}

async fn read_to_end(client: &mut TcpStream) -> Vec<u8> {
    let mut all = Vec::new();
    within(client.read_to_end(&mut all)).await.unwrap();
    all
}

#[tokio::test]
async fn a_client_that_ignores_the_end_of_its_session_does_not_keep_its_slot() {
    let config = ProxyConfig {
        max_connections: 1,
        ..no_scaling()
    };
    let mut proxy = Proxy::start(config).await;
    let (mut client, mut backend) = proxy.connect().await;
    backend.write_all(b"wrong password").await.unwrap();
    drop(backend);

    // It gets the answer and sees the end, but never closes its own side.
    assert_eq!(read_to_end(&mut client).await, b"wrong password");
    proxy.wait_until_free().await;
    within(async {
        loop {
            let mut next = proxy.tcp().await;
            next.write_all(&startup("b1")).await.unwrap();
            // The only slot is free again, also the global one.
            if let Ok(Some(_)) =
                tokio::time::timeout(Duration::from_millis(100), proxy.opened.recv()).await
            {
                break;
            }
        }
    })
    .await;
    drop(client);
}

#[tokio::test]
async fn the_last_words_of_a_backend_arrive_while_the_client_still_sends() {
    let mut proxy = Proxy::start(no_scaling()).await;
    for _ in 0..20 {
        let (mut client, mut backend) = proxy.connect().await;
        backend.write_all(b"terminating connection").await.unwrap();
        // Nobody reads this any more.
        client.write_all(&[b'Q'; 4096]).await.unwrap();
        drop(backend);
        client.write_all(&[b'Q'; 4096]).await.unwrap();
        assert_eq!(read_to_end(&mut client).await, b"terminating connection");
    }
    proxy.wait_until_free().await;
}

#[tokio::test]
async fn a_client_that_is_done_sending_still_gets_all_answers() {
    let mut proxy = Proxy::start(no_scaling()).await;
    let (mut client, mut backend) = proxy.connect().await;
    client.write_all(b"question").await.unwrap();
    client.shutdown().await.unwrap();
    let mut asked = Vec::new();
    within(backend.read_to_end(&mut asked)).await.unwrap();
    assert_eq!(asked, b"question");

    let answer = vec![b'a'; 300_000];
    let sent = answer.clone();
    let sending = tokio::spawn(async move { backend.write_all(&sent).await });
    assert!(read_to_end(&mut client).await == answer);
    within(sending).await.unwrap().unwrap();
    proxy.wait_until_free().await;
}

#[tokio::test]
async fn a_client_that_disappears_ends_its_session() {
    let mut proxy = Proxy::start(no_scaling()).await;
    let (client, mut backend) = proxy.connect().await;
    backend.write_all(&[0; 1000]).await.unwrap();
    // Unread data makes this a reset instead of an orderly end.
    within(client.readable()).await.unwrap();
    client.set_zero_linger().unwrap();
    drop(client);
    within(backend.read_to_end(&mut Vec::new())).await.unwrap();
    drop(backend);
    proxy.wait_until_free().await;
}

/// A backend finds out that a client is gone by sending something.
#[tokio::test]
async fn a_client_that_hangs_up_is_noticed_once_the_backend_sends() {
    let mut proxy = Proxy::start(no_scaling()).await;
    let (client, mut backend) = proxy.connect().await;
    drop(client);
    within(backend.read_to_end(&mut Vec::new())).await.unwrap();
    within(async {
        while backend.write_all(b"probe").await.is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    proxy.wait_until_free().await;
}

#[tokio::test]
async fn hostile_clients_give_their_slot_back() {
    let config = ProxyConfig {
        max_connections: 1,
        ..no_scaling()
    };
    let mut proxy = Proxy::start(config).await;
    let mut oversized = (i32::MAX - 1).to_be_bytes().to_vec();
    oversized.extend_from_slice(&196_608i32.to_be_bytes());
    let ssl_request = [0, 0, 0, 8, 4, 210, 22, 47];
    let whole = startup("b1");
    let cases: [(&str, &[u8]); 9] = [
        ("nothing", b""),
        ("part of the length", &whole[..2]),
        ("part of the packet", &whole[..whole.len() - 3]),
        ("another protocol", b"GET / HTTP/1.1\r\nHost: kvist\r\n\r\n"),
        ("random bytes", &[0xff; 512]),
        ("a TLS hello without a request", &[0x16, 3, 1, 2, 0, 1, 0]),
        ("a huge length", &oversized),
        ("a negative length", &[0x80, 0, 0, 0, 0, 3, 0, 0]),
        ("only SSLRequest", &ssl_request),
    ];
    for stalls in [false, true] {
        for (name, bytes) in cases {
            let mut client = proxy.tcp().await;
            client.write_all(bytes).await.unwrap();
            if stalls {
                // The clock jumps to the next timeout whenever everybody waits.
                // It can do so before the system delivers what the proxy sent, so that only the
                // real time tells whether the proxy waits forever.
                let started = std::time::Instant::now();
                tokio::time::pause();
                loop {
                    match tokio::time::timeout(LONG, client.read(&mut [0; 512])).await {
                        Ok(Ok(1..)) => {}
                        Ok(Ok(0) | Err(_)) => break,
                        Err(_) => {
                            assert!(started.elapsed() < LONG, "{name}: the proxy waits forever")
                        }
                    }
                }
                tokio::time::resume();
            }
            drop(client);
            // Nobody else gets in as long as this one counts.
            within(async {
                loop {
                    let mut next = proxy.tcp().await;
                    next.write_all(&whole).await.unwrap();
                    let opened = proxy.opened.recv();
                    match tokio::time::timeout(Duration::from_millis(50), opened).await {
                        Ok(backend) => break drop(backend.unwrap()),
                        Err(_) => continue,
                    }
                }
            })
            .await;
            proxy.wait_until_free().await;
            // One that came late must not count for the next case.
            while proxy.opened.try_recv().is_ok() {}
        }
    }
}

#[tokio::test]
async fn silent_clients_above_the_limit_do_not_pile_up() {
    let config = ProxyConfig {
        max_connections: 1,
        ..no_scaling()
    };
    let mut proxy = Proxy::start(config).await;
    let (_client, _backend) = proxy.connect().await;

    let mut silent = Vec::new();
    for _ in 0..100 {
        silent.push(proxy.tcp().await);
    }
    let mut told_why = 0;
    for client in &mut silent {
        let answer = read_to_end(client).await;
        assert!(answer.is_empty() || answer.windows(5).any(|w| w == b"53300"));
        told_why += usize::from(!answer.is_empty());
    }
    assert!((1..100).contains(&told_why), "{told_why} waited");
}

#[tokio::test]
async fn a_route_that_is_replaced_counts_only_its_own_connections() {
    let config = ProxyConfig {
        max_connections_per_branch: 1,
        ..no_scaling()
    };
    let mut proxy = Proxy::start(config).await;
    let (mut old, mut old_backend) = proxy.connect().await;
    proxy.routes.remove("b1");
    proxy.routes.upsert(route("b1"));
    let (mut new, mut new_backend) = proxy.connect().await;
    assert_eq!(proxy.routes.active_connections("b1"), 1);

    // The old session goes on until somebody ends it.
    old.write_all(b"?").await.unwrap();
    assert_eq!(within(old_backend.read_u8()).await.unwrap(), b'?');
    old.shutdown().await.unwrap();
    drop(old_backend);
    assert_eq!(read_to_end(&mut old).await, b"");
    // The proxy counts just before it closes the connection, or just after.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(proxy.routes.active_connections("b1"), 1, "the new one");

    let mut third = proxy.tcp().await;
    third.write_all(&startup("b1")).await.unwrap();
    let refused = read_to_end(&mut third).await;
    assert!(refused.windows(5).any(|w| w == b"53300"), "{refused:?}");

    new.write_all(b"!").await.unwrap();
    assert_eq!(within(new_backend.read_u8()).await.unwrap(), b'!');
    drop((new, new_backend));
    proxy.wait_until_free().await;
    let _ = proxy.connect().await;
}

#[tokio::test]
async fn a_client_that_arrives_while_its_branch_is_stopped_gets_a_new_start() {
    let config = ProxyConfig {
        freeze_after: None,
        stop_after: Some(Duration::ZERO),
        idle_check_interval: Duration::from_millis(5),
        ..ProxyConfig::default()
    };
    let mut proxy = Proxy::start(config).await;
    // Whatever the reaper did so far.
    let mut idle = route("b1");
    idle.auto_scale_to_zero = false;
    proxy.routes.upsert(idle);
    tokio::time::sleep(Duration::from_millis(50)).await;
    proxy.backends.running.store(true, Ordering::SeqCst);
    let (stopping, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *proxy.backends.slow_stop.lock().unwrap() = Some((Arc::clone(&stopping), Arc::clone(&go_on)));
    let wakes = proxy.backends.wakes.load(Ordering::SeqCst);
    proxy.routes.upsert(route("b1"));
    within(stopping.notified()).await;

    let mut client = proxy.tcp().await;
    client.write_all(&startup("b1")).await.unwrap();
    let early = tokio::time::timeout(Duration::from_millis(200), proxy.opened.recv()).await;
    assert!(early.is_err(), "connected to a branch that is going away");
    go_on.notify_one();
    let _backend = within(proxy.opened.recv()).await.unwrap();
    assert_eq!(proxy.backends.wakes.load(Ordering::SeqCst), wakes + 1);
    assert!(proxy.backends.running.load(Ordering::SeqCst));
    let state = proxy.routes.get_by_id("b1").unwrap().state;
    assert_eq!(state, BranchLifecycleState::Running);
}

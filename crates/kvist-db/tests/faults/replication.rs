use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvist_db::{ReplicationPrimary, ReplicationReplica, StoreConfig, Value};
use kvist_store::{KvistStore, WriteBatch};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::{damage_root_page, seeds, sql};

type Rows = BTreeMap<Vec<u8>, Vec<u8>>;

fn rows(store: &KvistStore, branch: &str) -> Rows {
    let snap = store.read_branch(branch).unwrap();
    snap.range(None, None).unwrap().into_iter().collect()
}

struct Primary {
    store: KvistStore,
    addr: SocketAddr,
    _stop: watch::Sender<bool>,
}

async fn serve(store: KvistStore) -> Primary {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = watch::channel(false);
    let primary = ReplicationPrimary::new(store.clone());
    tokio::spawn(async move { primary.serve(listener, stopped).await });
    Primary {
        store,
        addr,
        _stop: stop,
    }
}

fn open(dir: &Path) -> KvistStore {
    let config = StoreConfig {
        history_retention: Some(Duration::ZERO),
        ..StoreConfig::default()
    };
    KvistStore::open(dir, config).unwrap()
}

/// What happens to the answer of the primary.
#[derive(Clone, Copy, Debug)]
enum Line {
    Good,
    /// Cut after so many bytes.
    Cut(u64),
    /// One bit is wrong.
    Flip(u64),
}

/// A connection to `to` that is as bad as `line` says.
async fn proxy(to: SocketAddr, line: Arc<Mutex<Line>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let (server, line) = (TcpStream::connect(to).await.unwrap(), *line.lock().unwrap());
            tokio::spawn(async move {
                let (mut client_rx, mut client_tx) = client.into_split();
                let (mut server_rx, mut server_tx) = server.into_split();
                let requests = tokio::io::copy(&mut client_rx, &mut server_tx);
                let answers = async {
                    let (mut buf, mut at) = (vec![0; 8192], 0);
                    while let Ok(n @ 1..) = server_rx.read(&mut buf).await {
                        let mut send = n;
                        match line {
                            Line::Flip(pos) if (at..at + n as u64).contains(&pos) => {
                                buf[(pos - at) as usize] ^= 0x10;
                            }
                            Line::Cut(pos) => send = n.min(pos.saturating_sub(at) as usize),
                            _ => {}
                        }
                        if client_tx.write_all(&buf[..send]).await.is_err() || send < n {
                            break;
                        }
                        at += n as u64;
                    }
                };
                tokio::select! {
                    _ = async { let _ = requests.await; std::future::pending::<()>().await } => {}
                    () = answers => {}
                }
            });
        }
    });
    addr
}

/// Transactions move amounts between rows, so the sum shows whether a replica has half of one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replicas_converge_over_a_bad_line() {
    const ROWS: u32 = 400;
    let sum = |rows: &Rows| -> i64 {
        let number = |v: &Vec<u8>| i64::from_le_bytes(v[..8].try_into().unwrap());
        rows.values().map(number).sum()
    };
    for seed in seeds(3) {
        let mut rng = StdRng::seed_from_u64(seed);
        let dir = TempDir::new().unwrap();
        let primary = serve(open(&dir.path().join("primary"))).await;
        let mut first = WriteBatch::new("main");
        for i in 0..ROWS {
            first.put(
                i.to_be_bytes(),
                [&0i64.to_le_bytes()[..], &[7; 500]].concat(),
            );
        }
        primary.store.commit(first).unwrap();

        let line = Arc::new(Mutex::new(Line::Good));
        let addr = proxy(primary.addr, Arc::clone(&line)).await;
        let mut replicas: Vec<_> = (0..2)
            .map(|i| ReplicationReplica::new(addr, dir.path().join(format!("replica{i}"))))
            .collect();

        // Writes, checkpoints and vacuums go on all the time.
        let stop = Arc::new(AtomicBool::new(false));
        let writer = std::thread::spawn({
            let (store, stop) = (primary.store.clone(), Arc::clone(&stop));
            let mut rng = StdRng::seed_from_u64(seed + 100);
            move || {
                for step in 0.. {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let mut values = [rng.random_range(-50..50i64), 0];
                    values[1] = -values[0];
                    let mut batch = WriteBatch::new("main");
                    let at = rng.random_range(0..ROWS - 1);
                    for (i, change) in values.iter().enumerate() {
                        let key = (at + i as u32).to_be_bytes();
                        let old = store.get("main", &key).unwrap().unwrap();
                        let old = i64::from_le_bytes(old[..8].try_into().unwrap());
                        let filler = vec![step as u8; rng.random_range(0..900)];
                        batch.put(key, [&(old + change).to_le_bytes()[..], &filler].concat());
                    }
                    store.commit(batch).unwrap();
                    match step % 40 {
                        10 => store.checkpoint().unwrap(),
                        20 => drop(store.vacuum().unwrap()),
                        30 => {
                            // Space that the next vacuum cuts off the end of the file.
                            let mut batch = WriteBatch::new("main");
                            for i in 0..200u32 {
                                batch.put([b"z", &i.to_be_bytes()[..]].concat(), vec![0; 900]);
                            }
                            store.commit(batch).unwrap();
                            let mut batch = WriteBatch::new("main");
                            for i in 0..200u32 {
                                batch.delete([b"z", &i.to_be_bytes()[..]].concat());
                            }
                            store.commit(batch).unwrap();
                        }
                        _ => {}
                    }
                    std::thread::sleep(Duration::from_micros(300));
                }
            }
        });

        let (mut good, mut bad) = (0, 0);
        for round in 0..30 {
            // Even the shortest answer with a change is longer than 2000 bytes.
            let end = [2_000, 300_000][usize::from(rng.random_bool(0.5))];
            *line.lock().unwrap() = match rng.random_range(0..3) {
                0 => Line::Good,
                1 => Line::Cut(rng.random_range(0..end)),
                _ => Line::Flip(rng.random_range(0..end)),
            };
            let replica = &mut replicas[round % 2];
            if rng.random_bool(0.2) {
                // A restart.
                *replica = ReplicationReplica::new(addr, replica.local_dir());
            }
            let before = replica.store().map(|s| s.branch_head("main").unwrap());
            match replica.sync_once().await {
                Ok(_) => good += 1,
                Err(_) => {
                    bad += 1;
                    assert_eq!(
                        before,
                        replica.store().map(|s| s.branch_head("main").unwrap())
                    );
                }
            }
            if let Some(store) = replica.store() {
                assert!(
                    store.branch_head("main").unwrap() >= before.unwrap_or(kvist_db::CommitId(0))
                );
                assert_eq!(sum(&rows(store, "main")), 0, "seed {seed}, round {round}");
            }
        }
        assert!(good > 3 && bad > 3, "{good} good, {bad} bad");
        stop.store(true, Ordering::SeqCst);
        writer.join().unwrap();
        *line.lock().unwrap() = Line::Good;
        for replica in &mut replicas {
            replica.sync_once().await.unwrap();
            assert!(rows(replica.store().unwrap(), "main") == rows(&primary.store, "main"));
        }
    }
}

/// Damage used to be written to the replica as it was, or made the client panic.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replica_refuses_a_damaged_stream() {
    let dir = TempDir::new().unwrap();
    let primary = serve(open(&dir.path().join("primary"))).await;
    for i in 0..50u32 {
        primary
            .store
            .put("main", i.to_be_bytes(), vec![i as u8; 300])
            .unwrap();
    }
    let line = Arc::new(Mutex::new(Line::Good));
    let addr = proxy(primary.addr, Arc::clone(&line)).await;
    let mut replica = ReplicationReplica::new(addr, dir.path().join("replica"));
    replica.sync_once().await.unwrap();
    let old = rows(replica.store().unwrap(), "main");
    for i in 0..50u32 {
        primary
            .store
            .put("main", i.to_be_bytes(), vec![!i as u8; 300])
            .unwrap();
    }

    // Handshake: 64 bytes. Header: 24. Then 8 bytes of page id and the page, again and again.
    let page = |n: u64| 88 + n * 4_104;
    let mut damage: Vec<u64> = (64..100).step_by(3).collect();
    damage.extend([0, 40, 68, 72, 76, 80, 84, 87]);
    for n in 0..4 {
        damage.extend([
            page(n),
            page(n) + 6,
            page(n) + 7,
            page(n) + 8,
            page(n) + 3_000,
        ]);
    }
    for pos in damage {
        *line.lock().unwrap() = Line::Flip(pos);
        let res = tokio::time::timeout(Duration::from_secs(20), replica.sync_once()).await;
        assert!(res.expect("hangs").is_err(), "flipped byte {pos}");
        assert!(
            rows(replica.store().unwrap(), "main") == old,
            "flipped byte {pos}"
        );
    }
    *line.lock().unwrap() = Line::Good;
    replica.sync_once().await.unwrap();
    assert!(rows(replica.store().unwrap(), "main") == rows(&primary.store, "main"));
}

/// It used to wait forever, and nobody else could use the directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replica_gives_up_on_a_silent_primary() {
    let dir = TempDir::new().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut replica = ReplicationReplica::new(addr, dir.path().join("replica"))
        .with_timeout(Duration::from_millis(100));
    let res = tokio::time::timeout(Duration::from_secs(5), replica.sync_once()).await;
    assert_eq!(
        res.unwrap().unwrap_err().kind(),
        std::io::ErrorKind::TimedOut
    );
}

fn tmp_files(dir: &Path) -> usize {
    let files = std::fs::read_dir(dir).unwrap().flatten();
    files
        .filter(|f| f.file_name().to_string_lossy().ends_with(".tmp"))
        .count()
}

/// Each of them left a copy of the whole database behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_and_killed_syncs_leave_no_files() {
    let dir = TempDir::new().unwrap();
    let primary = serve(open(&dir.path().join("primary"))).await;
    primary.store.put("main", "k", "v").unwrap();
    let to = dir.path().join("replica");
    let mut replica = ReplicationReplica::new(primary.addr, &to);
    // On another thread, as servers do.
    let synced = tokio::spawn(async move {
        replica.sync_once().await.unwrap();
        replica
    });
    let mut replica = synced.await.unwrap();

    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cancelled = ReplicationReplica::new(silent.local_addr().unwrap(), &to);
    let res = tokio::time::timeout(Duration::from_millis(200), cancelled.sync_once()).await;
    assert!(res.is_err());
    assert_eq!(tmp_files(&to), 0);

    std::fs::write(to.join("kvist.data.sync.1.1.tmp"), "killed").unwrap();
    replica.sync_once().await.unwrap();
    assert_eq!(tmp_files(&to), 0);
}

/// All pages were sent again after a restart, and a damaged page was never replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_replica_only_gets_what_it_lacks() {
    let dir = TempDir::new().unwrap();
    let primary = serve(open(&dir.path().join("primary"))).await;
    let x = "x".repeat(300);
    sql(
        &primary.store,
        &format!(
            "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);
             INSERT INTO t SELECT i, '{x}' FROM generate_series(1, 1000) i"
        ),
    );
    let to = dir.path().join("replica");
    let all = ReplicationReplica::new(primary.addr, &to)
        .sync_once()
        .await
        .unwrap();
    sql(&primary.store, "UPDATE t SET v = 'new' WHERE id = 500");
    let mut replica = ReplicationReplica::new(primary.addr, &to);
    let some = replica.sync_once().await.unwrap();
    assert!(some.pages_received < all.pages_received / 3, "{some:?}");

    damage_root_page(&to, replica.store().unwrap());
    let one = replica.sync_once().await.unwrap();
    assert_eq!(one.pages_received, 1);
    let count = sql(
        replica.store().unwrap(),
        "SELECT count(*) FROM t WHERE v <> 'new'",
    );
    assert_eq!(count, [[Value::Int64(999)]]);
}

/// Someone opened the replica for writing. Its own superblock is newer than that of the primary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replica_that_was_written_to_becomes_a_replica_again() {
    let dir = TempDir::new().unwrap();
    let primary = serve(open(&dir.path().join("primary"))).await;
    primary.store.put("main", "k", "primary").unwrap();
    let to = dir.path().join("replica");
    for writes in 1..4 {
        let mut replica = ReplicationReplica::new(primary.addr, &to);
        replica.sync_once().await.unwrap();
        assert!(rows(replica.store().unwrap(), "main") == rows(&primary.store, "main"));
        drop(replica);
        let store = open(&to);
        for i in 0..writes {
            store.put("main", format!("k{i}"), "replica").unwrap();
            store.checkpoint().unwrap();
        }
        store.put("main", "wal", "replica").unwrap();
    }
}

/// The replica used to get the damaged page, with a matching SHA-256, instead of its good one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_damaged_page_is_not_replicated() {
    let dir = TempDir::new().unwrap();
    let primary = serve(open(&dir.path().join("primary"))).await;
    primary.store.put("main", "k", vec![1; 1_000]).unwrap();
    let mut replica = ReplicationReplica::new(primary.addr, dir.path().join("replica"));
    replica.sync_once().await.unwrap();
    damage_root_page(&dir.path().join("primary"), &primary.store);
    assert!(replica.sync_once().await.is_err());
    let value = replica.store().unwrap().get("main", b"k").unwrap();
    assert_eq!(value, Some(vec![1; 1_000]));
}

/// Queries go on while the files under them are replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readers_of_a_replica_never_see_a_mix() {
    let dir = TempDir::new().unwrap();
    let primary = serve(open(&dir.path().join("primary"))).await;
    let write = |n: u8| {
        let mut batch = WriteBatch::new("main");
        for i in 0..200u32 {
            batch.put(i.to_be_bytes(), vec![n; 400]);
        }
        primary.store.commit(batch).unwrap();
    };
    write(0);
    let mut replica = ReplicationReplica::new(primary.addr, dir.path().join("replica"));
    replica.sync_once().await.unwrap();
    let current = Arc::new(Mutex::new(replica.store().unwrap().clone()));
    let (stop, scans) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
    );
    let newest = Arc::new(AtomicI64::new(0));
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let (current, stop) = (Arc::clone(&current), Arc::clone(&stop));
            let (scans, newest) = (Arc::clone(&scans), Arc::clone(&newest));
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let at_least = newest.load(Ordering::SeqCst);
                    let store = current.lock().unwrap().clone();
                    let rows = rows(&store, "main");
                    let first = rows.values().next().unwrap()[0];
                    assert!(rows.len() == 200 && rows.values().all(|v| *v == vec![first; 400]));
                    assert!(i64::from(first) >= at_least);
                    scans.fetch_add(1, Ordering::SeqCst);
                }
            })
        })
        .collect();
    for n in 1..25 {
        write(n);
        if n % 5 == 0 {
            primary.store.vacuum().unwrap();
        }
        replica.sync_once().await.unwrap();
        *current.lock().unwrap() = replica.store().unwrap().clone();
        newest.store(i64::from(n), Ordering::SeqCst);
    }
    stop.store(true, Ordering::SeqCst);
    for reader in readers {
        reader.join().unwrap();
    }
    assert!(scans.load(Ordering::SeqCst) > 10);
}

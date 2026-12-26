//! Many statements that wait for the same lock.

use std::sync::Arc;
use std::time::Duration;

use kvist_store::{KvistStore, SimIo, StoreConfig, SystemClock};
use kvist_wire::{BranchTelemetry, DEFAULT_MAX_CONNECTIONS, PgWireServer, server_runtime};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio_postgres::{Client, Config, NoTls};

/// More than the threads that Tokio has by default.
const WAITERS: usize = 600;

async fn connect(srv: &PgWireServer, server: &Handle, stop: &watch::Sender<bool>) -> Client {
    let stream = {
        let _on_server = server.enter();
        srv.connect(stop.subscribe())
    };
    let mut config = Config::new();
    config.user("postgres").dbname("postgres");
    let (client, connection) = config.connect_raw(stream, NoTls).await.unwrap();
    tokio::spawn(connection);
    client
}

async fn commit_while_others_wait(server: &Handle) {
    let io = || Arc::new(SimIo::new());
    let store = KvistStore::open_with_io(io(), io(), Arc::new(SystemClock), StoreConfig::default());
    let telemetry = Arc::new(BranchTelemetry::new(None));
    let srv = PgWireServer::new(store.unwrap()).with_telemetry(Arc::clone(&telemetry));
    let (stop, _) = watch::channel(false);

    let holder = connect(&srv, server, &stop).await;
    let sql = "CREATE TABLE t (id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (1, 0);";
    holder.batch_execute(sql).await.unwrap();
    let hold = "BEGIN; UPDATE t SET n = n + 1 WHERE id = 1";
    holder.batch_execute(hold).await.unwrap();

    let mut waiters = Vec::new();
    for _ in 0..WAITERS {
        let client = connect(&srv, server, &stop).await;
        // More than the fast path for one row can do, which needs no thread.
        let sql = "UPDATE t SET n = n + 1 WHERE id IN (1, 2)";
        waiters.push(tokio::spawn(async move { client.batch_execute(sql).await }));
    }
    let waiting = || {
        telemetry
            .sessions()
            .iter()
            .filter(|s| s.waiting_for_lock)
            .count()
    };
    while waiting() < WAITERS {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let other = connect(&srv, server, &stop).await;
    other.batch_execute("SELECT 1").await.unwrap();
    holder.batch_execute("COMMIT").await.unwrap();
    for waiter in waiters {
        waiter.await.unwrap().unwrap();
    }
    let row = holder.query_one("SELECT n FROM t", &[]).await.unwrap();
    assert_eq!(row.get::<_, i32>(0), 1 + WAITERS as i32);
}

/// The holder of the lock can still commit, and new clients get an answer.
#[tokio::test]
async fn a_lock_with_many_waiters_does_not_freeze_the_server() {
    // The clients have a runtime of their own, so they notice if the server's is frozen.
    let server = server_runtime(DEFAULT_MAX_CONNECTIONS).unwrap();
    let test = commit_while_others_wait(server.handle());
    let done = tokio::time::timeout(Duration::from_secs(60), test).await;
    server.shutdown_background();
    done.expect("the server answers");
}

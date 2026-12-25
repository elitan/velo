//! Official Martin Kleppmann **Hermitage** ACID Isolation Matrix Tests!
//! Reference: https://github.com/ept/hermitage
//!
//! Tests every classic Adya / ANSI SQL isolation anomaly over live concurrent PG-wire clients:
//! - G0:       Dirty Write (prevented)
//! - G1a:      Aborted Read (prevented)
//! - G1b:      Intermediate Read (prevented)
//! - G1c:      Circular Information Flow (prevented)
//! - P4:       Lost Update (prevented via SSI write-conflict detection -> SQLSTATE 40001)
//! - G-single: Read Skew (prevented by MVCC Snapshot Isolation)
//! - G2-item:  Write Skew (tested — will upgrade to full Serializable predicate/read-set SSI!)
//! - G2:       Phantom Read (prevented by MVCC Snapshot Isolation)

use std::time::Duration;

use kvist_db::KvistDb;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_postgres::NoTls;

async fn start_server() -> (u16, watch::Sender<bool>) {
    let vdb = KvistDb::open_in_memory().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, mut rx) = watch::channel(false);
    let srv = kvist_wire::PgWireServer::new(vdb.store().clone());
    tokio::spawn(async move {
        let _ = srv.serve_listener(listener, &mut rx).await;
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    (port, tx)
}

async fn connect(port: u16) -> tokio_postgres::Client {
    let (client, conn) = tokio_postgres::connect(
        &format!("host=127.0.0.1 port={port} user=postgres dbname=postgres"),
        NoTls,
    )
    .await
    .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
}

async fn reset_hermitage_table(c: &tokio_postgres::Client) {
    c.batch_execute(
        "DROP TABLE IF EXISTS test;
         CREATE TABLE test (id INT PRIMARY KEY, value INT NOT NULL);
         INSERT INTO test (id, value) VALUES (1, 10), (2, 20);",
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hermitage_acid_isolation_matrix() {
    let (port, shutdown) = start_server().await;
    let c1 = connect(port).await;
    let c2 = connect(port).await;

    // 1. G1a: Aborted Read (T2 must never see T1's rolled-back write)
    reset_hermitage_table(&c1).await;
    c1.batch_execute("BEGIN; UPDATE test SET value = 101 WHERE id = 1;")
        .await
        .unwrap();
    let v: i32 = c2
        .query_one("SELECT value FROM test WHERE id = 1", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(v, 10, "G1a Aborted Read violation!");
    c1.batch_execute("ROLLBACK;").await.unwrap();
    let v_after: i32 = c2
        .query_one("SELECT value FROM test WHERE id = 1", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(v_after, 10, "G1a after rollback violation!");

    // 2. G1b: Intermediate Read (T2 must never see T1's uncommitted intermediate write)
    reset_hermitage_table(&c1).await;
    c1.batch_execute(
        "BEGIN ISOLATION LEVEL SERIALIZABLE; UPDATE test SET value = 101 WHERE id = 1;",
    )
    .await
    .unwrap();
    c2.batch_execute("BEGIN ISOLATION LEVEL SERIALIZABLE;")
        .await
        .unwrap();
    let v_mid: i32 = c2
        .query_one("SELECT value FROM test WHERE id = 1", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(v_mid, 10, "G1b Intermediate Read violation!");
    c1.batch_execute("UPDATE test SET value = 102 WHERE id = 1; COMMIT;")
        .await
        .unwrap();
    // Under Snapshot Isolation, c2 still sees its snapshot value (10)
    let v_snap: i32 = c2
        .query_one("SELECT value FROM test WHERE id = 1", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(v_snap, 10, "G1b snapshot consistency violation!");
    c2.batch_execute("COMMIT;").await.unwrap();

    // 3. G0: Dirty Write (concurrent conflicting writes on id=1 & id=2 cannot interleave!)
    reset_hermitage_table(&c1).await;
    c1.batch_execute(
        "BEGIN ISOLATION LEVEL SERIALIZABLE; UPDATE test SET value = 11 WHERE id = 1;",
    )
    .await
    .unwrap();
    c2.batch_execute(
        "BEGIN ISOLATION LEVEL SERIALIZABLE; UPDATE test SET value = 12 WHERE id = 1;",
    )
    .await
    .unwrap();
    c1.batch_execute("UPDATE test SET value = 21 WHERE id = 2; COMMIT;")
        .await
        .unwrap();
    c2.batch_execute("UPDATE test SET value = 22 WHERE id = 2;")
        .await
        .unwrap();
    let c2_res = c2.batch_execute("COMMIT;").await;
    assert!(c2_res.is_err(), "G0 Dirty Write must abort conflicting T2!");
    let _ = c2.batch_execute("ROLLBACK;").await;
    let r1: i32 = c1
        .query_one("SELECT value FROM test WHERE id = 1", &[])
        .await
        .unwrap()
        .get(0);
    let r2: i32 = c1
        .query_one("SELECT value FROM test WHERE id = 2", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!((r1, r2), (11, 21), "G0 corrupted state!");

    // 4. P4: Lost Update (both read 10 and update id=1; second committer MUST abort with 40001!)
    reset_hermitage_table(&c1).await;
    c1.batch_execute("BEGIN ISOLATION LEVEL SERIALIZABLE;")
        .await
        .unwrap();
    c2.batch_execute("BEGIN ISOLATION LEVEL SERIALIZABLE;")
        .await
        .unwrap();
    let _: i32 = c1
        .query_one("SELECT value FROM test WHERE id = 1", &[])
        .await
        .unwrap()
        .get(0);
    let _: i32 = c2
        .query_one("SELECT value FROM test WHERE id = 1", &[])
        .await
        .unwrap()
        .get(0);
    c1.batch_execute("UPDATE test SET value = 11 WHERE id = 1; COMMIT;")
        .await
        .unwrap();
    c2.batch_execute("UPDATE test SET value = 12 WHERE id = 1;")
        .await
        .unwrap();
    let p4_err = c2.batch_execute("COMMIT;").await.unwrap_err();
    assert_eq!(
        p4_err.code().map(|c| c.code()),
        Some("40001"),
        "P4 Lost Update must return SQLSTATE 40001"
    );
    let _ = c2.batch_execute("ROLLBACK;").await;

    // 5. G-single: Read Skew (T1 reads id=1, T2 transfers between id=1 & id=2 and commits, T1 reads id=2)
    reset_hermitage_table(&c1).await;
    c1.batch_execute("BEGIN ISOLATION LEVEL SERIALIZABLE;")
        .await
        .unwrap();
    let x: i32 = c1
        .query_one("SELECT value FROM test WHERE id = 1", &[])
        .await
        .unwrap()
        .get(0);
    c2.batch_execute(
        "BEGIN ISOLATION LEVEL SERIALIZABLE; UPDATE test SET value = 15 WHERE id = 1; UPDATE test SET value = 15 WHERE id = 2; COMMIT;",
    )
    .await
    .unwrap();
    let y: i32 = c1
        .query_one("SELECT value FROM test WHERE id = 2", &[])
        .await
        .unwrap()
        .get(0);
    c1.batch_execute("COMMIT;").await.unwrap();
    assert_eq!(
        x + y,
        30,
        "G-single Read Skew violation (saw x={x}, y={y})!"
    );
    assert_eq!((x, y), (10, 20));

    // 6. G1c: Circular Information Flow (T1 writes id=1 & reads id=2; T2 writes id=2 & reads id=1)
    reset_hermitage_table(&c1).await;
    c1.batch_execute(
        "BEGIN ISOLATION LEVEL SERIALIZABLE; UPDATE test SET value = 11 WHERE id = 1;",
    )
    .await
    .unwrap();
    c2.batch_execute(
        "BEGIN ISOLATION LEVEL SERIALIZABLE; UPDATE test SET value = 22 WHERE id = 2;",
    )
    .await
    .unwrap();
    let c1_saw_2: i32 = c1
        .query_one("SELECT value FROM test WHERE id = 2", &[])
        .await
        .unwrap()
        .get(0);
    let c2_saw_1: i32 = c2
        .query_one("SELECT value FROM test WHERE id = 1", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(c1_saw_2, 20);
    assert_eq!(c2_saw_1, 10);
    c1.batch_execute("COMMIT;").await.unwrap();
    let _ = c2.batch_execute("COMMIT;").await;
    let _ = c2.batch_execute("ROLLBACK;").await;

    // 7. G2 (Phantom Read): T1 runs range query twice while T2 inserts matching row and commits
    reset_hermitage_table(&c1).await;
    c1.batch_execute("BEGIN ISOLATION LEVEL SERIALIZABLE;")
        .await
        .unwrap();
    let cnt1: i64 = c1
        .query_one("SELECT COUNT(*) FROM test WHERE value >= 10", &[])
        .await
        .unwrap()
        .get(0);
    c2.batch_execute(
        "BEGIN ISOLATION LEVEL SERIALIZABLE; INSERT INTO test VALUES (3, 30); COMMIT;",
    )
    .await
    .unwrap();
    let cnt2: i64 = c1
        .query_one("SELECT COUNT(*) FROM test WHERE value >= 10", &[])
        .await
        .unwrap()
        .get(0);
    c1.batch_execute("COMMIT;").await.unwrap();
    assert_eq!(cnt1, cnt2, "Phantom Read violation!");

    // 8. G2-item (Write Skew — full Serializable SSI check!)
    reset_hermitage_table(&c1).await;
    c1.batch_execute("BEGIN ISOLATION LEVEL SERIALIZABLE;")
        .await
        .unwrap();
    c2.batch_execute("BEGIN ISOLATION LEVEL SERIALIZABLE;")
        .await
        .unwrap();
    let _ = c1
        .query("SELECT id, value FROM test WHERE id IN (1, 2)", &[])
        .await
        .unwrap();
    let _ = c2
        .query("SELECT id, value FROM test WHERE id IN (1, 2)", &[])
        .await
        .unwrap();
    c1.batch_execute("UPDATE test SET value = 11 WHERE id = 1;")
        .await
        .unwrap();
    c2.batch_execute("UPDATE test SET value = 22 WHERE id = 2;")
        .await
        .unwrap();
    c1.batch_execute("COMMIT;").await.unwrap();
    let g2_item_res = c2.batch_execute("COMMIT;").await;
    let g2_item_prevented = g2_item_res.is_err();
    let _ = c2.batch_execute("ROLLBACK;").await;

    assert!(
        g2_item_prevented,
        "G2-item Write Skew MUST be prevented by full Serializable SSI!"
    );

    // 9. PostgreSQL-default READ COMMITTED EvalPlanQual: 8 concurrent clients updating ONE hot row!
    reset_hermitage_table(&c1).await;
    c1.batch_execute("UPDATE test SET value = 0 WHERE id = 1;")
        .await
        .unwrap();
    let mut joins = Vec::new();
    for _ in 0..8 {
        joins.push(tokio::spawn(async move {
            let cli = connect(port).await;
            let stmt = cli
                .prepare("UPDATE test SET value = value + $1 WHERE id = $2")
                .await
                .unwrap();
            for _ in 0..25 {
                cli.batch_execute("BEGIN;").await.unwrap();
                cli.execute(&stmt, &[&1i32, &1i32]).await.unwrap();
                cli.batch_execute("COMMIT;").await.unwrap();
            }
        }));
    }
    for j in joins {
        j.await.unwrap();
    }
    let final_val: i32 = c1
        .query_one("SELECT value FROM test WHERE id = 1", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        final_val, 200,
        "READ COMMITTED EvalPlanQual lost updates! expected 200, got {final_val}"
    );

    eprintln!(
        "HERMITAGE MATRIX: G0=PASS G1a=PASS G1b=PASS G1c=PASS P4=PASS G-single=PASS Phantom=PASS G2-item(SSI)=PASS + READ COMMITTED EvalPlanQual(200/200)=PASS!"
    );

    let _ = shutdown.send(true);
}

//! Head-to-Head Live Benchmark: KvistDB (native Rust CoW) vs Local PostgreSQL!
//!
//! Run with: `cargo run --release -p kvist-db --example bench_vs_postgres`

use std::net::TcpListener as StdTcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use kvist_db::{KvistDb, MergeStrategy};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_postgres::NoTls;

async fn connect(port: u16) -> tokio_postgres::Client {
    let (client, conn) = tokio_postgres::connect(
        &format!("host=127.0.0.1 port={port} user=postgres dbname=postgres"),
        NoTls,
    )
    .await
    .expect("connect");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
}

#[tokio::main]
async fn main() {
    let base = std::env::temp_dir().join(format!("kvist-vs-pg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let pg_dir = base.join("pgdata");
    let vdb_dir = base.join("kvistdb");
    std::fs::create_dir_all(&pg_dir).unwrap();

    // Start KvistDB PG-wire server
    let vdb = KvistDb::open(&vdb_dir).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let vport = listener.local_addr().unwrap().port();
    let (tx, mut rx) = watch::channel(false);
    let srv = kvist_wire::PgWireServer::new(vdb.store().clone());
    tokio::spawn(async move {
        let _ = srv.serve_listener(listener, &mut rx).await;
    });

    // Start real local PostgreSQL
    let probe = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let pg_port = probe.local_addr().unwrap().port();
    drop(probe);

    let pg_ok = Command::new("initdb")
        .args([
            "-D",
            pg_dir.to_str().unwrap(),
            "-U",
            "postgres",
            "--auth=trust",
            "--no-sync",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
        && Command::new("pg_ctl")
            .args([
                "-D",
                pg_dir.to_str().unwrap(),
                "-l",
                pg_dir.join("pg.log").to_str().unwrap(),
                "-o",
                &format!("-p {pg_port} -h 127.0.0.1 -k {}", pg_dir.to_str().unwrap()),
                "start",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

    tokio::time::sleep(Duration::from_millis(50)).await;
    let vc = connect(vport).await;
    let pgc = if pg_ok {
        Some(connect(pg_port).await)
    } else {
        None
    };

    let schema_sql = "
        CREATE TABLE orders (
            id INT PRIMARY KEY,
            region INT NOT NULL,
            customer TEXT NOT NULL,
            amount INT NOT NULL
        );
        CREATE INDEX idx_orders_region ON orders (region);
    ";
    vc.batch_execute(schema_sql).await.unwrap();
    if let Some(p) = &pgc {
        p.batch_execute(schema_sql).await.unwrap();
    }

    println!("=== HEAD-TO-HEAD BENCHMARK: KvistDB vs Local PostgreSQL (10,000 rows) ===");

    // 1. Bulk Load 10,000 rows
    let load_sql = "INSERT INTO orders SELECT i, i % 10, 'cust-' || i, (i * 17) % 1000 FROM generate_series(1, 10000) AS i;";
    let t = Instant::now();
    vc.batch_execute(load_sql).await.unwrap();
    let v_load = t.elapsed().as_secs_f64() * 1000.0;

    let p_load = if let Some(p) = &pgc {
        let t = Instant::now();
        p.batch_execute(load_sql).await.unwrap();
        Some(t.elapsed().as_secs_f64() * 1000.0)
    } else {
        None
    };
    println!(
        "1. Bulk Load 10k rows:        KvistDB = {:7.2} ms | Postgres = {}",
        v_load,
        p_load.map_or("N/A".into(), |v| format!("{v:7.2} ms"))
    );

    // 2. 2,000 OLTP PK Point Lookups over PG Wire v3 (Extended Query + Binary!)
    let v_stmt = vc
        .prepare("SELECT id, customer, amount FROM orders WHERE id = $1")
        .await
        .unwrap();
    let t = Instant::now();
    for i in 1..=2_000i32 {
        let row = vc.query_one(&v_stmt, &[&i]).await.unwrap();
        let _: i32 = row.get(0);
    }
    let v_oltp = t.elapsed().as_secs_f64() * 1000.0;

    let p_oltp = if let Some(p) = &pgc {
        let p_stmt = p
            .prepare("SELECT id, customer, amount FROM orders WHERE id = $1")
            .await
            .unwrap();
        let t = Instant::now();
        for i in 1..=2_000i32 {
            let row = p.query_one(&p_stmt, &[&i]).await.unwrap();
            let _: i32 = row.get(0);
        }
        Some(t.elapsed().as_secs_f64() * 1000.0)
    } else {
        None
    };
    println!(
        "2. 2k PK Lookups (PG Wire):   KvistDB = {:7.2} ms ({:.0} QPS) | Postgres = {}",
        v_oltp,
        2000.0 / (v_oltp / 1000.0),
        p_oltp.map_or("N/A".into(), |v| format!(
            "{v:7.2} ms ({:.0} QPS)",
            2000.0 / (v / 1000.0)
        ))
    );

    // 3. Analytical GROUP BY Aggregation (10k rows)
    let agg_sql = "SELECT region, COUNT(*), SUM(amount), AVG(amount) FROM orders GROUP BY region ORDER BY region";
    let t = Instant::now();
    let _ = vc.simple_query(agg_sql).await.unwrap();
    let v_agg = t.elapsed().as_secs_f64() * 1000.0;

    let p_agg = if let Some(p) = &pgc {
        let t = Instant::now();
        let _ = p.simple_query(agg_sql).await.unwrap();
        Some(t.elapsed().as_secs_f64() * 1000.0)
    } else {
        None
    };
    println!(
        "3. Analytical GROUP BY (10k): KvistDB = {:7.2} ms | Postgres = {}",
        v_agg,
        p_agg.map_or("N/A".into(), |v| format!("{v:7.2} ms"))
    );

    // 4. Database Branching: KvistDB CoW DAG vs Postgres CREATE DATABASE TEMPLATE
    let t = Instant::now();
    vdb.create_branch("feat-1", "main").unwrap();
    let v_branch = t.elapsed().as_secs_f64() * 1000.0;

    let p_branch = if let Some(p) = &pgc {
        // Close any template connections; create a separate clean template DB once
        p.batch_execute("CREATE DATABASE tpl_src;").await.unwrap();
        let t = Instant::now();
        p.batch_execute("CREATE DATABASE feat_1 TEMPLATE tpl_src;")
            .await
            .unwrap();
        Some(t.elapsed().as_secs_f64() * 1000.0)
    } else {
        None
    };
    println!(
        "4. Create Branch (durable):   KvistDB = {:7.3} ms | Postgres = {}",
        v_branch,
        p_branch.map_or("N/A".into(), |v| format!("{v:7.2} ms"))
    );

    // 5. Branch DIFF & 3-Way MERGE (unique to KvistDB!)
    vdb.execute_on("feat-1", "UPDATE orders SET amount = 9999 WHERE id <= 25;")
        .unwrap();
    let t = Instant::now();
    let (diffs, stats) = vdb.diff_branches("main", "feat-1").unwrap();
    let v_diff_us = t.elapsed().as_secs_f64() * 1_000_000.0;
    let t = Instant::now();
    let mrep = vdb
        .merge_branch("feat-1", "main", MergeStrategy::AbortOnConflict)
        .unwrap();
    let v_merge_ms = t.elapsed().as_secs_f64() * 1000.0;
    println!(
        "5. Branch DIFF (10k rows):    KvistDB = {:7.1} µs ({} diffs, {} subtrees skipped) | Postgres = N/A",
        v_diff_us,
        diffs.len(),
        stats.subtrees_skipped
    );
    println!(
        "6. 3-Way Branch MERGE:        KvistDB = {:7.2} ms ({} applied, {} conflicts) | Postgres = N/A",
        v_merge_ms,
        mrep.applied,
        mrep.conflicts.len()
    );

    // 7. SIMD ARM NEON HNSW 1,000-Vector ANN Search + Recall@5!
    vdb.execute(
        "CREATE TABLE vecs (id INT PRIMARY KEY, emb VECTOR(32));
         CREATE INDEX idx_vecs_hnsw ON vecs USING hnsw (emb);",
    )
    .unwrap();
    let mut sess = vdb.session();
    let t_vload = Instant::now();
    sess.execute_sql("BEGIN;").unwrap();
    let mut all_vecs: Vec<(i32, Vec<f32>)> = Vec::with_capacity(1000);
    let mut s: u64 = 42;
    let mut next_f = || {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (((s >> 33) as f32) / (u32::MAX as f32)) * 2.0 - 1.0
    };
    for id in 0..1000i32 {
        let v: Vec<f32> = (0..32).map(|_| next_f()).collect();
        let lit = v
            .iter()
            .map(|x| format!("{x:.4}"))
            .collect::<Vec<_>>()
            .join(",");
        sess.execute_sql(&format!("INSERT INTO vecs VALUES ({id}, '[{lit}]');"))
            .unwrap();
        all_vecs.push((id, v));
    }
    sess.execute_sql("COMMIT;").unwrap();
    let vload_ms = t_vload.elapsed().as_secs_f64() * 1000.0;

    let query_v: Vec<f32> = (0..32).map(|_| next_f()).collect();
    let qlit = query_v
        .iter()
        .map(|x| format!("{x:.4}"))
        .collect::<Vec<_>>()
        .join(",");
    let t_ann = Instant::now();
    let ann = sess
        .execute_sql(&format!(
            "SELECT id FROM vecs ORDER BY emb <-> '[{qlit}]' LIMIT 5;"
        ))
        .unwrap();
    let ann_ms = t_ann.elapsed().as_secs_f64() * 1000.0;
    let got_ids: Vec<i64> = ann[0]
        .rows
        .iter()
        .map(|r| r[0].as_i64().unwrap().unwrap())
        .collect();
    // Compute exact brute-force top-5 for recall check
    let mut exact: Vec<(i32, f64)> = all_vecs
        .iter()
        .map(|(id, v)| {
            let d: f64 = v
                .iter()
                .zip(query_v.iter())
                .map(|(a, b)| ((*a - *b) as f64).powi(2))
                .sum::<f64>()
                .sqrt();
            (*id, d)
        })
        .collect();
    exact.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
    let top5: Vec<i64> = exact.iter().take(5).map(|(id, _)| *id as i64).collect();
    let hits = got_ids.iter().filter(|id| top5.contains(id)).count();
    println!(
        "7. SIMD HNSW 1k x 32d ANN:    build = {:7.1} ms | top-5 query = {:5.2} ms | Recall@5 = {}/5 ({:.0}%)",
        vload_ms,
        ann_ms,
        hits,
        (hits as f64 / 5.0) * 100.0
    );

    if pg_ok {
        let _ = Command::new("pg_ctl")
            .args(["-D", pg_dir.to_str().unwrap(), "-m", "immediate", "stop"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = tx.send(true);
    let _ = std::fs::remove_dir_all(&base);
}

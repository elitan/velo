//! Real PostgreSQL Differential Oracle!
//!
//! Boots a real ephemeral local PostgreSQL server AND a live KvistDB PG-wire server side by side,
//! executes the exact same SQL DDL, DML, OLTP, analytical, JSONB, transaction, and randomized
//! queries against BOTH over `tokio-postgres`, and asserts **exact row-for-row equivalence**!

use std::net::TcpListener as StdTcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use kvist_db::KvistDb;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_postgres::types::{FromSql, Type};
use tokio_postgres::{NoTls, SimpleQueryMessage};

struct TempPostgres {
    dir: PathBuf,
    port: u16,
}

impl TempPostgres {
    fn start() -> Option<Self> {
        // Skip gracefully if `initdb` / `pg_ctl` aren't installed on CI machines without PG
        if Command::new("initdb").arg("--version").output().is_err() {
            return None;
        }
        // Use a short directory under /tmp so macOS 104-byte Unix socket path limit is never exceeded
        let dir = PathBuf::from(format!("/tmp/vpg-oracle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).ok()?;

        // Pick a free TCP port
        let probe = StdTcpListener::bind("127.0.0.1:0").ok()?;
        let port = probe.local_addr().ok()?.port();
        drop(probe);

        let init = Command::new("initdb")
            .args([
                "-D",
                dir.to_str()?,
                "-U",
                "postgres",
                "--auth=trust",
                "--no-sync",
            ])
            .output()
            .ok()?;
        if !init.status.success() {
            eprintln!("initdb failed: {}", String::from_utf8_lossy(&init.stderr));
            return None;
        }

        let log = dir.join("pg.log");
        let start = Command::new("pg_ctl")
            .args([
                "-D",
                dir.to_str()?,
                "-l",
                log.to_str()?,
                "-o",
                &format!("-p {port} -h 127.0.0.1 -k {} -F", dir.to_str()?),
                "start",
            ])
            .output()
            .ok()?;
        if !start.status.success() {
            eprintln!(
                "pg_ctl start failed: {}\nlog: {}",
                String::from_utf8_lossy(&start.stderr),
                std::fs::read_to_string(&log).unwrap_or_default()
            );
            let _ = std::fs::remove_dir_all(&dir);
            return None;
        }

        Some(Self { dir, port })
    }
}

impl Drop for TempPostgres {
    fn drop(&mut self) {
        let _ = Command::new("pg_ctl")
            .args([
                "-D",
                self.dir.to_str().unwrap_or(""),
                "-m",
                "immediate",
                "stop",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn connect(port: u16) -> tokio_postgres::Client {
    let (client, conn) = tokio_postgres::connect(
        &format!("host=127.0.0.1 port={port} user=postgres dbname=postgres"),
        NoTls,
    )
    .await
    .expect("connect to postgres/kvistdb");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
}

async fn run_text_rows(client: &tokio_postgres::Client, sql: &str) -> Vec<Vec<Option<String>>> {
    let msgs = client
        .simple_query(sql)
        .await
        .unwrap_or_else(|e| panic!("SQL failed:\n{sql}\nerror: {e}"));
    let mut rows = Vec::new();
    for m in msgs {
        if let SimpleQueryMessage::Row(r) = m {
            let mut vals = Vec::with_capacity(r.len());
            for i in 0..r.len() {
                vals.push(r.get(i).map(ToString::to_string));
            }
            rows.push(vals);
        }
    }
    rows
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn differential_oracle_against_real_postgresql() {
    let Some(pg) = TempPostgres::start() else {
        eprintln!("skipping Postgres differential oracle (initdb/pg_ctl unavailable)");
        return;
    };

    // Start live KvistDB PG-wire server
    let vdb = KvistDb::open_in_memory().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let vport = listener.local_addr().unwrap().port();
    let (tx, mut rx) = watch::channel(false);
    let srv = kvist_wire::PgWireServer::new(vdb.store().clone());
    let srv_handle = tokio::spawn(async move {
        let _ = srv.serve_listener(listener, &mut rx).await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    let pg_client = connect(pg.port).await;
    let vdb_client = connect(vport).await;

    // 1. Setup schema & seed data identically on BOTH engines
    let setup_sql = "
        CREATE TABLE teams (
            id INT PRIMARY KEY,
            name TEXT NOT NULL UNIQUE,
            budget INT NOT NULL CHECK (budget >= 0),
            meta JSONB NOT NULL
        );
        CREATE TABLE engineers (
            id INT PRIMARY KEY,
            team_id INT REFERENCES teams(id) ON DELETE CASCADE,
            name TEXT NOT NULL,
            level INT NOT NULL,
            salary INT NOT NULL,
            bonus INT
        );
        CREATE INDEX idx_eng_salary ON engineers (salary);
        CREATE VIEW senior_eng AS SELECT id, name, salary FROM engineers WHERE level >= 5;

        INSERT INTO teams VALUES
            (1, 'Storage', 500, '{\"region\":\"eu\",\"core\":true}'),
            (2, 'Query', 400, '{\"region\":\"us\",\"core\":true}'),
            (3, 'Cloud', 300, '{\"region\":\"eu\",\"core\":false}');

        INSERT INTO engineers VALUES
            (1, 1, 'Alice', 6, 180, 20),
            (2, 1, 'Bob', 4, 130, NULL),
            (3, 1, 'Cara', 5, 160, 15),
            (4, 2, 'Dan', 7, 210, 30),
            (5, 2, 'Eve', 5, 160, NULL),
            (6, 3, 'Frank', 3, 110, 5);

        INSERT INTO engineers VALUES (6, 3, 'Frank V2', 4, 115, 10)
        ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name, level = EXCLUDED.level, salary = EXCLUDED.salary, bonus = EXCLUDED.bonus;

        BEGIN;
        INSERT INTO engineers VALUES (99, 1, 'Temp', 1, 50, NULL);
        SAVEPOINT sp1;
        INSERT INTO engineers VALUES (100, 1, 'RolledBack', 1, 50, NULL);
        ROLLBACK TO SAVEPOINT sp1;
        DELETE FROM engineers WHERE id = 99;
        COMMIT;
    ";

    pg_client.batch_execute(setup_sql).await.expect("pg setup");
    vdb_client
        .batch_execute(setup_sql)
        .await
        .expect("kvistdb setup");

    // 2. Differential query corpus (exact row-for-row comparison!)
    let queries = [
        // Point lookup & index range scans
        "SELECT id, name, salary FROM engineers WHERE id = 4",
        "SELECT id, name FROM engineers WHERE salary BETWEEN 130 AND 180 ORDER BY id",
        "SELECT id, name FROM engineers WHERE salary > 150 AND level >= 5 ORDER BY salary DESC, id ASC",
        // Three-valued NULL logic, COALESCE, NULLIF, CASE, ILIKE, CAST
        "SELECT id, name, COALESCE(bonus, 0) AS b, CASE WHEN level >= 6 THEN 'staff' WHEN level >= 5 THEN 'senior' ELSE 'mid' END AS band FROM engineers ORDER BY id",
        "SELECT id, name FROM engineers WHERE bonus IS NULL ORDER BY id",
        "SELECT id, name FROM engineers WHERE name ILIKE '%a%' ORDER BY id",
        "SELECT id, lower(name), upper(name), length(name) FROM engineers ORDER BY id",
        // Joins (INNER + LEFT) + Vectorized Hash Aggregation + HAVING
        "SELECT t.name, COUNT(*) AS cnt, SUM(e.salary) AS total_sal, MIN(e.salary) AS min_s, MAX(e.salary) AS max_s FROM teams t JOIN engineers e ON t.id = e.team_id GROUP BY t.name HAVING SUM(e.salary) >= 200 ORDER BY total_sal DESC, t.name ASC",
        "SELECT t.name, COUNT(e.bonus) AS bonus_cnt FROM teams t LEFT JOIN engineers e ON t.id = e.team_id GROUP BY t.name ORDER BY t.name",
        // CTEs + Window functions (ROW_NUMBER, DENSE_RANK, LAG)
        "WITH ranked AS (SELECT name, team_id, salary, ROW_NUMBER() OVER (PARTITION BY team_id ORDER BY salary DESC, id ASC) AS rn, DENSE_RANK() OVER (PARTITION BY team_id ORDER BY salary DESC) AS dr FROM engineers) SELECT name, rn, dr FROM ranked ORDER BY team_id, rn",
        // Subqueries (IN, NOT IN, EXISTS) + UNION + DISTINCT + Views
        "SELECT name FROM teams WHERE id IN (SELECT team_id FROM engineers WHERE salary >= 180) ORDER BY name",
        "SELECT name FROM teams t WHERE EXISTS (SELECT 1 FROM engineers e WHERE e.salary = 210) ORDER BY name",
        "SELECT name FROM senior_eng ORDER BY salary DESC, name ASC",
        "SELECT level FROM engineers WHERE team_id = 1 UNION SELECT level FROM engineers WHERE team_id = 2 ORDER BY level",
        "SELECT DISTINCT level FROM engineers ORDER BY level DESC LIMIT 3 OFFSET 1",
        // JSONB operators ->, ->>, @>
        "SELECT id, name, meta->>'region' FROM teams WHERE meta @> '{\"core\":true}' ORDER BY id",
        "SELECT id, meta->>'region' FROM teams WHERE meta->>'region' = 'eu' ORDER BY id",
        // generate_series + arithmetic
        "SELECT i, i * i AS sq FROM generate_series(1, 10) AS i WHERE i % 2 = 0 ORDER BY i",
        // Exact NUMERIC arithmetic & rounding
        "SELECT (0.1 + 0.2)::text, ROUND(10.00 / 4, 2)::text, TRUNC(99.987, 1)::text, ABS(-123.45)::text",
        // Multi-part & ISO 8601 INTERVAL + calendar month clamping
        "SELECT ('2024-01-31 12:00:00+00'::timestamptz + INTERVAL '1 month')::date::text, EXTRACT(epoch FROM INTERVAL 'P1DT2H30M')::bigint::text",
        // RECURSIVE CTE
        "WITH RECURSIVE nums(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM nums WHERE n < 6) SELECT n FROM nums ORDER BY n",
        // INTERSECT & EXCEPT
        "SELECT level FROM engineers WHERE team_id = 1 INTERSECT SELECT level FROM engineers WHERE team_id = 2 ORDER BY level",
        "SELECT level FROM engineers WHERE team_id = 1 EXCEPT SELECT level FROM engineers WHERE team_id = 2 ORDER BY level",
        // LATERAL + jsonb_agg + ORDER BY inside aggregate + FILTER (WHERE ...)
        "SELECT t.name, COALESCE(sub.names->>0, ''), COALESCE(sub.names->>1, ''), COALESCE(jsonb_array_length(sub.names), 0) FROM teams t LEFT JOIN LATERAL (SELECT jsonb_agg(e.name ORDER BY e.salary DESC, e.id ASC) AS names FROM engineers e WHERE e.team_id = t.id) sub ON true ORDER BY t.id",
        "SELECT COUNT(*) FILTER (WHERE level >= 5) AS sr, COUNT(*) FILTER (WHERE level < 5) AS jr FROM engineers",
        // = ANY(ARRAY[...]) + UNNEST
        "SELECT id, name FROM engineers WHERE id = ANY(ARRAY[1, 3, 5]) ORDER BY id",
        "SELECT u.a, u.b FROM unnest(ARRAY[10, 20], ARRAY['x', 'y']) AS u(a, b) ORDER BY u.a",
    ];

    for (idx, q) in queries.iter().enumerate() {
        let pg_rows = run_text_rows(&pg_client, q).await;
        let vdb_rows = run_text_rows(&vdb_client, q).await;
        assert_eq!(
            vdb_rows, pg_rows,
            "DIFFERENTIAL ORACLE MISMATCH on query #{idx}:\n{q}\nKvistDB: {vdb_rows:?}\nPostgres: {pg_rows:?}"
        );
    }

    // 3. Randomized 60-query filter/order/limit fuzz loop against BOTH engines!
    let mut seed: u64 = 0x1234_5678_9abc_def0;
    let mut next_u64 = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for step in 0..60 {
        let lo = 100 + (next_u64() % 80) as i64;
        let hi = lo + 20 + (next_u64() % 100) as i64;
        let min_lvl = 1 + (next_u64() % 6) as i64;
        let lim = 1 + (next_u64() % 5) as i64;
        let dir = if next_u64().is_multiple_of(2) {
            "ASC"
        } else {
            "DESC"
        };
        let q = format!(
            "SELECT e.id, e.name, t.name, e.salary + COALESCE(e.bonus, 0) AS comp
             FROM engineers e JOIN teams t ON e.team_id = t.id
             WHERE e.salary BETWEEN {lo} AND {hi} AND e.level >= {min_lvl}
             ORDER BY comp {dir}, e.id ASC LIMIT {lim}"
        );
        let pg_rows = run_text_rows(&pg_client, &q).await;
        let vdb_rows = run_text_rows(&vdb_client, &q).await;
        assert_eq!(
            vdb_rows, pg_rows,
            "FUZZ ORACLE MISMATCH at step {step}:\n{q}\nKvistDB: {vdb_rows:?}\nPostgres: {pg_rows:?}"
        );
    }

    // 4. Verify ON DELETE CASCADE matches Postgres identically!
    let cascade_sql = "DELETE FROM teams WHERE id = 3;";
    pg_client.batch_execute(cascade_sql).await.unwrap();
    vdb_client.batch_execute(cascade_sql).await.unwrap();
    let check_q = "SELECT id, name FROM engineers ORDER BY id";
    assert_eq!(
        run_text_rows(&vdb_client, check_q).await,
        run_text_rows(&pg_client, check_q).await
    );

    compare_text_search(&pg_client, &vdb_client).await;

    println!(
        "POSTGRES DIFFERENTIAL ORACLE PASSED: {} curated queries + 60 randomized fuzz queries + ON DELETE CASCADE matched PostgreSQL 100% row-for-row!",
        queries.len()
    );

    let _ = tx.send(true);
    let _ = srv_handle.await;
}

/// Any value, as sent in the binary format.
#[derive(Debug, PartialEq)]
struct RawValue(Vec<u8>);

impl<'a> FromSql<'a> for RawValue {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(raw.to_vec()))
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

/// Tells values apart, but not `1e-20` from `0.00000000000000000001`.
fn numbers_or_text(rows: Vec<Vec<Option<String>>>) -> Vec<Vec<Option<Result<f64, String>>>> {
    let value = |text: String| text.parse().map_err(|_| text);
    let row = |row: Vec<Option<String>>| row.into_iter().map(|v| v.map(value)).collect();
    rows.into_iter().map(row).collect()
}

/// Runs the same text searches on both servers.
async fn compare_text_search(pg: &tokio_postgres::Client, kvist: &tokio_postgres::Client) {
    let setup = "
        CREATE TABLE posts (id INT PRIMARY KEY, body TEXT, tsv TSVECTOR);
        INSERT INTO posts (id, body) VALUES
            (1, 'The quick brown foxes jumped over the lazy dog'),
            (2, 'A dog-friendly cafe, see https://cafe.example.com/menu for the menu'),
            (3, 'Foxes and dogs are running, running and running!'),
            (4, 'PostgreSQL 18.1 has text search; it''s fast'),
            (5, NULL);
        UPDATE posts SET tsv = setweight(to_tsvector('english', body), 'B') WHERE id < 5;
        CREATE INDEX posts_tsv ON posts USING gin (tsv);
        CREATE INDEX posts_body ON posts USING gin (to_tsvector('english', body));
    ";
    pg.batch_execute(setup).await.expect("pg setup");
    kvist.batch_execute(setup).await.expect("kvist setup");

    let mut queries = vec![
        "SELECT id, tsv, length(tsv), strip(tsv) FROM posts ORDER BY id".to_string(),
        "SELECT id, to_tsvector('simple', body) FROM posts ORDER BY id".to_string(),
        "SELECT p.id, ts_rank(p.tsv, q) FROM posts p, plainto_tsquery('english', 'fox dog') q
         WHERE p.tsv @@ q ORDER BY 2 DESC, 1"
            .to_string(),
    ];
    let searches = [
        "to_tsquery('english', 'foxes & !cafe')",
        "to_tsquery('english', 'fox:* | (menu & cafe.example.com)')",
        "to_tsquery('english', 'fast:B & search:AB')",
        "to_tsquery('english', 'run <-> run')",
        "to_tsquery('english', 'fox <2> run')",
        "to_tsquery('english', '!dog')",
        "to_tsquery('english', 'the')",
        "plainto_tsquery('english', 'The lazy dogs')",
        "phraseto_tsquery('english', 'foxes and dogs')",
        "websearch_to_tsquery('english', '\"text search\" or cafe -menu')",
        "websearch_to_tsquery('english', 'dog -\"lazy dog\" (')",
        "'fox & dog'::tsquery",
    ];
    for search in searches {
        queries.push(format!("SELECT {search}, numnode({search})"));
        for document in ["tsv", "to_tsvector('english', body)"] {
            queries.push(format!(
                "SELECT id, ts_rank({document}, {search}), ts_rank({document}, {search}, 37),
                        ts_rank_cd({document}, {search}), ts_rank_cd({document}, {search}, 26)
                 FROM posts WHERE {document} @@ {search} ORDER BY id"
            ));
        }
    }
    for sql in &queries {
        let ours = numbers_or_text(run_text_rows(kvist, sql).await);
        let theirs = numbers_or_text(run_text_rows(pg, sql).await);
        assert_eq!(ours, theirs, "text search differs:\n{sql}");
    }

    let sql = "SELECT tsv, to_tsquery('english', 'a | (fox:*A <-> !dogs) & cat:BC'), tsv @@ 'fox'
        FROM posts WHERE id = 1";
    let ours = kvist.query_one(sql, &[]).await.expect("kvist binary");
    let theirs = pg.query_one(sql, &[]).await.expect("pg binary");
    for i in 0..3 {
        assert_eq!(ours.columns()[i].type_(), theirs.columns()[i].type_());
        assert_eq!(ours.get::<_, RawValue>(i), theirs.get::<_, RawValue>(i));
    }
}

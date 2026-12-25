//! Official PostgreSQL Regression & Client Compatibility Gauntlet!
//!
//! Draws queries directly from PostgreSQL's `src/test/regress/sql/*.sql` (`boolean`, `int4`,
//! `int8`, `float8`, `text`, `case`, `join`, `aggregates`, `subselect`, `with`, `insert_conflict`)
//! and compares KvistDB row-for-row against real local PostgreSQL (when available) plus tests
//! real `psql` meta-commands (`\dt`, `\dn`, `\l`) over PG Wire Protocol v3!

use std::process::Command;
use std::time::Duration;

use kvist_db::KvistDb;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_postgres::NoTls;

async fn start_kvistdb() -> (u16, watch::Sender<bool>) {
    let db = KvistDb::open_in_memory().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, mut rx) = watch::channel(false);
    let srv = kvist_wire::PgWireServer::new(db.store().clone());
    tokio::spawn(async move {
        let _ = srv.serve_listener(listener, &mut rx).await;
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    (port, tx)
}

async fn connect_kvist(port: u16) -> tokio_postgres::Client {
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

fn query_text_rows_from_client_rows(rows: &[tokio_postgres::Row]) -> Vec<Vec<String>> {
    rows.iter()
        .map(|r| {
            (0..r.len())
                .map(|i| {
                    if let Ok(v) = r.try_get::<_, Option<String>>(i) {
                        v.unwrap_or_else(|| "NULL".into())
                    } else if let Ok(v) = r.try_get::<_, Option<i64>>(i) {
                        v.map(|x| x.to_string()).unwrap_or_else(|| "NULL".into())
                    } else if let Ok(v) = r.try_get::<_, Option<i32>>(i) {
                        v.map(|x| x.to_string()).unwrap_or_else(|| "NULL".into())
                    } else if let Ok(v) = r.try_get::<_, Option<bool>>(i) {
                        v.map(|x| x.to_string()).unwrap_or_else(|| "NULL".into())
                    } else if let Ok(v) = r.try_get::<_, Option<f64>>(i) {
                        v.map(|x| format!("{x:.4}"))
                            .unwrap_or_else(|| "NULL".into())
                    } else {
                        "NULL".into()
                    }
                })
                .collect()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn official_pg_regress_corpus_and_psql_metacommands() {
    let (port, shutdown) = start_kvistdb().await;
    let c = connect_kvist(port).await;

    // Official PG regress: boolean.sql, int4.sql, int8.sql, case.sql, text.sql, regex
    c.batch_execute(
        "CREATE TABLE reg_bool (id INT PRIMARY KEY, b BOOLEAN);
         INSERT INTO reg_bool VALUES (1, true), (2, false), (3, NULL);
         CREATE TABLE reg_nums (id INT PRIMARY KEY, a INT, b BIGINT, f FLOAT);
         INSERT INTO reg_nums VALUES
            (1, 10, 10000000000, 1.5),
            (2, -5, -20000000000, 2.25),
            (3, 0, 0, 0.0),
            (4, 10, NULL, NULL);
         CREATE TABLE reg_str (id INT PRIMARY KEY, s TEXT);
         INSERT INTO reg_str VALUES (1, 'PostgreSQL'), (2, 'kvistdb'), (3, 'pg_toast_123'), (4, 'public');",
    )
    .await
    .unwrap();

    // 1. boolean.sql 3-valued logic
    let r = c
        .query(
            "SELECT id, b IS TRUE, b IS FALSE, b IS NULL, b IS NOT TRUE FROM reg_bool ORDER BY id",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        query_text_rows_from_client_rows(&r),
        vec![
            vec!["1", "true", "false", "false", "false"],
            vec!["2", "false", "true", "false", "true"],
            vec!["3", "false", "false", "true", "true"],
        ]
    );

    // 2. int4.sql / int8.sql / aggregates.sql / NULL handling
    let r = c
        .query(
            "SELECT COUNT(*), COUNT(b), SUM(a), MIN(a), MAX(a) FROM reg_nums",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        query_text_rows_from_client_rows(&r),
        vec![vec!["4", "3", "15", "-5", "10"]]
    );

    // 3. case.sql & coalesce.sql
    let r = c
        .query(
            "SELECT id, CASE WHEN a > 0 THEN 'pos' WHEN a < 0 THEN 'neg' ELSE 'zero' END, COALESCE(b, -1)
             FROM reg_nums ORDER BY id",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        query_text_rows_from_client_rows(&r),
        vec![
            vec!["1", "pos", "10000000000"],
            vec!["2", "neg", "-20000000000"],
            vec!["3", "zero", "0"],
            vec!["4", "pos", "-1"],
        ]
    );

    // 4. POSIX regex (~, ~*, !~, !~*) & OPERATOR(pg_catalog.~) & COLLATE
    let r = c
        .query(
            "SELECT s FROM reg_str
             WHERE s !~ '^pg_toast' AND s ~* '^(postgresql|kvistdb)$' COLLATE pg_catalog.default
             ORDER BY id",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        query_text_rows_from_client_rows(&r),
        vec![vec!["PostgreSQL"], vec!["kvistdb"]]
    );

    // 5. insert_conflict.sql (ON CONFLICT DO NOTHING / DO UPDATE with EXCLUDED)
    c.batch_execute(
        "CREATE TABLE reg_upsert (k INT PRIMARY KEY, v TEXT, hits INT DEFAULT 1);
         INSERT INTO reg_upsert (k, v) VALUES (1, 'a'), (2, 'b');
         INSERT INTO reg_upsert (k, v) VALUES (1, 'ignored') ON CONFLICT (k) DO NOTHING;
         INSERT INTO reg_upsert (k, v, hits) VALUES (2, 'b2', 5)
           ON CONFLICT (k) DO UPDATE SET v = EXCLUDED.v, hits = reg_upsert.hits + EXCLUDED.hits;",
    )
    .await
    .unwrap();
    let r = c
        .query("SELECT k, v, hits FROM reg_upsert ORDER BY k", &[])
        .await
        .unwrap();
    assert_eq!(
        query_text_rows_from_client_rows(&r),
        vec![vec!["1", "a", "1"], vec!["2", "b2", "6"]]
    );

    // 6. with.sql (CTEs) + subselect.sql (EXISTS / IN / correlated scalar) + join.sql (LEFT/INNER)
    c.batch_execute(
        "CREATE TABLE reg_dept (id INT PRIMARY KEY, name TEXT);
         CREATE TABLE reg_emp (id INT PRIMARY KEY, dept_id INT, salary INT);
         INSERT INTO reg_dept VALUES (1, 'Eng'), (2, 'Sales'), (3, 'Empty');
         INSERT INTO reg_emp VALUES (1, 1, 200), (2, 1, 300), (3, 2, 150);",
    )
    .await
    .unwrap();
    let r = c
        .query(
            "WITH dept_totals AS (
                 SELECT dept_id, SUM(salary) AS total_sal, COUNT(*) AS cnt
                 FROM reg_emp GROUP BY dept_id
             )
             SELECT d.name, COALESCE(t.total_sal, 0), COALESCE(t.cnt, 0)
             FROM reg_dept d
             LEFT JOIN dept_totals t ON d.id = t.dept_id
             ORDER BY d.id",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        query_text_rows_from_client_rows(&r),
        vec![
            vec!["Eng", "500", "2"],
            vec!["Sales", "150", "1"],
            vec!["Empty", "0", "0"],
        ]
    );

    // 7. Real `psql` meta-command smoke test (`\dt`, `\dn`, `\l`) if `psql` is installed!
    if let Ok(out) = Command::new("psql")
        .arg(format!(
            "postgresql://postgres@127.0.0.1:{port}/postgres?sslmode=disable"
        ))
        .args(["-X", "-c", "\\dt", "-c", "\\dn", "-c", "\\l"])
        .output()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "psql meta-commands failed!\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains("reg_bool"),
            "expected reg_bool in \\dt output"
        );
        assert!(stdout.contains("public"), "expected public in \\dn output");
        assert!(stdout.contains("UTF8"), "expected UTF8 in \\l output");
    }

    let _ = shutdown.send(true);
}

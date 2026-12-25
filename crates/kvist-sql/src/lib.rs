//! KvistDB native SQL parser, self-hosted versioned CoW catalog, cost-based planner,
//! OLTP fast-path + DuckDB-style 1,024-row vectorized HTAP executor, Git-for-Data SQL,
//! and multi-modal JSONB + BM25 FTS + HNSW Vector engines.

pub mod ast;
pub mod catalog;
pub mod compiled;
pub mod error;
pub mod eval;
pub mod executor;
pub mod lexer;
pub mod merge;
pub mod multimodal;
pub mod parser;
pub mod pg_catalog;
pub mod planner;
pub mod types;
pub mod vectorized;

pub use catalog::{ColumnInfo, TableSchema, list_tables, load_table};
pub use error::{SqlError, SqlResult};
pub use executor::{QueryResult, Session};
pub use merge::{
    SqlDiffRow, SqlMergeConflict, SqlMergeReport, compute_sql_diff, preview_sql_merge,
    sql_three_way_merge,
};
pub use parser::{parse_one, parse_sql};
pub use types::{DataType, Value};

#[cfg(test)]
mod tests {
    use kvist_store::{Clock, KvistStore, SimClock, SimIo, StoreConfig};
    use std::sync::Arc;

    use super::*;

    fn test_session() -> (Session, Arc<SimClock>) {
        let data = Arc::new(SimIo::new());
        let wal = Arc::new(SimIo::new());
        let clock = Arc::new(SimClock::new(1_700_000_000_000));
        let store =
            KvistStore::open_with_io(data, wal, clock.clone(), StoreConfig::default()).unwrap();
        (Session::new(store, "main"), clock)
    }

    #[test]
    fn full_oltp_acid_upsert_returning_constraints() {
        let (mut sess, _) = test_session();

        sess.execute_sql(
            "CREATE TABLE users (
                id SERIAL PRIMARY KEY,
                email TEXT NOT NULL UNIQUE,
                name TEXT NOT NULL,
                score INT DEFAULT 10 CHECK (score >= 0)
            );
            CREATE INDEX idx_users_name ON users (name);",
        )
        .unwrap();

        // Insert + RETURNING
        let r = sess
            .execute_sql(
                "INSERT INTO users (email, name, score) VALUES
                    ('a@kvist.dev', 'Alice', 50),
                    ('b@kvist.dev', 'Bob', 80)
                 RETURNING id, name, score;",
            )
            .unwrap();
        assert_eq!(r[0].rows.len(), 2);
        assert_eq!(r[0].rows[0][0], Value::Int64(1));

        // ON CONFLICT DO UPDATE (UPSERT)
        let up = sess
            .execute_sql(
                "INSERT INTO users (email, name, score) VALUES ('a@kvist.dev', 'Alice V2', 99)
                 ON CONFLICT (email) DO UPDATE SET name = EXCLUDED.name, score = EXCLUDED.score
                 RETURNING id, name, score;",
            )
            .unwrap();
        assert_eq!(up[0].rows[0][1], Value::Text("Alice V2".into()));
        assert_eq!(up[0].rows[0][2], Value::Int64(99));

        // CHECK constraint rejection
        let err = sess
            .execute_sql("INSERT INTO users (email, name, score) VALUES ('c@v', 'Neg', -5);")
            .unwrap_err();
        assert_eq!(err.sqlstate(), "23514");

        // ACID transaction + SAVEPOINT + ROLLBACK TO SAVEPOINT
        sess.execute_sql("BEGIN;").unwrap();
        sess.execute_sql("INSERT INTO users (email, name) VALUES ('tx1@v', 'Tx1');")
            .unwrap();
        sess.execute_sql("SAVEPOINT sp1;").unwrap();
        sess.execute_sql("INSERT INTO users (email, name) VALUES ('tx2@v', 'Tx2');")
            .unwrap();
        sess.execute_sql("ROLLBACK TO SAVEPOINT sp1;").unwrap();
        sess.execute_sql("COMMIT;").unwrap();

        let cnt = sess.execute_sql("SELECT COUNT(*) FROM users;").unwrap();
        assert_eq!(cnt[0].rows[0][0], Value::Int64(3)); // Alice, Bob, Tx1 (Tx2 rolled back!)

        // EXPLAIN shows PkLookup fast path
        let exp = sess
            .execute_sql("EXPLAIN SELECT * FROM users WHERE id = 1;")
            .unwrap();
        assert!(
            exp[0]
                .rows
                .iter()
                .any(|r| r[0].to_pg_text().contains("PkLookup"))
        );
    }

    #[test]
    fn vectorized_joins_aggregates_ctes_windows() {
        let (mut sess, _) = test_session();
        sess.execute_sql(
            "CREATE TABLE dept (id INT PRIMARY KEY, name TEXT);
             CREATE TABLE emp (id INT PRIMARY KEY, dept_id INT REFERENCES dept(id), name TEXT, salary INT);
             INSERT INTO dept VALUES (1, 'Eng'), (2, 'Sales');
             INSERT INTO emp VALUES
                (1, 1, 'Alice', 150),
                (2, 1, 'Bob', 130),
                (3, 1, 'Cara', 150),
                (4, 2, 'Dan', 110);",
        )
        .unwrap();

        // Hash Join + Vectorized Hash Aggregate + HAVING + ORDER BY
        let res = sess
            .execute_sql(
                "SELECT d.name, COUNT(*) AS headcount, SUM(e.salary) AS total_sal
                 FROM dept d
                 JOIN emp e ON d.id = e.dept_id
                 GROUP BY d.name
                 HAVING SUM(e.salary) > 100
                 ORDER BY total_sal DESC;",
            )
            .unwrap();
        assert_eq!(res[0].rows.len(), 2);
        assert_eq!(res[0].rows[0][0], Value::Text("Eng".into()));
        assert_eq!(res[0].rows[0][1], Value::Int64(3));
        assert_eq!(res[0].rows[0][2], Value::Int64(430));

        // CTE + Window Function (ROW_NUMBER / DENSE_RANK)
        let win = sess
            .execute_sql(
                "WITH ranked AS (
                    SELECT name, dept_id, salary,
                           DENSE_RANK() OVER (PARTITION BY dept_id ORDER BY salary DESC) AS rnk
                    FROM emp
                 )
                 SELECT name, rnk FROM ranked WHERE rnk = 1 ORDER BY name;",
            )
            .unwrap();
        let names: Vec<String> = win[0].rows.iter().map(|r| r[0].to_pg_text()).collect();
        assert_eq!(names, vec!["Alice", "Cara", "Dan"]);
    }

    #[test]
    fn native_git_for_data_branch_diff_merge_and_pitr() {
        let (mut sess, clock) = test_session();
        sess.execute_sql(
            "CREATE TABLE items (id INT PRIMARY KEY, title TEXT);
             INSERT INTO items VALUES (1, 'v1'), (2, 'stay');",
        )
        .unwrap();
        let t1 = clock.now_ms();
        clock.advance(10_000);

        sess.execute_sql("CREATE BRANCH feat FROM main;").unwrap();
        sess.execute_sql("USE BRANCH feat;").unwrap();
        sess.execute_sql("UPDATE items SET title = 'feat-v2' WHERE id = 1;")
            .unwrap();
        sess.execute_sql("INSERT INTO items VALUES (3, 'feat-only');")
            .unwrap();

        // Cross-branch query: `items@main` vs `items@feat` in one SQL statement!
        let cross = sess
            .execute_sql(
                "SELECT m.title AS main_title, f.title AS feat_title
                 FROM items@main m JOIN items@feat f ON m.id = f.id
                 WHERE m.id = 1;",
            )
            .unwrap();
        assert_eq!(cross[0].rows[0][0], Value::Text("v1".into()));
        assert_eq!(cross[0].rows[0][1], Value::Text("feat-v2".into()));

        // DIFF BRANCH
        let diff = sess
            .execute_sql("DIFF BRANCH main WITH feat TABLE items;")
            .unwrap();
        assert_eq!(diff[0].rows.len(), 2);

        // MERGE BRANCH feat INTO main
        sess.execute_sql("MERGE BRANCH feat INTO main;").unwrap();
        sess.execute_sql("USE BRANCH main;").unwrap();
        let after = sess.execute_sql("SELECT COUNT(*) FROM items;").unwrap();
        assert_eq!(after[0].rows[0][0], Value::Int64(3));

        // Zero-replay AS OF time-travel back to t1!
        let pitr = sess
            .execute_sql(&format!("SELECT COUNT(*) FROM items AS OF '{t1}';"))
            .unwrap();
        assert_eq!(pitr[0].rows[0][0], Value::Int64(2));
    }

    #[test]
    fn multimodal_branchable_jsonb_bm25_and_hnsw_vectors() {
        let (mut sess, _) = test_session();
        sess.execute_sql(
            "CREATE TABLE docs (
                id INT PRIMARY KEY,
                body TEXT,
                meta JSONB,
                emb VECTOR(3)
            );
            CREATE INDEX idx_docs_fts ON docs USING bm25 (body);
            CREATE INDEX idx_docs_vec ON docs USING hnsw (emb);
            INSERT INTO docs VALUES
                (1, 'Rust database branching with copy on write pages', '{\"lang\":\"rust\",\"fast\":true}', '[1.0, 0.0, 0.0]'),
                (2, 'Python web framework for quick prototypes', '{\"lang\":\"python\",\"fast\":false}', '[0.0, 1.0, 0.0]'),
                (3, 'Rust storage engine with instant vector branching', '{\"lang\":\"rust\",\"fast\":true}', '[0.95, 0.05, 0.0]');",
        )
        .unwrap();

        // JSONB operators ->, ->>, @>
        let jb = sess
            .execute_sql(
                "SELECT id, meta->>'lang' FROM docs WHERE meta @> '{\"fast\":true}' ORDER BY id;",
            )
            .unwrap();
        assert_eq!(jb[0].rows.len(), 2);
        assert_eq!(jb[0].rows[0][1], Value::Text("rust".into()));

        // BM25 Full-Text Search using CoW inverted index!
        let fts = sess
            .execute_sql(
                "SELECT id, bm25_score(body, 'rust branching') AS score
                 FROM docs
                 ORDER BY bm25_score(body, 'rust branching') DESC
                 LIMIT 2;",
            )
            .unwrap();
        assert_eq!(fts[0].rows.len(), 2);
        assert!(fts[0].rows[0][0] == Value::Int64(1) || fts[0].rows[0][0] == Value::Int64(3));

        // HNSW Vector ANN Search + Instant Branching of HNSW index!
        sess.execute_sql("CREATE BRANCH exp FROM main;").unwrap();
        sess.execute_sql("USE BRANCH exp;").unwrap();
        sess.execute_sql("INSERT INTO docs VALUES (4, 'exact target', '{}', '[0.99, 0.01, 0.0]');")
            .unwrap();

        // On `exp`, nearest neighbor to [1,0,0] includes doc 4; on `main`, doc 4 doesn't exist!
        let nn_exp = sess
            .execute_sql("SELECT id FROM docs ORDER BY emb <-> '[0.99, 0.01, 0.0]' LIMIT 1;")
            .unwrap();
        assert_eq!(nn_exp[0].rows[0][0], Value::Int64(4));

        let nn_main = sess
            .execute_sql("SELECT id FROM docs@main ORDER BY emb <-> '[0.99, 0.01, 0.0]' LIMIT 1;")
            .unwrap();
        assert_eq!(nn_main[0].rows[0][0], Value::Int64(1));
    }

    #[test]
    fn range_scans_gin_index_cascade_views_ssi_and_speculative() {
        let (mut s1, _) = test_session();
        let store = s1.store().clone();
        let mut s2 = Session::new(store, "main");

        s1.execute_sql(
            "CREATE TYPE org_tier AS ENUM ('free', 'pro', 'enterprise');
             CREATE TABLE orgs (id INT PRIMARY KEY, name TEXT, tier org_tier, meta JSONB);
             CREATE TABLE members (
                 id INT PRIMARY KEY,
                 org_id INT REFERENCES orgs(id) ON DELETE CASCADE,
                 age INT
             );
             CREATE INDEX idx_members_age ON members (age);
             CREATE INDEX idx_orgs_meta ON orgs USING gin (meta);
             CREATE VIEW pro_orgs AS SELECT id, name FROM orgs WHERE tier = 'pro';
             INSERT INTO orgs VALUES
                (1, 'Acme', 'pro', '{\"country\":\"se\",\"active\":true}'),
                (2, 'Beta', 'enterprise', '{\"country\":\"us\",\"active\":true}');
             INSERT INTO members VALUES (1, 1, 22), (2, 1, 35), (3, 2, 48), (4, 2, 60);",
        )
        .unwrap();

        let exp_range = s1
            .execute_sql("EXPLAIN SELECT * FROM members WHERE age BETWEEN 25 AND 50;")
            .unwrap();
        assert!(
            exp_range[0]
                .rows
                .iter()
                .any(|r| r[0].to_pg_text().contains("IndexRangeScan"))
        );
        let ranged = s1
            .execute_sql("SELECT id FROM members WHERE age BETWEEN 25 AND 50 ORDER BY id;")
            .unwrap();
        assert_eq!(
            ranged[0].rows,
            vec![vec![Value::Int64(2)], vec![Value::Int64(3)]]
        );

        let exp_gin = s1
            .execute_sql("EXPLAIN SELECT id FROM orgs WHERE meta @> '{\"country\":\"se\"}';")
            .unwrap();
        assert!(
            exp_gin[0]
                .rows
                .iter()
                .any(|r| r[0].to_pg_text().contains("GinJsonbScan"))
        );
        let gin_hit = s1
            .execute_sql("SELECT name FROM orgs WHERE meta @> '{\"country\":\"se\"}';")
            .unwrap();
        assert_eq!(gin_hit[0].rows, vec![vec![Value::Text("Acme".into())]]);

        let vres = s1.execute_sql("SELECT name FROM pro_orgs;").unwrap();
        assert_eq!(vres[0].rows, vec![vec![Value::Text("Acme".into())]]);

        s1.execute_sql("DELETE FROM orgs WHERE id = 1;").unwrap();
        let rem = s1.execute_sql("SELECT COUNT(*) FROM members;").unwrap();
        assert_eq!(rem[0].rows[0][0], Value::Int64(2));

        // SSI Write-Conflict Detection (SQLSTATE 40001)!
        s1.execute_sql("BEGIN ISOLATION LEVEL SERIALIZABLE;")
            .unwrap();
        s2.execute_sql("BEGIN ISOLATION LEVEL SERIALIZABLE;")
            .unwrap();
        s1.execute_sql("UPDATE orgs SET name = 'Beta-S1' WHERE id = 2;")
            .unwrap();
        s2.execute_sql("UPDATE orgs SET name = 'Beta-S2' WHERE id = 2;")
            .unwrap();
        s1.execute_sql("COMMIT;").unwrap();
        let err = s2.execute_sql("COMMIT;").unwrap_err();
        assert_eq!(err.sqlstate(), "40001");

        // BEGIN SPECULATIVE sandbox: discard vs COMMIT MERGE!
        s1.execute_sql("BEGIN SPECULATIVE;").unwrap();
        s1.execute_sql("INSERT INTO orgs VALUES (99, 'Temp', 'free', '{}');")
            .unwrap();
        s1.execute_sql("ROLLBACK;").unwrap();
        assert_eq!(
            s1.execute_sql("SELECT COUNT(*) FROM orgs;").unwrap()[0].rows[0][0],
            Value::Int64(1)
        );

        s1.execute_sql("BEGIN SPECULATIVE;").unwrap();
        s1.execute_sql("INSERT INTO orgs VALUES (100, 'Merged', 'pro', '{}');")
            .unwrap();
        s1.execute_sql("COMMIT MERGE;").unwrap();
        assert_eq!(
            s1.execute_sql("SELECT COUNT(*) FROM orgs;").unwrap()[0].rows[0][0],
            Value::Int64(2)
        );
    }

    #[test]
    fn schema_and_column_level_three_way_merge_and_conflicts() {
        let (mut sess, _) = test_session();
        sess.execute_sql(
            "CREATE TABLE profiles (id INT PRIMARY KEY, name TEXT, email TEXT);
             INSERT INTO profiles VALUES (1, 'Ada', 'ada@old.dev'), (2, 'Linus', 'linus@old.dev');
             CREATE BRANCH feat FROM main;",
        )
        .unwrap();

        // 1. Concurrent non-conflicting ALTER TABLE ADD COLUMN + column-level row edits!
        sess.execute_sql("ALTER TABLE profiles ADD COLUMN phone TEXT;")
            .unwrap();
        sess.execute_sql("UPDATE profiles SET email = 'ada@main.dev' WHERE id = 1;")
            .unwrap();

        let mut feat = Session::new(sess.store().clone(), "feat");
        feat.execute_sql("ALTER TABLE profiles ADD COLUMN bio TEXT;")
            .unwrap();
        feat.execute_sql("UPDATE profiles SET name = 'Ada Lovelace' WHERE id = 1;")
            .unwrap();

        let rep = sql_three_way_merge(
            sess.store(),
            "feat",
            "main",
            kvist_store::MergeStrategy::AbortOnConflict,
        )
        .unwrap();
        assert_eq!(rep.schema_merges, 1);
        assert_eq!(rep.column_merges, 1);
        assert!(rep.conflicts.is_empty());

        // Verify BOTH new columns AND BOTH column edits exist on main!
        let r = sess
            .execute_sql("SELECT id, name, email, phone, bio FROM profiles WHERE id = 1;")
            .unwrap();
        assert_eq!(
            r[0].rows,
            vec![vec![
                Value::Int64(1),
                Value::Text("Ada Lovelace".into()),
                Value::Text("ada@main.dev".into()),
                Value::Null,
                Value::Null,
            ]]
        );

        // 2. True same-column conflict: preview shows exact decoded JSON conflict, PreferSource resolves!
        sess.execute_sql("CREATE BRANCH conflict_br FROM main;")
            .unwrap();
        sess.execute_sql("UPDATE profiles SET name = 'MainName' WHERE id = 2;")
            .unwrap();
        let mut cbr = Session::new(sess.store().clone(), "conflict_br");
        cbr.execute_sql("UPDATE profiles SET name = 'BranchName' WHERE id = 2;")
            .unwrap();

        let (_, _, conflicts) = preview_sql_merge(sess.store(), "conflict_br", "main").unwrap();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].table_name, "profiles");
        assert!(
            conflicts[0]
                .target_value
                .as_deref()
                .unwrap()
                .contains("MainName")
        );
        assert!(
            conflicts[0]
                .source_value
                .as_deref()
                .unwrap()
                .contains("BranchName")
        );

        // AbortOnConflict fails cleanly
        assert!(
            sql_three_way_merge(
                sess.store(),
                "conflict_br",
                "main",
                kvist_store::MergeStrategy::AbortOnConflict
            )
            .is_err()
        );
        // SourceWins resolves cleanly
        let resolved = sql_three_way_merge(
            sess.store(),
            "conflict_br",
            "main",
            kvist_store::MergeStrategy::SourceWins,
        )
        .unwrap();
        assert_eq!(resolved.conflicts.len(), 1);
        let r2 = sess
            .execute_sql("SELECT name FROM profiles WHERE id = 2;")
            .unwrap();
        assert_eq!(r2[0].rows, vec![vec![Value::Text("BranchName".into())]]);

        // 3. Hybrid AI Search: Reciprocal Rank Fusion (BM25 + SIMD HNSW) + SQL rrf_score()!
        sess.execute_sql(
            "CREATE TABLE kb (id INT PRIMARY KEY, body TEXT, emb VECTOR(4));
             CREATE INDEX idx_kb_fts ON kb USING bm25 (body);
             CREATE INDEX idx_kb_vec ON kb USING hnsw (emb);
             INSERT INTO kb VALUES
                (1, 'rust copy on write database branching', '[1.0, 0.0, 0.0, 0.0]'),
                (2, 'rust memory safety borrow checker', '[0.2, 0.9, 0.0, 0.0]'),
                (3, 'database storage btree pages', '[0.9, 0.1, 0.0, 0.0]');",
        )
        .unwrap();
        let snap = sess.store().read_branch("main").unwrap();
        let kb = load_table(&snap, "kb").unwrap().unwrap();
        let fts_id = kb
            .indexes
            .iter()
            .find(|i| i.name == "idx_kb_fts")
            .unwrap()
            .id;
        let vec_id = kb
            .indexes
            .iter()
            .find(|i| i.name == "idx_kb_vec")
            .unwrap()
            .id;
        let fused = multimodal::hybrid_search_rrf(
            &snap,
            kb.id,
            fts_id,
            vec_id,
            "rust database branching",
            &[0.98, 0.02, 0.0, 0.0],
            multimodal::VectorMetric::L2,
            3,
            60.0,
        )
        .unwrap();
        assert_eq!(fused.len(), 3);
        let top_row = types::decode_row(&snap.get(&fused[0].0).unwrap().unwrap()).unwrap();
        assert_eq!(
            top_row[0],
            Value::Int64(1),
            "doc 1 wins both BM25 & HNSW via RRF"
        );

        let rrf_sql = sess.execute_sql("SELECT rrf_score(1, 1, 60);").unwrap();
        let sc = rrf_sql[0].rows[0][0].as_f64().unwrap().unwrap();
        assert!((sc - (2.0 / 61.0)).abs() < 1e-9);
    }

    #[test]
    fn reactive_read_sets_track_secondary_indexes_permissions_and_ddl() {
        let data_io = Arc::new(SimIo::new());
        let wal_io = Arc::new(SimIo::new());
        let clock = Arc::new(SimClock::new(1_700_000_000_000));
        let store =
            KvistStore::open_with_io(data_io, wal_io, clock.clone(), StoreConfig::default())
                .unwrap();

        let events = Arc::new(std::sync::Mutex::new(Vec::<kvist_store::CommitEvent>::new()));
        let ev_clone = Arc::clone(&events);
        store.on_commit_event(move |ev| {
            ev_clone.lock().unwrap().push(ev.clone());
        });

        let mut sess = Session::new(store.clone(), "main");
        sess.execute_sql(
            "CREATE TABLE org_members (id INT PRIMARY KEY, org_id TEXT, user_id TEXT, role TEXT);
             CREATE INDEX idx_members_org ON org_members (org_id);
             CREATE TABLE orders (id INT PRIMARY KEY, org_id TEXT, total INT);
             CREATE INDEX idx_orders_org ON orders (org_id);
             INSERT INTO org_members VALUES (1, 'org_a', 'alice', 'admin'), (2, 'org_b', 'bob', 'admin');
             INSERT INTO orders VALUES (10, 'org_a', 100), (20, 'org_b', 200);",
        )
        .unwrap();

        // Register a multi-query reactive transaction (org_members + orders for org_a)
        let reg_res = sess
            .execute_sql(
                "BEGIN READ ONLY;
                 SET LOCAL kvist.track_reads = on;
                 SELECT role FROM org_members WHERE org_id = 'org_a';
                 SELECT id, total FROM orders WHERE org_id = 'org_a';
                 SELECT kvist_register_read_set('sub_alice_dash');
                 COMMIT;",
            )
            .unwrap();
        let summary_json = reg_res[4].rows[0][0].to_pg_text();
        let summary: kvist_store::RegisterSummary = serde_json::from_str(&summary_json).unwrap();
        assert_eq!(summary.id, "sub_alice_dash");
        assert!(summary.ranges >= 2, "expected index ranges tracked");
        assert!(
            summary.full_table_scans.is_empty(),
            "indexed queries must not trigger full_table_scans"
        );

        // Also register an unindexed full-table scan query -> must report full_table_scans!
        let fts_res = sess
            .execute_sql(
                "BEGIN READ ONLY;
                 SET LOCAL kvist.track_reads = on;
                 SELECT id FROM orders WHERE total > 50;
                 SELECT kvist_register_read_set('sub_full_scan');
                 COMMIT;",
            )
            .unwrap();
        let fts_summary: kvist_store::RegisterSummary =
            serde_json::from_str(&fts_res[3].rows[0][0].to_pg_text()).unwrap();
        assert_eq!(fts_summary.full_table_scans, vec!["orders"]);

        events.lock().unwrap().clear();

        // 1. Unrelated write in org_b: must NOT invalidate sub_alice_dash (but DOES invalidate sub_full_scan)!
        sess.execute_sql("INSERT INTO orders VALUES (21, 'org_b', 300);")
            .unwrap();
        let last_ev = events.lock().unwrap().last().unwrap().clone();
        assert_eq!(
            store.reactive().match_commit(&last_ev),
            vec!["sub_full_scan"]
        );

        // 2. Phantom INSERT into org_a (secondary index key!): MUST invalidate sub_alice_dash!
        sess.execute_sql("INSERT INTO orders VALUES (11, 'org_a', 150);")
            .unwrap();
        let last_ev = events.lock().unwrap().last().unwrap().clone();
        assert_eq!(
            store.reactive().match_commit(&last_ev),
            vec!["sub_alice_dash", "sub_full_scan"]
        );

        // 3. Permission revocation in org_members (even though orders didn't change!): MUST invalidate sub_alice_dash!
        sess.execute_sql("DELETE FROM org_members WHERE id = 1;")
            .unwrap();
        let last_ev = events.lock().unwrap().last().unwrap().clone();
        assert_eq!(
            store.reactive().match_commit(&last_ev),
            vec!["sub_alice_dash"]
        );

        // 4. DDL on orders: MUST invalidate both!
        sess.execute_sql("ALTER TABLE orders ADD COLUMN note TEXT;")
            .unwrap();
        let last_ev = events.lock().unwrap().last().unwrap().clone();
        assert_eq!(
            store.reactive().match_commit(&last_ev),
            vec!["sub_alice_dash", "sub_full_scan"]
        );

        // Cleanup by prefix
        let cleaned = sess
            .execute_sql("SELECT kvist_unregister_read_sets_by_prefix('sub_');")
            .unwrap();
        assert_eq!(cleaned[0].rows[0][0], Value::Int64(2));
        assert_eq!(store.reactive().active_count(), 0);
    }

    #[test]
    fn as_of_commit_pinning_deterministic_now_readonly_and_fork() {
        let data_io = Arc::new(SimIo::new());
        let wal_io = Arc::new(SimIo::new());
        let clock = Arc::new(SimClock::new(1_700_000_000_000));
        let store =
            KvistStore::open_with_io(data_io, wal_io, clock.clone(), StoreConfig::default())
                .unwrap();

        let mut sess = Session::new(store.clone(), "main");
        sess.execute_sql("CREATE TABLE items (id INT PRIMARY KEY, qty INT);")
            .unwrap();
        clock.advance(60_000);
        sess.execute_sql("INSERT INTO items VALUES (1, 10);")
            .unwrap();
        let c1 = sess.execute_sql("SELECT kvist_current_commit();").unwrap()[0].rows[0][0]
            .as_i64()
            .unwrap()
            .unwrap();
        let c1_ts_ms = store
            .commit_timestamp_ms(kvist_store::CommitId(c1 as u64))
            .unwrap();

        clock.advance(120_000);
        sess.execute_sql("UPDATE items SET qty = 99 WHERE id = 1;")
            .unwrap();
        sess.execute_sql("ALTER TABLE items ADD COLUMN tag TEXT;")
            .unwrap();

        // Pin via SET LOCAL inside a transaction: sees old data, old schema, AND deterministic NOW()!
        let pinned = sess
            .execute_sql(&format!(
                "BEGIN READ ONLY;
                 SET LOCAL kvist.as_of_commit = {c1};
                 SELECT qty, NOW() FROM items WHERE id = 1;
                 SELECT kvist_current_commit();
                 COMMIT;"
            ))
            .unwrap();
        assert_eq!(pinned[2].rows[0][0], Value::Int64(10));
        assert_eq!(
            pinned[2].rows[0][1],
            Value::Timestamp((c1_ts_ms as i64) * 1_000)
        );
        assert_eq!(pinned[3].rows[0][0], Value::Int64(c1));

        // After COMMIT, SET LOCAL cleared cleanly — back to latest commit!
        let latest = sess
            .execute_sql("SELECT qty FROM items WHERE id = 1;")
            .unwrap();
        assert_eq!(latest[0].rows[0][0], Value::Int64(99));

        // Writes while pinned to kvist.as_of_commit are rejected with SQLSTATE 25006
        sess.execute_sql(&format!("SET kvist.as_of_commit = {c1};"))
            .unwrap();
        let err = sess
            .execute_sql("UPDATE items SET qty = 5 WHERE id = 1;")
            .unwrap_err();
        assert_eq!(err.sqlstate(), "25006");
        sess.execute_sql("SET kvist.as_of_commit = 'latest';")
            .unwrap();

        // Fork a branch from historical commit c1 via SQL function
        let forked = sess
            .execute_sql(&format!(
                "SELECT kvist_fork_branch_at_commit('debug_c1', {c1});"
            ))
            .unwrap();
        assert_eq!(forked[0].rows[0][0], Value::Int64(c1));

        // SET LOCAL kvist.branch switches branch only for the transaction, then restores!
        let br_check = sess
            .execute_sql(
                "BEGIN READ ONLY;
                 SET LOCAL kvist.branch = 'debug_c1';
                 SELECT qty FROM items WHERE id = 1;
                 COMMIT;",
            )
            .unwrap();
        assert_eq!(br_check[2].rows[0][0], Value::Int64(10));
        assert_eq!(sess.branch(), "main");

        // SHOW COMMITS flags DDL commits accurately
        let commits = sess.execute_sql("SHOW COMMITS LIMIT 10;").unwrap();
        assert_eq!(commits[0].columns.len(), 5);
        assert_eq!(commits[0].columns[4].name, "is_ddl");
        assert_eq!(
            commits[0].rows[0][4],
            Value::Bool(true),
            "most recent commit was ALTER TABLE (DDL)"
        );
        assert_eq!(
            commits[0].rows[1][4],
            Value::Bool(false),
            "prior commit was UPDATE (non-DDL)"
        );
    }

    #[test]
    fn reactive_review_regressions_set_local_write_guard_staleness_and_groupby() {
        let data_io = Arc::new(SimIo::new());
        let wal_io = Arc::new(SimIo::new());
        let clock = Arc::new(SimClock::new(1_700_000_000_000));
        let store =
            KvistStore::open_with_io(data_io, wal_io, clock.clone(), StoreConfig::default())
                .unwrap();

        let mut sess = Session::new(store.clone(), "main");
        sess.execute_sql(
            "CREATE TABLE orders (id INT PRIMARY KEY, org_id TEXT, total INT);
             CREATE INDEX idx_ord_org ON orders (org_id);
             INSERT INTO orders VALUES (1, 'org_a', 100), (2, 'org_a', 200), (3, 'org_b', 50);
             CREATE BRANCH other FROM main;",
        )
        .unwrap();
        let c1 = sess.execute_sql("SELECT kvist_current_commit();").unwrap()[0].rows[0][0]
            .as_i64()
            .unwrap()
            .unwrap();

        // 1. Negative commit id is rejected (Token::Minus preserved!)
        assert!(sess.execute_sql("SET kvist.as_of_commit = -1;").is_err());

        // 2. SET LOCAL outside a transaction is a no-op (never poisons session state!)
        sess.execute_sql(&format!("SET LOCAL kvist.as_of_commit = {c1};"))
            .unwrap();
        assert!(!sess.is_as_of_pinned());
        sess.execute_sql("SET LOCAL kvist.branch = 'other';")
            .unwrap();
        assert_eq!(sess.branch(), "main");

        // 3. SET LOCAL kvist.as_of_commit = 'latest' overrides a session-level pin!
        sess.execute_sql("INSERT INTO orders VALUES (4, 'org_a', 300);")
            .unwrap();
        sess.execute_sql(&format!("SET kvist.as_of_commit = {c1};"))
            .unwrap();
        assert!(sess.is_as_of_pinned());
        let override_res = sess
            .execute_sql(
                "BEGIN READ ONLY;
                 SET LOCAL kvist.as_of_commit = 'latest';
                 SELECT COUNT(*) FROM orders WHERE org_id = 'org_a';
                 COMMIT;",
            )
            .unwrap();
        assert_eq!(override_res[2].rows[0][0], Value::Int64(3));
        sess.execute_sql("SET kvist.as_of_commit = 'latest';")
            .unwrap();

        // 4. Reject branch switch after staging writes in a transaction (SQLSTATE 25001)
        sess.execute_sql("BEGIN; INSERT INTO orders VALUES (9, 'org_a', 10);")
            .unwrap();
        let br_err = sess
            .execute_sql("SET LOCAL kvist.branch = 'other';")
            .unwrap_err();
        assert_eq!(br_err.sqlstate(), "25001");
        sess.execute_sql("ROLLBACK;").unwrap();

        // 5. Reject cross-branch @branch reads while track_reads is active
        sess.execute_sql("BEGIN READ ONLY; SET LOCAL kvist.track_reads = on;")
            .unwrap();
        assert!(
            sess.execute_sql("SELECT id FROM orders@other WHERE org_id = 'org_a';")
                .is_err()
        );
        sess.execute_sql("ROLLBACK;").unwrap();

        // 6. Reject empty or short prefix on kvist_unregister_read_sets_by_prefix
        assert!(
            sess.execute_sql("SELECT kvist_unregister_read_sets_by_prefix('');")
                .is_err()
        );
        assert!(
            sess.execute_sql("SELECT kvist_unregister_read_sets_by_prefix('ab');")
                .is_err()
        );

        // 7. Single-table indexed WHERE + GROUP BY uses index (no false full_table_scans!)
        let grp = sess
            .execute_sql(
                "BEGIN READ ONLY;
                 SET LOCAL kvist.track_reads = on;
                 SELECT org_id, COUNT(*) FROM orders WHERE org_id = 'org_a' GROUP BY org_id;
                 SELECT kvist_register_read_set('sub_grp_a');
                 COMMIT;",
            )
            .unwrap();
        let grp_summary: kvist_store::RegisterSummary =
            serde_json::from_str(&grp[3].rows[0][0].to_pg_text()).unwrap();
        assert!(
            grp_summary.full_table_scans.is_empty(),
            "indexed WHERE + GROUP BY must not trigger full_table_scans: {:?}",
            grp_summary.full_table_scans
        );

        // 8. Concurrent commit between read and kvist_register_read_set sets stale=true!
        let mut reader = Session::new(store.clone(), "main");
        let mut writer = Session::new(store.clone(), "main");
        reader
            .execute_sql(
                "BEGIN READ ONLY;
                 SET LOCAL kvist.track_reads = on;
                 SELECT id FROM orders WHERE org_id = 'org_a';",
            )
            .unwrap();
        // Concurrent writer inserts a matching row in org_a BEFORE reader registers!
        writer
            .execute_sql("INSERT INTO orders VALUES (99, 'org_a', 555);")
            .unwrap();
        let reg = reader
            .execute_sql("SELECT kvist_register_read_set('sub_race_a'); COMMIT;")
            .unwrap();
        let race_summary: kvist_store::RegisterSummary =
            serde_json::from_str(&reg[0].rows[0][0].to_pg_text()).unwrap();
        assert!(
            race_summary.stale,
            "concurrent matching commit before registration must report stale=true"
        );
        assert!(race_summary.head_commit > race_summary.commit_id);
    }

    #[test]
    fn fast_path_overflow_last_commit_and_read_committed_statement_snapshot() {
        let (mut s, _) = test_session();
        let store = s.store().clone();
        s.execute_sql(
            "CREATE TABLE acct (id INT PRIMARY KEY, v INT4 NOT NULL, big INT8 NOT NULL);
             INSERT INTO acct VALUES (1, 2147483647, 9223372036854775807), (2, 100, 100);",
        )
        .unwrap();

        // 1. Fast-path autocommit UPDATE updates kvist_last_commit()
        let before: i64 = match &s.execute_sql("SELECT kvist_last_commit();").unwrap()[0].rows[0][0]
        {
            Value::Int64(n) => *n,
            other => panic!("expected Int64 commit id, got {other:?}"),
        };
        s.execute_sql("UPDATE acct SET v = v + 5 WHERE id = 2;")
            .unwrap();
        let after: i64 = match &s.execute_sql("SELECT kvist_last_commit();").unwrap()[0].rows[0][0]
        {
            Value::Int64(n) => *n,
            other => panic!("expected Int64 commit id, got {other:?}"),
        };
        assert!(
            after > before,
            "kvist_last_commit must advance after fast-path UPDATE"
        );

        // 2. INT4 and INT8 overflow return SQLSTATE 22003 and abort an active tx!
        s.execute_sql("BEGIN;").unwrap();
        let err_i4 = s
            .execute_sql("UPDATE acct SET v = v + 1 WHERE id = 1;")
            .unwrap_err();
        assert_eq!(err_i4.sqlstate(), "22003");
        let err_aborted = s
            .execute_sql("SELECT v FROM acct WHERE id = 2;")
            .unwrap_err();
        assert_eq!(err_aborted.sqlstate(), "25P02");
        s.execute_sql("ROLLBACK;").unwrap();

        let err_i8 = s
            .execute_sql("UPDATE acct SET big = big + 1 WHERE id = 1;")
            .unwrap_err();
        assert_eq!(err_i8.sqlstate(), "22003");

        // 3. READ COMMITTED multi-read statement pins a single consistent snapshot under concurrent transfers!
        s.execute_sql(
            "CREATE TABLE bal (id INT PRIMARY KEY, amt INT NOT NULL);
             INSERT INTO bal VALUES (1, 1000), (2, 1000);",
        )
        .unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_w = std::sync::Arc::clone(&done);
        let store_w = store.clone();
        let writer = std::thread::spawn(move || {
            let mut ws = Session::new(store_w, "main");
            let mut delta = 1i64;
            while !done_w.load(std::sync::atomic::Ordering::Relaxed) {
                ws.execute_sql(&format!(
                    "BEGIN; UPDATE bal SET amt = amt - {delta} WHERE id = 1; UPDATE bal SET amt = amt + {delta} WHERE id = 2; COMMIT;"
                ))
                .unwrap();
                delta = -delta;
            }
        });

        let mut rs = Session::new(store.clone(), "main");
        rs.execute_sql("BEGIN;").unwrap();
        for _ in 0..300 {
            let qr = rs
                .execute_sql("SELECT a.amt + b.amt FROM bal a JOIN bal b ON a.id = 1 AND b.id = 2;")
                .unwrap();
            assert_eq!(
                qr[0].rows[0][0],
                Value::Int64(2000),
                "READ COMMITTED statement must never tear across commits"
            );
        }
        rs.execute_sql("COMMIT;").unwrap();
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();
    }
}

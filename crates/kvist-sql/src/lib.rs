//! KvistDB native SQL parser, self-hosted versioned CoW catalog, cost-based planner,
//! OLTP fast-path + DuckDB-style 1,024-row vectorized HTAP executor, Git-for-Data SQL,
//! and multi-modal JSONB + BM25 FTS + HNSW Vector engines.

pub mod ast;
pub mod catalog;
pub mod compiled;
pub mod error;
pub mod eval;
pub mod executor;
pub mod interval;
pub mod lexer;
pub mod merge;
pub mod multimodal;
pub mod numeric;
pub mod parser;
pub mod pg_catalog;
pub mod planner;
pub mod types;
pub mod vectorized;

pub use catalog::{ColumnInfo, TableSchema, list_tables, load_table};
pub use error::{SqlError, SqlResult};
pub use executor::{QueryResult, Session};
pub use interval::PgInterval;
pub use merge::{
    SqlDiffRow, SqlMergeConflict, SqlMergeReport, compute_sql_diff, preview_sql_merge,
    sql_three_way_merge,
};
pub use numeric::PgNumeric;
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
}

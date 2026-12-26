//! Sequences outside of what one session sees: threads, crashes, branches and older databases.

mod common;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use common::{code, parallel, q, run, script, sess, store};
use kvist_sql::catalog::{list_sequences, list_tables};
use kvist_sql::{Session, sql_three_way_merge};
use kvist_store::{KvistStore, MergeStrategy, SimIo, StoreConfig, SystemClock, WriteBatch};
use rand::SeedableRng;

#[test]
fn threads_get_distinct_values_that_only_grow() {
    let st = store();
    run(
        &mut sess(&st),
        "CREATE SEQUENCE s; CREATE TABLE t (id SERIAL PRIMARY KEY, n INT)",
    );
    let seen = Mutex::new(Vec::new());
    parallel(&st, 6, |t, s| {
        let mut own = Vec::new();
        for i in 0..40 {
            // Every third transaction is rolled back.
            run(s, "BEGIN");
            let id: i64 = q(s, "SELECT nextval('s')").parse().unwrap();
            assert_eq!(q(s, "SELECT currval('s'), lastval()"), format!("{id}|{id}"));
            run(s, &format!("INSERT INTO t (n) VALUES ({t})"));
            run(s, if i % 3 == 0 { "ROLLBACK" } else { "COMMIT" });
            own.push(id);
        }
        assert!(own.is_sorted_by(|a, b| a < b));
        seen.lock().unwrap().extend(own);
    });
    let seen = seen.into_inner().unwrap();
    let distinct: BTreeSet<i64> = seen.iter().copied().collect();
    assert_eq!(distinct.len(), seen.len());
    assert_eq!(distinct, (1..=240).collect());
    let mut s = sess(&st);
    assert_eq!(q(&mut s, "SELECT nextval('s')"), "241");
    assert_eq!(q(&mut s, "SELECT count(*), max(id) <= 240 FROM t"), "156|t");
    assert_eq!(
        q(&mut s, "INSERT INTO t (n) VALUES (0) RETURNING id"),
        "241"
    );
}

/// Files that lose what was not synced when `crash` is called.
struct Disk(Arc<SimIo>, Arc<SimIo>);

impl Disk {
    fn open(&self) -> KvistStore {
        let (data, wal) = (Arc::clone(&self.0), Arc::clone(&self.1));
        KvistStore::open_with_io(data, wal, Arc::new(SystemClock), StoreConfig::default()).unwrap()
    }

    fn crash(&self) {
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        self.0.simulate_crash(&mut rng);
        self.1.simulate_crash(&mut rng);
    }
}

#[test]
fn values_that_a_client_saw_are_not_reused_after_a_crash() {
    let disk = Disk(Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let st = disk.open();
    let mut s = sess(&st);
    run(
        &mut s,
        "CREATE SEQUENCE s; CREATE SEQUENCE r INCREMENT -3; CREATE TABLE t (id SERIAL)",
    );
    assert_eq!(q(&mut s, "SELECT nextval('s'), nextval('s')"), "1|2");
    run(&mut s, "BEGIN");
    assert_eq!(q(&mut s, "INSERT INTO t DEFAULT VALUES RETURNING id"), "1");
    assert_eq!(
        q(&mut s, "SELECT nextval('s'), nextval('r'), setval('s', 50)"),
        "3|-1|50"
    );
    run(&mut s, "ROLLBACK");
    // A failing statement uses them up, too.
    assert_eq!(code(&mut s, "SELECT nextval('r') / 0"), "22012");
    drop((s, st));
    disk.crash();
    let mut s = sess(&disk.open());
    assert_eq!(q(&mut s, "SELECT nextval('s')"), "51");
    assert_eq!(q(&mut s, "SELECT nextval('r')"), "-7");
    assert_eq!(q(&mut s, "INSERT INTO t DEFAULT VALUES RETURNING id"), "2");
    assert_eq!(
        code(&mut s, "SELECT currval('t_id_seq') + currval('s') / 0"),
        "22012"
    );
    assert_eq!(
        code(&mut sess(&disk.open()), "SELECT currval('s')"),
        "55000"
    );
}

#[test]
fn a_rolled_back_sequence_leaves_nothing_behind() {
    let disk = Disk(Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let create = "CREATE TABLE t (id SERIAL, n INT); CREATE SEQUENCE s MINVALUE 100";
    let insert = "INSERT INTO t (n) VALUES (1), (2) RETURNING id, nextval('s')";
    for _ in 0..3 {
        let st = disk.open();
        let mut s = sess(&st);
        run(&mut s, "BEGIN");
        run(&mut s, create);
        assert_eq!(q(&mut s, insert), "1|100;2|101");
        run(&mut s, "ROLLBACK");
        // Neither with a commit of its own, nor with that of the next statement.
        run(&mut s, "BEGIN");
        run(&mut s, create);
        assert_eq!(q(&mut s, insert), "1|100;2|101");
        run(&mut s, "ROLLBACK");
        run(&mut s, "CREATE SCHEMA IF NOT EXISTS other");
        drop((s, st));
        disk.crash();
    }
    let mut s = sess(&disk.open());
    run(&mut s, create);
    assert_eq!(q(&mut s, insert), "1|100;2|101");
}

#[test]
fn changes_to_a_sequence_belong_to_their_transaction() {
    let st = store();
    let (mut a, mut b) = (sess(&st), sess(&st));
    run(
        &mut a,
        "CREATE SEQUENCE s; SELECT nextval('s'), nextval('s')",
    );
    run(
        &mut a,
        "BEGIN; ALTER SEQUENCE s RESTART WITH 100 INCREMENT 5",
    );
    assert_eq!(q(&mut a, "SELECT nextval('s'), nextval('s')"), "100|105");
    // Nobody else sees that before the commit.
    assert_eq!(q(&mut b, "SELECT nextval('s')"), "3");
    run(&mut a, "ROLLBACK");
    assert_eq!(q(&mut a, "SELECT nextval('s')"), "4");
    run(&mut a, "BEGIN; ALTER SEQUENCE s RESTART WITH 100; COMMIT");
    assert_eq!(q(&mut b, "SELECT nextval('s')"), "100");

    // A new one is gone after a rollback, and starts over when created again.
    run(
        &mut a,
        "BEGIN; CREATE SEQUENCE n; SELECT nextval('n'), nextval('n')",
    );
    assert_eq!(code(&mut b, "SELECT nextval('n')"), "42P01");
    run(&mut a, "ROLLBACK");
    assert_eq!(code(&mut a, "SELECT nextval('n')"), "42P01");
    run(&mut a, "CREATE SEQUENCE n");
    assert_eq!(code(&mut a, "SELECT currval('n')"), "55000");
    assert_eq!(q(&mut b, "SELECT nextval('n')"), "1");

    run(&mut a, "BEGIN; DROP SEQUENCE n");
    assert_eq!(q(&mut b, "SELECT nextval('n')"), "2");
    run(&mut a, "COMMIT");
    assert_eq!(code(&mut b, "SELECT nextval('n')"), "42P01");
    run(&mut b, "CREATE SEQUENCE n");
    assert_eq!(q(&mut b, "SELECT nextval('n')"), "1");
}

#[test]
fn each_branch_has_its_own_position() {
    let st = store();
    let mut feat = script(
        &st,
        "CREATE SEQUENCE s; SELECT nextval('s'); CREATE BRANCH feat; USE BRANCH feat",
    );
    let mut main = sess(&st);
    assert_eq!(q(&mut feat, "SELECT nextval('s'), nextval('s')"), "2|3");
    assert_eq!(q(&mut main, "SELECT nextval('s')"), "2");
    let head = st.branch_head("main").unwrap();
    run(&mut main, "SELECT nextval('s'), nextval('s')");
    st.reset_branch("main", head).unwrap();
    assert_eq!(q(&mut sess(&st), "SELECT nextval('s')"), "3");
}

fn merge(st: &KvistStore) -> Vec<String> {
    let report = sql_three_way_merge(st, "feat", "main", MergeStrategy::AbortOnConflict);
    let conflicts = report.unwrap().conflicts;
    conflicts.into_iter().map(|c| c.key_desc).collect()
}

#[test]
fn a_merged_sequence_goes_on_after_both_branches() {
    let setup = "CREATE TABLE t (id SERIAL PRIMARY KEY, v TEXT); INSERT INTO t (v) VALUES ('base');
         CREATE SEQUENCE up START 10; CREATE SEQUENCE down INCREMENT -1; SELECT nextval('up')";
    let few = "SELECT nextval('up'), nextval('down')";
    let many = "SELECT nextval('up'), nextval('down') FROM generate_series(1, 5)";
    for (on_main, on_feat) in [
        (few, many),
        (many, few),
        ("SELECT 1", many),
        (many, "SELECT 1"),
    ] {
        let st = store();
        let text = format!(
            "{setup}; CREATE BRANCH feat; {on_main}; USE BRANCH feat; {on_feat};
             INSERT INTO t VALUES (20, 'feat'); USE BRANCH main"
        );
        let mut s = script(&st, &text);
        assert!(merge(&st).is_empty());
        assert_eq!(q(&mut s, "SELECT nextval('up'), nextval('down')"), "16|-6");
        assert_eq!(q(&mut s, "SELECT nextval('up'), nextval('down')"), "17|-7");
        assert_eq!(
            q(&mut s, "INSERT INTO t (v) VALUES ('new') RETURNING id"),
            "2"
        );
    }
}

#[test]
fn values_of_open_transactions_survive_a_merge() {
    let st = store();
    let text = "CREATE SEQUENCE s; CREATE TABLE t (id INT PRIMARY KEY); CREATE BRANCH feat;
         SELECT nextval('s'); USE BRANCH feat; SELECT nextval('s'); INSERT INTO t VALUES (9)";
    script(&st, text);
    let mut open = sess(&st);
    run(&mut open, "BEGIN");
    assert_eq!(q(&mut open, "SELECT nextval('s'), nextval('s')"), "2|3");
    assert!(merge(&st).is_empty());
    assert_eq!(q(&mut sess(&st), "SELECT nextval('s')"), "4");
    run(&mut open, "COMMIT");
    assert_eq!(q(&mut sess(&st), "SELECT nextval('s')"), "5");
}

/// Neither the values that an open transaction took nor those of the merged branch come again,
/// whichever of the two is ahead, and whenever the transaction ends.
#[test]
fn open_transactions_and_merges_do_not_share_values() {
    for (ours, theirs, target_moves) in
        [(8, 2, true), (2, 8, true), (4, 100, false), (100, 4, false)]
    {
        for commit_first in [false, true] {
            let st = store();
            let mut feat = script(
                &st,
                "CREATE TABLE t (id SERIAL PRIMARY KEY, v INT); INSERT INTO t (v) VALUES (0);
                 CREATE SEQUENCE down INCREMENT -1; SELECT nextval('down'); CREATE BRANCH feat;
                 USE BRANCH feat",
            );
            if target_moves {
                run(
                    &mut sess(&st),
                    "SELECT nextval('t_id_seq'), nextval('down')",
                );
            }
            let mut open = sess(&st);
            run(&mut open, "BEGIN");
            for _ in 0..ours {
                run(&mut open, "SELECT nextval('t_id_seq'), nextval('down')");
            }
            let last: i64 = q(&mut open, "SELECT currval('t_id_seq')").parse().unwrap();
            run(
                &mut feat,
                &format!("SELECT setval('t_id_seq', {theirs}), setval('down', -{theirs})"),
            );
            assert!(merge(&st).is_empty());
            if commit_first {
                run(&mut open, "COMMIT");
            }
            let next = last.max(theirs) + 1;
            let mut s = sess(&st);
            assert_eq!(
                q(&mut s, "SELECT nextval('t_id_seq'), nextval('down')"),
                format!("{next}|-{next}"),
                "{ours} {theirs} {target_moves}"
            );
            if !commit_first {
                run(&mut open, "ROLLBACK");
            }
            assert_eq!(
                q(&mut s, "SELECT nextval('t_id_seq')"),
                (next + 1).to_string()
            );
        }
    }

    // Moving back is a change like any other, unless something here goes against it.
    let st = store();
    let text = "CREATE SEQUENCE s; SELECT setval('s', 50); CREATE BRANCH feat; USE BRANCH feat;
         SELECT setval('s', 5); MERGE BRANCH feat; USE BRANCH main";
    let mut s = script(&st, text);
    assert_eq!(q(&mut s, "SELECT nextval('s')"), "6");
}

#[test]
fn merges_keep_sequences_and_their_tables_together() {
    // Dropped on one side, only used on the other.
    let st = store();
    let text = "CREATE SEQUENCE s; CREATE BRANCH feat; SELECT nextval('s');
         USE BRANCH feat; DROP SEQUENCE s; USE BRANCH main";
    let mut s = script(&st, text);
    assert!(merge(&st).is_empty());
    assert_eq!(code(&mut s, "SELECT nextval('s')"), "42P01");
    run(&mut s, "CREATE SEQUENCE s");
    assert_eq!(q(&mut s, "SELECT nextval('s')"), "1");

    // Dropped on one side, while the other one got a table that needs it.
    let st = store();
    let text = "CREATE SEQUENCE s; CREATE BRANCH feat;
         CREATE TABLE t (id INT DEFAULT nextval('s')); USE BRANCH feat; DROP SEQUENCE s";
    script(&st, text);
    let how = MergeStrategy::AbortOnConflict;
    let e = sql_three_way_merge(&st, "feat", "main", how).unwrap_err();
    assert!(e.to_string().contains("merge"), "{e}");
    assert_eq!(
        q(&mut sess(&st), "INSERT INTO t DEFAULT VALUES RETURNING id"),
        "1"
    );

    // New tables of both sides, whose sequences have the same ids nowhere.
    let st = store();
    let text = "CREATE TABLE z (id INT); CREATE BRANCH feat; CREATE TABLE a (id SERIAL);
         INSERT INTO a DEFAULT VALUES; USE BRANCH feat; CREATE TABLE b (id SERIAL);
         INSERT INTO b DEFAULT VALUES; INSERT INTO b DEFAULT VALUES; USE BRANCH main";
    let mut s = script(&st, text);
    assert!(merge(&st).is_empty());
    assert_eq!(q(&mut s, "INSERT INTO a DEFAULT VALUES RETURNING id"), "2");
    assert_eq!(q(&mut s, "INSERT INTO b DEFAULT VALUES RETURNING id"), "3");
}

#[test]
fn merged_rows_have_matching_generated_columns() {
    let st = store();
    let text = "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, c INT,
            sum INT GENERATED ALWAYS AS (a + b) STORED);
         CREATE UNIQUE INDEX t_sum ON t (sum);
         INSERT INTO t VALUES (1, 1, 1, 0), (2, 5, 5, 0); CREATE BRANCH feat;
         UPDATE t SET a = 10 WHERE id = 1; USE BRANCH feat; UPDATE t SET b = 20 WHERE id = 1;
         USE BRANCH main";
    let mut s = script(&st, text);
    assert!(merge(&st).is_empty());
    assert_eq!(q(&mut s, "SELECT * FROM t WHERE id = 1"), "1|10|20|0|30");
    assert_eq!(q(&mut s, "SELECT id FROM t WHERE sum = 30"), "1");
    assert_eq!(q(&mut s, "SELECT id FROM t WHERE sum IN (2, 11, 21)"), "");

    // A generated column that is new on one side applies to the rows of the other.
    let st = store();
    let text = "CREATE TABLE t (id INT PRIMARY KEY, a INT); INSERT INTO t VALUES (1, 1);
         CREATE BRANCH feat; INSERT INTO t VALUES (2, 2); UPDATE t SET a = 7 WHERE id = 1;
         USE BRANCH feat; ALTER TABLE t ADD COLUMN twice INT GENERATED ALWAYS AS (a * 2) STORED;
         INSERT INTO t VALUES (3, 3); USE BRANCH main";
    let mut s = script(&st, text);
    assert!(merge(&st).is_empty());
    assert_eq!(
        q(&mut s, "SELECT * FROM t ORDER BY id"),
        "1|7|14;2|2|4;3|3|6"
    );
}

/// Older versions had no sequences: a `SERIAL` column was marked, and its next value stored as a
/// `u64` under the id of the table.
fn make_old(st: &KvistStore, table: &str, next: u64) {
    let snap = st.read_branch("main").unwrap();
    let mut t = (list_tables(&snap).unwrap().into_iter())
        .find(|t| t.name == table)
        .unwrap();
    let mut wb = WriteBatch::new("main");
    for seq in list_sequences(&snap).unwrap() {
        if seq.owner.as_ref().is_some_and(|o| o.0 == t.id) {
            wb.delete(seq.catalog_key());
            wb.delete(seq.state_key());
        }
    }
    let c = (t.columns.iter())
        .position(|c| c.default_expr.is_some())
        .unwrap();
    t.columns[c].default_expr = None;
    t.columns[c].auto_increment = true;
    wb.put(t.catalog_key(), serde_json::to_vec(&t).unwrap());
    let key = [
        b"\x01cat/seq/",
        &t.id.to_be_bytes()[..],
        &(c as u32).to_be_bytes(),
    ]
    .concat();
    wb.put(key, next.to_le_bytes().to_vec());
    st.commit(wb).unwrap();
}

#[test]
fn serial_columns_of_older_databases_work_like_sequences() {
    let setup = |st: &KvistStore| -> Session {
        run(
            &mut sess(st),
            "CREATE TABLE t (id SERIAL PRIMARY KEY, v INT)",
        );
        make_old(st, "t", 8);
        sess(st)
    };
    let st = store();
    let mut s = setup(&st);
    assert_eq!(
        q(&mut s, "INSERT INTO t (v) VALUES (1), (2) RETURNING id"),
        "8;9"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT nextval('t_id_seq'), currval('t_id_seq'), lastval()"
        ),
        "10|10|10"
    );
    assert_eq!(
        q(&mut s, "SELECT pg_get_serial_sequence('t', 'id')"),
        "public.t_id_seq"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT setval(pg_get_serial_sequence('t', 'id'), 20)"
        ),
        "20"
    );
    assert_eq!(q(&mut s, "INSERT INTO t (v) VALUES (3) RETURNING id"), "21");
    assert_eq!(
        q(&mut s, "SELECT last_value, sequencename FROM pg_sequences"),
        "21|t_id_seq"
    );
    assert_eq!(
        q(
            &mut s,
            "SELECT column_default FROM information_schema.columns WHERE column_name = 'id'"
        ),
        "nextval('t_id_seq'::regclass)"
    );
    st.create_branch("feat", "main").unwrap();
    let mut feat = Session::new(st.clone(), "feat");
    assert_eq!(
        q(&mut feat, "INSERT INTO t (v) VALUES (4) RETURNING id"),
        "22"
    );
    assert_eq!(code(&mut s, "DROP SEQUENCE t_id_seq"), "2BP01");
    // Any change makes it a real one.
    run(&mut s, "ALTER SEQUENCE t_id_seq INCREMENT BY 100");
    assert_eq!(
        q(&mut s, "INSERT INTO t (v) VALUES (5) RETURNING id"),
        "121"
    );
    run(
        &mut s,
        "ALTER TABLE t RENAME TO u; TRUNCATE u RESTART IDENTITY",
    );
    assert_eq!(q(&mut s, "INSERT INTO u (v) VALUES (6) RETURNING id"), "1");
    run(&mut s, "DROP TABLE u");
    assert_eq!(q(&mut s, "SELECT count(*) FROM pg_sequences"), "0");

    let st = store();
    let mut s = setup(&st);
    run(
        &mut s,
        "ALTER TABLE t ADD COLUMN w SERIAL; ALTER TABLE t DROP COLUMN v",
    );
    assert_eq!(
        q(&mut s, "INSERT INTO t DEFAULT VALUES RETURNING id, w"),
        "8|1"
    );
    run(&mut s, "ALTER TABLE t ALTER COLUMN id DROP DEFAULT");
    assert_eq!(code(&mut s, "INSERT INTO t DEFAULT VALUES"), "23502");
}

#[test]
fn branches_of_older_databases_merge() {
    let rows = "INSERT INTO t (v) VALUES (3), (4)";
    for (on_main, on_feat, next) in [
        ("ALTER TABLE t ADD COLUMN a INT", rows, "6"),
        (rows, "ALTER TABLE t ADD COLUMN a INT", "6"),
        (
            "ALTER TABLE t ADD COLUMN a INT",
            "ALTER TABLE t ADD COLUMN b INT",
            "4",
        ),
        ("ALTER SEQUENCE t_id_seq INCREMENT 2", rows, "7"),
    ] {
        let st = store();
        run(
            &mut sess(&st),
            "CREATE TABLE t (id SERIAL PRIMARY KEY, v INT)",
        );
        make_old(&st, "t", 4);
        st.create_branch("feat", "main").unwrap();
        let mut s = sess(&st);
        run(&mut s, on_main);
        run(&mut Session::new(st.clone(), "feat"), on_feat);
        assert!(merge(&st).is_empty(), "{on_main}, {on_feat}");
        assert_eq!(q(&mut s, "INSERT INTO t (v) VALUES (9) RETURNING id"), next);
    }
}

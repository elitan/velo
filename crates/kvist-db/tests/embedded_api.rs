//! The embedded API: sessions, transactions, branches, snapshots, time travel and reopening.

use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use kvist_db::{KvistDb, MergeStrategy, Session, SqlError, Value};
use kvist_store::StoreError;

fn seeded() -> KvistDb {
    let db = KvistDb::open_in_memory().unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'one')")
        .unwrap();
    db
}

/// The first column of the last statement, as text.
fn ask(session: &mut Session, sql: &str) -> Vec<String> {
    let results = session
        .execute_sql(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    let rows = &results.last().unwrap().rows;
    rows.iter().map(|row| row[0].to_string()).collect()
}

fn ids(db: &KvistDb, branch: &str) -> Vec<String> {
    let mut session = db.session_on(branch).unwrap();
    ask(&mut session, "SELECT id FROM t ORDER BY id")
}

fn code(result: Result<impl std::fmt::Debug, SqlError>) -> &'static str {
    match result.unwrap_err() {
        SqlError::Store(e) => panic!("not a SQL error: {e}"),
        e => e.sqlstate(),
    }
}

#[test]
fn an_open_transaction_is_gone_when_its_session_is_dropped() {
    let db = seeded();
    let mut session = db.session();
    session
        .execute_sql("BEGIN; INSERT INTO t VALUES (2, 'two'); UPDATE t SET v = 'x' WHERE id = 1")
        .unwrap();
    assert_eq!(ask(&mut session, "SELECT count(*) FROM t"), ["2"]);
    assert_eq!(ids(&db, "main"), ["1"], "not committed yet");
    drop(session);
    assert_eq!(ids(&db, "main"), ["1"]);

    // Its row locks went with it: a writer to the same row does not wait.
    let mut other = db.session();
    other.execute_sql("SET statement_timeout = 5000").unwrap();
    other
        .execute_sql("UPDATE t SET v = 'y' WHERE id = 1")
        .unwrap();
    assert_eq!(ask(&mut other, "SELECT v FROM t"), ["y"]);

    // `execute` uses a session of its own, so a transaction it leaves open is dropped too.
    db.execute("BEGIN; INSERT INTO t VALUES (3, 'three')")
        .unwrap();
    assert_eq!(ids(&db, "main"), ["1"]);
}

#[test]
fn several_statements_in_one_call_are_all_or_nothing() {
    let db = seeded();
    let failed = db.execute(
        "INSERT INTO t VALUES (2, 'two'); CREATE TABLE other (id INT); INSERT INTO t VALUES (1, 'dup')",
    );
    assert_eq!(code(failed), "23505");
    assert_eq!(ids(&db, "main"), ["1"]);
    assert_eq!(code(db.execute("SELECT * FROM other")), "42P01");

    // A typo in the last statement runs none of them.
    assert_eq!(
        code(db.execute("INSERT INTO t VALUES (2, 'two'); SELEKT 1")),
        "42601"
    );
    assert_eq!(ids(&db, "main"), ["1"]);
}

#[test]
fn a_failed_transaction_refuses_work_until_rollback() {
    let db = seeded();
    let mut session = db.session();
    session
        .execute_sql("BEGIN; INSERT INTO t VALUES (2, 'two')")
        .unwrap();
    session.execute_sql("SAVEPOINT s").unwrap();
    assert_eq!(code(session.execute_sql("SELECT 1/0")), "22012");
    assert_eq!(code(session.execute_sql("SELECT 1")), "25P02");
    session.execute_sql("ROLLBACK TO s").unwrap();
    assert_eq!(ask(&mut session, "SELECT count(*) FROM t"), ["2"]);
    assert_eq!(code(session.execute_sql("SELECT missing")), "42703");
    // Committing a failed transaction rolls it back.
    session.execute_sql("COMMIT").unwrap();
    assert_eq!(ids(&db, "main"), ["1"]);
}

#[test]
fn empty_sql_does_nothing() {
    let db = seeded();
    for sql in [
        "",
        "   \n\t",
        ";",
        ";;;",
        "-- nothing",
        "/* nothing */",
        "\u{feff}",
    ] {
        match db.execute(sql) {
            Ok(results) => assert!(results.iter().all(|r| r.rows.is_empty()), "{sql:?}"),
            Err(SqlError::Pg { code, .. }) => assert_eq!(code, "42601", "{sql:?}"),
            Err(e) => panic!("{sql:?}: {e}"),
        }
    }
    assert_eq!(ids(&db, "main"), ["1"]);
}

#[test]
fn branch_errors_say_what_is_wrong() {
    let db = seeded();
    let missing = |r: Result<(), StoreError>, name: &str| match r {
        Err(StoreError::BranchNotFound(b)) => assert_eq!(b, name),
        other => panic!("{other:?}"),
    };
    missing(db.session_on("nope").map(drop), "nope");
    missing(db.session_on("").map(drop), "");
    missing(db.create_branch("a", "nope").map(drop), "nope");
    missing(db.delete_branch("nope"), "nope");
    missing(db.create_snapshot("s", "nope").map(drop), "nope");
    missing(db.diff_branches("main", "nope").map(drop), "nope");
    assert!(matches!(
        db.execute_on("nope", "SELECT 1"),
        Err(SqlError::Store(StoreError::BranchNotFound(_)))
    ));
    assert!(matches!(
        db.merge_branch("nope", "main", MergeStrategy::AbortOnConflict),
        Err(SqlError::Store(StoreError::BranchNotFound(_)))
    ));
    assert!(matches!(
        db.create_branch("main", "main"),
        Err(StoreError::BranchAlreadyExists(_))
    ));
    assert!(matches!(
        db.delete_branch("main"),
        Err(StoreError::CannotDeleteDefaultBranch(_))
    ));
    assert!(matches!(
        db.restore_snapshot("nope", "main"),
        Err(StoreError::SnapshotNotFound(_))
    ));
    db.create_snapshot("s", "main").unwrap();
    assert!(matches!(
        db.create_snapshot("s", "main"),
        Err(StoreError::SnapshotAlreadyExists(_))
    ));
    missing(db.restore_snapshot("s", "nope").map(drop), "nope");
    assert_eq!(db.list_branches().len(), 1);
    assert_eq!(ids(&db, "main"), ["1"]);
}

#[test]
fn a_session_never_moves_to_a_new_branch_with_the_same_name() {
    let db = seeded();
    db.create_branch("a", "main").unwrap();
    let mut old = db.session_on("a").unwrap();
    old.execute_sql("INSERT INTO t VALUES (2, 'two')").unwrap();
    let mut in_tx = db.session_on("a").unwrap();
    in_tx
        .execute_sql("BEGIN; INSERT INTO t VALUES (3, 'three')")
        .unwrap();

    db.delete_branch("a").unwrap();
    old.execute_sql("SELECT * FROM t").unwrap_err();
    db.create_branch("a", "main").unwrap();
    old.execute_sql("SELECT * FROM t").unwrap_err();
    old.execute_sql("INSERT INTO t VALUES (4, 'four')")
        .unwrap_err();
    in_tx.execute_sql("COMMIT").unwrap_err();
    assert_eq!(ids(&db, "a"), ["1"]);
}

#[test]
fn a_merge_into_itself_changes_nothing() {
    let db = seeded();
    let report = db
        .merge_branch("main", "main", MergeStrategy::AbortOnConflict)
        .unwrap();
    assert_eq!(report.conflicts.len(), 0);
    assert_eq!(ids(&db, "main"), ["1"]);
    let (diff, _) = db.diff_branches("main", "main").unwrap();
    assert!(diff.is_empty());
}

#[test]
fn branches_and_snapshots_stay_apart() {
    let db = seeded();
    db.create_snapshot("before", "main").unwrap();
    db.create_branch("a", "main").unwrap();
    db.create_branch("b", "a").unwrap();
    db.execute_on(
        "a",
        "INSERT INTO t VALUES (2, 'two'); ALTER TABLE t ADD COLUMN extra INT",
    )
    .unwrap();
    db.execute_on("b", "DELETE FROM t").unwrap();
    db.execute("INSERT INTO t VALUES (3, 'three')").unwrap();
    assert_eq!(ids(&db, "main"), ["1", "3"]);
    assert_eq!(ids(&db, "a"), ["1", "2"]);
    assert!(ids(&db, "b").is_empty());
    assert_eq!(code(db.execute("SELECT extra FROM t")), "42703");

    // An open transaction must not undo a restore, and sees one state all the way.
    let mut reader = db.session();
    reader
        .execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ")
        .unwrap();
    assert_eq!(ask(&mut reader, "SELECT id FROM t ORDER BY id"), ["1", "3"]);
    db.restore_snapshot("before", "main").unwrap();
    assert_eq!(ask(&mut reader, "SELECT id FROM t ORDER BY id"), ["1", "3"]);
    reader.execute_sql("COMMIT").unwrap();
    assert_eq!(ask(&mut reader, "SELECT id FROM t ORDER BY id"), ["1"]);

    // The snapshot is still there for a second time, and on another branch.
    db.restore_snapshot("before", "b").unwrap();
    assert_eq!(ids(&db, "b"), ["1"]);
    assert_eq!(db.list_snapshots().len(), 1);
}

#[test]
fn time_travel_reads_old_commits_and_refuses_writes() {
    let db = seeded();
    let old = db.store().branch_head("main").unwrap();
    db.execute("UPDATE t SET v = 'new'; INSERT INTO t VALUES (2, 'two')")
        .unwrap();

    let mut session = db.session();
    session
        .execute_sql(&format!("SET kvist.as_of_commit = {}", old.0))
        .unwrap();
    assert_eq!(ask(&mut session, "SELECT v FROM t"), ["one"]);
    session
        .execute_sql("INSERT INTO t VALUES (9, 'past')")
        .unwrap_err();
    session.execute_sql("RESET kvist.as_of_commit").unwrap();
    assert_eq!(ask(&mut session, "SELECT count(*) FROM t"), ["2"]);

    for bad in ["-1", "999999999", "'x'", "9223372036854775807"] {
        let sql = format!("SET kvist.as_of_commit = {bad}");
        let failed =
            session.execute_sql(&sql).is_err() || session.execute_sql("SELECT * FROM t").is_err();
        assert!(failed, "{sql} must not be ignored");
        let _ = session.execute_sql("RESET kvist.as_of_commit");
    }
    assert_eq!(ask(&mut session, "SELECT count(*) FROM t"), ["2"]);

    // Before the database existed.
    let too_old = db.store().create_branch_at_time("old", "main", 1);
    assert!(
        matches!(too_old, Err(StoreError::BeforeHistory { .. })),
        "{too_old:?}"
    );
    assert!(db.session_on("old").is_err());
}

#[test]
fn everything_committed_is_there_after_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let long = "b".repeat(300);
    {
        let db = KvistDb::open(dir.path()).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'åäö 🦀')",
        )
        .unwrap();
        db.create_branch("grön/ö'\"; --", "main").unwrap();
        db.create_branch(&long, "main").unwrap();
        db.execute_on(&long, "INSERT INTO t VALUES (2, NULL)")
            .unwrap();
        db.create_snapshot("snäp", "main").unwrap();
        db.execute("DELETE FROM t").unwrap();
        // Lost: never committed.
        let mut open = db.session();
        open.execute_sql("BEGIN; INSERT INTO t VALUES (7, 'open')")
            .unwrap();
    }
    for checkpoint in [true, false] {
        let db = KvistDb::open(dir.path()).unwrap();
        assert_eq!(db.list_branches().len(), 3);
        assert!(ids(&db, "main").is_empty());
        assert_eq!(ids(&db, "grön/ö'\"; --"), ["1"]);
        assert_eq!(ids(&db, &long), ["1", "2"]);
        if checkpoint {
            db.checkpoint().unwrap();
            db.vacuum().unwrap();
        }
    }
    let db = KvistDb::open(dir.path()).unwrap();
    db.restore_snapshot("snäp", "main").unwrap();
    assert_eq!(
        ask(&mut db.session(), "SELECT v FROM t"),
        ["åäö 🦀".to_string()]
    );
}

#[test]
fn a_directory_opens_once_and_is_free_after_the_last_handle() {
    let dir = tempfile::tempdir().unwrap();
    let db = KvistDb::open(dir.path()).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
    let clone = db.clone();
    let session = db.session();
    let twice = KvistDb::open(dir.path());
    assert!(matches!(twice, Err(StoreError::Locked(_))));
    drop(twice);
    drop(db);
    assert!(clone.execute("INSERT INTO t VALUES (1)").is_ok());
    drop(clone);
    // A session keeps the database open by itself.
    assert!(matches!(
        KvistDb::open(dir.path()),
        Err(StoreError::Locked(_))
    ));
    drop(session);
    assert_eq!(ids(&KvistDb::open(dir.path()).unwrap(), "main"), ["1"]);

    let file = dir.path().join("a-file");
    std::fs::write(&file, "x").unwrap();
    assert!(KvistDb::open(&file).is_err());
}

#[test]
fn a_statement_timeout_stops_a_slow_query_and_keeps_the_session() {
    let db = seeded();
    let mut session = db.session();
    session.execute_sql("SET statement_timeout = 50").unwrap();
    let started = Instant::now();
    for sql in [
        "SELECT count(*) FROM generate_series(1, 3000) a, generate_series(1, 100000) b",
        // Every step takes a while, so that the limit on the number of steps is far away.
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n FROM r
         WHERE (SELECT count(*) FROM generate_series(1, 100000) g WHERE g > r.n) > 0)
         SELECT count(*) FROM r",
    ] {
        assert_eq!(code(session.execute_sql(sql)), "57014", "{sql}");
    }
    assert!(started.elapsed() < Duration::from_secs(15));
    assert_eq!(ask(&mut session, "SELECT 1"), ["1"]);
    // Waiting for a row lock counts too.
    let mut holder = db.session();
    holder
        .execute_sql("BEGIN; UPDATE t SET v = 'held'")
        .unwrap();
    assert_eq!(
        code(session.execute_sql("UPDATE t SET v = 'mine'")),
        "57014"
    );
    holder.execute_sql("ROLLBACK").unwrap();
    session.execute_sql("UPDATE t SET v = 'mine'").unwrap();
}

#[test]
fn threads_share_one_database() {
    const THREADS: i64 = 6;
    const EACH: i64 = 25;
    let db = KvistDb::open_in_memory().unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY); CREATE TABLE n (id INT PRIMARY KEY, c INT); INSERT INTO n VALUES (1, 0)")
        .unwrap();
    let start = Arc::new(Barrier::new(THREADS as usize));
    std::thread::scope(|scope| {
        for thread in 0..THREADS {
            let (db, start) = (db.clone(), Arc::clone(&start));
            scope.spawn(move || {
                start.wait();
                let mut session = db.session();
                for i in 0..EACH {
                    let id = thread * EACH + i;
                    session
                        .execute_sql(&format!("INSERT INTO t VALUES ({id})"))
                        .unwrap();
                    session
                        .execute_sql("UPDATE n SET c = c + 1 WHERE id = 1")
                        .unwrap();
                    let name = format!("b{thread}");
                    db.create_branch(&name, "main").unwrap();
                    db.execute_on(&name, "DELETE FROM t").unwrap();
                    db.delete_branch(&name).unwrap();
                }
            });
        }
    });
    let mut session = db.session();
    let total = (THREADS * EACH).to_string();
    assert_eq!(
        ask(&mut session, "SELECT count(*) FROM t"),
        [total.as_str()]
    );
    assert_eq!(ask(&mut session, "SELECT c FROM n"), [total]);
    assert_eq!(db.list_branches().len(), 1);
}

#[test]
fn values_come_back_with_their_types() {
    let db = KvistDb::open_in_memory().unwrap();
    let out = db
        .execute("SELECT 9223372036854775807, NULL, ''::text, '\\x00ff'::bytea, ARRAY[1,NULL], 'NaN'::float8")
        .unwrap();
    let row = &out[0].rows[0];
    assert_eq!(row[0], Value::Int64(i64::MAX));
    assert!(row[1].is_null());
    assert_eq!(row[2], Value::Text(String::new()));
    assert_eq!(row[3], Value::Bytea(vec![0, 255]));
    assert_eq!(row[4], Value::Array(vec![Value::Int64(1), Value::Null]));
    assert!(matches!(row[5], Value::Float64(f) if f.is_nan()));
}

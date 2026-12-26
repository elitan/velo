//! Savepoints undo exactly what came after them, and cost nothing when there are none.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use kvist_store::{KvistStore, SimIo, StoreConfig, SystemClock};

use super::*;

pub(super) fn store() -> KvistStore {
    KvistStore::open_with_io(
        Arc::new(SimIo::new()),
        Arc::new(SimIo::new()),
        Arc::new(SystemClock),
        StoreConfig::default(),
    )
    .unwrap()
}

fn sess(st: &KvistStore, setup: &str) -> Session {
    let mut s = Session::new(st.clone(), "main");
    run(&mut s, setup);
    s
}

pub(super) fn run(s: &mut Session, sql: &str) {
    s.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// `COPY`, with a part of its input per line after the first.
pub(super) fn copy(s: &mut Session, sql: &str, input: &str) -> SqlResult<u64> {
    let mut copy = s.begin_copy_in(&stmt(sql))?;
    let mut rows = 0;
    for line in input.lines() {
        copy.push(format!("{line}\n").as_bytes());
        rows += s.copy_rows(&mut copy)?;
    }
    copy.finish();
    Ok(rows + s.copy_rows(&mut copy)?)
}

/// Rows of the last statement, rendered as `a|b;c|d`, or its SQLSTATE.
fn q(s: &mut Session, sql: &str) -> String {
    if sql.starts_with("COPY")
        && let Some((sql, input)) = sql.split_once('\n')
    {
        return match copy(s, sql, input) {
            Ok(_) => String::new(),
            Err(e) => {
                // As the server does.
                s.fail_transaction();
                e.sqlstate().to_string()
            }
        };
    }
    match s.execute_sql(sql) {
        Ok(res) => (res.last().unwrap().rows.iter())
            .map(|r| r.iter().map(Value::to_string).collect::<Vec<_>>().join("|"))
            .collect::<Vec<_>>()
            .join(";"),
        Err(e) => e.sqlstate().to_string(),
    }
}

/// Run `(sql, expected)` pairs in one session.
fn check(s: &mut Session, steps: &[(&str, &str)]) {
    for (i, (sql, want)) in steps.iter().enumerate() {
        assert_eq!(q(s, sql), *want, "step {i}: {sql}");
    }
}

fn stmt(sql: &str) -> Statement {
    parse_sql(sql).unwrap().remove(0)
}

const T: &str = "CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 1), (2, 2)";
const ALL: &str = "SELECT * FROM t ORDER BY id";

#[test]
fn nested_savepoints() {
    let st = store();
    let mut s = sess(&st, T);
    check(
        &mut s,
        &[
            ("BEGIN; UPDATE t SET v = 10 WHERE id = 1; SAVEPOINT a", ""),
            ("UPDATE t SET v = 11 WHERE id = 1; SAVEPOINT b", ""),
            ("UPDATE t SET v = 12 WHERE id = 1; SAVEPOINT c", ""),
            (
                "DELETE FROM t WHERE id = 1; INSERT INTO t VALUES (3, 3)",
                "",
            ),
            ("ROLLBACK TO c", ""),
            (ALL, "1|12;2|2"),
            // A savepoint survives a rollback to it.
            (
                "UPDATE t SET v = 13 WHERE id = 1; DELETE FROM t WHERE id = 2",
                "",
            ),
            ("ROLLBACK TO c", ""),
            (ALL, "1|12;2|2"),
            ("ROLLBACK TO c", ""),
            (ALL, "1|12;2|2"),
            // Past a released savepoint, and past one that still exists.
            ("RELEASE c; DELETE FROM t WHERE id = 2; SAVEPOINT d", ""),
            ("INSERT INTO t VALUES (2, 22), (4, 4)", ""),
            ("ROLLBACK TO b", ""),
            (ALL, "1|11;2|2"),
            ("UPDATE t SET v = 14 WHERE id = 1; RELEASE b", ""),
            (ALL, "1|14;2|2"),
            ("ROLLBACK TO a", ""),
            (ALL, "1|10;2|2"),
            ("INSERT INTO t VALUES (5, 5); RELEASE a; COMMIT", ""),
        ],
    );
    assert_eq!(q(&mut sess(&st, ""), ALL), "1|10;2|2;5|5");
}

#[test]
fn savepoints_with_the_same_name() {
    let st = store();
    let mut s = sess(&st, T);
    check(
        &mut s,
        &[
            ("BEGIN; SAVEPOINT s; UPDATE t SET v = 10 WHERE id = 1", ""),
            ("SAVEPOINT s; UPDATE t SET v = 11 WHERE id = 1", ""),
            ("ROLLBACK TO s", ""),
            (ALL, "1|10;2|2"),
            // Releasing the newer one uncovers the older one.
            ("UPDATE t SET v = 12 WHERE id = 1; RELEASE s", ""),
            (ALL, "1|12;2|2"),
            ("ROLLBACK TO s", ""),
            (ALL, "1|1;2|2"),
            ("INSERT INTO t VALUES (3, 3); RELEASE s", ""),
            // The last savepoint is gone, and a new one starts from here.
            ("SAVEPOINT s; DELETE FROM t; ROLLBACK TO s; COMMIT", ""),
        ],
    );
    assert_eq!(q(&mut sess(&st, ""), ALL), "1|1;2|2;3|3");
}

#[test]
fn a_failed_statement_inside_a_savepoint() {
    let st = store();
    let mut s = sess(&st, T);
    check(
        &mut s,
        &[
            ("BEGIN; INSERT INTO t VALUES (3, 3); SAVEPOINT a", ""),
            ("UPDATE t SET v = v + 10", ""),
            ("INSERT INTO t VALUES (4, 4), (1, 0)", "23505"),
            (ALL, "25P02"),
            ("ROLLBACK TO a", ""),
            (ALL, "1|1;2|2;3|3"),
            // The first half of this statement is already in the transaction when the second fails.
            (
                "WITH x AS (INSERT INTO t VALUES (5, 5) RETURNING id)
                 UPDATE t SET v = 1 / (v - 1)",
                "22012",
            ),
            ("ROLLBACK TO a; RELEASE a", ""),
            (ALL, "1|1;2|2;3|3"),
            ("COMMIT", ""),
        ],
    );
    assert_eq!(q(&mut sess(&st, ""), ALL), "1|1;2|2;3|3");
}

/// A statement that lost a race takes back its own writes, then runs again. The savepoint must
/// see only what the last attempt did.
#[test]
fn a_retried_statement_inside_a_savepoint() {
    for last_attempt_fails in [false, true] {
        let st = store();
        let mut s = sess(&st, T);
        run(
            &mut s,
            "BEGIN; UPDATE t SET v = 10 WHERE id = 1; SAVEPOINT a",
        );
        run(&mut s, "UPDATE t SET v = 11 WHERE id = 1; SAVEPOINT b");
        let before = s.tx.as_ref().unwrap().overlay.clone();
        let mut attempts = 0;
        let res = s.run_statement(|s| {
            attempts += 1;
            if attempts < 3 {
                s.execute_inner(&stmt("UPDATE t SET v = 98 WHERE id = 1"), &[])?;
                s.execute_inner(&stmt("INSERT INTO t VALUES (8, 8)"), &[])?;
                s.execute_inner(&stmt("UPDATE t SET v = 99 WHERE id = 1"), &[])?;
                s.retry.set(true);
                return Err(SqlError::serialization_failure());
            }
            assert_eq!(s.tx.as_ref().unwrap().overlay, before);
            s.execute_inner(&stmt("UPDATE t SET v = 12 WHERE id = 1"), &[])?;
            s.execute_inner(&stmt("DELETE FROM t WHERE id = 2"), &[])?;
            match last_attempt_fails {
                true => Err(SqlError::serialization_failure()),
                false => Ok(()),
            }
        });
        assert_eq!((attempts, res.is_err()), (3, last_attempt_fails));
        if !last_attempt_fails {
            assert_eq!(q(&mut s, ALL), "1|12");
        }
        run(&mut s, "ROLLBACK TO b");
        assert_eq!(s.tx.as_ref().unwrap().overlay, before);
        assert_eq!(q(&mut s, ALL), "1|11;2|2");
        run(&mut s, "ROLLBACK TO a; COMMIT");
        assert_eq!(q(&mut sess(&st, ""), ALL), "1|10;2|2");
    }
}

#[test]
fn ddl_and_sequences_inside_savepoints() {
    let st = store();
    let mut s = sess(&st, T);
    check(
        &mut s,
        &[
            (
                "BEGIN; SAVEPOINT a; ALTER TABLE t ADD COLUMN w INT DEFAULT 7",
                "",
            ),
            (
                "CREATE TABLE n (id SERIAL PRIMARY KEY, x INT); SAVEPOINT b",
                "",
            ),
            (
                "INSERT INTO n (x) VALUES (1), (2); CREATE INDEX n_x ON n (x)",
                "",
            ),
            ("DROP TABLE t", ""),
            (ALL, "42P01"),
            ("ROLLBACK TO b", ""),
            (ALL, "1|1|7;2|2|7"),
            ("SELECT count(*) FROM n", "0"),
            (
                "CREATE INDEX n_x ON n (x); INSERT INTO n (x) VALUES (5)",
                "",
            ),
            ("SELECT x FROM n WHERE x = 5", "5"),
            ("RELEASE b; ROLLBACK TO a", ""),
            (ALL, "1|1;2|2"),
            ("SELECT * FROM n", "42P01"),
            (
                "ROLLBACK TO a; CREATE TABLE n (id SERIAL PRIMARY KEY, y TEXT)",
                "",
            ),
            ("INSERT INTO n (y) VALUES ('p'), ('q'); COMMIT", ""),
        ],
    );
    let mut other = sess(&st, "INSERT INTO n (y) VALUES ('r')");
    assert_eq!(q(&mut other, "SELECT * FROM n ORDER BY id"), "1|p;2|q;3|r");
    assert_eq!(q(&mut other, ALL), "1|1;2|2");
}

/// `ROLLBACK TO` undoes what defines a sequence, but not that values were handed out.
#[test]
fn sequences_inside_savepoints() {
    let st = store();
    let setup = "CREATE TABLE n (id SERIAL PRIMARY KEY, x INT); CREATE SEQUENCE q";
    let mut s = sess(&st, setup);
    check(
        &mut s,
        &[
            ("SELECT nextval('q')", "1"),
            ("BEGIN; SAVEPOINT a; SELECT nextval('q')", "2"),
            ("INSERT INTO n (x) VALUES (1), (2)", ""),
            ("ROLLBACK TO a; SELECT nextval('q')", "3"),
            ("SELECT currval('n_id_seq')", "2"),
            // A restart gives the sequence a new position, which goes away again.
            (
                "ALTER SEQUENCE q RESTART WITH 50; SELECT nextval('q')",
                "50",
            ),
            ("TRUNCATE n RESTART IDENTITY", ""),
            ("INSERT INTO n (x) VALUES (3) RETURNING id", "1"),
            ("ROLLBACK TO a; SELECT nextval('q')", "4"),
            ("INSERT INTO n (x) VALUES (4) RETURNING id", "3"),
            ("SAVEPOINT b; DROP SEQUENCE q; CREATE SEQUENCE q", ""),
            ("SELECT nextval('q')", "1"),
            ("CREATE SEQUENCE r; SELECT nextval('r')", "1"),
            ("ROLLBACK TO b; SELECT nextval('r')", "42P01"),
            ("ROLLBACK TO b; SELECT setval('q', 9)", "9"),
            ("ROLLBACK TO a; COMMIT", ""),
        ],
    );
    // Nothing was left to write, but the store still learns which values are used.
    assert_eq!(q(&mut sess(&st, ""), "SELECT * FROM n"), "");
    let saved = |s: &Session, name: &str| {
        let key = s.scope_physical_key(&s.find_sequence(name).unwrap().state_key());
        let raw = s.store.get("main", &key).unwrap().unwrap();
        kvist_store::SequenceState::decode(&raw).unwrap().last
    };
    assert_eq!((saved(&s, "q"), saved(&s, "n_id_seq")), (9, 3));
    // A sequence that was dropped and came back is saved with the rest of the commit.
    run(&mut s, "BEGIN; SAVEPOINT a; SELECT nextval('q')");
    run(&mut s, "DROP SEQUENCE q; ROLLBACK TO a");
    run(&mut s, "INSERT INTO n (x) VALUES (5); COMMIT");
    assert_eq!((saved(&s, "q"), saved(&s, "n_id_seq")), (10, 4));
}

/// `COPY` runs one statement per part of its input. All of them are undone, also if one fails.
#[test]
fn copy_inside_savepoints() {
    let st = store();
    let mut s = sess(&st, T);
    check(
        &mut s,
        &[
            ("BEGIN", ""),
            ("COPY t FROM STDIN\n3\t3\n4\t4", ""),
            ("SAVEPOINT a", ""),
            ("COPY t FROM STDIN\n5\t5\n6\t6", ""),
            ("SAVEPOINT b", ""),
            ("COPY t FROM STDIN\n7\t7\n8\t8\n1\t0", "23505"),
            (ALL, "25P02"),
            ("ROLLBACK TO b", ""),
            (ALL, "1|1;2|2;3|3;4|4;5|5;6|6"),
            ("COPY t FROM STDIN\n7\t7\n8\tx", "22P02"),
            ("ROLLBACK TO b", ""),
            ("COPY t FROM STDIN\n7\t7", ""),
            ("RELEASE b", ""),
            (ALL, "1|1;2|2;3|3;4|4;5|5;6|6;7|7"),
            ("ROLLBACK TO a", ""),
            ("COPY t FROM STDIN\n5\t0", ""),
            ("COMMIT", ""),
        ],
    );
    assert_eq!(q(&mut sess(&st, ""), ALL), "1|1;2|2;3|3;4|4;5|0");
}

/// `ROLLBACK TO` brings back the pinned commit, and the schemas that go with it.
#[test]
fn pinned_commits_inside_savepoints() {
    let st = store();
    let mut s = sess(&st, T);
    let pin = |local: &str| {
        let commit = s.last_commit_id.unwrap().0;
        format!("SET {local} kvist.as_of_commit = {commit}")
    };
    let (pin, pin_session) = (pin("LOCAL"), pin(""));
    run(
        &mut sess(&st, ""),
        "ALTER TABLE t ADD COLUMN w INT DEFAULT 7",
    );
    let (old, new) = ("1|1;2|2", "1|1|7;2|2|7");
    let latest = "SET LOCAL kvist.as_of_commit = latest";
    let versions = |s: &Session| {
        let ver = s.tx.as_ref().unwrap().cat_ver;
        assert!([NO_CATALOG_VERSION, s.catalog_version()].contains(&ver));
        (ver != NO_CATALOG_VERSION, s.is_as_of_pinned())
    };
    for level in ["READ COMMITTED", "REPEATABLE READ"] {
        run(&mut s, &format!("BEGIN ISOLATION LEVEL {level}"));
        check(
            &mut s,
            &[
                (ALL, new),
                ("SAVEPOINT a", ""),
                (&pin, ""),
                (ALL, old),
                ("SAVEPOINT b", ""),
                (latest, ""),
                ("INSERT INTO t VALUES (3, 3, 3)", ""),
                ("CREATE TABLE c (id INT REFERENCES t)", ""),
                ("INSERT INTO c VALUES (3)", ""),
                ("ROLLBACK TO b", ""),
                (ALL, old),
            ],
        );
        assert_eq!(versions(&s), (false, true));
        check(
            &mut s,
            &[
                ("INSERT INTO t VALUES (3, 3)", "25006"),
                ("ROLLBACK TO a", ""),
                (ALL, new),
            ],
        );
        assert_eq!(versions(&s), (true, false));
        check(
            &mut s,
            &[
                ("INSERT INTO t VALUES (3, 3, 3)", ""),
                (&pin, "25001"),
                // Nothing of the row is left, not even its lock, so the commit can change again.
                ("ROLLBACK TO a", ""),
                (&pin_session, ""),
                (ALL, old),
                ("ROLLBACK TO a", ""),
                ("DELETE FROM t WHERE id = 3", ""),
                ("COMMIT", ""),
                (ALL, new),
            ],
        );
    }
}

#[test]
fn settings_inside_savepoints() {
    let mut s = sess(&store(), "SET application_name = 'x'");
    let show = "SHOW application_name";
    check(
        &mut s,
        &[
            (
                "BEGIN; SAVEPOINT a; SET LOCAL application_name = 'local'",
                "",
            ),
            ("SAVEPOINT b; SET application_name = 'inner'", ""),
            ("ROLLBACK TO b", ""),
            (show, "local"),
            ("RELEASE b; ROLLBACK TO a", ""),
            (show, "x"),
            ("SET LOCAL application_name = 'y'; RELEASE a", ""),
            (show, "y"),
            // Undoing a plain `SET` brings back that the value ends with the transaction.
            ("SAVEPOINT a; SET application_name = 'z'; ROLLBACK TO a", ""),
            (show, "y"),
            ("COMMIT", ""),
            (show, "x"),
        ],
    );
}

/// `ROLLBACK TO` frees the rows locked since, also after a `RELEASE`, and only those.
#[test]
fn locks_inside_savepoints() {
    let st = store();
    let mut s = sess(&st, T);
    run(&mut s, "INSERT INTO t VALUES (3, 3), (4, 4), (5, 5)");
    let mut other = sess(&st, "");
    let mut free = || {
        q(
            &mut other,
            "SELECT id FROM t ORDER BY id FOR UPDATE SKIP LOCKED",
        )
    };
    run(
        &mut s,
        "BEGIN; UPDATE t SET v = 0 WHERE id = 1; SAVEPOINT a",
    );
    run(&mut s, "UPDATE t SET v = 0 WHERE id IN (1, 2); SAVEPOINT b");
    run(&mut s, "SELECT * FROM t WHERE id = 3 FOR UPDATE");
    assert_eq!(free(), "4;5");
    run(&mut s, "ROLLBACK TO b");
    assert_eq!(free(), "3;4;5");
    run(&mut s, "DELETE FROM t WHERE id = 4; RELEASE b");
    assert_eq!(free(), "3;5");
    // A failure frees them right away, because only a rollback can follow. What was locked before
    // the savepoint stays locked.
    assert_eq!(q(&mut s, "UPDATE t SET id = 1 WHERE id = 5"), "23505");
    assert_eq!(free(), "2;3;4;5");
    run(&mut s, "ROLLBACK TO a");
    assert_eq!(free(), "2;3;4;5");
    run(&mut s, "UPDATE t SET v = 0 WHERE id = 2; RELEASE a");
    assert_eq!(free(), "3;4;5");
    run(&mut s, "COMMIT");
    assert_eq!(free(), "1;2;3;4;5");
}

/// Reads count even if they were rolled back: the client has seen them.
#[test]
fn serializable_reads_survive_a_rollback_to_a_savepoint() {
    for (sql, want) in [
        ("SELECT v FROM t WHERE id = 1", "40001"),
        ("SELECT v FROM t WHERE id = 3", "ok"),
    ] {
        let st = store();
        let mut s = sess(&st, T);
        run(&mut s, "INSERT INTO t VALUES (3, 3)");
        run(&mut s, "BEGIN ISOLATION LEVEL SERIALIZABLE; SAVEPOINT a");
        run(&mut s, sql);
        run(&mut s, "ROLLBACK TO a; UPDATE t SET v = 0 WHERE id = 2");
        run(&mut sess(&st, ""), "UPDATE t SET v = 5 WHERE id = 1");
        let got = s.execute_sql("COMMIT");
        assert_eq!(got.map_or_else(|e| e.sqlstate(), |_| "ok"), want, "{sql}");
    }
}

#[test]
fn a_savepoint_remembers_only_what_changes_after_it() {
    let mut s = sess(&store(), T);
    let logged = |s: &Session| {
        let tx = s.tx.as_ref().unwrap();
        let undo: Vec<usize> = tx.savepoints.iter().map(|sp| sp.undo.len()).collect();
        (undo, tx.held_locks.log_len())
    };
    run(
        &mut s,
        "BEGIN; INSERT INTO t SELECT g, g FROM generate_series(10, 900) g",
    );
    run(&mut s, "UPDATE t SET v = 0 WHERE id = 1");
    assert_eq!(logged(&s), (vec![], None), "no savepoint, no log");
    assert!(s.statement.borrow().replaced.is_empty());

    run(&mut s, "SAVEPOINT a");
    assert_eq!(logged(&s), (vec![0], Some(0)));
    // At most two entries per key (it was added, then replaced), however often it changes and
    // however many savepoints are released.
    for i in 0..50 {
        run(
            &mut s,
            &format!("SAVEPOINT b; UPDATE t SET v = {i} WHERE id = 2"),
        );
        run(&mut s, "UPDATE t SET v = v + 1 WHERE id = 2");
        let undo = if i == 0 { vec![0, 2] } else { vec![2, 1] };
        assert_eq!(logged(&s), (undo, Some(1)));
        run(&mut s, "RELEASE b");
    }
    assert_eq!(logged(&s), (vec![2], Some(1)));
    run(&mut s, "ROLLBACK TO a");
    assert_eq!(logged(&s), (vec![0], Some(0)));
    run(&mut s, "UPDATE t SET v = 5 WHERE id = 2; RELEASE a");
    assert_eq!(logged(&s), (vec![], None));
    run(&mut s, "UPDATE t SET v = 6 WHERE id = 2");
    assert_eq!(logged(&s), (vec![], None));
}

/// What savepoints did before they had undo logs: copy everything.
struct Copied {
    name: String,
    overlay: OverlayMap,
    staged: usize,
    locks: HashSet<Vec<u8>>,
    local_settings: Vec<(String, Option<String>)>,
    rollback_settings_len: usize,
    track_reads: bool,
    read_only: bool,
    as_of_commit: Option<Option<CommitId>>,
}

/// A session whose savepoints are handled here instead of by the executor.
struct Reference {
    s: Session,
    savepoints: Vec<Copied>,
}

impl Reference {
    fn q(&mut self, sql: &str) -> String {
        let res = self.run(sql);
        // The session knows of no savepoint, so a failure made it release every lock. Those that
        // the last savepoint had stay.
        if self.s.tx_status_byte() == b'E'
            && let Some(sp) = self.savepoints.last()
        {
            for key in &sp.locks {
                if !self.s.holds_lock(key) {
                    let guard = self.s.locker().try_lock(key).unwrap();
                    self.s.adopt_lock(key, guard);
                }
            }
        }
        res
    }

    fn run(&mut self, sql: &str) -> String {
        let done = |r: SqlResult<()>| r.map_or_else(|e| e.sqlstate().into(), |()| String::new());
        let (verb, name) = sql.rsplit_once(' ').unwrap_or((sql, ""));
        let pos = (self.savepoints.iter()).rposition(|c| c.name.eq_ignore_ascii_case(name));
        match verb {
            "SAVEPOINT" => {
                if let Err(e) = self.s.check_not_aborted() {
                    return done(Err(e));
                }
                let tx = self.s.tx.as_mut().unwrap();
                self.savepoints.push(Copied {
                    name: name.into(),
                    overlay: tx.overlay.clone(),
                    staged: tx.staged.len(),
                    locks: tx.held_locks.guards().keys().cloned().collect(),
                    local_settings: tx.local_settings.clone(),
                    rollback_settings_len: tx.rollback_settings.len(),
                    track_reads: tx.track_reads,
                    read_only: tx.read_only,
                    as_of_commit: tx.as_of_commit,
                });
            }
            "RELEASE" => {
                if let Err(e) = self.s.check_not_aborted() {
                    return done(Err(e));
                }
                let Some(pos) = pos else {
                    self.s.fail_transaction();
                    return "3B001".into();
                };
                self.savepoints.truncate(pos);
            }
            "ROLLBACK TO" => {
                let Some(pos) = pos else {
                    self.s.fail_transaction();
                    return "3B001".into();
                };
                self.savepoints.truncate(pos + 1);
                let (sp, tx) = (&self.savepoints[pos], self.s.tx.as_mut().unwrap());
                tx.overlay = sp.overlay.clone();
                tx.staged.truncate(sp.staged);
                tx.held_locks.guards().retain(|k, _| sp.locks.contains(k));
                tx.local_settings = sp.local_settings.clone();
                tx.track_reads = sp.track_reads;
                tx.read_only = sp.read_only;
                let undo = tx.rollback_settings.split_off(sp.rollback_settings_len);
                tx.aborted = false;
                let moved = tx.as_of_commit != sp.as_of_commit;
                tx.as_of_commit = sp.as_of_commit;
                self.s.restore_setting_entries(undo);
                if moved {
                    let (snapshot, cat_ver) = self.s.open_read_snapshot().unwrap();
                    let tx = self.s.tx.as_mut().unwrap();
                    (tx.snapshot, tx.cat_ver) = (snapshot, cat_ver);
                }
            }
            _ => {
                let res = q(&mut self.s, sql);
                if self.s.tx.is_none() {
                    self.savepoints.clear();
                }
                return res;
            }
        }
        String::new()
    }
}

/// The state, and a commit to pin.
pub(super) struct Rng(pub u64, pub u64);

impl Rng {
    /// A number below `n` (splitmix64).
    pub fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % n
    }

    pub fn statement(&mut self) -> String {
        let (a, b, c) = (self.below(12), self.below(12), self.below(5));
        match self.below(32) {
            0..=2 => format!("INSERT INTO t (id, u, k) VALUES ({a}, {b}, {c})"),
            3 => format!("INSERT INTO t (id, u, k) VALUES ({a}, {b}, {c}), ({b}, {a}, {c})"),
            4..=6 => format!("UPDATE t SET k = {c}, v = v || 'x' WHERE id = {a}"),
            7 => format!("UPDATE t SET u = u + {c}, k = k + 1 WHERE id > {a}"),
            8 => format!("UPDATE t SET id = {b} WHERE id = {a}"),
            9 => format!("DELETE FROM t WHERE id = {a}"),
            10 => format!("DELETE FROM t WHERE k = {c}"),
            11 => format!(
                "INSERT INTO t (id, u) VALUES ({a}, {b}) ON CONFLICT (id) DO UPDATE SET k = {c}"
            ),
            12 => format!("INSERT INTO s (n) VALUES ({a}), ({b})"),
            13 => format!("INSERT INTO p VALUES ({a})"),
            14 | 15 => format!("INSERT INTO c VALUES ({a}, {b})"),
            16 => format!("DELETE FROM p WHERE id = {a}"),
            17 => format!("SELECT * FROM t WHERE id >= {a} ORDER BY id LIMIT 2 FOR UPDATE"),
            18 => format!(
                "WITH x AS (INSERT INTO s (n) VALUES ({a}) RETURNING n)
                 UPDATE t SET k = 6 / (id - {b}) WHERE u >= (SELECT min(n) FROM x)"
            ),
            19 => format!("ALTER TABLE t ADD COLUMN w{c} INT DEFAULT {a}"),
            20 => format!("ALTER TABLE t DROP COLUMN w{c}"),
            21 => format!("CREATE TABLE d{c} (id SERIAL PRIMARY KEY, x INT UNIQUE)"),
            22 => format!("DROP TABLE d{c}"),
            23 => format!("INSERT INTO d{c} (x) VALUES ({a})"),
            24 => match c {
                0 => "TRUNCATE s RESTART IDENTITY".into(),
                1 => "DROP INDEX t_k".into(),
                _ => "CREATE INDEX t_k ON t (k)".into(),
            },
            25 => match c {
                0 => "SET LOCAL kvist.track_reads = on".into(),
                1 => "SET LOCAL transaction_read_only = on".into(),
                2 => "SET LOCAL kvist.as_of_commit = latest".into(),
                3 => format!("SET LOCAL kvist.as_of_commit = {}", self.1),
                _ => format!("SET LOCAL application_name = 'l{a}'"),
            },
            26 => format!("SET application_name = 's{a}'"),
            27 => format!("COPY t (id, u, k) FROM STDIN\n{a}\t{b}\t{c}\n{b}\t{a}\t{c}"),
            28 => format!("COPY s (n) FROM STDIN\n{a}\n{b}"),
            29 => match c {
                0 => "CREATE SEQUENCE q".into(),
                1 => "DROP SEQUENCE q".into(),
                2 => format!("ALTER SEQUENCE q RESTART WITH {}", a + 1),
                3 => format!("ALTER SEQUENCE s_id_seq INCREMENT {}", b + 1),
                _ => format!("SELECT setval('q', {})", a + 1),
            },
            30 => "SELECT nextval('q'), nextval('s_id_seq')".into(),
            _ => "SELECT count(*), sum(k), sum(id) FROM t".into(),
        }
    }
}

/// Everything a savepoint could get wrong, except for its own bookkeeping.
fn assert_same(new: &mut Session, old: &mut Session, what: &str) {
    assert_eq!(new.settings, old.settings, "settings: {what}");
    assert_eq!(new.tx_status_byte(), old.tx_status_byte(), "status: {what}");
    let locked = |s: &Session| -> BTreeSet<Vec<u8>> {
        s.store
            .rows_locked_by_others(s.branch_id.unwrap(), 0)
            .into_iter()
            .collect()
    };
    assert_eq!(locked(new), locked(old), "row locks: {what}");
    let unsaved = |s: &Session| s.used_sequences.borrow().unsaved.clone();
    assert_eq!(unsaved(new), unsaved(old), "used sequences: {what}");
    // Two stores never share a version, so only compare what kind it is.
    let schemas = |s: &Session| {
        let ver = s.tx.as_ref()?.cat_ver;
        Some((ver == NO_CATALOG_VERSION, ver == s.catalog_version()))
    };
    assert_eq!(schemas(new), schemas(old), "catalog version: {what}");
    let (Some(new), Some(old)) = (&mut new.tx, &mut old.tx) else {
        let all = |s: &Session| s.store.read_branch("main").unwrap().kv_range(None, None);
        assert!(all(new).unwrap() == all(old).unwrap(), "data: {what}");
        return;
    };
    assert!(new.overlay == old.overlay, "pending writes: {what}");
    let modes = |tx: &TxState| (tx.track_reads, tx.read_only, tx.as_of_commit);
    assert_eq!(modes(new), modes(old), "modes: {what}");
    let commits = (new.snapshot.commit_id(), old.snapshot.commit_id());
    assert_eq!(commits.0, commits.1, "snapshot: {what}");
    assert_eq!(new.staged.len(), old.staged.len(), "write sets: {what}");
    assert_eq!(new.schema_deps, old.schema_deps, "schemas: {what}");
    assert_eq!(new.local_settings, old.local_settings, "SET LOCAL: {what}");
    assert_eq!(new.rollback_settings, old.rollback_settings, "SET: {what}");
    assert_eq!(new.read_keys, old.read_keys, "reads: {what}");
    assert_eq!(new.read_ranges, old.read_ranges, "range reads: {what}");
    let keys = |l: &mut LockSet| l.guards().keys().cloned().collect::<Vec<_>>();
    let (new, old) = (keys(&mut new.held_locks), keys(&mut old.held_locks));
    assert_eq!(new, old, "held locks: {what}");
}

/// Random transactions do the same as with savepoints that copy everything.
#[test]
fn savepoints_match_full_copies() {
    let setup = "CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE, k INT, v TEXT DEFAULT 'v');
         CREATE INDEX t_k ON t (k); CREATE TABLE s (id SERIAL PRIMARY KEY, n INT);
         CREATE SEQUENCE q;
         CREATE TABLE p (id INT PRIMARY KEY);
         CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p ON DELETE CASCADE);
         INSERT INTO t (id, u, k) VALUES (1, 1, 1), (2, 2, 2), (3, 3, 3);
         INSERT INTO p VALUES (1), (2), (3); INSERT INTO c VALUES (1, 1), (2, 2)";
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for seed in 0..100 {
        let (new_st, old_st) = (store(), store());
        let mut new = sess(&new_st, setup);
        let mut old = Reference {
            s: sess(&old_st, setup),
            savepoints: Vec::new(),
        };
        assert_eq!(new.last_commit_id, old.s.last_commit_id);
        let mut rng = Rng(seed, new.last_commit_id.unwrap().0);
        // Never waits: whoever holds a lock is on this very thread.
        let mut others = [&new_st, &old_st].map(|st| sess(st, "SET lock_timeout = '1ms'"));
        let mut log = String::new();
        for _ in 0..400 {
            let name = ["a", "b", "A", "c"][rng.below(4) as usize];
            // Mostly one that exists. Empty without savepoints.
            let open = match (old.savepoints.len() as u64, rng.below(10)) {
                (0, _) => String::new(),
                (_, 0) => name.to_string(),
                (n, _) => old.savepoints[rng.below(n) as usize].name.clone(),
            };
            let status = new.tx_status_byte();
            let sql = match (status, rng.below(24)) {
                (b'I', _) => {
                    let level = ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"];
                    format!("BEGIN ISOLATION LEVEL {}", level[rng.below(3) as usize])
                }
                (b'E', 0..=15) if open.is_empty() => "ROLLBACK".into(),
                (b'E', 0..=15) => format!("ROLLBACK TO {open}"),
                (_, 0..=3) => format!("SAVEPOINT {name}"),
                (_, 4) if !open.is_empty() => format!("ROLLBACK TO {open}"),
                (_, 5 | 6) if !open.is_empty() => format!("RELEASE {open}"),
                (_, 7) if rng.below(4) == 0 => "ROLLBACK".into(),
                (_, 7) => "COMMIT".into(),
                (_, 8) => {
                    let id = rng.below(12);
                    let sql = format!("UPDATE t SET v = v || 'o' WHERE id = {id}");
                    let [a, b] = others.each_mut().map(|s| q(s, &sql));
                    assert_eq!(a, b, "seed {seed}:\n{log}");
                    log += &format!("other session: {sql}\n");
                    continue;
                }
                _ => rng.statement(),
            };
            let (a, b) = (q(&mut new, &sql), old.q(&sql));
            log += &format!("{sql}\n");
            let what = format!("seed {seed}:\n{log}");
            assert_eq!(a, b, "result: {what}");
            assert_same(&mut new, &mut old.s, &what);
            let verb = sql.split(' ').take(2).collect::<Vec<_>>().join(" ");
            if status == b'T' {
                let failed = a.len() == 5 && a.starts_with(['2', '3', '4']);
                let result = if failed { &a } else { "ok" };
                *seen.entry(format!("{verb} {result}")).or_default() += 1;
            }
        }
    }
    // The interesting cases did happen.
    for case in [
        "ROLLBACK TO ok",
        "RELEASE a ok",
        "SAVEPOINT b ok",
        "COMMIT ok",
        "COMMIT 40001",
        "COPY t ok",
        "COPY t 23505",
        "COPY s ok",
        "ALTER SEQUENCE ok",
        "SET LOCAL ok",
    ] {
        assert!(
            seen.get(case).is_some_and(|n| *n >= 20),
            "{case}: {seen:#?}"
        );
    }
}

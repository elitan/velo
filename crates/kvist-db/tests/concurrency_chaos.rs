//! Transactions, locks and branches under concurrency.
//!
//! The first tests interleave the statements of several sessions on one thread, in an order that
//! only depends on the seed. The others use real threads and connections. For a longer run:
//! `KVIST_CHAOS_SEEDS=5000 cargo test -p kvist-db --test concurrency_chaos`

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvist_db::{BranchBackend, KvistDb, KvistDbManager};
use kvist_sql::{Session, Value};
use rand::prelude::*;
use rand::rngs::StdRng;
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

/// Seeds for the tests on one thread: `KVIST_CHAOS_SEEDS` of them, from `KVIST_CHAOS_SEED` on.
fn seeds() -> std::ops::Range<u64> {
    let number = |var: &str, or| std::env::var(var).map_or(or, |n| n.parse().unwrap());
    let first = number("KVIST_CHAOS_SEED", 0);
    first..first + number("KVIST_CHAOS_SEEDS", 60)
}

type Rows = Vec<Vec<Value>>;

fn try_run(s: &mut Session, sql: &str) -> Result<Rows, String> {
    match s.execute_sql(sql) {
        Ok(mut results) => Ok(results.pop().map(|r| r.rows).unwrap_or_default()),
        Err(e) => Err(e.sqlstate().to_string()),
    }
}

fn run(s: &mut Session, sql: &str) -> Rows {
    try_run(s, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn setup(db: &KvistDb) {
    run(
        &mut db.session(),
        "CREATE TABLE a (id INT PRIMARY KEY, v INT, g INT); CREATE INDEX a_g ON a (g);
         INSERT INTO a VALUES (0, 0, 0), (1, 1, 1), (2, 2, 0), (3, 3, 1)",
    );
}

/// The whole table.
fn table(s: &mut Session) -> BTreeMap<i64, Vec<Value>> {
    let rows = run(s, "SELECT id, v, g FROM a ORDER BY id");
    (rows.into_iter())
        .map(|r| (r[0].as_i64().unwrap().unwrap(), r))
        .collect()
}

/// A statement whose result or effect depends on what other transactions do.
fn statement(rng: &mut StdRng) -> String {
    let mut n = |max: i32| rng.random_range(0..max);
    let (id, other, g) = (n(7), n(7), n(3));
    match n(16) {
        0 => format!("SELECT v, g FROM a WHERE id = {id}"),
        1 => format!("SELECT id, v FROM a WHERE g = {g} ORDER BY id"),
        2 => format!("SELECT count(*), sum(v) FROM a WHERE id > {id}"),
        3 => "SELECT sum(v) FROM a".into(),
        4 => format!("SELECT id FROM a WHERE v = {g} ORDER BY id LIMIT 1"),
        5 => format!("UPDATE a SET v = v + 1 WHERE id = {id} RETURNING v"),
        6 => format!("UPDATE a SET v = v + 1 WHERE g = {g} RETURNING id, v"),
        7 => format!("UPDATE a SET v = (SELECT sum(v) FROM a WHERE g = {g}) WHERE id = {id}"),
        8 => format!("UPDATE a SET g = {g} WHERE id = {id}"),
        9 => format!("UPDATE a SET g = {g} WHERE v = {other} RETURNING id"),
        10 => format!("DELETE FROM a WHERE id = {id} RETURNING v"),
        11 => format!("DELETE FROM a WHERE g = {g} AND v > {other} RETURNING id"),
        12 => format!("INSERT INTO a SELECT {id}, count(*), {g} FROM a WHERE g = {g}"),
        13 => format!("INSERT INTO a VALUES ({id}, {other}, {g}) ON CONFLICT DO NOTHING"),
        14 => format!(
            "INSERT INTO a VALUES ({id}, 1, {g}) ON CONFLICT (id) DO UPDATE SET v = a.v + 1 RETURNING v"
        ),
        _ => format!("INSERT INTO a SELECT max(id) + 1, {other}, {g} FROM a RETURNING id"),
    }
}

/// What a transaction did and saw.
type Transcript = Vec<(String, Rows)>;

/// Is there an order in which the transactions, one after the other, see the same and leave the
/// same table?
fn find_serial_order(
    s: &mut Session,
    left: &mut Vec<Transcript>,
    end: &BTreeMap<i64, Vec<Value>>,
    order: &mut Vec<usize>,
) -> bool {
    if left.iter().all(Vec::is_empty) {
        return table(s) == *end;
    }
    let name = format!("s{}", order.len());
    for i in 0..left.len() {
        if left[i].is_empty() {
            continue;
        }
        let tx = std::mem::take(&mut left[i]);
        run(s, &format!("SAVEPOINT {name}"));
        order.push(i);
        let fits = tx
            .iter()
            .all(|(sql, rows)| try_run(s, sql).as_ref() == Ok(rows));
        if fits && find_serial_order(s, left, end, order) {
            return true;
        }
        run(s, &format!("ROLLBACK TO {name}"));
        order.pop();
        left[i] = tx;
    }
    false
}

#[test]
fn serializable_transactions_have_a_serial_order() {
    let mut committed = 0;
    let mut aborted = 0;
    for seed in seeds() {
        let mut rng = StdRng::seed_from_u64(seed);
        let db = KvistDb::open_in_memory().unwrap();
        setup(&db);
        let mut sessions: Vec<Session> = (0..3).map(|_| db.session()).collect();
        let mut running: Vec<Option<Transcript>> = vec![None; 3];
        let mut done: Vec<Transcript> = Vec::new();
        let mut log = Vec::new();
        for _ in 0..rng.random_range(12..30) {
            let who = rng.random_range(0..3);
            let s = &mut sessions[who];
            let Some(tx) = &mut running[who] else {
                if done.len() < 6 {
                    run(s, "BEGIN ISOLATION LEVEL SERIALIZABLE");
                    running[who] = Some(Vec::new());
                    log.push(format!("{who}: BEGIN"));
                }
                continue;
            };
            if tx.len() >= 2 && rng.random_bool(0.4) {
                let res = try_run(s, "COMMIT");
                log.push(format!("{who}: COMMIT {res:?}"));
                match res {
                    Ok(_) => done.extend(running[who].take()),
                    Err(code) => {
                        assert_eq!(code, "40001", "seed {seed}\n{}", log.join("\n"));
                        aborted += 1;
                        running[who] = None;
                    }
                }
                continue;
            }
            let sql = statement(&mut rng);
            let res = try_run(s, &sql);
            log.push(format!("{who}: {sql} {res:?}"));
            match res {
                Ok(rows) => tx.push((sql, rows)),
                Err(code) => {
                    assert!(matches!(&*code, "23505" | "40001"), "seed {seed}: {code}");
                    run(s, "ROLLBACK");
                    running[who] = None;
                }
            }
        }
        done.retain(|tx| !tx.is_empty());
        committed += done.len();
        let end = table(&mut db.session());
        let fresh = KvistDb::open_in_memory().unwrap();
        setup(&fresh);
        let mut replay = fresh.session();
        run(&mut replay, "BEGIN");
        assert!(
            find_serial_order(&mut replay, &mut done, &end, &mut Vec::new()),
            "seed {seed} is not serializable; end {end:?}\n{}",
            log.join("\n")
        );
    }
    // Neither everything nor nothing gets through.
    assert!(
        committed > aborted / 4 && aborted > committed / 20,
        "{committed} {aborted}"
    );
}

/// A session on a branch, and the table as it was when that began.
type Twin = (Session, BTreeMap<i64, Vec<Value>>);

/// A transaction must see its snapshot and its own changes, which is what the same statements see
/// on a branch made at that moment. Only one of two transactions that change a row may commit.
#[test]
fn repeatable_read_is_the_same_as_a_branch() {
    for seed in seeds() {
        let mut rng = StdRng::seed_from_u64(seed);
        let db = KvistDb::open_in_memory().unwrap();
        setup(&db);
        let mut main = db.session();
        let mut sessions: Vec<Session> = (0..3).map(|_| db.session()).collect();
        let mut twins: Vec<Option<Twin>> = vec![None, None, None];
        let mut log = Vec::new();
        for step in 0..40 {
            let who = rng.random_range(0..3);
            let s = &mut sessions[who];
            let Some((twin, start)) = &mut twins[who] else {
                run(s, "BEGIN ISOLATION LEVEL REPEATABLE READ");
                let name = format!("twin{step}");
                db.create_branch(&name, "main").unwrap();
                twins[who] = Some((db.session_on(&name).unwrap(), table(&mut main)));
                log.push(format!("{who}: BEGIN"));
                continue;
            };
            if rng.random_bool(0.2) {
                let (before, own) = (table(&mut main), table(twin));
                let res = try_run(s, "COMMIT").map(|_| ());
                log.push(format!("{who}: COMMIT {res:?}"));
                let after = table(&mut main);
                let mut want = before.clone();
                let mut conflict = false;
                let ids: Vec<i64> = start.keys().chain(own.keys()).copied().collect();
                for id in ids {
                    if start.get(&id) != own.get(&id) {
                        conflict |= before.get(&id) != start.get(&id);
                        match own.get(&id) {
                            Some(row) => want.insert(id, row.clone()),
                            None => want.remove(&id),
                        };
                    }
                }
                let log = log.join("\n");
                match res {
                    Ok(()) => {
                        assert!(!conflict, "seed {seed}: lost update\n{log}");
                        assert_eq!(after, want, "seed {seed}\n{log}");
                    }
                    Err(code) => {
                        assert_eq!(code, "40001", "seed {seed}\n{log}");
                        assert_eq!(after, before, "seed {seed}\n{log}");
                    }
                }
                twins[who] = None;
                continue;
            }
            let sql = statement(&mut rng);
            let savepoint = rng.random_bool(0.3);
            if savepoint {
                run(s, "SAVEPOINT x");
                run(twin, "BEGIN");
            }
            let (got, want) = (try_run(s, &sql), try_run(twin, &sql));
            log.push(format!("{who}: {sql} {got:?}"));
            assert_eq!(got, want, "seed {seed}\n{}", log.join("\n"));
            if savepoint {
                let undo = got.is_err() || rng.random_bool(0.5);
                log.push(format!("{who}: undo {undo}"));
                run(s, if undo { "ROLLBACK TO x" } else { "RELEASE x" });
                run(twin, if undo { "ROLLBACK" } else { "COMMIT" });
            } else if got.is_err() {
                run(s, "ROLLBACK");
                twins[who] = None;
            }
        }
    }
}

/// A statement that takes this long hangs: no lock here is held for longer than a moment.
const TOO_LONG: &str = "SET statement_timeout = '20s'";

fn ok(s: &mut Session, sql: &str) {
    run(s, sql);
}

/// Run `f(i)` on `n` threads at once and pass their panics on.
fn on_threads(n: u64, f: impl Fn(u64) + Sync) {
    std::thread::scope(|scope| {
        for i in 0..n {
            let f = &f;
            scope.spawn(move || f(i));
        }
    });
}

/// Nobody holds a lock on a row any more.
fn assert_no_locks(db: &KvistDb, branch: &str) {
    let id = db.store().branch_id(branch).unwrap();
    assert_eq!(
        db.store().rows_locked_by_others(id, 0),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn transfers_keep_the_total() {
    const ACCOUNTS: i32 = 6;
    let db = KvistDb::open_in_memory().unwrap();
    let s = &mut db.session();
    ok(
        s,
        "CREATE TABLE acc (id INT PRIMARY KEY, v INT NOT NULL CHECK (v >= 0))",
    );
    ok(
        s,
        "CREATE TABLE log (id INT PRIMARY KEY, src INT REFERENCES acc, dst INT REFERENCES acc, n INT)",
    );
    ok(
        s,
        "INSERT INTO acc SELECT i, 100 FROM generate_series(1, 6) i",
    );

    // Move money, and write a log line whose id is often taken already.
    let transfer = |s: &mut Session, rng: &mut StdRng, log_id: i32| -> Result<(), String> {
        let (src, dst) = (
            rng.random_range(1..=ACCOUNTS),
            rng.random_range(1..=ACCOUNTS),
        );
        let n = rng.random_range(1..40);
        let how = rng.random_range(0..4);
        let level = [
            "READ COMMITTED",
            "READ COMMITTED",
            "REPEATABLE READ",
            "SERIALIZABLE",
        ][how];
        try_run(s, &format!("BEGIN ISOLATION LEVEL {level}"))?;
        if how == 0 {
            // Computed on the server: needs no lock beforehand.
            try_run(s, &format!("UPDATE acc SET v = v - {n} WHERE id = {src}"))?;
            try_run(s, &format!("UPDATE acc SET v = v + {n} WHERE id = {dst}"))?;
        } else {
            let lock = if how == 1 { "FOR UPDATE" } else { "" };
            for (id, n) in [(src, -n), (dst, n)] {
                let v = try_run(s, &format!("SELECT v FROM acc WHERE id = {id} {lock}"))?;
                let v = v[0][0].as_i64().unwrap().unwrap() + i64::from(n);
                try_run(s, &format!("UPDATE acc SET v = {v} WHERE id = {id}"))?;
            }
        }
        try_run(s, "SAVEPOINT log")?;
        let mut logged = false;
        for id in [log_id, log_id * 100 + rng.random_range(0..1_000_000)] {
            let sql = format!("INSERT INTO log VALUES ({id}, {src}, {dst}, {n})");
            match try_run(s, &sql) {
                Err(e) if e == "23505" => try_run(s, "ROLLBACK TO log")?,
                res => {
                    res?;
                    logged = true;
                    break;
                }
            };
        }
        if !logged {
            // Both ids are taken. Without a log line, the money must not move.
            return Err("23505".into());
        }
        if rng.random_bool(0.1) {
            return Err("changed my mind".into());
        }
        try_run(s, "COMMIT").map(|_| ())
    };
    on_threads(6, |t| {
        let mut rng = StdRng::seed_from_u64(t);
        let s = &mut db.session();
        ok(s, TOO_LONG);
        for i in 0..60 {
            if let Err(e) = transfer(s, &mut rng, i) {
                let expected = ["40001", "40P01", "23514", "23505", "changed my mind"];
                assert!(expected.contains(&e.as_str()), "{e}");
                ok(s, "ROLLBACK");
            }
        }
    });

    assert_no_locks(&db, "main");
    assert_eq!(
        run(s, "SELECT sum(v) FROM acc")[0][0].as_i64().unwrap(),
        Some(600)
    );
    // Every balance is the sum of the log.
    let wrong = "SELECT id FROM acc WHERE v <> 100
        + (SELECT coalesce(sum(n), 0) FROM log WHERE dst = acc.id)
        - (SELECT coalesce(sum(n), 0) FROM log WHERE src = acc.id)";
    assert_eq!(run(s, wrong), Rows::new());
    assert!(
        run(s, "SELECT count(*) FROM log")[0][0]
            .as_i64()
            .unwrap()
            .unwrap()
            > 60
    );
}

#[test]
fn a_queue_hands_out_every_job_once() {
    const JOBS: usize = 150;
    let db = KvistDb::open_in_memory().unwrap();
    let s = &mut db.session();
    ok(
        s,
        "CREATE TABLE jobs (id INT PRIMARY KEY, state TEXT NOT NULL DEFAULT 'new')",
    );
    ok(s, "CREATE INDEX ON jobs (state)");
    ok(
        s,
        &format!("INSERT INTO jobs SELECT i FROM generate_series(1, {JOBS}) i"),
    );
    let done = Mutex::new(Vec::new());
    on_threads(5, |t| {
        let mut rng = StdRng::seed_from_u64(t);
        let s = &mut db.session();
        ok(s, TOO_LONG);
        loop {
            ok(s, "BEGIN");
            let job = run(
                s,
                "UPDATE jobs SET state = 'done' WHERE id = (SELECT id FROM jobs WHERE state = 'new'
                 ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED) RETURNING id",
            );
            let Some(id) = job.first().map(|r| r[0].as_i64().unwrap().unwrap()) else {
                ok(s, "ROLLBACK");
                if run(s, "SELECT 1 FROM jobs WHERE state = 'new' LIMIT 1").is_empty() {
                    return;
                }
                continue;
            };
            // Someone else's job is locked, not gone.
            let other = format!(
                "SELECT id FROM jobs WHERE id = {} FOR UPDATE NOWAIT",
                id % 150 + 1
            );
            ok(s, "SAVEPOINT a");
            if let Err(e) = try_run(s, &other) {
                assert_eq!(e, "55P03");
                ok(s, "ROLLBACK TO a");
            }
            if rng.random_bool(0.2) {
                ok(s, "ROLLBACK");
                continue;
            }
            ok(s, "COMMIT");
            done.lock().unwrap().push(id);
        }
    });
    let mut done = done.into_inner().unwrap();
    done.sort();
    assert_eq!(done, (1..=JOBS as i64).collect::<Vec<_>>());
    assert_no_locks(&db, "main");
}

#[test]
fn every_deadlock_is_resolved_at_once() {
    let db = KvistDb::open_in_memory().unwrap();
    setup(&db);
    let deadlocks = AtomicUsize::new(0);
    on_threads(5, |t| {
        let mut rng = StdRng::seed_from_u64(t);
        let s = &mut db.session();
        ok(s, TOO_LONG);
        for _ in 0..25 {
            ok(s, "BEGIN");
            for _ in 0..3 {
                let id = rng.random_range(0..4);
                let sql = match rng.random_range(0..4) {
                    0 => format!("SELECT * FROM a WHERE id = {id} FOR UPDATE"),
                    1 => format!("SELECT pg_advisory_xact_lock({id})"),
                    2 => format!("SELECT pg_advisory_xact_lock(1, {id})"),
                    _ => format!("UPDATE a SET v = v + 1 WHERE id = {id}"),
                };
                if let Err(e) = try_run(s, &sql) {
                    assert_eq!(e, "40P01", "{sql}");
                    deadlocks.fetch_add(1, Relaxed);
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            ok(s, "ROLLBACK");
        }
    });
    assert!(deadlocks.into_inner() > 0);
    assert_no_locks(&db, "main");
    let s = &mut db.session();
    for id in 0..4 {
        for lock in [format!("{id}"), format!("1, {id}")] {
            let free = run(s, &format!("SELECT pg_try_advisory_lock({lock})"));
            assert_eq!(free, [[Value::Bool(true)]], "{lock}");
        }
    }
}

/// A failed transaction gives up its locks before the client says ROLLBACK, but not those from
/// before the savepoint it can still go back to.
#[test]
fn a_failed_transaction_releases_its_locks() {
    let db = KvistDb::open_in_memory().unwrap();
    setup(&db);
    let (a, b) = (&mut db.session(), &mut db.session());
    ok(b, "SET lock_timeout = '1ms'");
    let locked = |b: &mut Session| -> Vec<bool> {
        let sql = |id| format!("SELECT * FROM a WHERE id = {id} FOR UPDATE NOWAIT");
        let mut locked: Vec<_> = (0..3).map(|id| try_run(b, &sql(id)).is_err()).collect();
        let free = run(b, "SELECT pg_try_advisory_xact_lock(7)");
        locked.push(free == [[Value::Bool(false)]]);
        locked
    };
    ok(
        a,
        "BEGIN; UPDATE a SET v = 9 WHERE id = 0; SAVEPOINT x; UPDATE a SET v = 9 WHERE id = 1",
    );
    ok(
        a,
        "SAVEPOINT y; SELECT * FROM a WHERE id = 2 FOR UPDATE; SELECT pg_advisory_xact_lock(7)",
    );
    assert_eq!(locked(b), [true, true, true, true]);
    assert_eq!(try_run(a, "SELECT 1/0"), Err("22012".into()));
    assert_eq!(locked(b), [true, true, false, false]);
    ok(a, "ROLLBACK TO x");
    assert_eq!(locked(b), [true, false, false, false]);
    assert_eq!(try_run(a, "RELEASE y"), Err("3B001".into()));
    ok(
        a,
        "ROLLBACK; BEGIN; UPDATE a SET v = 9 WHERE id = 0; SELECT pg_advisory_xact_lock(7)",
    );
    assert_eq!(locked(b), [true, false, false, true]);
    assert_eq!(try_run(a, "ROLLBACK TO x"), Err("3B001".into()));
    assert_eq!(locked(b), [false; 4]);
    ok(a, "ROLLBACK");
    assert_eq!(run(a, "SELECT v FROM a WHERE id = 0"), [[Value::Int64(0)]]);
}

/// Locks belong to one branch, and not to the next one of the same name either.
#[test]
fn locks_do_not_cross_branches() {
    let db = KvistDb::open_in_memory().unwrap();
    setup(&db);
    let take = "SELECT pg_advisory_lock(1); BEGIN; SELECT pg_advisory_xact_lock(2); UPDATE a SET v = 5 WHERE id = 1";
    let main = &mut db.session();
    ok(main, take);
    db.create_branch("b", "main").unwrap();
    let old = &mut db.session_on("b").unwrap();
    ok(old, "SET lock_timeout = '100ms'");
    ok(old, take);
    db.delete_branch("b").unwrap();
    db.create_branch("b", "main").unwrap();
    let new = &mut db.session_on("b").unwrap();
    ok(new, "SET lock_timeout = '100ms'");
    ok(new, take);
    ok(new, "COMMIT");
    assert!(try_run(old, "COMMIT").is_err());
    ok(main, "COMMIT");
    assert_eq!(
        run(new, "SELECT v FROM a WHERE id = 1"),
        [[Value::Int64(5)]]
    );
}

/// Whoever waits for a lock on a deleted branch stops waiting.
#[test]
fn deleting_a_branch_ends_lock_waits() {
    let db = KvistDb::open_in_memory().unwrap();
    setup(&db);
    for wait in [
        "UPDATE a SET v = 1 WHERE id = 1",
        "SELECT pg_advisory_lock(1)",
    ] {
        db.create_branch("b", "main").unwrap();
        let holder = &mut db.session_on("b").unwrap();
        ok(
            holder,
            "BEGIN; UPDATE a SET v = 5 WHERE id = 1; SELECT pg_advisory_lock(1)",
        );
        let mut waiter = db.session_on("b").unwrap();
        // Not in the thread: it may only start after the branch is gone.
        ok(&mut waiter, TOO_LONG);
        std::thread::scope(|scope| {
            let waiter = scope.spawn(move || {
                let res = try_run(&mut waiter, wait);
                assert!(res.is_err());
                assert_ne!(res, Err("57014".into()), "{wait}");
            });
            std::thread::sleep(Duration::from_millis(50));
            db.delete_branch("b").unwrap();
            waiter.join().unwrap();
        });
    }
}

/// Counts panics anywhere in the process: those in tasks of the server are easy to miss.
fn panics() -> &'static AtomicUsize {
    static PANICS: AtomicUsize = AtomicUsize::new(0);
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let old = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            PANICS.fetch_add(1, Relaxed);
            old(info);
        }));
    });
    &PANICS
}

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("kvist-chaos-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Nothing here may take longer: a hanging connection fails the test.
async fn soon<T>(what: &str, f: impl Future<Output = T>) -> T {
    let limit = Duration::from_secs(20);
    (tokio::time::timeout(limit, f).await).unwrap_or_else(|_| panic!("{what} hangs"))
}

/// The error is the code of the answer.
async fn connect(branch: &BranchBackend, slug: &str, password: &str) -> Result<Client, String> {
    let stream = branch.connect().map_err(|_| "not running")?;
    let mut config = tokio_postgres::Config::new();
    config
        .user(format!("postgres@{slug}"))
        .password(password)
        .dbname("postgres");
    let (client, conn) = soon("connect", config.connect_raw(stream, NoTls))
        .await
        .map_err(|e| code(&e))?;
    tokio::spawn(conn);
    Ok(client)
}

fn code(e: &tokio_postgres::Error) -> String {
    match e.code() {
        Some(code) => code.code().into(),
        None if e.is_closed() => "closed".into(),
        None => format!("{e:?}"),
    }
}

/// Move money between accounts, slowly, and check what the branch looks like. Returns once the
/// connection is gone, with the reason.
async fn bank_client(
    client: Client,
    tags: [String; 2],
    seed: u64,
    stop: Arc<AtomicBool>,
) -> String {
    let mut rng = StdRng::seed_from_u64(seed);
    while !stop.load(Relaxed) {
        let mut statements = vec!["BEGIN".to_string()];
        for n in [-5, 5] {
            let id = rng.random_range(1..=6);
            statements.push(match rng.random_bool(0.5) {
                true => format!("UPDATE acc SET v = v + {n} WHERE id = {id}"),
                false => format!("UPDATE acc SET v = v + {n} WHERE id = {id} AND id > 0"),
            });
        }
        statements.push("SELECT (SELECT sum(v) FROM acc)::text, (SELECT name FROM tag)".into());
        statements.push(["COMMIT", "COMMIT", "ROLLBACK"][rng.random_range(0..3)].into());
        for sql in statements {
            let rows = match soon(&sql, client.simple_query(&sql)).await {
                Ok(rows) => rows,
                Err(e) => match code(&e).as_str() {
                    "40001" | "40P01" => {
                        if let Err(e) = soon("ROLLBACK", client.batch_execute("ROLLBACK")).await {
                            return code(&e);
                        }
                        break;
                    }
                    other => return other.into(),
                },
            };
            if let Some(SimpleQueryMessage::Row(row)) = rows
                .iter()
                .find(|m| matches!(m, SimpleQueryMessage::Row(_)))
            {
                assert_eq!(row.get(0), Some("600"), "{tags:?}");
                assert!(
                    tags.iter().any(|t| Some(t.as_str()) == row.get(1)),
                    "{tags:?} {:?}",
                    row.get(1)
                );
            }
            tokio::time::sleep(Duration::from_micros(rng.random_range(0..800))).await;
        }
    }
    "stopped".into()
}

/// Branches are created, reset, get new passwords, and are deleted while clients use them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn branches_change_under_their_clients() {
    let panicked = panics().load(Relaxed);
    let dir = TempDir::new("branches");
    let mgr = Arc::new(KvistDbManager::new(&dir.0).unwrap().with_auth_enabled(true));
    let root = mgr.create_root_branch("p", "root").await.unwrap();
    let main = mgr.backend("root").unwrap();
    let main = connect(&main, "main", root.password.as_ref().unwrap())
        .await
        .unwrap();
    main.batch_execute(
        "CREATE TABLE acc (id INT PRIMARY KEY, v INT NOT NULL); CREATE TABLE tag (name TEXT);
         INSERT INTO acc SELECT i, 100 FROM generate_series(1, 6) i; INSERT INTO tag VALUES ('main')",
    )
    .await
    .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let on_main = tokio::spawn(bank_client(
        main,
        ["main".into(), "main".into()],
        0,
        stop.clone(),
    ));

    // Most of the time goes into hashing passwords.
    let generations = if seeds().end > 1000 { 12 } else { 3 };
    let mut slots = Vec::new();
    for slot in 0..3u64 {
        let mgr = mgr.clone();
        slots.push(tokio::spawn(async move {
            let mut rng = StdRng::seed_from_u64(100 + slot);
            let slug = format!("b{slot}");
            let mut old_passwords = Vec::new();
            for generation in 0..generations {
                let id = format!("{slug}-{generation}");
                let made = mgr.create_branch("p", &id, &slug, "main").await.unwrap();
                let backend = mgr.backend(&id).unwrap();
                let mut password = made.password.unwrap();
                let mut version = 1;
                let admin = connect(&backend, &slug, &password).await.unwrap();
                admin
                    .batch_execute(&format!("UPDATE tag SET name = '{id}'"))
                    .await
                    .unwrap();
                let mut admin = Some(admin);
                let stop = Arc::new(AtomicBool::new(false));
                let mut clients = Vec::new();
                for step in 0..3 {
                    for i in 0..2 {
                        let client = connect(&backend, &slug, &password).await.unwrap();
                        let tags = [id.clone(), "main".into()];
                        let seed = slot * 1000 + generation * 100 + step * 10 + i;
                        clients.push(tokio::spawn(bank_client(client, tags, seed, stop.clone())));
                    }
                    tokio::time::sleep(Duration::from_millis(rng.random_range(1..12))).await;
                    match rng.random_range(0..3) {
                        0 => {
                            mgr.reset_branch("p", &slug, "main").await.unwrap();
                        }
                        1 => {
                            version += 1;
                            mgr.set_branch_password_version(&id, version);
                            // Everyone who used the old password is thrown out.
                            for client in clients.drain(..) {
                                let end = soon("rotation", client).await.unwrap();
                                assert!(["57P01", "closed"].contains(&end.as_str()), "{end}");
                            }
                            if let Some(admin) = admin.take() {
                                assert!(admin.simple_query("SELECT 1").await.is_err());
                            }
                            old_passwords.push(password);
                            password = mgr.branch_password("p", &slug, version).unwrap().unwrap();
                        }
                        _ => {}
                    }
                    if let Some(old) = old_passwords.last() {
                        let err = connect(&backend, &slug, old)
                            .await
                            .expect_err("an old password");
                        assert_eq!(err, "28P01");
                    }
                    let err = connect(&backend, "main", &password)
                        .await
                        .expect_err("another branch");
                    assert_eq!(err, "28P01");
                }
                if generation % 2 == 0 {
                    // With everyone still connected.
                    mgr.delete_branch("p", &id, &slug).await.unwrap();
                    for client in clients {
                        let end = soon("delete", client).await.unwrap();
                        assert!(["57P01", "closed"].contains(&end.as_str()), "{end}");
                    }
                    assert!(connect(&backend, &slug, &password).await.is_err());
                } else {
                    stop.store(true, Relaxed);
                    for client in clients {
                        assert_eq!(soon("stop", client).await.unwrap(), "stopped");
                    }
                    let store = mgr.get_or_open_store("p").unwrap();
                    let branch = store.branch_id(&slug).unwrap();
                    let free = async {
                        while !store.rows_locked_by_others(branch, 0).is_empty() {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                    };
                    soon("a lock", free).await;
                    mgr.delete_branch("p", &id, &slug).await.unwrap();
                }
                old_passwords.push(password);
            }
        }));
    }
    for slot in slots {
        slot.await.unwrap();
    }
    stop.store(true, Relaxed);
    assert_eq!(soon("main", on_main).await.unwrap(), "stopped");
    let store = mgr.get_or_open_store("p").unwrap();
    assert_eq!(store.list_branches().len(), 1);
    let s = &mut Session::new(store.clone(), "main");
    assert_eq!(
        run(s, "SELECT sum(v)::int, (SELECT name FROM tag) FROM acc"),
        [[Value::Int64(600), Value::Text("main".into())]]
    );
    assert_eq!(panics().load(Relaxed), panicked);
}

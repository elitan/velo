//! Leaving out writes that change nothing makes no difference to anyone but the listeners.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use kvist_store::KvistStore;

use super::savepoint_tests::{Rng, copy, run, store};
use super::*;
use crate::commit::KEEP_WHOLE_BATCHES;

const SETUP: &str = "
    CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE, k INT, v TEXT DEFAULT 'v');
    CREATE INDEX t_k ON t (k);
    CREATE TABLE s (id SERIAL PRIMARY KEY, n INT);
    CREATE SEQUENCE q;
    CREATE TABLE p (id INT PRIMARY KEY);
    CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p ON DELETE CASCADE);
    CREATE TABLE x (id INT PRIMARY KEY, body TEXT, j JSONB, e VECTOR(2), n INT);
    CREATE INDEX x_body ON x USING bm25 (body);
    CREATE INDEX x_j ON x USING gin (j);
    INSERT INTO t (id, u, k) VALUES (1, 1, 1), (2, 2, 2), (3, 3, 3);
    INSERT INTO p VALUES (1), (2), (3);
    INSERT INTO c VALUES (1, 1), (2, 2);
    INSERT INTO x SELECT g, 'word' || g || ' all', ('{\"k\": ' || g || '}')::jsonb,
        ('[' || g || ',1]')::vector, 0 FROM generate_series(1, 8) g;";

/// Several sessions on one store. The last one uses another database.
struct Side {
    st: KvistStore,
    sessions: Vec<Session>,
    /// How many keys the commits have written.
    written: Arc<AtomicUsize>,
    whole: bool,
}

impl Side {
    fn new(whole: bool, setup: &str) -> Self {
        KEEP_WHOLE_BATCHES.set(whole);
        let st = store();
        let written = Arc::new(AtomicUsize::new(0));
        let sum = Arc::clone(&written);
        st.on_commit_event(move |ev| _ = sum.fetch_add(ev.written_keys.len(), Ordering::Relaxed));
        let mut sessions: Vec<Session> = ["postgres", "postgres", "postgres", "other"]
            .map(|db| Session::new_for_database(st.clone(), "main", db))
            .into();
        run(&mut sessions[0], setup);
        run(&mut sessions[3], setup);
        for s in &mut sessions {
            // Nobody waits for long: whoever holds a lock is on this very thread.
            run(s, "SET lock_timeout = '1ms'");
        }
        Self {
            st,
            sessions,
            written,
            whole,
        }
    }

    /// The tags and rows of all statements, or the error.
    fn exec(&mut self, session: usize, sql: &str) -> Result<String, String> {
        KEEP_WHOLE_BATCHES.set(self.whole);
        let s = &mut self.sessions[session];
        let res = match sql.split_once('\n') {
            Some((sql, input)) if sql.starts_with("COPY") => {
                let res = copy(s, sql, input).map(|n| format!("COPY {n}"));
                res.inspect_err(|_| s.fail_transaction())
            }
            _ => (s.execute_sql(sql)).map(|res| {
                let show = |r: &QueryResult| format!("{} {:?}", r.command_tag, r.rows);
                res.iter().map(show).collect::<Vec<_>>().join("; ")
            }),
        };
        res.map_err(|e| format!("{} {e}", e.sqlstate()))
    }

    fn data(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let head = self.st.read_branch("main").unwrap();
        head.kv_range(None, None).unwrap()
    }
}

/// A statement that writes many rows, often with the values they have already, or a search.
fn bulk(rng: &mut Rng) -> String {
    let (a, b, c) = (rng.below(12), rng.below(12), rng.below(5));
    match rng.below(20) {
        0 => "UPDATE t SET k = k".into(),
        1 => format!("UPDATE t SET k = {c}"),
        2 => "UPDATE t SET u = -u".into(),
        3 => "UPDATE t SET id = id + 1, u = u".into(),
        4 => format!(
            "WITH w AS (UPDATE t SET v = 'v' RETURNING id) UPDATE t SET k = {c} WHERE id = {a}"
        ),
        5 => format!("DELETE FROM t WHERE id = {a}; INSERT INTO t VALUES ({a}, {a}, {c}, 'v')"),
        6 => "UPDATE c SET p = p".into(),
        7 => format!(
            "INSERT INTO t (id, u, k) SELECT g, g, {c} FROM generate_series({a}, {b}) g ON CONFLICT DO NOTHING"
        ),
        8 | 9 => "UPDATE x SET n = n + 1".into(),
        10 => "UPDATE x SET n = n, body = body".into(),
        11 => format!("UPDATE x SET body = 'word{a} all' WHERE id > {b}"),
        12 => format!("UPDATE x SET j = '{{\"k\": {a}}}' WHERE id > {b}"),
        13 => format!("UPDATE x SET e = '[{a},{b}]' WHERE id = {c}"),
        14 => format!("DELETE FROM x WHERE id = {a}"),
        15 => {
            format!("INSERT INTO x VALUES ({a}, 'word{b} new', '{{\"k\": {b}}}', '[{b},{c}]', 0)")
        }
        16 => format!("SELECT id, bm25_score(body, 'word{a}') FROM x ORDER BY 2 DESC, 1 LIMIT 5"),
        17 => format!("SELECT id FROM x WHERE j @> '{{\"k\": {a}}}' ORDER BY id"),
        18 => format!("SELECT id FROM x ORDER BY e <-> '[{a},{b}]', id LIMIT 3"),
        _ => format!("SELECT id FROM t WHERE k = {c} ORDER BY id"),
    }
}

/// Runs one random schedule on both sides. Returns how often each kind of result was seen, and how
/// many keys the two sides have written.
fn compare(seed: u64) -> (BTreeMap<String, usize>, [usize; 2]) {
    let mut setup = SETUP.to_string();
    // HNSW nodes are shared by all rows, so with such an index most transactions conflict.
    if seed.is_multiple_of(2) {
        setup += "CREATE INDEX x_e ON x USING hnsw (e);";
    }
    // Writes of more than 1000 rows take no locks.
    let many = seed % 8 == 1;
    if many {
        setup += "INSERT INTO t (id, u, k) SELECT g, g, 0 FROM generate_series(100, 1200) g;";
    }
    let mut sides = [Side::new(false, &setup), Side::new(true, &setup)];
    let start = sides[0].st.branch_head("main").unwrap();
    let mut rng = Rng(seed, start.0);
    let mut seen = BTreeMap::new();
    let mut log = String::new();
    let mut head = None;
    for _ in 0..if many { 60 } else { 250 } {
        let session = rng.below(4) as usize;
        let name = ["a", "b"][rng.below(2) as usize];
        let sql = match (sides[0].sessions[session].tx_status_byte(), rng.below(16)) {
            (b'I', 0..=5) => {
                let level = [
                    "READ COMMITTED",
                    "READ COMMITTED",
                    "REPEATABLE READ",
                    "SERIALIZABLE",
                ];
                format!("BEGIN ISOLATION LEVEL {}", level[rng.below(4) as usize])
            }
            (b'E', 0..=9) => "ROLLBACK".into(),
            (b'E', _) => format!("ROLLBACK TO {name}"),
            (b'T', 0) => format!("SAVEPOINT {name}"),
            (b'T', 1) => format!("ROLLBACK TO {name}"),
            (b'T', 2) => format!("RELEASE {name}"),
            (b'T', 3) => "ROLLBACK".into(),
            (b'T', 4..=6) => "COMMIT".into(),
            (_, 7..=9) => rng.statement(),
            _ => bulk(&mut rng),
        };
        log += &format!("{session}: {sql}\n");
        let [net, whole] = sides.each_mut().map(|side| side.exec(session, &sql));
        assert_eq!(net, whole, "seed {seed}:\n{log}");
        let kind = net.map_or_else(|e| e[..5].to_string(), |_| "ok".into());
        let verb = sql.split(' ').next().unwrap();
        *seen.entry(format!("{verb} {kind}")).or_default() += 1;

        let heads = sides
            .each_ref()
            .map(|side| side.st.branch_head("main").unwrap());
        assert_eq!(heads[0], heads[1], "commits, seed {seed}:\n{log}");
        if head.replace(heads[0]) != Some(heads[0]) {
            let [net, whole] = sides.each_ref().map(Side::data);
            assert!(net == whole, "data, seed {seed}:\n{log}");
        }
    }
    let written = sides.map(|side| side.written.load(Ordering::Relaxed));
    (seen, written)
}

#[test]
fn schedules_do_the_same_with_and_without_netting() {
    let results: Vec<_> = std::thread::scope(|sc| {
        let threads: Vec<_> = (0..4)
            .map(|t| sc.spawn(move || (0..12).map(|n| compare(n * 4 + t)).collect::<Vec<_>>()))
            .collect();
        threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect()
    });
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut written = [0, 0];
    for (part, w) in results {
        for (what, n) in part {
            *seen.entry(what).or_default() += n;
        }
        written = [written[0] + w[0], written[1] + w[1]];
    }
    // The schedules are worth something only if all of this happens.
    for what in [
        "COMMIT ok",
        "COMMIT 40001",
        "UPDATE ok",
        "UPDATE 55P03",
        "UPDATE 23505",
        "COPY ok",
        "ALTER ok",
        "ROLLBACK ok",
        "RELEASE ok",
    ] {
        assert!(seen.get(what).is_some_and(|n| *n >= 5), "{what}: {seen:?}");
    }
    assert!(written[0] * 5 < written[1] * 4, "{written:?}");
}

#[test]
fn netting_can_be_cancelled() {
    let st = store();
    let batch = || {
        let mut batch = WriteBatch::new("main");
        for i in 0..5_000u32 {
            batch.put(i.to_be_bytes(), "x");
        }
        batch
    };
    let ws = WriteSet::locked_rows(Arc::new(st.read_branch("main").unwrap()), BTreeSet::new());
    let interrupt = Interrupt::default();
    assert_eq!(ws.net_changes(batch(), &interrupt).unwrap().len(), 5_000);
    interrupt.terminate();
    let err = ws.net_changes(batch(), &interrupt).err().unwrap();
    assert_eq!(err.sqlstate(), "57P01");
}

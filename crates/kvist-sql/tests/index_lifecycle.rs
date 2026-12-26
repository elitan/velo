//! Vector, JSONB and full-text indexes through rollbacks, savepoints, branches, time travel,
//! garbage collection and restarts. Every change is made to two tables, only one of which has
//! indexes, and both must always answer alike.

mod common;

use std::sync::Arc;

use common::{q, run, sess};
use kvist_sql::Session;
use kvist_store::{KvistStore, SimIo, StoreConfig, SystemClock};

/// Statements for the table with indexes and for its copy.
fn both(s: &mut Session, sql: &str) {
    run(s, &sql.replace("TBL", "indexed"));
    run(s, &sql.replace("TBL", "plain"));
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn vector(&mut self) -> String {
        let mut x = || self.below(19) as i64 - 9;
        match format!("[{}, {}, {}]", x(), x(), x()) {
            zero if zero == "[0, 0, 0]" => "[1, 0, 0]".into(),
            v => v,
        }
    }

    /// Numbers that are equal in several ways, and strings that are too long for an index key.
    fn json(&mut self) -> String {
        let long = "x".repeat(1_500);
        let numbers = ["1", "1.0", "1e15", "1000000000000000", "0", "-0.0", "2.5"];
        let n = numbers[self.below(7) as usize];
        match self.below(5) {
            0 => format!("{{\"n\": {n}, \"tags\": [\"a\", {n}]}}"),
            1 => format!("{{\"n\": {n}, \"long\": \"{long}{}\"}}", self.below(3)),
            2 => format!("{{\"o\": {{\"{long}\": {n}}}}}"),
            3 => format!("[{n}, [\"b\", null]]"),
            _ => format!("{{\"n\": {n}}}"),
        }
    }

    fn values(&mut self) -> (String, String, String) {
        let vector = match self.below(8) {
            0 => "NULL".into(),
            _ => format!("'{}'", self.vector()),
        };
        let words = ["red", "green", "blue", "tree"];
        let text: Vec<_> = (0..1 + self.below(4))
            .map(|_| words[self.below(4) as usize])
            .collect();
        (vector, self.json(), text.join(" "))
    }

    fn change(&mut self, s: &mut Session) {
        let (vector, json, text) = self.values();
        let id = self.below(60);
        both(
            s,
            &match self.below(10) {
                0..5 => format!(
                    "INSERT INTO TBL VALUES ({id}, {vector}, '{json}', '{text}')
                     ON CONFLICT (id) DO UPDATE SET v = excluded.v, d = excluded.d, t = excluded.t"
                ),
                5 => format!("UPDATE TBL SET v = {vector} WHERE id % 7 = {id} % 7"),
                6 => format!("UPDATE TBL SET d = '{json}', t = '{text}' WHERE id = {id}"),
                7 => format!("UPDATE TBL SET id = id + 100 WHERE id = {id} AND id < 100"),
                8 => format!("DELETE FROM TBL WHERE id = {id} OR id = {id} + 100"),
                _ => format!("DELETE FROM TBL WHERE id % 11 = {id} % 11"),
            },
        );
    }
}

/// Compare the answers of both tables.
fn check(s: &mut Session, random: &mut Random, at: &str) {
    let mut same = |sql: String| {
        let (found, expected) = (sql.replace("TBL", "indexed"), sql.replace("TBL", "plain"));
        assert_eq!(q(s, &found), q(s, &expected), "{at}: {found}");
    };
    same("SELECT * FROM TBL ORDER BY id".into());
    // The tables are small enough for the index to be exact.
    let query = random.vector();
    for limit in [1, 7, 200] {
        same(format!(
            "SELECT id, v <-> '{query}' FROM TBL ORDER BY v <-> '{query}', id LIMIT {limit}"
        ));
    }
    same(format!(
        "SELECT id FROM TBL WHERE id % 3 = 1 ORDER BY v <-> '{query}', id LIMIT 5"
    ));
    let long = "x".repeat(1_500);
    for needle in [
        "{\"n\": 1}".to_string(),
        "{\"n\": 1e15}".into(),
        "{\"n\": 0}".into(),
        "{\"tags\": [\"a\"]}".into(),
        format!("{{\"long\": \"{long}1\"}}"),
        format!("{{\"o\": {{\"{long}\": 1.0}}}}"),
        "[[\"b\"]]".into(),
    ] {
        same(format!(
            "SELECT id FROM TBL WHERE d @> '{needle}' ORDER BY id"
        ));
    }
    for word in ["red", "red & !blue", "tree <-> green"] {
        same(format!(
            "SELECT id FROM TBL WHERE to_tsvector('simple', t) @@ '{word}' ORDER BY id"
        ));
    }
}

fn open(data: &Arc<SimIo>, wal: &Arc<SimIo>) -> KvistStore {
    let (data, wal) = (Arc::clone(data), Arc::clone(wal));
    KvistStore::open_with_io(data, wal, Arc::new(SystemClock), StoreConfig::default()).unwrap()
}

fn lifecycle(seed: u64) {
    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let mut st = open(&data, &wal);
    let random = &mut Random(seed);
    let mut s = sess(&st);
    both(
        &mut s,
        "CREATE TABLE TBL (id INT PRIMARY KEY, v VECTOR(3), d JSONB, t TEXT)",
    );
    run(
        &mut s,
        "CREATE INDEX ON indexed USING hnsw (v vector_l2_ops);
         CREATE INDEX ON indexed USING gin (d);
         CREATE INDEX ON indexed USING gin (to_tsvector('simple', t))",
    );
    for sql in [
        "SELECT id FROM indexed ORDER BY v <-> '[1,2,3]' LIMIT 1",
        "SELECT id FROM indexed WHERE d @> '{\"n\": 1}'",
    ] {
        let plan = q(&mut s, &format!("EXPLAIN {sql}"));
        assert!(plan.contains("Hnsw") || plan.contains("Gin"), "{plan}");
    }
    let mut branches = vec!["main".to_string()];
    for step in 0..40 {
        let branch = branches[random.below(branches.len() as u64) as usize].clone();
        let mut s = Session::new(st.clone(), &branch);
        let at = format!("seed {seed}, step {step}, branch {branch}");
        let before = st.branch_head(&branch).unwrap().0;
        match random.below(8) {
            0..3 => {
                for _ in 0..1 + random.below(6) {
                    random.change(&mut s);
                }
            }
            action @ 3..6 => {
                run(&mut s, "BEGIN");
                random.change(&mut s);
                run(&mut s, "SAVEPOINT a");
                random.change(&mut s);
                random.change(&mut s);
                check(&mut s, random, &format!("{at}, in a savepoint"));
                if action != 5 {
                    run(&mut s, "ROLLBACK TO SAVEPOINT a");
                    check(&mut s, random, &format!("{at}, after its rollback"));
                }
                random.change(&mut s);
                check(&mut s, random, &format!("{at}, in a transaction"));
                run(&mut s, if action == 3 { "ROLLBACK" } else { "COMMIT" });
            }
            6 if branches.len() < 4 => {
                let name = format!("b{step}");
                st.create_branch(&name, &branch).unwrap();
                branches.push(name);
                random.change(&mut s);
            }
            6 => {
                st.vacuum().unwrap();
            }
            _ => {
                drop((s, st));
                st = open(&data, &wal);
                s = Session::new(st.clone(), &branch);
            }
        }
        check(&mut s, random, &at);
        if step % 5 == 4 {
            run(&mut s, &format!("SET kvist.as_of_commit = {before}"));
            check(&mut s, random, &format!("{at}, as of commit {before}"));
        }
    }
    for branch in &branches {
        let mut s = Session::new(st.clone(), branch);
        check(&mut s, random, &format!("seed {seed}, {branch} at the end"));
        both(&mut s, "TRUNCATE TBL");
        random.change(&mut s);
        check(&mut s, random, &format!("seed {seed}, {branch} emptied"));
    }
}

#[test]
fn indexes_answer_like_a_table_without_them() {
    std::thread::scope(|scope| {
        for seed in [1, 2] {
            scope.spawn(move || {
                for i in 0..3 {
                    lifecycle(0x9e37_79b9 * (seed * 10 + i));
                }
            });
        }
    });
}

//! Helpers shared by the integration tests.
#![allow(dead_code)]

pub mod pg;
pub mod sqlgen;

use std::sync::{Arc, Barrier};

use kvist_sql::{Session, Value, sql_three_way_merge};
use kvist_store::{KvistStore, MergeStrategy, SimIo, StoreConfig, SystemClock};

pub fn store() -> KvistStore {
    KvistStore::open_with_io(
        Arc::new(SimIo::new()),
        Arc::new(SimIo::new()),
        Arc::new(SystemClock),
        StoreConfig::default(),
    )
    .unwrap()
}

pub fn sess(s: &KvistStore) -> Session {
    Session::new(s.clone(), "main")
}

pub fn run(s: &mut Session, sql: &str) {
    s.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// Run statements separated by `;`, starting on `main`. Besides SQL, understands `CREATE BRANCH a`
/// (from `main`), `USE BRANCH a` and `MERGE BRANCH a` (into `main`). Returns the last session.
pub fn script(st: &KvistStore, text: &str) -> Session {
    let mut s = sess(st);
    for stmt in text.split(';').map(str::trim) {
        if let Some(name) = stmt.strip_prefix("CREATE BRANCH ") {
            st.create_branch(name, "main").unwrap();
        } else if let Some(name) = stmt.strip_prefix("USE BRANCH ") {
            s = Session::new(st.clone(), name);
        } else if let Some(name) = stmt.strip_prefix("MERGE BRANCH ") {
            sql_three_way_merge(st, name, "main", MergeStrategy::AbortOnConflict).unwrap();
        } else {
            run(&mut s, stmt);
        }
    }
    s
}

/// Rows of the last statement, rendered as `a|b;c|d`.
pub fn q(s: &mut Session, sql: &str) -> String {
    let res = s.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    res.last()
        .unwrap()
        .rows
        .iter()
        .map(|r| r.iter().map(Value::to_string).collect::<Vec<_>>().join("|"))
        .collect::<Vec<_>>()
        .join(";")
}

pub fn code(s: &mut Session, sql: &str) -> &'static str {
    s.execute_sql(sql).map_or_else(|e| e.sqlstate(), |_| "ok")
}

/// Run `f(thread, session)` on `n` threads that start together.
pub fn parallel(s: &KvistStore, n: usize, f: impl Fn(usize, &mut Session) + Send + Sync) {
    let gate = Barrier::new(n);
    std::thread::scope(|sc| {
        for t in 0..n {
            let (gate, f) = (&gate, &f);
            sc.spawn(move || {
                let mut se = sess(s);
                gate.wait();
                f(t, &mut se);
            });
        }
    });
}

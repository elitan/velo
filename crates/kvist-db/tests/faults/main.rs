//! Fault injection for everything that copies a database: object storage, replicas, and change
//! streams.

mod cdc;
mod replication;
mod tiering;

use kvist_db::{Session, Value};
use kvist_store::KvistStore;

/// Seeds for a test with random steps. `FAULT_SEEDS=100..200` runs others, to look for new bugs.
fn seeds(n: u64) -> std::ops::Range<u64> {
    let Ok(range) = std::env::var("FAULT_SEEDS") else {
        return 0..n;
    };
    let (from, to) = range.split_once("..").expect("FAULT_SEEDS=from..to");
    from.parse().unwrap()..to.parse().unwrap()
}

fn sql_on(store: &KvistStore, branch: &str, sql: &str) -> Vec<Vec<Value>> {
    let mut session = Session::new(store.clone(), branch);
    let res = session.execute_sql(sql);
    let res = res.unwrap_or_else(|e| panic!("{sql}: {e}"));
    res.into_iter().last().map(|r| r.rows).unwrap_or_default()
}

fn sql(store: &KvistStore, sql: &str) -> Vec<Vec<Value>> {
    sql_on(store, "main", sql)
}

/// Overwrite one byte in the middle of the page that `store` keeps its rows in.
fn damage_root_page(dir: &std::path::Path, store: &KvistStore) {
    use std::os::unix::fs::FileExt;
    let page = store.read_branch("main").unwrap().root_page();
    let mut options = std::fs::OpenOptions::new();
    let file = options.read(true).write(true).open(dir.join("kvist.data"));
    let file = file.unwrap();
    let at = page * kvist_store::PAGE_SIZE as u64 + 2_000;
    let mut byte = [0];
    file.read_exact_at(&mut byte, at).unwrap();
    file.write_all_at(&[byte[0] ^ 0xff], at).unwrap();
}

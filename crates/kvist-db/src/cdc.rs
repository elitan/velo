//! Instant O(delta) Branch-Aware Reactive Change Data Capture (CDC)!
//!
//! Unlike PostgreSQL logical replication (which must sequentially decode WAL logs and manage
//! replication slots), KvistDB derives typed row-level `INSERT`/`UPDATE`/`DELETE` change streams
//! straight from its Merkle-lite CoW B+Tree Commit DAG in O(delta) microseconds!

use std::collections::HashMap;

use kvist_sql::catalog::{
    DbScopedView, PREFIX_DB_NS, TableSchema, list_tables, row_key_table_id, strip_db_namespace,
};
use kvist_sql::types::{Value, decode_row};
use kvist_store::{CommitId, DiffEntry, KvistStore, ReadSnapshot, StoreError};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum CdcOp {
    Insert,
    Update,
    Delete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CdcEvent {
    pub commit_id: u64,
    pub branch: String,
    pub database: String,
    pub schema_name: String,
    pub table_name: String,
    pub op: CdcOp,
    pub old_row: Option<serde_json::Value>,
    pub new_row: Option<serde_json::Value>,
    /// This is the last change up to `commit_id`, so `commit_id` is now a position to go on from.
    /// Until then the changes are as incomplete as half a transaction: a consumer that gets
    /// interrupted has to drop them, and go on from its last position.
    pub last_in_commit: bool,
}

/// The tables of all databases at one commit.
struct Tables<'a> {
    snapshot: &'a ReadSnapshot,
    /// By key prefix of the database. Each database has its own table ids.
    databases: HashMap<Vec<u8>, HashMap<u32, TableSchema>>,
}

impl<'a> Tables<'a> {
    fn new(snapshot: &'a ReadSnapshot) -> Self {
        Self {
            snapshot,
            databases: HashMap::new(),
        }
    }

    fn get(&mut self, prefix: &[u8], id: u32) -> Result<Option<&TableSchema>, String> {
        if !self.databases.contains_key(prefix) {
            let view = DbScopedView {
                inner: self.snapshot,
                prefix,
            };
            let tables = list_tables(&view).map_err(|e| e.to_string())?;
            let tables = tables.into_iter().map(|t| (t.id, t)).collect();
            self.databases.insert(prefix.to_vec(), tables);
        }
        Ok(self.databases[prefix].get(&id))
    }
}

fn database_name(prefix: &[u8]) -> String {
    match prefix {
        [PREFIX_DB_NS, name @ .., 0] => String::from_utf8_lossy(name).into_owned(),
        _ => "postgres".into(),
    }
}

/// Compute all typed row-level CDC events on `branch` between `since_commit` and `branch`'s current head
/// in O(delta) time (skipping all unchanged 4KB CoW subtrees!).
///
/// Only returns what is on disk, and waits for that: the id of a commit that gets lost in a crash
/// is used again. Fails if a vacuum has removed `since_commit`; the consumer then has to read the
/// tables again.
pub fn poll_cdc_changes(
    store: &KvistStore,
    branch: &str,
    since_commit: CommitId,
) -> Result<(CommitId, Vec<CdcEvent>), String> {
    // Both stay pinned, so that a vacuum cannot get in between.
    let snap_new = store.read_branch(branch).map_err(|e| e.to_string())?;
    let head = snap_new.commit_id();
    store.wait_durable().map_err(|e| e.to_string())?;
    if head == since_commit {
        return Ok((head, Vec::new()));
    }
    let snap_old = store.read_commit(since_commit).map_err(|e| match e {
        StoreError::CommitNotFound(id) => {
            format!("commit {id} is no longer in the history; changes since then are not known")
        }
        e => e.to_string(),
    })?;
    let (diffs, _stats) = store
        .diff_commits(since_commit, head)
        .map_err(|e| e.to_string())?;

    let (mut old_tables, mut new_tables) = (Tables::new(&snap_old), Tables::new(&snap_new));
    let mut events = Vec::new();
    for d in diffs {
        let (key, op, old_b, new_b) = match d {
            DiffEntry::Added { key, value } => (key, CdcOp::Insert, None, Some(value)),
            DiffEntry::Removed { key, old_value } => (key, CdcOp::Delete, Some(old_value), None),
            DiffEntry::Modified {
                key,
                old_value,
                new_value,
            } => (key, CdcOp::Update, Some(old_value), Some(new_value)),
        };
        let inner_key = strip_db_namespace(&key);
        let Some(tid) = row_key_table_id(inner_key) else {
            continue;
        };
        let prefix = &key[..key.len() - inner_key.len()];
        // Each row has the columns that its table had at the time.
        let old_schema = old_tables.get(prefix, tid)?;
        let new_schema = new_tables.get(prefix, tid)?;
        let (schema_name, table_name) = match new_schema.or(old_schema) {
            Some(s) => (s.schema.clone(), s.name.clone()),
            None => ("public".into(), format!("table_{tid}")),
        };
        let decode = |schema: Option<&TableSchema>, row: Option<Vec<u8>>| {
            row.map(|raw| decode_row_json(schema, &raw))
                .transpose()
                .map_err(|e| format!("cannot read a changed row of {table_name}: {e}"))
        };
        events.push(CdcEvent {
            commit_id: head.0,
            branch: branch.to_string(),
            database: database_name(prefix),
            op,
            old_row: decode(old_schema, old_b)?,
            new_row: decode(new_schema, new_b)?,
            schema_name,
            table_name,
            last_in_commit: false,
        });
    }
    if let Some(last) = events.last_mut() {
        last.last_in_commit = true;
    }
    Ok((head, events))
}

/// Live in-process broadcast hub for reactive SQL / SSE / WebSocket CDC subscriptions!
///
/// Publishing never waits. A subscriber that is too slow, or gets more events at once than the hub
/// has room for, receives `RecvError::Lagged`. It then has to subscribe again and call
/// [`poll_cdc_changes`] with its last position.
#[derive(Clone)]
pub struct CdcHub {
    tx: broadcast::Sender<CdcEvent>,
}

impl Default for CdcHub {
    fn default() -> Self {
        Self::new(4096)
    }
}

impl CdcHub {
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity);
        Self { tx }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CdcEvent> {
        self.tx.subscribe()
    }

    /// Poll `branch` since `cursor`, broadcast any new `CdcEvent`s to all subscribers, and advance `cursor`.
    pub fn publish_since(
        &self,
        store: &KvistStore,
        branch: &str,
        cursor: &mut CommitId,
    ) -> Result<usize, String> {
        let (new_head, events) = poll_cdc_changes(store, branch, *cursor)?;
        let count = events.len();
        for ev in events {
            let _ = self.tx.send(ev);
        }
        *cursor = new_head;
        Ok(count)
    }
}

fn decode_row_json(
    schema: Option<&TableSchema>,
    raw: &[u8],
) -> kvist_sql::SqlResult<serde_json::Value> {
    let vals = match schema {
        Some(s) => s.decode_row(raw)?,
        None => decode_row(raw)?,
    };
    if let Some(s) = schema {
        let mut map = serde_json::Map::new();
        for (i, v) in vals.iter().enumerate() {
            let cname = s
                .columns
                .get(i)
                .map(|c| c.name.clone())
                .unwrap_or_else(|| format!("col{i}"));
            map.insert(cname, value_to_json(v));
        }
        Ok(serde_json::Value::Object(map))
    } else {
        Ok(serde_json::Value::Array(
            vals.iter().map(value_to_json).collect(),
        ))
    }
}

fn value_to_json(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Int64(i) => serde_json::json!(i),
        // JSON has neither of these.
        Value::Float64(f) if f.is_nan() => "NaN".into(),
        Value::Float64(f) if f.is_infinite() => match *f > 0.0 {
            true => "Infinity".into(),
            false => "-Infinity".into(),
        },
        Value::Float64(f) => serde_json::json!(f),
        Value::Text(s) => serde_json::Value::String(s.clone()),
        Value::Jsonb(j) => j.clone(),
        Value::Vector(vec) => serde_json::json!(vec),
        other => serde_json::Value::String(other.to_pg_text()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::KvistDb;

    #[test]
    fn reactive_cdc_streams_typed_branch_isolated_changes() {
        let db = KvistDb::open_in_memory().unwrap();
        db.execute("CREATE TABLE orders (id INT PRIMARY KEY, item TEXT, total INT);")
            .unwrap();
        let mut cursor_main = db.store().branch_head("main").unwrap();

        let hub = CdcHub::new(64);
        let mut rx = hub.subscribe();

        db.execute("INSERT INTO orders VALUES (1, 'coffee', 50), (2, 'tea', 30);")
            .unwrap();
        db.execute("UPDATE orders SET total = 55 WHERE id = 1;")
            .unwrap();
        db.execute("DELETE FROM orders WHERE id = 2;").unwrap();

        // Also mutate on a separate branch — must NOT leak into `main`'s CDC stream!
        db.create_branch("exp", "main").unwrap();
        db.execute_on("exp", "INSERT INTO orders VALUES (99, 'secret', 999);")
            .unwrap();

        let published = hub
            .publish_since(db.store(), "main", &mut cursor_main)
            .unwrap();
        assert_eq!(published, 1); // Net O(delta) diff: row 1 inserted with final total=55 (row 2 inserted & deleted cancels cleanly!)
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev.branch, "main");
        assert_eq!(ev.table_name, "orders");
        assert_eq!(ev.op, CdcOp::Insert);
        assert_eq!(ev.new_row.unwrap()["total"], serde_json::json!(55));

        // Subsequent single-row UPDATE emits exact old_row + new_row
        db.execute("UPDATE orders SET total = 60 WHERE id = 1;")
            .unwrap();
        let p2 = hub
            .publish_since(db.store(), "main", &mut cursor_main)
            .unwrap();
        assert_eq!(p2, 1);
        let ev2 = rx.try_recv().unwrap();
        assert_eq!(ev2.op, CdcOp::Update);
        assert_eq!(ev2.old_row.unwrap()["total"], serde_json::json!(55));
        assert_eq!(ev2.new_row.unwrap()["total"], serde_json::json!(60));
    }
}

//! Instant O(delta) Branch-Aware Reactive Change Data Capture (CDC)!
//!
//! Unlike PostgreSQL logical replication (which must sequentially decode WAL logs and manage
//! replication slots), KvistDB derives typed row-level `INSERT`/`UPDATE`/`DELETE` change streams
//! straight from its Merkle-lite CoW B+Tree Commit DAG in O(delta) microseconds!

use std::collections::HashMap;

use kvist_sql::catalog::{PREFIX_ROW, TableSchema, list_tables};
use kvist_sql::types::{Value, decode_row};
use kvist_store::{CommitId, DiffEntry, KvistStore};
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
    pub table_name: String,
    pub op: CdcOp,
    pub old_row: Option<serde_json::Value>,
    pub new_row: Option<serde_json::Value>,
}

/// Compute all typed row-level CDC events on `branch` between `since_commit` and `branch`'s current head
/// in O(delta) time (skipping all unchanged 4KB CoW subtrees!).
pub fn poll_cdc_changes(
    store: &KvistStore,
    branch: &str,
    since_commit: CommitId,
) -> Result<(CommitId, Vec<CdcEvent>), String> {
    let head = store.branch_head(branch).map_err(|e| e.to_string())?;
    if head == since_commit {
        return Ok((head, Vec::new()));
    }
    let (diffs, _stats) = store
        .diff_commits(since_commit, head)
        .map_err(|e| e.to_string())?;
    let snap_old = store.read_commit(since_commit).map_err(|e| e.to_string())?;
    let snap_new = store.read_commit(head).map_err(|e| e.to_string())?;

    let mut id_to_table: HashMap<u32, TableSchema> = HashMap::new();
    if let Ok(ts) = list_tables(&snap_old) {
        for t in ts {
            id_to_table.insert(t.id, t);
        }
    }
    if let Ok(ts) = list_tables(&snap_new) {
        for t in ts {
            id_to_table.insert(t.id, t);
        }
    }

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
        let inner_key = kvist_sql::catalog::strip_db_namespace(&key);
        if inner_key.first() != Some(&PREFIX_ROW) || inner_key.len() < 5 {
            continue;
        }
        let tid = u32::from_be_bytes(inner_key[1..5].try_into().unwrap());
        let schema = id_to_table.get(&tid);
        let table_name = schema
            .map(|s| s.name.clone())
            .unwrap_or_else(|| format!("table_{tid}"));

        events.push(CdcEvent {
            commit_id: head.0,
            branch: branch.to_string(),
            table_name,
            op,
            old_row: old_b.as_deref().and_then(|b| decode_row_json(schema, b)),
            new_row: new_b.as_deref().and_then(|b| decode_row_json(schema, b)),
        });
    }
    Ok((head, events))
}

/// Live in-process broadcast hub for reactive SQL / SSE / WebSocket CDC subscriptions!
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

fn decode_row_json(schema: Option<&TableSchema>, raw: &[u8]) -> Option<serde_json::Value> {
    let vals = decode_row(raw).ok()?;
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
        Some(serde_json::Value::Object(map))
    } else {
        Some(serde_json::Value::Array(
            vals.iter().map(value_to_json).collect(),
        ))
    }
}

fn value_to_json(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Int64(i) => serde_json::json!(i),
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

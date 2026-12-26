//! Convex-inspired ReadSet tracking and O(log N) commit-key intersection for reactive SQL.
//!
//! Each reactive subscription registers the union of exact keys (`PREFIX_ROW`, `PREFIX_IDX`,
//! `PREFIX_CAT_*`, etc.) and half-open `[start, end)` key ranges scanned during a tracked
//! read transaction. On every durable commit, `ReactiveRegistry::match_commit` intersects
//! the commit's written keys against active subscriptions on that branch and returns only
//! the subscription IDs whose actual read data may have changed.

use std::collections::{HashMap, HashSet};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

use crate::dag::CommitId;
use crate::store::{next_prefix, strip_database_prefix};

/// Maximum active reactive subscriptions allowed per store (prevents unbounded memory growth).
pub const MAX_REACTIVE_SUBSCRIPTIONS: usize = 100_000;
/// Maximum exact point keys, and maximum ranges, kept per ReadSet before collapsing to coarser ones.
pub const MAX_KEYS_PER_READ_SET: usize = 16_384;
/// A table with more of them than this is then watched as a whole.
const MAX_KEYS_PER_TABLE: usize = MAX_KEYS_PER_READ_SET / 16;

/// Rich durable commit event emitted after the WAL `fsync` barrier completes.
#[derive(Debug, Clone)]
pub struct CommitEvent {
    pub branch: String,
    pub commit_id: CommitId,
    pub timestamp_ms: u64,
    /// Sorted, deduplicated keys written or deleted in this commit.
    pub written_keys: Vec<Vec<u8>>,
    /// True for full-branch mutations (merge, reset, snapshot restore) that invalidate
    /// every active subscription on `branch`.
    pub full_branch_invalidation: bool,
}

/// Half-open key range `[start, end)` where `None` means unbounded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRange {
    pub start: Option<Vec<u8>>,
    pub end: Option<Vec<u8>>,
}

impl KeyRange {
    pub fn new(start: Option<Vec<u8>>, end: Option<Vec<u8>>) -> Self {
        Self { start, end }
    }

    /// Sort ranges and join those that overlap or touch.
    pub fn merge(ranges: &mut Vec<Self>) {
        ranges.sort_by(|a, b| a.start.cmp(&b.start));
        ranges.dedup_by(|r, last| {
            let overlaps = match (&last.end, &r.start) {
                (None, _) | (_, None) => true,
                (Some(end), Some(start)) => start <= end,
            };
            if overlaps && last.end.is_some() && (r.end.is_none() || r.end > last.end) {
                last.end = r.end.take();
            }
            overlaps
        });
    }

    /// Is `key` in one of `ranges`, which come from [`Self::merge`]?
    pub fn any_contains(ranges: &[Self], key: &[u8]) -> bool {
        let after = ranges.partition_point(|r| r.start.as_deref().is_none_or(|s| s <= key));
        after > 0 && ranges[after - 1].contains(key)
    }

    #[inline]
    pub fn contains(&self, key: &[u8]) -> bool {
        let ge_start = match &self.start {
            Some(s) => key >= s.as_slice(),
            None => true,
        };
        if !ge_start {
            return false;
        }
        match &self.end {
            Some(e) => key < e.as_slice(),
            None => true,
        }
    }

    /// Returns true if any key in the sorted slice `sorted_keys` falls within `[start, end)`.
    pub fn intersects_sorted(&self, sorted_keys: &[Vec<u8>]) -> bool {
        if sorted_keys.is_empty() {
            return false;
        }
        let idx = match &self.start {
            Some(s) => sorted_keys.partition_point(|k| k.as_slice() < s.as_slice()),
            None => 0,
        };
        if idx >= sorted_keys.len() {
            return false;
        }
        match &self.end {
            Some(e) => sorted_keys[idx].as_slice() < e.as_slice(),
            None => true,
        }
    }
}

/// The part of a key that says which table's rows or index entries it belongs to: the database, the
/// kind of entry and the table id.
fn table_prefix(key: &[u8]) -> &[u8] {
    let database = key.len() - strip_database_prefix(key).len();
    &key[..key.len().min(database + 5)]
}

/// Union of all keys and key ranges read by a reactive transaction (across one or many queries).
#[derive(Debug, Clone)]
pub struct ReadSet {
    pub branch: String,
    pub commit_id: CommitId,
    pub keys: HashSet<Vec<u8>>,
    pub ranges: Vec<KeyRange>,
    /// Table names for which an unindexed full-table scan occurred (for dev warnings / guardrails).
    pub full_table_scans: Vec<String>,
}

impl ReadSet {
    pub fn new(branch: impl Into<String>, commit_id: CommitId) -> Self {
        Self {
            branch: branch.into(),
            commit_id,
            keys: HashSet::new(),
            ranges: Vec::new(),
            full_table_scans: Vec::new(),
        }
    }

    pub fn record_key(&mut self, key: Vec<u8>) {
        self.keys.insert(key);
    }

    pub fn record_range(&mut self, start: Option<Vec<u8>>, end: Option<Vec<u8>>) {
        self.ranges.push(KeyRange::new(start, end));
    }

    pub fn record_full_table_scan(&mut self, table_name: impl Into<String>) {
        let name = table_name.into();
        if !self.full_table_scans.iter().any(|t| t == &name) {
            self.full_table_scans.push(name);
        }
    }

    /// Sort and coalesce overlapping/adjacent ranges so commit matching stays fast.
    /// Enforces `MAX_KEYS_PER_READ_SET` to keep per-subscription memory strictly bounded.
    pub fn normalize(&mut self) {
        KeyRange::merge(&mut self.ranges);
        if self.keys.len() > MAX_KEYS_PER_READ_SET || self.ranges.len() > MAX_KEYS_PER_READ_SET {
            self.watch_whole_tables();
        }
        if self.keys.len() > MAX_KEYS_PER_READ_SET || self.ranges.len() > MAX_KEYS_PER_READ_SET {
            self.keys.clear();
            self.ranges = vec![KeyRange::new(None, None)];
        }
        self.full_table_scans.sort();
        self.full_table_scans.dedup();
    }

    /// Replace the keys and ranges of tables that have many of them by all of the table.
    fn watch_whole_tables(&mut self) {
        let starts = self.ranges.iter().filter_map(|r| r.start.as_ref());
        let mut tables: HashMap<Vec<u8>, usize> = HashMap::new();
        for key in self.keys.iter().chain(starts) {
            *tables.entry(table_prefix(key).to_vec()).or_default() += 1;
        }
        tables.retain(|_, n| *n > MAX_KEYS_PER_TABLE);
        self.keys.retain(|k| !tables.contains_key(table_prefix(k)));
        let whole = tables.into_keys().map(|table| {
            let end = next_prefix(&table);
            KeyRange::new(Some(table), end)
        });
        self.ranges.extend(whole);
        KeyRange::merge(&mut self.ranges);
    }

    /// True if `event` may affect any key or range in this `ReadSet`.
    pub fn intersects(&self, event: &CommitEvent) -> bool {
        if self.branch != event.branch {
            return false;
        }
        if event.full_branch_invalidation {
            return true;
        }
        if event.written_keys.is_empty() {
            return false;
        }
        // Check exact point reads first (fast O(min(|W|, |R|))).
        if !self.keys.is_empty() {
            if event.written_keys.len() <= self.keys.len() {
                for wk in &event.written_keys {
                    if self.keys.contains(wk) {
                        return true;
                    }
                }
            } else {
                for rk in &self.keys {
                    if event.written_keys.binary_search(rk).is_ok() {
                        return true;
                    }
                }
            }
        }
        // Check scanned key ranges using binary search over sorted `written_keys`.
        for range in &self.ranges {
            if range.intersects_sorted(&event.written_keys) {
                return true;
            }
        }
        false
    }
}

/// JSON-serializable summary returned by `kvist_register_read_set(sub_id)`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RegisterSummary {
    pub id: String,
    pub branch: String,
    pub commit_id: u64,
    pub keys: usize,
    pub ranges: usize,
    pub full_table_scans: Vec<String>,
    /// True if a concurrent commit landed between reading the snapshot and registering this ReadSet
    /// whose writes intersect this ReadSet (caller should re-evaluate at `head_commit`).
    #[serde(default)]
    pub stale: bool,
    /// Current branch head at the moment of registration.
    #[serde(default)]
    pub head_commit: u64,
}

/// Concurrent in-memory registry of active reactive `ReadSet`s scoped to a `KvistStore`.
///
/// Subscription IDs are chosen by clients, so they are scoped to a branch: a client can never
/// replace or remove another branch's subscription by reusing its ID.
#[derive(Default)]
pub struct ReactiveRegistry {
    /// `branch -> (sub_id -> ReadSet)`
    by_branch: RwLock<HashMap<String, HashMap<String, ReadSet>>>,
}

impl ReactiveRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register (or replace) a subscription's `ReadSet`.
    pub fn register(&self, id: impl Into<String>, read_set: ReadSet) -> RegisterSummary {
        let head = read_set.commit_id.0;
        self.try_register(id, read_set, false, head)
            .expect("register within subscription cap")
    }

    /// Register (or replace) a subscription's `ReadSet` with bounded capacity & staleness metadata.
    pub fn try_register(
        &self,
        id: impl Into<String>,
        mut read_set: ReadSet,
        stale: bool,
        head_commit: u64,
    ) -> std::result::Result<RegisterSummary, &'static str> {
        let id = id.into();
        read_set.normalize();
        let summary = RegisterSummary {
            id: id.clone(),
            branch: read_set.branch.clone(),
            commit_id: read_set.commit_id.0,
            keys: read_set.keys.len(),
            ranges: read_set.ranges.len(),
            full_table_scans: read_set.full_table_scans.clone(),
            stale,
            head_commit,
        };

        let mut by_branch = self.by_branch.write().unwrap();
        let exists = by_branch
            .get(&read_set.branch)
            .is_some_and(|subs| subs.contains_key(&id));
        if !exists
            && by_branch.values().map(HashMap::len).sum::<usize>() >= MAX_REACTIVE_SUBSCRIPTIONS
        {
            return Err("reactive subscription limit reached for store");
        }
        by_branch
            .entry(read_set.branch.clone())
            .or_default()
            .insert(id, read_set);
        Ok(summary)
    }

    /// Remove one of `branch`'s subscriptions. Returns `true` if it existed.
    pub fn unregister(&self, branch: &str, id: &str) -> bool {
        let mut by_branch = self.by_branch.write().unwrap();
        let Some(subs) = by_branch.get_mut(branch) else {
            return false;
        };
        let existed = subs.remove(id).is_some();
        if subs.is_empty() {
            by_branch.remove(branch);
        }
        existed
    }

    /// Remove `branch`'s subscriptions whose ID starts with `prefix` (useful when a backend
    /// server disconnects).
    pub fn unregister_by_prefix(&self, branch: &str, prefix: &str) -> usize {
        let mut by_branch = self.by_branch.write().unwrap();
        let Some(subs) = by_branch.get_mut(branch) else {
            return 0;
        };
        let before = subs.len();
        subs.retain(|id, _| !id.starts_with(prefix));
        let removed = before - subs.len();
        if subs.is_empty() {
            by_branch.remove(branch);
        }
        removed
    }

    /// Remove every subscription on a deleted branch.
    pub fn remove_branch(&self, branch: &str) {
        self.by_branch.write().unwrap().remove(branch);
    }

    /// Return all sorted subscription IDs on `event.branch` whose `ReadSet` intersects `event`.
    pub fn match_commit(&self, event: &CommitEvent) -> Vec<String> {
        let by_branch = self.by_branch.read().unwrap();
        let Some(subs) = by_branch.get(&event.branch) else {
            return Vec::new();
        };
        let mut matched: Vec<String> = subs
            .iter()
            .filter(|(_, rs)| rs.intersects(event))
            .map(|(id, _)| id.clone())
            .collect();
        matched.sort();
        matched
    }

    pub fn active_count(&self) -> usize {
        self.by_branch
            .read()
            .unwrap()
            .values()
            .map(HashMap::len)
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_set_normalizes_and_intersects_accurately() {
        let reg = ReactiveRegistry::new();

        // Sub A watches org_a index range [idx:org_a, idx:org_b) + point key row:member:alice
        let mut rs_a = ReadSet::new("main", CommitId(10));
        rs_a.record_key(b"row:member:alice".to_vec());
        rs_a.record_range(Some(b"idx:org_a:".to_vec()), Some(b"idx:org_a;".to_vec()));
        rs_a.record_range(Some(b"idx:org_a:1".to_vec()), Some(b"idx:org_a:9".to_vec())); // overlaps
        let summary_a = reg.register("sub_a", rs_a);
        assert_eq!(summary_a.ranges, 1);
        assert_eq!(summary_a.keys, 1);

        // Sub B watches org_b index range
        let mut rs_b = ReadSet::new("main", CommitId(10));
        rs_b.record_range(Some(b"idx:org_b:".to_vec()), Some(b"idx:org_b;".to_vec()));
        reg.register("sub_b", rs_b);

        // Sub C watches another branch
        let mut rs_c = ReadSet::new("exp", CommitId(10));
        rs_c.record_range(Some(b"idx:org_a:".to_vec()), Some(b"idx:org_a;".to_vec()));
        reg.register("sub_c", rs_c);

        // Write in org_b only wakes sub_b
        let ev_b = CommitEvent {
            branch: "main".into(),
            commit_id: CommitId(11),
            timestamp_ms: 1000,
            written_keys: vec![b"idx:org_b:order42".to_vec(), b"row:order:42".to_vec()],
            full_branch_invalidation: false,
        };
        assert_eq!(reg.match_commit(&ev_b), vec!["sub_b"]);

        // Revoking Alice's membership wakes sub_a even though orders didn't change
        let ev_alice = CommitEvent {
            branch: "main".into(),
            commit_id: CommitId(12),
            timestamp_ms: 1001,
            written_keys: vec![b"row:member:alice".to_vec()],
            full_branch_invalidation: false,
        };
        assert_eq!(reg.match_commit(&ev_alice), vec!["sub_a"]);

        // Full-branch invalidation (merge/reset) wakes all subs on `main`, not `exp`
        let ev_merge = CommitEvent {
            branch: "main".into(),
            commit_id: CommitId(13),
            timestamp_ms: 1002,
            written_keys: vec![],
            full_branch_invalidation: true,
        };
        assert_eq!(reg.match_commit(&ev_merge), vec!["sub_a", "sub_b"]);

        // Another branch can neither replace nor remove these subscriptions.
        reg.register("sub_a", ReadSet::new("exp", CommitId(10)));
        assert_eq!(reg.match_commit(&ev_alice), vec!["sub_a"]);
        assert!(!reg.unregister("exp", "sub_b"));
        assert_eq!(reg.unregister_by_prefix("exp", "sub_"), 2);
        assert_eq!(reg.match_commit(&ev_merge), vec!["sub_a", "sub_b"]);

        assert!(reg.unregister("main", "sub_a"));
        reg.remove_branch("main");
        assert_eq!(reg.active_count(), 0);
    }

    #[test]
    fn many_keys_of_a_table_are_watched_as_the_table() {
        let key = |db: &[u8], kind: u8, table: u32, n: u32| {
            [db, &[kind], &table.to_be_bytes(), &n.to_be_bytes()].concat()
        };
        let other_db = b"\x10shop\0".as_slice();
        for db in [b"".as_slice(), other_db] {
            let woken = |rs: &ReadSet, key: Vec<u8>| {
                rs.intersects(&CommitEvent {
                    branch: "main".into(),
                    commit_id: CommitId(11),
                    timestamp_ms: 0,
                    written_keys: vec![key],
                    full_branch_invalidation: false,
                })
            };
            let mut rs = ReadSet::new("main", CommitId(10));
            for n in 0..20_000 {
                // Every second row of table 7, and every second entry of an index on table 8.
                rs.record_key(key(db, 2, 7, n * 2));
                rs.record_range(Some(key(db, 3, 8, n * 2)), Some(key(db, 3, 8, n * 2 + 1)));
            }
            rs.record_key(key(db, 2, 9, 5));
            rs.normalize();
            assert_eq!((rs.keys.len(), rs.ranges.len()), (1, 2));
            // Nothing that was read is missed.
            for (kind, table) in [(2, 7), (3, 8)] {
                for n in [0, 20_000, 39_998] {
                    assert!(woken(&rs, key(db, kind, table, n)));
                }
            }
            assert!(woken(&rs, key(db, 2, 9, 5)));
            // Other tables, databases and rows are left alone.
            for (kind, table) in [(2, 6), (2, 8), (3, 7), (3, 9), (2, 9)] {
                assert!(!woken(&rs, key(db, kind, table, 1)), "{kind} {table}");
            }
            assert!(!woken(&rs, key(b"\x10blog\0", 2, 7, 0)));
        }
        // Too many tables for that.
        let mut rs = ReadSet::new("main", CommitId(10));
        (0..20_000).for_each(|n| rs.record_key(key(b"", 2, n, 1)));
        rs.normalize();
        assert_eq!(rs.ranges, [KeyRange::new(None, None)]);
    }

    #[test]
    fn merged_ranges_contain_the_same_keys() {
        let key = |n: u64| (n != 0).then(|| vec![n as u8]);
        let mut seed = 7u64;
        let mut next = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) % n
        };
        for _ in 0..2_000 {
            // With open ends, and with ranges that end before they start.
            let ranges: Vec<KeyRange> = (0..next(6))
                .map(|_| {
                    let start = next(30);
                    KeyRange::new(key(start), key((start + next(8)).saturating_sub(2)))
                })
                .collect();
            let mut merged = ranges.clone();
            KeyRange::merge(&mut merged);
            for k in 0..40u8 {
                let want = ranges.iter().any(|r| r.contains(&[k]));
                assert_eq!(
                    KeyRange::any_contains(&merged, &[k]),
                    want,
                    "{k} {ranges:?}"
                );
            }
        }
    }
}

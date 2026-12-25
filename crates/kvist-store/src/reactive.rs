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

/// Maximum active reactive subscriptions allowed per store (prevents unbounded memory growth).
pub const MAX_REACTIVE_SUBSCRIPTIONS: usize = 100_000;
/// Maximum exact point keys kept per ReadSet before collapsing to a coarse full-branch range.
pub const MAX_KEYS_PER_READ_SET: usize = 16_384;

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
        if self.keys.len() > MAX_KEYS_PER_READ_SET {
            self.keys.clear();
            self.ranges.clear();
            self.ranges.push(KeyRange::new(None, None));
        }
        if self.ranges.len() <= 1 {
            self.full_table_scans.sort();
            self.full_table_scans.dedup();
            return;
        }
        self.ranges.sort_by(|a, b| a.start.cmp(&b.start));
        let mut merged: Vec<KeyRange> = Vec::with_capacity(self.ranges.len());
        for r in self.ranges.drain(..) {
            if let Some(last) = merged.last_mut() {
                let overlaps = match (&last.end, &r.start) {
                    (None, _) => true,
                    (Some(_), None) => true,
                    (Some(le), Some(rs)) => rs.as_slice() <= le.as_slice(),
                };
                if overlaps {
                    match (&last.end, &r.end) {
                        (None, _) => {}
                        (_, None) => last.end = None,
                        (Some(le), Some(re)) => {
                            if re.as_slice() > le.as_slice() {
                                last.end = Some(re.clone());
                            }
                        }
                    }
                    continue;
                }
            }
            merged.push(r);
        }
        self.ranges = merged;
        self.full_table_scans.sort();
        self.full_table_scans.dedup();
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
#[derive(Default)]
pub struct ReactiveRegistry {
    /// `branch -> (sub_id -> ReadSet)`
    by_branch: RwLock<HashMap<String, HashMap<String, ReadSet>>>,
    /// `sub_id -> branch` for O(1) unregister / branch rebind
    id_to_branch: RwLock<HashMap<String, String>>,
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
        let branch = read_set.branch.clone();

        let mut id_map = self.id_to_branch.write().unwrap();
        if !id_map.contains_key(&id) && id_map.len() >= MAX_REACTIVE_SUBSCRIPTIONS {
            return Err("reactive subscription limit reached for store");
        }
        let mut by_branch = self.by_branch.write().unwrap();
        if let Some(prev_branch) = id_map.insert(id.clone(), branch.clone())
            && prev_branch != branch
            && let Some(prev_map) = by_branch.get_mut(&prev_branch)
        {
            prev_map.remove(&id);
            if prev_map.is_empty() {
                by_branch.remove(&prev_branch);
            }
        }
        by_branch.entry(branch).or_default().insert(id, read_set);
        Ok(summary)
    }

    /// Remove a single subscription ID. Returns `true` if it existed.
    pub fn unregister(&self, id: &str) -> bool {
        let mut id_map = self.id_to_branch.write().unwrap();
        let Some(branch) = id_map.remove(id) else {
            return false;
        };
        let mut by_branch = self.by_branch.write().unwrap();
        if let Some(bmap) = by_branch.get_mut(&branch) {
            bmap.remove(id);
            if bmap.is_empty() {
                by_branch.remove(&branch);
            }
        }
        true
    }

    /// Remove all subscriptions whose ID starts with `prefix` (useful when a backend server disconnects).
    pub fn unregister_by_prefix(&self, prefix: &str) -> usize {
        let mut id_map = self.id_to_branch.write().unwrap();
        let to_remove: Vec<(String, String)> = id_map
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, b)| (k.clone(), b.clone()))
            .collect();
        if to_remove.is_empty() {
            return 0;
        }
        let mut by_branch = self.by_branch.write().unwrap();
        for (id, branch) in &to_remove {
            id_map.remove(id);
            if let Some(bmap) = by_branch.get_mut(branch) {
                bmap.remove(id);
                if bmap.is_empty() {
                    by_branch.remove(branch);
                }
            }
        }
        to_remove.len()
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
        self.id_to_branch.read().unwrap().len()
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

        assert_eq!(reg.unregister_by_prefix("sub_"), 3);
        assert_eq!(reg.active_count(), 0);
    }
}

//! Convex-inspired ReadSet tracking and O(log N) commit-key intersection for reactive SQL.
//!
//! Each reactive subscription registers the union of exact keys (`PREFIX_ROW`, `PREFIX_IDX`,
//! `PREFIX_CAT_*`, etc.) and half-open `[start, end)` key ranges scanned during a tracked
//! read transaction. On every durable commit, `ReactiveRegistry::match_commit` looks up
//! the commit's written keys in an index of what is read on that branch and returns only
//! the subscription IDs whose actual read data may have changed.

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, RwLock};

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

/// Half-open key range `[start, end)` where `None` means unbounded. Ordered by `start`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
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

type SubId = Arc<str>;

/// The subscriptions that read the same key or range. Usually only one.
enum Readers {
    One(SubId),
    Many(BTreeSet<SubId>),
}

impl Readers {
    fn insert(&mut self, id: &SubId) {
        match self {
            Self::One(first) if first == id => {}
            Self::One(first) => *self = Self::Many([first.clone(), id.clone()].into()),
            Self::Many(ids) => _ = ids.insert(id.clone()),
        }
    }

    /// Returns true if nobody is left.
    fn remove(&mut self, id: &str) -> bool {
        match self {
            Self::One(only) => &**only == id,
            Self::Many(ids) => {
                ids.remove(id);
                ids.is_empty()
            }
        }
    }

    fn iter(&self) -> impl Iterator<Item = &SubId> {
        let (one, many) = match self {
            Self::One(id) => (Some(id), None),
            Self::Many(ids) => (None, Some(ids)),
        };
        one.into_iter().chain(many.into_iter().flatten())
    }
}

/// Finds the readers of a `T`.
trait ReadIndex<T: ?Sized> {
    /// `item` then shares its memory with the index.
    fn add(&mut self, item: &mut Arc<T>, id: &SubId);
    fn remove(&mut self, item: &T, id: &str);

    /// Subscription `id` read `old` and now reads `new`. Both are sorted. Does nothing for what is
    /// in both, because a query that runs again mostly reads the same.
    fn replace(&mut self, old: &[Arc<T>], new: &mut [Arc<T>], id: &SubId)
    where
        T: Ord,
    {
        let mut old = old.iter().peekable();
        for item in new {
            while let Some(gone) = old.next_if(|o| *o < item) {
                self.remove(gone, id);
            }
            match old.next_if(|o| *o == item) {
                Some(same) => *item = same.clone(),
                None => self.add(item, id),
            }
        }
        for gone in old {
            self.remove(gone, id);
        }
    }
}

type KeyIndex = HashMap<Arc<[u8]>, Readers>;

impl ReadIndex<[u8]> for KeyIndex {
    fn add(&mut self, item: &mut Arc<[u8]>, id: &SubId) {
        match self.entry(item.clone()) {
            Entry::Occupied(mut e) => {
                *item = e.key().clone();
                e.get_mut().insert(id);
            }
            Entry::Vacant(e) => _ = e.insert(Readers::One(id.clone())),
        }
    }

    fn remove(&mut self, item: &[u8], id: &str) {
        if self.get_mut(item).is_some_and(|readers| readers.remove(id)) {
            HashMap::remove(self, item);
        }
    }
}

/// Ranges per block of a [`RangeIndex`]. A full one is split in two.
const MAX_BLOCK: usize = 128;

/// All ranges in order, in blocks that know how far their ranges reach. A search skips the blocks
/// that end before the key, and stops at the first range that starts after it.
#[derive(Default)]
struct RangeIndex {
    /// None of them is empty.
    blocks: Vec<RangeBlock>,
    len: usize,
}

struct RangeBlock {
    ranges: Vec<(Arc<KeyRange>, Readers)>,
    /// The range with the greatest end.
    longest: Arc<KeyRange>,
}

impl RangeBlock {
    fn new(ranges: Vec<(Arc<KeyRange>, Readers)>) -> Self {
        let mut longest = &ranges[0].0;
        for (range, _) in &ranges {
            if range.ends_after(longest) {
                longest = range;
            }
        }
        Self {
            longest: longest.clone(),
            ranges,
        }
    }
}

impl KeyRange {
    fn starts_after(&self, key: &[u8]) -> bool {
        self.start.as_deref().is_some_and(|s| s > key)
    }

    fn ends_after(&self, other: &Self) -> bool {
        match (&self.end, &other.end) {
            (_, None) => false,
            (None, _) => true,
            (Some(a), Some(b)) => a > b,
        }
    }
}

impl RangeIndex {
    /// The block that `range` belongs to, and its place there: `Err` if it is not there yet.
    fn find(&self, range: &KeyRange) -> (usize, Result<usize, usize>) {
        let after = (self.blocks).partition_point(|b| *b.ranges[0].0 <= *range);
        let at = after.saturating_sub(1);
        let place = self.blocks.get(at).map_or(Err(0), |b| {
            b.ranges.binary_search_by(|(r, _)| (**r).cmp(range))
        });
        (at, place)
    }

    fn iter(&self) -> impl Iterator<Item = &(Arc<KeyRange>, Readers)> {
        self.blocks.iter().flat_map(|b| &b.ranges)
    }

    /// Adds the readers of all ranges that contain `key`. Returns how many ranges it looked at.
    fn containing<'a>(&'a self, key: &[u8], readers: &mut Vec<&'a SubId>) -> usize {
        let started = (self.blocks).partition_point(|b| !b.ranges[0].0.starts_after(key));
        let reaches = |r: &KeyRange| r.end.as_deref().is_none_or(|end| key < end);
        let mut looked_at = 0;
        for block in self.blocks[..started]
            .iter()
            .filter(|b| reaches(&b.longest))
        {
            for (range, who) in &block.ranges {
                if range.starts_after(key) {
                    break;
                }
                looked_at += 1;
                if reaches(range) {
                    readers.extend(who.iter());
                }
            }
        }
        looked_at
    }
}

impl ReadIndex<KeyRange> for RangeIndex {
    fn add(&mut self, item: &mut Arc<KeyRange>, id: &SubId) {
        let (at, place) = self.find(item);
        match place {
            Ok(i) => {
                let (range, readers) = &mut self.blocks[at].ranges[i];
                *item = range.clone();
                readers.insert(id);
            }
            Err(i) => {
                self.len += 1;
                let entry = (item.clone(), Readers::One(id.clone()));
                let Some(block) = self.blocks.get_mut(at) else {
                    self.blocks.push(RangeBlock::new(vec![entry]));
                    return;
                };
                block.ranges.insert(i, entry);
                if item.ends_after(&block.longest) {
                    block.longest = item.clone();
                }
                if block.ranges.len() > MAX_BLOCK {
                    let mut ranges = std::mem::take(&mut block.ranges);
                    let second = ranges.split_off(MAX_BLOCK / 2);
                    *block = RangeBlock::new(ranges);
                    self.blocks.insert(at + 1, RangeBlock::new(second));
                }
            }
        }
    }

    fn remove(&mut self, item: &KeyRange, id: &str) {
        let (at, Ok(i)) = self.find(item) else {
            return;
        };
        let block = &mut self.blocks[at];
        if !block.ranges[i].1.remove(id) {
            return;
        }
        self.len -= 1;
        block.ranges.remove(i);
        if block.ranges.is_empty() {
            self.blocks.remove(at);
        } else if *block.longest == *item {
            *block = RangeBlock::new(std::mem::take(&mut block.ranges));
        }
    }
}

/// What one subscription reads, sorted and without duplicates.
#[derive(Default)]
struct Reads {
    keys: Vec<Arc<[u8]>>,
    ranges: Vec<Arc<KeyRange>>,
}

impl From<ReadSet> for Reads {
    fn from(read_set: ReadSet) -> Self {
        let mut keys: Vec<_> = read_set.keys.into_iter().map(Arc::from).collect();
        keys.sort_unstable();
        let mut ranges: Vec<_> = read_set.ranges.into_iter().map(Arc::new).collect();
        ranges.sort_unstable();
        ranges.dedup();
        Self { keys, ranges }
    }
}

impl Reads {
    /// Is one of the sorted keys `written` among them? Stops at the first.
    fn any_of(&self, written: &[Vec<u8>]) -> bool {
        let key_hit = if written.len() <= self.keys.len() {
            let read = |w: &Vec<u8>| self.keys.binary_search_by(|k| (**k).cmp(w)).is_ok();
            written.iter().any(read)
        } else {
            let was_written = |k: &Arc<[u8]>| written.binary_search_by(|w| (**w).cmp(k)).is_ok();
            self.keys.iter().any(was_written)
        };
        key_hit || self.ranges.iter().any(|r| r.intersects_sorted(written))
    }
}

/// The subscriptions of one branch. The indexes find the ones that a commit affects without looking
/// at the others.
#[derive(Default)]
struct BranchSubs {
    subs: HashMap<SubId, Reads>,
    keys: KeyIndex,
    ranges: RangeIndex,
}

impl BranchSubs {
    /// Returns what the subscription read before, so that the caller can free it without the lock.
    fn insert(&mut self, id: SubId, mut reads: Reads) -> Option<Reads> {
        // The indexes keep the first copy of the id, and `affected_by` needs all to be the same one.
        let (id, old) = match self.subs.remove_entry(&id) {
            Some((id, old)) => (id, Some(old)),
            None => (id, None),
        };
        let none = Reads::default();
        let Reads { keys, ranges } = old.as_ref().unwrap_or(&none);
        self.keys.replace(keys, &mut reads.keys, &id);
        self.ranges.replace(ranges, &mut reads.ranges, &id);
        self.subs.insert(id, reads);
        old
    }

    fn remove(&mut self, id: &str) -> bool {
        let Some(Reads { keys, ranges }) = self.subs.remove(id) else {
            return false;
        };
        for key in &keys {
            ReadIndex::remove(&mut self.keys, key, id);
        }
        for range in &ranges {
            self.ranges.remove(range, id);
        }
        true
    }

    /// Every subscription for which [`ReadSet::intersects`] is true, sorted.
    fn affected_by(&self, event: &CommitEvent) -> Vec<String> {
        let written = &event.written_keys;
        let hit = if event.full_branch_invalidation {
            self.subs.keys().collect()
        } else {
            (self.look_up(written)).unwrap_or_else(|| self.check_each(written))
        };
        let mut ids: Vec<String> = hit.into_iter().map(|id| id.to_string()).collect();
        ids.sort_unstable();
        ids
    }

    /// The readers of `written`, without the indexes.
    fn check_each(&self, written: &[Vec<u8>]) -> Vec<&SubId> {
        let subs = self.subs.iter().filter(|(_, reads)| reads.any_of(written));
        subs.map(|(id, _)| id).collect()
    }

    /// The readers of `written`, from the indexes. `None` if that is more work than a look at each
    /// subscription: when many read the same, it finds each of them again for every written key.
    fn look_up(&self, written: &[Vec<u8>]) -> Option<Vec<&SubId>> {
        let max_work = 2 * (self.subs.len() + self.ranges.len);
        let mut hit: Vec<&SubId> = Vec::new();
        // Go through the shorter side and look things up in the longer one.
        if written.len() <= self.keys.len() {
            for readers in written.iter().filter_map(|k| self.keys.get(k.as_slice())) {
                hit.extend(readers.iter());
                if hit.len() > max_work {
                    return None;
                }
            }
        } else {
            for (key, readers) in &self.keys {
                if written.binary_search_by(|w| w.as_slice().cmp(key)).is_ok() {
                    hit.extend(readers.iter());
                    if hit.len() > max_work {
                        return None;
                    }
                }
            }
        }
        // A search reads up to a block or two, so many of them cost more than all ranges.
        if written.len() <= self.ranges.len / 16 {
            let mut looked_at = 0;
            for key in written {
                looked_at += self.ranges.containing(key, &mut hit);
                if looked_at.max(hit.len()) > max_work {
                    return None;
                }
            }
        } else {
            for (range, readers) in self.ranges.iter() {
                if range.intersects_sorted(written) {
                    hit.extend(readers.iter());
                    if hit.len() > max_work {
                        return None;
                    }
                }
            }
        }
        // Most are found through several keys. An id has only one address.
        hit.sort_unstable_by_key(|id| id.as_ptr());
        hit.dedup_by_key(|id| id.as_ptr());
        Some(hit)
    }
}

/// Concurrent in-memory registry of active reactive `ReadSet`s scoped to a `KvistStore`.
///
/// Subscription IDs are chosen by clients, so they are scoped to a branch: a client can never
/// replace or remove another branch's subscription by reusing its ID.
#[derive(Default)]
pub struct ReactiveRegistry {
    by_branch: RwLock<HashMap<String, BranchSubs>>,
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
            full_table_scans: std::mem::take(&mut read_set.full_table_scans),
            stale,
            head_commit,
        };
        // Commits wait for the lock below, so everything else happens outside of it.
        let reads = Reads::from(read_set);

        let mut by_branch = self.by_branch.write().unwrap();
        let exists = by_branch
            .get(&summary.branch)
            .is_some_and(|b| b.subs.contains_key(id.as_str()));
        if !exists
            && by_branch.values().map(|b| b.subs.len()).sum::<usize>() >= MAX_REACTIVE_SUBSCRIPTIONS
        {
            return Err("reactive subscription limit reached for store");
        }
        let old = by_branch
            .entry(summary.branch.clone())
            .or_default()
            .insert(id.into(), reads);
        drop(by_branch);
        drop(old);
        Ok(summary)
    }

    /// Remove one of `branch`'s subscriptions. Returns `true` if it existed.
    pub fn unregister(&self, branch: &str, id: &str) -> bool {
        let mut by_branch = self.by_branch.write().unwrap();
        let Some(subs) = by_branch.get_mut(branch) else {
            return false;
        };
        let existed = subs.remove(id);
        if subs.subs.is_empty() {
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
        let ids = subs.subs.keys().filter(|id| id.starts_with(prefix));
        let ids: Vec<SubId> = ids.cloned().collect();
        for id in &ids {
            subs.remove(id);
        }
        if subs.subs.is_empty() {
            by_branch.remove(branch);
        }
        ids.len()
    }

    /// Remove every subscription on a deleted branch.
    pub fn remove_branch(&self, branch: &str) {
        self.by_branch.write().unwrap().remove(branch);
    }

    /// Return all sorted subscription IDs on `event.branch` whose `ReadSet` intersects `event`.
    pub fn match_commit(&self, event: &CommitEvent) -> Vec<String> {
        let by_branch = self.by_branch.read().unwrap();
        (by_branch.get(&event.branch)).map_or_else(Vec::new, |subs| subs.affected_by(event))
    }

    pub fn active_count(&self) -> usize {
        let by_branch = self.by_branch.read().unwrap();
        by_branch.values().map(|b| b.subs.len()).sum()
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

    /// The index finds exactly what a look at every read set finds.
    #[test]
    fn matches_the_same_subscriptions_as_a_full_scan() {
        use rand::rngs::StdRng;
        use rand::{Rng, SeedableRng};

        // Few different keys, so that much is shared, with keys that are prefixes of others.
        fn key(rng: &mut StdRng) -> Vec<u8> {
            let len = rng.random_range(0..=3);
            (0..len).map(|_| rng.random_range(0..12)).collect()
        }
        fn read_set(rng: &mut StdRng, branch: &str, size: usize) -> ReadSet {
            let mut rs = ReadSet::new(branch, CommitId(1));
            for _ in 0..rng.random_range(0..=size) {
                rs.record_key(key(rng));
            }
            for _ in 0..rng.random_range(0..=size) {
                let start = key(rng);
                // Short ranges, long ones, open ones and ones that end before they start.
                let end = match rng.random_range(0..4) {
                    0 => next_prefix(&start),
                    1 => Some([start.as_slice(), &[rng.random_range(0..12)]].concat()),
                    _ => Some(key(rng)),
                };
                let open = rng.random_range(0..200);
                rs.record_range((open != 0).then_some(start), end.filter(|_| open != 1));
            }
            rs
        }

        for seed in 0..24 {
            let mut rng = StdRng::seed_from_u64(seed);
            let subs = [5, 60, 400][seed as usize % 3];
            let reads = [2, 6][seed as usize % 2];
            let reg = ReactiveRegistry::new();
            let mut plain: HashMap<(String, String), ReadSet> = HashMap::new();
            for step in 0..subs * 3 {
                let branch = if rng.random_bool(0.8) { "main" } else { "dev" }.to_string();
                let id = format!("s{}", rng.random_range(0..subs));
                match rng.random_range(0..100) {
                    0..70 => {
                        let mut rs = read_set(&mut rng, &branch, reads);
                        // Often most of what it read before.
                        if let Some(old) = plain.get(&(branch.clone(), id.clone()))
                            && rng.random_bool(0.7)
                        {
                            rs.keys.extend(old.keys.iter().skip(1).cloned());
                            rs.ranges.extend(old.ranges.iter().skip(1).cloned());
                        }
                        reg.register(id.clone(), rs.clone());
                        plain.insert((branch, id), rs);
                    }
                    70..98 => {
                        let existed = plain.remove(&(branch.clone(), id.clone())).is_some();
                        assert_eq!(reg.unregister(&branch, &id), existed);
                    }
                    98 => {
                        let before = plain.len();
                        plain.retain(|(b, i), _| *b != branch || !i.starts_with(&id));
                        assert_eq!(reg.unregister_by_prefix(&branch, &id), before - plain.len());
                    }
                    _ if rng.random_bool(0.05) => {
                        plain.retain(|(b, _), _| *b != branch);
                        reg.remove_branch(&branch);
                    }
                    _ => {}
                }
                assert_eq!(reg.active_count(), plain.len());
                if step % (subs / 5) != 0 {
                    continue;
                }
                for branch in ["main", "dev", "other"] {
                    for written in [0, 1, 3, 40, 400] {
                        let mut written: Vec<_> = (0..written).map(|_| key(&mut rng)).collect();
                        written.sort();
                        written.dedup();
                        let ev = CommitEvent {
                            branch: branch.into(),
                            commit_id: CommitId(2),
                            timestamp_ms: 0,
                            written_keys: written,
                            full_branch_invalidation: rng.random_ratio(1, 20),
                        };
                        let mut want: Vec<_> = (plain.iter())
                            .filter(|(_, rs)| rs.intersects(&ev))
                            .map(|((_, id), _)| id.clone())
                            .collect();
                        want.sort();
                        assert_eq!(reg.match_commit(&ev), want, "seed {seed} step {step}");
                        // Random reads seldom overlap enough to be checked one by one.
                        if let Some(subs) = reg.by_branch.read().unwrap().get(branch)
                            && !ev.full_branch_invalidation
                        {
                            let mut each: Vec<_> = (subs.check_each(&ev.written_keys).into_iter())
                                .map(|id| id.to_string())
                                .collect();
                            each.sort();
                            assert_eq!(each, want, "seed {seed} step {step}");
                        }
                    }
                }
            }
            // Nothing stays behind.
            for (branch, id) in plain.into_keys() {
                for subs in reg.by_branch.read().unwrap().values() {
                    let blocks = &subs.ranges.blocks;
                    assert_eq!(subs.ranges.len, subs.ranges.iter().count());
                    assert!(
                        blocks
                            .iter()
                            .all(|b| (1..=MAX_BLOCK).contains(&b.ranges.len()))
                    );
                    assert!(subs.ranges.iter().is_sorted_by_key(|(r, _)| r));
                }
                assert!(reg.unregister(&branch, &id));
            }
            assert!(reg.by_branch.read().unwrap().is_empty());
        }
    }

    /// Many subscriptions that read the same are checked one by one instead of once per key.
    #[test]
    fn overlapping_reads_are_not_collected_for_every_written_key() {
        let key = |kind: u8, n: u32| [&[kind], n.to_be_bytes().as_slice()].concat();
        type Read = fn(u32) -> ReadSet;
        let reads: [(&str, Read); 3] = [
            ("everything after a cursor", |i| {
                let mut rs = ReadSet::new("main", CommitId(1));
                rs.record_range(Some(vec![1, 0, 0, (i >> 8) as u8, i as u8]), Some(vec![2]));
                rs
            }),
            ("the same rows", |i| {
                let mut rs = ReadSet::new("main", CommitId(1));
                let rows = if i % 3 == 0 {
                    5_000..5_100
                } else {
                    1_000..1_100u32
                };
                rows.for_each(|n| rs.record_key([&[1], n.to_be_bytes().as_slice()].concat()));
                rs
            }),
            // One range that reaches far makes a search go through all of its block.
            ("a long range among many short ones", |i| {
                let mut rs = ReadSet::new("main", CommitId(1));
                let start = vec![1, 0, 0, (i >> 8) as u8, i as u8];
                let end = [start.as_slice(), &[0]].concat();
                rs.record_range(Some(start), Some(if i % 100 == 0 { vec![2] } else { end }));
                rs
            }),
        ];
        for (name, read) in reads {
            let reg = ReactiveRegistry::new();
            let plain: Vec<_> = (0..4_000).map(|i| (i.to_string(), read(i))).collect();
            for (id, rs) in &plain {
                reg.register(id.clone(), rs.clone());
            }
            for (written, one_by_one) in [
                (vec![key(1, 1_050)], false),
                ((1_000..1_100).map(|n| key(1, n)).collect(), true),
                (
                    (3_900..4_100).map(|n| key(1, n)).collect(),
                    name != "the same rows",
                ),
                ((0..200).map(|n| key(3, n)).collect(), false),
            ] {
                let by_branch = reg.by_branch.read().unwrap();
                let looked_up = by_branch["main"].look_up(&written);
                assert_eq!(looked_up.is_none(), one_by_one, "{name} {}", written.len());
                let ev = CommitEvent {
                    branch: "main".into(),
                    commit_id: CommitId(2),
                    timestamp_ms: 0,
                    written_keys: written,
                    full_branch_invalidation: false,
                };
                let hit = plain.iter().filter(|(_, rs)| rs.intersects(&ev));
                let mut want: Vec<_> = hit.map(|(id, _)| id.clone()).collect();
                want.sort();
                assert_eq!(by_branch["main"].affected_by(&ev), want, "{name}");
            }
        }
    }

    /// With many subscriptions, a commit looks only at the few ranges near the written key.
    #[test]
    fn a_search_skips_most_ranges() {
        let mut index = RangeIndex::default();
        let key = |n: u32| n.to_be_bytes().to_vec();
        for n in 0..20_000 {
            // In an order that is not sorted.
            let n = n * 7_919 % 20_000 * 10;
            let range = KeyRange::new(Some(key(n)), Some(key(n + 5)));
            index.add(&mut Arc::new(range), &n.to_string().into());
        }
        assert_eq!(index.len, 20_000);
        for n in [0, 50_000, 199_990] {
            let near = (index.blocks.iter())
                .filter(|b| !b.ranges[0].0.starts_after(&key(n)))
                .filter(|b| b.longest.end.as_deref().is_none_or(|end| *key(n) < *end))
                .count();
            assert_eq!(near, 1);
            let mut found = Vec::new();
            assert!(index.containing(&key(n), &mut found) <= MAX_BLOCK);
            index.containing(&key(n + 5), &mut found);
            assert_eq!(found, [&SubId::from(n.to_string())]);
        }
    }
}

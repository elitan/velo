use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{Result, StoreError};
use crate::page::PageId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CommitId(pub u64);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitNode {
    pub id: CommitId,
    pub parent: Option<CommitId>,
    pub second_parent: Option<CommitId>,
    pub root_page: PageId,
    pub timestamp_ms: u64,
    pub message: String,
}

/// Version of the schemas on one branch, shared by everyone who holds a clone. Only kept in memory.
///
/// No two branches and no two states of a branch ever have the same version, not even after the
/// branch was deleted and another one took its name. So equal versions mean equal schemas.
#[derive(Debug, Clone)]
pub struct CatalogVersion(Arc<AtomicU64>);

impl CatalogVersion {
    fn next() -> u64 {
        // 0 is left to those who have no version.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    #[inline]
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    pub(crate) fn bump(&self) {
        self.0.store(Self::next(), Ordering::Release);
    }
}

impl Default for CatalogVersion {
    fn default() -> Self {
        Self(Arc::new(AtomicU64::new(Self::next())))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchInfo {
    pub name: String,
    pub head: CommitId,
    pub created_at_ms: u64,
    /// Never reused, so it tells a branch apart from a later one with the same name.
    pub id: u64,
    /// Changes with every DDL write, reset, restore and merge into this branch.
    #[serde(skip)]
    pub catalog: CatalogVersion,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotInfo {
    pub name: String,
    pub commit: CommitId,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeStrategy {
    AbortOnConflict,
    SourceWins,
    TargetWins,
}

/// 64-bit Commit / Branch / Snapshot DAG + Free-page allocator state.
/// Persisted atomically on checkpoint as a linked chain of `PageKind::Meta` pages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DagState {
    pub default_branch: String,
    pub next_commit_id: u64,
    pub next_branch_id: u64,
    pub commits: BTreeMap<u64, CommitNode>,
    pub branches: BTreeMap<String, BranchInfo>,
    pub snapshots: BTreeMap<String, SnapshotInfo>,
    pub free_pages: Vec<PageId>,
    /// Commits before this time may have been pruned, so time travel cannot go back further.
    pub history_floor_ms: u64,
    /// Durable high-water mark for implicit row IDs allocated to keyless tables.
    #[serde(default)]
    pub next_implicit_rowid: u64,
    /// For each restore: the head of the branch right before it. Not a parent, as merges must not
    /// take what was undone for merged. Time travel and pruning do follow it.
    #[serde(default)]
    pub undone: BTreeMap<CommitId, CommitId>,
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

impl DagState {
    pub fn initial(now_ms: u64) -> Self {
        let root_commit = CommitNode {
            id: CommitId(1),
            parent: None,
            second_parent: None,
            root_page: 0,
            timestamp_ms: now_ms,
            message: "initial commit".into(),
        };
        let mut commits = BTreeMap::new();
        commits.insert(1, root_commit);
        let mut branches = BTreeMap::new();
        branches.insert(
            "main".into(),
            BranchInfo {
                name: "main".into(),
                head: CommitId(1),
                created_at_ms: now_ms,
                id: 1,
                catalog: CatalogVersion::default(),
            },
        );
        Self {
            default_branch: "main".into(),
            next_commit_id: 2,
            next_branch_id: 2,
            commits,
            branches,
            snapshots: BTreeMap::new(),
            free_pages: Vec::new(),
            history_floor_ms: 0,
            next_implicit_rowid: 0,
            undone: BTreeMap::new(),
        }
    }

    pub fn branch(&self, name: &str) -> Result<&BranchInfo> {
        self.branches
            .get(name)
            .ok_or_else(|| StoreError::BranchNotFound(name.to_string()))
    }

    pub fn commit(&self, id: CommitId) -> Result<&CommitNode> {
        self.commits
            .get(&id.0)
            .ok_or(StoreError::CommitNotFound(id.0))
    }

    pub fn add_commit(
        &mut self,
        parent: Option<CommitId>,
        second_parent: Option<CommitId>,
        root_page: PageId,
        timestamp_ms: u64,
        message: String,
    ) -> CommitId {
        let id = CommitId(self.next_commit_id);
        debug_assert!(
            parent.max(second_parent) < Some(id),
            "parents must be older than the commit: find_lca relies on it"
        );
        self.next_commit_id += 1;
        self.commits.insert(
            id.0,
            CommitNode {
                id,
                parent,
                second_parent,
                root_page,
                timestamp_ms,
                message,
            },
        );
        id
    }

    /// Give `branch` the content of `commit` again, and remember what that undoes.
    pub fn add_restore(
        &mut self,
        branch: &str,
        commit: CommitId,
        timestamp_ms: u64,
        message: String,
    ) -> Result<CommitId> {
        let head = self.branch(branch)?.head;
        let root = self.commit(commit)?.root_page;
        let id = self.add_commit(Some(commit), None, root, timestamp_ms, message);
        self.undone.insert(id, head);
        let b = self.branches.get_mut(branch).unwrap();
        b.head = id;
        b.catalog.bump();
        Ok(id)
    }

    /// What was the head of the branch before `node`.
    fn previous(&self, node: &CommitNode) -> Option<CommitId> {
        self.undone.get(&node.id).copied().or(node.parent)
    }

    /// Find the Lowest Common Ancestor (LCA) of two commits in the Commit DAG: of all commits that
    /// both descend from, the one with the largest id.
    ///
    /// WAL replay repeats merges with this function, so its choice must never change.
    pub fn find_lca(&self, a: CommitId, b: CommitId) -> Result<CommitId> {
        self.walk_to_lca(a, b)
            .0
            .ok_or(StoreError::NoCommonAncestor(a.0, b.0))
    }

    /// The LCA, and how many commits it took to find it.
    ///
    /// Commit ids only grow along parent links. So walking both histories together, largest id
    /// first, sees every descendant of a commit before the commit itself, and the first one
    /// reached from both sides is the largest shared one. Nothing older than it is looked at.
    fn walk_to_lca(&self, a: CommitId, b: CommitId) -> (Option<CommitId>, usize) {
        const BOTH: u8 = 0b11;
        let mut queue = BinaryHeap::from([(a, 0b01), (b, 0b10)]);
        let mut visited = 0;
        while let Some((id, mut from)) = queue.pop() {
            // A commit is queued once for every child: join them, so that it is visited once.
            while let Some(&(_, side)) = queue.peek().filter(|(next, _)| *next == id) {
                from |= side;
                queue.pop();
            }
            visited += 1;
            if from == BOTH {
                return (Some(id), visited);
            }
            if let Some(node) = self.commits.get(&id.0) {
                let parents = [node.parent, node.second_parent].into_iter().flatten();
                queue.extend(parents.map(|p| (p, from)));
            }
        }
        (None, visited)
    }

    /// Zero-replay PITR: find the newest commit on `branch`'s lineage with `timestamp_ms <= target_ms`.
    /// Fails for times whose commits may have been pruned.
    pub fn commit_at(&self, branch: &str, target_ms: u64) -> Result<CommitId> {
        if target_ms < self.history_floor_ms {
            return Err(StoreError::HistoryPruned {
                target_ms,
                floor_ms: self.history_floor_ms,
            });
        }
        let mut cur = Some(self.branch(branch)?.head);
        let mut oldest = self.branch(branch)?.head;
        while let Some(cid) = cur {
            let node = self.commit(cid)?;
            oldest = cid;
            if node.timestamp_ms <= target_ms {
                return Ok(cid);
            }
            cur = self.previous(node);
        }
        Ok(oldest)
    }

    /// Return all commits reachable from live branches, snapshots, and pinned reader commits.
    pub fn reachable_commits(&self, pinned: &[CommitId]) -> HashSet<CommitId> {
        let mut live = self.ancestors(
            self.branches
                .values()
                .map(|b| b.head)
                .chain(self.snapshots.values().map(|s| s.commit))
                .chain(pinned.iter().copied()),
        );
        // Newest first: what a restore undid can contain older restores.
        for (restore, head) in self.undone.iter().rev() {
            if live.contains(restore) && !live.contains(head) {
                live.extend(self.ancestors([*head]));
            }
        }
        live
    }

    /// Forget history older than `cutoff_ms` and return how many commits were dropped.
    ///
    /// Kept are: all commits since the cutoff, every branch head, snapshot and pinned commit, the
    /// state of each branch *at* the cutoff, and the points where histories fork or join. The
    /// last group keeps [`Self::find_lca`] exact: a dropped commit always has one parent and one
    /// child, so whatever descends from it also descends from that child.
    pub fn prune_history(&mut self, cutoff_ms: u64, pinned: &[CommitId]) -> usize {
        let before = self.commits.len();
        let mut keep: HashSet<CommitId> = self
            .commits
            .values()
            .filter(|c| c.timestamp_ms >= cutoff_ms)
            .map(|c| c.id)
            .chain(self.branches.values().map(|b| b.head))
            .chain(self.snapshots.values().map(|s| s.commit))
            .chain(pinned.iter().copied())
            .collect();

        // `commit_at(branch, cutoff_ms)` for every branch. Lineages overlap; walk each part once.
        let mut walked = HashSet::new();
        for b in self.branches.values() {
            let mut cur = Some(b.head);
            while let Some(node) = cur.and_then(|c| self.commits.get(&c.0)) {
                if !walked.insert(node.id) {
                    break;
                }
                if node.timestamp_ms <= cutoff_ms {
                    keep.insert(node.id);
                    break;
                }
                cur = self.previous(node);
            }
        }

        let live = self.ancestors(keep.iter().copied());
        self.commits.retain(|id, _| live.contains(&CommitId(*id)));

        // Collapse linear stretches. That can turn a fork and its merge into a new linear stretch,
        // so repeat until nothing changes.
        loop {
            let mut children: HashMap<CommitId, u32> = HashMap::new();
            for c in self.commits.values_mut() {
                if c.second_parent == c.parent {
                    c.second_parent = None;
                }
                for p in [c.parent, c.second_parent].into_iter().flatten() {
                    *children.entry(p).or_default() += 1;
                }
            }
            // Dropped commit -> its nearest surviving ancestor. Parents have smaller ids, so they
            // are always resolved first.
            let mut dropped: HashMap<CommitId, Option<CommitId>> = HashMap::new();
            let resolve = |dropped: &HashMap<CommitId, Option<CommitId>>, p: Option<CommitId>| {
                p.and_then(|p| dropped.get(&p).copied().unwrap_or(Some(p)))
            };
            for c in self.commits.values() {
                if !keep.contains(&c.id)
                    && c.second_parent.is_none()
                    && children.get(&c.id) == Some(&1)
                {
                    dropped.insert(c.id, resolve(&dropped, c.parent));
                }
            }
            if dropped.is_empty() {
                break;
            }
            self.commits
                .retain(|id, _| !dropped.contains_key(&CommitId(*id)));
            for c in self.commits.values_mut() {
                c.parent = resolve(&dropped, c.parent);
                c.second_parent = resolve(&dropped, c.second_parent);
                if c.parent.is_none() {
                    c.parent = c.second_parent.take();
                }
            }
        }

        let commits = &self.commits;
        self.undone.retain(|restore, head| {
            let node = commits.get(&restore.0);
            node.is_some_and(|n| n.timestamp_ms > cutoff_ms) && commits.contains_key(&head.0)
        });

        let removed = before - self.commits.len();
        if removed > 0 {
            self.history_floor_ms = self.history_floor_ms.max(cutoff_ms);
        }
        removed
    }

    /// All commits reachable through parent links from `start`, including `start` itself.
    fn ancestors(&self, start: impl IntoIterator<Item = CommitId>) -> HashSet<CommitId> {
        let mut seen = HashSet::new();
        let mut stack: Vec<CommitId> = start.into_iter().collect();
        while let Some(cid) = stack.pop() {
            if seen.insert(cid)
                && let Some(node) = self.commits.get(&cid.0)
            {
                stack.extend([node.parent, node.second_parent].into_iter().flatten());
            }
        }
        seen
    }

    /// Compact binary encoding for the DAG state (stored in Meta pages on checkpoint).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(512);
        self.encode_head(&mut out);
        self.encode_commits(0, usize::MAX, &mut out);
        self.encode_refs(&mut out);
        self.encode_tail(&self.free_pages, &mut out);
        out
    }

    // The parts of `encode`, in order. The commits may come in several pieces and in any order:
    // `decode` sorts them by id.

    /// Everything up to and including the number of commits.
    pub(crate) fn encode_head(&self, out: &mut Vec<u8>) {
        put_str(out, &self.default_branch);
        out.extend_from_slice(&self.next_commit_id.to_le_bytes());
        out.extend_from_slice(&(self.commits.len() as u32).to_le_bytes());
    }

    /// Up to `limit` commits with ids from `from` on. Returns how many, and the last id.
    pub(crate) fn encode_commits(
        &self,
        from: u64,
        limit: usize,
        out: &mut Vec<u8>,
    ) -> (usize, Option<u64>) {
        let (mut count, mut last) = (0, None);
        for c in self.commits.range(from..).map(|(_, c)| c).take(limit) {
            out.extend_from_slice(&c.id.0.to_le_bytes());
            out.extend_from_slice(&c.parent.map_or(0u64, |p| p.0).to_le_bytes());
            out.extend_from_slice(&c.second_parent.map_or(0u64, |p| p.0).to_le_bytes());
            out.extend_from_slice(&c.root_page.to_le_bytes());
            out.extend_from_slice(&c.timestamp_ms.to_le_bytes());
            put_str(out, &c.message);
            (count, last) = (count + 1, Some(c.id.0));
        }
        (count, last)
    }

    pub(crate) fn encode_refs(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&(self.branches.len() as u32).to_le_bytes());
        for b in self.branches.values() {
            put_str(out, &b.name);
            out.extend_from_slice(&b.head.0.to_le_bytes());
            out.extend_from_slice(&b.created_at_ms.to_le_bytes());
        }

        out.extend_from_slice(&(self.snapshots.len() as u32).to_le_bytes());
        for s in self.snapshots.values() {
            put_str(out, &s.name);
            out.extend_from_slice(&s.commit.0.to_le_bytes());
            out.extend_from_slice(&s.created_at_ms.to_le_bytes());
        }
    }

    pub(crate) fn encode_tail(&self, free_pages: &[PageId], out: &mut Vec<u8>) {
        out.extend_from_slice(&(free_pages.len() as u32).to_le_bytes());
        for &pid in free_pages {
            out.extend_from_slice(&pid.to_le_bytes());
        }

        // Added after the first release, so it goes last: older data simply ends before it.
        out.extend_from_slice(&self.next_branch_id.to_le_bytes());
        for b in self.branches.values() {
            out.extend_from_slice(&b.id.to_le_bytes());
        }
        out.extend_from_slice(&self.history_floor_ms.to_le_bytes());
        out.extend_from_slice(&self.next_implicit_rowid.to_le_bytes());

        let has = |id: &CommitId| self.commits.contains_key(&id.0);
        let undone = self.undone.iter().filter(|(r, h)| has(r) && has(h));
        let undone: Vec<_> = undone.collect();
        if !undone.is_empty() {
            out.extend_from_slice(&(undone.len() as u32).to_le_bytes());
            for (restore, head) in undone {
                out.extend_from_slice(&restore.0.to_le_bytes());
                out.extend_from_slice(&head.0.to_le_bytes());
            }
        }
    }

    pub fn decode(src: &[u8]) -> Result<Self> {
        let mut pos = 0usize;
        let read_u32 = |pos: &mut usize| -> Result<u32> {
            if *pos + 4 > src.len() {
                return Err(StoreError::Serialization("DAG EOF u32".into()));
            }
            let v = u32::from_le_bytes(src[*pos..*pos + 4].try_into().unwrap());
            *pos += 4;
            Ok(v)
        };
        let read_u64 = |pos: &mut usize| -> Result<u64> {
            if *pos + 8 > src.len() {
                return Err(StoreError::Serialization("DAG EOF u64".into()));
            }
            let v = u64::from_le_bytes(src[*pos..*pos + 8].try_into().unwrap());
            *pos += 8;
            Ok(v)
        };
        let read_str = |pos: &mut usize| -> Result<String> {
            let len = read_u32(pos)? as usize;
            if *pos + len > src.len() {
                return Err(StoreError::Serialization("DAG EOF str".into()));
            }
            let s = String::from_utf8(src[*pos..*pos + len].to_vec())
                .map_err(|e| StoreError::Serialization(e.to_string()))?;
            *pos += len;
            Ok(s)
        };

        let default_branch = read_str(&mut pos)?;
        let next_commit_id = read_u64(&mut pos)?;

        let n_commits = read_u32(&mut pos)? as usize;
        let mut commits = BTreeMap::new();
        for _ in 0..n_commits {
            let id = CommitId(read_u64(&mut pos)?);
            let p1 = read_u64(&mut pos)?;
            let p2 = read_u64(&mut pos)?;
            let root_page = read_u64(&mut pos)?;
            let timestamp_ms = read_u64(&mut pos)?;
            let message = read_str(&mut pos)?;
            commits.insert(
                id.0,
                CommitNode {
                    id,
                    parent: if p1 == 0 { None } else { Some(CommitId(p1)) },
                    second_parent: if p2 == 0 { None } else { Some(CommitId(p2)) },
                    root_page,
                    timestamp_ms,
                    message,
                },
            );
        }

        let n_branches = read_u32(&mut pos)? as usize;
        let mut branches = BTreeMap::new();
        for _ in 0..n_branches {
            let name = read_str(&mut pos)?;
            let head = CommitId(read_u64(&mut pos)?);
            let created_at_ms = read_u64(&mut pos)?;
            branches.insert(
                name.clone(),
                BranchInfo {
                    name,
                    head,
                    created_at_ms,
                    id: 0,
                    catalog: CatalogVersion::default(),
                },
            );
        }

        let n_snaps = read_u32(&mut pos)? as usize;
        let mut snapshots = BTreeMap::new();
        for _ in 0..n_snaps {
            let name = read_str(&mut pos)?;
            let commit = CommitId(read_u64(&mut pos)?);
            let created_at_ms = read_u64(&mut pos)?;
            snapshots.insert(
                name.clone(),
                SnapshotInfo {
                    name,
                    commit,
                    created_at_ms,
                },
            );
        }

        let n_free = read_u32(&mut pos)? as usize;
        let mut free_pages = Vec::with_capacity(n_free.min(src.len() / 8));
        for _ in 0..n_free {
            free_pages.push(read_u64(&mut pos)?);
        }
        let mut next_branch_id = 1 + branches.len() as u64;
        if pos < src.len() {
            next_branch_id = read_u64(&mut pos)?;
            for b in branches.values_mut() {
                b.id = read_u64(&mut pos)?;
            }
        } else {
            for (b, id) in branches.values_mut().zip(1..) {
                b.id = id;
            }
        }
        // Absent in databases written before pruning existed.
        let history_floor_ms = if pos < src.len() {
            read_u64(&mut pos)?
        } else {
            0
        };
        // Absent in databases written before implicit rowid watermarks were persisted.
        let next_implicit_rowid = if pos < src.len() {
            read_u64(&mut pos)?
        } else {
            0
        };

        // Absent if no branch was restored.
        let mut undone = BTreeMap::new();
        if pos < src.len() {
            for _ in 0..read_u32(&mut pos)? {
                let restore = CommitId(read_u64(&mut pos)?);
                undone.insert(restore, CommitId(read_u64(&mut pos)?));
            }
        }
        // The next checkpoint would lose what a newer version added.
        if pos < src.len() {
            return Err(StoreError::Serialization(format!(
                "{} unknown bytes after the DAG, maybe of a newer version",
                src.len() - pos
            )));
        }

        Ok(Self {
            default_branch,
            next_commit_id,
            next_branch_id,
            commits,
            branches,
            snapshots,
            free_pages,
            history_floor_ms,
            next_implicit_rowid,
            undone,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_states_written_before_pruning_existed() {
        let mut dag = DagState::initial(5);
        dag.free_pages = vec![7, 9];
        dag.history_floor_ms = 42;
        dag.next_implicit_rowid = 99;
        let bytes = dag.encode();
        let decoded = DagState::decode(&bytes).unwrap();
        assert_eq!(
            (decoded.history_floor_ms, decoded.next_implicit_rowid),
            (42, 99)
        );
        // Without next_implicit_rowid (8 trailing bytes).
        let no_rowid = DagState::decode(&bytes[..bytes.len() - 8]).unwrap();
        assert_eq!(
            (no_rowid.history_floor_ms, no_rowid.next_implicit_rowid),
            (42, 0)
        );
        // Without history_floor_ms or next_implicit_rowid (16 trailing bytes).
        let old = DagState::decode(&bytes[..bytes.len() - 16]).unwrap();
        assert_eq!((old.history_floor_ms, old.free_pages), (0, vec![7, 9]));
    }

    /// What `find_lca` did before it stopped early: collect both histories, take the largest
    /// shared id.
    fn lca_by_full_walk(dag: &DagState, a: CommitId, b: CommitId) -> Option<CommitId> {
        let of_a = dag.ancestors([a]);
        let of_b = dag.ancestors([b]);
        of_a.intersection(&of_b).max().copied()
    }

    fn assert_same_lca(dag: &DagState, a: CommitId, b: CommitId, what: &str) {
        let expected = lca_by_full_walk(dag, a, b);
        for (a, b) in [(a, b), (b, a)] {
            assert_eq!(dag.find_lca(a, b).ok(), expected, "{what}: {a:?} {b:?}");
        }
    }

    fn assert_parents_are_older(dag: &DagState, what: &str) {
        for c in dag.commits.values() {
            assert!(c.parent.max(c.second_parent) < Some(c.id), "{what}: {c:?}");
        }
    }

    /// Commits, branches from old commits, merges both ways (so also criss-cross), resets,
    /// restores, deletes, backups without any history, pruning, garbage collection and restarts.
    #[test]
    fn lca_is_the_same_as_with_a_full_walk_on_random_histories() {
        use rand::{Rng, SeedableRng, rngs::StdRng, seq::IteratorRandom};
        let (mut pairs, mut criss_cross, mut unrelated) = (0, 0, 0);
        for seed in 0..300 {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut dag = DagState::initial(0);
            let mut names = 0;
            for t in 1..rng.random_range(20..250) {
                let what = format!("seed {seed} step {t}");
                let any_commit = CommitId(*dag.commits.keys().choose(&mut rng).unwrap());
                let mut pick = || dag.branches.values().choose(&mut rng).unwrap().clone();
                let (x, y) = (pick(), pick());
                let new_head = match rng.random_range(0..100) {
                    0..42 => Some(dag.add_commit(Some(x.head), None, 0, t, String::new())),
                    42..43 => Some(dag.add_commit(None, None, 0, t, String::new())),
                    43..45 => {
                        names += 1;
                        let name = format!("b{names}");
                        let branch = BranchInfo {
                            name: name.clone(),
                            head: dag.add_commit(None, None, 0, t, String::new()),
                            ..x.clone()
                        };
                        dag.branches.insert(name, branch);
                        None
                    }
                    // Also merges that change nothing, or a branch with itself.
                    45..75 => Some(dag.add_commit(Some(x.head), Some(y.head), 0, t, String::new())),
                    75..78 => Some(any_commit),
                    78..82 => {
                        let restored = dag.add_restore(&x.name, any_commit, t, String::new());
                        Some(restored.unwrap())
                    }
                    82..92 => {
                        names += 1;
                        let name = format!("b{names}");
                        let branch = BranchInfo {
                            name: name.clone(),
                            head: any_commit,
                            ..x.clone()
                        };
                        dag.branches.insert(name, branch);
                        None
                    }
                    92..94 => {
                        if x.name != "main" {
                            dag.branches.remove(&x.name);
                        }
                        None
                    }
                    94..97 => {
                        let heads: Vec<CommitId> = dag.branches.values().map(|b| b.head).collect();
                        let bases = |dag: &DagState| -> Vec<Option<CommitId>> {
                            (heads.iter().flat_map(|a| heads.iter().map(move |b| (a, b))))
                                .map(|(a, b)| dag.find_lca(*a, *b).ok())
                                .collect()
                        };
                        let before = bases(&dag);
                        dag.prune_history(rng.random_range(0..=t), &[any_commit]);
                        assert_eq!(before, bases(&dag), "{what}: pruning moved a merge base");
                        None
                    }
                    97..98 => {
                        let live = dag.reachable_commits(&[]);
                        dag.commits.retain(|id, _| live.contains(&CommitId(*id)));
                        None
                    }
                    _ => {
                        dag = DagState::decode(&dag.encode()).unwrap();
                        None
                    }
                };
                if let Some(head) = new_head {
                    dag.branches.get_mut(&x.name).unwrap().head = head;
                }
                assert_parents_are_older(&dag, &what);
                assert_same_lca(&dag, x.head, y.head, &what);
            }

            let what = format!("seed {seed}");
            let ids: Vec<CommitId> = dag.commits.keys().map(|id| CommitId(*id)).collect();
            for _ in 0..100 {
                let a = *ids.iter().choose(&mut rng).unwrap();
                let b = *ids.iter().choose(&mut rng).unwrap();
                assert_same_lca(&dag, a, b, &what);
                pairs += 1;
                // Several lowest common ancestors: shared commits no other shared one descends from.
                let shared = &dag.ancestors([a]) & &dag.ancestors([b]);
                let older = dag.ancestors(shared.iter().flat_map(|c| {
                    let node = &dag.commits[&c.0];
                    [node.parent, node.second_parent].into_iter().flatten()
                }));
                criss_cross += usize::from((&shared - &older).len() > 1);
                unrelated += usize::from(shared.is_empty());
            }
            // Dangling parents, which the store never makes.
            for _ in 0..ids.len() / 5 {
                let gone = ids.iter().choose(&mut rng).unwrap();
                dag.commits.remove(&gone.0);
            }
            for _ in 0..100 {
                let a = *ids.iter().choose(&mut rng).unwrap();
                let b = *ids.iter().choose(&mut rng).unwrap();
                assert_same_lca(&dag, a, b, &what);
            }
        }
        assert!(criss_cross > pairs / 50, "{criss_cross} of {pairs}");
        assert!(unrelated > pairs / 50, "{unrelated} of {pairs}");
    }

    #[test]
    fn lca_of_criss_cross_merges_is_the_newest_candidate() {
        let mut dag = DagState::initial(0);
        let mut commit = |p, q: Option<CommitId>| dag.add_commit(Some(p), q, 0, 1, String::new());
        let a = commit(CommitId(1), None);
        let b = commit(CommitId(1), None);
        let a_with_b = commit(a, Some(b));
        let b_with_a = commit(b, Some(a));
        // `a` and `b` are both lowest common ancestors.
        assert_eq!(dag.find_lca(a_with_b, b_with_a).unwrap(), b);
        assert_eq!(dag.find_lca(b_with_a, a_with_b).unwrap(), b);
        assert_eq!(dag.find_lca(a_with_b, a).unwrap(), a);
        assert_eq!(dag.find_lca(a, a).unwrap(), a);
    }

    #[test]
    fn lca_visits_only_commits_since_the_fork() {
        for history in [10, 1_000, 100_000] {
            let mut dag = DagState::initial(0);
            let grow = |dag: &mut DagState, mut head, n| {
                for _ in 0..n {
                    head = dag.add_commit(Some(head), None, 0, 1, String::new());
                }
                head
            };
            let fork = grow(&mut dag, CommitId(1), history);
            assert_eq!(dag.walk_to_lca(fork, fork), (Some(fork), 1));
            let main = grow(&mut dag, fork, 5);
            let agent = grow(&mut dag, fork, 3);
            assert_eq!(dag.walk_to_lca(main, agent), (Some(fork), 9));
            // After a merge, only what is newer than the merged commit counts.
            let merged = dag.add_commit(Some(main), Some(agent), 0, 1, String::new());
            let main = grow(&mut dag, merged, 2);
            let next = grow(&mut dag, agent, 2);
            let (lca, visited) = dag.walk_to_lca(main, next);
            assert_eq!(lca, Some(agent));
            assert_eq!(visited, 2 + 2 + 1 + 1);
        }

        // Every commit has two children and two parents: visiting per path would never end.
        let mut dag = DagState::initial(0);
        let (mut a, mut b) = (CommitId(1), CommitId(1));
        for _ in 0..1_000 {
            let next = dag.add_commit(Some(a), Some(b), 0, 1, String::new());
            b = dag.add_commit(Some(b), Some(a), 0, 1, String::new());
            a = next;
        }
        let other = dag.add_commit(Some(CommitId(1)), None, 0, 1, String::new());
        assert_eq!(dag.walk_to_lca(a, other).0, Some(CommitId(1)));
        assert!(dag.walk_to_lca(a, other).1 <= dag.commits.len());
    }

    #[test]
    fn what_a_restore_undid_stays_until_it_is_too_old() {
        let mut dag = DagState::initial(0);
        let commit = |dag: &mut DagState, t| {
            let head = dag.branches["main"].head;
            let id = dag.add_commit(Some(head), None, 0, t, String::new());
            dag.branches.get_mut("main").unwrap().head = id;
            id
        };
        let start = commit(&mut dag, 10);
        let first = commit(&mut dag, 20);
        let restored = dag.add_restore("main", start, 30, String::new()).unwrap();
        let second = commit(&mut dag, 40);
        // This undoes the first restore too.
        let again = dag.add_restore("main", first, 50, String::new()).unwrap();
        assert_eq!(dag.find_lca(again, second).unwrap(), start);

        let bytes = dag.encode();
        let mut dag = DagState::decode(&bytes).unwrap();
        assert_eq!(dag.undone.len(), 2);
        assert_eq!(dag.reachable_commits(&[]).len(), dag.commits.len());
        let history = |dag: &DagState| {
            let times = [10, 20, 30, 40, 50];
            times.map(|t| dag.commit_at("main", t).ok())
        };
        let all = [start, first, restored, second, again].map(Some);
        assert_eq!(history(&dag), all);

        dag.prune_history(35, &[]);
        assert_eq!(history(&dag), [None, None, None, all[3], all[4]]);
        assert_eq!(dag.commit_at("main", 35).unwrap(), restored);
        assert_eq!(dag.undone.len(), 1);
        dag.prune_history(50, &[]);
        assert_eq!((dag.undone.len(), dag.commits.len()), (0, 1));
        assert_eq!(dag.commit_at("main", 50).unwrap(), again);
    }

    #[test]
    fn repeated_merges_collapse() {
        let mut dag = DagState::initial(0);
        let mut head = CommitId(1);
        for t in 1..50 {
            let side = dag.add_commit(Some(head), None, 0, t, String::new());
            let other = dag.add_commit(Some(head), None, 0, t, String::new());
            head = dag.add_commit(Some(other), Some(side), 0, t, String::new());
        }
        dag.branches.get_mut("main").unwrap().head = head;
        dag.prune_history(1_000, &[]);
        assert_eq!(dag.commits.len(), 1);
        assert_eq!(dag.commit(head).unwrap().parent, None);
    }

    #[test]
    fn branch_ids_survive_encoding_and_are_assigned_to_older_data() {
        let mut dag = DagState::initial(5);
        dag.branches.insert(
            "agent".into(),
            BranchInfo {
                name: "agent".into(),
                head: CommitId(1),
                created_at_ms: 5,
                id: 7,
                catalog: CatalogVersion::default(),
            },
        );
        dag.next_branch_id = 8;
        let bytes = dag.encode();
        let back = DagState::decode(&bytes).unwrap();
        assert_eq!((back.branches["agent"].id, back.next_branch_id), (7, 8));

        // Data written before branch ids existed ends 8 bytes per branch + 24 bytes earlier.
        let old = DagState::decode(&bytes[..bytes.len() - 40]).unwrap();
        assert_eq!(old.branches["agent"].id, 1);
        assert_eq!(old.branches["main"].id, 2);
        assert_eq!(old.next_branch_id, 3);
    }
}

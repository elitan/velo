use std::collections::{BTreeMap, HashMap, HashSet};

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchInfo {
    pub name: String,
    pub head: CommitId,
    pub created_at_ms: u64,
    /// Never reused, so it tells a branch apart from a later one with the same name.
    pub id: u64,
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
        self.branches.get_mut(branch).unwrap().head = id;
        Ok(id)
    }

    /// What was the head of the branch before `node`.
    fn previous(&self, node: &CommitNode) -> Option<CommitId> {
        self.undone.get(&node.id).copied().or(node.parent)
    }

    /// Find the Lowest Common Ancestor (LCA) of two commits in the Commit DAG.
    pub fn find_lca(&self, a: CommitId, b: CommitId) -> Result<CommitId> {
        // Commit ids only grow along parent links, so the largest shared id is a lowest common
        // ancestor. (Shortest-path would pick ancient commits reached through merge shortcuts.)
        let anc_a = self.ancestors([a]);
        self.ancestors([b])
            .into_iter()
            .filter(|c| anc_a.contains(c))
            .max()
            .ok_or(StoreError::NoCommonAncestor(a.0, b.0))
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
        let put_str = |o: &mut Vec<u8>, s: &str| {
            o.extend_from_slice(&(s.len() as u32).to_le_bytes());
            o.extend_from_slice(s.as_bytes());
        };
        put_str(&mut out, &self.default_branch);
        out.extend_from_slice(&self.next_commit_id.to_le_bytes());

        out.extend_from_slice(&(self.commits.len() as u32).to_le_bytes());
        for c in self.commits.values() {
            out.extend_from_slice(&c.id.0.to_le_bytes());
            out.extend_from_slice(&c.parent.map_or(0u64, |p| p.0).to_le_bytes());
            out.extend_from_slice(&c.second_parent.map_or(0u64, |p| p.0).to_le_bytes());
            out.extend_from_slice(&c.root_page.to_le_bytes());
            out.extend_from_slice(&c.timestamp_ms.to_le_bytes());
            put_str(&mut out, &c.message);
        }

        out.extend_from_slice(&(self.branches.len() as u32).to_le_bytes());
        for b in self.branches.values() {
            put_str(&mut out, &b.name);
            out.extend_from_slice(&b.head.0.to_le_bytes());
            out.extend_from_slice(&b.created_at_ms.to_le_bytes());
        }

        out.extend_from_slice(&(self.snapshots.len() as u32).to_le_bytes());
        for s in self.snapshots.values() {
            put_str(&mut out, &s.name);
            out.extend_from_slice(&s.commit.0.to_le_bytes());
            out.extend_from_slice(&s.created_at_ms.to_le_bytes());
        }

        out.extend_from_slice(&(self.free_pages.len() as u32).to_le_bytes());
        for &pid in &self.free_pages {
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
        out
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

    #[test]
    fn what_a_restore_undid_stays_until_it_is_too_old() {
        let mut dag = DagState::initial(0);
        let mut commit = |dag: &mut DagState, t| {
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

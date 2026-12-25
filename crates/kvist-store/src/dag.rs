use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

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

    /// Find the Lowest Common Ancestor (LCA) of two commits in the Commit DAG.
    pub fn find_lca(&self, a: CommitId, b: CommitId) -> Result<CommitId> {
        if a == b {
            return Ok(a);
        }
        // BFS from `a` to collect all ancestors and their distance.
        let mut anc_a: HashMap<CommitId, usize> = HashMap::new();
        let mut q = VecDeque::new();
        q.push_back((a, 0usize));
        anc_a.insert(a, 0);
        while let Some((cur, d)) = q.pop_front() {
            if let Some(node) = self.commits.get(&cur.0) {
                for p in [node.parent, node.second_parent].into_iter().flatten() {
                    if let std::collections::hash_map::Entry::Vacant(e) = anc_a.entry(p) {
                        e.insert(d + 1);
                        q.push_back((p, d + 1));
                    }
                }
            }
        }

        // BFS from `b` to find closest shared ancestor (prefer highest commit id on ties).
        let mut visited_b: HashSet<CommitId> = HashSet::new();
        let mut qb = VecDeque::new();
        qb.push_back((b, 0usize));
        visited_b.insert(b);
        let mut best: Option<(usize, CommitId)> = None;
        while let Some((cur, db)) = qb.pop_front() {
            if let Some(&da) = anc_a.get(&cur) {
                let score = da + db;
                match best {
                    None => best = Some((score, cur)),
                    Some((bs, bid)) if score < bs || (score == bs && cur > bid) => {
                        best = Some((score, cur));
                    }
                    _ => {}
                }
            }
            if let Some(node) = self.commits.get(&cur.0) {
                for p in [node.parent, node.second_parent].into_iter().flatten() {
                    if visited_b.insert(p) {
                        qb.push_back((p, db + 1));
                    }
                }
            }
        }
        best.map(|(_, id)| id)
            .ok_or(StoreError::NoCommonAncestor(a.0, b.0))
    }

    /// Zero-replay PITR: find the newest commit on `branch`'s lineage with `timestamp_ms <= target_ms`.
    pub fn commit_at(&self, branch: &str, target_ms: u64) -> Result<CommitId> {
        let mut cur = Some(self.branch(branch)?.head);
        let mut oldest = self.branch(branch)?.head;
        while let Some(cid) = cur {
            let node = self.commit(cid)?;
            oldest = cid;
            if node.timestamp_ms <= target_ms {
                return Ok(cid);
            }
            cur = node.parent;
        }
        Ok(oldest)
    }

    /// Return all commits reachable from live branches, snapshots, and pinned reader commits.
    pub fn reachable_commits(&self, pinned: &[CommitId]) -> HashSet<CommitId> {
        let mut seen = HashSet::new();
        let mut stack: Vec<CommitId> = self
            .branches
            .values()
            .map(|b| b.head)
            .chain(self.snapshots.values().map(|s| s.commit))
            .chain(pinned.iter().copied())
            .collect();
        while let Some(cid) = stack.pop() {
            if seen.insert(cid)
                && let Some(node) = self.commits.get(&cid.0)
            {
                if let Some(p) = node.parent {
                    stack.push(p);
                }
                if let Some(p2) = node.second_parent {
                    stack.push(p2);
                }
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
        let mut free_pages = Vec::with_capacity(n_free);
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

        Ok(Self {
            default_branch,
            next_commit_id,
            next_branch_id,
            commits,
            branches,
            snapshots,
            free_pages,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

        // Data written before branch ids existed ends 8 bytes per branch + 8 bytes earlier.
        let old = DagState::decode(&bytes[..bytes.len() - 24]).unwrap();
        assert_eq!(old.branches["agent"].id, 1);
        assert_eq!(old.branches["main"].id, 2);
        assert_eq!(old.next_branch_id, 3);
    }
}

//! Deterministic Simulation Testing (DST) harness for `KvistStore`.
//!
//! Fuzzes randomized KV writes (including >4KB overflow values), deletes, range scans,
//! branching, snapshots, PITR time-travel, O(delta) diffs, 3-way merges, checkpoints,
//! epoch GC, and **sudden power cuts with torn writes** against a simple `BTreeMap` oracle.
//! After a vacuum or a crash, every page of the data file must be in use or free, never both.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::btree::DiffEntry;
use crate::dag::MergeStrategy;
use crate::io::{Clock, SimClock, SimIo};
use crate::store::{KvistStore, StoreConfig, WriteBatch};

/// Short enough that every vacuum drops something.
const HISTORY_RETENTION: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct DstReport {
    pub seed: u64,
    pub total_ops: usize,
    pub crashes_survived: usize,
    pub checkpoints: usize,
    pub merges: usize,
    pub diffs_verified: usize,
    pub pages_reclaimed: usize,
}

/// An audit reads the trees of all commits. In long runs that gets slow, so only some steps do it
/// after this one.
const AUDIT_ALWAYS: usize = 3_000;

/// Every tree must be sound, and no page may be lost or used twice.
fn audit(store: &KvistStore, ctx: &str) {
    let audit = (store.audit()).unwrap_or_else(|e| panic!("{ctx}: audit: {e}"));
    assert!(audit.leaked.is_empty(), "{ctx}: {audit:?}");
}

/// Run a deterministic simulation with `seed` for `num_ops` randomized operations.
/// Panics with exact seed & op index if any invariant ever diverges from the oracle.
pub fn run_dst(seed: u64, num_ops: usize) -> DstReport {
    let mut rng = StdRng::seed_from_u64(seed);
    let data_io = Arc::new(SimIo::new());
    let wal_io = Arc::new(SimIo::new());
    let clock = Arc::new(SimClock::new(1_700_000_000_000));

    let config = StoreConfig {
        cache_pages: 128, // Small cache forces heavy eviction + disk reads!
        sync_wal_on_commit: true,
        auto_checkpoint_wal_bytes: 32 * 1024, // Frequent checkpoints
        background_checkpoints: false,
        history_retention: Some(HISTORY_RETENTION),
    };

    let mut store = KvistStore::open_with_io(
        data_io.clone(),
        wal_io.clone(),
        clock.clone(),
        config.clone(),
    )
    .expect("open initial store");

    // Reference oracle: branch_name -> BTreeMap<key, val>, snapshot_name -> BTreeMap<key, val>
    let mut oracle_branches: HashMap<String, BTreeMap<Vec<u8>, Vec<u8>>> = HashMap::new();
    oracle_branches.insert("main".into(), BTreeMap::new());
    let mut oracle_snapshots: HashMap<String, BTreeMap<Vec<u8>, Vec<u8>>> = HashMap::new();

    let mut next_branch_num = 1usize;
    let mut next_snap_num = 1usize;
    let mut vacuums = 0usize;
    let mut report = DstReport {
        seed,
        total_ops: num_ops,
        crashes_survived: 0,
        checkpoints: 0,
        merges: 0,
        diffs_verified: 0,
        pages_reclaimed: 0,
    };

    let key_space = 250usize;

    for step in 0..num_ops {
        clock.advance(rng.random_range(1..50));
        let branch_names: Vec<String> = oracle_branches.keys().cloned().collect();
        let active_branch = branch_names[rng.random_range(0..branch_names.len())].clone();

        let action: u8 = rng.random_range(0..100);
        match action {
            // 0..45: Batched Put / Delete (including large overflow values!)
            0..45 => {
                let batch_len = rng.random_range(1..=12);
                let mut wb = WriteBatch::new(&active_branch);
                let oracle_map = oracle_branches.get_mut(&active_branch).unwrap();
                for _ in 0..batch_len {
                    let k_idx = rng.random_range(0..key_space);
                    let key = format!("k/{:04}/sub", k_idx).into_bytes();
                    if rng.random_bool(0.75) {
                        let val_len = if rng.random_bool(0.08) {
                            // Overflow value spanning multiple 4KB pages!
                            rng.random_range(1200..9500)
                        } else {
                            rng.random_range(0..120)
                        };
                        let mut val = vec![0u8; val_len];
                        rng.fill(&mut val[..]);
                        wb.put(key.clone(), val.clone());
                        oracle_map.insert(key, val);
                    } else {
                        wb.delete(key.clone());
                        oracle_map.remove(&key);
                    }
                }
                store
                    .commit(wb)
                    .unwrap_or_else(|e| panic!("seed={seed} step={step}: commit failed: {e}"));
            }
            // 45..55: Create branch
            45..55 if oracle_branches.len() < 12 => {
                let new_name = format!("br-{next_branch_num}");
                next_branch_num += 1;
                store
                    .create_branch(&new_name, &active_branch)
                    .unwrap_or_else(|e| panic!("seed={seed} step={step}: create_branch: {e}"));
                let cloned = oracle_branches.get(&active_branch).unwrap().clone();
                oracle_branches.insert(new_name, cloned);
            }
            // 55..62: Delete non-main branch
            55..62 if oracle_branches.len() > 2 => {
                let removable: Vec<String> = oracle_branches
                    .keys()
                    .filter(|b| b.as_str() != "main")
                    .cloned()
                    .collect();
                if !removable.is_empty() {
                    let victim = &removable[rng.random_range(0..removable.len())];
                    store
                        .delete_branch(victim)
                        .unwrap_or_else(|e| panic!("seed={seed} step={step}: delete_branch: {e}"));
                    oracle_branches.remove(victim);
                }
            }
            // 62..68: Create snapshot
            62..68 if oracle_snapshots.len() < 8 => {
                let snap = format!("snap-{next_snap_num}");
                next_snap_num += 1;
                store
                    .create_snapshot(&snap, &active_branch)
                    .unwrap_or_else(|e| panic!("seed={seed} step={step}: create_snapshot: {e}"));
                let cloned = oracle_branches.get(&active_branch).unwrap().clone();
                oracle_snapshots.insert(snap, cloned);
            }
            // 68..70: Delete a snapshot
            68..70 if !oracle_snapshots.is_empty() => {
                let snaps: Vec<String> = oracle_snapshots.keys().cloned().collect();
                let snap = &snaps[rng.random_range(0..snaps.len())];
                store
                    .delete_snapshot(snap)
                    .unwrap_or_else(|e| panic!("seed={seed} step={step}: delete_snapshot: {e}"));
                oracle_snapshots.remove(snap);
            }
            // 70..73: Restore snapshot onto a branch
            70..73 if !oracle_snapshots.is_empty() => {
                let snaps: Vec<String> = oracle_snapshots.keys().cloned().collect();
                let snap = &snaps[rng.random_range(0..snaps.len())];
                store
                    .restore_snapshot(snap, &active_branch)
                    .unwrap_or_else(|e| panic!("seed={seed} step={step}: restore_snapshot: {e}"));
                let restored = oracle_snapshots.get(snap).unwrap().clone();
                oracle_branches.insert(active_branch, restored);
            }
            // 73..81: Verify O(delta) diff between two branches against oracle
            73..81 if oracle_branches.len() >= 2 => {
                let b1 = &branch_names[rng.random_range(0..branch_names.len())];
                let b2 = &branch_names[rng.random_range(0..branch_names.len())];
                let (diffs, _stats) = store
                    .diff_branches(b1, b2)
                    .unwrap_or_else(|e| panic!("seed={seed} step={step}: diff: {e}"));
                let m1 = oracle_branches.get(b1).unwrap();
                let m2 = oracle_branches.get(b2).unwrap();
                let mut reconstructed = m1.clone();
                for d in diffs {
                    match d {
                        DiffEntry::Added { key, value } => {
                            assert!(
                                !reconstructed.contains_key(&key),
                                "seed={seed} step={step}: diff Added existing key"
                            );
                            reconstructed.insert(key, value);
                        }
                        DiffEntry::Removed { key, old_value } => {
                            let prev = reconstructed.remove(&key);
                            assert_eq!(
                                prev.as_ref(),
                                Some(&old_value),
                                "seed={seed} step={step}: diff Removed mismatch"
                            );
                        }
                        DiffEntry::Modified {
                            key,
                            old_value,
                            new_value,
                        } => {
                            let prev = reconstructed.insert(key, new_value);
                            assert_eq!(
                                prev.as_ref(),
                                Some(&old_value),
                                "seed={seed} step={step}: diff Modified mismatch"
                            );
                        }
                    }
                }
                assert_eq!(
                    &reconstructed, m2,
                    "seed={seed} step={step}: diff reconstruction failed ({b1} -> {b2})"
                );
                report.diffs_verified += 1;
            }
            // 81..87: 3-way merge (SourceWins so we can deterministically verify merge result)
            81..87 if oracle_branches.len() >= 2 => {
                let b1 = &branch_names[rng.random_range(0..branch_names.len())];
                let b2 = &branch_names[rng.random_range(0..branch_names.len())];
                if b1 != b2 {
                    let (lca, _, _) = store
                        .preview_merge(b1, b2)
                        .unwrap_or_else(|e| panic!("seed={seed} step={step}: preview_merge: {e}"));
                    // Read base state at LCA before merging
                    let base_entries: BTreeMap<Vec<u8>, Vec<u8>> = store
                        .read_commit(lca)
                        .unwrap()
                        .range(None, None)
                        .unwrap()
                        .into_iter()
                        .collect();
                    let src_map = oracle_branches.get(b1).unwrap().clone();
                    let mut tgt_map = oracle_branches.get(b2).unwrap().clone();
                    // Apply source's delta from base onto target (SourceWins)
                    let mut all_keys: Vec<Vec<u8>> =
                        base_entries.keys().chain(src_map.keys()).cloned().collect();
                    all_keys.sort();
                    all_keys.dedup();
                    for k in all_keys {
                        let bv = base_entries.get(&k);
                        let sv = src_map.get(&k);
                        if bv != sv {
                            match sv {
                                Some(v) => {
                                    tgt_map.insert(k, v.clone());
                                }
                                None => {
                                    tgt_map.remove(&k);
                                }
                            }
                        }
                    }
                    store
                        .merge_branch(b1, b2, MergeStrategy::SourceWins)
                        .unwrap_or_else(|e| panic!("seed={seed} step={step}: merge: {e}"));
                    oracle_branches.insert(b2.clone(), tgt_map);
                    report.merges += 1;
                }
            }
            // 87..90: Vacuum. Must not change merge bases or time travel within the retention.
            87..90 => {
                let now = clock.now_ms();
                let window = HISTORY_RETENTION.as_millis() as u64;
                let times: Vec<u64> = (0..4)
                    .map(|_| now - rng.random_range(0..=window))
                    .chain([now - window])
                    .collect();
                let observe = || {
                    let mut seen = Vec::new();
                    for a in &branch_names {
                        for b in &branch_names {
                            seen.push(store.merge_base(a, b).unwrap());
                        }
                        for &t in &times {
                            seen.push(store.read_branch_as_of(a, t).unwrap().commit_id());
                        }
                    }
                    seen
                };
                let before = observe();
                let vacuumed = store
                    .vacuum()
                    .unwrap_or_else(|e| panic!("seed={seed} step={step}: vacuum: {e}"));
                assert_eq!(before, observe(), "seed={seed} step={step}: vacuum");
                if step < AUDIT_ALWAYS || vacuums.is_multiple_of(20) {
                    audit(&store, &format!("seed={seed} step={step}: vacuum"));
                }
                vacuums += 1;
                report.pages_reclaimed += vacuumed.pages_freed;
                report.checkpoints += 1;
            }
            // 90..92: Explicit checkpoint + Epoch GC
            90..92 => {
                let reclaimed = store
                    .gc_pages(true)
                    .unwrap_or_else(|e| panic!("seed={seed} step={step}: gc_pages: {e}"));
                report.pages_reclaimed += reclaimed;
                report.checkpoints += 1;
            }
            // 92..97: CRASH + TORN WRITE + FULL RECOVERY!
            92..97 => {
                let merge_bases = |store: &KvistStore| -> Vec<_> {
                    (branch_names.iter())
                        .flat_map(|a| branch_names.iter().map(move |b| (a, b)))
                        .map(|(a, b)| store.merge_base(a, b).unwrap())
                        .collect()
                };
                let bases_before = merge_bases(&store);
                // Inject simulated power loss with torn un-synced writes on BOTH data & WAL!
                data_io.simulate_crash(&mut rng);
                wal_io.simulate_crash(&mut rng);
                drop(store);

                store = KvistStore::open_with_io(
                    data_io.clone(),
                    wal_io.clone(),
                    clock.clone(),
                    config.clone(),
                )
                .unwrap_or_else(|e| panic!("seed={seed} step={step}: crash recovery failed: {e}"));
                report.crashes_survived += 1;
                if step < AUDIT_ALWAYS || report.crashes_survived.is_multiple_of(20) {
                    audit(&store, &format!("seed={seed} step={step}: post-crash"));
                }
                assert_eq!(
                    bases_before,
                    merge_bases(&store),
                    "seed={seed} step={step}: recovery moved a merge base"
                );
                // What `DagState::find_lca` relies on.
                for c in store.latest_commits(usize::MAX) {
                    assert!(
                        c.parent.max(c.second_parent) < Some(c.id),
                        "seed={seed} step={step}: parent is not older: {c:?}"
                    );
                }

                // Verify EVERY single committed branch and snapshot survived intact!
                for (bname, expected) in &oracle_branches {
                    let actual: BTreeMap<Vec<u8>, Vec<u8>> = store
                        .read_branch(bname)
                        .unwrap_or_else(|e| {
                            panic!(
                                "seed={seed} step={step}: post-crash missing branch {bname}: {e}"
                            )
                        })
                        .range(None, None)
                        .unwrap()
                        .into_iter()
                        .collect();
                    assert_eq!(
                        &actual, expected,
                        "seed={seed} step={step}: post-crash mismatch on branch {bname}"
                    );
                }
                for (sname, expected) in &oracle_snapshots {
                    let actual: BTreeMap<Vec<u8>, Vec<u8>> = store
                        .read_snapshot(sname)
                        .unwrap_or_else(|e| {
                            panic!("seed={seed} step={step}: post-crash missing snap {sname}: {e}")
                        })
                        .range(None, None)
                        .unwrap()
                        .into_iter()
                        .collect();
                    assert_eq!(
                        &actual, expected,
                        "seed={seed} step={step}: post-crash mismatch on snap {sname}"
                    );
                }
            }
            // 97..100: Point lookup + range scan verification
            _ => {
                let snap = store.read_branch(&active_branch).unwrap();
                let lo = rng.random_range(0..key_space);
                let hi = rng.random_range(lo..=key_space);
                let k_lo = format!("k/{:04}/sub", lo).into_bytes();
                let k_hi = format!("k/{:04}/sub", hi).into_bytes();
                let actual = snap.range(Some(&k_lo), Some(&k_hi)).unwrap();
                let expected: Vec<(Vec<u8>, Vec<u8>)> = oracle_branches
                    .get(&active_branch)
                    .unwrap()
                    .range(k_lo..k_hi)
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                assert_eq!(
                    actual, expected,
                    "seed={seed} step={step}: range scan mismatch on {active_branch}"
                );
            }
        }
    }

    // Final full-state audit across all branches!
    audit(&store, &format!("seed={seed}: final"));
    for (bname, expected) in &oracle_branches {
        let actual: BTreeMap<Vec<u8>, Vec<u8>> = store
            .read_branch(bname)
            .unwrap()
            .range(None, None)
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(
            &actual, expected,
            "seed={seed}: final mismatch on branch {bname}"
        );
    }

    report
}

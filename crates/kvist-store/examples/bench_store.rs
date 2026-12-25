use std::thread;
use std::time::Instant;

use kvist_store::{KvistStore, MergeStrategy, StoreConfig, WriteBatch};

fn main() {
    let dir = std::env::temp_dir().join(format!("kvist-store-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    let store = KvistStore::open(
        &dir,
        StoreConfig {
            cache_pages: 32_768,
            sync_wal_on_commit: true,
            auto_checkpoint_wal_bytes: 64 * 1024 * 1024,
            ..StoreConfig::default()
        },
    )
    .expect("open store");

    // 1. Load 50,000 rows in a single CoW batch
    let t0 = Instant::now();
    let mut wb = WriteBatch::new("main").with_message("bulk 50k");
    for i in 0..50_000u32 {
        wb.put(
            format!("users:{i:08}"),
            format!("row-payload-user-{i:08}-active-kvistdb"),
        );
    }
    store.commit(wb).unwrap();
    store.checkpoint().unwrap();
    let load_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let st = store.stats();
    println!(
        "Load 50,000 rows + checkpoint: {load_ms:.2} ms ({} pages = {:.2} MB)",
        st.next_page_id,
        (st.next_page_id * 4096) as f64 / (1024.0 * 1024.0)
    );

    // 2. Branch create latency (1,000 branches in-memory WAL batch / unsynced vs durable)
    let nosync_dir = dir.join("nosync");
    let fast_store = KvistStore::open(
        &nosync_dir,
        StoreConfig {
            sync_wal_on_commit: false,
            auto_checkpoint_wal_bytes: 0,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    let mut wb2 = WriteBatch::new("main");
    for i in 0..50_000u32 {
        wb2.put(
            format!("users:{i:08}"),
            format!("row-payload-user-{i:08}-active-kvistdb"),
        );
    }
    fast_store.commit(wb2).unwrap();

    let t1 = Instant::now();
    for i in 0..1_000u32 {
        fast_store
            .create_branch(&format!("br-{i}"), "main")
            .unwrap();
    }
    let br_us = t1.elapsed().as_secs_f64() * 1_000_000.0 / 1000.0;
    println!("Create 1,000 branches: {br_us:.3} us / branch");

    // 3. Mutate 50 rows on br-42 + 25 rows on main -> O(delta) diff + 3-way merge
    let mut w_feat = WriteBatch::new("br-42");
    for i in 0..50u32 {
        w_feat.put(format!("users:{:08}", i * 700), format!("feat-v2-{i}"));
    }
    fast_store.commit(w_feat).unwrap();

    let mut w_main = WriteBatch::new("main");
    for i in 0..25u32 {
        w_main.put(format!("users:{:08}", i * 700 + 1), format!("main-v2-{i}"));
    }
    fast_store.commit(w_main).unwrap();

    let t2 = Instant::now();
    let (diffs, dstats) = fast_store.diff_branches("main", "br-42").unwrap();
    let diff_us = t2.elapsed().as_secs_f64() * 1_000_000.0;
    println!(
        "O(delta) DIFF (50k rows, {} diffs): {diff_us:.1} us (visited {} pages, skipped {} subtrees)",
        diffs.len(),
        dstats.pages_visited,
        dstats.subtrees_skipped
    );

    let t3 = Instant::now();
    let mrep = fast_store
        .merge_branch("br-42", "main", MergeStrategy::AbortOnConflict)
        .unwrap();
    let merge_us = t3.elapsed().as_secs_f64() * 1_000_000.0;
    println!(
        "3-way MERGE ({} applied, {} conflicts): {merge_us:.1} us",
        mrep.applied,
        mrep.conflicts.len()
    );

    // 4. Parallel Lock-Free MVCC Point-Lookup QPS (8 reader threads on 16-shard PageCache!)
    let t_read = Instant::now();
    let r_threads = 8usize;
    let r_ops = 100_000usize;
    let mut rhandles = Vec::new();
    for t in 0..r_threads {
        let s = fast_store.clone();
        rhandles.push(thread::spawn(move || {
            let snap = s.read_branch("main").unwrap();
            let mut hits = 0usize;
            for i in 0..r_ops {
                let k = format!("users:{:08}", (t * 6_000 + i) % 50_000);
                if snap.get(k.as_bytes()).unwrap().is_some() {
                    hits += 1;
                }
            }
            hits
        }));
    }
    let total_hits: usize = rhandles.into_iter().map(|h| h.join().unwrap()).sum();
    let r_secs = t_read.elapsed().as_secs_f64();
    println!(
        "Parallel MVCC Reads ({r_threads} threads, {total_hits} lookups): {:.0} QPS ({:.1} ms)",
        total_hits as f64 / r_secs,
        r_secs * 1000.0
    );

    // 5. Durable WAL Group Commit TPS (256 concurrent writer threads, real fsync on NVMe/APFS!)
    let t4 = Instant::now();
    let threads = 256;
    let ops_per_thread = 50;
    let mut handles = Vec::new();
    for t in 0..threads {
        let s = store.clone();
        handles.push(thread::spawn(move || {
            for i in 0..ops_per_thread {
                s.put("main", format!("gc:{t:03}:{i:04}"), format!("val-{i}"))
                    .unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let gc_secs = t4.elapsed().as_secs_f64();
    let total_tx = (threads * ops_per_thread) as f64;
    println!(
        "Durable WAL Group Commit ({threads} threads x {ops_per_thread} tx, real fsync): {:.0} durable TPS ({:.2} ms total)",
        total_tx / gc_secs,
        gc_secs * 1000.0
    );

    let _ = std::fs::remove_dir_all(&dir);
}

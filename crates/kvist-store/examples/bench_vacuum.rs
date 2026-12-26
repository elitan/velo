//! How long a vacuum takes on a long history, when there is nothing to free and when there is.
//!
//! `cargo run --release -p kvist-store --example bench_vacuum -- [rounds] [commits per round]`

use std::sync::Arc;
use std::time::{Duration, Instant};

use kvist_store::{KvistStore, OsFileIo, SimClock, StoreConfig, WriteBatch};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const ROWS: u32 = 100_000;

fn main() {
    let mut args = std::env::args().skip(1).map(|a| a.parse().unwrap());
    let rounds: u32 = args.next().unwrap_or(4);
    let commits: u32 = args.next().unwrap_or(20_000);
    let dir = std::env::temp_dir().join(format!("kvist-vacuum-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let clock = Arc::new(SimClock::new(1_000_000));
    let open = || {
        let config = StoreConfig {
            sync_wal_on_commit: false,
            ..StoreConfig::default()
        };
        let io = |name: &str| Arc::new(OsFileIo::open(dir.join(name)).unwrap());
        KvistStore::open_with_io(io("kvist.data"), io("kvist.wal"), clock.clone(), config).unwrap()
    };
    let time = |what: &str, run: &dyn Fn() -> String| {
        let start = Instant::now();
        let result = run();
        let ms = start.elapsed().as_secs_f64() * 1e3;
        println!("  {what:<44} {ms:>10.3} ms  {result}");
    };
    let vacuum = |store: &KvistStore| format!("{:?}", store.vacuum().unwrap());

    let mut rng = StdRng::seed_from_u64(1);
    let mut write = |store: &KvistStore, branch: &str, commits: u32| {
        for _ in 0..commits {
            let mut batch = WriteBatch::new(branch);
            // Like a transaction of pgbench: a few rows here and there.
            for _ in 0..3 {
                let row = rng.random_range(0..ROWS);
                batch.put(format!("{row:08}"), vec![rng.random::<u8>(); 90]);
            }
            clock.advance(1);
            store.commit(batch).unwrap();
        }
    };

    let mut store = open();
    let mut load = WriteBatch::new("main");
    for row in 0..ROWS {
        load.put(format!("{row:08}"), vec![0; 90]);
    }
    store.commit(load).unwrap();
    store.vacuum().unwrap();
    for round in 1..=rounds {
        write(&store, "main", commits);
        store.checkpoint().unwrap();
        let mb = store.stats().next_page_id * 4 / 1024;
        println!("round {round}: {} commits, {mb} MB", store.stats().commits);
        time("vacuum after the commits", &|| vacuum(&store));
        time("vacuum again", &|| vacuum(&store));
    }

    for nth in ["a", "another"] {
        println!("{nth} deleted branch with {} commits", commits / 10);
        store.create_branch("agent", "main").unwrap();
        write(&store, "agent", commits / 10);
        store.delete_branch("agent").unwrap();
        time("gc_pages(true)", &|| {
            format!("{} pages freed", store.gc_pages(true).unwrap())
        });
    }

    println!("the oldest {commits} commits expire");
    let keep = u64::from(rounds.saturating_sub(1) * commits);
    store.set_history_retention(Some(Duration::from_millis(keep)));
    time("vacuum", &|| vacuum(&store));
    time("vacuum again", &|| vacuum(&store));
    write(&store, "main", 100);
    time("vacuum after 100 more commits", &|| vacuum(&store));

    drop(store);
    store = open();
    println!("reopened");
    time("vacuum", &|| vacuum(&store));
    time("vacuum again", &|| vacuum(&store));
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

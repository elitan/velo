//! Real-world PostgreSQL branching research benchmark.
//!
//! Empirically compares all 4 branching strategies + Tier-1 Freeze/Thaw + Tier-2 Cold Wake
//! + COW Snapshot/Rollback against real PostgreSQL with 50,000 rows of data.

use std::sync::Arc;
use std::time::{Duration, Instant};

use kvist_core::{BranchLifecycleState, CloneStrategy, WalLevel};
use kvist_engine::{BranchCreateOptions, EngineConfig, KvistEngine, execute_sql};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,kvist_engine=info".into()),
        )
        .init();
    let _tmp_guard;
    let bench_dir = if let Ok(dir) = std::env::var("KVIST_BENCH_DIR") {
        let p = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&p)?;
        _tmp_guard = None;
        p
    } else {
        let tmp = tempfile::tempdir()?;
        let p = tmp.path().to_path_buf();
        _tmp_guard = Some(tmp);
        p
    };
    let engine = Arc::new(KvistEngine::new(EngineConfig::new(&bench_dir))?);

    println!("============================================================");
    println!("  Kvist v3 — PostgreSQL Branching Research Benchmark");
    println!("  Postgres: {}", engine.pg_version());
    println!(
        "  Storage:  {} (COW: {})",
        engine.storage().driver_name(),
        engine.storage().is_cow()
    );
    println!("============================================================\n");

    // 1. Cold template initdb vs cached template root creation
    let t0 = Instant::now();
    engine.ensure_template_cluster().await?;
    println!(
        "[0] One-time template initdb:          {:>7.2} ms",
        t0.elapsed().as_secs_f64() * 1000.0
    );

    let root = engine.create_root_branch("main").await?;
    println!(
        "[1] Root branch from cached template:  {:>7.2} ms  (clone: {:.2}ms, ready: {:.2}ms)",
        root.timings.total_ms, root.timings.clone_ms, root.timings.ready_ms
    );

    // Seed 50,000 rows (~10+ MB table + index) so we test on a non-trivial database
    let seed_start = Instant::now();
    execute_sql(
        root.handle.port,
        "postgres",
        "CREATE TABLE events (id SERIAL PRIMARY KEY, tenant TEXT NOT NULL, payload TEXT NOT NULL, created_at TIMESTAMPTZ DEFAULT now());
         INSERT INTO events (tenant, payload)
         SELECT 'tenant-' || (i % 100), repeat(md5(i::text), 4)
         FROM generate_series(1, 50000) AS i;
         CREATE INDEX idx_events_tenant ON events(tenant);",
        Duration::from_secs(30),
    )
    .await?;
    println!(
        "[2] Seeded 50,000 rows + index:        {:>7.2} ms\n",
        seed_start.elapsed().as_secs_f64() * 1000.0
    );

    // 2. Strategy A: CrashCow (clone live parent without checkpoint)
    let mut crash_times = Vec::new();
    for i in 0..3 {
        let id = format!("crash-{i}");
        let created = engine
            .create_branch(BranchCreateOptions {
                branch_id: id.clone(),
                parent_slot_id: root.slot_id.clone(),
                parent_port: Some(root.handle.port),
                parent_pid: Some(root.handle.pid),
                parent_state: BranchLifecycleState::Running,
                strategy: CloneStrategy::CrashCow,
                ephemeral_tuning: true,
                wal_level: WalLevel::Replica,
            })
            .await?;
        let verify = execute_sql(
            created.handle.port,
            "postgres",
            "SELECT count(*) FROM events",
            Duration::from_secs(5),
        )
        .await?;
        assert_eq!(verify.rows[0][0].as_deref(), Some("50000"));
        crash_times.push(created.timings.clone());
        engine.delete_branch(&id, &created.slot_id).await?;
    }
    print_strategy_summary(
        "Strategy A: CrashCow (live clone, crash recovery)",
        &crash_times,
    );

    // 3. Strategy B: CheckpointCow (CHECKPOINT + micro-quiesce + COW clone)
    let mut ckpt_times = Vec::new();
    for i in 0..3 {
        let id = format!("ckpt-{i}");
        let created = engine
            .create_branch(BranchCreateOptions {
                branch_id: id.clone(),
                parent_slot_id: root.slot_id.clone(),
                parent_port: Some(root.handle.port),
                parent_pid: Some(root.handle.pid),
                parent_state: BranchLifecycleState::Running,
                strategy: CloneStrategy::CheckpointCow,
                ephemeral_tuning: true,
                wal_level: WalLevel::Replica,
            })
            .await?;
        let verify = execute_sql(
            created.handle.port,
            "postgres",
            "SELECT count(*) FROM events",
            Duration::from_secs(5),
        )
        .await?;
        assert_eq!(verify.rows[0][0].as_deref(), Some("50000"));
        ckpt_times.push(created.timings.clone());
        engine.delete_branch(&id, &created.slot_id).await?;
    }
    print_strategy_summary(
        "Strategy B: CheckpointCow (CHECKPOINT + micro-quiesce)",
        &ckpt_times,
    );

    // 4. Strategy C: CleanSnapshot (clone from cleanly stopped DB_SHUTDOWNED snapshot -> 0 recovery!)
    // Create a clean base branch, stop it cleanly, then clone from its clean slot
    let clean_base = engine
        .create_branch(BranchCreateOptions {
            branch_id: "clean-base".into(),
            parent_slot_id: root.slot_id.clone(),
            parent_port: Some(root.handle.port),
            parent_pid: Some(root.handle.pid),
            parent_state: BranchLifecycleState::Running,
            strategy: CloneStrategy::CheckpointCow,
            ephemeral_tuning: true,
            wal_level: WalLevel::Replica,
        })
        .await?;
    engine.stop_branch("clean-base").await?;

    let mut clean_times = Vec::new();
    for i in 0..3 {
        let id = format!("clean-{i}");
        let created = engine
            .create_branch(BranchCreateOptions {
                branch_id: id.clone(),
                parent_slot_id: clean_base.slot_id.clone(),
                parent_port: None,
                parent_pid: None,
                parent_state: BranchLifecycleState::Stopped,
                strategy: CloneStrategy::CleanSnapshot,
                ephemeral_tuning: true,
                wal_level: WalLevel::Replica,
            })
            .await?;
        let verify = execute_sql(
            created.handle.port,
            "postgres",
            "SELECT count(*) FROM events",
            Duration::from_secs(5),
        )
        .await?;
        assert_eq!(verify.rows[0][0].as_deref(), Some("50000"));
        clean_times.push(created.timings.clone());
        engine.delete_branch(&id, &created.slot_id).await?;
    }
    engine
        .delete_branch("clean-base", &clean_base.slot_id)
        .await?;
    print_strategy_summary(
        "Strategy C: CleanSnapshot (cleanly stopped base, 0 WAL recovery)",
        &clean_times,
    );

    // 5. Strategy D: WarmStandby (streaming hot standby -> LSN sync + pg_promote!)
    let mut warm_times = Vec::new();
    for i in 0..3 {
        engine
            .prepare_warm_standby(
                &root.slot_id,
                root.handle.port,
                Some(root.handle.pid),
                WalLevel::Replica,
            )
            .await?;
        // Write a fresh row to root AFTER standby is ready to prove 0-staleness WAL catchup!
        let marker = format!("live-write-{i}");
        execute_sql(
            root.handle.port,
            "postgres",
            &format!("INSERT INTO events (tenant, payload) VALUES ('{marker}', 'fresh')"),
            Duration::from_secs(5),
        )
        .await?;

        let id = format!("warm-{i}");
        let created = engine
            .create_branch(BranchCreateOptions {
                branch_id: id.clone(),
                parent_slot_id: root.slot_id.clone(),
                parent_port: Some(root.handle.port),
                parent_pid: Some(root.handle.pid),
                parent_state: BranchLifecycleState::Running,
                strategy: CloneStrategy::WarmStandby,
                ephemeral_tuning: true,
                wal_level: WalLevel::Replica,
            })
            .await?;
        let verify = execute_sql(
            created.handle.port,
            "postgres",
            &format!("SELECT count(*) FROM events WHERE tenant = '{marker}'"),
            Duration::from_secs(5),
        )
        .await?;
        assert_eq!(verify.rows[0][0].as_deref(), Some("1"));
        // Verify writable!
        execute_sql(
            created.handle.port,
            "postgres",
            "INSERT INTO events (tenant, payload) VALUES ('branch-only', 'isolated')",
            Duration::from_secs(5),
        )
        .await?;
        warm_times.push(created.timings.clone());
        engine.delete_branch(&id, &created.slot_id).await?;
    }
    print_strategy_summary(
        "Strategy D: WarmStandby (streaming standby + pg_promote)",
        &warm_times,
    );

    // 6. Tier-1 Freeze/Thaw vs Tier-2 Stop/Cold-Wake
    let scale_branch = engine
        .create_branch(BranchCreateOptions {
            branch_id: "scale-test".into(),
            parent_slot_id: root.slot_id.clone(),
            parent_port: Some(root.handle.port),
            parent_pid: Some(root.handle.pid),
            parent_state: BranchLifecycleState::Running,
            strategy: CloneStrategy::CheckpointCow,
            ephemeral_tuning: true,
            wal_level: WalLevel::Replica,
        })
        .await?;

    let t_freeze = Instant::now();
    engine.freeze_branch("scale-test").await?;
    let freeze_ms = t_freeze.elapsed().as_secs_f64() * 1000.0;

    let t_thaw_query = Instant::now();
    let (thawed, thaw_ms) = engine.thaw_branch("scale-test").await?;
    execute_sql(thawed.port, "postgres", "SELECT 1", Duration::from_secs(5)).await?;
    let thaw_plus_query_ms = t_thaw_query.elapsed().as_secs_f64() * 1000.0;

    println!("\n[Scale-to-Zero Tier-1: SIGSTOP / SIGCONT]");
    println!(
        "  freeze:              {:>7.2} ms (0% CPU, warm RAM)",
        freeze_ms
    );
    println!(
        "  thaw + SELECT 1:     {:>7.2} ms (thaw: {:.2}ms)",
        thaw_plus_query_ms, thaw_ms
    );

    let t_stop = Instant::now();
    engine.stop_branch("scale-test").await?;
    let stop_ms = t_stop.elapsed().as_secs_f64() * 1000.0;

    let t_cold = Instant::now();
    let (cold_handle, wake_ms) = engine
        .start_existing_branch("scale-test", &scale_branch.slot_id, true)
        .await?;
    execute_sql(
        cold_handle.port,
        "postgres",
        "SELECT 1",
        Duration::from_secs(5),
    )
    .await?;
    let cold_plus_query_ms = t_cold.elapsed().as_secs_f64() * 1000.0;

    println!("\n[Scale-to-Zero Tier-2: Clean Stop / Cold Start]");
    println!("  clean stop:          {:>7.2} ms (0 MB RAM)", stop_ms);
    println!(
        "  cold wake + SELECT 1:{:>7.2} ms (boot: {:.2}ms)",
        cold_plus_query_ms, wake_ms
    );

    // 7. Named Snapshot + Destructive DROP TABLE + Instant Rollback!
    let snap = engine
        .create_snapshot(
            &scale_branch.slot_id,
            Some(cold_handle.port),
            Some(cold_handle.pid),
            BranchLifecycleState::Running,
        )
        .await?;
    execute_sql(
        cold_handle.port,
        "postgres",
        "DROP TABLE events;",
        Duration::from_secs(5),
    )
    .await?;

    let rollback = engine
        .rollback_branch_to_snapshot(
            "scale-test",
            &scale_branch.slot_id,
            &snap.snapshot_slot_id,
            true,
            WalLevel::Replica,
        )
        .await?;
    let restored_count = execute_sql(
        rollback.handle.port,
        "postgres",
        "SELECT count(*) FROM events",
        Duration::from_secs(5),
    )
    .await?;
    println!("\n[COW Snapshot & Instant Rollback]");
    println!(
        "  create snapshot:     {:>7.2} ms (quiesce: {:.2}ms, clone: {:.2}ms)",
        snap.timings.total_ms, snap.timings.quiesce_ms, snap.timings.clone_ms
    );
    println!(
        "  rollback to snap:    {:>7.2} ms (clone: {:.2}ms, boot: {:.2}ms) — recovered {} rows!",
        rollback.timings.total_ms,
        rollback.timings.clone_ms,
        rollback.timings.ready_ms,
        restored_count.rows[0][0].as_deref().unwrap_or("?")
    );

    engine.shutdown_all().await;
    Ok(())
}

fn print_strategy_summary(label: &str, runs: &[kvist_core::PhaseTimings]) {
    let avg_total = runs.iter().map(|r| r.total_ms).sum::<f64>() / runs.len() as f64;
    let avg_quiesce = runs.iter().map(|r| r.quiesce_ms).sum::<f64>() / runs.len() as f64;
    let avg_clone = runs.iter().map(|r| r.clone_ms).sum::<f64>() / runs.len() as f64;
    let avg_ready = runs.iter().map(|r| r.ready_ms).sum::<f64>() / runs.len() as f64;
    let min_total = runs
        .iter()
        .map(|r| r.total_ms)
        .fold(f64::INFINITY, f64::min);
    println!("[{label}]");
    println!(
        "  avg: {:>7.2} ms | best: {:>7.2} ms | quiesce: {:.2}ms | clone: {:.2}ms | ready/promote: {:.2}ms",
        avg_total, min_total, avg_quiesce, avg_clone, avg_ready
    );
}

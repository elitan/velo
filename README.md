<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-dark.svg">
    <img src="docs/assets/logo-light.svg" alt="Kvist" width="230">
  </picture>
</p>

<h3 align="center">Instant SQL database branching — in microseconds, with zero Postgres required.</h3>

<p align="center">
  Self-hosted Postgres-compatible branching in a single Rust binary, powered by <b>KvistDB</b> (native Rust CoW engine) or external PostgreSQL.<br>
  Branch, diff, 3-way merge, subscribe live, or rewind to any historical commit in microseconds.
</p>

<p align="center">
  <a href="https://github.com/elitan/kvist/actions/workflows/test.yml"><img src="https://github.com/elitan/kvist/actions/workflows/test.yml/badge.svg?branch=main" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-0c9b66" alt="MIT license"></a>
</p>

<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="#features">Features</a> ·
  <a href="#connect">Connect</a> ·
  <a href="#performance">Performance</a> ·
  <a href="#rest-api">REST API</a> ·
  <a href="#before-you-deploy">Before you deploy</a>
</p>

<p align="center">
  <img src="docs/assets/demo.gif" alt="Creating the branch feat-checkout in 39.7 ms, changing its schema, comparing it with main, then opening point-in-time recovery from the command bar" width="100%">
</p>

<p align="center"><sub>Real Postgres 18 on a Mac, with clients querying <code>main</code> the whole time. Debug build.</sub></p>

Every branch is a real, writable Postgres server with all the data of its parent. Files are shared until you change them, so a branch costs almost no disk. Idle branches go to sleep, and the next connection wakes them.

## Quick start

### Native KvistDB engine (zero Postgres install required!)

Run Kvist with the built-in native Rust Copy-on-Write engine (`KVIST_ENGINE=kvistdb`) — works on **any** OS or filesystem (macOS, Linux ext4, Windows, Docker) with sub-millisecond branching, 0 KB idle RAM per branch, native Git-for-Data SQL (`DIFF`/`MERGE`/`AS OF`), and live reactive SQL subscriptions:

```sh
git clone https://github.com/elitan/kvist.git && cd kvist
just setup
just build
KVIST_ENGINE=kvistdb HOST=127.0.0.1 ./target/release/app
```

Or run standalone `kvistdb` on port 5432 directly:

```sh
cargo run --release --bin kvistdb -- --listen 127.0.0.1:5432 --data-dir ./kvistdb-data
psql "postgresql://postgres@127.0.0.1:5432/postgres"
```

### External PostgreSQL engine (`KVIST_ENGINE=postgres`)

You can also orchestrate local PostgreSQL instances on APFS/ZFS/Btrfs/reflink — Kvist auto-detects PostgreSQL on your `PATH`, in Homebrew, or in `/usr/lib/postgresql`, and falls back to native KvistDB automatically when PostgreSQL is absent.

Open [localhost:3000](http://localhost:3000). The first start creates a project with a `main` branch and sample data. Connect with any Postgres driver (`psql`, Drizzle, Prisma, SQLx, `tokio-postgres`):

```sh
psql "postgresql://postgres%40main@127.0.0.1:54320/postgres?sslmode=disable"
```

## KvistDB Native Engine Highlights

- **4 KB Slotted CoW B+Tree & 64-bit Commit DAG (`crates/kvist-store`):** O(1) ~100 µs branching (a single 64-bit pointer, 0 KB idle RAM), O(N) sorted bulk B+Tree loader, 64-shard `PageCache`, pipelined Early-Lock-Release WAL Group Commit, dual-superblock atomic checkpoints, epoch GC (zero `VACUUM`, zero bloat), and **1,000,000-op Deterministic Simulation Testing (DST)** surviving 49,815 simulated power cuts & torn 4 KB writes with zero corruption.
- **Postgres-Dialect + Git-for-Data SQL (`crates/kvist-sql`):** Custom lexer/Pratt parser, lock-free compiled PK fast paths, PostgreSQL-default `READ COMMITTED` EvalPlanQual row locking + full **8/8 Hermitage Serializable SSI** (`BEGIN ISOLATION LEVEL SERIALIZABLE`), multi-core parallel B+Tree scans + ARM NEON SIMD aggregations, native `CREATE/DROP/RESET/DIFF/MERGE BRANCH`, `table@branch`, `AS OF` zero-replay time-travel, `BEGIN SPECULATIVE`/`COMMIT MERGE`, and branchable **JSONB (GIN) + BM25 Full-Text + HNSW Vector + Hybrid RRF Search**.
- **PostgreSQL Wire Protocol v3 (`crates/kvist-wire`):** Simple + Extended Query (Text & Binary codecs), native `COPY ... FROM STDIN`, `psql` meta-commands (`\dt`, `\dn`, `\l`), **SCRAM-SHA-256** authentication, **`rustls` TLS (`SSLRequest`)**, and real async **`LISTEN` / `NOTIFY`** + automatic reactive `kvist_branch_<branch>` commit notifications.
- **Cloud & Live Reactivity (`crates/kvist-db`):** Pure-Rust AWS SigV4 HTTP/HTTPS (`rustls`) S3/R2 immutable 4 KB page tiering with lazy on-demand page faulting, TCP CoW page-stream read replicas, and $O(\Delta)$ reactive CDC powering live auto-updating tables and SQL subscriptions in the dashboard.

### Verified Official Benchmarks & Compatibility Scorecard

| Benchmark / Official Test Suite | KvistDB (Native Rust) | Notes |
|---|---:|---|
| **`pgbench -i -s 1`** (100k rows `COPY FROM STDIN` + PKs) | **0.10 s** (100 ms) | O(N) sorted bulk B+Tree leaf builder |
| **`pgbench -S -c 16 -M prepared`** (Read-Only) | **168,873 TPS** | Zero-alloc pre-compiled PK plan + lock-free root |
| **`pgbench` TPC-B RW `-c 8`** (`-s 1`, 0% failed) | **4,832 TPS** (uncontended: **9,508 TPS**) | `READ COMMITTED` EvalPlanQual + ELR group commit |
| **TPC-H 25k `lineitem`** (Q1 / Q6 / Q12) | **2.8 ms / 2.6 ms / 1.0 ms** | Multi-core parallel B+Tree scans + NEON SIMD |
| **Branch create / Snapshot / Rollback / 3-Way Merge** | **0.13 ms / 0.05 ms / 0.04 ms / 0.41 ms** | Live Dashboard Benchmark Lab (0 KB idle RAM) |
| **Official `sqllogictest`** (9 suites) | **12,719 / 12,725 (99.95%)** | Runs in < 1 second |
| **Official Hermitage ACID Matrix** | **8 / 8 FULL SERIALIZABLE** | G0, G1a, G1b, G1c, P4, G-single, G2, G2-item (SSI) |
| **Real PostgreSQL Differential Oracle + PG Regress** | **100% row-for-row** | Plus real Drizzle ORM & `psql \dt/\dn/\l` |
| **1,000,000-Op DST Crash & Torn-Write Audit** | **0 corruptions** | 49,815 crashes, 80,137 diffs, 53,399 merges |

<details>
<summary><b>Reproduce KvistDB benchmarks & audits locally</b></summary>

```sh
# 1. Run full workspace tests, Hermitage ACID, PG differential oracle & PG regress
just verify

# 2. Run the 1,000,000-op parallel DST crash & torn-write audit (~60s)
cargo test --release -p kvist-store dst_one_million_ops -- --ignored --nocapture

# 3. Run unmodified PostgreSQL pgbench against standalone kvistdb
cargo build --release --bin kvistdb
./target/release/kvistdb --listen 127.0.0.1:16432 --data-dir /tmp/kvistdb-bench &
pgbench -h 127.0.0.1 -p 16432 -U postgres -i -s 1 postgres
pgbench -h 127.0.0.1 -p 16432 -U postgres -S -c 16 -j 8 -T 5 -M prepared postgres
pgbench -h 127.0.0.1 -p 16432 -U postgres -c 8 -j 4 -T 5 -M prepared postgres
```

</details>

## Features

- **Instant branches.** Fork any branch from a warm standby, a live parent or a snapshot. Set an expiry and preview databases clean up after themselves.
- **Scale to zero, in two steps.** An idle branch is first frozen (0% CPU, wakes in about 2 to 5 ms), then stopped (0 MB RAM, wakes in 24 to 40 ms). Clients just connect. Root branches stay awake.
- **Point-in-time recovery.** Pick a second on the timeline, in your own time zone, and get `main` back as it was. The window is yours to set, from off to a year.
- **Backup vault.** Scheduled, compressed full backups. Keep them for days, for years or forever, and pin the ones that matter.
- **Snapshots and rollback.** Capture a branch before a risky migration. Roll back and keep the same connection string.
- **Schema diff.** Compare the schema of any two branches, line by line.
- **Monitoring.** Live metrics, active sessions, slow queries from `pg_stat_statements`, and Postgres logs.
- **Roles and databases.** Each branch has its own, with SCRAM-SHA-256 passwords.
- **Branch protection.** A protected branch can't be deleted, reset or restored over.
- **SQL editor, table browser and `⌘K`.** Jump to any branch, page or action from the keyboard.

<table>
  <tr>
    <td width="50%"><a href="docs/assets/pitr.png"><img src="docs/assets/pitr.png" alt="Point-in-time recovery with a timeline, time zone picker and exact time"></a><br><sub><b>Point-in-time recovery.</b> Branch to a second, or restore in place.</sub></td>
    <td width="50%"><a href="docs/assets/schema-diff.png"><img src="docs/assets/schema-diff.png" alt="Schema diff between main and pr-1284-invoices with added and removed lines"></a><br><sub><b>Schema diff.</b> See what a pull request does to the schema.</sub></td>
  </tr>
  <tr>
    <td width="50%"><a href="docs/assets/query-performance.png"><img src="docs/assets/query-performance.png" alt="Query performance table sorted by total time"></a><br><sub><b>Query performance.</b> Total, mean, max, calls and cache hits.</sub></td>
    <td width="50%"><a href="docs/assets/command-bar.png"><img src="docs/assets/command-bar.png" alt="Command bar listing branches and actions"></a><br><sub><b>Command bar.</b> Every branch and action behind <kbd>⌘K</kbd>.</sub></td>
  </tr>
</table>

## Connect

All branches share one port. Put the branch name in the user name:

```sh
psql "postgresql://postgres%40feat-checkout@127.0.0.1:54320/postgres?sslmode=disable"
```

Or use Neon-style options, if your driver doesn't like an `@` in the user name:

```sh
psql "postgresql://postgres@127.0.0.1:54320/postgres?sslmode=disable&options=endpoint%3Dfeat-checkout"
```

These short names work for your first project. In other projects, add the project name: `my-project%2Ffeat-checkout`. The dashboard has the exact string for every branch, ready to copy.

## Performance

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/benchmarks-dark.svg">
  <img src="docs/assets/benchmarks-light.svg" alt="Bar chart of the latencies in the table below, on macOS APFS and Linux OpenZFS" width="100%">
</picture>

<details>
<summary><b>All numbers and how they were measured</b></summary>

<br>

| Operation | macOS, APFS | Linux, OpenZFS |
|---|---:|---:|
| Branch from warm standby, best | 22.1 ms | 27.7 ms |
| Branch from warm standby, average | 23.1 ms | 30.0 ms |
| Branch from clean snapshot | 29.6 ms | 100.6 ms |
| Branch from live parent, with checkpoint | 34.5 ms | 121.7 ms |
| Wake a frozen branch, to first `SELECT 1` | 1.58 ms | 5.02 ms |
| Wake a stopped branch, 10 clients at once | 24.4 ms | 40.0 ms |
| Take a snapshot | 7.7 ms | 85.6 ms |
| Roll back to a snapshot | 34.8 ms | 116.6 ms |
| Point-in-time recovery | 244 to 269 ms | not measured |
| Schema diff | about 70 ms | not measured |

- **Data:** a table with 50,000 rows and an index.
- **macOS:** APFS `clonefile(2)`, PostgreSQL 18.6.
- **Linux:** Hetzner `cx33` (4 vCPU, 8 GB RAM), Ubuntu 24.04, OpenZFS 2.2.2, PostgreSQL 16.16.
- **Disk on ZFS:** a snapshot of a 31.1 MB database used 396 KB of its own, with 1.84x LZ4 compression.

These are results from a quiet machine. A busy parent takes longer, because the new branch first waits for the latest writes. Point-in-time recovery also depends on how much history there is to replay.

</details>

Measure your own machine with `just bench`, or press **Run live benchmark** in the dashboard.

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/architecture-dark.svg">
  <img src="docs/assets/architecture-light.svg" alt="Clients reach one Kvist process, which routes to one Postgres process per branch on shared copy-on-write storage" width="100%">
</picture>

- **Fast creates.** Kvist keeps a standby streaming from each active parent. A new branch waits until the standby has the parent's latest write, then promotes it. The next standby starts in the background.
- **Fast wakes.** A frozen branch is paused with `SIGSTOP` and stays in memory. If many clients hit a sleeping branch at once, it is woken only once.
- **Fast recovery.** Kvist clones the nearest snapshot or unpacks a backup, then replays the write-ahead log up to the second you picked. Restoring in place takes a safety snapshot first.

Kvist uses APFS on macOS and OpenZFS on Linux. On Linux, put `KVIST_DATA_DIR` on a ZFS dataset and run Kvist as a non-root user that is allowed to create and mount datasets. On other file systems Kvist still works, but it makes full copies, which are slower and use more disk.

## REST API

Give every pull request its own database:

```sh
curl -X POST http://localhost:3000/api/v1/branches \
  -H "Authorization: Bearer $KVIST_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"name": "pr-42", "ttlHours": 24}'
```

The response has the connection string in `branch.connection.uri`. Delete the branch when you are done, or let it expire.

| Method | Path under `/api/v1` | |
|---|---|---|
| `GET` | `/projects` | List projects |
| `GET` `POST` | `/branches` | List or create branches |
| `GET` `DELETE` | `/branches/{slug}` | Read or delete a branch |
| `POST` | `/branches/{slug}/reset` | Reset to the parent's data |
| `POST` | `/branches/{slug}/snapshots` | Take a snapshot |
| `GET` | `/branches/{slug}/schema-diff` | Compare schemas |
| `GET` | `/branches/{slug}/metrics` | Live metrics |
| `GET` | `/branches/{slug}/logs` | Postgres logs |
| `GET` | `/branches/{slug}/roles` | List roles |
| `GET` | `/branches/{slug}/databases` | List databases |
| `GET` | `/openapi.json` | OpenAPI document for the core endpoints |

Create API keys in the dashboard under **API & Settings**.

## Before you deploy

Kvist is built for localhost and private networks. Know this before you put it on a server:

- **The dashboard has no login.** Anyone who can open it can run SQL. It listens on all interfaces unless you set `HOST=127.0.0.1`. To share it, use a private network or a reverse proxy with authentication.
- **The REST API is open until you create the first API key.** Keys protect the REST API only, not the dashboard.
- **The `postgres` user needs no password through the proxy.** Other roles do. The proxy listens on `127.0.0.1` by default. Keep it on a network you trust.
- **The proxy has no TLS yet.** Use `sslmode=disable`, and a VPN or SSH tunnel between machines.
- **Branches favor speed over crash safety.** Child branches run with `fsync` off, so a power cut can damage them. Root branches use normal Postgres durability.
- **Backups stay on the same machine.** There is no S3 upload yet, so copy `KVIST_DATA_DIR/backups` somewhere else.
- **Cancel requests don't reach Postgres yet.** `Ctrl+C` in `psql` won't stop a running query through the proxy.

## Configuration

Set these as environment variables. All are optional.

| Variable | Default | |
|---|---|---|
| `HOST` | `0.0.0.0` | Dashboard and API address |
| `PORT` | `3000` | Dashboard and API port |
| `DATABASE_URL` | `sqlite:data/app.db` | Kvist's own state |
| `KVIST_DATA_DIR` | `data/kvist` | Branches, snapshots, backups and WAL |
| `KVIST_PROXY_HOST` | `127.0.0.1` | Postgres proxy address |
| `KVIST_PROXY_PORT` | `54320` | Postgres proxy port |
| `KVIST_FREEZE_TIMEOUT_SECS` | `60` | Idle time before a branch is frozen, `0` for never |
| `KVIST_IDLE_TIMEOUT_SECS` | `300` | Idle time before a branch is stopped, `0` for never |
| `KVIST_WARM_POOL_SIZE` | `1` | Standbys per active parent, 1 to 8 |
| `KVIST_STORAGE` | `auto` | `apfs`, `zfs` or `copy` |
| `KVIST_ZFS_DATASET` | detected | ZFS dataset to use |
| `KVIST_PG_BIN` | detected | Folder with the Postgres binaries |

## Development

```sh
just dev      # API on :3000, proxy on :54320, Vite on :5173
just check    # after each change: migrate, generate types, compile, typecheck
just verify   # before you finish: check, format, lint, test, build the frontend
```

| Path | What is in it |
|---|---|
| `crates/kvist-core` | Shared types and traits |
| `crates/kvist-engine` | Storage, Postgres processes, snapshots and recovery |
| `crates/kvist-proxy` | Postgres proxy, wake on connect, idle handling |
| `server` | API, background jobs and SQLite state |
| `web` | React dashboard |

The server and dashboard are built with [northstack](https://github.com/elitan/northstack). Its conventions are in [`docs/northstack.md`](docs/northstack.md).

## License

[MIT](LICENSE)

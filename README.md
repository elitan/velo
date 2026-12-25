<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-dark.svg">
    <img src="docs/assets/logo-light.svg" alt="Kvist" width="240">
  </picture>
</p>

<h3 align="center">A Postgres-compatible SQL database built from scratch in Rust where branching costs microseconds.</h3>

<p align="center">
  <b>Kvist</b> (Swedish for <i>twig / branch</i>) ships as a single Rust binary with two engines:<br>
  <b>KvistDB</b> — a ground-up Copy-on-Write SQL engine with zero Postgres required — or <b>external PostgreSQL</b> orchestration on APFS/ZFS.<br>
  Fork, diff, 3-way merge, time-travel, and subscribe live to SQL branches over standard PostgreSQL wire protocol v3.
</p>

<p align="center">
  <a href="https://github.com/elitan/kvist/actions/workflows/test.yml"><img src="https://github.com/elitan/kvist/actions/workflows/test.yml/badge.svg?branch=main" alt="CI status"></a>
  <a href="#benchmarks--correctness"><img src="https://img.shields.io/badge/pgbench%20RO-168.9k%20TPS-0c9b66" alt="168.9k TPS pgbench read-only"></a>
  <a href="#benchmarks--correctness"><img src="https://img.shields.io/badge/Hermitage%20ACID-8%2F8%20SSI-0c9b66" alt="8/8 Hermitage Serializable"></a>
  <a href="#benchmarks--correctness"><img src="https://img.shields.io/badge/DST%20Crash%20Audit-1M%20ops%20%C2%B7%200%20corruptions-0c9b66" alt="1M-op DST Crash Audit"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="MIT license"></a>
</p>

<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="#git-for-data-sql">Git-for-Data SQL</a> ·
  <a href="#benchmarks--correctness">Benchmarks</a> ·
  <a href="#8020-postgresql-compatibility">Compatibility</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#rest-api">REST API</a> ·
  <a href="#production--security">Production</a>
</p>

<p align="center">
  <a href="docs/assets/kvist-git-studio.png"><img src="docs/assets/kvist-git-studio.png" alt="Kvist Git for Data Studio showing field-level branch diff, 3-way merge, and commit DAG" width="100%"></a>
</p>

<p align="center"><sub><b>Git for Data Studio</b> on native KvistDB: O(Δ) row &amp; schema diff, visual 3-way merge conflict resolution, and commit DAG time-travel.</sub></p>

---

## Why Kvist?

Code has been cheap to branch for decades; databases have remained heavy, fragile, and expensive to copy. Kvist puts branching **inside the storage engine itself**:

- **Microsecond branching, 0 KB idle RAM, any filesystem.** In native **KvistDB** mode, a branch is a single 64-bit pointer in a Copy-on-Write commit DAG. Spin up thousands of isolated databases for PR previews, parallel CI tests, and AI coding agents on macOS, Linux `ext4`, Windows, or Docker — no APFS, ZFS, or external Postgres binary required.
- **Git-for-Data directly in SQL.** Run `CREATE BRANCH`, `SELECT * FROM users@main`, `AS OF '-5m'` zero-replay time-travel, `DIFF BRANCH`, 3-way `MERGE BRANCH`, and `BEGIN SPECULATIVE` transactions straight from `psql`, Drizzle, SQLx, or `tokio-postgres`.
- **No `VACUUM`, no bloat, no PgBouncer.** 64-bit MVCC commit IDs with epoch-based CoW page reclamation eliminate table bloat and XID wraparound. Async Tokio sessions handle thousands of concurrent connections natively.
- **Live Reactive SQL & Multi-Modal Built-In.** Native PostgreSQL `LISTEN` / `NOTIFY` + automatic `kvist_branch_<branch>` commit notifications power live auto-updating UI tables and reactive SQL subscriptions. Relational tables, **JSONB (GIN)**, **BM25 Full-Text**, and **HNSW Vector** indexes live on the exact same CoW pages — so your search and vector indexes branch in microseconds too.
- **Full external PostgreSQL when you want it.** Need PL/pgSQL or C extensions? Set `KVIST_ENGINE=postgres` to orchestrate real PostgreSQL processes with warm streaming standbys (~23 ms branches) and two-tier scale-to-zero (`SIGSTOP` freeze + clean stop).

---

## Quick start

### 1. Standalone `kvistdb` server (zero Postgres install)

Run KvistDB directly as a single-binary PostgreSQL-compatible server on port `5432`:

```sh
git clone https://github.com/elitan/kvist.git && cd kvist
cargo run --release --bin kvistdb -- --listen 127.0.0.1:5432 --data-dir ./kvistdb-data
```

Connect with `psql` or any PostgreSQL driver:

```sh
psql "postgresql://postgres@127.0.0.1:5432/postgres"
```

### 2. Full Kvist Control Plane + Web Dashboard (`KVIST_ENGINE=kvistdb`)

Run the embedded React dashboard, REST API, single-port proxy, PITR timeline, and Git for Data Studio — with zero Postgres required:

```sh
just setup
just build
KVIST_ENGINE=kvistdb KVIST_AUTH_DISABLED=1 HOST=127.0.0.1 ./target/release/app
```

Open [http://localhost:3000](http://localhost:3000). On first start Kvist bootstraps a `default` project with a `main` branch and sample data. Connect any driver through the single-port proxy:

```sh
psql "postgresql://postgres%40main@127.0.0.1:54320/postgres?sslmode=disable"
```

> Remove `KVIST_AUTH_DISABLED=1` when deploying — Kvist prompts you to create an Argon2id administrator account on first visit (or via `KVIST_ADMIN_EMAIL` / `KVIST_ADMIN_PASSWORD`).

### 3. External PostgreSQL Mode (`KVIST_ENGINE=postgres`)

Kvist auto-detects local PostgreSQL binaries (`PATH`, Homebrew, `/usr/lib/postgresql`) and falls back to native KvistDB automatically when PostgreSQL is not installed. Force external Postgres explicitly with:

```sh
KVIST_ENGINE=postgres HOST=127.0.0.1 ./target/release/app
```

---

## Git-for-Data SQL

Every KvistDB extension runs over standard PostgreSQL wire protocol v3 — use them from `psql`, SQLx, Drizzle, or the built-in SQL editor:

```sql
-- 1. Branch in microseconds (O(1) 64-bit DAG pointer, 0 KB idle RAM)
CREATE BRANCH feat_billing FROM main;
USE BRANCH feat_billing;

-- 2. Test schema migrations & mutations in full isolation
ALTER TABLE workspaces ADD COLUMN seats INT DEFAULT 5;
UPDATE workspaces SET plan = 'enterprise', seats = 50 WHERE slug = 'northstar-ai';

-- 3. Cross-branch queries & zero-replay PITR time-travel
SELECT slug, plan FROM workspaces@main;
SELECT slug, plan FROM workspaces AS OF '-5m';

-- 4. O(Δ) structural diff & 3-way schema + column-level merge
DIFF BRANCH feat_billing WITH main;
MERGE BRANCH feat_billing INTO main;

-- 5. Speculative transactions (great for AI agents & dry-run migrations)
BEGIN SPECULATIVE;
DELETE FROM deployments WHERE status = 'failed';
-- Inspect results, then either COMMIT MERGE or ROLLBACK in < 1 ms!
ROLLBACK;

-- 6. Live Reactive SQL & PostgreSQL LISTEN / NOTIFY
LISTEN kvist_branch_main;          -- fires automatically on every commit to `main`
NOTIFY deploys, 'release-v3.2';

-- 7. Branchable Hybrid BM25 Full-Text + HNSW Vector Search (Reciprocal Rank Fusion)
CREATE INDEX docs_fts ON docs USING fts(body);
CREATE INDEX docs_vec ON docs USING hnsw(embedding vector_cosine_ops);
SELECT id, title
FROM docs
ORDER BY rrf(bm25_score(body, 'instant cow branching'), embedding <=> '[0.12, 0.88, ...]') DESC
LIMIT 10;
```

---

## Benchmarks & Correctness

Every metric below is measured against unmodified PostgreSQL tools (`pgbench`, `psql`), official third-party test suites (`sqllogictest`, Hermitage, PG Regress), and deterministic fault injection — no hand-waved claims.

### KvistDB Native Rust Engine Scorecard

| Benchmark / Verification Suite | Result | How It Achieves It |
|---|---:|---|
| **`pgbench -i -s 1`** (100k rows `COPY FROM STDIN` + PKs) | **0.10 s** (100 ms) | O(N) bottom-up sorted bulk B+Tree leaf builder |
| **`pgbench -S -c 16 -M prepared`** (Read-Only) | **168,873 TPS** | Lock-free atomic root + 64-shard cache + pre-compiled PK fast path |
| **`pgbench` TPC-B RW `-c 8`** (`-s 1`, 0% failed) | **4,832 TPS** | PostgreSQL-default `READ COMMITTED` EvalPlanQual + ELR WAL Group Commit |
| **`pgbench` Uncontended RW `-c 8`** | **9,508 TPS** | Keyless lock-free append + two-phase pipelined WAL sync |
| **TPC-H 25k `lineitem`** (Q1 / Q6 / Q12) | **2.8 ms / 2.6 ms / 1.0 ms** | Multi-core parallel B+Tree scans + ARM NEON SIMD aggregations |
| **Branch / Snapshot / Rollback / 3-Way Merge** | **0.13 / 0.05 / 0.04 / 0.41 ms** | Live Dashboard Benchmark Lab (0 KB idle RAM per branch) |
| **Official `sqllogictest`** (9 suites) | **12,719 / 12,725 (99.95%)** | Runs end-to-end in < 1 second |
| **Official Hermitage ACID Matrix** | **8 / 8 FULL SERIALIZABLE** | G0, G1a, G1b, G1c, P4, G-single, G2, G2-item (`BEGIN ISOLATION LEVEL SERIALIZABLE`) |
| **PostgreSQL Differential Oracle + PG Regress** | **100% row-for-row** | Cross-checked against local Postgres + real Drizzle ORM + `psql \dt/\dn/\l` |
| **1,000,000-Op DST Crash & Torn-Write Audit** | **0 corruptions** | Survived 49,815 simulated power cuts, 80,137 diffs, 53,399 merges, 2.76M reclaimed pages |

<details>
<summary><b>Reproduce KvistDB benchmarks & audits locally</b></summary>

```sh
# 1. Full workspace verification (unit, integration, Hermitage 8/8, PG differential oracle, PG regress, Drizzle, frontend build)
just verify

# 2. 1,000,000-op parallel Deterministic Simulation Testing (DST) crash & torn-write audit (~60s)
cargo test --release -p kvist-store dst_one_million_ops -- --ignored --nocapture

# 3. Unmodified PostgreSQL pgbench against standalone kvistdb
cargo build --release --bin kvistdb
./target/release/kvistdb --listen 127.0.0.1:16432 --data-dir /tmp/kvistdb-bench &
pgbench -h 127.0.0.1 -p 16432 -U postgres -i -s 1 postgres
pgbench -h 127.0.0.1 -p 16432 -U postgres -S -c 16 -j 8 -T 5 -M prepared postgres
pgbench -h 127.0.0.1 -p 16432 -U postgres -c 8 -j 4 -T 5 -M prepared postgres
```

</details>

<details>
<summary><b>External PostgreSQL engine benchmarks (<code>KVIST_ENGINE=postgres</code> on APFS &amp; OpenZFS)</b></summary>

<br>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/benchmarks-dark.svg">
  <img src="docs/assets/benchmarks-light.svg" alt="External Postgres latencies on macOS APFS and Linux OpenZFS" width="100%">
</picture>

| Operation (50,000 rows + index) | macOS (APFS `clonefile`) | Linux (OpenZFS 2.2) |
|---|---:|---:|
| Branch from warm standby (best / avg) | 22.1 ms / 23.1 ms | 27.7 ms / 30.0 ms |
| Branch from clean snapshot | 29.6 ms | 100.6 ms |
| Branch from live parent (with checkpoint) | 34.5 ms | 121.7 ms |
| Wake a frozen branch (`SIGCONT` → `SELECT 1`) | 1.58 ms | 5.02 ms |
| Wake a stopped branch (10 concurrent clients) | 24.4 ms | 40.0 ms |
| Capture COW snapshot / Rollback | 7.7 ms / 34.8 ms | 85.6 ms / 116.6 ms |
| Point-in-time recovery (snapshot + WAL replay) | 244–269 ms | — |

Measure your own machine anytime with `just bench`, or press **Run live benchmark** in the dashboard.

</details>

---

## 80/20 PostgreSQL Compatibility

KvistDB focuses on the **80% of PostgreSQL that powers ~95% of modern applications** while skipping decades of legacy C surface area — and when you need the remaining 20%, `KVIST_ENGINE=postgres` is one environment variable away.

| Supported in KvistDB Today | Intentionally Out of Scope (Use `KVIST_ENGINE=postgres`) |
|---|---|
| **Wire Protocol v3:** Simple & Extended Query (`Parse`/`Bind`/`Describe`/`Execute`/`Sync`), Text + Binary codecs, `COPY ... FROM STDIN`, `LISTEN`/`NOTIFY`, **SCRAM-SHA-256**, **`rustls` TLS (`SSLRequest`)** | PL/pgSQL & server-side stored procedures / triggers |
| **Clients & ORMs:** `psql` (including `\dt`, `\dn`, `\l`), `sqlx`, `tokio-postgres`, `node-postgres`, `postgres.js`, **Drizzle ORM** migrations & CRUD | PostgreSQL C extension ABI (`pg_stat_statements`, PostGIS, etc.) |
| **Types:** `INT`/`BIGINT`/`SMALLINT`, `FLOAT`/`DOUBLE`, `NUMERIC`, `BOOL`, `TEXT`/`VARCHAR`, `BYTEA`, `UUID`, `DATE`/`TIMESTAMP`/`TIMESTAMPTZ`, `JSONB`, Arrays, `SERIAL`/`IDENTITY`, `VECTOR(N)` | Table inheritance, rules, XML, geometric & range types |
| **SQL & ACID:** `SELECT/INSERT/UPDATE/DELETE`, `ON CONFLICT DO UPDATE/NOTHING`, `RETURNING`, `ALTER TABLE`, `JOIN`s, `GROUP BY`/`HAVING`, `DISTINCT ON`, CTEs (`WITH`, recursive), subqueries, window functions, `::cast`, `ILIKE`, POSIX regex (`~`/`~*`), `PK`/`UNIQUE`/`FK`/`CHECK`, `READ COMMITTED` (EvalPlanQual) + **8/8 Serializable SSI**, savepoints | Two-phase commit (`PREPARE TRANSACTION`) and logical replication slots |
| **Beyond Postgres:** 64-bit Commit DAG, microsecond branches, `DIFF`/`MERGE BRANCH`, `table@branch`, `AS OF` PITR, `BEGIN SPECULATIVE`, branchable JSONB GIN + BM25 FTS + HNSW Vector + RRF, pure-Rust HTTPS S3/R2 4 KB page tiering, TCP CoW read replicas | `VACUUM` tuning, autovacuum bloat, and PgBouncer |

---

## Dashboard & UI

Kvist embeds a fast React + shadcn/ui control plane compiled directly into the single Rust binary:

<table>
  <tr>
    <td width="50%"><a href="docs/assets/kvist-branches.png"><img src="docs/assets/kvist-branches.png" alt="Redesigned Kvist Branches overview with branch tree, filters, and engine metrics"></a><br><sub><b>Branches overview.</b> Filterable branch tree, one-click fork, connection URIs, and live engine telemetry.</sub></td>
    <td width="50%"><a href="docs/assets/kvist-git-studio.png"><img src="docs/assets/kvist-git-studio.png" alt="Git for Data Studio showing table-grouped field diffs, merge conflict resolution, and commit DAG"></a><br><sub><b>Git for Data Studio.</b> Table-grouped field diffs, interactive 3-way merge conflict resolution, and visual commit DAG.</sub></td>
  </tr>
  <tr>
    <td width="50%"><a href="docs/assets/pitr.png"><img src="docs/assets/pitr.png" alt="Point-in-time recovery timeline with time zone picker"></a><br><sub><b>Point-in-time recovery.</b> Jump to any timestamp — zero-replay on KvistDB or snapshot + WAL replay on Postgres.</sub></td>
    <td width="50%"><a href="docs/assets/schema-diff.png"><img src="docs/assets/schema-diff.png" alt="Line-by-line schema diff between two branches"></a><br><sub><b>Schema diff &amp; live SQL studio.</b> Compare DDL line by line, browse live-updating tables, and run reactive SQL subscriptions.</sub></td>
  </tr>
</table>

---

## Architecture

### Native KvistDB Engine (`KVIST_ENGINE=kvistdb`)

```mermaid
flowchart LR
  Clients["Postgres Clients\n(psql · SQLx · Drizzle · Apps)"] --> Wire["kvist-wire\nPG v3 · Binary/Text · TLS · SCRAM\nLISTEN/NOTIFY · COPY"]
  Browser["Dashboard & REST\n(React · SSE · /api/v1)"] --> Server["server (northstack)\nAuth · RBAC · Jobs · Audit · Metrics"]
  Server --> Manager["kvist-db\nMulti-project Manager · S3/R2 Tiering\nCoW Read Replicas · Commit Hooks"]
  Wire --> Sql["kvist-sql\nPratt Parser · Compiled PK Fast Path\nParallel + NEON Vectorized Executor\nREAD COMMITTED + 8/8 SSI · FTS/HNSW"]
  Manager --> Sql
  Sql --> Store["kvist-store\n4 KB Slotted CoW B+Tree · 64-Shard Cache\nELR WAL Group Commit · Dual Superblock\n64-bit Commit/Branch DAG · O(Δ) Diff/Merge"]
```

<details>
<summary><b>External PostgreSQL orchestration architecture (<code>KVIST_ENGINE=postgres</code>)</b></summary>

<br>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/architecture-dark.svg">
  <img src="docs/assets/architecture-light.svg" alt="External Postgres architecture: single Kvist proxy routing to per-branch Postgres instances on APFS/ZFS" width="100%">
</picture>

</details>

### Workspace Crate Map

| Path | Responsibility |
|---|---|
| `crates/kvist-store` | 4 KB slotted CoW B+Tree, overflow pages, O(N) bulk loader, 64-shard `PageCache`, Early-Lock-Release WAL group commit, dual-superblock checkpoints, 64-bit Commit/Branch DAG, epoch GC, O(Δ) diff & 3-way merge, `StorageIo` trait + DST crash simulator |
| `crates/kvist-sql` | Hand-rolled Postgres + Git-for-Data lexer/Pratt parser, versioned catalog, cost-based planner, compiled OLTP fast path, parallel + ARM NEON vectorized executor, `READ COMMITTED` EvalPlanQual + 8/8 Serializable SSI, JSONB GIN, BM25 FTS, HNSW vector & RRF |
| `crates/kvist-wire` | Hand-rolled PostgreSQL Wire Protocol v3 server (Simple + Extended Query, Binary & Text codecs, `COPY FROM STDIN`, SCRAM-SHA-256, `rustls` TLS, async `LISTEN`/`NOTIFY`, virtual `pg_catalog`/`information_schema`) |
| `crates/kvist-db` | Standalone `kvistdb` binary, embeddable Rust library API (`kvist_db::open`), `KvistDbManager`, pure-Rust HTTPS AWS SigV4 S3/R2 4 KB page tiering, and TCP CoW read-replica streaming |
| `crates/kvist-core` | Shared control-plane traits, lifecycle states, and timing types |
| `crates/kvist-engine` | External PostgreSQL orchestration: APFS/ZFS/reflink storage drivers, warm streaming standby pool, two-tier freeze/stop, compressed backups, and WAL PITR |
| `crates/kvist-proxy` | Single-port PostgreSQL wire proxy with `@branch` / `options=endpoint=` / SNI routing, TLS termination, connection limits, and wake-on-connect |
| `server` | Thin [northstack](https://github.com/elitan/northstack) control plane: RPC procedures, REST API, Argon2id auth, audit logs, Prometheus `/metrics`, S3 backup replication, webhook alerts, and SSE realtime hub |
| `web` | Embedded React + TypeScript + shadcn/ui dashboard (Branches, Git for Data Studio, Live SQL Editor, Tables, Backups & PITR, Benchmark Lab, Settings) |
| `cli` | `northstack` workspace tooling (`just check`, `just verify`, `just dev`) |

---

## Connect

All branches share one proxy port (`54320` by default). Put the branch name in the username:

```sh
psql "postgresql://postgres%40feat-checkout@127.0.0.1:54320/postgres?sslmode=disable"
```

Or use Neon-compatible options if your driver dislikes `@` in the username:

```sh
psql "postgresql://postgres@127.0.0.1:54320/postgres?sslmode=disable&options=endpoint%3Dfeat-checkout"
```

For non-default projects, prefix with the project slug (`my-project%2Ffeat-checkout`). When proxy TLS is enabled (`KVIST_PROXY_TLS_CERT` + `KVIST_PROXY_TLS_KEY`), use `sslmode=require` (SNI subdomain routing is also supported via `KVIST_PROXY_SNI_DOMAIN`).

---

## REST API

Give every pull request or AI agent its own isolated database:

```sh
curl -X POST http://localhost:3000/api/v1/branches \
  -H "Authorization: Bearer $KVIST_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"name": "pr-42", "ttlHours": 24}'
```

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/api/v1/health` | Deep readiness check (SQLite, root branches, disk headroom) |
| `GET` | `/metrics` | Prometheus metrics exposition (token or session protected) |
| `GET` | `/api/v1/projects` | List projects |
| `GET` `POST` | `/api/v1/branches` | List or create branches |
| `GET` `DELETE` | `/api/v1/branches/{slug}` | Inspect or delete a branch |
| `POST` | `/api/v1/branches/{slug}/reset` | Atomically reset branch to its parent |
| `POST` | `/api/v1/branches/{slug}/snapshots` | Capture an instant COW snapshot |
| `GET` | `/api/v1/branches/{slug}/schema-diff` | Compare schemas against parent |
| `GET` | `/api/v1/branches/{slug}/metrics` | Live branch metrics |
| `GET` | `/api/v1/branches/{slug}/logs` | Branch logs |
| `GET` | `/api/v1/branches/{slug}/roles` | List roles |
| `GET` | `/api/v1/branches/{slug}/databases` | List databases |
| `GET` | `/api/v1/openapi.json` | OpenAPI 3 specification |

---

## Production & Security

Kvist ships with production hardening out of the box:

- **Authenticated Dashboard & Fail-Closed REST API:** Dashboard RPCs and SSE require login by default (`KVIST_AUTH_DISABLED=1` opts out for local dev). First start presents an Argon2id admin setup screen (or headless bootstrap via `KVIST_ADMIN_EMAIL` + `KVIST_ADMIN_PASSWORD`). `/api/v1/*` fails closed until you create an API key in **API & Settings** (or explicitly opt into `KVIST_ALLOW_OPEN_API=1`).
- **TLS & SCRAM-SHA-256 Authentication:** Both the embedded proxy (`KVIST_PROXY_TLS_CERT`/`KEY`, `KVIST_PROXY_REQUIRE_TLS`) and standalone `kvistdb` (`--tls-cert`/`--tls-key`, `--password`) support `rustls` TLS (`SSLRequest`) and RFC 5802 SCRAM-SHA-256.
- **Crash-Safe Durability & Protected-Branch Guardrails:** KvistDB commits through a checksummed WAL with group commit + dual-superblock checkpoints (audited across 1M DST ops). Protected branches block deletes, resets, in-place restores, and unconfirmed mutating SQL in the SQL editor, recording an immutable trail in `audit_logs`.
- **SHA-256 Verified Backups & Off-Site S3/R2 Replication:** Compressed backups record SHA-256 checksums, reject tampered archives on restore, and replicate archives + WAL segments off-site via AWS SigV4 (`KVIST_S3_ACCESS_KEY_ID` / `KVIST_S3_SECRET_ACCESS_KEY`).
- **Observability & Alerting:** Prometheus `/metrics`, deep `/api/v1/health`, orphan storage garbage collection, and HMAC-SHA256 signed operational alert webhooks (`KVIST_ALERT_WEBHOOK_URL` / `KVIST_ALERT_WEBHOOK_SECRET`).

---

## Configuration

All environment variables are optional (see [`.env.example`](.env.example)):

| Variable | Default | Description |
|---|---|---|
| `KVIST_ENGINE` | auto | `kvistdb` (native Rust CoW engine) or `postgres` (external PostgreSQL); auto-falls back to `kvistdb` if Postgres is not installed |
| `HOST` / `PORT` | `0.0.0.0` / `3000` | Dashboard and REST API bind address & port |
| `DATABASE_URL` | `sqlite:data/app.db` | Control-plane SQLite database |
| `KVIST_DATA_DIR` | `data/kvist` | Storage directory for KvistDB stores, Postgres slots, snapshots, backups, and WAL |
| `KVIST_PROXY_HOST` / `KVIST_PROXY_PORT` | `127.0.0.1` / `54320` | Single-port PostgreSQL wire proxy address & port |
| `KVIST_PROXY_TLS_CERT` / `KVIST_PROXY_TLS_KEY` | unset | PEM certificate & key to enable TLS (`SSLRequest`) on the proxy |
| `KVIST_PROXY_REQUIRE_TLS` | `false` | Reject non-TLS proxy connections |
| `KVIST_PROXY_SNI_DOMAIN` | unset | Optional base domain for SNI branch routing |
| `KVIST_AUTH_DISABLED` | `false` | Set `1` to disable dashboard login for local development |
| `KVIST_ADMIN_EMAIL` / `KVIST_ADMIN_PASSWORD` | unset | Optional headless first-run admin bootstrap |
| `KVIST_ALLOW_OPEN_API` | `false` | Allow unauthenticated `/api/v1/*` when zero API keys exist |
| `KVIST_POSTGRES_PASSWORD` | unset | Require SCRAM-SHA-256 password on external Postgres branches |
| `KVIST_S3_ACCESS_KEY_ID` / `KVIST_S3_SECRET_ACCESS_KEY` | unset | Credentials for S3 / Cloudflare R2 / MinIO off-site backups & page tiering |
| `KVIST_ALERT_WEBHOOK_URL` / `KVIST_ALERT_WEBHOOK_SECRET` | unset | Webhook endpoint & HMAC-SHA256 secret for operational alerts |
| `METRICS_TOKEN` / `KVIST_PUBLIC_METRICS` | unset / `false` | Bearer token or public access for Prometheus `/metrics` |
| `KVIST_FREEZE_TIMEOUT_SECS` / `KVIST_IDLE_TIMEOUT_SECS` | `60` / `300` | External Postgres idle freeze (`SIGSTOP`) & clean stop timeouts (`0` disables) |
| `KVIST_STORAGE` / `KVIST_ZFS_DATASET` / `KVIST_PG_BIN` | `auto` / detected | External Postgres storage driver (`apfs`/`zfs`/`copy`), ZFS dataset, and Postgres bin path |

---

## Development

```sh
just dev        # API on :3000, proxy on :54320, Vite on :5173
just check      # Fast loop: migrate, generate DB/TS types, compile, typecheck
just verify     # Full gate: check, fmt, clippy, workspace tests, offline sqlx, frontend build
just test-rust  # Run all Rust unit, integration, Hermitage, DST & PG differential tests
```

The control plane and dashboard are built with [northstack](https://github.com/elitan/northstack) — see [`docs/northstack.md`](docs/northstack.md) for conventions.

## License

[MIT](LICENSE)

# Architecture

[← Back to the README](../README.md)

```mermaid
flowchart LR
  Clients["Postgres Clients\n(psql · SQLx · Drizzle · Apps)"] --> Proxy["kvist-proxy\nSingle-Port PG v3 Proxy\n@branch · options · SNI · TLS"]
  Proxy --> Wire["kvist-wire\nPG v3 · Binary/Text · TLS · SCRAM\nLISTEN/NOTIFY · COPY"]
  Browser["Dashboard & REST\n(React · SSE · /api/v1)"] --> Server["server (northstack)\nAuth · Jobs · Audit · /metrics"]
  Server --> Manager["kvist-db\nMulti-project Manager · S3/R2 Tiering\nCoW Read Replicas · Commit Hooks"]
  Wire --> Sql["kvist-sql\nPratt Parser · Compiled PK Fast Path\nParallel + NEON Vectorized Executor\nREAD COMMITTED + 8/8 SSI · FTS/HNSW"]
  Manager --> Sql
  Sql --> Store["kvist-store\n4 KB Slotted CoW B+Tree · 64-Shard Cache\nELR WAL Group Commit · Dual Superblock\n64-bit Commit/Branch DAG · O(Δ) Diff/Merge"]
```

## Crate map

| Path | Responsibility |
|---|---|
| `crates/kvist-store` | 4 KB slotted CoW B+Tree, overflow pages, O(N) bulk loader, 64-shard `PageCache`, Early-Lock-Release WAL group commit, dual-superblock checkpoints, 64-bit Commit/Branch DAG, epoch GC, O(Δ) diff & 3-way merge, `StorageIo` trait + DST crash simulator |
| `crates/kvist-sql` | Hand-rolled Postgres lexer/Pratt parser, versioned catalog, cost-based planner, compiled OLTP fast path, parallel + ARM NEON vectorized executor, `READ COMMITTED` EvalPlanQual + 8/8 Serializable SSI, JSONB GIN, BM25 FTS, HNSW vector & RRF |
| `crates/kvist-wire` | Hand-rolled PostgreSQL Wire Protocol v3 server (Simple + Extended Query, Binary & Text codecs, `COPY FROM STDIN`, SCRAM-SHA-256, `rustls` TLS, async `LISTEN`/`NOTIFY`, virtual `pg_catalog`/`information_schema`) |
| `crates/kvist-db` | Standalone `kvistdb` server, branch commands (local, or remote through the REST API) and MCP server, embeddable Rust library API (`kvist_db::open`), `KvistDbManager`, PG-wire client helpers, pure-Rust HTTPS AWS SigV4 S3/R2 4 KB page tiering, and TCP CoW read-replica streaming (library API) |
| `crates/kvist-core` | Shared control-plane traits, lifecycle states, and timing types |
| `crates/kvist-proxy` | Single-port PostgreSQL wire proxy with `@branch` / `options=endpoint=` / SNI routing, TLS termination, connection limits, and instant wake. Connects to branches within the process, so only the proxy itself listens on a port |
| `server` | Thin [northstack](https://github.com/elitan/northstack) control plane: RPC procedures, REST API, Argon2id auth, audit logs, Prometheus `/metrics`, S3 backup replication, webhook alerts, and SSE realtime hub |
| `web` | Embedded React + TypeScript + shadcn/ui dashboard (Branches, Git for Data Studio, Live SQL Editor, Tables, Backups & PITR, Benchmark Lab, Settings) |
| `cli` | `northstack` workspace tooling (`just check`, `just verify`, `just dev`) |

## Development

```sh
just dev        # API on :3000, proxy on :54320, Vite on :5173
just kvistdb    # Run standalone kvistdb server on :5432
just check      # Fast loop: migrate, generate DB/TS types, compile, typecheck
just verify     # Full gate: check, fmt, clippy, workspace tests, offline sqlx, frontend build
just test-rust  # Run all Rust unit, integration, Hermitage, DST & PG differential tests
```

The control plane and dashboard are built with [northstack](https://github.com/elitan/northstack). See [northstack.md](northstack.md) for conventions.

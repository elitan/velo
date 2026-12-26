# Architecture

[← Back to the README](../README.md)

```mermaid
flowchart LR
  Clients["Postgres Clients\n(psql · Prisma · Drizzle · sqlx · Apps)"] --> Proxy["kvist-proxy\nSingle-Port PG v3 Proxy\n@branch · options · SNI · TLS"]
  Proxy --> Wire["kvist-wire\nPG v3 · Binary/Text · TLS · SCRAM\nLISTEN/NOTIFY · COPY · Query stats"]
  Browser["Dashboard & REST\n(React · SSE · /api/v1)"] --> Server["server (northstack)\nAuth · Jobs · Audit · /metrics"]
  Server --> Manager["kvist-db\nMulti-project Manager · Backup archives\nCommit Hooks"]
  Wire --> Sql["kvist-sql\nPratt Parser · Compiled PK Fast Path\nParallel + NEON Vectorized Executor\nREAD COMMITTED + 8/8 SSI · FTS/HNSW"]
  Manager --> Sql
  Sql --> Store["kvist-store\n4 KB Slotted CoW B+Tree · 64-Shard Cache\nELR WAL Group Commit · Dual Superblock\n64-bit Commit/Branch DAG · O(Δ) Diff"]
```

This is the full server. The standalone `kvistdb` has no proxy and no dashboard: clients connect straight to `kvist-wire`, and the `kvistdb branch` commands use a Unix socket in the data folder.

## How data is stored

- **Pages.** All data is in one file of 4 KB pages, `kvist.data`. A page that is in use is never overwritten: a change writes new pages up to the root of the tree. A branch is a pointer to a root, which is why creating one is instant.
- **Commits.** A commit is done when its record in the write-ahead log, `kvist.wal`, is on disk. Commits that arrive together share one `fsync`. After a checkpoint, the log file is reused instead of emptied, so commits don't wait for it to grow. At most 16 MiB of it is kept.
- **Checkpoints.** Changed pages are written in the background. A checkpoint then writes one of two superblocks, which point to the newest state, and after that the other one. If one is damaged, the other still opens the same state.
- **Recovery.** After a crash, the log is read in small chunks and replayed on top of the last checkpoint. It stops at the first record that is torn or doesn't follow the one before. A log that doesn't belong to the data file is an error, not an empty database.
- **Cleaning up.** `VACUUM` drops history that is too old, reuses its pages, and cuts free pages off the end of the file.
- **Disk errors.** Pages stay in memory until an `fsync` of them has worked. Every page that is read back is checked.

The proxy hands connections to branches inside the process. Only the proxy listens for Postgres clients, however many branches there are.

## Rust library only

These parts of `kvist-db` have no setting in `kvistdb` or the full server. You can use them from Rust:

- **Tiered storage:** push pages to S3 or R2, and open a database that loads them when they are needed. Pages are checked against their checksum, and short outages are retried. The full server writes its [backups](self-hosting.md#backups-and-restore) as one file instead.
- **Read replicas:** copy pages over TCP. Both sides confirm the data with a shared secret. Upgrade the primary before its replicas.
- **Change data capture:** read which rows changed, once a commit is on disk. Commits without row changes, such as DDL, send no event.

## Crate map

| Path | Responsibility |
|---|---|
| `crates/kvist-store` | 4 KB slotted CoW B+Tree, overflow pages, O(N) bulk loader, 64-shard `PageCache`, Early-Lock-Release WAL group commit, dual-superblock checkpoints, background writeback, 64-bit Commit/Branch DAG, epoch GC, O(Δ) diff, `StorageIo` trait + DST crash simulator |
| `crates/kvist-sql` | Hand-rolled Postgres lexer/Pratt parser, versioned catalog, virtual `pg_catalog`/`information_schema`, cost-based planner, compiled OLTP fast path, parallel + ARM NEON vectorized executor, `READ COMMITTED` EvalPlanQual + 8/8 Serializable SSI, sequences, `COPY` formats, JSONB GIN, `tsvector`/`tsquery`, BM25 FTS, HNSW vector & RRF |
| `crates/kvist-wire` | Hand-rolled PostgreSQL Wire Protocol v3 server (Simple + Extended Query, Binary & Text codecs, `COPY`, structured error fields, SCRAM-SHA-256, `rustls` TLS, async `LISTEN`/`NOTIFY`, live sessions and query statistics) |
| `crates/kvist-db` | Standalone `kvistdb` server, branch commands and `pg_dump` import (local, or remote through the REST API) and MCP server, embeddable Rust library API (`kvist_db::open`), `KvistDbManager`, PG-wire client helpers, pure-Rust HTTPS AWS SigV4 S3/R2 4 KB page tiering, and TCP CoW read replicas and change data capture (library API) |
| `crates/kvist-core` | Shared control-plane traits, lifecycle states, and timing types |
| `crates/kvist-proxy` | Single-port PostgreSQL wire proxy with `@branch` / `options=endpoint=` / SNI routing, TLS termination, connection limits, and instant wake. Connects to branches within the process, so only the proxy itself listens on a port |
| `server` | Thin [northstack](https://github.com/elitan/northstack) control plane: RPC procedures, REST API, Argon2id auth, audit logs, Prometheus `/metrics`, S3 backup replication, webhook alerts, and SSE realtime hub |
| `web` | Embedded React + TypeScript + shadcn/ui dashboard (Branches, SQL editor, Tables, Git for Data, Schema diff, Snapshots, Monitoring, Activity, Backups & PITR, Benchmark Lab, API & Settings) |
| `packages` | [TypeScript and React SDK](../packages/README.md) for live queries, and the [ORM tests](../packages/orm-compat/README.md) |
| `cli` | `northstack` workspace tooling (`just check`, `just verify`, `just dev`) |

## Development

```sh
just dev        # API on :3000, proxy on :54320, Vite on :5173
just kvistdb    # Run standalone kvistdb server on :5432
just check      # Fast loop: migrate, generate DB/TS types, compile, typecheck
just verify     # Full gate: check, fmt, clippy, workspace tests, offline sqlx, frontend build, SDK & ORM tests
just ci         # The same, but fails if a generated file is out of date
just test-rust  # Run all Rust unit, integration, Hermitage, DST & PG differential tests
```

The control plane and dashboard are built with [northstack](https://github.com/elitan/northstack). See [northstack.md](northstack.md) for conventions.

On GitHub, `.github/workflows/test.yml` runs the parts of `just ci` as parallel jobs: `checks`, `rust-tests` in two parts, and `sdk`. The job `verify` passes when all of them pass.

`crates/kvist-db/tests/doc_quickstart.rs` and `server/tests/doc_rest.rs` run the `kvistdb branch` commands, SQL and REST requests in these docs, and compare the listed options, variables and endpoints with the code. If you change one of them, the test tells you which page to update.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-dark.svg">
    <img src="docs/assets/logo-light.svg" alt="Velo" width="230">
  </picture>
</p>

<h3 align="center">A full copy of your Postgres database, in milliseconds.</h3>

<p align="center">
  Self-hosted Postgres branching in a single Rust binary.<br>
  Branch, test, throw away, or rewind to the second before it broke.
</p>

<p align="center">
  <a href="https://github.com/elitan/velo/actions/workflows/test.yml"><img src="https://github.com/elitan/velo/actions/workflows/test.yml/badge.svg?branch=main" alt="CI status"></a>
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

You need [Rust](https://rustup.rs), [Bun](https://bun.sh), [just](https://just.systems), `sqlx-cli` and a local PostgreSQL install. Velo finds the Postgres binaries on your `PATH`, in Homebrew, or in `/usr/lib/postgresql`.

```sh
git clone https://github.com/elitan/velo.git && cd velo
just setup
just build
HOST=127.0.0.1 ./target/release/app
```

Open [localhost:3000](http://localhost:3000). The first start creates a project with a `main` branch and a little sample data. Connect to it with any client:

```sh
psql "postgresql://postgres%40main@127.0.0.1:54320/postgres?sslmode=disable"
```

The binary is about 18 MB. The dashboard, the API and the Postgres proxy are all inside it.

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
  <img src="docs/assets/architecture-light.svg" alt="Clients reach one Velo process, which routes to one Postgres process per branch on shared copy-on-write storage" width="100%">
</picture>

- **Fast creates.** Velo keeps a standby streaming from each active parent. A new branch waits until the standby has the parent's latest write, then promotes it. The next standby starts in the background.
- **Fast wakes.** A frozen branch is paused with `SIGSTOP` and stays in memory. If many clients hit a sleeping branch at once, it is woken only once.
- **Fast recovery.** Velo clones the nearest snapshot or unpacks a backup, then replays the write-ahead log up to the second you picked. Restoring in place takes a safety snapshot first.

Velo uses APFS on macOS and OpenZFS on Linux. On Linux, put `VELO_DATA_DIR` on a ZFS dataset and run Velo as a non-root user that is allowed to create and mount datasets. On other file systems Velo still works, but it makes full copies, which are slower and use more disk.

## REST API

Give every pull request its own database:

```sh
curl -X POST http://localhost:3000/api/v1/branches \
  -H "Authorization: Bearer $VELO_API_KEY" \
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

Velo is built for localhost and private networks. Know this before you put it on a server:

- **The dashboard has no login.** Anyone who can open it can run SQL. It listens on all interfaces unless you set `HOST=127.0.0.1`. To share it, use a private network or a reverse proxy with authentication.
- **The REST API is open until you create the first API key.** Keys protect the REST API only, not the dashboard.
- **The `postgres` user needs no password through the proxy.** Other roles do. The proxy listens on `127.0.0.1` by default. Keep it on a network you trust.
- **The proxy has no TLS yet.** Use `sslmode=disable`, and a VPN or SSH tunnel between machines.
- **Branches favor speed over crash safety.** Child branches run with `fsync` off, so a power cut can damage them. Root branches use normal Postgres durability.
- **Backups stay on the same machine.** There is no S3 upload yet, so copy `VELO_DATA_DIR/backups` somewhere else.
- **Cancel requests don't reach Postgres yet.** `Ctrl+C` in `psql` won't stop a running query through the proxy.

## Configuration

Set these as environment variables. All are optional.

| Variable | Default | |
|---|---|---|
| `HOST` | `0.0.0.0` | Dashboard and API address |
| `PORT` | `3000` | Dashboard and API port |
| `DATABASE_URL` | `sqlite:data/app.db` | Velo's own state |
| `VELO_DATA_DIR` | `data/velo` | Branches, snapshots, backups and WAL |
| `VELO_PROXY_HOST` | `127.0.0.1` | Postgres proxy address |
| `VELO_PROXY_PORT` | `54320` | Postgres proxy port |
| `VELO_FREEZE_TIMEOUT_SECS` | `60` | Idle time before a branch is frozen, `0` for never |
| `VELO_IDLE_TIMEOUT_SECS` | `300` | Idle time before a branch is stopped, `0` for never |
| `VELO_WARM_POOL_SIZE` | `1` | Standbys per active parent, 1 to 8 |
| `VELO_STORAGE` | `auto` | `apfs`, `zfs` or `copy` |
| `VELO_ZFS_DATASET` | detected | ZFS dataset to use |
| `VELO_PG_BIN` | detected | Folder with the Postgres binaries |

## Development

```sh
just dev      # API on :3000, proxy on :54320, Vite on :5173
just check    # after each change: migrate, generate types, compile, typecheck
just verify   # before you finish: check, format, lint, test, build the frontend
```

| Path | What is in it |
|---|---|
| `crates/velo-core` | Shared types and traits |
| `crates/velo-engine` | Storage, Postgres processes, snapshots and recovery |
| `crates/velo-proxy` | Postgres proxy, wake on connect, idle handling |
| `server` | API, background jobs and SQLite state |
| `web` | React dashboard |

The server and dashboard are built with [northstack](https://github.com/elitan/northstack). Its conventions are in [`docs/northstack.md`](docs/northstack.md).

## License

[MIT](LICENSE)

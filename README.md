<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-dark.svg">
    <img src="docs/assets/logo-light.svg" alt="Kvist" width="220">
  </picture>
</p>

<h1 align="center">Branch your database like you branch your code.</h1>

<p align="center">
  Kvist is a Postgres-compatible database with branch, diff, merge and undo built in.<br>
  Get an instant branch of all your data. Break it. Then merge it or throw it away.
</p>

<p align="center">
  <a href="https://github.com/elitan/kvist/actions/workflows/test.yml"><img src="https://github.com/elitan/kvist/actions/workflows/test.yml/badge.svg?branch=main" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="MIT license"></a>
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#what-you-can-do-with-it">Examples</a> ·
  <a href="#why-trust-a-new-database">Why trust it?</a> ·
  <a href="#when-not-to-use-kvist">When not to use it</a> ·
  <a href="#docs">Docs</a>
</p>

<p align="center">
  <img src="docs/assets/demo.svg" alt="A psql session that creates a branch in 0.2 ms, changes two rows, diffs the branch against main and merges it" width="860">
</p>

| | Without branches | With Kvist |
|---|---|---|
| **Test a migration on real data** | Dump, restore, wait | `CREATE BRANCH` |
| **Undo a bad `UPDATE`** | Find a backup and restore it | `AS OF '-5m'` |
| **Give every pull request a database** | Share one staging database | One API call |
| **Let an AI agent change data** | Hope for the best | Review the diff, then merge |

## Install

Paste this into Claude Code, Codex, Cursor or any other coding agent:

```text
Install Kvist on this machine. It is a Postgres-compatible database with
Git-style branches: https://github.com/elitan/kvist

1. Check that git, a C compiler, stable Rust and psql are installed.
   Ask me before you install anything that is missing.
2. Clone the repo to ~/kvist and run: cargo build --release --bin kvistdb
3. Start ./target/release/kvistdb in the background with
   --listen 127.0.0.1:5433 --data-dir ~/.kvist/data
   If the port is taken, use the next free one. Never listen on a public
   address, because this server has no password.
4. Test it with psql as user postgres, database postgres. On a new branch
   called kvist_test, create a small table and add a row. Show me
   DIFF BRANCH main WITH kvist_test, then switch back to main and drop
   the branch.
5. Give me the connection string and the commands to stop and restart it.
6. Ask if I also want the web dashboard. If I do, follow
   docs/self-hosting.md in the repo.

Do not change any of my existing projects or databases.
```

<details>
<summary>Install it by hand</summary>

You need [Rust](https://rustup.rs) and a C compiler.

```sh
git clone https://github.com/elitan/kvist.git && cd kvist
cargo build --release --bin kvistdb
./target/release/kvistdb --listen 127.0.0.1:5433 --data-dir ./kvistdb-data
```

Then connect from another terminal:

```sh
psql "postgresql://postgres@127.0.0.1:5433/postgres"
```

</details>

## What you can do with it

### Try a migration on real data

```sql
CREATE BRANCH add_seats FROM main;
USE BRANCH add_seats;
ALTER TABLE workspaces ADD COLUMN seats INT DEFAULT 5;

DIFF BRANCH main WITH add_seats;     -- see every schema and row change
MERGE BRANCH add_seats INTO main;    -- or DROP BRANCH, and it never happened
```

### Let an AI agent work without fear

```sql
BEGIN SPECULATIVE;
DELETE FROM deployments;             -- oops, no WHERE
SELECT count(*) FROM deployments;    -- 0
ROLLBACK;                            -- everything is back
```

When the result looks right, use `COMMIT MERGE` instead.

### Undo a mistake

```sql
SELECT * FROM plans AS OF '-5m';     -- look at the data five minutes ago

CREATE BRANCH before_oops FROM main AS OF '-5m';
RESET BRANCH main TO before_oops;    -- put all of main back to that point
```

### Give every pull request its own database

```sh
curl -X POST http://localhost:3000/api/v1/branches \
  -H "Authorization: Bearer $KVIST_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"name": "pr-42", "ttlHours": 24}'
```

You get back a connection string. The branch deletes itself after 24 hours. This uses the [full Kvist server](docs/self-hosting.md), which also includes a dashboard:

<p align="center">
  <a href="docs/assets/kvist-git-studio.png"><img src="docs/assets/kvist-git-studio.png" alt="The Kvist dashboard showing changed rows and columns between a branch and main, with a merge button" width="100%"></a>
</p>

Works with `psql`, Drizzle, `node-postgres`, `postgres.js` and `tokio-postgres`.

Kvist also has [full-text search, vector search and live updates](docs/sql.md). The search indexes branch along with your data.

## How is a copy that fast?

A new branch doesn't copy anything. It points to the same data as its parent, and only the parts you change are written again. Diffs are fast for the same reason: Kvist skips everything the two branches still share. [Read about the architecture](docs/architecture.md).

## Why trust a new database?

You should be skeptical. We wrote the storage engine and SQL layer from scratch in Rust, so we try hard to break them:

- **1,000,000 operations with 49,815 simulated crashes:** no corruption.
- **Hermitage isolation tests:** 8 of 8 pass at `SERIALIZABLE`.
- **sqllogictest subset:** 12,719 of 12,725 checks pass.
- **Five TPC-H queries:** same results as PostgreSQL 18.

Run the crash test yourself. It takes about a minute:

```sh
cargo test --release -p kvist-store dst_one_million_ops -- --ignored --nocapture
```

[See all results and how to reproduce them](docs/benchmarks.md).

## When not to use Kvist

- **You need a proven production database.** Kvist is young. Keep backups, and don't make it the only home for data you can't lose.
- **You need the most transactions per second.** In our `pgbench` runs, PostgreSQL was about 1.5× faster at reads and 2.5× faster at writes.
- **You rely on Postgres extensions, triggers or PL/pgSQL.** Kvist speaks the Postgres protocol but is not Postgres, and doesn't support them. See [what works and what doesn't](docs/compatibility.md).

### Alternatives

| | Choose it when |
|---|---|
| **[PostgreSQL](https://www.postgresql.org)** | You want the proven default and don't need branches |
| **[Neon](https://neon.com)** | You want real Postgres with branches, hosted for you, and don't need to merge data back |
| **[Doltgres](https://github.com/dolthub/doltgresql)** | You want a more established Postgres-compatible database with Git-style version control |
| **Kvist** | You want to self-host fast branches with diff, merge, undo and a dashboard |

## Docs

- [Branching SQL](docs/sql.md): every branch, diff, merge and time travel command
- [Self-hosting](docs/self-hosting.md): dashboard, REST API, security and configuration
- [Compatibility](docs/compatibility.md): supported Postgres features and known gaps
- [Benchmarks](docs/benchmarks.md): speed and correctness results
- [Architecture](docs/architecture.md): how it works and how to contribute

*Kvist* is Swedish for *twig*.

## License

[MIT](LICENSE)

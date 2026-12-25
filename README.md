<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-dark.svg">
    <img src="docs/assets/logo-light.svg" alt="Kvist" width="220">
  </picture>
</p>

<h1 align="center">Give every AI agent its own database.</h1>

<p align="center">
  Kvist is a Postgres-compatible database that branches instantly.<br>
  Each agent gets its own copy of your data. If it breaks something, throw the branch away.
</p>

<p align="center">
  <a href="https://github.com/elitan/kvist/actions/workflows/test.yml"><img src="https://github.com/elitan/kvist/actions/workflows/test.yml/badge.svg?branch=main" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="MIT license"></a>
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#use-it-with-your-agents">Use it with agents</a> ·
  <a href="#why-trust-a-new-database">Why trust it?</a> ·
  <a href="#when-not-to-use-kvist">When not to use it</a> ·
  <a href="#docs">Docs</a>
</p>

<p align="center">
  <img src="docs/assets/demo.svg" alt="An agent gets its own branch and deletes every user on it. The main branch still has all three users." width="860">
</p>

Agents do better work with real data, but one bad command can ruin it. If they all share one test database, they also break each other's work.

With Kvist, every agent gets its own branch:

- **Instant.** Creating 1,000 branches of a 100,000-row database took 66 ms on an M5 Mac.
- **Tiny.** Those 1,000 branches added about 1 MB of disk. A branch only stores what the agent changes.
- **Separate.** Each branch has its own connection string. Data and schema changes stay on that branch.
- **Disposable.** Drop the branch when the task is done. There is nothing to restore.

## Install

Paste this into Claude Code, Codex, Cursor or any other coding agent:

```text
Install Kvist on this machine. It is a Postgres-compatible database that
gives every AI agent its own branch: https://github.com/elitan/kvist

1. Check that git, a C compiler, stable Rust and psql are installed.
   Ask me before you install anything that is missing.
2. Clone the repo to ~/kvist and run: cargo build --release --bin kvistdb
3. Start ./target/release/kvistdb in the background with
   --listen 127.0.0.1:5433 --data-dir ~/.kvist/data
   If the port is taken, use the next free one. Never listen on a public
   address, because this server has no password.
4. Test it with psql as user postgres, database postgres. Run
   CREATE BRANCH kvist_test FROM main, then USE BRANCH kvist_test. Create
   a small table there and show me that it does not exist on main. Then
   switch back to main and drop the branch.
5. Give me the connection string and the commands to stop and restart it.
6. Ask if I want you to add the Kvist instructions for agents, found in
   README.md in the repo, to a project of mine.

Do not change any of my existing projects or databases without asking.
```

<details>
<summary>Install it by hand</summary>

You need [Rust](https://rustup.rs) and a C compiler.

```sh
git clone https://github.com/elitan/kvist.git && cd kvist
cargo build --release --bin kvistdb
./target/release/kvistdb --listen 127.0.0.1:5433 --data-dir ~/.kvist/data
```

Then connect from another terminal:

```sh
psql "postgresql://postgres@127.0.0.1:5433/postgres"
```

</details>

## Use it with your agents

### 1. Tell your agents to branch

Load your development data into `main`, then add this to your project's `AGENTS.md` or `CLAUDE.md`:

```md
## Database

Never change anything on the `main` database branch. For each task:

1. Create a branch with a short, unique name, such as my_task:
   psql "postgresql://postgres@127.0.0.1:5433/postgres" -c "CREATE BRANCH my_task FROM main"
2. Use only this connection string during the task:
   postgresql://postgres%40my_task@127.0.0.1:5433/postgres
3. When the task is done, drop the branch:
   psql "postgresql://postgres@127.0.0.1:5433/postgres" -c "DROP BRANCH my_task"
```

The branch name is part of the username, so your app only needs a different connection string.

### 2. Run as many as you like

```sql
CREATE BRANCH agent_1 FROM main;
CREATE BRANCH agent_2 FROM main;
CREATE BRANCH agent_3 FROM main;
```

All three can run migrations, add data and drop tables at the same time without affecting each other.

### 3. Start over when one goes wrong

```sql
RESET BRANCH agent_2 TO main;    -- a fresh copy of main
DROP BRANCH agent_3;             -- or throw it away
```

### Create branches from your own platform

The [full Kvist server](docs/self-hosting.md) adds a REST API and a web dashboard. Give a branch a time limit and it deletes itself:

```sh
curl -X POST http://localhost:3000/api/v1/branches \
  -H "Authorization: Bearer $KVIST_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"name": "agent-42", "ttlHours": 24}'
```

The response includes the connection string to give your agent.

### Works with your tools

Use `psql`, Drizzle, `node-postgres`, `postgres.js` or `tokio-postgres`. [Vector and full-text search](docs/sql.md#full-text-and-vector-search) are built in, and the indexes branch with your data.

## How is it that fast?

A new branch doesn't copy anything. It points to the same data as its parent, and only the parts an agent changes are written again. [Read about the architecture](docs/architecture.md).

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

- **You need to contain an agent you don't trust.** Branches protect against mistakes, not attacks. An agent that can connect to the server can also switch to `main`.
- **You need a proven production database.** Kvist is young. Keep the original of any data you can't lose somewhere else.
- **You need the most transactions per second.** In our `pgbench` runs, PostgreSQL was about 1.5× faster at reads and 2.5× faster at writes.
- **You rely on Postgres extensions, triggers or PL/pgSQL.** Kvist speaks the Postgres protocol but is not Postgres, and doesn't support them. See [what works and what doesn't](docs/compatibility.md).

### Alternatives

| | Choose it when |
|---|---|
| **[PostgreSQL](https://www.postgresql.org)** | You want the proven default and don't need branches |
| **[Neon](https://neon.com)** | You want real Postgres with branches, hosted for you |
| **[Doltgres](https://github.com/dolthub/doltgresql)** | You want full version control for your data |
| **Kvist** | You want instant, disposable databases for agents on your own machine or server |

## Docs

- [Branching SQL](docs/sql.md): every branch command, time travel and search
- [Self-hosting](docs/self-hosting.md): dashboard, REST API, security and configuration
- [Compatibility](docs/compatibility.md): supported Postgres features and known gaps
- [Benchmarks](docs/benchmarks.md): speed and correctness results
- [Architecture](docs/architecture.md): how it works and how to contribute

*Kvist* is Swedish for *twig*.

## License

[MIT](LICENSE)

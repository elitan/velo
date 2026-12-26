# Benchmarks and correctness

[← Back to the README](../README.md)

Measured on an Apple M5 (10 cores, macOS) with PostgreSQL 18.6 on the same machine. These are single, short runs on small datasets. Expect different numbers on your hardware.

## Speed compared with PostgreSQL

| Test | Kvist | PostgreSQL |
|---|---:|---:|
| Create a branch / `CREATE DATABASE ... TEMPLATE` (empty template) | **0.034 ms** | 37.7 ms |
| `pgbench -S`, 8 clients, prepared | 103,535 TPS | **155,733 TPS** |
| `pgbench` read-write, 8 clients, prepared | 4,511 TPS | **11,236 TPS** |
| Load 10,000 rows | 20.4 ms | **11.4 ms** |
| TPC-H Q1 (25,000 line items) | **1.17 ms** | 2.34 ms |
| TPC-H Q3 | 4.90 ms | **1.60 ms** |
| TPC-H Q6 | **0.39 ms** | 1.00 ms |
| TPC-H Q10 | 5.06 ms | **3.65 ms** |
| TPC-H Q12 | **4.61 ms** | 6.31 ms |

Both engines returned identical results for all five TPC-H queries.

With 10,000 rows and 25 changed, a diff took 33 µs and a merge 0.12 ms. These and the branch time are measured inside the process.

Running `kvistdb branch create` takes about 2.5 ms, including starting the command. Creating 1,000 branches of a 100,000-row database, one request at a time, took 59 ms. Disk use grew by about 1 MB and server memory by about 0.4 MB.

Disk sync speed matters here. Creating a branch waits for `fsync`, which on macOS does not force the drive to flush its cache. Linux servers can be slower: one CI run on a shared Linux machine took 66 ms.

## Correctness

These full runs are from an earlier version, before the latest bug fixes.

| Test | Result |
|---|---|
| Crash simulation, 1,000,000 operations | 49,815 simulated crashes, 0 corruptions |
| [Hermitage](https://github.com/ept/hermitage) isolation tests | 8 of 8 at `SERIALIZABLE` |
| [sqllogictest](https://www.sqlite.org/sqllogictest/) subset, 9 files | 12,719 of 12,725 |
| Side-by-side comparison with PostgreSQL | All queries in our test suite match |

Smaller versions of the crash simulation and the comparison run in CI, together with fuzzing of the B-tree, damaged files, failed disk writes and concurrent transactions.

## Run them yourself

```sh
# Speed, compared with your local PostgreSQL (needs initdb, pg_ctl and pgbench)
cargo run --release -p kvist-db --example bench_vs_postgres
cargo run --release -p kvist-db --example official_pgbench_and_tpch

# Crash simulation of 1,000,000 operations. It now also checks every page,
# which makes it slow: allow more than 20 minutes and 5 GB of memory
cargo test --release -p kvist-store dst_one_million_ops -- --ignored --nocapture

# Isolation tests and the PostgreSQL comparison, which is skipped without
# initdb and pg_ctl on your PATH
cargo test -p kvist-db

# sqllogictest (put the test files in .refs/sqllogictest/test first)
cargo run --release -p kvist-db --example official_sqllogictest
```

# Self-hosting

[← Back to the README](../README.md)

Kvist ships as two binaries:

| Binary | What it is | Authentication |
|---|---|---|
| `kvistdb` | The database server on its own | A separate password for each [branch](branching.md). Turn on [TLS](#the-kvistdb-server) before you accept connections from other machines |
| `kvist` (built as `app` from source) | Database, web dashboard, REST API and branch proxy | Dashboard login, API keys, and a separate SCRAM-SHA-256 password for every [branch](branching.md) |

## Install

### Prebuilt binaries

Download and verify release binaries (`linux-x86_64`, `linux-aarch64`, `macos-aarch64`) against `SHA256SUMS.txt`:

```sh
# Standalone database server (`kvistdb`)
curl -fsSL https://raw.githubusercontent.com/elitan/kvist/main/scripts/install.sh | sh

# Both `kvistdb` and the full `kvist` server (dashboard + REST API + proxy)
curl -fsSL https://raw.githubusercontent.com/elitan/kvist/main/scripts/install.sh | sh -s -- --with-server
```

Set `KVIST_VERSION=v0.3.0` to pin a release or `KVIST_INSTALL_DIR=/usr/local/bin` to change the target directory (default: `~/.local/bin`).

### Docker

Multi-arch images (`linux/amd64`, `linux/arm64`) are published to GHCR on every release, running as non-root user `kvist` with `/data` as the persistent volume:

```sh
# Full Kvist server (dashboard on :3000, PostgreSQL wire proxy on :54320)
docker run -d --name kvist \
  -p 3000:3000 \
  -p 54320:54320 \
  -v kvist-data:/data \
  ghcr.io/elitan/kvist:latest

# Standalone KvistDB server (PostgreSQL wire protocol on :5432)
docker run -d --name kvistdb \
  -p 127.0.0.1:5432:5432 \
  -v kvistdb-data:/data \
  ghcr.io/elitan/kvistdb:latest
```

To build locally from the multi-stage [`Dockerfile`](../Dockerfile):

```sh
docker build -t kvist .                  # full server (`kvist` target, default)
docker build --target kvistdb -t kvistdb . # standalone database (`kvistdb` target)
```

### Homebrew

Every tagged release attaches a ready-to-use `kvist.rb` formula (generated from [`packaging/homebrew/kvist.rb`](../packaging/homebrew/kvist.rb) via `scripts/render-homebrew-formula.sh` with exact SHA-256 checksums for macOS ARM64 and Linux x86\_64/ARM64). Once published to a Homebrew tap (e.g. `Formula/kvist.rb` in `elitan/homebrew-tap`):

```sh
brew install elitan/tap/kvist
```

Without a tap, use the [prebuilt binary installer](#prebuilt-binaries) (`--with-server`) above.

### Build from source

Build the standalone database with `cargo install --locked --path crates/kvist-db`, or build the full version with `just setup && just build` and run `./target/release/app`. Building the full server needs Rust, Bun and [just](https://github.com/casey/just).

## The `kvistdb` server

To accept encrypted connections from other machines:

```sh
kvistdb --listen 0.0.0.0:5432 --tls-cert cert.pem --tls-key key.pem
```

Clients choose whether to use TLS, so connect with `sslmode=require` or stricter.

Time travel and `--at` reach back 7 days. Older history is dropped every hour, or when you run `VACUUM`. Branches and snapshots are always kept. Change the limit with `--retention-hours <N>`, or keep everything with `--retention-hours forever`. Freed space in the data file is reused, and unused space at the end of the file goes back to the disk. After deleting a lot of data it can take a few writes and another `VACUUM` before the file gets small, as pages still in use are not moved. The full `app` server also prunes commit history older than each project's PITR retention window (keeping at least 1 hour, vacuumed at most every 6 hours) during backup maintenance.

## Connect

All branches share one proxy port (`54320` by default). Put the branch name in the username and use that branch's password (from the dashboard Connect card or `/api/v1/branches/{slug}/connection`):

```sh
psql "postgresql://postgres%40feat-checkout:<password>@127.0.0.1:54320/postgres?sslmode=disable"
```

Or use Neon-compatible options if your driver dislikes `@` in the username:

```sh
psql "postgresql://postgres:<password>@127.0.0.1:54320/postgres?sslmode=disable&options=endpoint%3Dfeat-checkout"
```

For non-default projects, prefix with the project slug (`my-project%2Ffeat-checkout`). When proxy TLS is enabled (`KVIST_PROXY_TLS_CERT` + `KVIST_PROXY_TLS_KEY`), use `sslmode=require` (SNI subdomain routing is also supported via `KVIST_PROXY_SNI_DOMAIN`).

## REST API

Create a branch that deletes itself after 24 hours:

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
| `GET` | `/api/v1/openapi.json` | OpenAPI 3.1 document with all parameters and responses |
| `GET` `POST` | `/api/v1/projects` | List or create projects |
| `GET` `DELETE` | `/api/v1/projects/{slug}` | Inspect or delete a project |
| `GET` `POST` | `/api/v1/branches` | List or create branches. Create from a branch, a `snapshotId`, or the past with `atTimestamp` or `atCommit` |
| `GET` `PATCH` `DELETE` | `/api/v1/branches/{slug}` | Inspect a branch, change its expiry and protection, or delete it |
| `GET` | `/api/v1/branches/{slug}/connection` | Fetch copyable per-branch connection strings and password |
| `POST` | `/api/v1/branches/{slug}/rotate-password` | Rotate a branch's database password and disconnect open sessions |
| `POST` | `/api/v1/branches/{slug}/reset` | Atomically reset branch to its parent |
| `GET` `POST` | `/api/v1/branches/{slug}/snapshots` | List or capture instant CoW snapshots |
| `GET` | `/api/v1/branches/{slug}/schema-diff` | O(Δ) schema diff against the parent, or `?base=` |
| `GET` | `/api/v1/branches/{slug}/data-diff` | Changed rows and merge conflicts against the parent, or `?base=` |
| `POST` | `/api/v1/branches/{slug}/merge` | Merge into the parent, or a `target` |
| `POST` | `/api/v1/branches/{slug}/query` | Run SQL |
| `GET` | `/api/v1/branches/{slug}/metrics` | Live KvistDB CoW store metrics |
| `GET` | `/api/v1/branches/{slug}/roles` | List roles |
| `GET` | `/api/v1/branches/{slug}/databases` | List databases |

Every branch path also exists as `/api/v1/projects/{slug}/branches/{branch}`. The short form uses the first project unless you add `?project=`. Errors are `{"error": "..."}` with a matching status code.

You can also [use the `kvistdb` command](branching.md#manage-a-full-server) instead of calling the API yourself.

### API keys

Create keys in **API & Settings**. Each key has a role:

| Role | Allows |
|---|---|
| `read` | See branches, without passwords, and run SQL that only reads |
| `write` | Also create, change, merge, reset and delete branches, and get their connection strings |
| `admin` | Also change branch protection, and create and delete projects |

You can limit a key further:

- **Project:** the key only works for that project, and stops working when the project is deleted.
- **Branch prefix:** the key only works for branches whose slug starts with the prefix, such as `agent-`. It can still copy the root branch and compare with it, but not write to it.
- **Expiry:** the key stops working at that time.

Only an `admin` key without a project or prefix can create projects or call the dashboard's own RPC endpoints. Keys made before roles existed are `admin` keys.

## Production & Security

- **Authenticated Dashboard & Fail-Closed REST API:** Dashboard RPCs and SSE require login by default (`KVIST_AUTH_DISABLED=1` opts out for local dev). First start presents an Argon2id admin setup screen (or headless bootstrap via `KVIST_ADMIN_EMAIL` + `KVIST_ADMIN_PASSWORD`). `/api/v1/*` fails closed until you create an API key in **API & Settings** (or opt into `KVIST_ALLOW_OPEN_API=1`).
- **Per-Branch Database Passwords & Proxy TLS:** Every branch (including `main`) gets its own distinct SCRAM-SHA-256 password derived from a `0600` project secret, permanent branch ID, and rotation version. One branch's credentials cannot open another branch or a recreated branch, and rotating a password disconnects open sessions immediately. The embedded proxy also supports `rustls` TLS through `KVIST_PROXY_TLS_CERT`, `KVIST_PROXY_TLS_KEY` and `KVIST_PROXY_REQUIRE_TLS`, with zero-downtime live certificate reload on `SIGHUP` and periodic file checks (`KVIST_PROXY_TLS_RELOAD_SECS`, keeping the previous valid certificate if a reload fails mid-write).
  - *Upgrading from earlier versions:* Existing branches automatically receive a `v1` password on upgrade, so passwordless connection strings will be rejected until updated from the dashboard Connect card or `/api/v1/branches/{slug}/connection` (set `KVIST_DB_AUTH_DISABLED=1` only as a temporary local-dev opt-out).
- **Crash-Safe Durability & Protected-Branch Guardrails:** KvistDB commits through a checksummed WAL with Early-Lock-Release group commit and dual-superblock atomic checkpoints (audited across 1M DST ops). Protected branches block deletes, resets, in-place restores, and unconfirmed mutating SQL in the SQL editor, recording an immutable trail in `audit_logs`.
- **SHA-256 Verified CoW Backups & S3/R2 Page Tiering:** Immutable 4 KB page vaults record SHA-256 checksums, reject tampered backups on restore, and support off-site S3 / Cloudflare R2 replication via AWS SigV4 (`KVIST_S3_ACCESS_KEY_ID` / `KVIST_S3_SECRET_ACCESS_KEY`).
- **Live Sessions, Query Statistics & Slow Query Log:** Every branch's **Monitoring** tab shows who is connected (and can cancel a query or end a session), the queries that take the most time, and the latest slow and failed ones. String and number values are replaced with `?` before anything is stored, and it all stays in memory: at most 256 queries and 256 log entries per branch, gone after a restart.
- **Observability & Alerting:** Prometheus `/metrics`, deep `/api/v1/health`, and HMAC-SHA256 signed operational alert webhooks (`KVIST_ALERT_WEBHOOK_URL` / `KVIST_ALERT_WEBHOOK_SECRET`).

## Configuration

All environment variables are optional (see [`.env.example`](../.env.example)):

| Variable | Default | Description |
|---|---|---|
| `HOST` / `PORT` | `0.0.0.0` / `3000` | Dashboard and REST API bind address & port |
| `DATABASE_URL` | `sqlite:data/app.db` | Control-plane SQLite database |
| `KVIST_DATA_DIR` | `data/kvist` | Storage directory for KvistDB stores and CoW backup vaults |
| `KVIST_PROXY_HOST` / `KVIST_PROXY_PORT` | `127.0.0.1` / `54320` | Single-port PostgreSQL wire proxy bind IP & port (e.g. `0.0.0.0` in Docker/K8s) |
| `KVIST_PROXY_PUBLIC_HOST` / `KVIST_PROXY_PUBLIC_PORT` | bind host/port (`localhost` if wildcard) | Public hostname/IP & port advertised in generated connection URIs |
| `KVIST_PROXY_TLS_CERT` / `KVIST_PROXY_TLS_KEY` | unset | PEM certificate & key to enable TLS (`SSLRequest`) on the proxy |
| `KVIST_PROXY_TLS_RELOAD_SECS` | `30` | Interval in seconds to check TLS cert/key files for live reload (`0` disables polling; `SIGHUP` still reloads) |
| `KVIST_PROXY_REQUIRE_TLS` | `false` | Reject non-TLS proxy connections |
| `KVIST_PROXY_SNI_DOMAIN` | unset | Optional base domain for SNI branch routing |
| `KVIST_AUTH_DISABLED` | `false` | Set `1` to disable dashboard login for local development |
| `KVIST_DB_AUTH_DISABLED` | `false` | Set `1` to disable per-branch SCRAM-SHA-256 passwords on the database port (dev only) |
| `KVIST_ADMIN_EMAIL` / `KVIST_ADMIN_PASSWORD` | unset | Optional headless first-run admin bootstrap |
| `KVIST_ALLOW_OPEN_API` | `false` | Allow unauthenticated `/api/v1/*` when zero API keys exist |
| `KVIST_S3_ACCESS_KEY_ID` / `KVIST_S3_SECRET_ACCESS_KEY` | unset | Credentials for S3 / Cloudflare R2 / MinIO off-site backups & page tiering |
| `KVIST_ALERT_WEBHOOK_URL` / `KVIST_ALERT_WEBHOOK_SECRET` | unset | Webhook endpoint & HMAC-SHA256 secret for operational alerts |
| `METRICS_TOKEN` / `KVIST_PUBLIC_METRICS` | unset / `false` | Bearer token or public access for Prometheus `/metrics` |
| `KVIST_SLOW_QUERY_MS` | `250` | Log queries that take at least this long (`0` logs all, `-1` logs only failed ones) |
| `KVIST_IDLE_TIMEOUT_SECS` | `0` | Optional idle timeout to stop branches without connections (`0` keeps them running) |

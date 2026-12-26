# Self-hosting

[← Back to the README](../README.md)

Kvist ships as two binaries:

| Binary | What it is | Authentication |
|---|---|---|
| `kvistdb` | The database server on its own | A separate password for each [branch](branching.md). Turn on [TLS](#the-kvistdb-server) before you accept connections from other machines |
| `kvist` (built as `app` from source) | Database, web dashboard, REST API and branch proxy | Dashboard login, API keys, and a separate SCRAM-SHA-256 password for every [branch](branching.md) |

## Install

> [!NOTE]
> The first Kvist release is not published yet, so the installer, the images on GHCR and the Homebrew formula do not work today. Until then, [build from source](#build-from-source) or build the Docker images yourself.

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

Every release publishes images for `linux/amd64` and `linux/arm64` to GHCR. They run as the non-root user `kvist` and keep their data in the `/data` volume:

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

Clients choose whether to use TLS, so connect with `sslmode=require` or stricter. `kvistdb` reads the certificate when it starts, so restart it after renewing. The full server [reloads its certificate](#proxy-tls) by itself.

Each branch has its own password. Get its connection string with `kvistdb branch url <name>`. With `--no-password`, everyone who can reach the port can open every branch.

The `kvistdb branch` commands reach the server through a Unix socket in the data folder, which only your user can open. Long folder paths work too.

Time travel and `--at` reach back 7 days. Older history is dropped every hour, or when you run `VACUUM`. Branches and snapshots are always kept. Change the limit with `--retention-hours <N>`, or keep everything with `--retention-hours forever`. Freed space in the data file is reused, and unused space at the end of the file goes back to the disk. After deleting a lot of data it can take a few writes and another `VACUUM` before the file gets small, as pages still in use are not moved.

The full server has no such option. It uses the point-in-time window of each project instead (see [Backups](#backups-and-restore)), but always keeps the last hour, and cleans up at most every 6 hours.

## Connect

All branches share one proxy port (`54320` by default). Put the branch name in the username and use that branch's password (from the dashboard Connect card or `/api/v1/branches/{slug}/connection`):

```sh
psql "postgresql://postgres%40feat-checkout:<password>@127.0.0.1:54320/postgres?sslmode=disable"
```

Or use Neon-compatible options if your driver dislikes `@` in the username:

```sh
psql "postgresql://postgres:<password>@127.0.0.1:54320/postgres?sslmode=disable&options=endpoint%3Dfeat-checkout"
```

For non-default projects, prefix with the project slug (`my-project%2Ffeat-checkout`). 

### Proxy address

`KVIST_PROXY_HOST` is the IP address the proxy listens on. `KVIST_PROXY_PUBLIC_HOST` is the name or address that clients use, and that connection strings show. To accept connections from other machines at `db.example.com`:

```sh
KVIST_PROXY_HOST=0.0.0.0
KVIST_PROXY_PUBLIC_HOST=db.example.com
```

### Proxy TLS

Set `KVIST_PROXY_TLS_CERT` and `KVIST_PROXY_TLS_KEY` to PEM files, and connect with `sslmode=require`. Set `KVIST_PROXY_REQUIRE_TLS=1` as well to refuse connections without TLS. It does nothing without a certificate.

The server looks for a new certificate every 30 seconds and on `SIGHUP`. Open connections stay open. If the new files are not valid, it keeps using the old certificate.

With `KVIST_PROXY_SNI_DOMAIN=db.example.com`, clients can also choose the branch by host name: `feat-checkout.db.example.com`, or `feat-checkout.my-project.db.example.com` for another project.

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
| `GET` | `/metrics` | Prometheus metrics exposition (needs `METRICS_TOKEN`, a login, or an API key without a project or prefix) |
| `GET` | `/api/v1/openapi.json` | OpenAPI 3.1 document with all parameters and responses |
| `GET` `POST` | `/api/v1/projects` | List or create projects |
| `GET` `DELETE` | `/api/v1/projects/{slug}` | Inspect or delete a project |
| `GET` `POST` | `/api/v1/branches` | List or create branches. Create from a branch, a `snapshotId`, or the past with `atTimestamp` or `atCommit` |
| `GET` `PATCH` `DELETE` | `/api/v1/branches/{slug}` | Inspect a branch, change its expiry and protection, or delete it |
| `GET` | `/api/v1/branches/{slug}/connection` | Fetch copyable per-branch connection strings and password |
| `POST` | `/api/v1/branches/{slug}/rotate-password` | Rotate a branch's database password and disconnect open sessions |
| `POST` | `/api/v1/branches/{slug}/reset` | Atomically reset branch to its parent |
| `GET` | `/api/v1/branches/{slug}/logs` | Latest slow and failed queries |
| `GET` `POST` | `/api/v1/branches/{slug}/snapshots` | List or capture instant CoW snapshots |
| `GET` | `/api/v1/branches/{slug}/schema-diff` | O(Δ) schema diff against the parent, or `?base=` |
| `GET` | `/api/v1/branches/{slug}/data-diff` | Changed rows against the parent, or `?base=` |
| `POST` | `/api/v1/branches/{slug}/query` | Run SQL |
| `GET` | `/api/v1/branches/{slug}/metrics` | Live KvistDB CoW store metrics |
| `GET` | `/api/v1/branches/{slug}/roles` | List roles |
| `GET` | `/api/v1/branches/{slug}/databases` | List databases |

Run SQL and get the rows as JSON:

```sh
curl -X POST http://localhost:3000/api/v1/branches/pr-42/query \
  -H "Authorization: Bearer $KVIST_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"sql": "SELECT 1 AS one", "readOnly": true}'
```

The answer is `{"result": {"columns": [...], "rows": [...], ...}}`, with at most 5,000 rows or 10 MB. A query can take 30 seconds. Add `asOfCommit` to read the past. Writing to a protected branch needs `"confirmProtectedWrite": true`.

Every branch path also exists as `/api/v1/projects/{slug}/branches/{branch}`. The short form uses the project of the key, or else the first one. Add `?project=` to choose another, or `"project"` to the body when you create a branch. `GET /api/v1/branches` lists the branches of all projects unless you choose one. Errors are `{"error": "..."}` with a matching status code.

You can also [use the `kvistdb` command](branching.md#manage-a-full-server) instead of calling the API yourself.

### API keys

Create keys in **API & Settings**. Each key has a role:

| Role | Allows |
|---|---|
| `read` | See branches, without passwords, and run SQL that only reads |
| `write` | Also create, change, reset and delete branches, and get their connection strings |
| `admin` | Also change branch protection, and create and delete projects |

You can limit a key further:

- **Project:** the key only works for that project, and stops working when the project is deleted.
- **Branch prefix:** the key only works for branches whose slug starts with the prefix, such as `agent-`. It can still copy the root branch and compare with it, but not write to it.
- **Expiry:** the key stops working at that time.

Only an `admin` key without a project or prefix can create projects or call the dashboard's own RPC endpoints. Keys made before roles existed are `admin` keys.

## Backups and restore

Open **Backups & PITR** in the dashboard to change these settings for each project:

| Setting | Default |
|---|---|
| Point-in-time window: how far back you can restore to any moment | 7 days |
| Full backups | Every 24 hours |
| Keep backups for | 365 days |
| Copy backups to S3 or Cloudflare R2 | Off |

For off-site copies, set `KVIST_S3_ACCESS_KEY_ID` and `KVIST_S3_SECRET_ACCESS_KEY`, enter the endpoint and bucket in the dashboard, and use **Test S3 connection**.

> [!WARNING]
> A copy to S3 is one compressed file. It is built in memory, and S3 takes at most 5 GB at once. If a copy fails, the whole backup fails: the local one is removed too, and an alert is sent. Leave S3 off for larger projects.

Full backups on a schedule and point-in-time restore cover the root branch (`main`), not its child branches.

You can restore a backup or a moment in the past to a new branch, or in place. Restoring in place first takes a snapshot of the current state, and is refused for protected branches. If the local copy of a backup is gone, it is downloaded from S3. The whole backup is checked with SHA-256 before anything is restored.

A restore that takes longer than about 20 s goes on in the background. The dashboard shows how it ends. If you use the API in a script, note that this answer also has HTTP status 200, so check `status` in the body. The key needs full access:

```bash
rpc() { curl -sS "http://localhost:3000/rpc/$1" -H "Authorization: Bearer $KVIST_API_KEY" -H 'content-type: application/json' -d "$2"; }

out=$(rpc backups.recoverFromBackup '{"backupId":"<id>","mode":"restore_in_place"}')
# "done", or "running" with an id to ask for. An error has no status.
status=$(jq -r .status <<<"$out"); id=$(jq -r .restore.id <<<"$out")
while [ "$status" = running ]; do
  sleep 5
  out=$(rpc backups.getRestore "{\"id\":\"$id\"}"); status=$(jq -r .status <<<"$out")
done
[ "$status" = done ] || echo "check the branch: $(jq -r '.error // .message' <<<"$out")"
```

Ask with `backups.getRestore`, which never starts a restore. Calling `backups.recoverFromBackup` again after the end restores the backup once more. The result is kept for an hour, but not across a restart of the server. After that the answer is `unknown restore`: look at the branch before you start again.

A backup can't be deleted while it is restored. If the server stops before the end, the branch usually keeps its old data, and a new branch is not there.

A backup is one file with all data and history, so it needs as much free disk space as the project's data file. Older versions of Kvist can't restore it. Backups from older versions still work.

Only full backups are copied to S3, so changes since the last one are lost if you lose the disk.

Users, projects, settings and the list of backups are in the control-plane database, which has its own backups. To move to a new machine you need these too:

```sh
kvist backup            # Back up the control-plane database now
kvist restore --latest  # Restore the newest one, with the server stopped
```

This also happens every day at 03:00 UTC (`BACKUP_SCHEDULE`). Set `BACKUP_S3_BUCKET` and the other `BACKUP_S3_*` variables to store these backups in S3 as well. Neither backup has the `kvistdb.secret` file that each project keeps in `KVIST_DATA_DIR`. The password of `main` is made from it, so copy it too, or `main` gets a new password.

## Production & Security

- **Authenticated Dashboard & Fail-Closed REST API:** Dashboard RPCs and SSE require login by default (`KVIST_AUTH_DISABLED=1` opts out for local dev). First start presents an Argon2id admin setup screen (or headless bootstrap via `KVIST_ADMIN_EMAIL` + `KVIST_ADMIN_PASSWORD`). `/api/v1/*` fails closed until you create an API key in **API & Settings** (or opt into `KVIST_ALLOW_OPEN_API=1`).
- **Per-Branch Database Passwords & Proxy TLS:** Every branch (including `main`) gets its own distinct SCRAM-SHA-256 password derived from a `0600` project secret, permanent branch ID, and rotation version. One branch's credentials cannot open another branch or a recreated branch, and rotating a password disconnects open sessions immediately. The embedded proxy also supports `rustls` TLS through `KVIST_PROXY_TLS_CERT`, `KVIST_PROXY_TLS_KEY` and `KVIST_PROXY_REQUIRE_TLS`, and [reloads the certificate](#proxy-tls) without a restart.
  - *Upgrading from earlier versions:* Existing branches automatically receive a `v1` password on upgrade, so passwordless connection strings will be rejected until updated from the dashboard Connect card or `/api/v1/branches/{slug}/connection` (set `KVIST_DB_AUTH_DISABLED=1` only as a temporary local-dev opt-out).
- **Crash-Safe Durability & Protected-Branch Guardrails:** KvistDB commits through a checksummed WAL with Early-Lock-Release group commit and dual-superblock atomic checkpoints, tested with simulated crashes and disk errors. Protected branches block deletes, resets, in-place restores, and unconfirmed writes from the SQL editor and REST API (but not from database connections), and the **Activity** page shows who changed what.
- **SHA-256 Verified Backups:** Backups are checked before a restore, and can be copied to S3 or Cloudflare R2. See [Backups and restore](#backups-and-restore).
- **Live Sessions, Query Statistics & Slow Query Log:** Every branch's **Monitoring** tab shows who is connected (and can cancel a query or end a session), the queries that take the most time, and the latest slow and failed ones. String and number values are replaced with `?` before anything is stored, and it all stays in memory: at most 256 queries and 256 log entries per branch, gone after a restart.
- **Background Backups:** One backup per project runs at a time. `backups.create` answers after two thirds of `REQUEST_TIMEOUT_SECS` (20 s at most): with status `ready`, or `running` if the backup needs longer and goes on in the background. A backup that fails, or that a restart interrupts, is marked `failed` and its partial files are removed.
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
| `KVIST_PROXY_REQUIRE_TLS` | `false` | Reject non-TLS proxy connections. Needs a certificate and key |
| `KVIST_PROXY_SNI_DOMAIN` | unset | Optional base domain for SNI branch routing |
| `KVIST_AUTH_DISABLED` | `false` | Set `1` to disable dashboard login for local development |
| `KVIST_DB_AUTH_DISABLED` | `false` | Set `1` to disable per-branch SCRAM-SHA-256 passwords on the database port (dev only) |
| `KVIST_ADMIN_EMAIL` / `KVIST_ADMIN_PASSWORD` / `KVIST_ADMIN_NAME` | unset | Create the first admin without the setup screen |
| `KVIST_ALLOW_SIGNUP` | `false` | Let anyone who can open the dashboard create an account |
| `KVIST_ADMIN_ALLOW_LOCALHOST` | `false` | Open `/_admin` without a login from the same machine (dev only) |
| `KVIST_ALLOW_OPEN_API` | `false` | Allow unauthenticated `/api/v1/*` when zero API keys exist |
| `KVIST_S3_ACCESS_KEY_ID` / `KVIST_S3_SECRET_ACCESS_KEY` | unset | Credentials for S3 / Cloudflare R2 / MinIO off-site backups. `S3_*` and `AWS_*` names work too |
| `KVIST_ALERT_WEBHOOK_URL` / `KVIST_ALERT_WEBHOOK_SECRET` | unset | Webhook endpoint & HMAC-SHA256 secret for operational alerts |
| `METRICS_TOKEN` / `KVIST_PUBLIC_METRICS` | unset / `false` | Bearer token or public access for Prometheus `/metrics` |
| `KVIST_SLOW_QUERY_MS` | `250` | Log queries that take at least this long (`0` logs all, `-1` logs only failed ones) |
| `KVIST_IDLE_TIMEOUT_SECS` | `0` | Stop branches without connections after this time, except root branches (`0` keeps them running) |
| `KVIST_PROXY_MAX_CONNECTIONS` / `KVIST_PROXY_MAX_CONNECTIONS_PER_BRANCH` | `1024` / `256` | Most open connections, in total and for one branch |
| `KVIST_SHUTDOWN_DRAIN_SECS` | `5` | How long open connections get to finish when the server stops |
| `KVIST_MIN_FREE_DISK_MB` | `100` | Report the server as unhealthy when less disk space is free |
| `KVIST_MAX_COPY_BYTES` | `268435456` | Largest `COPY FROM STDIN` (256 MiB). Also works for `kvistdb` |
| `BACKUP_SCHEDULE` / `BACKUP_KEEP` | daily / `14` | When to back up the control-plane database (`off` disables it), and how many to keep |
| `BACKUP_DIR` | `data/backups` | Where those backups are stored |
| `BACKUP_S3_BUCKET` and other `BACKUP_S3_*` | `S3_*` | Store them in S3 as well |

These are for the [`kvistdb` command](branching.md#manage-a-full-server), not the server: `KVIST_URL`, `KVIST_API_KEY` and `KVIST_PROJECT`. `kvistdb branch exec` sets `DATABASE_URL` and `KVIST_BRANCH` for the command it runs, and `kvistdb import` uses `KVIST_BRANCH` if you leave out `--branch`.

[northstack](northstack.md) lists the settings of the web framework, such as `LOG_FORMAT` and `REQUEST_TIMEOUT_SECS`. Its `app` command is `kvist` here.

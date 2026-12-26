# Branching

[← Back to the README](../README.md)

You manage branches from outside the database. A database connection only sees the branch it opened, and SQL can't create, switch or delete branches.

## Commands

These work while `kvistdb` is running:

```sh
kvistdb branch create agent_1                  # prints the connection string
kvistdb branch create agent_2 --from agent_1   # branch from another branch
kvistdb branch create before --at -5m          # branch from five minutes ago
kvistdb branch create test_1 --ttl 2h          # deletes itself after two hours
kvistdb branch list
kvistdb branch info agent_1                    # when it was created and expires
kvistdb branch diff agent_1                    # what changed compared to main
kvistdb branch url agent_1                     # print the connection string again
kvistdb branch reset agent_1                   # a fresh copy of main
kvistdb branch delete agent_1
```

To undo a mistake on `main`, create a branch from before it happened and reset `main` to it:

```sh
kvistdb branch create before --at -5m
kvistdb branch reset main --from before
```

`--at` takes `-30s`, `-5m`, `-2h`, `-1d` or a timestamp such as `2026-12-24T18:00:00Z`. It reaches back 7 days by default; change this with `--retention-hours` when starting `kvistdb` (see [Self-hosting](self-hosting.md#the-kvistdb-server)).

The commands find the server through its data folder. They use `./kvistdb-data` if it exists, and `~/.kvist/data` otherwise. Pass `--data-dir` if yours is somewhere else.

`diff` compares with `main`, or with another branch if you pass `--base`.

Branches don't merge back. To bring a schema change to `main`, run the same migration there, and check with `diff` that nothing else differs.

## A branch for every git branch

Run this in a git repository or worktree. It creates a database branch for the git branch you are on, or uses the one that is there already, and prints its connection string:

```sh
kvistdb branch sync
kvistdb branch sync --env-file .env       # also put it in .env
kvistdb branch sync --parent dev --ttl 2d # copy dev instead of main, and delete it after two days
kvistdb branch sync --reset               # start over with a fresh copy
kvistdb branch sync --status              # only look, change nothing
```

Run it after each checkout or `git worktree add`, for example from a setup script, and every worktree gets its own data. It replaces scripts that do this with the Neon CLI.

- **Name:** `Feature/ABC-1` becomes `feature-abc-1`. Names over 63 characters are cut, and get a hash at the end. `feature/a` and `feature-a` give the same name, so they share a branch. Without a git branch, for example in CI, pass `--name`.
- **`--env-file`** sets `DATABASE_URL` and `KVIST_BRANCH`, and leaves the other lines and comments as they are. Use `--env-var` for another name than `DATABASE_URL`. A new file can only be read by you. Keep it out of git, because it has a password in it. A symbolic link is refused, because worktrees that share the file would share the branch too.
- **`--parent`** is only used to create or reset a branch. An existing branch keeps its data, and `--ttl` can only make it live longer.
- **`--reset`** throws away the changes on the branch. The connection string stays the same. With `--ttl`, the new time limit counts from now, also if the branch had none. It refuses `main` and other protected branches.
- **`--status`** shows if the branch exists and belongs to the current git branch, and with `--env-file` also if the file is up to date. The exit code is 0 either way, so use `--json` in scripts.

## Import a dump from PostgreSQL or Neon

```sh
pg_dump --no-owner --no-privileges "$OLD_DATABASE_URL" > dump.sql
kvistdb import dump.sql --branch main
```

You can also do it in one step, with `-` for standard input:

```sh
pg_dump "$OLD_DATABASE_URL" | kvistdb import - --branch main
```

Use the plain SQL format, which is the default of `pg_dump`. Without `--branch`, the import goes to the branch in `KVIST_BRANCH`, or else the one of the current git branch, which `kvistdb branch sync` creates. Outside of a git repository it goes to `main`. To import with a connection string instead, pass it with `--url`.

The import skips what a dump has and Kvist does not need: settings of the restore, `\restrict` and `\connect`, owners, extensions that Kvist does not have, comments on extensions, default privileges, publications and storage options. It tells you what it skipped. This is the default, and `--pg-dump` does the same. With `--strict` nothing is skipped, and everything Kvist does not support is an error.

A dump that is empty or cut off is an error, so you notice when `pg_dump` fails in a pipe. So is a file with more than one database, such as one from `pg_dumpall`.

It stops at the first error, with the line number. Functions, triggers and row level security are errors too, because your data may depend on them. See the [known gaps](compatibility.md#known-gaps). Statements before the error stay, unless the file has its own `BEGIN`, so import into a new branch and reset it before you try again. Tables over 64 MiB are copied in parts, and the parts before an error stay as well.

With `--json`, the result is `{"branch": "main", "statements": 41, "copy_rows": 25000, "skipped": 19, "duration_ms": 310, "warnings": [...]}`. `warnings` has what was skipped, how often, and the first line.

## Run a command on a branch

```sh
kvistdb branch exec my_task -- npm run migrate
kvistdb branch exec test_1 --ephemeral --ttl 1h -- npm test
```

The command gets the branch's connection string as `DATABASE_URL` and its name as `KVIST_BRANCH`, and its exit code is passed on. The branch is created if it doesn't exist yet. If it does, `--ttl` can only make it live longer: a branch that never expires stays that way.

With `--ephemeral`, the branch is deleted when the command ends, fails or is stopped. It must be a new branch, so this never deletes one that you already had. Add `--ttl` so the branch also goes away if `kvistdb` itself is killed.

## Use it in scripts

Add `--json` to `import` or any `branch` command to get JSON. Errors are printed as `{"error": "..."}` on standard error, with exit code 1, or 2 for a mistake in the command. `branch exec` uses 127 if your command isn't found and 126 if it can't be started. With `branch exec --json`, the output of your command goes to standard error and standard output only has the report.

## Tools for AI agents

`kvistdb mcp` is an MCP server that talks over standard input and output. Its tools:

| Tool | Does |
|---|---|
| `list_branches` | List all branches and when they expire |
| `create_branch` | Create a branch, also from the past (`at`) or with a time limit (`ttl`) |
| `branch_info` | Show one branch and its connection string |
| `query_sql` | Run SQL, with `read_only` if nothing may change. Returns 100 rows, or up to 1,000 with `max_rows` |
| `schema_diff` | Show how the tables of two branches differ |
| `reset_branch` | Make a branch a fresh copy again |
| `delete_branch` | Delete a branch |

```json
{ "mcpServers": { "kvist": { "command": "kvistdb", "args": ["mcp"] } } }
```

They don't change, reset or delete `main`, or protected branches on a full server, and don't give out their connection strings.

## Manage a full server

The `branch`, `import` and `mcp` commands also work with a [full Kvist server](self-hosting.md):

```sh
export KVIST_URL=https://kvist.example.com
export KVIST_API_KEY=kvist_...
kvistdb branch create agent_1 --ttl 2h
```

Set `KVIST_PROJECT` or pass `--project` to choose a project. You can also pass `--url` and `--api-key`, but other users of the machine can see a key in the command line. A few things differ:

- `reset` and `diff` use the branch's parent instead of `main` by default, and `reset` only works with the parent.
- A branch doesn't expire while it is protected or has child branches.
- Time limits are checked once a minute, not every second.
- `--data-dir` always means a local `kvistdb`, also when `KVIST_URL` is set.

## Connection strings and passwords

Every branch has its own password, including `main`:

```text
postgresql://postgres%40agent_1:<password>@127.0.0.1:5433/postgres
```

- The password for one branch doesn't open any other branch.
- Resetting a branch keeps its password.
- If you delete a branch and create a new one with the same name, it gets a new password. Open connections to the old branch stop working.

Neon works in a similar way for [protected branches](https://neon.com/docs/guides/protected-branches): their child branches get new passwords. Kvist does this for every branch.

## Keeping an agent on its branch

An agent that only has a branch's connection string can't reach `main`. This holds as long as the agent can't do either of these:

- **Run `kvistdb branch` commands, or read `kvistdb.secret` in the data folder.** Either one gives access to `main`. By default only your user account can do this, so run agents you don't trust in a container or as another user.
- **Read another branch's connection string**, for example from a `.env` file.

`kvistdb mcp` keeps an agent off `main` only if the agent can't run other commands on that machine.

Start the server with `--no-password` to turn passwords off. Every client that can connect can then open every branch.

## The full server

The [full Kvist server](self-hosting.md) also manages branches through its dashboard and REST API, using the same per-branch SCRAM-SHA-256 password and permanent branch ID isolation model (plus password rotation from the dashboard or `POST /api/v1/branches/{slug}/rotate-password`). The dashboard can also compare branches.

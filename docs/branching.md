# Branching

[← Back to the README](../README.md)

You manage branches from outside the database. A database connection only sees the branch it opened, and SQL can't create, switch or delete branches.

## Commands

These work while `kvistdb` is running:

```sh
kvistdb branch create agent_1                  # prints the connection string
kvistdb branch create agent_2 --from agent_1   # branch from another branch
kvistdb branch create before --at -5m          # branch from five minutes ago
kvistdb branch list
kvistdb branch url agent_1                     # print the connection string again
kvistdb branch reset agent_1                   # a fresh copy of main
kvistdb branch delete agent_1
```

To undo a mistake on `main`, create a branch from before it happened and reset `main` to it:

```sh
kvistdb branch create before --at -5m
kvistdb branch reset main --from before
```

`--at` reaches back 7 days by default; change this with `--retention-hours` when starting `kvistdb` (see [Self-hosting](self-hosting.md#the-kvistdb-server)).

The commands find the server through its data folder. They use `./kvistdb-data` if it exists, and `~/.kvist/data` otherwise. Pass `--data-dir` if yours is somewhere else.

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

- **Run `kvistdb` commands, or read `kvistdb.secret` in the data folder.** Either one gives access to `main`. By default only your user account can do this, so run agents you don't trust in a container or as another user.
- **Read another branch's connection string**, for example from a `.env` file.

Start the server with `--no-password` to turn passwords off. Every client that can connect can then open every branch.

## The full server

The [full Kvist server](self-hosting.md) manages branches through its dashboard and REST API instead of these commands, using the same per-branch SCRAM-SHA-256 password and permanent branch ID isolation model (plus password rotation from the dashboard or `POST /api/v1/branches/{slug}/rotate-password`). The dashboard can also compare and merge branches.

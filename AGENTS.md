# Agent Notes — Kvist v3 (Rust + northstack)

- Read `docs/northstack.md` for full-stack framework conventions (`northstack = "=0.4.0"`).
- Always run `just check` after schema, Rust, or React changes; run `just verify` before finishing.
- Never edit generated files by hand: `server/src/db/schema.rs`, `server/sqlx.toml`, `web/northstack/`.
- Use `northstack::db::begin(&pool)` (never `pool.begin()`) for SQLite write transactions (`BEGIN IMMEDIATE`).
- Keep storage, Postgres process management, and wire-protocol proxy logic inside `crates/kvist-core`, `crates/kvist-engine`, and `crates/kvist-proxy` (zero Axum/HTTP coupling).
- Keep `server/src/features/*` thin: validate inputs, coordinate `KvistEngine` + `BranchRouteTable` + SQLite, and emit `ctx.realtime()` SSE invalidations.
- For UI in `web/`, use `import { api, navigate, useRealtime } from "northstack"` and shadcn/ui primitives under `web/components/ui/`. Keep stable shells/metadata separate from volatile query content with focused `<Suspense>` boundaries.
- Commit and PR titles use `type(scope): short description`.
- Use `gh` for GitHub work. Be concise and use simple words.

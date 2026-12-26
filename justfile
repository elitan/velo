# Kvist v3 — Rust + northstack workspace commands.

set dotenv-load := true

ns := "cargo run -q -p cli --"

default:
    @just --list

# Fast loop: migrate, database -> Rust types, compile, Rust -> TS types, typecheck, reload dev api.
check:
    @{{ns}} check

# Everything: check + format + lint + tests + offline query cache + frontend build + SDK/ORM tests.
verify:
    @scripts/check.sh --full
    @just test-sdk

# CI: like verify, but fails if generated files are stale.
ci *args:
    @scripts/check.sh --ci {{args}}
    @just test-sdk

# The CI workflow runs the parts of `just ci` as parallel jobs: `ci-checks`, `ci-tests storage`,
# `ci-tests rest` and `test-sdk`. What you add to `ci` must also be in one of them.

# `just ci` without the Rust tests (it does run doc tests) and `test-sdk`.
ci-checks:
    @KVIST_SKIP_TESTS=1 scripts/check.sh --ci

# A part of the Rust tests: `storage` or `rest`. Needs cargo-nextest.
ci-tests part:
    @scripts/ci-tests.sh {{part}}

# Start local dev environment (api on :3000, proxy on KVIST_PROXY_PORT, Vite on :5173).
dev *args:
    @{{ns}} dev {{args}}

# Recent warnings and errors from dev api and Vite.
logs *args:
    @{{ns}} logs {{args}}

# One-time setup: frontend + SDK deps and migrate dev database.
setup:
    cd web && bun install
    cd packages && bun install
    @{{ns}} migrate

# Scaffold a new feature module.
new-feature name:
    @{{ns}} new-feature {{name}}

# Create a new SQL migration.
migration name:
    @{{ns}} migration {{name}}

# Apply pending migrations to dev database.
migrate:
    @{{ns}} migrate

# Reset dev database.
db-reset:
    @{{ns}} db-reset

# Run KvistDB standalone server on port 5432.
kvistdb *args:
    cargo run --release -p kvist-db --bin kvistdb -- {{args}}

# Check that a failing test shows up in the output of `just verify` and `just ci`.
test-check:
    scripts/test-check.sh

# Run all Rust tests across workspace crates.
test-rust:
    cargo test --workspace

# Run installer and Homebrew formula smoke tests.
test-install:
    sh scripts/test-install.sh

# Run web unit tests, TypeScript/React SDK typechecks and tests, and live ORM compatibility tests.
test-sdk:
    cd web && bun run test
    cargo build -p kvist-db --bin kvistdb
    cd packages && bun run typecheck && bun run test

# Build release binary with embedded frontend.
build:
    cd web && bun run build
    cargo build --release -p server

# Format all Rust code.
fmt:
    cargo fmt --all

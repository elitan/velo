#!/usr/bin/env bash
# Runs a part of the Rust tests in CI with cargo-nextest: `just ci-tests storage` or `just ci-tests rest`.
#
# `rest` is everything but the crates of `storage`, so the tests of a new crate always run.
# Doc tests are not here: nextest has none, so `just ci-checks` runs them.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

storage=(kvist-sql kvist-store)
args=()
case "${1:-}" in
  storage) for crate in "${storage[@]}"; do args+=(-p "$crate"); done ;;
  rest)
    args=(--workspace)
    for crate in "${storage[@]}"; do args+=(--exclude "$crate"); done
    # Some tests pass without looking at anything when these are missing.
    command -v psql >/dev/null || { echo "psql is not installed" >&2; exit 1; }
    [[ -f web/dist/index.html ]] || { echo "build the frontend first: cd web && bun run build" >&2; exit 1; }
    ;;
  *) echo "usage: $0 storage|rest" >&2; exit 2 ;;
esac

log="${CARGO_TARGET_DIR:-target}/cargo-test.log"
mkdir -p "$(dirname "$log")"
CARGO_TERM_COLOR=never cargo nextest run --config-file scripts/nextest.toml "${args[@]}" \
  --lib --bins --tests --no-fail-fast --status-level slow --final-status-level fail 2>&1 | tee "$log"
rc=${PIPESTATUS[0]}
if [[ $rc != 0 && "${GITHUB_ACTIONS:-}" == true ]]; then
  # The names of the failed tests are after the summary.
  sed -nE '1,/^ *Summary \[/d; s/^ *[A-Z][A-Z0-9 -]* \[[^]]*\] (\([^)]*\) )?/::error title=Test failed::/p' "$log"
fi
exit "$rc"

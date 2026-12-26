#!/usr/bin/env bash
# `northstack check`, except that a failing `cargo test` shows which tests failed and why.
#
# northstack prints the first 80 lines of a step that fails. For `cargo test` those are the
# suites that passed. So `check-bin/cargo` keeps that output in a file, and this script prints
# the part of it that matters, as the last thing in the log.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

target="${CARGO_TARGET_DIR:-target}"
export KVIST_TEST_LOG="$target/cargo-test.log"
mkdir -p "$target"
rm -f "$KVIST_TEST_LOG"

cargo build -q -p cli || exit 1
PATH="$PWD/scripts/check-bin:$PATH" "$target/debug/cli" check "$@"
rc=$?
# Only there if `cargo test` failed.
if [[ -s "$KVIST_TEST_LOG" ]]; then
  printf '\n'
  awk -f scripts/failed-tests.awk "$KVIST_TEST_LOG"
  printf '\nfull output: %s\n' "$KVIST_TEST_LOG"
fi
exit "$rc"

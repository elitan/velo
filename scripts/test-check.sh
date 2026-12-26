#!/usr/bin/env bash
# Checks what `scripts/check.sh` shows of a failing `cargo test`, with a small real crate.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

mkdir -p "$tmp/src" "$tmp/tests"
cat >"$tmp/Cargo.toml" <<'TOML'
[package]
name = "sample"
version = "0.0.0"
edition = "2024"
[workspace]
TOML
{
  echo '#[test] fn passes_first() { println!("quiet"); }'
  # A process that writes past the test harness, like `openssl` does in the proxy tests.
  echo '#[test] fn noisy() { std::process::Command::new("sh").args(["-c", "echo noise >&2"]).status().unwrap(); }'
} >"$tmp/src/lib.rs"
# More suites that pass than fit into 80 lines.
for i in $(seq 10 45); do echo '#[test] fn fine() {}' >"$tmp/tests/a$i.rs"; done

export KVIST_TEST_LOG="$tmp/cargo-test.log" CARGO_TARGET_DIR="$tmp/target" CARGO_TERM_COLOR=never
unset GITHUB_ACTIONS
run() { # Sets $rc and $report.
  rc=0
  (cd "$tmp" && PATH="$root/scripts/check-bin:$PATH" cargo test -q "$@") >"$tmp/shown" 2>&1 || rc=$?
  report=""
  [[ ! -e "$KVIST_TEST_LOG" ]] || report="$(awk -f "$root/scripts/failed-tests.awk" "$KVIST_TEST_LOG")"
}
fail() {
  printf 'FAIL: %s\n--- report ---\n%s\n' "$1" "$report" >&2
  exit 1
}
has() { grep -qF -- "$1" <<<"$report" || fail "missing: $1"; }
has_not() { ! grep -qF -- "$1" <<<"$report" || fail "should not be there: $1"; }

run
[[ $rc == 0 && -z "$report" ]] || fail "a run that passes has no report"

cat >"$tmp/tests/b_fails.rs" <<'RS'
#[test] fn fine() {}
#[test] fn numbers_differ() { println!("context"); assert_eq!(1 + 1, 3, "sums"); }
#[test] fn also_broken() { panic!("second panic"); }
RS
run
[[ $rc == 101 ]] || fail "exit code is $rc"
for text in "tests/b_fails.rs:2" "context" "sums" "left: 2" "right: 3" "second panic" \
  "to rerun pass \`--test b_fails\`" "2 failed:"; do has "$text"; done
for text in noise "result: ok"; do has_not "$text"; done
[[ $(wc -l <<<"$report") -lt 50 ]] || fail "too long"
[[ "$(tail -2 <<<"$report" | sort | xargs)" == "also_broken numbers_differ" ]] || fail "names are not last"

cat >"$tmp/tests/b_fails.rs" <<'RS'
#[test] fn chatty() { for i in 0..600 { println!("line {i}."); } panic!("after all that"); }
#[test] fn quiet() { panic!("the other one"); }
RS
cp "$tmp/tests/b_fails.rs" "$tmp/tests/c_fails.rs"
run --no-fail-fast
for text in "line 0." "line 599." "lines left out" "after all that" "the other one" \
  "--test b_fails" "--test c_fails" "4 failed:"; do has "$text"; done
has_not "line 300."
rm "$tmp/tests/c_fails.rs"

echo '#[test] fn dies() { eprintln!("last words"); std::process::abort(); }' >"$tmp/tests/b_fails.rs"
run --no-fail-fast
[[ $rc != 0 ]] || fail "a crash passes"
has "SIGABRT"
has "ended without a report"

echo '#[test] fn broken() { let x: u8 = "text"; }' >"$tmp/tests/b_fails.rs"
run
[[ $rc == 101 ]] || fail "a compile error passes"
has "mismatched types"

cat >"$tmp/doctest.log" <<'LOG'
running 2 tests

failures:

---- src/lib.rs - foo (line 3) stdout ----
no

failures:
    src/lib.rs - foo (line 3)
    src/lib.rs - bar (line 9)

test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
LOG
report="$(awk -f "$root/scripts/failed-tests.awk" "$tmp/doctest.log")"
has "2 failed:"
has "    src/lib.rs - bar (line 9)"

# `just ci-checks` leaves out all tests but doc tests. `--lib` is how northstack says there are none.
export KVIST_SKIP_TESTS=1
rm "$tmp/tests/b_fails.rs"
printf '/// ```\n/// panic!("in the docs");\n/// ```\npub fn documented() {}\n' >>"$tmp/src/lib.rs"
run --workspace --lib --bins --tests
[[ $rc == 0 && ! -s "$tmp/shown" ]] || fail "KVIST_SKIP_TESTS does not skip the tests"
run --workspace
[[ $rc == 101 ]] || fail "KVIST_SKIP_TESTS skips doc tests"
has "in the docs"
has "1 failed:"

echo "check.sh report: ok"

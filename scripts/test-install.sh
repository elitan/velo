#!/bin/sh
# Unit and smoke tests for scripts/install.sh and scripts/render-homebrew-formula.sh.

set -eu

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(CDPATH='' cd -- "${SCRIPT_DIR}/.." && pwd)
INSTALL_SCRIPT="${SCRIPT_DIR}/install.sh"
RENDER_BREW_SCRIPT="${SCRIPT_DIR}/render-homebrew-formula.sh"

TMP_ROOT=""
cleanup() {
  if [ -n "${TMP_ROOT}" ] && [ -d "${TMP_ROOT}" ]; then
    rm -rf "${TMP_ROOT}"
  fi
}
trap cleanup EXIT
trap 'cleanup; exit 130' INT
trap 'cleanup; exit 143' TERM
TMP_ROOT=$(mktemp -d 2>/dev/null || mktemp -d -t kvist-test-install)

TESTS_RUN=0
TESTS_FAILED=0

pass() {
  TESTS_RUN=$((TESTS_RUN + 1))
  printf '  ok   %s\n' "$1"
}

fail() {
  TESTS_RUN=$((TESTS_RUN + 1))
  TESTS_FAILED=$((TESTS_FAILED + 1))
  printf '  FAIL %s: %s\n' "$1" "$2" >&2
}

assert_eq() {
  _label="$1"
  _expected="$2"
  _actual="$3"
  if [ "${_expected}" = "${_actual}" ]; then
    pass "${_label}"
  else
    fail "${_label}" "expected '${_expected}', got '${_actual}'"
  fi
}

assert_contains() {
  _label="$1"
  _needle="$2"
  _haystack="$3"
  case "${_haystack}" in
    *"${_needle}"*) pass "${_label}" ;;
    *) fail "${_label}" "expected output to contain '${_needle}', got: ${_haystack}" ;;
  esac
}

assert_not_contains() {
  _label="$1"
  _needle="$2"
  _haystack="$3"
  case "${_haystack}" in
    *"${_needle}"*) fail "${_label}" "expected output NOT to contain '${_needle}', got: ${_haystack}" ;;
    *) pass "${_label}" ;;
  esac
}

# Load library functions from install.sh without executing main.
KVIST_INSTALL_LIB_ONLY=1
# shellcheck source=scripts/install.sh
. "${INSTALL_SCRIPT}"

printf 'Running installer unit & smoke tests...\n'

# ---------------------------------------------------------------------------
# 1. OS / Architecture detection
# ---------------------------------------------------------------------------
assert_eq "detect linux x86_64" "linux-x86_64" "$(KVIST_UNAME_S=Linux KVIST_UNAME_M=x86_64 kvist_detect_target)"
assert_eq "detect linux amd64" "linux-x86_64" "$(KVIST_UNAME_S=Linux KVIST_UNAME_M=amd64 kvist_detect_target)"
assert_eq "detect linux aarch64" "linux-aarch64" "$(KVIST_UNAME_S=Linux KVIST_UNAME_M=aarch64 kvist_detect_target)"
assert_eq "detect linux arm64" "linux-aarch64" "$(KVIST_UNAME_S=Linux KVIST_UNAME_M=arm64 kvist_detect_target)"
assert_eq "detect darwin arm64" "macos-aarch64" "$(KVIST_UNAME_S=Darwin KVIST_UNAME_M=arm64 kvist_detect_target)"

if _out=$(KVIST_UNAME_S=Darwin KVIST_UNAME_M=x86_64 kvist_detect_target 2>&1); then
  fail "reject darwin x86_64" "unexpectedly succeeded with '${_out}'"
else
  assert_contains "reject darwin x86_64 suggests source build" "cargo install" "${_out}"
fi

if _out=$(KVIST_UNAME_S=FreeBSD KVIST_UNAME_M=x86_64 kvist_detect_target 2>&1); then
  fail "reject FreeBSD" "unexpectedly succeeded with '${_out}'"
else
  assert_contains "reject FreeBSD mentions unsupported OS" "Unsupported OS/architecture" "${_out}"
fi

if _out=$(KVIST_UNAME_S=Linux KVIST_UNAME_M=riscv64 kvist_detect_target 2>&1); then
  fail "reject linux riscv64" "unexpectedly succeeded with '${_out}'"
else
  assert_contains "reject linux riscv64 mentions unsupported arch" "Unsupported OS/architecture" "${_out}"
fi

# ---------------------------------------------------------------------------
# 2. Version & binary normalization / input validation
# ---------------------------------------------------------------------------
assert_eq "normalize bare semver" "v0.3.0" "$(kvist_normalize_version "0.3.0")"
assert_eq "normalize v-prefixed semver" "v0.3.0" "$(kvist_normalize_version "v0.3.0")"
assert_eq "normalize latest to empty" "" "$(kvist_normalize_version "latest")"
assert_eq "normalize empty to empty" "" "$(kvist_normalize_version "")"

if kvist_normalize_version "v0.3.0/../../evil" >/dev/null 2>&1; then
  fail "reject path traversal version" "unexpectedly accepted"
else
  pass "reject path traversal version"
fi

if kvist_normalize_version "v0.3.0 bad" >/dev/null 2>&1; then
  fail "reject whitespace version" "unexpectedly accepted"
else
  pass "reject whitespace version"
fi

assert_eq "normalize binaries default" "kvistdb" "$(kvist_normalize_binaries "kvistdb")"
assert_eq "normalize binaries comma list" "kvistdb kvist" "$(kvist_normalize_binaries "kvistdb,kvist")"
assert_eq "normalize binaries all" "kvistdb kvist" "$(kvist_normalize_binaries "all")"
assert_eq "normalize binaries dedupe" "kvistdb kvist" "$(kvist_normalize_binaries "kvistdb kvist kvistdb")"

if kvist_normalize_binaries "kvistdb evil" >/dev/null 2>&1; then
  fail "reject unknown binary name" "unexpectedly accepted"
else
  pass "reject unknown binary name"
fi

if kvist_normalize_binaries "*" >/dev/null 2>&1; then
  fail "reject glob wildcard binary name" "unexpectedly accepted"
else
  pass "reject glob wildcard binary name"
fi

# ---------------------------------------------------------------------------
# 2b. GNU & BusyBox wget Location header parsing
# ---------------------------------------------------------------------------
_wget_loc=$(printf '  HTTP/1.1 302 Found\r\n  Location: https://github.com/elitan/kvist/releases/tag/v0.3.0\r\nLocation: https://github.com/elitan/kvist/releases/tag/v0.3.0 [following]\n' | kvist_parse_location_url)
assert_eq "parse GNU wget Location [following] line" "https://github.com/elitan/kvist/releases/tag/v0.3.0" "${_wget_loc}"

# ---------------------------------------------------------------------------
# 3. End-to-end mock release installation, checksum verification, failure modes
# ---------------------------------------------------------------------------
MOCK_DIR="${TMP_ROOT}/mock-release"
mkdir -p "${MOCK_DIR}"

make_mock_asset() {
  _bin="$1"
  _target="$2"
  _sentinel="$3"
  _stage="${TMP_ROOT}/stage-${_bin}-${_target}"
  mkdir -p "${_stage}"
  cat > "${_stage}/${_bin}-${_target}" <<EOF
#!/bin/sh
printf '%s\n' '${_sentinel}'
EOF
  chmod 0755 "${_stage}/${_bin}-${_target}"
  tar -czf "${MOCK_DIR}/${_bin}-${_target}.tar.gz" -C "${_stage}" "${_bin}-${_target}"
}

for _t in linux-x86_64 linux-aarch64 macos-aarch64; do
  make_mock_asset "kvistdb" "${_t}" "mock-kvistdb-${_t}"
  make_mock_asset "kvist" "${_t}" "mock-kvist-${_t}"
done

# Generate SHA256SUMS.txt matching release.yml format (`<hash>  <filename>`)
: > "${MOCK_DIR}/SHA256SUMS.txt"
for _f in "${MOCK_DIR}"/*.tar.gz; do
  _base=$(basename "${_f}")
  _hash=$(kvist_sha256_file "${_f}")
  printf '%s  %s\n' "${_hash}" "${_base}" >> "${MOCK_DIR}/SHA256SUMS.txt"
done

# 3a. Default install installs only kvistdb and prints PATH hint when dir not on PATH.
INSTALL_A="${TMP_ROOT}/bin-a"
_out=$(
  KVIST_INSTALL_LIB_ONLY=0 \
  KVIST_BASE_URL="file://${MOCK_DIR}" \
  KVIST_UNAME_S=Linux \
  KVIST_UNAME_M=x86_64 \
  KVIST_INSTALL_DIR="${INSTALL_A}" \
  sh "${INSTALL_SCRIPT}" 2>&1
)
assert_eq "default install runs kvistdb" "mock-kvistdb-linux-x86_64" "$("${INSTALL_A}/kvistdb")"
if [ -e "${INSTALL_A}/kvist" ]; then
  fail "default install skips kvist" "kvist was unexpectedly installed"
else
  pass "default install skips kvist"
fi
assert_contains "PATH hint printed when install dir not in PATH" "export PATH=" "${_out}"

# 3b. PATH hint suppressed when install dir is already in PATH.
_out=$(
  KVIST_INSTALL_LIB_ONLY=0 \
  PATH="${INSTALL_A}:${PATH}" \
  KVIST_BASE_URL="file://${MOCK_DIR}" \
  KVIST_UNAME_S=Linux \
  KVIST_UNAME_M=x86_64 \
  KVIST_INSTALL_DIR="${INSTALL_A}" \
  sh "${INSTALL_SCRIPT}" 2>&1
)
assert_not_contains "PATH hint omitted when install dir in PATH" "export PATH=" "${_out}"

# 3c. --with-server installs both kvistdb and kvist.
INSTALL_B="${TMP_ROOT}/bin-b"
KVIST_INSTALL_LIB_ONLY=0 \
KVIST_BASE_URL="file://${MOCK_DIR}" \
KVIST_UNAME_S=Darwin \
KVIST_UNAME_M=arm64 \
sh "${INSTALL_SCRIPT}" --with-server --install-dir "${INSTALL_B}" >/dev/null
assert_eq "--with-server installs kvistdb" "mock-kvistdb-macos-aarch64" "$("${INSTALL_B}/kvistdb")"
assert_eq "--with-server installs kvist" "mock-kvist-macos-aarch64" "$("${INSTALL_B}/kvist")"

# 3c-2. --binary kvist installs only kvist and prints kvist start hint.
INSTALL_K="${TMP_ROOT}/bin-k"
_out=$(
  KVIST_INSTALL_LIB_ONLY=0 \
  KVIST_BASE_URL="file://${MOCK_DIR}" \
  KVIST_UNAME_S=Linux \
  KVIST_UNAME_M=x86_64 \
  sh "${INSTALL_SCRIPT}" --binary kvist --install-dir "${INSTALL_K}" 2>&1
)
assert_eq "--binary kvist installs kvist" "mock-kvist-linux-x86_64" "$("${INSTALL_K}/kvist")"
assert_contains "--binary kvist prints kvist start hint" "Start Kvist with:" "${_out}"

# 3d. Checksum mismatch must fail and leave existing installed binary intact.
BAD_DIR="${TMP_ROOT}/mock-bad-sha"
cp -R "${MOCK_DIR}" "${BAD_DIR}"
printf 'corrupted-bytes' >> "${BAD_DIR}/kvistdb-linux-aarch64.tar.gz"

INSTALL_C="${TMP_ROOT}/bin-c"
mkdir -p "${INSTALL_C}"
printf '#!/bin/sh\necho original-binary\n' > "${INSTALL_C}/kvistdb"
chmod 0755 "${INSTALL_C}/kvistdb"

if _out=$(
  KVIST_INSTALL_LIB_ONLY=0 \
  KVIST_BASE_URL="file://${BAD_DIR}" \
  KVIST_UNAME_S=Linux \
  KVIST_UNAME_M=aarch64 \
  KVIST_INSTALL_DIR="${INSTALL_C}" \
  sh "${INSTALL_SCRIPT}" 2>&1
); then
  fail "checksum mismatch rejected" "installer unexpectedly succeeded"
else
  assert_contains "checksum mismatch error message" "SHA-256 checksum mismatch" "${_out}"
  assert_eq "existing binary preserved after checksum failure" "original-binary" "$("${INSTALL_C}/kvistdb")"
fi

# 3e. Missing entry in SHA256SUMS.txt must fail.
MISSING_SHA_DIR="${TMP_ROOT}/mock-missing-sha"
cp -R "${MOCK_DIR}" "${MISSING_SHA_DIR}"
grep -v "kvistdb-linux-x86_64.tar.gz" "${MOCK_DIR}/SHA256SUMS.txt" > "${MISSING_SHA_DIR}/SHA256SUMS.txt"

INSTALL_D="${TMP_ROOT}/bin-d"
if _out=$(
  KVIST_INSTALL_LIB_ONLY=0 \
  KVIST_BASE_URL="file://${MISSING_SHA_DIR}" \
  KVIST_UNAME_S=Linux \
  KVIST_UNAME_M=x86_64 \
  KVIST_INSTALL_DIR="${INSTALL_D}" \
  sh "${INSTALL_SCRIPT}" 2>&1
); then
  fail "missing checksum entry rejected" "installer unexpectedly succeeded"
else
  assert_contains "missing checksum entry error message" "not found in SHA256SUMS.txt" "${_out}"
  if [ -e "${INSTALL_D}/kvistdb" ]; then
    fail "missing checksum does not install binary" "binary was created"
  else
    pass "missing checksum does not install binary"
  fi
fi

# 3f. Malformed checksum in SHA256SUMS.txt must fail.
MALFORMED_SHA_DIR="${TMP_ROOT}/mock-malformed-sha"
cp -R "${MOCK_DIR}" "${MALFORMED_SHA_DIR}"
printf 'not-a-sha256  kvistdb-linux-x86_64.tar.gz\n' > "${MALFORMED_SHA_DIR}/SHA256SUMS.txt"

if _out=$(
  KVIST_INSTALL_LIB_ONLY=0 \
  KVIST_BASE_URL="file://${MALFORMED_SHA_DIR}" \
  KVIST_UNAME_S=Linux \
  KVIST_UNAME_M=x86_64 \
  KVIST_INSTALL_DIR="${TMP_ROOT}/bin-e" \
  sh "${INSTALL_SCRIPT}" 2>&1
); then
  fail "malformed checksum rejected" "installer unexpectedly succeeded"
else
  assert_contains "malformed checksum error message" "Malformed SHA-256 checksum" "${_out}"
fi

# 3g. Missing tarball (download failure) fails cleanly.
MISSING_TAR_DIR="${TMP_ROOT}/mock-missing-tar"
cp -R "${MOCK_DIR}" "${MISSING_TAR_DIR}"
rm -f "${MISSING_TAR_DIR}/kvistdb-linux-x86_64.tar.gz"

if _out=$(
  KVIST_INSTALL_LIB_ONLY=0 \
  KVIST_BASE_URL="file://${MISSING_TAR_DIR}" \
  KVIST_UNAME_S=Linux \
  KVIST_UNAME_M=x86_64 \
  KVIST_INSTALL_DIR="${TMP_ROOT}/bin-f" \
  sh "${INSTALL_SCRIPT}" 2>&1
); then
  fail "missing tarball rejected" "installer unexpectedly succeeded"
else
  assert_contains "missing tarball error message" "Failed to download" "${_out}"
fi

# 3h. --help and unknown flags
_help=$(KVIST_INSTALL_LIB_ONLY=0 sh "${INSTALL_SCRIPT}" --help)
assert_contains "--help shows usage" "Kvist binary installer" "${_help}"

if KVIST_INSTALL_LIB_ONLY=0 sh "${INSTALL_SCRIPT}" --bogus-flag >/dev/null 2>&1; then
  fail "reject unknown flag" "unexpectedly succeeded"
else
  pass "reject unknown flag"
fi

# ---------------------------------------------------------------------------
# 4. Homebrew formula renderer & checked-in template syntax
# ---------------------------------------------------------------------------
RENDERED_RB="${TMP_ROOT}/kvist.rb"
sh "${RENDER_BREW_SCRIPT}" "v0.3.0" "${MOCK_DIR}/SHA256SUMS.txt" > "${RENDERED_RB}"
_rb_content=$(cat "${RENDERED_RB}")
assert_contains "rendered formula sets version" 'version "0.3.0"' "${_rb_content}"
assert_contains "rendered formula references macos-aarch64" "v0.3.0/kvistdb-macos-aarch64.tar.gz" "${_rb_content}"
assert_contains "rendered formula references linux-x86_64" "v0.3.0/kvist-linux-x86_64.tar.gz" "${_rb_content}"

if sh "${RENDER_BREW_SCRIPT}" "v0.3.0" "${MISSING_SHA_DIR}/SHA256SUMS.txt" >/dev/null 2>&1; then
  fail "homebrew renderer rejects incomplete SHA256SUMS.txt" "unexpectedly succeeded"
else
  pass "homebrew renderer rejects incomplete SHA256SUMS.txt"
fi

if command -v ruby >/dev/null 2>&1; then
  if ruby -c "${RENDERED_RB}" >/dev/null 2>&1; then
    pass "rendered Homebrew formula passes ruby -c"
  else
    fail "rendered Homebrew formula passes ruby -c" "syntax error"
  fi
  if ruby -c "${REPO_ROOT}/packaging/homebrew/kvist.rb" >/dev/null 2>&1; then
    pass "checked-in packaging/homebrew/kvist.rb passes ruby -c"
  else
    fail "checked-in packaging/homebrew/kvist.rb passes ruby -c" "syntax error"
  fi
fi

printf '\n%d tests run, %d failed\n' "${TESTS_RUN}" "${TESTS_FAILED}"
[ "${TESTS_FAILED}" -eq 0 ]

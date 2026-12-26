#!/bin/sh
# Kvist binary installer (https://github.com/elitan/kvist)
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/elitan/kvist/main/scripts/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/elitan/kvist/main/scripts/install.sh | sh -s -- --with-server
#
# Environment variables:
#   KVIST_VERSION      Release tag to install (e.g. v0.3.0 or 0.3.0). Default: latest
#   KVIST_INSTALL_DIR  Destination directory. Default: $HOME/.local/bin
#   KVIST_BINARIES     Space- or comma-separated binaries to install: kvistdb, kvist. Default: kvistdb
#   KVIST_REPO         GitHub repository (owner/repo). Default: elitan/kvist
#   KVIST_BASE_URL     Override release asset base URL (mirrors / offline testing)

set -eu

_kv_tmp_dir=""
_kv_stage_file=""

_kv_cleanup() {
  if [ -n "${_kv_stage_file:-}" ] && [ -e "${_kv_stage_file}" ]; then
    rm -f "${_kv_stage_file}" 2>/dev/null || true
  fi
  if [ -n "${_kv_tmp_dir:-}" ] && [ -d "${_kv_tmp_dir}" ]; then
    rm -rf "${_kv_tmp_dir}" 2>/dev/null || true
  fi
}

_kv_log() {
  printf '%s\n' "$*"
}

_kv_err() {
  printf 'error: %s\n' "$*" >&2
}

_kv_die() {
  _kv_err "$*"
  exit 1
}

_kv_usage() {
  cat <<'EOF'
Kvist binary installer

Usage:
  install.sh [OPTIONS]

Options:
  --version <VERSION>      Release tag to install (e.g. v0.3.0). Default: latest
  --install-dir <DIR>      Directory to install binaries into. Default: ~/.local/bin
  --binary <NAME>          Binary to install: kvistdb, kvist, or all. Default: kvistdb
  --with-server, --all     Install both kvistdb (standalone) and kvist (full server)
  -h, --help               Show this help message

Environment variables:
  KVIST_VERSION            Same as --version
  KVIST_INSTALL_DIR        Same as --install-dir
  KVIST_BINARIES           Binaries to install (e.g. "kvistdb" or "kvistdb kvist")
  KVIST_REPO               GitHub repo (default: elitan/kvist)
  KVIST_BASE_URL           Override asset download base URL
EOF
}

kvist_detect_target() {
  _kv_os="${KVIST_UNAME_S:-$(uname -s)}"
  _kv_arch="${KVIST_UNAME_M:-$(uname -m)}"

  case "${_kv_os}" in
    Linux|linux)
      case "${_kv_arch}" in
        x86_64|amd64)
          printf '%s\n' "linux-x86_64"
          return 0
          ;;
        aarch64|arm64)
          printf '%s\n' "linux-aarch64"
          return 0
          ;;
      esac
      ;;
    Darwin|darwin)
      case "${_kv_arch}" in
        arm64|aarch64)
          printf '%s\n' "macos-aarch64"
          return 0
          ;;
        x86_64|amd64)
          _kv_err "Prebuilt macOS binaries are only published for Apple Silicon (arm64), not ${_kv_arch}."
          _kv_err "Build from source with: cargo install --locked --git https://github.com/elitan/kvist kvist-db"
          _kv_err "Or run via Docker: docker run -p 127.0.0.1:5433:5432 -v kvist-data:/data ghcr.io/elitan/kvistdb:latest"
          return 1
          ;;
      esac
      ;;
  esac

  _kv_err "Unsupported OS/architecture: ${_kv_os}/${_kv_arch}."
  _kv_err "Prebuilt releases are published for linux-x86_64, linux-aarch64, and macos-aarch64."
  _kv_err "Build from source with: cargo install --locked --git https://github.com/elitan/kvist kvist-db"
  return 1
}

kvist_normalize_version() {
  _kv_raw="$1"
  if [ -z "${_kv_raw}" ] || [ "${_kv_raw}" = "latest" ]; then
    printf '\n'
    return 0
  fi

  case "${_kv_raw}" in
    *..*|*/*|*\\*|*[!A-Za-z0-9._+-]*)
      _kv_err "Invalid KVIST_VERSION '${_kv_raw}'."
      return 1
      ;;
  esac

  case "${_kv_raw}" in
    v*) printf '%s\n' "${_kv_raw}" ;;
    *) printf 'v%s\n' "${_kv_raw}" ;;
  esac
}

kvist_validate_repo() {
  _kv_r="$1"
  case "${_kv_r}" in
    ""|*..*|/*|*/|*/*/*|*[!A-Za-z0-9._/-]*)
      _kv_err "Invalid KVIST_REPO '${_kv_r}'. Expected 'owner/repo'."
      return 1
      ;;
    */*)
      return 0
      ;;
    *)
      _kv_err "Invalid KVIST_REPO '${_kv_r}'. Expected 'owner/repo'."
      return 1
      ;;
  esac
}

kvist_normalize_binaries() {
  _kv_raw="$1"
  _kv_norm=""
  _kv_spaced=$(printf '%s' "${_kv_raw}" | tr ',' ' ')
  # Disable pathname globbing so inputs like `--binary '*'` are never expanded.
  set -f
  for _kv_item in ${_kv_spaced}; do
    case "${_kv_item}" in
      kvistdb|kvist)
        case " ${_kv_norm} " in
          *" ${_kv_item} "*) ;;
          *) _kv_norm="${_kv_norm:+${_kv_norm} }${_kv_item}" ;;
        esac
        ;;
      all)
        for _kv_all_item in kvistdb kvist; do
          case " ${_kv_norm} " in
            *" ${_kv_all_item} "*) ;;
            *) _kv_norm="${_kv_norm:+${_kv_norm} }${_kv_all_item}" ;;
          esac
        done
        ;;
      *)
        set +f
        _kv_err "Unsupported binary '${_kv_item}'. Expected 'kvistdb', 'kvist', or 'all'."
        return 1
        ;;
    esac
  done
  set +f

  if [ -z "${_kv_norm}" ]; then
    _kv_err "No binaries selected to install."
    return 1
  fi

  printf '%s\n' "${_kv_norm}"
}

kvist_download() {
  _kv_url="$1"
  _kv_dest="$2"

  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --retry 3 --retry-delay 1 -o "${_kv_dest}" "${_kv_url}"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -O "${_kv_dest}" "${_kv_url}"
  else
    _kv_err "Neither 'curl' nor 'wget' was found in PATH."
    return 1
  fi
}

kvist_parse_location_url() {
  # Extract the final Location URL token (handles both HTTP `Location: <url>`
  # headers and GNU wget's `Location: <url> [following]` status lines).
  sed -n 's/^[[:space:]]*[Ll]ocation:[[:space:]]*\([^[:space:]]*\).*/\1/p' \
    | tr -d '\r' \
    | tail -n 1
}

kvist_resolve_latest_tag() {
  _kv_repo="$1"
  _kv_latest_url="https://github.com/${_kv_repo}/releases/latest"
  _kv_final_url=""

  if command -v curl >/dev/null 2>&1; then
    _kv_final_url=$(curl -fsSL -o /dev/null -w '%{url_effective}' "${_kv_latest_url}") || {
      _kv_err "Failed to resolve latest release from ${_kv_latest_url}."
      return 1
    }
  elif command -v wget >/dev/null 2>&1; then
    _kv_final_url=$(
      wget --spider -S "${_kv_latest_url}" 2>&1 | kvist_parse_location_url
    )
    if [ -z "${_kv_final_url}" ]; then
      _kv_err "Failed to resolve latest release from ${_kv_latest_url}."
      return 1
    fi
  else
    _kv_err "Neither 'curl' nor 'wget' was found in PATH."
    return 1
  fi

  case "${_kv_final_url}" in
    */releases/tag/*)
      _kv_tag="${_kv_final_url##*/releases/tag/}"
      _kv_tag="${_kv_tag%%[?#]*}"
      _kv_tag="${_kv_tag%/}"
      ;;
    *)
      _kv_err "Could not parse release tag from redirect URL: ${_kv_final_url}"
      _kv_err "Try specifying a version explicitly with KVIST_VERSION=v0.3.0."
      return 1
      ;;
  esac

  kvist_normalize_version "${_kv_tag}"
}

kvist_sha256_file() {
  _kv_file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "${_kv_file}" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "${_kv_file}" | awk '{print tolower($1)}'
  elif command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha256 "${_kv_file}" | awk '{print tolower($NF)}'
  else
    _kv_err "No SHA-256 tool found (need sha256sum, shasum, or openssl)."
    return 1
  fi
}

kvist_lookup_checksum() {
  _kv_sums_file="$1"
  _kv_asset="$2"
  _kv_found=""

  while IFS= read -r _kv_line || [ -n "${_kv_line}" ]; do
    _kv_line=$(printf '%s' "${_kv_line}" | tr -d '\r')
    case "${_kv_line}" in
      ""|\#*) continue ;;
    esac

    _kv_hash=$(printf '%s' "${_kv_line}" | awk '{print tolower($1)}')
    _kv_name=$(printf '%s' "${_kv_line}" | sed 's/^[^[:space:]]*[[:space:]]*//')
    _kv_name="${_kv_name#\*}"
    _kv_name="${_kv_name#./}"

    if [ "${_kv_name}" = "${_kv_asset}" ]; then
      _kv_found="${_kv_hash}"
      break
    fi
  done < "${_kv_sums_file}"

  if [ -z "${_kv_found}" ]; then
    _kv_err "Checksum entry for '${_kv_asset}' not found in SHA256SUMS.txt."
    return 1
  fi

  case "${_kv_found}" in
    *[!0-9a-f]*)
      _kv_err "Malformed SHA-256 checksum for '${_kv_asset}': '${_kv_found}'."
      return 1
      ;;
  esac
  if [ "${#_kv_found}" -ne 64 ]; then
    _kv_err "Malformed SHA-256 checksum length for '${_kv_asset}': '${_kv_found}'."
    return 1
  fi

  printf '%s\n' "${_kv_found}"
}

kvist_verify_checksum() {
  _kv_sums_file="$1"
  _kv_asset="$2"
  _kv_file_path="$3"

  _kv_expected=$(kvist_lookup_checksum "${_kv_sums_file}" "${_kv_asset}") || return 1
  _kv_actual=$(kvist_sha256_file "${_kv_file_path}") || return 1

  if [ "${_kv_actual}" != "${_kv_expected}" ]; then
    _kv_err "SHA-256 checksum mismatch for ${_kv_asset}!"
    _kv_err "  expected: ${_kv_expected}"
    _kv_err "  actual:   ${_kv_actual}"
    return 1
  fi
}

kvist_install_binary() {
  _kv_bin="$1"
  _kv_target="$2"
  _kv_base_url="$3"
  _kv_sums_file="$4"
  _kv_install_dir="$5"

  _kv_asset="${_kv_bin}-${_kv_target}.tar.gz"
  _kv_archive="${_kv_tmp_dir}/${_kv_asset}"
  _kv_extract_dir="${_kv_tmp_dir}/extract-${_kv_bin}"

  _kv_log "Downloading ${_kv_asset}..."
  kvist_download "${_kv_base_url}/${_kv_asset}" "${_kv_archive}" || {
    _kv_err "Failed to download ${_kv_base_url}/${_kv_asset}."
    return 1
  }

  _kv_log "Verifying SHA-256 checksum for ${_kv_asset}..."
  kvist_verify_checksum "${_kv_sums_file}" "${_kv_asset}" "${_kv_archive}" || return 1

  mkdir -p "${_kv_extract_dir}"
  tar -xzf "${_kv_archive}" -C "${_kv_extract_dir}" || {
    _kv_err "Failed to extract ${_kv_asset}."
    return 1
  }

  _kv_src=""
  if [ -f "${_kv_extract_dir}/${_kv_bin}-${_kv_target}" ] && [ ! -L "${_kv_extract_dir}/${_kv_bin}-${_kv_target}" ]; then
    _kv_src="${_kv_extract_dir}/${_kv_bin}-${_kv_target}"
  elif [ -f "${_kv_extract_dir}/${_kv_bin}" ] && [ ! -L "${_kv_extract_dir}/${_kv_bin}" ]; then
    _kv_src="${_kv_extract_dir}/${_kv_bin}"
  else
    _kv_err "Archive ${_kv_asset} did not contain expected binary '${_kv_bin}-${_kv_target}'."
    return 1
  fi

  mkdir -p "${_kv_install_dir}"
  _kv_stage_file=$(mktemp "${_kv_install_dir}/.${_kv_bin}.tmp.XXXXXX")
  cp "${_kv_src}" "${_kv_stage_file}"
  chmod 0755 "${_kv_stage_file}"
  mv -f "${_kv_stage_file}" "${_kv_install_dir}/${_kv_bin}"
  _kv_stage_file=""

  _kv_log "Installed ${_kv_bin} to ${_kv_install_dir}/${_kv_bin}"
}

kvist_path_hint() {
  _kv_dir="${1%/}"
  case ":${PATH:-}:" in
    *":${_kv_dir}:"*|*":${_kv_dir}/:"*)
      return 0
      ;;
  esac

  _kv_log ""
  _kv_log "Note: ${_kv_dir} is not in your PATH. Add it with:"
  _kv_log "  export PATH=\"${_kv_dir}:\$PATH\""
}

kvist_main() {
  _kv_version="${KVIST_VERSION:-}"
  _kv_install_dir="${KVIST_INSTALL_DIR:-${HOME:-}/.local/bin}"
  _kv_binaries="${KVIST_BINARIES:-kvistdb}"
  _kv_repo="${KVIST_REPO:-elitan/kvist}"
  _kv_base_url="${KVIST_BASE_URL:-}"

  while [ "$#" -gt 0 ]; do
    case "$1" in
      --version)
        [ "$#" -ge 2 ] || _kv_die "--version requires a value"
        _kv_version="$2"
        shift 2
        ;;
      --version=*)
        _kv_version="${1#--version=}"
        shift
        ;;
      --install-dir)
        [ "$#" -ge 2 ] || _kv_die "--install-dir requires a value"
        _kv_install_dir="$2"
        shift 2
        ;;
      --install-dir=*)
        _kv_install_dir="${1#--install-dir=}"
        shift
        ;;
      --binary)
        [ "$#" -ge 2 ] || _kv_die "--binary requires a value"
        _kv_binaries="$2"
        shift 2
        ;;
      --binary=*)
        _kv_binaries="${1#--binary=}"
        shift
        ;;
      --with-server|--all)
        _kv_binaries="kvistdb kvist"
        shift
        ;;
      -h|--help)
        _kv_usage
        exit 0
        ;;
      *)
        _kv_die "Unknown option: $1 (run with --help for usage)"
        ;;
    esac
  done

  if [ -z "${_kv_install_dir}" ] || [ "${_kv_install_dir}" = "/.local/bin" ]; then
    _kv_die "Cannot determine install directory (HOME is unset). Set KVIST_INSTALL_DIR or --install-dir."
  fi

  command -v tar >/dev/null 2>&1 || _kv_die "'tar' is required but was not found in PATH."

  _kv_target=$(kvist_detect_target) || exit 1
  _kv_binaries=$(kvist_normalize_binaries "${_kv_binaries}") || exit 1

  if [ -n "${_kv_base_url}" ]; then
    _kv_base_url="${_kv_base_url%/}"
  else
    kvist_validate_repo "${_kv_repo}" || exit 1
    _kv_tag=$(kvist_normalize_version "${_kv_version}") || exit 1
    if [ -z "${_kv_tag}" ]; then
      _kv_log "Resolving latest Kvist release..."
      _kv_tag=$(kvist_resolve_latest_tag "${_kv_repo}") || exit 1
    fi
    _kv_base_url="https://github.com/${_kv_repo}/releases/download/${_kv_tag}"
    _kv_log "Installing Kvist ${_kv_tag} (${_kv_target})..."
  fi

  trap '_kv_cleanup' EXIT
  trap '_kv_cleanup; exit 130' INT
  trap '_kv_cleanup; exit 143' TERM
  _kv_tmp_dir=$(mktemp -d 2>/dev/null || mktemp -d -t kvist-install)

  _kv_sums_file="${_kv_tmp_dir}/SHA256SUMS.txt"
  _kv_log "Downloading SHA256SUMS.txt..."
  kvist_download "${_kv_base_url}/SHA256SUMS.txt" "${_kv_sums_file}" || {
    _kv_die "Failed to download ${_kv_base_url}/SHA256SUMS.txt."
  }

  for _kv_bin in ${_kv_binaries}; do
    kvist_install_binary "${_kv_bin}" "${_kv_target}" "${_kv_base_url}" "${_kv_sums_file}" "${_kv_install_dir}" || exit 1
  done

  kvist_path_hint "${_kv_install_dir}"
  _kv_log ""
  case " ${_kv_binaries} " in
    *" kvistdb "*)
      _kv_log "Done! Start KvistDB with:"
      _kv_log "  kvistdb --listen 127.0.0.1:5433"
      ;;
    *)
      _kv_log "Done! Start Kvist with:"
      _kv_log "  kvist"
      ;;
  esac
}

if [ "${KVIST_INSTALL_LIB_ONLY:-0}" != "1" ]; then
  kvist_main "$@"
fi

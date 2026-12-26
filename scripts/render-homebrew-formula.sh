#!/bin/sh
# Render a Homebrew Formula (Formula/kvist.rb) from a release tag and SHA256SUMS.txt.
#
# Usage:
#   scripts/render-homebrew-formula.sh <version-or-tag> <path-to-SHA256SUMS.txt> [owner/repo]

set -eu

if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
  printf 'usage: %s <version-or-tag> <SHA256SUMS.txt> [owner/repo]\n' "$0" >&2
  exit 2
fi

RAW_VERSION="$1"
SUMS_FILE="$2"
REPO="${3:-elitan/kvist}"

if [ ! -f "${SUMS_FILE}" ]; then
  printf 'error: checksum file not found: %s\n' "${SUMS_FILE}" >&2
  exit 1
fi

VERSION="${RAW_VERSION#v}"
case "${VERSION}" in
  ""|*..*|*/*|*\\*|*[!A-Za-z0-9._+-]*)
    printf 'error: invalid version: %s\n' "${RAW_VERSION}" >&2
    exit 1
    ;;
esac

case "${REPO}" in
  ""|*..*|/*|*/|*/*/*|*[!A-Za-z0-9._/-]*)
    printf 'error: invalid repo: %s\n' "${REPO}" >&2
    exit 1
    ;;
  */*) ;;
  *)
    printf 'error: invalid repo: %s\n' "${REPO}" >&2
    exit 1
    ;;
esac

TAG="v${VERSION}"

lookup_sha() {
  _asset="$1"
  _found=""
  while IFS= read -r _line || [ -n "${_line}" ]; do
    _line=$(printf '%s' "${_line}" | tr -d '\r')
    case "${_line}" in
      ""|\#*) continue ;;
    esac
    _hash=$(printf '%s' "${_line}" | awk '{print tolower($1)}')
    _name=$(printf '%s' "${_line}" | sed 's/^[^[:space:]]*[[:space:]]*//')
    _name="${_name#\*}"
    _name="${_name#./}"
    if [ "${_name}" = "${_asset}" ]; then
      _found="${_hash}"
      break
    fi
  done < "${SUMS_FILE}"

  if [ -z "${_found}" ]; then
    printf 'error: missing checksum for %s in %s\n' "${_asset}" "${SUMS_FILE}" >&2
    exit 1
  fi
  case "${_found}" in
    *[!0-9a-f]*)
      printf 'error: malformed checksum for %s: %s\n' "${_asset}" "${_found}" >&2
      exit 1
      ;;
  esac
  if [ "${#_found}" -ne 64 ]; then
    printf 'error: malformed checksum length for %s: %s\n' "${_asset}" "${_found}" >&2
    exit 1
  fi
  printf '%s\n' "${_found}"
}

SHA_KVISTDB_MACOS_ARM64=$(lookup_sha "kvistdb-macos-aarch64.tar.gz")
SHA_KVIST_MACOS_ARM64=$(lookup_sha "kvist-macos-aarch64.tar.gz")
SHA_KVISTDB_LINUX_ARM64=$(lookup_sha "kvistdb-linux-aarch64.tar.gz")
SHA_KVIST_LINUX_ARM64=$(lookup_sha "kvist-linux-aarch64.tar.gz")
SHA_KVISTDB_LINUX_X64=$(lookup_sha "kvistdb-linux-x86_64.tar.gz")
SHA_KVIST_LINUX_X64=$(lookup_sha "kvist-linux-x86_64.tar.gz")

cat <<EOF
# typed: false
# frozen_string_literal: true

class Kvist < Formula
  desc "Postgres-compatible database that branches instantly"
  homepage "https://github.com/${REPO}"
  version "${VERSION}"
  license "MIT"

  on_macos do
    depends_on arch: :arm64

    url "https://github.com/${REPO}/releases/download/${TAG}/kvistdb-macos-aarch64.tar.gz"
    sha256 "${SHA_KVISTDB_MACOS_ARM64}"

    resource "kvist" do
      url "https://github.com/${REPO}/releases/download/${TAG}/kvist-macos-aarch64.tar.gz"
      sha256 "${SHA_KVIST_MACOS_ARM64}"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/${REPO}/releases/download/${TAG}/kvistdb-linux-aarch64.tar.gz"
      sha256 "${SHA_KVISTDB_LINUX_ARM64}"

      resource "kvist" do
        url "https://github.com/${REPO}/releases/download/${TAG}/kvist-linux-aarch64.tar.gz"
        sha256 "${SHA_KVIST_LINUX_ARM64}"
      end
    end

    on_intel do
      url "https://github.com/${REPO}/releases/download/${TAG}/kvistdb-linux-x86_64.tar.gz"
      sha256 "${SHA_KVISTDB_LINUX_X64}"

      resource "kvist" do
        url "https://github.com/${REPO}/releases/download/${TAG}/kvist-linux-x86_64.tar.gz"
        sha256 "${SHA_KVIST_LINUX_X64}"
      end
    end
  end

  def install
    suffix = if OS.mac?
      "macos-aarch64"
    elsif Hardware::CPU.arm?
      "linux-aarch64"
    else
      "linux-x86_64"
    end

    bin.install "kvistdb-#{suffix}" => "kvistdb"
    resource("kvist").stage do
      bin.install "kvist-#{suffix}" => "kvist"
    end
  end

  test do
    assert_match "Kvist:", shell_output("#{bin}/kvistdb --help")
  end
end
EOF

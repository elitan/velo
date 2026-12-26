# typed: false
# frozen_string_literal: true

# Homebrew formula template for Kvist (installs both `kvistdb` and `kvist`).
#
# On every tagged release (`v*`), `.github/workflows/release.yml` runs
# `scripts/render-homebrew-formula.sh` against the release's `SHA256SUMS.txt`
# and uploads a ready-to-use `kvist.rb` asset with exact URLs and checksums.
# Copy that generated `kvist.rb` into `Formula/kvist.rb` in your Homebrew tap
# (e.g. `elitan/homebrew-tap`).

class Kvist < Formula
  desc "Postgres-compatible database that branches instantly"
  homepage "https://github.com/elitan/kvist"
  version "0.3.0"
  license "MIT"

  on_macos do
    depends_on arch: :arm64

    url "https://github.com/elitan/kvist/releases/download/v0.3.0/kvistdb-macos-aarch64.tar.gz"
    sha256 "REPLACE_WITH_SHA256_FOR_KVISTDB_MACOS_AARCH64"

    resource "kvist" do
      url "https://github.com/elitan/kvist/releases/download/v0.3.0/kvist-macos-aarch64.tar.gz"
      sha256 "REPLACE_WITH_SHA256_FOR_KVIST_MACOS_AARCH64"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/elitan/kvist/releases/download/v0.3.0/kvistdb-linux-aarch64.tar.gz"
      sha256 "REPLACE_WITH_SHA256_FOR_KVISTDB_LINUX_AARCH64"

      resource "kvist" do
        url "https://github.com/elitan/kvist/releases/download/v0.3.0/kvist-linux-aarch64.tar.gz"
        sha256 "REPLACE_WITH_SHA256_FOR_KVIST_LINUX_AARCH64"
      end
    end

    on_intel do
      url "https://github.com/elitan/kvist/releases/download/v0.3.0/kvistdb-linux-x86_64.tar.gz"
      sha256 "REPLACE_WITH_SHA256_FOR_KVISTDB_LINUX_X86_64"

      resource "kvist" do
        url "https://github.com/elitan/kvist/releases/download/v0.3.0/kvist-linux-x86_64.tar.gz"
        sha256 "REPLACE_WITH_SHA256_FOR_KVIST_LINUX_X86_64"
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

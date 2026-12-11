#!/usr/bin/env bash
# Print the Homebrew formula for a mac-doctor release.
#
#   packaging/homebrew/formula.sh VERSION DIR > mac-doctor.rb
#
# VERSION is the release version without the leading v (0.1.0-alpha.1). DIR
# holds the release archives' checksum files,
# mac-doctor-vVERSION-TARGET.tar.gz.sha256, as the release workflow uploads them.
set -euo pipefail

version=${1:?usage: formula.sh VERSION DIR}
dir=${2:?usage: formula.sh VERSION DIR}
repo=${MAC_DOCTOR_REPO:-${GITHUB_REPOSITORY:-wutiphong/macdoctor}}
# Where the archives are; the release workflow points this at a local folder
# (file://...) to install the formula before anything is published.
base=${MAC_DOCTOR_BASE_URL:-https://github.com/$repo/releases/download/v$version}

targets=(aarch64-apple-darwin x86_64-apple-darwin)

# Check every checksum first: an exit inside $(...) below would only leave
# the subshell, and the formula would be printed with an empty sha256.
missing=0
for t in "${targets[@]}"; do
  f="$dir/mac-doctor-v$version-$t.tar.gz.sha256"
  [[ -s $f ]] || { echo "missing $f" >&2; missing=1; }
done
((missing == 0)) || exit 1

sha() {
  cut -d' ' -f1 "$dir/mac-doctor-v$version-$1.tar.gz.sha256"
}

url() {
  echo "$base/mac-doctor-v$version-$1.tar.gz"
}

cat <<FORMULA
class MacDoctor < Formula
  desc "Terminal system doctor for macOS: cleanup, processes, startup items, health"
  homepage "https://github.com/$repo"
  license "MIT"

  depends_on :macos

  # brew audit allows url / sha256 under on_arm / on_intel only inside on_macos
  on_macos do
    on_arm do
      url "$(url aarch64-apple-darwin)"
      sha256 "$(sha aarch64-apple-darwin)"
    end
    on_intel do
      url "$(url x86_64-apple-darwin)"
      sha256 "$(sha x86_64-apple-darwin)"
    end
  end

  def install
    bin.install "mac-doctor"
  end

  test do
    assert_match "mac-doctor #{version}", shell_output("#{bin}/mac-doctor --version")
  end
end
FORMULA

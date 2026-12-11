#!/usr/bin/env bash
# Print a release's notes as Markdown: the commits on main since the previous
# tag, grouped as fixes and the rest.
#
#   packaging/release-notes.sh v0.1.0-alpha.2 [v0.1.0-alpha.1]
#
# Changes land on main as fast-forward merges of one or a few commits, each
# with a subject that says what it does ("Add Network tab: ...",
# "Fix size walks ..."), so every non-merge commit is one line of the notes.
# Merge commits, version bumps ("Release v...") and CI-only changes
# ("ci: ...") are left out. Works with macOS's bash 3.2.
set -euo pipefail

tag=${1:?usage: release-notes.sh TAG [PREVIOUS_TAG]}
git rev-parse -q --verify "$tag^{commit}" >/dev/null || { echo "release-notes.sh: unknown ref $tag" >&2; exit 1; }
if [ -n "${2:-}" ]; then
  git rev-parse -q --verify "$2^{commit}" >/dev/null || { echo "release-notes.sh: unknown ref $2" >&2; exit 1; }
fi
# A stable release tag is compared with the previous stable one, so its notes
# cover every pre-release in between. Anything else (a pre-release tag, or
# HEAD to preview the next release) with the nearest tag.
prev=${2:-}
if [ -z "$prev" ]; then
  if git rev-parse -q --verify "refs/tags/$tag" >/dev/null && [[ $tag != *-* ]]; then
    prev=$(git describe --tags --abbrev=0 --exclude '*-*' "$tag^" 2>/dev/null || true)
  else
    prev=$(git describe --tags --abbrev=0 "$tag^" 2>/dev/null || true)
  fi
fi
repo=${GITHUB_REPOSITORY:-wutiphong/mac-doctor}
range=${prev:+$prev..}$tag

new=""
fixes=""
while IFS= read -r subject; do
  case "$subject" in
    "Release v"* | "Merge "* | ci:* | "ci("*) continue ;;
    Fix* | fix*) fixes="$fixes- $subject"$'\n' ;;
    *) new="$new- $subject"$'\n' ;;
  esac
done < <(git log --no-merges --reverse --format='%s' "$range")

if [ -z "$new" ] && [ -z "$fixes" ]; then
  printf 'No changes since %s.\n\n' "${prev:-the start}"
fi
if [ -n "$new" ]; then
  printf '### Changes\n\n%s\n' "$new"
fi
if [ -n "$fixes" ]; then
  printf '### Fixes\n\n%s\n' "$fixes"
fi
printf 'Install with `brew install wutiphong/tap/mac-doctor`, upgrade with `brew upgrade mac-doctor`, or download an archive below.\n'
if [ -n "$prev" ]; then
  printf '\n**Full changelog**: https://github.com/%s/compare/%s...%s\n' "$repo" "$prev" "$tag"
fi

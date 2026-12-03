#!/usr/bin/env bash
# Check the Native Server that `dw server:start-dev` embeds against the
# published Native releases.
#
# - The release named in rust/Cargo.toml ([package.metadata.native-server])
#   must be a published durable-workflow/server release whose tag points at
#   the commit every durable-workflow/server source in Cargo.toml pins.
#   (tests/native_server_pin.rs checks the manifest and lock offline.)
# - The pin must not be a minor release behind the latest published Native
#   release. With --require-current-minor that fails (releases);
#   otherwise it is reported as a warning so unrelated pull requests are not
#   blocked by a new Native release. release-rust.yml's preflight runs the
#   strict form on the release commit's manifest before anything is built.
#
# Needs git, and gh with GH_TOKEN for the GitHub releases API. Each network
# read is retried, so a transient failure does not fail the check.
set -euo pipefail

strict=false
manifest=rust/Cargo.toml
while [ "$#" -gt 0 ]; do
  case "$1" in
    --require-current-minor) strict=true ;;
    --manifest) manifest="$2"; shift ;;
    *) echo "usage: $0 [--require-current-minor] [--manifest rust/Cargo.toml]" >&2; exit 2 ;;
  esac
  shift
done

server_repo=durable-workflow/server
server_url="https://github.com/$server_repo"

fail() {
  echo "::error::$*"
  exit 1
}

retry() {
  local attempt
  for attempt in 1 2 3 4; do
    if "$@"; then
      return 0
    fi
    [ "$attempt" -lt 4 ] && sleep $((attempt * 10))
  done
  return 1
}

release="$(awk '
  /^\[/ { section = ($0 == "[package.metadata.native-server]") }
  section && /^release = "/ { gsub(/^release = "|"$/, ""); print; exit }
' "$manifest")"
printf '%s\n' "$release" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' ||
  fail "$manifest must name the embedded Native release in [package.metadata.native-server] release"

revs="$(grep -F "git = \"$server_url\"" "$manifest" |
  sed -n 's/.*rev = "\([^"]*\)".*/\1/p' | sort -u)"
[ "$(printf '%s\n' "$revs" | grep -c .)" = 1 ] ||
  fail "every $server_repo source in $manifest must pin the same rev; found: $(echo $revs)"
rev="$revs"
printf '%s\n' "$rev" | grep -Eq '^[0-9a-f]{40}$' || fail "pin a full commit SHA, not $rev"

# The tag's commit, peeled through an annotated tag.
tag_refs() {
  git ls-remote --tags "$server_url" "refs/tags/$release" "refs/tags/$release^{}" > "$refs_file"
}
refs_file="$(mktemp)"
trap 'rm -f "$refs_file"' EXIT
retry tag_refs || fail "cannot read the $release tag from $server_url"
tagged="$(awk -v ref="refs/tags/$release^{}" '$2 == ref { print $1 }' "$refs_file")"
[ -n "$tagged" ] || tagged="$(awk -v ref="refs/tags/$release" '$2 == ref { print $1 }' "$refs_file")"
[ -n "$tagged" ] || fail "Native $release is not a tag of $server_repo"
[ "$tagged" = "$rev" ] ||
  fail "Native $release is tagged at $tagged, but $manifest pins $rev"

published() {
  gh api "repos/$server_repo/releases/tags/$release" --jq '[.draft, .prerelease] | @tsv' > "$refs_file"
}
retry published || fail "Native $release has no GitHub release"
[ "$(cat "$refs_file")" = "$(printf 'false\tfalse')" ] ||
  fail "Native $release is a draft or prerelease, not a published stable release"

latest_release() {
  gh api "repos/$server_repo/releases/latest" --jq '.tag_name' > "$refs_file"
}
retry latest_release || fail "cannot read the latest $server_repo release"
latest="$(cat "$refs_file")"
printf '%s\n' "$latest" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' ||
  fail "unexpected latest Native release tag: $latest"

echo "Embedded Native Server $release at $rev; latest published Native release is $latest."

IFS=. read -r pin_major pin_minor pin_patch <<< "$release"
IFS=. read -r new_major new_minor new_patch <<< "$latest"
if [ "$new_major" -gt "$pin_major" ] ||
    { [ "$new_major" -eq "$pin_major" ] && [ "$new_minor" -gt "$pin_minor" ]; }; then
  message="The embedded Native Server $release is behind the latest Native minor release $latest. Pin $latest's tag commit in rust/Cargo.toml (every $server_repo rev and [package.metadata.native-server] release) and update Cargo.lock."
  if [ "$strict" = true ]; then
    fail "$message"
  fi
  echo "::warning::$message"
elif [ "$new_major" -eq "$pin_major" ] && [ "$new_minor" -eq "$pin_minor" ] && [ "$new_patch" -gt "$pin_patch" ]; then
  echo "::warning::Native $latest is out; the embedded Native Server is $release."
fi

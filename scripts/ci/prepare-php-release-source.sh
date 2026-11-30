#!/usr/bin/env bash
set -euo pipefail
umask 077

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
commit="${1:?Pass the exact release package commit}"
[[ "$#" == 1 && "$commit" =~ ^[0-9a-f]{40}$ ]]
[[ "$(git -C "$root" rev-parse --verify "$commit^{commit}")" == "$commit" ]]

directory="$(mktemp -d "${RUNNER_TEMP:?}/cli-php-release.XXXXXXXX")"
git -C "$root" worktree add --quiet --detach "$directory" "$commit"
[[ "$(git -C "$directory" rev-parse HEAD)" = "$commit" ]]
epoch="$(git -C "$directory" log -1 --format=%ct)"
[[ "$epoch" =~ ^[0-9]+$ ]]

for path in vendor build; do
    [[ ! -L "$directory/$path" ]]
    mkdir -p "$directory/$path"
done
generated="$directory/src/GeneratedBuildInfo.php"
[[ ! -L "$generated" && "$(realpath -e "$directory/src")" == "$directory/src" ]]
if [[ ! -e "$generated" ]]; then (set -o noclobber; : > "$generated"); fi
[[ -f "$generated" && -O "$generated" && -n "$(find "$generated" -prune -type f -links 1)" ]]
{
    printf 'CLI_PHP_RELEASE_SOURCE=%s\n' "$directory"
    printf 'SOURCE_DATE_EPOCH=%s\n' "$epoch"
} >> "${GITHUB_ENV:?}"
printf 'directory=%s\n' "$directory" >> "${GITHUB_OUTPUT:?}"

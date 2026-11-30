#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
binary="${1:?Pass the packaged Linux executable}"
prefix="${CLI_PHP_CI_CONTAINER_PREFIX:-cli-launcher-qualification}"
[[ "$prefix" =~ ^[a-z0-9][a-z0-9-]*$ && "$#" == 1 ]]
case "$(docker info --format '{{.OSType}}/{{.Architecture}}')" in
    linux/x86_64|linux/amd64) platform=linux/amd64; expected=dw-linux-x86_64 ;;
    linux/aarch64|linux/arm64) platform=linux/arm64; expected=dw-linux-aarch64 ;;
    *) exit 2 ;;
esac
[[ "$binary" == "$root/build/$expected" && "$(realpath -e -- "$binary")" == "$binary" && -x "$binary" ]]
[[ "$(realpath -e -- "$root/vendor")" == "$root/vendor" && -f "$root/vendor/autoload.php" ]]

image="cli-launcher-qualification:${GITHUB_RUN_ID:-local}-${GITHUB_RUN_ATTEMPT:-1}-${expected#dw-}"
docker build --platform "$platform" --network none --tag "$image" - < "$root/docker/php-ci/Dockerfile.launcher-qualification"
runtime="$(docker image inspect --format '{{.Id}}' "$image")"
[[ "$runtime" =~ ^sha256:[0-9a-f]{64}$ ]]
docker run --rm --init --pull never --platform "$platform" --network none --read-only \
    --name "$prefix-signals-$BASHPID" --cpus 2 --memory 512m --pids-limit 128 \
    --cap-drop ALL --security-opt no-new-privileges --user "$(id -u):$(id -g)" \
    --tmpfs /tmp:rw,exec,nosuid,nodev,size=64m --env TMPDIR=/tmp --workdir "$root" \
    --mount "type=bind,src=$binary,dst=$binary,readonly" \
    --mount "type=bind,src=$root/vendor,dst=$root/vendor,readonly" \
    --mount "type=bind,src=$root/scripts/ci/test-start-dev-signals.php,dst=$root/scripts/ci/test-start-dev-signals.php,readonly" \
    --mount "type=bind,src=$root/tests/Support/StartDevSignalFixture.php,dst=$root/tests/Support/StartDevSignalFixture.php,readonly" \
    "$runtime" php "$root/scripts/ci/test-start-dev-signals.php" "$binary"

#!/usr/bin/env bash
# Run the live tests of an SDK against `dw server:start-dev`.
#
#   scripts/ci/sdk-live-tests.sh go|php|python|rust|typescript DW WORKDIR [CHECKOUT]
#
# The tests are the ones in the SDK's repository at its commit in sdk-commits,
# unchanged. Left out are only tests that need another kind of Server, each with its
# reason below. CHECKOUT is the SDK with its packages installed, which PHP needs. With
# SDK_PHP_CI_IMAGE, which sdk-php's setup-php-container.sh sets, PHP runs in that image.
set -euo pipefail

sdk="$1" dw="$2" work="$3"
port=8080
token=test-token
checkout="${4:-$work/sdk}"
version="$(sed -n 's/^release = "\(.*\)"$/\1/p' Cargo.toml)"
mkdir -p "$work"
if [ ! -d "$checkout" ]; then
  git init --quiet "$checkout"
  git -C "$checkout" fetch --quiet --depth 1 "https://github.com/durable-workflow/sdk-$sdk" \
    "$(sed -n "s/^$sdk //p" scripts/ci/sdk-commits)"
  git -C "$checkout" checkout --quiet FETCH_HEAD
fi
echo "sdk-$sdk $(git -C "$checkout" rev-parse HEAD) against $("$dw" --version)"

export DURABLE_WORKFLOW_SERVER_URL="http://127.0.0.1:$port" DURABLE_WORKFLOW_AUTH_TOKEN="$token"

start_server() {
  printf '%s\n' "$token" > "$work/token"
  chmod 600 "$work/token"
  # SQLITE_TMPDIR: on a busy disk, SQLite's temporary files stop all writes for
  # seconds (durable-workflow/server#2102), and a test runs out of time.
  env -u DURABLE_WORKFLOW_SERVER_URL -u DURABLE_WORKFLOW_AUTH_TOKEN SQLITE_TMPDIR=/dev/shm "$@" \
    "$dw" server:start-dev --port="$port" --data-dir="$work/data" --token-file="$work/token" \
    > "$work/server.log" 2>&1 &
  server=$!
  trap 'kill "$server" 2>/dev/null || true; grep transition_queue_timeout "$work/server.log" || true; tail -n 60 "$work/server.log"' EXIT
  for _ in $(seq 1 60); do
    if curl --fail --silent "$DURABLE_WORKFLOW_SERVER_URL/api/ready" > /dev/null; then return; fi
    sleep 1
  done
  echo "dw server:start-dev did not become ready" >&2
  return 1
}

cd "$checkout"
case "$sdk" in
  go)
    # The tests start the development server themselves, from a pinned release
    # of dw. Put this build in its place.
    folder="$HOME/.cache/durable-workflow/sdk-go/cli/$(sed -n 's/^const cliVersion = "\(.*\)"$/\1/p' workflowtest/download.go)"
    mkdir -p "$folder"
    cp "$dw" "$folder/dw-linux-x86_64"
    sed -i -E "s|(\"linux/amd64\": +\{\"dw-linux-x86_64\", )[0-9]+, \"[0-9a-f]+\"|\1$(stat -c %s "$dw"), \"$(sha256sum "$dw" | cut -d ' ' -f 1)\"|" workflowtest/download.go
    git diff --stat
    export GOTOOLCHAIN=auto
    start_server
    DW_TEST_SERVER_URL="$DURABLE_WORKFLOW_SERVER_URL" DW_TEST_SERVER_TOKEN="$token" \
      go test -count=1 -v -run '^TestPublishedServer' ./worker
    cd workflowtest
    DW_TEST_DEV_SERVER=1 go test -count=1 -v ./...
    ;;
  php)
    # The settings are those of scripts/ci/live-tests.sh in sdk-php. Left out is
    # NativeTimeoutCleanupHistoryBudgetTest, which needs a Server with small limits
    # for the history.
    # StagedPatchTest needs a Server with DW_WORKFLOW_TURN_ENROLLMENT, which is off
    # by default. sdk-php runs both with such Servers.
    start_server DW_WORKFLOW_TASK_TIMEOUT=10
    mkdir -p "$work/payloads"
    export DURABLE_WORKFLOW_EXTERNAL_PAYLOAD_ROOT="$work/payloads"
    for name in RUNTIME SERVER SCOPED_ABANDON SCOPES SCOPE_WAITS SELECTION_PAIRS SESSION_CAPABILITIES TIMEOUT_CLEANUP; do
      export "DURABLE_WORKFLOW_${name}_URL=$DURABLE_WORKFLOW_SERVER_URL"
    done
    for name in AUTH CLIENT WORKER; do
      export "DURABLE_WORKFLOW_${name}_TOKEN=$token"
    done
    for name in ACTIVITY_FAILURE CHILD_POLICY CONTINUATION_V2 COOPERATIVE EXTERNAL_PAYLOAD; do
      export "DURABLE_WORKFLOW_${name}_QUALIFICATION=1"
    done
    php=(php)
    if [ -n "${SDK_PHP_CI_IMAGE:-}" ]; then
      env | grep '^DURABLE_WORKFLOW_' > "$work/env"
      php=(docker run --rm --init --network host --memory 4g --user "$(id -u):$(id -g)" --env HOME=/tmp
        --env-file "$work/env" --volume "$PWD:$PWD" --volume "$work:$work" --workdir "$PWD" "$SDK_PHP_CI_IMAGE" php)
    fi
    "${php[@]}" vendor/bin/phpunit --testdox --display-skipped \
      --exclude-filter 'NativeTimeoutCleanupHistoryBudgetTest|StagedPatchTest' tests/Integration
    ;;
  python)
    python -m venv "$work/venv"
    "$work/venv/bin/pip" install --quiet -e '.[dev]'
    start_server DW_WORKFLOW_TASK_TIMEOUT=10
    DW_CLI_BIN="$dw" "$work/venv/bin/pytest" tests/integration/ -v -rs
    ;;
  rust)
    DW="$dw" SERVER_VERSION="$version" scripts/ci/live-tests.sh
    ;;
  typescript)
    npm ci --ignore-scripts --no-audit --no-fund
    start_server
    DW_SERVER_URL="$DURABLE_WORKFLOW_SERVER_URL" DW_SERVER_TOKEN="$token" npm run test:integration
    ;;
  *)
    echo "unknown SDK: $sdk" >&2
    exit 2
    ;;
esac

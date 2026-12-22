#!/usr/bin/env bash
# Run the live tests of a released SDK against `dw server:start-dev`.
#
#   scripts/ci/sdk-live-tests.sh go|php|python|rust|typescript TAG DW WORKDIR [CHECKOUT]
#
# The tests are the ones in the SDK's repository at TAG, unchanged. Left out are
# only tests that need another kind of Server, each with its reason below.
# CHECKOUT is the SDK at TAG with its packages installed, which PHP needs.
set -euo pipefail

sdk="$1" tag="$2" dw="$3" work="$4"
port=8080
token=test-token
checkout="${5:-$work/sdk}"
root="$PWD"
mkdir -p "$work"
if [ ! -d "$checkout" ]; then
  git clone --quiet --depth 1 --branch "$tag" "https://github.com/durable-workflow/sdk-$sdk" "$checkout"
fi
echo "sdk-$sdk $tag against $("$dw" --version)"

export DURABLE_WORKFLOW_SERVER_URL="http://127.0.0.1:$port" DURABLE_WORKFLOW_AUTH_TOKEN="$token"

start_server() {
  printf '%s\n' "$token" > "$work/token"
  chmod 600 "$work/token"
  env -u DURABLE_WORKFLOW_SERVER_URL -u DURABLE_WORKFLOW_AUTH_TOKEN "$@" \
    "$dw" server:start-dev --port="$port" --data-dir="$work/data" --token-file="$work/token" \
    > "$work/server.log" 2>&1 &
  server=$!
  trap 'kill "$server" 2>/dev/null || true; tail -n 60 "$work/server.log"' EXIT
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
    start_server DW_WORKFLOW_TASK_TIMEOUT=10
    export DURABLE_WORKFLOW_RUNTIME_URL="$DURABLE_WORKFLOW_SERVER_URL"
    export DURABLE_WORKFLOW_SESSION_CAPABILITIES_URL="$DURABLE_WORKFLOW_SERVER_URL"
    export DURABLE_WORKFLOW_COOPERATIVE_QUALIFICATION=1 DURABLE_WORKFLOW_CHILD_POLICY_QUALIFICATION=1 \
      DURABLE_WORKFLOW_CONTINUATION_V2_QUALIFICATION=1 DURABLE_WORKFLOW_CONDITION_CLOCK_QUALIFICATION=1
    vendor/bin/phpunit --testdox --display-skipped tests/Integration
    ;;
  python)
    python -m venv "$work/venv"
    "$work/venv/bin/pip" install --quiet -e '.[dev]'
    start_server DW_WORKFLOW_TASK_TIMEOUT=10
    "$work/venv/bin/pytest" tests/integration/ -v -rs
    ;;
  rust)
    start_server
    export DURABLE_WORKFLOW_LOCAL_ISOLATED=1 DURABLE_WORKFLOW_SESSION_ISOLATED=1 \
      DURABLE_WORKFLOW_STICKY_ISOLATED=1 DURABLE_WORKFLOW_CAPACITY_ISOLATED=1
    DURABLE_WORKFLOW_EXPECT_SERVER_VERSION="$(sed -n 's/^release = "\(.*\)"$/\1/p' "$root/Cargo.toml")"
    export DURABLE_WORKFLOW_EXPECT_SERVER_VERSION
    arguments=()
    for file in tests/*_server.rs; do
      name="$(basename "$file" .rs)"
      case "$name" in
        # Needs a Server with a small limit for a history transaction.
        history_limit_server) ;;
        # Need the PHP Server or a proxy in front of the Server.
        cooperative_server|local_activity_server) ;;
        *) arguments+=(--test "$name") ;;
      esac
    done
    cargo test --locked --no-fail-fast "${arguments[@]}" -- --ignored --test-threads=1
    ;;
  typescript)
    npm ci --ignore-scripts --no-audit --no-fund
    start_server
    export DW_SERVER_URL="$DURABLE_WORKFLOW_SERVER_URL" DW_SERVER_TOKEN="$token" \
      DW_STAGED_PATCHES=0 DW_WORKFLOW_TURN_ENROLLMENT=false
    npm run test:integration
    ;;
  *)
    echo "unknown SDK: $sdk" >&2
    exit 2
    ;;
esac

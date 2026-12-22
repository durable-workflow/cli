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
    DW_CLI_BIN="$dw" "$work/venv/bin/pytest" tests/integration/ -v -rs
    ;;
  rust)
    start_server
    export DURABLE_WORKFLOW_LOCAL_ISOLATED=1 DURABLE_WORKFLOW_SESSION_ISOLATED=1 \
      DURABLE_WORKFLOW_STICKY_ISOLATED=1 DURABLE_WORKFLOW_CAPACITY_ISOLATED=1
    DURABLE_WORKFLOW_EXPECT_SERVER_VERSION="$(sed -n 's/^release = "\(.*\)"$/\1/p' "$root/Cargo.toml")"
    export DURABLE_WORKFLOW_EXPECT_SERVER_VERSION
    cargo test --locked --no-run
    # Some of these tests need settings or a release that neither Server has. So a
    # failure counts only if the same test passes on the published Server of the
    # embedded release.
    : > "$work/failed"
    for path in tests/*_server.rs; do
      file="$(basename "$path" .rs)"
      case "$file" in
        # Needs a Server with a small limit for a history transaction.
        history_limit_server) continue ;;
        # Need the PHP Server or a proxy in front of the Server.
        cooperative_server|local_activity_server) continue ;;
      esac
      cargo test --locked --test "$file" -- --ignored --test-threads=1 > "$work/$file.log" 2>&1 || true
      grep '^test result: ' "$work/$file.log" | sed "s/^/$file: /" || { tail -n 40 "$work/$file.log"; exit 1; }
      sed -n 's/^    \([a-z0-9_:]*\)$/\1/p' "$work/$file.log" | sort -u | sed "s/^/$file /" >> "$work/failed"
    done
    published="ghcr.io/durable-workflow/server:$DURABLE_WORKFLOW_EXPECT_SERVER_VERSION"
    docker run --detach --rm --name sdk-live-published --publish 127.0.0.1:8081:8080 \
      --env DW_AUTH_TOKEN="$token" "$published" > /dev/null
    for _ in $(seq 1 60); do
      if curl --fail --silent http://127.0.0.1:8081/api/ready > /dev/null; then break; fi
      sleep 1
    done
    curl --fail --silent --show-error http://127.0.0.1:8081/api/ready > /dev/null
    # Prove that a test can pass there, or every failure would look like a shared one.
    DURABLE_WORKFLOW_SERVER_URL=http://127.0.0.1:8081 \
      cargo test --locked --quiet --test activity_identity_server -- --ignored --test-threads=1
    different=0
    while read -r file name; do
      one=(cargo test --locked --quiet --test "$file" -- --ignored --exact "$name")
      if "${one[@]}" > "$work/again.log" 2>&1 < /dev/null && grep -q '1 passed' "$work/again.log"; then
        echo "passes when repeated: $file $name"
      elif DURABLE_WORKFLOW_SERVER_URL=http://127.0.0.1:8081 "${one[@]}" > "$work/published.log" 2>&1 < /dev/null \
        && grep -q '1 passed' "$work/published.log"; then
        echo "FAILS ONLY WITH THIS dw: $file $name"
        tail -n 40 "$work/again.log"
        different=1
      else
        echo "fails on the published Server too: $file $name"
      fi
    done < "$work/failed"
    docker rm --force sdk-live-published > /dev/null
    test "$different" = 0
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

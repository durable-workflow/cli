#!/usr/bin/env bash
# Run the live tests of a released SDK against `dw server:start-dev`.
#
#   scripts/ci/sdk-live-tests.sh go|php|python|rust|typescript TAG DW WORKDIR [CHECKOUT]
#
# The tests are the ones in the SDK's repository at TAG, unchanged. Left out are
# only tests that need another kind of Server, each with its reason below.
# CHECKOUT is the SDK at TAG with its packages installed, which PHP needs. With
# SDK_PHP_CI_IMAGE, which sdk-php's setup-php-container.sh sets, PHP runs in that image.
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
    # Up to v1.29.0, this test sends a signal that its workflow doesn't declare to a
    # run that has continued as new. Server 3.81.0 refuses it there, too.
    DW_TEST_DEV_SERVER=1 go test -count=1 -v -skip '^TestPublishedDevServerExposesTheWorkflowIdentity$' ./...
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
    export DURABLE_WORKFLOW_LOCAL_ISOLATED=1 DURABLE_WORKFLOW_SESSION_ISOLATED=1 \
      DURABLE_WORKFLOW_STICKY_ISOLATED=1 DURABLE_WORKFLOW_CAPACITY_ISOLATED=1
    DURABLE_WORKFLOW_EXPECT_SERVER_VERSION="$(sed -n 's/^release = "\(.*\)"$/\1/p' "$root/Cargo.toml")"
    export DURABLE_WORKFLOW_EXPECT_SERVER_VERSION
    failed=0
    # Waits 60 seconds for a lease to end, which is how long one lasts by default.
    # Then it repairs the run itself, so the Server's own repair must stay away.
    start_server DW_WORKFLOW_TASK_TIMEOUT=10 DW_V2_TASK_REPAIR_LOOP_THROTTLE_SECONDS=3600
    echo "== repair_server"
    cargo test --locked --quiet --test repair_server -- --ignored || failed=1
    kill "$server"
    wait "$server" || true
    rm -rf "$work/data"
    start_server
    for path in tests/*_server.rs; do
      file="$(basename "$path" .rs)"
      skip=()
      case "$file" in
        repair_server) continue ;;
        # Needs a Server with a small limit for a history transaction.
        history_limit_server) continue ;;
        # Needs a proxy in front of the Server.
        local_activity_server) continue ;;
        # Ask a PHP script inside the old PHP Server for a cancellation.
        cooperative_server)
          skip=(server_scope_cleanup_ server_scope_descendant_ server_scope_group_ server_scope_try_stops server_scope_wait_stops) ;;
        # In 6.19.0, a run stands still when it goes on after this test's last step.
        cancellation_scope_server) skip=(server_scope_delivers_at_a_selection_handle) ;;
        # Needs a run that another program has prepared.
        sdk_behavior_flags_server) continue ;;
        # Accepts only Server 3.11.0.
        replay_clock_redrive_server) continue ;;
        # Need staged patches, which the development Server doesn't have.
        workflow_testing_server) skip=(a_staged_patch native_) ;;
        # The entry point that the other tests of the file start as a process.
        workflow_logging_server) skip=(published_logging_worker_entrypoint) ;;
        # Expect what older Servers did: durable-workflow/sdk-rust#724.
        activity_checkpoint_server|activity_result_decode_recovery_server|worker_capacity_server) continue ;;
        activity_retry_info_server) skip=(normal_worker_receives) ;;
        failure_reporting_server) skip=(local_worker_bounds structured_stack terminal_failure workflow_task_failure) ;;
        worker_session_server) skip=(server_session_auto_creation server_session_sigkill) ;;
      esac
      echo "== $file${skip[*]:+, without ${skip[*]}}"
      cargo test --locked --quiet --test "$file" -- --ignored --test-threads=1 "${skip[@]/#/--skip=}" || failed=1
    done
    test "$failed" = 0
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

#!/usr/bin/env bash
# Run the live tests of an SDK against `dw server:start-dev`.
#
#   scripts/ci/sdk-live-tests.sh go|php|python|rust|typescript DW WORKDIR [CHECKOUT]
#
# The tests are a selection of those in the SDK's repository at its commit in
# sdk-commits, unchanged: each kind of step once, large values, and values in the
# payload storage. Every SDK runs all its tests against the same Server in its own CI;
# here they show that the Server in dw does its work, too. CHECKOUT is the SDK with its packages installed, which PHP needs. With
# SDK_PHP_CI_IMAGE, which sdk-php's setup-php-container.sh sets, PHP runs in that image.
set -euo pipefail

sdk="$1" dw="$2" work="$3"
port=8080
token=test-token
checkout="${4:-$work/sdk}"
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
    cd workflowtest
    # The test left out takes as long as all the others together.
    DW_TEST_DEV_SERVER=1 go test -count=1 -v -skip '^TestPublishedDevServerRunsPreparedLocalActivities$' ./...
    ;;
  php)
    # The settings are those of scripts/ci/live-tests.sh in sdk-php.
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
    # Left out of LargeValueTest: each value a second time in an activity process, and what
    # the worker does by itself with a value that it can't send or store.
    "${php[@]}" vendor/bin/phpunit --testdox --display-skipped --fail-on-skipped \
      --filter '/^(?!.*(in a process of its own|TooLarge|StorageIsAway|StoredResultIsMissing|CancelledMeanwhile))/' \
      tests/Integration/{ActivityFailure,ChildWorkflow,ExternalPayloadDecodeRecovery,ExternalSignal}Test.php \
      tests/Integration/{LargeValue,LocalActivityPlaces,MessageStream,NativeSelectionPair}Test.php \
      tests/Integration/{NativeWorkerSessionCapability,OrdinaryCalls,PortableMemoRestart,UpdateFailure}Test.php
    ;;
  python)
    python -m venv "$work/venv"
    "$work/venv/bin/pip" install --quiet -e '.[dev]'
    start_server DW_WORKFLOW_TASK_TIMEOUT=10
    DW_CLI_BIN="$dw" "$work/venv/bin/pytest" -v -rs --durations=10 \
      tests/integration/test_{child_workflow_id,deepest_values,failure_reporting,local_activity,memo_restart}.py \
      tests/integration/test_{namespace_external_storage,polyglot,selection_pairs,signal_external_workflow}.py \
      tests/integration/test_{smoke,sticky_execution,too_much_in_one_task,worker_session,worker_task_families}.py
    ;;
  rust)
    start_server DW_WORKFLOW_TASK_TIMEOUT=10
    export DURABLE_WORKFLOW_LOCAL_ISOLATED=1 DURABLE_WORKFLOW_SESSION_ISOLATED=1 DURABLE_WORKFLOW_STICKY_ISOLATED=1
    # The test left out needs a proxy that loses an answer of the Server.
    cargo test --locked --features payload-protection --no-fail-fast \
      --test activity_failure_server --test child_workflow_id_server --test completion_limits_server \
      --test failure_reporting_server --test local_activity_server --test message_stream_server \
      --test schedules_server --test selection_pairs_server --test signal_external_workflow_server \
      --test start_metadata_server --test sticky_server --test worker_session_server \
      -- --ignored --nocapture --test-threads=1 --skip survives_lost_acknowledgement
    ;;
  typescript)
    npm ci --ignore-scripts --no-audit --no-fund
    start_server
    DW_SERVER_URL="$DURABLE_WORKFLOW_SERVER_URL" DW_SERVER_TOKEN="$token" \
      node --test --test-reporter=spec --test-concurrency=1 \
      test/integration/{child-retries,corpus,external-payloads,external-signals,features}.integration.ts \
      test/integration/{large-steps-before-local,large-values,local-activities,many-steps}.integration.ts \
      test/integration/{message-streams,service-operations,start-schedules}.integration.ts \
      test/integration/{test-environment,worker-sessions,workflow-streams}.integration.ts
    ;;
  *)
    echo "unknown SDK: $sdk" >&2
    exit 2
    ;;
esac

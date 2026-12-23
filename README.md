# Durable Workflow CLI

<p align="center">
  <a href="https://github.com/durable-workflow/cli/actions/workflows/build.yml?query=branch%3Amain"><img src="https://github.com/durable-workflow/cli/actions/workflows/build.yml/badge.svg?branch=main" alt="Build status"></a>
  <a href="https://sonarcloud.io/summary/new_code?id=durable-workflow_cli"><img src="https://sonarcloud.io/api/project_badges/measure?project=durable-workflow_cli&amp;metric=alert_status" alt="Quality Gate"></a>
  <a href="https://github.com/durable-workflow/cli/releases/latest"><img src="https://img.shields.io/github/v/release/durable-workflow/cli?sort=semver" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/durable-workflow/cli" alt="MIT license"></a>
</p>

`dw` runs and operates [Durable Workflow](https://durable-workflow.com) from
your terminal. Start a local Server with one command, run workflows and inspect
their history, send signals and updates, manage schedules and namespaces, and
find out why a worker or task queue is stuck. For scripts and CI, commands
print stable JSON.

## Install

```bash
# Linux and macOS
curl -fsSL https://durable-workflow.com/install.sh | sh
```

```powershell
# Windows
irm https://durable-workflow.com/install.ps1 | iex
```

The installer checks the binary against the release's `SHA256SUMS` before
installing it.

```bash
dw --version
dw list
```

See the [distribution guide](docs/distribution.md) for Homebrew, a specific
version, direct downloads and attestation checks. If you still run `dw.phar`,
follow the [2.5.0 notes](docs/release-notes/2.5.0.md) to switch.

## Start a local Server

A development Server with SQLite is built into `dw`:

```bash
dw server:start-dev
```

It listens on `127.0.0.1:8080`, initializes the database and default namespace,
and runs timers and maintenance. In another terminal, connect the CLI:

```bash
dw env:set local --server=http://127.0.0.1:8080 --token=dev-token --make-default
dw doctor
```

Data persists in `dev-server` under the CLI config directory. Use
`--data-dir=./workflow-data` to choose a directory or `--port=9000` to choose a
port. For a custom bearer token, use `--token-file` with a private file, or
`--token-file=-` for stdin. Unlike `--token`, it keeps the token out of the
process list. Ctrl+C stops the runtime and preserves its data. To start empty, delete the data
directory that the startup output names. When a newer `dw`
finds data written by an earlier one, it upgrades that development database
in place and prints the schema versions; an older `dw` refuses data written by
a newer one.

Your workflow and activity code runs in workers, which you write with an SDK.
Waterline, the web page that shows workflows, comes with the Server image. The
[Quickstart](https://durable-workflow.com/docs/quickstart/) uses both.

## Write a worker without an SDK

For a shell script, a CI job or a small container, `dw scaffold` writes a worker
or client in Bash or Python. With the local Server running:

```bash
dw scaffold worker --kind=activity --type=greet --queue=demo
dw scaffold worker --kind=workflow --type=greeting --queue=demo
dw scaffold client --type=greeting --queue=demo

./greet-activity-worker.sh       # in one terminal
./greeting-workflow-worker.sh    # in another
./client.sh start hello '["Ada"]'
./client.sh result hello
```

The Bash scripts need `curl` and `jq` 1.7 or later. With `--lang=python` they
need only Python 3.9 or later. See
[Workers and clients without an SDK](docs/cli-reference.md#workers-and-clients-without-an-sdk).

## Connect

Named profiles keep a runtime URL, namespace, token source, TLS policy, and
output preference together.

```bash
# Self-hosted Server
dw env:set local \
  --server=http://localhost:8080 \
  --namespace=default \
  --make-default

dw doctor --env=local
dw server:info --env=local
```

An option such as `--server` wins over the profile you name with `--env`. That
wins over the `DURABLE_WORKFLOW_*` variables, and those win over the default
profile. A profile's token, and its `--tls-verify=false`, count only for that
profile's Server.

An unknown profile fails instead of silently falling back to another runtime.
Literal tokens are redacted from normal profile output; prefer `--token-env`
so credentials remain outside the config file.

## Run a Workflow

Start a worker for the same namespace and task queue, then run:

```bash
dw workflow:start \
  --type=orders.checkout \
  --task-queue=orders \
  --workflow-id="order-$(date +%s)" \
  --input='{"order_id":"123"}' \
  --wait \
  --json
```

Common operations:

```bash
dw workflow:list --status=running
dw workflow:describe <workflow-id> --json
dw workflow:signal <workflow-id> payment-received --input='{"amount":99.99}'
dw workflow:query <workflow-id> current-status --json
dw workflow:update <workflow-id> approve --input='{"approver":"operator"}'
dw workflow:update-outcome <workflow-id> <update-id> --wait=completed
dw workflow:cancel <workflow-id> --reason="Customer request"
dw workflow:history <workflow-id>
dw service-call:describe <endpoint> <service> <operation> <call-id> --json
```

## Version branch usage

Before retiring a version branch, inspect the open runs for its workflow type
and change ID:

```bash
dw workflow:version-usage shipment carrier-api --min-version=2 --namespace=orders
dw workflow:version-usage shipment carrier-api --min-version=2 --state=unknown --json
```

This requires a Server advertising `workflow_version_usage`. Counts include all
legacy, current and unknown runs before filtering and paging. A missing marker
or unavailable history stays unknown. The command reads one live page; pass its
opaque `next_cursor` with the same query to continue. JSON and JSONL preserve the
whole page, including counts. Drain or fence admissions and restart the query
before making a branch-removal decision.

## Retention changes

Before shortening a namespace's history retention, preview which closed runs
would become eligible for irreversible pruning, then apply the policy only
while that plan still holds (native Server 3.30.0+):

```bash
dw namespace:retention-plan billing --retention=7
dw namespace:retention-plan billing --retention=7 --json > plan.json
dw namespace:retention-apply billing --plan-file=plan.json --confirm-retroactive-pruning
```

The plan writes nothing. Counts that reach their scan limit are shown as
`at least N`. The apply refuses, changing nothing, if the namespace changed
since the plan, if the proposal differs from the planned one, or if a
retroactive policy is not confirmed. `namespace:update` still activates a
policy at once. See the
[retention plan reference](docs/cli-reference.md#retention-plan-and-guarded-apply).

## Automation Contract

All read and mutating commands support machine-readable output. Use
`--output=json` for one response or `--output=jsonl` for line-oriented records.

```bash
dw workflow:list --output=json | jq '.workflows[].workflow_id'
dw schedule:list --output=jsonl
dw schema:list
dw schema:show workflow:list > workflow-list.schema.json
```

Exit codes distinguish usage, network, authentication, not-found, server,
timeout, and compatibility failures. Published JSON Schema manifests define
the patch-stable response envelopes.

## Reference

- [CLI guide](https://durable-workflow.com/docs/polyglot/cli/)
- [Command reference](https://durable-workflow.com/docs/polyglot/cli-reference/)
- [Complete repository reference](docs/cli-reference.md)
- [Distribution and verification](docs/distribution.md)
- [Durable Workflow Server](https://github.com/durable-workflow/server)

## Development

`dw` is written in Rust:

```bash
cargo build
cargo test
```

The [development guide](docs/development.md) covers the layout and the tests.

For security fixes to the earlier 2.3.x line, see
[Maintaining 2.3.x](docs/maintaining-2.3.md).

## License

MIT

# Developing dw

`dw` is one Rust crate at the repository root. It keeps the command names,
options, profile file, JSON envelopes and exit codes of earlier 2.x releases, so
existing scripts and profiles keep working. The parity harness checks that.

| Path | Holds |
|---|---|
| `src/` | The CLI. `src/php.rs` and `src/php_json.rs` reproduce the PHP conversions 2.x output depends on |
| `src/catalog.json` | Every command's name, aliases, options and help text |
| `src/scaffold/` | The scripts `dw scaffold` writes, with `{{placeholders}}` |
| `schemas/` | The published JSON Schemas, embedded at build time |
| `tests/` | Integration tests. Other projects test against `tests/fixtures/` too, so a change there is a change of the API |
| `parity/` | The comparison with 2.x |
| `scripts/` | Installers, the Homebrew formula, and release and CI checks |

## Build and test

You need Rust 1.99 or newer.

```bash
cargo test --locked
cargo build --locked
python3 scripts/ci/test-installers.py
```

To test a change in `src/scaffold/`, run the generated scripts. This needs
bash, curl, jq 1.7 or later and ShellCheck, and takes about four minutes:

```bash
python3 scripts/ci/test_scaffold.py --dw target/debug/dw
```

The end-to-end cases use `dw server:start-dev`. The cases for Servers with some
settings off, and the comparison of the built-in Server with the published one,
need Docker and `--server-image`, for example
`--server-image ghcr.io/durable-workflow/server:3.75.0`. CI uses the release
that `dw` embeds.

`tests/fixtures/avro-json/value-v2.json` is a copy of the shared Avro JSON
vectors in `durable-workflow/.github` (`conformance/payloads`).

`.cargo/config.toml` sets the release version the embedded Native Server
reports, so build from inside the repository. The tests need a umask that
doesn't let your group write, such as `022`, because `dw server:start-dev`
refuses a data directory others can change.

## How commands behave

Server calls go through the `durable-workflow` crate. `dw server:start-dev`
links the Server library; `Cargo.toml` and `Cargo.lock` pin its exact revision.

Worker-protocol commands send results, command payloads and query results as
Avro payload envelopes the Rust SDK encodes from JSON, and take the worker's
registration token (cli#194). The storage commands accept only the `local`
driver (cli#218). `--tls-verify=false` warns on stderr every time, also with
`--json` and `-q`.

`workflow:list-runs` sends its workflow ID as one percent-encoded SDK path
segment. IDs containing slashes, query delimiters or fragments stay within
that segment; they cannot select another route. Empty IDs and `.` or `..`
are refused with exit 2 before the runs request. This deliberately replaces
the PHP command's interpolation of the ID into the request path.

The command returns one Server response and leaves any `next_page_token`
unconsumed. JSON preserves that envelope and cursor; JSONL emits only the
returned records. Successful responses must identify the requested workflow
and `list_runs` operation. Explicit row workflow IDs must match; omitted IDs
in the published PHP Server shape inherit the verified envelope without
adding fields. Contradictory identities or operations are refused.

`workflow:describe`, `workflow:show-run`, `workflow:history` and
`workflow:history-export` send workflow and run IDs the same way, each as one
encoded path segment, and refuse empty, `.` and `..` IDs before any request.
Human output prints Server values as text, never as console markup.

`workflow:cancel`, `terminate`, `archive`, `redrive`, `repair` and
`migrate-v1` make one request per target and refuse redirects. A lost
response is reported as a transport failure and is never submitted again.
`workflow:cancel --all-matching` selects at most `--limit` workflows from the
visibility list, pins each to the run the list reported, and cancels that run
only, never the workflow's current run, which may be a successor. A workflow
listed without a run ID is reported, not cancelled. A repeated page token, or
a page that adds nothing new, stops the selection before any cancellation.
Without `--yes` the confirmation is asked on stderr and one answer line is
read from stdin, as in 2.x; `-n` or end of input declines.

`workflow:query`, `workflow:start`, `workflow:signal` and `workflow:update`
send exactly one request and never resend it. Signals and updates carry a
caller command key (`request_id`): `--request-id`, or one generated per
invocation as `cli-signal-<32 hex>` or `cli-update-<32 hex>`. When the response
is lost or the Server fails (exit 3, 7 or 6), the outcome is unknown: the error
names the key, and the next steps say to inspect workflow history and command
receipts before retrying with the same key. These commands follow the 2.x
command-key contract (#61); published 2.3.5 had no `--request-id` on
`workflow:signal`, so the catalog adds it as a reviewed update.

Namespace visibility requests make one target attempt and refuse redirects. Use
the actual Server URL; a 3xx response is reported as a refusal.

Namespace lifecycle requests make one target attempt and refuse HTTP redirects.
Use the actual Server URL; a redirect is not reported as a completed creation,
update or deletion. A lost response remains uncertain and is not automatically
submitted again.

Schedule commands follow the same rules: one request per history page or
mutation, no redirect followed, and no automatic resubmission after a lost
response. The schedule ID is sent as one percent-encoded path segment, so IDs
containing `/`, `?` or `#` cannot select another route. Empty IDs and `.` or
`..` are refused with exit 2 before the request.

`--input` values are decoded with PHP's JSON rules and error messages, including
the 511-level nesting limit, integers past 64 bits becoming floats, and `null`
meaning no input. Input PHP decodes but cannot send, such as `1e400` or invalid
UTF-8 from `--input-encoding=raw|base64`, is refused with exit 3 after the
compatibility check, without a request, as 2.x reports it.

## Recorded 2.x behaviour

The compatibility checks (`src/compat`) and the workflow response checks are
compared, case by case, with what the 2.x PHP classes returned for the same
generated inputs. `src/compat/fixtures/php-vectors.json.zlib` holds those
4,491 results. They come from the last PHP source on `main`, commit
[`a82ee02`](https://github.com/durable-workflow/cli/tree/a82ee026eb8a7e06621011ada906c56f98c6b6f0),
where `rust/parity/compat-vectors.php` generated them.

## Parity with 2.x

`parity/parity.py` runs every case in `parity/cases.json` once with the 2.x
CLI and once with this build, each in a fresh config directory. It compares:

- exit codes;
- stdout, with JSON compared as data after normalizing times, IDs, the
  config path and transport error text;
- stderr as normalized text (the same normalizations), plus its category;
- the config file each case leaves behind.

The manifest case records exact reference and candidate hashes for reviewed
additive schema changes. Only those two values at the named command's `sha256`
field are normalized. Other hashes, manifest metadata and formatting still compare.

```bash
parity/fetch-reference.sh      # pinned 2.x CLI, checksum-verified, into target/
cargo build
python3 parity/parity.py       # --build release, --report, --verbose
```

Published 2.3.5 lacks some behaviour this CLI keeps, such as signal and update
command keys (#61). Those cases are marked `"reference": "recorded"`, and so is
`--help` for `workflow:signal`. They compare against `parity/recorded.json`,
which holds what the PHP source at commit `a82ee02` printed. Each result is
bound to its case's input. A case with a changed input fails until it gets a
reviewed reference: record what this CLI should print, and say in the pull
request why that is still 2.x behaviour.

Cases with a `mock` entry run against a loopback Server that serves the
published PHP 2.11.8 cluster info with the case's patch applied, so
compatibility warnings and refusals are compared without a broken Server.

Server cases run both CLIs against the published Servers pinned in
`parity/servers.json` (PHP 2.11.8, native 3.5.0 and native 3.0.5). `parity/start-servers.sh`
checks each Compose file's SHA-256, starts it with the image pinned by digest,
waits until it is healthy and prints the `DW_PARITY_SERVERS` value;
`parity/start-servers.sh down` removes them. CI runs these cases in the
`rust-live-parity` job:

```bash
export DW_PARITY_TOKEN=parity-token
export DW_PARITY_SERVERS="$(parity/start-servers.sh)"
python3 parity/parity.py --server-cases-only
parity/start-servers.sh down
```

Cases that create state use `{unique}`, a fresh ULID-shaped value per run,
so the reference and candidate touch different workflows; it normalizes to
`<id>` like other IDs. A case's `normalize_fields` masks values derived
from that input, such as a Server's request fingerprint.

`src/catalog.json` is the 2.x command surface (names, aliases, usage lines,
option definitions and help text), generated from the pinned reference by
`parity/update-catalog.sh`. Lookup, listings, help pages and usage errors
read it, so they match 2.x. The harness also checks `--help` for every catalog command.

Commands with no 2.x equivalent are added from
`parity/catalog-additions.json` and marked `rust_only`:

- `batch:cancel`, `batch:resume`, `batch:show`, `batch:signal` and
  `batch:update` (cli#60);
- `scaffold` (cli#219);
- `namespace:retention-plan` and `namespace:retention-apply` (Server #522);
- `task-queue:activity-dispatch`, `task-queue:pause-activities` and
  `task-queue:resume-activities` (Server #577);
- `task-queue:retirement` and `task-queue:retire` (Server #519);
- `workflow:history-archive` and `workflow:history-archive-check`
  (Server #520);
- `workflow:update-outcome` (Server #1131);
- `workflow:version-usage` (durable-workflow/.github#220).

`parity/test_parity.py` checks this list against the catalog. The harness
announces them, does not compare their `--help`, and removes only them from
the candidate's listings and completions before comparing, so the rest of
each listing is still checked against 2.x. A namespace header is removed
only when every command in it is Rust-only, so `task-queue` stays.

Catalog regeneration applies the reviewed description/help changes in
`parity/catalog-updates.json`. Comparisons reconcile only those exact fields
on descriptor surfaces; command-result JSON and unrelated definitions remain
unchanged. The run-list help describes one response page instead of promising
that every run has been retrieved.

A case can record an intentional difference with a reason and the exact
fields it excuses; any other differing field still fails. One exists today:
2.x prompts "Do you want to run …?" on stdout even when stdin is not a
terminal; this build prompts only on a terminal.

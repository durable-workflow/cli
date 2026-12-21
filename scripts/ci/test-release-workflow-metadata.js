'use strict';

const assert = require('node:assert/strict');
const {execFileSync} = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');

const repository = path.resolve(__dirname, '../..');
const resolver = path.join(__dirname, 'release-version.js');
const workflowPath = path.join(repository, '.github/workflows/release-rust.yml');
const {releaseImplementation, releaseMetadata} = require('./release-version');

function workflowShell(marker) {
  const source = fs.readFileSync(workflowPath, 'utf8').split(marker)[1];
  const lines = source.split('\n        run: |\n')[1].split('\n');
  const shell = [];
  for (const line of lines) {
    if (line.trim() && !line.startsWith('          ')) break;
    shell.push(line.slice(10));
  }
  return shell.join('\n');
}

const latestCases = [
  ['unchanged valid', [0, '2.3.6'], [0, '2.3.6'], true, true, 2],
  ['newer initial', [0, '2.5.0'], [0, '2.5.0'], false, false, 1],
  ['changed final', [0, '2.3.6'], [0, '2.5.0'], true, false, 2],
  ['first failure', [1, ''], [0, '2.3.6'], false, false, 2],
  ['second failure', [0, '2.3.6'], [1, ''], true, false, 2],
  ['both failures', [1, ''], [1, ''], false, false, 2],
  ['failed first with output', [1, '2.3.6'], [0, '2.3.6'], false, false, 2],
  ['failed second with output', [0, '2.3.6'], [1, '2.3.6'], true, false, 2],
  ['malformed first', [0, 'null'], [0, '2.3.6'], false, false, 2],
  ['malformed second', [0, '2.3.6'], [0, 'null'], true, false, 2],
  ['empty success', [0, ''], [0, '2.3.6'], false, false, 2],
  ['prerelease as latest', [0, '2.3.6-rc.1'], [0, '2.3.6'], false, false, 2],
  ['multiline metadata', [0, '2.3.6\nmake_latest=true'], [0, '2.3.6'], false, false, 2],
  ['stable build metadata', [0, 'v2.3.6+build.01'], [0, 'v2.3.6+build.01'], true, true, 2],
  ['invalid leading zero', [0, '02.3.6'], [0, '2.3.6'], false, false, 2],
  ['invalid build metadata', [0, '2.3.6'], [0, '2.3.6+build..1'], true, false, 2],
];

const pipeline = {tag: '2.5.0', previous: '2.4.9', newer: '2.6.0'};
for (const [label, firstVector, secondVector, initial, final, count] of latestCases) {
  const mapTag = tag => tag.replaceAll('2.3.6', pipeline.previous).replaceAll('2.5.0', pipeline.newer);
  const first = [firstVector[0], mapTag(firstVector[1])];
  const second = [secondVector[0], mapTag(secondVector[1])];
  test(`latest observations fail closed: ${label}`, () => {
    const os = require('node:os');
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'dw-latest-observations-'));
    try {
      const output = path.join(directory, 'outputs');
      const calls = path.join(directory, 'calls');
      const counter = path.join(directory, 'counter');
      fs.writeFileSync(counter, '0\n');
      fs.mkdirSync(path.join(directory, 'scripts/ci'), {recursive: true});
      fs.copyFileSync(resolver, path.join(directory, 'scripts/ci/release-version.js'));
      fs.symlinkSync(process.execPath, path.join(directory, 'node'));
      fs.writeFileSync(path.join(directory, 'gh'), `#!/bin/sh
set -eu
if [ "$1" = api ] && [ "$2" = repos/durable-workflow/cli/releases/latest ]; then
  read -r count < "$FAKE_COUNTER"
  count=$((count + 1))
  printf '%s\\n' "$count" > "$FAKE_COUNTER"
  if [ "$count" -eq 1 ]; then printf '%s\\n' "$FIRST_TAG"; exit "$FIRST_STATUS";
  elif [ "$count" -eq 2 ]; then printf '%s\\n' "$SECOND_TAG"; exit "$SECOND_STATUS";
  else exit 99; fi
elif [ "$1" = release ] && [ "$2" = create ]; then printf '%s\\n' "$@" > "$FAKE_CALLS";
else exit 99; fi
`, {mode: 0o700});
      const env = {
        PATH: `${directory}:/usr/bin:/bin`,
        FAKE_COUNTER: counter, FAKE_CALLS: calls,
        FIRST_STATUS: String(first[0]), FIRST_TAG: first[1],
        SECOND_STATUS: String(second[0]), SECOND_TAG: second[1],
        GITHUB_REPOSITORY: 'durable-workflow/cli', GITHUB_OUTPUT: output,
        GITHUB_EVENT_NAME: 'workflow_dispatch',
        DISPATCH_TAG: pipeline.tag, DISPATCH_COMMIT: 'a'.repeat(40), EVENT_SHA: 'b'.repeat(40),
        CONTROL_REF: 'refs/heads/main',
      };
      execFileSync('/bin/bash', ['-c', workflowShell('- id: resolve\n')], {
        cwd: directory, env, timeout: 10000, stdio: 'pipe',
      });
      const entries = fs.readFileSync(output, 'utf8').trim().split('\n').map(line => {
        const index = line.indexOf('=');
        return [line.slice(0, index), line.slice(index + 1)];
      });
      assert.equal(new Set(entries.map(([key]) => key)).size, entries.length);
      const resolved = Object.fromEntries(entries);
      assert.equal(resolved.make_latest, String(initial));
      assert.equal(resolved.tag, pipeline.tag);
      assert.equal(resolved.commit, 'a'.repeat(40));
      const verified = first[0] === 0 && ['2.3.6', '2.5.0', 'v2.3.6+build.01'].includes(firstVector[1]);
      assert.equal(resolved.observed_latest, verified ? first[1] : '');

      // The privileged step runs no repository code, not even the resolver.
      fs.rmSync(path.join(directory, 'scripts'), {recursive: true});
      execFileSync('/bin/bash', ['-c', workflowShell('- name: Create GitHub Release\n')], {
        cwd: directory,
        env: {...env, RELEASE_TAG: resolved.tag, PRERELEASE: resolved.prerelease,
          MAKE_LATEST: resolved.make_latest, RECHECK_LATEST: resolved.recheck_latest || resolved.make_latest,
          OBSERVED_LATEST: resolved.observed_latest},
        timeout: 10000, stdio: 'pipe',
      });
      const args = fs.readFileSync(calls, 'utf8').trim().split('\n');
      assert.ok(args.includes(`--latest=${final}`));
      assert.ok(args.includes('--verify-tag'));
      assert.equal(Number(fs.readFileSync(counter, 'utf8')), count);
    } finally {
      fs.rmSync(directory, {force: true, recursive: true});
    }
  });
}

test('2.3.x and 2.4.x stay with the maintenance branch; 2.5.0 and later release here', () => {
  for (const [version, implementation] of [
    ['2.3.7', 'php'], ['2.4.99', 'php'], ['2.5.0-rc.1', 'rust'],
    ['2.5.0', 'rust'], ['2.10.0', 'rust'], ['3.0.0', 'rust'],
  ]) {
    assert.equal(releaseImplementation(version), implementation, version);
  }
  assert.equal(releaseImplementation('invalid'), null);
});

test('maintenance metadata preserves a newer latest release and prerelease state', () => {
  assert.deepEqual(releaseMetadata('2.3.7', '2.5.0'), {prerelease: false, makeLatest: false});
  assert.deepEqual(releaseMetadata('2.3.7', '2.3.6'), {prerelease: false, makeLatest: true});
  assert.deepEqual(releaseMetadata('2.3.7-rc.1', '2.3.6'), {prerelease: true, makeLatest: false});
  assert.deepEqual(releaseMetadata('2.10.0', '2.9.0'), {prerelease: false, makeLatest: true});
});

function resolveMetadata(tag) {
  const normalized = execFileSync(process.execPath, [resolver, 'normalize', tag], {
    encoding: 'utf8',
  }).trim();
  const [prerelease, makeLatest] = execFileSync(
    process.execPath,
    [resolver, 'metadata', normalized],
    {encoding: 'utf8'},
  ).trim().split(' ');

  return {normalized, prerelease, makeLatest};
}

test('alpha, beta, and rc tags resolve to GitHub prerelease metadata', () => {
  for (const tag of ['v2.0.0-alpha.1', '2.0.0-beta.2', '2.0.0-rc.31']) {
    assert.deepEqual(resolveMetadata(tag), {
      normalized: tag.startsWith('v') ? tag.slice(1) : tag,
      prerelease: 'true',
      makeLatest: 'false',
    });
  }
});

test('a stable tag remains eligible for the normal stable release state', () => {
  assert.deepEqual(resolveMetadata('v2.0.0'), {
    normalized: '2.0.0',
    prerelease: 'false',
    makeLatest: 'true',
  });
});

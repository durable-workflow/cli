'use strict';

const assert = require('node:assert/strict');
const {execFileSync} = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');

const repository = path.resolve(__dirname, '../..');
const resolver = path.join(__dirname, 'release-version.js');
const workflowPath = path.join(repository, '.github/workflows/release.yml');
const {releaseImplementation, releaseMetadata} = require('./release-version');

test('the maintenance release stays on PHP while the Rust version boundary is preserved', () => {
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

test('native launcher qualification reuses the guarded PHAR dependency artifact', () => {
  const workflow = fs.readFileSync(workflowPath, 'utf8');
  const phar = workflow.slice(workflow.indexOf('\n  build-phar:'), workflow.indexOf('\n  build-binary:'));
  const native = workflow.split('\n  build-binary:')[1].split(/\n {2}(?=\S)/)[0];

  assert.match(phar, /launcher-vendor-id: \$\{\{ steps\.launcher_vendor\.outputs\.artifact-id \}\}/);
  assert.match(phar, /ref: \$\{\{ github\.sha \}\}\n\s+persist-credentials: false/);
  assert.match(phar, /id: package\n\s+env:\n\s+RELEASE_SOURCE_COMMIT: \$\{\{ needs\.resolve-release\.outputs\.commit \}\}/);
  assert.match(phar, /id: launcher_vendor[\s\S]*?name: launcher-vendor\n\s+path: \$\{\{ steps\.package\.outputs\.directory \}\}\/vendor\//);
  assert.match(workflow, /artifact-ids: \$\{\{ needs\.build-phar\.outputs\.launcher-vendor-id \}\}\n\s+path: vendor\n\s+digest-mismatch: error/);
  assert.match(native, /needs: \[resolve-release, release-preflight, build-phar\]/);
  assert.doesNotMatch(native, /composer install/);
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

test('upgrade channel verification uses the executable installed from the public release', () => {
  const workflow = fs.readFileSync(workflowPath, 'utf8');
  const verificationStart = workflow.indexOf('- name: Verify public release downloads');
  const verificationEnd = workflow.indexOf(
    '- name: Upload release evidence',
    verificationStart,
  );

  assert.notEqual(verificationStart, -1);
  assert.notEqual(verificationEnd, -1);

  const verification = workflow.slice(verificationStart, verificationEnd);
  assert.match(
    verification,
    /export PATH="\$install_dir:\$default_install_dir:\$PATH"/,
  );
  assert.match(
    verification,
    /DURABLE_WORKFLOW_INSTALL_DIR="\$default_install_dir" \\\n+\s+DURABLE_WORKFLOW_RELEASE_BASE_URL=.* \\\n+\s+DURABLE_WORKFLOW_BIN_NAME=dw-channel-check sh scripts\/install\.sh/,
  );
  assert.match(
    verification,
    /upgrade_dry_run_evidence="\$\("\$install_dir\/dw-release-check" upgrade --dry-run --output=json\)"/,
  );
  assert.match(
    verification,
    /upgrade_apply_evidence="\$\("\$install_dir\/dw-release-check" upgrade --output=json\)"/,
  );
  assert.match(
    verification,
    /verify-cli-upgrade-result\.js \\\n+\s+--mode dry-run --release-version "\$tag" --channel-version "\$channel_version"/,
  );
  assert.match(
    verification,
    /verify-cli-upgrade-result\.js \\\n+\s+--mode apply --release-version "\$tag" --channel-version "\$channel_version"/,
  );
  assert.doesNotMatch(verification, /dist\/dw-linux-x86_64 upgrade/);
});

function workflowJob(workflow, name) {
  const start = workflow.indexOf(`\n  ${name}:\n`);
  assert.notEqual(start, -1, `missing job ${name}`);
  const rest = workflow.slice(start + 1);
  const next = rest.slice(1).search(/\n {2}[a-z][a-z0-9-]*:\n/);
  return next === -1 ? rest : rest.slice(0, next + 1);
}

test('the publishing job never runs installers or the published dw', () => {
  const workflow = fs.readFileSync(workflowPath, 'utf8');
  const publish = workflowJob(workflow, 'release');

  // GitHub keeps every secret a job can use in memory and any step in an
  // id-token job can mint tokens, so code from the release runs elsewhere.
  assert.match(publish, /contents: write/);
  assert.match(publish, /id-token: write/);
  assert.doesNotMatch(publish, /Verify public release downloads/);
  // Syntax checks (sh -n) and copies of the installer are fine; running it is not.
  assert.doesNotMatch(publish, /sh "\$installer"|\bsh scripts\/install\.sh|DURABLE_WORKFLOW_BIN_NAME=/);
  assert.doesNotMatch(publish, /dw-release-check|dw-channel-check|upgrade --/);
});

test('public release verification runs read-only after publication', () => {
  const workflow = fs.readFileSync(workflowPath, 'utf8');
  const verify = workflowJob(workflow, 'verify-release');

  assert.match(verify, /needs: \[resolve-release, release\]/);
  assert.match(verify, /permissions:\n\s+contents: read\n/);
  assert.doesNotMatch(verify, /contents: write|id-token|attestations|environment:|secrets\./);
  // Verification code comes from the workflow's own commit, not a job output.
  assert.match(verify, /ref: \$\{\{ github\.sha \}\}/);
  assert.doesNotMatch(verify, /ref: \$\{\{ needs\./);
  assert.match(verify, /VERIFIED_SOURCE_SHA: \$\{\{ needs\.resolve-release\.outputs\.commit \}\}/);
  assert.match(verify, /release_commit="\$VERIFIED_SOURCE_SHA"/);
  assert.match(verify, /persist-credentials: false/);
  assert.match(verify, /- name: Verify public release downloads/);
  assert.match(verify, /dw-release-check" upgrade --output=json/);
  assert.match(verify, /name: release-evidence/);
});

'use strict';

const assert = require('node:assert/strict');
const test = require('node:test');
const {check, lockedPackages, TITLE} = require('./maintenance-advisories');

const LOCK = {
  packages: [{name: 'symfony/http-client', version: 'v7.4.8'}],
  'packages-dev': [{name: 'phpunit/phpunit', version: '11.5.55'}],
};
const ADVISORY = {ghsa_id: 'GHSA-gq53-v8w2-gjhj', severity: 'high', summary: 'Example', html_url: 'https://github.com/advisories/GHSA-gq53-v8w2-gjhj'};

function fakeGitHub({advisories = [], issues = []}) {
  const calls = [];
  const gh = args => {
    calls.push(args);
    const path = args.find(value => /^(repos\/|advisories)/.test(value));
    if (path === 'advisories') return JSON.stringify([advisories]);
    if (path.includes('/commits/')) return JSON.stringify({sha: 'a'.repeat(40)});
    if (path.includes('/contents/')) return JSON.stringify({content: Buffer.from(JSON.stringify(LOCK)).toString('base64')});
    if (args.includes('POST')) return JSON.stringify({number: 7});
    if (args.includes('PATCH')) return '{}';
    return JSON.stringify(issues);
  };
  const writes = () => calls.filter(args => args.includes('POST') || args.includes('PATCH'));
  return {gh, calls, writes};
}

test('every locked package is checked, development packages included', () => {
  assert.deepEqual(lockedPackages(LOCK), ['phpunit/phpunit@11.5.55', 'symfony/http-client@7.4.8']);
  assert.throws(() => lockedPackages({packages: []}), /names no packages/);
});

test('a clean lock writes nothing', () => {
  const github = fakeGitHub({});
  assert.deepEqual(check(github.gh, 'durable-workflow/cli'), {packages: 2, advisories: [], issue: null});
  assert.deepEqual(github.writes(), []);
  const query = github.calls.find(args => args.includes('advisories'));
  assert.ok(query.includes('affects=phpunit/phpunit@11.5.55,symfony/http-client@7.4.8'));
});

test('an affected package opens one issue', () => {
  const github = fakeGitHub({advisories: [ADVISORY]});
  assert.equal(check(github.gh, 'durable-workflow/cli').issue, 7);
  const [write] = github.writes();
  assert.ok(write.includes(`title=${TITLE}`));
  assert.match(write.at(-1), /GHSA-gq53-v8w2-gjhj/);
});

test('an open issue is updated only when the advisories change', () => {
  const first = fakeGitHub({advisories: [ADVISORY]});
  check(first.gh, 'durable-workflow/cli');
  const body = first.writes()[0].at(-1).replace(/^body=/, '');

  const same = fakeGitHub({advisories: [ADVISORY], issues: [{number: 9, title: TITLE, body}]});
  assert.equal(check(same.gh, 'durable-workflow/cli').issue, 9);
  assert.deepEqual(same.writes(), []);

  const stale = fakeGitHub({advisories: [ADVISORY], issues: [{number: 9, title: TITLE, body: 'old'}]});
  check(stale.gh, 'durable-workflow/cli');
  assert.ok(stale.writes()[0].includes('PATCH'));
});

test('a failed request is an error, not a clean result', () => {
  assert.throws(() => check(() => { throw new Error('HTTP 502'); }, 'durable-workflow/cli'), /HTTP 502/);
});

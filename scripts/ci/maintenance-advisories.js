'use strict';

// Check the Composer packages locked on the 2.3.x maintenance branch against
// the GitHub Advisory Database. GitHub's own dependency alerts read only the
// default branch, so nothing else reports a vulnerable package there.

const {execFileSync} = require('node:child_process');

const byText = (left, right) => left.localeCompare(right);

const BRANCH = '2.3.x';
const TITLE = `Vulnerable Composer dependencies on ${BRANCH}`;

function lockedPackages(lock) {
  const packages = [...(lock.packages || []), ...(lock['packages-dev'] || [])];
  if (packages.length === 0) {
    throw new Error('composer.lock names no packages');
  }
  return packages.map(({name, version}) => `${name}@${version.replace(/^v/, '')}`).sort(byText);
}

function report(advisories, commit) {
  const lines = advisories
    .map(({ghsa_id: id, severity, summary, html_url: url}) => `- [${id}](${url}) (${severity}): ${summary}`)
    .sort(byText);
  return [
    `GitHub's advisory database lists these for the versions in \`composer.lock\` on [\`${BRANCH}\`](https://github.com/durable-workflow/cli/tree/${BRANCH}) at ${commit}:`,
    '',
    ...lines,
    '',
    `Check whether \`dw\` is affected and release a fix if so. See [Maintaining 2.3.x](https://github.com/durable-workflow/cli/blob/${BRANCH}/docs/maintaining-2.3.md).`,
  ].join('\n');
}

function check(gh, repository) {
  const api = (...args) => JSON.parse(gh(['api', ...args]));
  const commit = api(`repos/${repository}/commits/${BRANCH}`).sha;
  const file = api(`repos/${repository}/contents/composer.lock?ref=${commit}`);
  const packages = lockedPackages(JSON.parse(Buffer.from(file.content, 'base64').toString('utf8')));

  // The affects filter compares the version with each advisory's range.
  const advisories = new Map();
  for (let index = 0; index < packages.length; index += 50) {
    const affects = packages.slice(index, index + 50).join(',');
    const pages = api('--method', 'GET', '--paginate', '--slurp', 'advisories',
      '-f', 'ecosystem=composer', '-f', 'per_page=100', '-f', `affects=${affects}`);
    for (const advisory of pages.flat()) {
      advisories.set(advisory.ghsa_id, advisory);
    }
  }

  if (advisories.size === 0) {
    return {packages: packages.length, advisories: [], issue: null};
  }

  const body = report([...advisories.values()], commit);
  const open = api(`repos/${repository}/issues?state=open&creator=github-actions[bot]&per_page=100`)
    .find(issue => issue.title === TITLE);
  if (!open) {
    const created = api('--method', 'POST', `repos/${repository}/issues`, '-f', `title=${TITLE}`, '-f', `body=${body}`);
    return {packages: packages.length, advisories: [...advisories.keys()].sort(byText), issue: created.number};
  }
  if (open.body !== body) {
    api('--method', 'PATCH', `repos/${repository}/issues/${open.number}`, '-f', `body=${body}`);
  }
  return {packages: packages.length, advisories: [...advisories.keys()].sort(byText), issue: open.number};
}

module.exports = {check, lockedPackages, TITLE};

if (require.main === module) {
  const gh = args => execFileSync('/usr/bin/gh', args, {encoding: 'utf8', maxBuffer: 64 * 1024 * 1024});
  const result = check(gh, process.env.GITHUB_REPOSITORY);
  if (result.advisories.length === 0) {
    console.log(`No advisories for the ${result.packages} packages locked on ${BRANCH}.`);
  } else {
    console.log(`::error::${result.advisories.join(', ')} affect packages locked on ${BRANCH}; see issue #${result.issue}`);
    process.exitCode = 1;
  }
}

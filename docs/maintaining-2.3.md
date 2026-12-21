# Maintaining 2.3.x

`dw` has been a Rust program since 2.5.0. The 2.3.x line is the earlier PHP
implementation, published as `dw.phar` and standalone binaries. It receives
security fixes until 2027-02-28. This page is for maintainers building one of
those fixes. The source, its CI and its release workflow live on the
[`2.3.x`](https://github.com/durable-workflow/cli/tree/2.3.x) branch.

`src`, `schemas` and their tests are the source of 2.3.9. The branch adds newer
patch releases of the Composer dependencies and the current build tooling.

## Prepare the fix

1. Branch from `2.3.x` and open the pull request against `2.3.x`.
2. Make the smallest change that closes the vulnerability. For a dependency,
   update only that package:

   ```bash
   composer update symfony/http-client --with-dependencies
   composer audit --locked
   ```

3. Run the tests and build the PHAR:

   ```bash
   composer install
   composer test
   make phar
   ```

The branch accepts changes only through pull requests. These checks must pass:

| Check | Workflow | Covers |
|-------|----------|--------|
| Target branch qualification | `build.yml` | Tests on PHP 8.2 to 8.5, release contracts, the PHAR build, and two PHAR builds that must be bit-identical |
| CLI 2.3.x Actions policy | `action-policy.yml` | The organization's Actions policy at a pinned commit, including the reviewed PHP container files |
| SonarCloud Code Analysis | `sonar.yml` | Static analysis of the change |

A change to a file under `docker/php-ci`, or to a container script under
`scripts/ci`, also needs its new digest in the `cli-2.3.x` entries of
[`composer-container-trust.json`](https://github.com/durable-workflow/.github/blob/main/qualification/composer-container-trust.json).
Merge that first, then update the pinned commit in `action-policy.yml`.

## Rehearse the release

Every push to `2.3.x` runs `release.yml` as a dry run. It builds the PHAR and
the four standalone binaries, generates the Homebrew formula and `SHA256SUMS`,
and verifies the assembled files. It publishes nothing: the job that attests and
publishes runs only for a tag.

To rehearse before merging, push the same commit to a `dry-run/2.3.x/` branch
and delete the branch afterwards:

```bash
git push origin HEAD:refs/heads/dry-run/2.3.x/my-fix
git push origin --delete dry-run/2.3.x/my-fix
```

The run summary lists every asset with its checksum. The files are in the
`cli-release-handoff.tar` artifact. A dry run can't create attestations, because
those are public and permanent.

## Release

1. Wait for the dry run of the merged commit to pass.
2. Tag that commit on `2.3.x` with the next version, without a leading `v`.
   Tags can't be moved or deleted, so check the commit first.

   ```bash
   git fetch origin
   git tag 2.3.10 origin/2.3.x
   git push origin 2.3.10
   ```

3. Follow the Release run for the tag. `release.yml` comes from the tagged
   commit. It refuses a tag outside 2.3.x and a commit that isn't on `2.3.x`.
4. If a job fails, use **Re-run failed jobs** on that run. There is no manual
   trigger, because GitHub offers one only for workflows on the default branch.
   If the fix needs a new commit, release the next patch version.
5. Confirm that the newest release from `main` is still marked Latest.

A 2.3.x release is never marked Latest. The installers and `dw upgrade` follow
the Latest release, so they keep installing the version from `main`. Users of
2.3.x get a fix by asking for its version:

```bash
curl -fsSL https://durable-workflow.com/install.sh | VERSION=2.3.10 sh
```

## Vulnerable dependencies

GitHub's dependency alerts cover only the default branch. The
`maintenance-advisories.yml` workflow on `main` checks this branch's
`composer.lock` against the GitHub Advisory Database every day and opens an
issue when a locked version is affected. To check by hand, run
`composer audit --locked`.

The PHP and OpenSSL versions inside the standalone binaries are pinned in
`release.yml` and
[`standalone-dependencies.json`](../scripts/ci/standalone-dependencies.json).
No alert covers them, so check their security releases too.

## Build tooling

The local standalone builder (`make binary`) acquires SPC through the fixed upstream
release identities in [spc-artifact.py](../scripts/ci/spc-artifact.py). It verifies
the compressed archive and extracted binary for all four recorded platforms,
and publishes caches atomically without replacing an existing file. Linux
execution requires Python 3, sealed memory descriptors and bubblewrap at
`/usr/bin/bwrap` with working unprivileged user namespaces. One sealed copy
supplies every download, build and combine call through a private read-only
mount, including the embedded PHP loader's self-reads. `build.yml` runs these
controls in its `container-controls` job. The namespace helper must be owned by
root without setuid, setgid or file capabilities. The SPC process receives
only `PATH`, `HOME`, `TMPDIR`, `SOURCE_DATE_EPOCH` and fixed `LC_ALL=C`.

`make binary` refuses to run on macOS. `release.yml` builds the macOS binary.
The controls above bind the SPC component only. PHP, downloaded libraries and
each build host have their own checks.

The PHAR smoke caller has a separate [runtime profile](../docker/php-ci/phar.ini)
and [launcher](../scripts/ci/run-php-phar-container.sh). Its host controls and Box
artifact stay read-only. Only dependencies, build output, generated build
metadata and private runtime data are writable. The setup reuses the accepted
PHP image build source, then independently probes the PHAR settings and runs
the TLS and replacement controls. Source preparation alone does not qualify
the hosted caller or the separate reproducibility and release paths.

Standalone release builds use the reviewed [dependency source policy](../scripts/ci/standalone-dependencies.json).
The workflow verifies the OpenSSL archive before compilation and checks the
produced runtime. Each release includes
per-platform `.dependencies.json` inventories in the normal checksum and
attestation set, recording PHP, OpenSSL, libcurl and available library versions.

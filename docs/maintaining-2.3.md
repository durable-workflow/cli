# Maintaining 2.3.x

`dw` has been a Rust program since 2.5.0. The 2.3.x line is the earlier PHP
implementation, published as `dw.phar` and standalone binaries. It receives
security fixes until 2027-02-28.

Its source, CI and release workflow live on the
[`2.3.x`](https://github.com/durable-workflow/cli/tree/2.3.x) branch. Follow
[the guide on that branch](https://github.com/durable-workflow/cli/blob/2.3.x/docs/maintaining-2.3.md)
to build, test and release a fix. Open the pull request against `2.3.x`, and tag
the release on that branch. The release workflow on `main` refuses versions
before 2.5.0.

GitHub reports vulnerable dependencies for `main` only. The daily
[`maintenance-advisories.yml`](../.github/workflows/maintenance-advisories.yml)
workflow checks the Composer dependencies locked on `2.3.x` and opens an issue
when one is affected.

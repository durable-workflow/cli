# Durable Workflow CLI 2.3.x

This branch holds the PHP implementation of `dw`, published as `dw.phar` and
the 2.3.x standalone binaries. It receives security fixes until 2027-02-28.

`dw` has been a Rust program since 2.5.0. To install or use the CLI, start from
the [main README](https://github.com/durable-workflow/cli#readme). To move from
`dw.phar`, follow the
[2.5.0 notes](https://github.com/durable-workflow/cli/blob/main/docs/release-notes/2.5.0.md).

## Work on this branch

You need PHP 8.2 or later with Composer.

```bash
composer install
composer test
make phar
```

`make help` lists the other targets. [Maintaining 2.3.x](docs/maintaining-2.3.md)
covers a security fix from the pull request to the release.

The [command reference](docs/cli-reference.md) and the
[distribution policy](docs/distribution.md) describe these releases.

## License

MIT

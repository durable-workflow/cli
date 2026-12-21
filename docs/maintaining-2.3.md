# Maintaining 2.3.x

`dw` has been a Rust program since 2.5.0. The 2.3.x line is the earlier PHP
implementation, published as `dw.phar`. It receives security fixes until
2027-02-28. This page is for maintainers building one of those fixes.

```bash
composer install
composer test
make phar
```

Run `make help` for the complete local development surface.

The PHP maintenance standalone builder acquires SPC through the fixed upstream
release identities in [spc-artifact.py](../scripts/ci/spc-artifact.py). It verifies
the compressed archive and extracted binary for all four recorded platforms,
and publishes caches atomically without replacing an existing file. Linux
execution requires Python 3, sealed memory descriptors and bubblewrap at
`/usr/bin/bwrap` with working unprivileged user namespaces. One sealed copy
supplies every download, build and combine call through a private read-only
mount, including the embedded PHP loader's self-reads. These controls run in
the existing Python parity test lane. The namespace helper must be owned by
root without setuid, setgid or file capabilities. The SPC process receives
only `PATH`, `HOME`, `TMPDIR`, `SOURCE_DATE_EPOCH` and fixed `LC_ALL=C`.

The legacy macOS standalone builder refuses execution. Use the supported native
Rust CLI or a qualified Linux legacy build. Native Rust CLI macOS releases are
unaffected. This binds the SPC component only. PHP, downloaded libraries, build
caches and each host platform still require their applicable toolchain
qualification.

The PHAR smoke caller has a separate [runtime profile](../docker/php-ci/phar.ini)
and [launcher](../scripts/ci/run-php-phar-container.sh). Its host controls and Box
artifact stay read-only. Only dependencies, build output, generated build
metadata and private runtime data are writable. The setup reuses the accepted
PHP image build source, then independently probes the PHAR settings and runs
the TLS and replacement controls. Source preparation alone does not qualify
the hosted caller or the separate reproducibility and legacy release paths.

Standalone release builds use the reviewed [dependency source policy](../scripts/ci/standalone-dependencies.json).
The workflow verifies the OpenSSL archive before compilation and checks the
produced runtime after both cold builds and cache restores. Each release includes
per-platform `.dependencies.json` inventories in the normal checksum and
attestation set, recording PHP, OpenSSL, libcurl and available library versions.

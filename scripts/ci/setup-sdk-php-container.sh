#!/usr/bin/env bash
# Prepare sdk-php's own PHP container for its live tests, in a checkout of sdk-php.
#
#   scripts/ci/setup-sdk-php-container.sh CHECKOUT
#
# The container is built only from the files below, with the contents they had when
# they were reviewed. They name the PHP and Composer images by digest. The review is in
# qualification/composer-container-trust.json of durable-workflow/.github, which also
# binds this script. If a release of sdk-php changes one of the files, this stops:
# compare the change, then update the sums here and the script's sum there.
set -euo pipefail

cd "${1:?Usage: setup-sdk-php-container.sh CHECKOUT}"
sha256sum --check --strict --quiet <<'SUMS'
77afbcb7937677f268f626472f8cf3fef5c8a7384e743df09e081d38279383e1  .dockerignore
a80aaa7491b0dbf2d66484964919f53b192e4fb97720c3549abd23bbd027f840  docker/brotli/install-vendor.sh
580cc465e349f3872eca592355294e7320fe7f1a4560ff5d4c83d5900921c00e  docker/brotli/verify-runtime.php
3353927d206aaf5e63157e46be715c6cbee46bac777e29f8f9e25c4c1f656667  docker/brotli/verify-system-brotli.c
e064953e075ddb99fb7b48ad29e215f2dfa075812c127eb1d6ab680e9920fba2  docker/brotli/version
81d23fbbee7e4ee97ca14df9d17982aa664335b94499c5019662259fe0387eaa  docker/php-ci/Dockerfile
c16c2c06252b1b179ccab41876ce76a30febf8a6fd5d92234a2bbed54d7be222  docker/php-ci/Dockerfile.81
656a644d0a5392488dd843614c40c763a950294e4af6eee124c919930a21a72f  docker/php-ci/ci-defaults.ini
529c282e7422202bf25565431a6391de388f86dfe5bfd6c75cf21daa56ffa75e  docker/php-ci/verify-php-trust.php
08197860a158137d56662ac3d08b40661494f9ef743702a2ab9165c7115027e4  scripts/ci/php-container-images.json
a9c792a8746340854d5327d02bc0b0f7c8634b4ab2f74b64e0fb5b42e2903a90  scripts/ci/retry-composer-downloads.sh
760fbae6801888a4157ae89264ed67806373f06ec7b8cd25954adbdd38ad5305  scripts/ci/run-php-container.sh
7f475d3664b231340d092e49022e858016fd949d055659d42d329d7bf5a8e8e1  scripts/ci/setup-php-container.sh
c5e6b4a9f27aa16f134055e2c664cd908e80d6570256acd509adade389f34978  tests/ci/test_php_container_isolation.py
d73a2a3c494bd31bd4f8b5215070aa7ff4807c3e4cb75e8b3eb51d2fe057c0ae  tests/ci/test_php_container_tls.py
SUMS
# Either file would change what the image is built from.
for name in docker/php-ci/Dockerfile.dockerignore docker/php-ci/Dockerfile.81.dockerignore; do
  if [[ -e "$name" || -L "$name" ]]; then
    echo "$name isn't reviewed." >&2
    exit 1
  fi
done
exec bash scripts/ci/setup-php-container.sh prepare 8.3

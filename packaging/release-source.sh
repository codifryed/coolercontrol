#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2025 Guy Boldon and contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Builds a reproducible source tarball that also holds the compiled UI, which is not in version
# control (node_modules is not packaged). A local run gives the same checksum.

set -eux

URL="$1"
REF="$2"
# Filename-safe ref: grouped branch names (e.g. chore/foo) would create nested paths
SAFE_REF="${REF//\//-}"

REPO_DIR="$(mktemp -dt 'coolercontrol-XXXX')"
trap 'rm -rf "${REPO_DIR}"' EXIT
TARBALL_FILE=coolercontrol-"${SAFE_REF}".tar.gz

git clone \
    --depth=1 \
    -b "${REF}" \
    "${URL}" \
    "${REPO_DIR}"

pushd "${REPO_DIR}"
# The branch may have moved on since the pipeline started.
CLONED_SHA="$(git rev-parse HEAD)"
if [[ -n ${EXPECTED_SHA-} && ${CLONED_SHA} != "${EXPECTED_SHA}" ]]; then
    echo "${REF} is no longer at ${EXPECTED_SHA}" >&2
    exit 1
fi
SOURCE_DATE_EPOCH=$(git log -1 --pretty=%ct)

pushd coolercontrol-ui
npm ci --prefer-offline
npm exec vite build -- --outDir ../coolercontrold/resources/app --emptyOutDir
rm -rf node_modules
popd
# Reproducible checksums: https://reproducible-builds.org/docs/archives/
tar --sort=name \
    --mtime="@${SOURCE_DATE_EPOCH}" \
    --owner=0 --group=0 --numeric-owner \
    --pax-option=exthdr.name=%d/PaxHeaders/%f,delete=atime,delete=ctime \
    --exclude-vcs \
    --transform "s,^\./,coolercontrol-${SAFE_REF}/," \
    -czf ~1/"${TARBALL_FILE}" .
popd
sha256sum "${TARBALL_FILE}"

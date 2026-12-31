#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Usage: prerelease-local.sh (through `make prerelease-local`)
#
# Runs the prerelease CI jobs in docker on the committed HEAD, never the working tree, and reports
# each under its CI job name. PRERELEASE_ARCHES (default "x86_64 aarch64") picks the architectures,
# aarch64 under QEMU. The branch name may only hold letters, digits, '.', '_', '-' and '/'.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
readonly REPO_ROOT
readonly OUT="${PRERELEASE_OUT:-${REPO_ROOT}/.prerelease}"
readonly IMAGE_TAG="${PRERELEASE_IMAGE_TAG:?set PRERELEASE_IMAGE_TAG to the CI image tag}"
readonly REGISTRY="registry.gitlab.com/coolercontrol/coolercontrol"
readonly ARCHES="${PRERELEASE_ARCHES:-x86_64 aarch64}"
uid="$(id -u)"
gid="$(id -g)"
readonly UID_GID="${uid}:${gid}"

if ! REF="$(git -C "${REPO_ROOT}" symbolic-ref --short -q HEAD)"; then
    echo "check out a branch first: the source tarball is built from a branch" >&2
    exit 1
fi
readonly REF
# The ref reaches shells, so allow only plain branch-name characters.
if [[ ! ${REF} =~ ^[A-Za-z0-9._/-]+$ ]]; then
    echo "unsupported branch name ${REF}: only letters, digits, '.', '_', '-' and '/' are allowed" >&2
    exit 1
fi
readonly SAFE_REF="${REF//\//-}"
if ! git -C "${REPO_ROOT}" diff --quiet HEAD; then
    echo "Note: uncommitted changes are not tested. This checks the committed ${REF}."
fi

rm -rf "${OUT}/export" "${OUT}/sources" "${OUT}/logs"
mkdir -p "${OUT}/export" "${OUT}/sources" "${OUT}/logs"
git -C "${REPO_ROOT}" archive HEAD | tar -x -C "${OUT}/export"

echo "Building the source and vendor tarballs for ${REF}"
# shellcheck disable=SC2016 # expanded in the container, from its environment
docker run --rm -v "${REPO_ROOT}":/git:ro -v "${OUT}/export":/repo:ro -v "${OUT}/sources":/out \
    -e REF="${REF}" -e SAFE_REF="${SAFE_REF}" -e UID_GID="${UID_GID}" \
    "${REGISTRY}/pipeline:${IMAGE_TAG}" bash -c '
        set -e
        git config --global --add safe.directory "*"
        cd /out
        /repo/packaging/release-source.sh file:///git "${REF}"
        mkdir /tmp/vendor
        tar -xzf "coolercontrol-${SAFE_REF}.tar.gz" -C /tmp/vendor --strip-components=1
        make -C /tmp/vendor vendor
        cp /tmp/vendor/coolercontrold-vendor.tar.gz /tmp/vendor/coolercontrol-desktop-vendor.tar.gz /out/
        chown -R "${UID_GID}" /out' >"${OUT}/logs/sources.log" 2>&1 || {
    tail -n 30 "${OUT}/logs/sources.log"
    exit 1
}

# Extra arguments after the image are docker options, such as -e.
run_test() {
    local arch="$1" release="$2" image="$3"
    shift 3
    docker run --rm --platform "linux/${arch}" \
        -v "${OUT}/export":/repo:ro -v "${OUT}/sources":/sources:ro \
        -v "cc-prerelease-ubuntu-${release}-${arch}":/cache -e CARGO_TARGET_DIR=/cache/target "$@" \
        "${image}" bash /repo/.gitlab/scripts/prerelease-test.sh \
        "/sources/coolercontrol-${SAFE_REF}.tar.gz" /sources/coolercontrold-vendor.tar.gz \
        /sources/coolercontrol-desktop-vendor.tar.gz
}

declare -A pids=()
for arch in ${ARCHES}; do
    for release in old latest; do
        env_args=()
        case "${release}" in
        old) image="${REGISTRY}/ubuntu:${IMAGE_TAG}" ;;
        latest)
            image="ubuntu:rolling"
            # As the CI latest jobs: the newest stable Rust, warnings denied.
            env_args=(-e RUST_VERSION=stable -e PRERELEASE_DENY_WARNINGS=1)
            ;;
        *)
            echo "no image for ${release}" >&2
            exit 1
            ;;
        esac
        name="prerelease_ubuntu_${release}_${arch}"
        run_test "${arch}" "${release}" "${image}" "${env_args[@]}" >"${OUT}/logs/${name}.log" 2>&1 &
        pids["${name}"]=$!
    done
done

echo "Running ${!pids[*]}; logs in ${OUT}/logs"
failed=0
for name in $(printf '%s\n' "${!pids[@]}" | sort); do
    if wait "${pids[${name}]}"; then
        echo "PASS ${name}"
    else
        echo "FAIL ${name} (${OUT}/logs/${name}.log)"
        failed=1
    fi
done
exit "${failed}"

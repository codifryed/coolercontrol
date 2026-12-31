#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# prerelease-test.sh - test the daemon and build the desktop app from the shipped source tarballs.
#
# Usage: prerelease-test.sh <source-tarball> <daemon-vendor-tarball> <desktop-vendor-tarball>
#
# Tests what distros build: the source tarball (UI already built in) with the vendored crates,
# offline. First the default suite in release mode, exactly as `make test` runs downstream, then
# the gated tests, which only our own CI runs, then the desktop app's cargo build. Shared by the CI
# prerelease jobs and `make prerelease-local`.
#
# Installs a toolchain on a Debian-family image that has none: RUST_VERSION, or else the build
# images' pinned one. PRERELEASE_DENY_WARNINGS=1 first checks every target with warnings denied,
# for the newest toolchain. CARGO_TARGET_DIR is honoured, so a local run can keep its build.

set -euo pipefail

if [[ $# -ne 3 ]]; then
    echo "usage: $0 <source-tarball> <daemon-vendor-tarball> <desktop-vendor-tarball>" >&2
    exit 2
fi
readonly SOURCE_TARBALL="$1"
readonly DAEMON_VENDOR_TARBALL="$2"
readonly DESKTOP_VENDOR_TARBALL="$3"
REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
readonly REPO_ROOT
# A fixed path, so a cached target directory stays valid between runs.
readonly SOURCE_DIR="${PRERELEASE_SOURCE_DIR:-/tmp/prerelease-src}"

install_toolchain() {
    local rust_version
    rust_version="${RUST_VERSION-}"
    if [[ -z ${rust_version} ]]; then
        rust_version="$(sed -n 's/.*RUST_VERSION=\([0-9][0-9.]*\).*/\1/p;T;q' \
            "${REPO_ROOT}/.gitlab/images/ubuntu/Dockerfile")"
    fi
    if [[ -z ${rust_version} ]]; then
        echo "no RUST_VERSION in .gitlab/images/ubuntu/Dockerfile" >&2
        exit 1
    fi
    apt-get update
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        build-essential ca-certificates curl libdrm-dev pkg-config \
        qt6-base-dev qt6-webengine-dev
    export RUSTUP_HOME="${RUSTUP_HOME:-/usr/local/rustup}"
    export CARGO_HOME="${CARGO_HOME:-/usr/local/cargo}"
    curl -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal \
        --default-toolchain "${rust_version}"
    export PATH="${CARGO_HOME}/bin:${PATH}"
}

if ! command -v cargo >/dev/null; then
    install_toolchain
fi

# shellcheck source=/dev/null
. /etc/os-release
arch="$(uname -m)"
glibc="$(ldd --version | sed -n 1p)"
rustc_version="$(rustc --version)"
echo "Distro - ${PRETTY_NAME}"
echo "Arch - ${arch}"
echo "glibc - ${glibc}"
echo "rustc - ${rustc_version}"

rm -rf "${SOURCE_DIR}"
mkdir -p "${SOURCE_DIR}"
tar -xzf "${SOURCE_TARBALL}" -C "${SOURCE_DIR}" --strip-components=1
tar -xzf "${DAEMON_VENDOR_TARBALL}" -C "${SOURCE_DIR}/coolercontrold"
tar -xzf "${DESKTOP_VENDOR_TARBALL}" -C "${SOURCE_DIR}/coolercontrol-desktop"

if [[ ${PRERELEASE_DENY_WARNINGS-} == 1 ]]; then
    # From the source tree, so cargo finds the vendored crates.
    (
        cd "${SOURCE_DIR}/coolercontrold"
        RUSTFLAGS="-Dwarnings" cargo check --locked --all-targets
        RUSTFLAGS="-Dwarnings" cargo check --locked --all-targets --features gated-tests
        cd "${SOURCE_DIR}/coolercontrol-desktop"
        RUSTFLAGS="-Dwarnings" cargo check --locked --all-targets
        RUSTFLAGS="-Dwarnings" cargo check --locked --all-targets --features gated-tests
    )
fi

# Distro builds do not deny warnings, and a newer compiler's warnings are not test failures.
export RUSTFLAGS=""
make -C "${SOURCE_DIR}/coolercontrold" test
make -C "${SOURCE_DIR}/coolercontrold" test FEATURES="--features gated-tests"

make -C "${SOURCE_DIR}/coolercontrol-desktop" build
make -C "${SOURCE_DIR}/coolercontrol-desktop" test
make -C "${SOURCE_DIR}/coolercontrol-desktop" test FEATURES="--features gated-tests"
"${SOURCE_DIR}/coolercontrol-desktop/target/release/coolercontrol" --version
QT_QPA_PLATFORM=offscreen "${SOURCE_DIR}/coolercontrol-desktop/target/release/coolercontrol-window" --version
"${SOURCE_DIR}/coolercontrol-desktop/target/release/coolercontrol-mini" --version

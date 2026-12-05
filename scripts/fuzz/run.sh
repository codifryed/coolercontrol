#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# run.sh - fuzz the code that parses untrusted input, with cargo-fuzz (libFuzzer).
#
# Usage:  make fuzz                              (from the repository root)
#         FUZZ_TIME=600 make fuzz                seconds per target, 60 by default
#         FUZZ_TARGETS=lcd_image make fuzz       a space-separated subset of the targets
#
# The targets live in coolercontrold/fuzz, a cargo workspace of its own, so the daemon's build
# and CI never compile them. Each run starts from the committed seeds in fuzz/seeds/<target>
# and grows a local corpus in fuzz/corpus/<target>, which later runs reuse.
#
# Fails when a target panics, hangs past FUZZ_TIMEOUT seconds on one input, or uses more than
# FUZZ_RSS_MB of memory. libFuzzer saves the input to fuzz/artifacts/<target>/ and prints the
# command that replays it.
#
# cargo-fuzz needs nightly's -Z flags. The dev container (ccont) has no nightly: its Arch stable
# rustc ships the sanitizer runtimes, so RUSTC_BOOTSTRAP unlocks the flags there instead. Its
# builds go to fuzz/target/ccont, apart from the host's nightly builds. Leak checks are off there:
# under that build LeakSanitizer flags imagequant's per-thread buffers, which a replay and memory
# use over repeated runs both show are not leaked.

set -euo pipefail

repo_root=$(cd "$(dirname "$0")/../.." && pwd)
readonly repo_root
readonly fuzz_dir="${repo_root}/coolercontrold/fuzz"
readonly fuzz_time=${FUZZ_TIME:-60}
# A request is a hang long before this: an upload is processed while the client waits.
readonly fuzz_timeout=${FUZZ_TIMEOUT:-10}
readonly fuzz_rss_mb=${FUZZ_RSS_MB:-2048}
# Large enough for an input to grow real structure, small enough to keep runs fast.
readonly fuzz_max_len=${FUZZ_MAX_LEN:-16384}
if [[ ${CC_DEV_CONTAINER-} == 1 ]]; then
    readonly cargo_fuzz=(env RUSTC_BOOTSTRAP=1 CARGO_TARGET_DIR="${fuzz_dir}/target/ccont" cargo fuzz)
    readonly detect_leaks=0
else
    readonly cargo_fuzz=(cargo +nightly fuzz)
    readonly detect_leaks=1
fi

die() {
    echo "fuzz: $*" >&2
    exit 1
}

check_prerequisites() {
    if [[ ${CC_DEV_CONTAINER-} != 1 ]]; then
        command -v rustup >/dev/null || die "rustup not found"
        rustup run nightly rustc --version >/dev/null 2>&1 ||
            die "the nightly toolchain is missing. Install it with: rustup toolchain install nightly"
    fi
    "${cargo_fuzz[@]}" --version >/dev/null 2>&1 ||
        die "cargo-fuzz is missing. Install it with: cargo install cargo-fuzz --locked"
}

list_targets() {
    if [[ -n ${FUZZ_TARGETS-} ]]; then
        echo "${FUZZ_TARGETS}"
    else
        (cd "${fuzz_dir}" && "${cargo_fuzz[@]}" list)
    fi
}

# Runs one target for fuzz_time seconds. Returns non-zero when libFuzzer found a failure.
run_target() {
    local target=$1
    mkdir -p "${fuzz_dir}/corpus/${target}"
    echo "Fuzzing ${target} for ${fuzz_time}s..."
    # The first corpus dir takes new inputs, so the committed seeds stay as they are.
    (cd "${fuzz_dir}" && "${cargo_fuzz[@]}" run "${target}" \
        "corpus/${target}" "seeds/${target}" -- \
        -max_total_time="${fuzz_time}" \
        -timeout="${fuzz_timeout}" \
        -rss_limit_mb="${fuzz_rss_mb}" \
        -max_len="${fuzz_max_len}" \
        -detect_leaks="${detect_leaks}" \
        -print_final_stats=1)
}

main() {
    check_prerequisites
    local failed=()
    local target
    # shellcheck disable=SC2310 # A failed target is collected, so the others still run.
    for target in $(list_targets); do
        run_target "${target}" || failed+=("${target}")
    done
    if [[ ${#failed[@]} -gt 0 ]]; then
        die "failures in: ${failed[*]}. Inputs are in ${fuzz_dir}/artifacts/"
    fi
    echo "No failures."
}

main "$@"

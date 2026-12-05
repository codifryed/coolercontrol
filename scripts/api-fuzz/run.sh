#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# run.sh - fuzz the daemon's REST API with Schemathesis, against a sandboxed debug daemon.
#
# Usage:  make api-fuzz                         (from the repository root)
#         API_FUZZ_MAX_EXAMPLES=200 make api-fuzz
#         API_FUZZ_SEED=1234 make api-fuzz       repeat an earlier run's generated inputs
#         API_FUZZ_ARGS='--include-tag profile' make api-fuzz
#
# The daemon must think it is root, and must never drive real fans while random input reaches
# it. So it runs in a user namespace (root in name only, with no privileges on the host), with
# /sys mounted read-only in its own mount namespace, liquidctl off, and its config, data,
# plugin and service dirs in a fresh temp dir. It still reads the host's sensors, but every
# write to /sys fails with EROFS, which leaves the hardware and an installed daemon undisturbed.
# NVIDIA fans have two more paths. nvidia-settings is hidden in the namespace and gets no X
# cookie. NVML writes need CAP_SYS_ADMIN in the host namespace, which the daemon lacks.
#
# A debug build is used on purpose: debug_assert! and integer overflow checks turn silent
# bugs into panics that the run reports.
#
# Fails when Schemathesis reports a failure, when the daemon dies, or when it logs a panic.
# Reports and the daemon log go to coolercontrold/target/api-fuzz/. To replay a failure by its
# test case ID: cd coolercontrold/target && uvx --from schemathesis==4.35.0 st replay <id>

set -euo pipefail

readonly SCHEMATHESIS_VERSION=4.35.0
readonly BASIC_USER=CCAdmin
readonly DEFAULT_PASSWORD=coolAdmin
readonly STARTUP_TIMEOUT_SECS=90

repo_root=$(cd "$(dirname "$0")/../.." && pwd)
readonly repo_root
readonly config_file="${repo_root}/scripts/api-fuzz/schemathesis.toml"
readonly spec_file="${repo_root}/openapi/openapi.json"
readonly out_dir="${repo_root}/coolercontrold/target/api-fuzz"
readonly port=${API_FUZZ_PORT:-21987}
readonly base_url="http://127.0.0.1:${port}"

die() {
    echo "api-fuzz: $*" >&2
    exit 1
}

check_prerequisites() {
    command -v uvx >/dev/null || die "uvx not found. Install uv: https://docs.astral.sh/uv/"
    command -v curl >/dev/null || die "curl not found"
    command -v python3 >/dev/null || die "python3 not found"
    unshare --user --map-root-user true 2>/dev/null ||
        die "unprivileged user namespaces are disabled (kernel.unprivileged_userns_clone)"
    if curl -s --max-time 1 "${base_url}/handshake" >/dev/null; then
        die "port ${port} is already serving. Set API_FUZZ_PORT to a free port."
    fi
}

# The dev container (ccont) names its own build command and target dir, which keep its builds
# apart from the host's. The same build serves `make dev-run` there.
build_daemon() {
    echo "Building the debug daemon..."
    local build_cmd
    read -r -a build_cmd <<<"${CC_CARGO_BUILD:-cargo build}"
    (cd "${repo_root}/coolercontrold" && "${build_cmd[@]}" --locked --quiet)
    local target_dir
    if [[ -n ${CC_TARGET_DIR-} ]]; then
        target_dir="${repo_root}/coolercontrold/${CC_TARGET_DIR}"
    else
        target_dir=$(cd "${repo_root}/coolercontrold" &&
            cargo metadata --format-version 1 --no-deps |
            python3 -I -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
    fi
    daemon_bin="${target_dir}/debug/coolercontrold"
    [[ -x ${daemon_bin} ]] || die "no daemon binary at ${daemon_bin}"
}

prepare_sandbox_dirs() {
    sandbox=$(mktemp -d -t cc-api-fuzz.XXXXXX)
    mkdir -p "${sandbox}/config" "${sandbox}/data" "${sandbox}/service"
    # The default config with liquidctl off: hidraw devices can be writable by the desktop
    # user, so a read-only /sys alone would not stop liquidctl from driving them.
    sed 's/^liquidctl_integration = true$/liquidctl_integration = false/' \
        "${repo_root}/coolercontrold/daemon/resources/config-default.toml" \
        >"${sandbox}/config/config.toml"
    grep -q '^liquidctl_integration = false$' "${sandbox}/config/config.toml" ||
        die "could not turn liquidctl off in the sandbox config"
    rm -rf "${out_dir}"
    mkdir -p "${out_dir}"
}

start_daemon() {
    echo "Starting the sandboxed daemon on ${base_url}..."
    # `unshare` without --fork, then `exec`, keeps the daemon on the PID that $! names.
    # The inner shell expands $0 and $PATH itself, so the single quotes are intended.
    # shellcheck disable=SC2016
    env CC_CONFIG_DIR="${sandbox}/config" CC_DATA_DIR="${sandbox}/data" \
        CC_SERVICE_DIR="${sandbox}/service" CC_PORT="${port}" CC_HOST_IP4=127.0.0.1 CC_HOST_IP6= \
        CC_DBUS=0 CC_DEVICE_EVENTS=0 CC_SENSORS_DETECT=0 CC_SERVICE_MANAGER=0 CC_LOG=info \
        DISPLAY= XAUTHORITY=/dev/null \
        unshare --user --map-root-user --mount --propagation private \
        sh -c 'mount --rbind /sys /sys && mount -o remount,bind,ro /sys || exit 1
            # /dev/null over every nvidia-settings on PATH: running it then fails.
            IFS=:
            for dir in $PATH; do
                if [ -e "${dir}/nvidia-settings" ]; then
                    mount --bind /dev/null "${dir}/nvidia-settings" || exit 1
                fi
            done
            unset IFS
            exec "$0"' \
        "${daemon_bin}" >"${out_dir}/daemon.log" 2>&1 &
    daemon_pid=$!
    local waited=0
    until curl -sf --max-time 1 "${base_url}/handshake" >/dev/null; do
        kill -0 "${daemon_pid}" 2>/dev/null || die "the daemon exited at startup, see ${out_dir}/daemon.log"
        ((waited++ < STARTUP_TIMEOUT_SECS * 2)) || die "the daemon did not answer within ${STARTUP_TIMEOUT_SECS}s"
        sleep 0.5
    done
}

stop_daemon() {
    if [[ -n ${daemon_pid-} ]] && kill -0 "${daemon_pid}" 2>/dev/null; then
        kill -TERM "${daemon_pid}"
        wait "${daemon_pid}" 2>/dev/null || true
    fi
    if [[ -n ${sandbox-} ]]; then
        rm -rf "${sandbox}"
    fi
}

# Logs in for a session cookie, which the session-only operations need, then creates a write
# token for everything else.
create_credentials() {
    local cookies="${sandbox}/cookies"
    curl -sf -c "${cookies}" -u "${BASIC_USER}:${DEFAULT_PASSWORD}" -X POST "${base_url}/login" >/dev/null ||
        die "login with the default password failed"
    # curl marks HttpOnly cookies with a prefix that would read as a comment.
    API_FUZZ_SESSION=$(sed 's/^#HttpOnly_//' "${cookies}" | awk '!/^#/ && NF == 7 {print $7}')
    [[ -n ${API_FUZZ_SESSION} ]] || die "the login set no session cookie"
    token=$(curl -sf -b "${cookies}" -H 'Content-Type: application/json' \
        -d '{"label":"api-fuzz","write_access":true}' "${base_url}/tokens" |
        python3 -I -c 'import json, sys; print(json.load(sys.stdin)["token"])') ||
        die "creating the access token failed"
}

run_schemathesis() {
    local args=(
        run "${spec_file}"
        --url "${base_url}"
        --report junit --report-dir "${out_dir}"
    )
    if [[ -n ${API_FUZZ_MAX_EXAMPLES-} ]]; then
        args+=(--max-examples "${API_FUZZ_MAX_EXAMPLES}")
    fi
    if [[ -n ${API_FUZZ_SEED-} ]]; then
        args+=(--seed "${API_FUZZ_SEED}")
    fi
    # Word splitting is the point: extra flags arrive as one string from make.
    # shellcheck disable=SC2206
    args+=(${API_FUZZ_ARGS-})
    # Schemathesis keeps its .schemathesis/ store (failing inputs to try first, `st replay`
    # data) in the working directory, so it runs from the gitignored target dir.
    # The config hands the credentials to each security scheme, so a check can leave one out.
    (
        cd "${repo_root}/coolercontrold/target"
        API_FUZZ_TOKEN=${token} API_FUZZ_SESSION=${API_FUZZ_SESSION} \
            uvx --quiet --from "schemathesis==${SCHEMATHESIS_VERSION}" \
            st --config-file "${config_file}" "${args[@]}"
    )
}

check_daemon_survived() {
    local status=0
    if kill -0 "${daemon_pid}" 2>/dev/null && curl -sf --max-time 5 "${base_url}/handshake" >/dev/null; then
        echo "The daemon survived the run."
    else
        echo "api-fuzz: the daemon died during the run, see ${out_dir}/daemon.log" >&2
        status=1
    fi
    if grep -q 'panicked' "${out_dir}/daemon.log"; then
        echo "api-fuzz: the daemon logged a panic:" >&2
        # awk, not grep -A: some systems' grep is BusyBox, which lacks it.
        awk '/panicked/ { lines = 4 } lines-- > 0' "${out_dir}/daemon.log" >&2
        status=1
    fi
    return "${status}"
}

main() {
    check_prerequisites
    build_daemon
    prepare_sandbox_dirs
    trap stop_daemon EXIT
    start_daemon
    create_credentials
    # Both run to the end whatever the other reports, so set -e is meant to be off for them.
    local fuzz_status=0
    # shellcheck disable=SC2310
    run_schemathesis || fuzz_status=$?
    local daemon_status=0
    # shellcheck disable=SC2310
    check_daemon_survived || daemon_status=1
    echo "Reports and the daemon log: ${out_dir}"
    if ((fuzz_status != 0 || daemon_status != 0)); then
        exit 1
    fi
}

main "$@"

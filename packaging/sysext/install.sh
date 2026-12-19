#!/bin/sh
# SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Install CoolerControl as systemd-sysext images on an atomic distro, with daily updates.
#
#   curl -fsSL https://sysext.coolercontrol.org/install.sh | sudo sh
#   curl -fsSL https://sysext.coolercontrol.org/install.sh | sudo sh -s -- --daemon-only
#   curl -fsSL https://sysext.coolercontrol.org/install.sh | sudo sh -s -- --uninstall
#
# Safe to re-run: it rewrites its own files and installs exactly the requested images.
# Uninstall keeps the configuration in /etc/coolercontrol.
set -eu

SYSEXT_URL=${SYSEXT_URL:-https://sysext.coolercontrol.org}
KEY_FPR=${KEY_FPR:-21B89EAEA5DAC4FBC7C09333668189E5007F5A8D}
PUBRING=/etc/systemd/import-pubring.gpg
SYSUPDATE=/usr/lib/systemd/systemd-sysupdate
UNIT_DIR=/etc/systemd/system
# SteamOS resets /etc on OS updates except for paths listed in this directory.
STEAMOS_KEEP_DIR=/etc/atomic-update.conf.d

log() { printf '==> %s\n' "$*"; }
die() {
    printf 'coolercontrol sysext: %s\n' "$*" >&2
    exit 1
}

fetch() {
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL "$1" -o "$2"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$2" "$1"
    else
        die "neither curl nor wget is available"
    fi
}

write_transfer() {
    mkdir -p "/etc/sysupdate.$1.d"
    # The "_" separators keep each name's pattern from matching the other's files.
    cat >"/etc/sysupdate.$1.d/$1.transfer" <<EOF
[Source]
Type=url-file
Path=${SYSEXT_URL}/
MatchPattern=$1_@v_%a.raw

[Target]
Type=regular-file
Path=/var/lib/extensions.d
MatchPattern=$1_@v_%a.raw
CurrentSymlink=/var/lib/extensions/$1.raw
InstancesMax=2
EOF
}

write_units() {
    cat >"${UNIT_DIR}/coolercontrol-sysupdate@.service" <<'EOF'
[Unit]
Description=Update the %i system extension
Wants=network-online.target
After=network-online.target

[Service]
Type=oneshot
# Started from a unit, systemd-pull runs as systemd_importd_t, which Fedora denies reading its
# own vendor keyring (labeled init_exec_t), so every pull fails. Checked on Fedora 45.
SELinuxContext=-system_u:system_r:unconfined_t:s0
# sysupdate exits 0 with nothing new, so the moved symlink gates the refresh and restart.
# systemd 262 and later refresh on their own after an update.
ExecStart=/bin/sh -c 'link=/var/lib/extensions/%i.raw; \
    before=$$(readlink "$$link"); \
    /usr/lib/systemd/systemd-sysupdate --component=%i update || exit; \
    [ "$$(readlink "$$link")" != "$$before" ] || exit 0; \
    /usr/bin/systemd-sysext refresh || exit; \
    [ %i != coolercontrold ] || /usr/bin/systemctl try-restart coolercontrold.service || :'
EOF
    cat >"${UNIT_DIR}/coolercontrol-sysupdate@.timer" <<'EOF'
[Unit]
Description=Daily update check for the %i system extension

[Timer]
OnCalendar=daily
RandomizedDelaySec=6h
Persistent=true

[Install]
WantedBy=timers.target
EOF
}

write_steamos_keep() {
    [ -d "${STEAMOS_KEEP_DIR}" ] || return 0
    cat >"${STEAMOS_KEEP_DIR}/coolercontrol.conf" <<EOF
/etc/coolercontrol/**
/etc/sysupdate.coolercontrold.d/*
/etc/sysupdate.coolercontrol.d/*
${PUBRING}
${UNIT_DIR}/coolercontrol-sysupdate@.service
${UNIT_DIR}/coolercontrol-sysupdate@.timer
${UNIT_DIR}/timers.target.wants/coolercontrol-sysupdate@*.timer
${UNIT_DIR}/sysinit.target.wants/systemd-sysext.service
EOF
}

import_key() {
    command -v gpg >/dev/null 2>&1 || die "gpg is required to import the signing key"
    tmp=$(mktemp -d)
    fetch "${SYSEXT_URL}/coolercontrol.asc" "${tmp}/key.asc"
    # The import takes every key in the file, so it must hold only ours.
    fpr=$(gpg --show-keys --with-colons "${tmp}/key.asc" |
        awk -F: '$1 == "pub" { n++; p = 1; next } $1 == "fpr" && p { f = $10; p = 0 }
            END { if (n == 1) print f }')
    [ "${fpr}" = "${KEY_FPR}" ] || {
        rm -rf "${tmp}"
        die "signing key file must hold only the key ${KEY_FPR}"
    }
    # Merged, not replaced: other images on this host may trust other keys.
    gpg --quiet --batch --homedir "${tmp}" --no-default-keyring --keyring "${PUBRING}" \
        --import "${tmp}/key.asc"
    rm -rf "${tmp}"
}

remove_component() {
    systemctl disable --now "coolercontrol-sysupdate@$1.timer" >/dev/null 2>&1 || true
    rm -rf "/etc/sysupdate.$1.d"
    rm -f "/var/lib/extensions/$1.raw" /var/lib/extensions.d/"$1"_*.raw
}

uninstall() {
    log "removing the images and update timers"
    remove_component coolercontrold
    remove_component coolercontrol
    rm -f "${UNIT_DIR}/coolercontrol-sysupdate@.service" \
        "${UNIT_DIR}/coolercontrol-sysupdate@.timer" "${STEAMOS_KEEP_DIR}/coolercontrol.conf"
    systemctl daemon-reload
    systemd-sysext refresh >/dev/null 2>&1 || die "unmerging the images failed, see: systemd-sysext status"
    # After the unmerge the old daemon process keeps running until stopped.
    systemctl stop coolercontrold.service 2>/dev/null || true
    if command -v gpg >/dev/null 2>&1 && [ -f "${PUBRING}" ]; then
        tmp=$(mktemp -d)
        gpg --quiet --batch --yes --homedir "${tmp}" --no-default-keyring \
            --keyring "${PUBRING}" --delete-keys "${KEY_FPR}" 2>/dev/null || true
        rm -rf "${tmp}"
    fi
    log "done, the configuration in /etc/coolercontrol was kept"
}

uid=$(id -u)
[ "${uid}" -eq 0 ] || die "must run as root, try piping to 'sudo sh' instead of 'sh'"

components="coolercontrold coolercontrol"
desktop=1
case ${1-} in
"") ;;
--daemon-only)
    components=coolercontrold
    desktop=0
    ;;
--uninstall)
    uninstall
    exit 0
    ;;
*) die "unknown option '$1', expected --daemon-only or --uninstall" ;;
esac

arch=$(uname -m)
case ${arch} in
x86_64) ;;
aarch64)
    if [ "${desktop}" -eq 1 ]; then
        log "the desktop app is published for x86_64 only, installing the daemon"
        components=coolercontrold
        desktop=0
    fi
    ;;
*) die "images are published for x86_64 and aarch64 only, this is ${arch}" ;;
esac
command -v systemd-sysext >/dev/null 2>&1 || die "systemd-sysext is not available"
[ -x "${SYSUPDATE}" ] || die "systemd-sysupdate is not available"
[ -x /usr/lib/systemd/systemd-pull ] ||
    die "systemd-pull is not available (Fedora ships it in systemd-container)"
# Two daemons on the same devices contend for them.
if [ -e /usr/bin/coolercontrold ] && [ ! -L /var/lib/extensions/coolercontrold.raw ]; then
    die "CoolerControl is already installed as a package, remove it first"
fi

log "importing the signing key into ${PUBRING}"
import_key

log "writing update configuration"
for c in ${components}; do
    write_transfer "${c}"
done
[ "${desktop}" -eq 1 ] || remove_component coolercontrol
write_units
write_steamos_keep
mkdir -p /var/lib/extensions /var/lib/extensions.d
if command -v restorecon >/dev/null 2>&1; then
    restorecon -RF /var/lib/extensions /var/lib/extensions.d
fi
systemctl daemon-reload
systemctl enable systemd-sysext.service >/dev/null 2>&1

for c in ${components}; do
    log "installing ${c}"
    systemctl enable --now "coolercontrol-sysupdate@${c}.timer" >/dev/null 2>&1
    systemctl start "coolercontrol-sysupdate@${c}.service" ||
        die "installing ${c} failed, see: journalctl -u coolercontrol-sysupdate@${c}.service"
done
# The update unit refreshes only when a version changed, so an image this run removed or one
# already current but unmerged needs this.
systemd-sysext refresh >/dev/null 2>&1 || die "merging the images failed, see: systemd-sysext status"
log "done, open CoolerControl from the app menu or at http://localhost:11987"

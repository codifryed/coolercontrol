#!/bin/sh
# SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Checks built sysext images without merging them, on the architecture they were built for:
# the daemon and its bundled Python run, and every bundled Qt library the desktop app needs is
# in the image. The desktop app image is checked when present; arm64 builds none.
#
#   smoke.sh <dir holding coolercontrold.raw and optionally coolercontrol.raw>
set -eu
dir=$(realpath "$1")
work=$(mktemp -d)
trap 'rm -rf "${work}"' EXIT

case $(uname -m) in
x86_64) arch=x86-64 ;;
aarch64) arch=arm64 ;;
*) arch=unknown ;;
esac
names=coolercontrold
[ ! -e "${dir}/coolercontrol.raw" ] || names="${names} coolercontrol"
for name in ${names}; do
    unsquashfs -q -no-xattrs -d "${work}/${name}" "${dir}/${name}.raw" >/dev/null
    release="${work}/${name}/usr/lib/extension-release.d/extension-release.${name}"
    grep -qx 'ID=_any' "${release}"
    grep -qx "ARCHITECTURE=${arch}" "${release}" || {
        echo "${name}.raw is not built for ${arch}" >&2
        exit 1
    }
done

d="${work}/coolercontrold/usr/lib/coolercontrold"
APPDIR=${d} "${d}/usr/bin/coolercontrold" --version
"${d}/usr/bin/python3" -c 'import liquidctl, hid, usb, smbus, PIL; print("liquidctl", liquidctl.__version__)'

[ -d "${work}/coolercontrol" ] || exit 0

# Host libraries are expected to be missing here; bundled ones never.
app="${work}/coolercontrol/usr/lib/coolercontrol"
missing=$(find "${app}/bin" "${app}/libexec" "${app}/lib" "${app}/plugins" -type f \
    ! -name qt.conf -exec ldd {} + 2>/dev/null | awk '/not found/ && $1 ~ /^lib(Qt6|icu)/ { print $1 }' |
    sort -u)
[ -z "${missing}" ] || {
    echo "bundled libraries missing from the desktop app image: ${missing}" >&2
    exit 1
}
echo "desktop app image: no bundled library missing"

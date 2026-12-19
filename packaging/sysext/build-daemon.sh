#!/bin/sh
# SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Builds coolercontrold.raw, the daemon systemd-sysext image (ID=_any).
#
#   build-daemon.sh <out dir>
#
# Run from the repo root after `make build-daemon`, on the oldest glibc we support and the
# target architecture. Bundles a python-appimage interpreter (PYTHON_APPIMAGE) with liquidctl
# from PyPI.
set -eu
machine=$(uname -m)
case ${machine} in
x86_64) arch=x86-64 ;;
aarch64) arch=arm64 ;;
*)
    echo "build-daemon.sh: unsupported architecture ${machine}" >&2
    exit 1
    ;;
esac
out=$(realpath "$1")
self=$(realpath "$0")
here=$(dirname "${self}")
python=${PYTHON_APPIMAGE:-/opt/sysext/python.AppImage}
name=coolercontrold
work=$(mktemp -d)
trap 'rm -rf "${work}"' EXIT

root="${work}/root"
mkdir -p "${root}/usr/lib" "${root}/usr/bin" \
    "${root}/usr/lib/systemd/system/multi-user.target.d" \
    "${root}/usr/lib/extension-release.d" "${root}/usr/lib/tmpfiles.d" \
    "${root}/usr/share/applications" "${root}/usr/share/icons/hicolor/scalable/apps"

cp "${python}" "${work}/python.AppImage"
chmod +x "${work}/python.AppImage"
(cd "${work}" && ./python.AppImage --appimage-extract >/dev/null)
"${work}/squashfs-root/AppRun" -s -m pip install --upgrade --no-warn-script-location \
    --no-cache-dir --quiet liquidctl
mv "${work}/squashfs-root" "${root}/usr/lib/${name}"
# The AppImage extracts its directories owner-only.
chmod -R u+rwX,go+rX,go-w "${root}/usr/lib/${name}"
# AppImage-only entries.
rm -f "${root}/usr/lib/${name}/AppRun" "${root}/usr/lib/${name}/.DirIcon" \
    "${root}/usr/lib/${name}"/*.desktop "${root}/usr/lib/${name}"/*.png
install -m 755 coolercontrold/target/release/coolercontrold "${root}/usr/lib/${name}/usr/bin/"

# APPDIR makes the daemon use the bundled Python for liqctld.
cat >"${root}/usr/bin/coolercontrold" <<'W'
#!/bin/sh
export APPDIR=/usr/lib/coolercontrold
exec /usr/lib/coolercontrold/usr/bin/coolercontrold "$@"
W
chmod 755 "${root}/usr/bin/coolercontrold"

install -m 644 packaging/systemd/coolercontrold.service "${root}/usr/lib/systemd/system/"
# Upholds= starts the daemon at boot and right after a live merge.
printf '[Unit]\nUpholds=coolercontrold.service\n' \
    >"${root}/usr/lib/systemd/system/multi-user.target.d/10-coolercontrold.conf"
echo 'd /etc/coolercontrol 0755 root root -' >"${root}/usr/lib/tmpfiles.d/${name}.conf"

# The desktop app image ships the same file name. This image sorts later and wins the
# overlay, so there is one menu entry with or without the desktop app.
install -m 644 "${here}/coolercontrol.desktop" \
    "${root}/usr/share/applications/org.coolercontrol.CoolerControl.desktop"
install -m 644 packaging/metadata/org.coolercontrol.CoolerControl.svg \
    "${root}/usr/share/icons/hicolor/scalable/apps/"

cat >"${root}/usr/lib/extension-release.d/extension-release.${name}" <<R
ID=_any
ARCHITECTURE=${arch}
EXTENSION_RELOAD_MANAGER=1
R

mkdir -p "${out}"
"${here}/pack.sh" "${root}" "${out}/${name}.raw"

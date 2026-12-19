#!/bin/sh
# SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Builds coolercontrol.raw, the desktop app systemd-sysext image (ID=_any), with Qt and
# WebEngine bundled from an official Qt prefix.
#
#   build-gui.sh <out dir>
#
# Run from the repo root in the sysext build image. QT_ROOT is an official Qt prefix.
#
# Only Qt is bundled. Every other library comes from the host: a bundled copy is loaded
# ahead of the host's own and can break it, as a jammy libnss3 did against Fedora's
# softokn modules.
set -eu
out=$(realpath "$1")
self=$(realpath "$0")
here=$(dirname "${self}")
qt=${QT_ROOT:?an official Qt prefix}
name=coolercontrol
id=org.coolercontrol.CoolerControl
meta=packaging/metadata
work=$(mktemp -d)
trap 'rm -rf "${work}"' EXIT

CMAKE_PREFIX_PATH="${qt}" cmake -S coolercontrol -B "${work}/build" \
    -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/ >/dev/null
cmake --build "${work}/build" --parallel >/dev/null

root="${work}/root"
app="${root}/usr/lib/${name}"
mkdir -p "${app}/bin" "${app}/lib" "${app}/libexec" "${app}/translations" \
    "${root}/usr/bin" "${root}/usr/lib/extension-release.d"
install -m 755 "${work}/build/coolercontrol" "${app}/bin/"
# shellcheck disable=SC2016 # $ORIGIN is for the loader, not the shell.
patchelf --set-rpath '$ORIGIN/../lib' "${app}/bin/coolercontrol"
install -m 755 "${qt}/libexec/QtWebEngineProcess" "${app}/libexec/"
cp -r "${qt}/resources" "${app}/"
cp -r "${qt}/translations/qtwebengine_locales" "${qt}/translations"/qtbase_*.qm \
    "${qt}/translations"/qtwebengine_*.qm "${app}/translations/"
# Prefix is relative to the directory of the binary that reads it.
for d in bin libexec; do
    printf '[Paths]\nPrefix = ..\n' >"${app}/${d}/qt.conf"
done

# Plugins Qt loads at runtime. Wayland graphics integration is client-side EGL only;
# the other files in that directory are for compositors.
for p in \
    platforms/libqwayland.so platforms/libqxcb.so \
    wayland-shell-integration/libxdg-shell.so \
    wayland-decoration-client/libadwaita.so wayland-decoration-client/libbradient.so \
    wayland-graphics-integration-client/libqt-plugin-wayland-egl.so \
    xcbglintegrations/libqxcb-egl-integration.so xcbglintegrations/libqxcb-glx-integration.so \
    platformthemes/libqxdgdesktopportal.so \
    platforminputcontexts/libcomposeplatforminputcontextplugin.so \
    platforminputcontexts/libibusplatforminputcontextplugin.so \
    iconengines/libqsvgicon.so \
    imageformats/libqsvg.so imageformats/libqico.so imageformats/libqgif.so \
    imageformats/libqjpeg.so \
    tls/libqopensslbackend.so tls/libqcertonlybackend.so \
    networkinformation/libqnetworkmanager.so networkinformation/libqglib.so; do
    install -D -m 755 "${qt}/plugins/${p}" "${app}/plugins/${p}"
done

# The Qt libraries everything above links, ICU included. Official Qt sets RUNPATH
# relative to its own layout, which this one keeps.
find "${app}/bin" "${app}/libexec" "${app}/plugins" -type f ! -name qt.conf \
    -exec env LD_LIBRARY_PATH="${qt}/lib" ldd {} + |
    awk -v lib="${qt}/lib/" 'index($3, lib) == 1 { print $3 }' | sort -u |
    while IFS= read -r l; do cp -L "${l}" "${app}/lib/"; done

ln -s "../lib/${name}/bin/coolercontrol" "${root}/usr/bin/coolercontrol"

# The daemon image ships the same desktop file name and wins the overlay.
install -D -m 644 "${meta}/${id}.desktop" "${root}/usr/share/applications/${id}.desktop"
install -D -m 644 "${meta}/${id}.metainfo.xml" "${root}/usr/share/metainfo/${id}.metainfo.xml"
for i in "${id}" "${id}-alert"; do
    install -D -m 644 "${meta}/${i}.svg" "${root}/usr/share/icons/hicolor/scalable/apps/${i}.svg"
    install -D -m 644 "${meta}/${i}.png" "${root}/usr/share/icons/hicolor/256x256/apps/${i}.png"
    install -D -m 644 "${meta}/${i}-symbolic.svg" \
        "${root}/usr/share/icons/hicolor/symbolic/apps/${i}-symbolic.svg"
done

cat >"${root}/usr/lib/extension-release.d/extension-release.${name}" <<R
ID=_any
ARCHITECTURE=x86-64
R

mkdir -p "${out}"
"${here}/pack.sh" "${root}" "${out}/${name}.raw"

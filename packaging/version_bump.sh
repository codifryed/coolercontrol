#!/usr/bin/env bash

# SPDX-FileCopyrightText: 2021 Guy Boldon and contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Usage: version_bump.sh patch|minor|major (`make bump v=...`, default patch)
#
# Updates the source-of-truth versions (cargo, constants.h, package.json), then
# propagates the new version + current UTC date to every version-stamped
# packaging file: metainfo.xml and debian/changelog, and refreshes the fuzz lock
# file. Substitutions match by regex rather than the previous version, so the
# script self-heals if files were out of sync.

set -euo pipefail

echo "Bumping version: $1"

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "${REPO_ROOT}"

# Only the daemon: the other workspace crates are versioned by hand.
cd coolercontrold/daemon
cargo install cargo-edit
cargo install cargo-get
cargo set-version --offline --bump "$1" --package coolercontrold
eval NEW_VER="$(cargo get package.version)"
cd "${REPO_ROOT}"
echo "Setting all application version to $NEW_VER"

sed -i -E 's|COOLER_CONTROL_VERSION = "[0-9]+\.[0-9]+\.[0-9]+"|COOLER_CONTROL_VERSION = "'"$NEW_VER"'"|' \
    coolercontrol/constants.h coolercontrol-desktop/window/constants.h
cd coolercontrol-desktop
# Not offline: that needs the crates of every platform downloaded.
cargo set-version "${NEW_VER}"
cd "${REPO_ROOT}"

cd coolercontrol-ui
npm version --allow-same-version --no-commit-hooks --no-git-tag-version --no-workspaces-update "$NEW_VER"
cd "${REPO_ROOT}"

# Force C locale so month/day abbreviations are English regardless of system locale.
DATE_ISO=$(LC_ALL=C date -u +%Y-%m-%d)
DATE_DEB=$(LC_ALL=C date -uR)

metainfo=packaging/metadata/org.coolercontrol.CoolerControl.metainfo.xml
awk -v ver="${NEW_VER}" -v iso="${DATE_ISO}" '
    /<releases>/ {
        print
        print "        <release version=\"" ver "\" date=\"" iso "\"/>"
        next
    }
    { print }
' "${metainfo}" >"${metainfo}.tmp"
mv "${metainfo}.tmp" "${metainfo}"

deb_changelog=packaging/debian/changelog
{
    printf 'coolercontrol (%s) UNRELEASED; urgency=medium\n\n  * %s Release\n\n -- Guy Boldon <gb@guyboldon.com>  %s\n\n' \
        "${NEW_VER}" "${NEW_VER}" "${DATE_DEB}"
    cat "${deb_changelog}"
} >"${deb_changelog}.tmp"
mv "${deb_changelog}.tmp" "${deb_changelog}"

# The OpenAPI spec carries the daemon version, and a daemon test fails when it is stale.
# Regenerated last so a build failure here does not interrupt the cheap substitutions above.
make -C "${REPO_ROOT}" openapi

# Man pages: both carry the version, and a daemon test fails when its page is stale.
make -C "${REPO_ROOT}" man

# The fuzz targets are a workspace of their own, so no build of the daemon refreshes the versions
# of the path crates in their lock file. Only path crate versions change, so no registry fetch is
# needed; offline requires the fuzz dependencies already in the local cargo cache.
(cd coolercontrold/fuzz && cargo metadata --offline --format-version 1 >/dev/null)

echo "New version successfully set: ${NEW_VER}"

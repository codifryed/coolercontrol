#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Publish sysext images to sysext.coolercontrol.org for systemd-sysupdate.
#
#   publish.sh <version> <x86-64|arm64> <image.raw>...
#
# The bucket is the only state. Each run reads the published SHA256SUMS, adds the new images,
# keeps the newest SYSEXT_KEEP versions of each image and architecture, re-signs the manifest
# and uploads it.
# Older images are never downloaded: their hashes come from the published manifest.
#
# Environment:
#   GPG_KEY                       path to the armored signing key (GitLab file variable)
#   GPG_PHRASE                    passphrase for that key
#   R2_ACCOUNT_ID                 Cloudflare account id
#   SYSEXT_R2_BUCKET              R2 bucket name
#   SYSEXT_R2_ACCESS_KEY_ID       R2 token access key id
#   SYSEXT_R2_SECRET_ACCESS_KEY   R2 token secret
#   SYSEXT_DEST                   optional rclone destination overriding the R2 remote
#   SYSEXT_KEEP                   versions of each image to keep (default 3)
#   SYSEXT_SIGN_KEY               signing key (default the apt repository key)
set -euo pipefail

readonly SCRIPT_NAME=${0##*/}
self=$(realpath "$0")
readonly HERE=${self%/*}
readonly KEY_FILE=${HERE}/../apt-repo/keys/coolercontrol.asc
readonly SIGN_KEY=${SYSEXT_SIGN_KEY:-668189E5007F5A8D}
readonly KEEP=${SYSEXT_KEEP:-3}
# no-transform stops Cloudflare from re-encoding responses, which would break the hashes.
readonly IMAGE_CACHE_HEADER='Cache-Control: public, max-age=2592000, no-transform'
readonly META_CACHE_HEADER='Cache-Control: no-cache, no-transform'

work=
gnupg_home=

log() { printf '==> %s\n' "$*"; }
die() {
    printf '%s: %s\n' "${SCRIPT_NAME}" "$*" >&2
    exit 1
}

cleanup() {
    local status=$?
    if [[ -n ${gnupg_home} ]]; then
        gpgconf --kill gpg-agent 2>/dev/null || true
        rm -rf "${gnupg_home}"
    fi
    [[ -n ${work} ]] && rm -rf "${work}"
    exit "${status}"
}

require_env() {
    local var
    for var in "$@"; do
        [[ -n ${!var-} ]] || die "missing required environment variable: ${var}"
    done
}

setup_gpg() {
    gnupg_home=$(mktemp -d)
    chmod 700 "${gnupg_home}"
    export GNUPGHOME=${gnupg_home}
    printf 'allow-loopback-pinentry\n' >"${gnupg_home}/gpg-agent.conf"
    gpg --batch --quiet --import "${GPG_KEY}"
    printf '%s' "${GPG_PHRASE}" >"${work}/passphrase"
    chmod 600 "${work}/passphrase"
}

[[ $# -ge 3 ]] || die "usage: ${SCRIPT_NAME} <version> <x86-64|arm64> <image.raw>..."
version=$1
arch=$2
shift 2
# sysupdate splits file names on "_", so a version must not contain one.
[[ ${version} =~ ^[0-9][0-9A-Za-z.+~-]*$ ]] || die "invalid version '${version}'"
# systemd's names, which sysupdate substitutes for %a on the host.
[[ ${arch} == x86-64 || ${arch} == arm64 ]] || die "invalid architecture '${arch}'"
for image in "$@"; do
    [[ -f ${image} ]] || die "no image at ${image}"
done

require_env GPG_KEY GPG_PHRASE
dest=${SYSEXT_DEST-}
image_flags=()
meta_flags=()
if [[ -z ${dest} ]]; then
    image_flags=(--header-upload "${IMAGE_CACHE_HEADER}")
    meta_flags=(--header-upload "${META_CACHE_HEADER}")
    require_env R2_ACCOUNT_ID SYSEXT_R2_BUCKET SYSEXT_R2_ACCESS_KEY_ID SYSEXT_R2_SECRET_ACCESS_KEY
    export RCLONE_CONFIG_R2_TYPE=s3
    export RCLONE_CONFIG_R2_PROVIDER=Cloudflare
    export RCLONE_CONFIG_R2_REGION=auto
    export RCLONE_CONFIG_R2_ENDPOINT="https://${R2_ACCOUNT_ID}.r2.cloudflarestorage.com"
    export RCLONE_CONFIG_R2_ACCESS_KEY_ID=${SYSEXT_R2_ACCESS_KEY_ID}
    export RCLONE_CONFIG_R2_SECRET_ACCESS_KEY=${SYSEXT_R2_SECRET_ACCESS_KEY}
    export RCLONE_CONFIG_R2_ACL=private
    # A bucket scoped token cannot HeadBucket.
    export RCLONE_S3_NO_CHECK_BUCKET=true
    dest="R2:${SYSEXT_R2_BUCKET}"
fi
readonly dest

# All configuration comes from the environment.
export RCLONE_CONFIG=/dev/null

trap cleanup EXIT INT TERM
work=$(mktemp -d)
setup_gpg

# Only a manifest the listing shows absent means a fresh bucket. A failed read must not drop
# the published entries, and an unsigned one may hold entries planted without the key.
listed=$(rclone lsf --files-only --include /SHA256SUMS "${dest}") || die "cannot list ${dest}"
if [[ -n ${listed} ]]; then
    rclone cat "${dest}/SHA256SUMS" >"${work}/published" ||
        die "cannot read the published manifest"
    rclone cat "${dest}/SHA256SUMS.gpg" >"${work}/published.gpg" ||
        die "cannot read the published manifest signature"
    gpg --batch --verify "${work}/published.gpg" "${work}/published" 2>/dev/null ||
        die "the published manifest signature does not verify"
else
    : >"${work}/published"
fi
count=$(wc -l <"${work}/published")
log "published manifest lists ${count} images"

: >"${work}/new"
upload_images=()
upload_files=()
for image in "$@"; do
    file="$(basename "${image}" .raw)_${version}_${arch}.raw"
    sum=$(sha256sum "${image}")
    sum=${sum%% *}
    old=$(awk -v f="${file}" '$2 == f { print $1 }' "${work}/published")
    # Images are cached at the edge for 30 days, so a file name must never change content.
    [[ -z ${old} || ${old} == "${sum}" ]] ||
        die "${file} is already published with other contents, publish a new revision instead"
    if [[ -z ${old} ]]; then
        upload_images+=("${image}")
        upload_files+=("${file}")
    fi
    printf '%s  %s\n' "${sum}" "${file}" >>"${work}/new"
done

awk 'FILENAME == ARGV[1] { seen[$2] = 1; print; next } !($2 in seen)' \
    "${work}/new" "${work}/published" >"${work}/merged"

# Keep the newest versions of each image and architecture. sort -V orders
# 5.2.0 < 5.2.0-r1 < 5.2.1, as systemd does.
: >"${work}/prune"
awk '{ split($2, p, "_"); print p[1], p[3] }' "${work}/merged" | sort -u >"${work}/groups"
while read -r name tail; do
    awk -v n="${name}" -v t="${tail}" '{ split($2, p, "_") } p[1] == n && p[3] == t { print p[2] }' \
        "${work}/merged" | sort -V >"${work}/versions"
    head -n "-${KEEP}" "${work}/versions" | sed "s|.*|${name}_&_${tail}|" >>"${work}/prune"
done <"${work}/groups"
awk 'FILENAME == ARGV[1] { drop[$1] = 1; next } !($2 in drop)' "${work}/prune" "${work}/merged" |
    sort -k2 >"${work}/SHA256SUMS"

# Checked before any upload, so an old version leaves no orphan behind.
if awk 'FILENAME == ARGV[1] { drop[$1] = 1; next } $2 in drop { found = 1 } END { exit !found }' \
    "${work}/prune" "${work}/new"; then
    die "${version} is older than the newest ${KEEP}, nothing to publish"
fi

for i in "${!upload_files[@]}"; do
    log "uploading ${upload_files[i]}"
    rclone copyto "${upload_images[i]}" "${dest}/${upload_files[i]}" "${image_flags[@]}"
done

gpg --batch --yes --local-user "${SIGN_KEY}" --passphrase-file "${work}/passphrase" \
    --pinentry-mode loopback --output "${work}/SHA256SUMS.gpg" --detach-sign "${work}/SHA256SUMS"
gpg --batch --verify "${work}/SHA256SUMS.gpg" "${work}/SHA256SUMS" 2>/dev/null ||
    die "signature check failed"

log "uploading the manifest, the installer and the signing key"
rclone copyto "${work}/SHA256SUMS" "${dest}/SHA256SUMS" "${meta_flags[@]}"
rclone copyto "${work}/SHA256SUMS.gpg" "${dest}/SHA256SUMS.gpg" "${meta_flags[@]}"
rclone copyto "${HERE}/install.sh" "${dest}/install.sh" "${meta_flags[@]}"
rclone copyto "${KEY_FILE}" "${dest}/coolercontrol.asc" "${meta_flags[@]}"

# Removed only after the manifest stopped listing them.
while IFS= read -r file; do
    log "removing ${file}"
    rclone deletefile "${dest}/${file}"
done <"${work}/prune"

log "published:"
cat "${work}/SHA256SUMS"

#!/bin/sh
# SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Packs a tree into a sysext image (squashfs, zstd) with SELinux labels baked in.
#
#   pack.sh <tree> <out.raw>
#
# Without labels every file is unlabeled_t and systemd may not exec the daemon. Hosts
# without SELinux ignore them. Needs squashfs-tools >= 4.6 for xattr pseudo definitions.
set -eu
tree=$1
out=$2
defs=$(mktemp)
trap 'rm -f "${defs}"' EXIT
# Generic types that exist in Fedora and openSUSE policy. Specific paths first.
(cd "${tree}" && find . | sed 's|^\./||; s|^\.$|/|') | while IFS= read -r f; do
    case "/${f}" in
    /usr/lib/systemd/system*) t=systemd_unit_file_t ;;
    /usr/bin* | /usr/lib/coolercontrold/usr/bin* | /usr/lib/coolercontrold/opt/*/bin* | \
        /usr/lib/coolercontrol/bin* | /usr/lib/coolercontrol/libexec*) t=bin_t ;;
    /usr/lib*) t=lib_t ;;
    *) t=usr_t ;;
    esac
    printf '"%s" x security.selinux=system_u:object_r:%s:s0\n' "${f}" "${t}"
done >"${defs}"
rm -f "${out}"
mksquashfs "${tree}" "${out}" -all-root -noappend -comp zstd -quiet -pf "${defs}"

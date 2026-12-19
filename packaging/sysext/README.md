# CoolerControl systemd-sysext images

CoolerControl for atomic distros (Fedora Atomic and CoreOS, Bazzite, SteamOS, KDE Linux) as two
[systemd-sysext](https://www.freedesktop.org/software/systemd/man/latest/systemd-sysext.html)
images, updated by `systemd-sysupdate` from `https://sysext.coolercontrol.org`.

| Image                | Contents                                                        |
| -------------------- | --------------------------------------------------------------- |
| `coolercontrold.raw` | Daemon, bundled Python with liquidctl, unit, `Upholds=` drop-in |
| `coolercontrol.raw`  | Desktop app with Qt and Qt WebEngine bundled, optional          |

Both are `ID=_any` and built on Ubuntu 22.04, so one image fits any host with glibc 2.35 or newer.
The desktop app bundles only Qt; every other library comes from the host. The daemon image is built
for x86-64 and arm64, the desktop app for x86-64 only.

## Layout

```text
sysext.coolercontrol.org/
  install.sh                          installer, uninstaller
  coolercontrol.asc                   signing key, same as the apt repository
  SHA256SUMS, SHA256SUMS.gpg          signed manifest read by systemd-sysupdate
  <name>_<version>_<arch>.raw         images, newest 3 versions of each per arch
```

## Building

In the sysext image (`.gitlab/images/sysext`, multi-arch, pushed by `make docker-arm64`), on the
target architecture:

```sh
make sysext                          # x86-64: both, into sysext-build/
make sysext-daemon                   # arm64: the daemon only
packaging/sysext/smoke.sh sysext-build
```

The image pins official Qt (`qt.sha256`, amd64 only), python-appimage Python and squashfs-tools by
checksum. `pack.sh` bakes SELinux labels into the squashfs; without them Fedora cannot exec the
daemon.

## CI

`.gitlab/ci/sysext.yml`: build, smoke and upload jobs, independent of the other builds and not
needed by `release_create`.

- A release tag `X.Y.Z` publishes version `X.Y.Z`.
- A rebuild of a released tag publishes `X.Y.Z-rN`. Create a pipeline schedule targeting the tag
  with `SYSEXT_REVISION=N`, plus `SYSEXT_IMAGE_VERSION` when the build image changed, and run it.
  Only the sysext jobs run in it.
- Branches and MRs: the build job is manual.

Variables (masked):

| Variable                      | Value                                      |
| ----------------------------- | ------------------------------------------ |
| `SYSEXT_R2_BUCKET`            | bucket name                                |
| `SYSEXT_R2_ACCESS_KEY_ID`     | access key of a token scoped to the bucket |
| `SYSEXT_R2_SECRET_ACCESS_KEY` | secret of that token                       |

`R2_ACCOUNT_ID`, `GPG_KEY` and `GPG_PHRASE` are shared with the apt repository.

## Bucket

An R2 bucket with `sysext.coolercontrol.org` as its custom domain. `publish.sh` uploads the
manifest, installer and key with `Cache-Control: no-cache`; images are cached for 30 days, so
`publish.sh` refuses to republish a version with different contents. A bad release is withdrawn by
deleting its images and their lines from `SHA256SUMS`, then re-signing; hosts that already updated
keep it until the next release.

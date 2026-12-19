# systemd-sysext images for atomic distros. Maintainer-only.
# Runs in the sysext image (.gitlab/images/sysext), not the AppImage one.
sysext_dir := 'sysext-build'

.PHONY: sysext sysext-daemon sysext-gui

sysext: sysext-daemon sysext-gui

sysext-daemon: build-daemon
	@packaging/sysext/build-daemon.sh $(sysext_dir)

sysext-gui:
	@packaging/sysext/build-gui.sh $(sysext_dir)

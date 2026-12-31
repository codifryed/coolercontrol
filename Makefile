.DEFAULT_GOAL := build
ap_id := 'org.coolercontrol.CoolerControl'
liqctld_dir := 'coolercontrol-liqctld'
daemon_dir := 'coolercontrold'
ui_dir := 'coolercontrol-ui'
qt_dir := 'coolercontrol'
# The desktop app's cargo build (beta).
desktop_dir := 'coolercontrol-desktop'

CARGO := $(shell command -v cargo)

.PHONY: help \
	build build-ui build-daemon build-qt build-desktop \
	build-offline build-daemon-offline build-ui-offline \
	test test-ui test-daemon test-qt \
	ci-install ci-test ci-test-ui ci-test-daemon ci-test-qt ci-test-desktop \
	ci-check ci-fmt ci-local pr-check validate-metadata \
	copyright-check copyright-fix \
	clean clean-ui install install-data install-source uninstall dev-run dev-install \
	dev-install-desktop dev-install-debug openapi man openapi-check api-fuzz fuzz fuzz-all dev-setup dev-purge dev-shell dev-gui

# Run `make help` for the common developer targets.
help:
	@printf '\nCoolerControl - common make targets\n\n'
	@printf '  \033[1mBuild\033[0m\n'
	@printf '    make build            Build everything (UI + daemon + Qt), release\n'
	@printf '    make build-ui         Build just the Vue UI (embedded in the daemon)\n'
	@printf '    make build-daemon     Build the Rust daemon (builds UI first)\n'
	@printf '    make build-qt         Build the Qt desktop app\n'
	@printf '    make build-desktop    Build its cargo version (beta)\n\n'
	@printf '  \033[1mTest & check\033[0m\n'
	@printf '    make test             Run all tests (UI + daemon + Qt)\n'
	@printf '    make test-daemon      Run daemon tests (Rust and liqctld)\n'
	@printf '    make test-ui          Run UI (Vitest) tests\n'
	@printf '    make pr-check         Pre-PR gate: lint diff, tests, clippy, Qt build\n'
	@printf '    make api-fuzz         Fuzz the REST API against a sandboxed daemon (local, slow)\n'
	@printf '    make fuzz             Fuzz the untrusted input parsers with cargo-fuzz (local, slow)\n'
	@printf '    make fuzz-all         Run api-fuzz and fuzz, failing if either fails (local, slow)\n'
	@printf '    make ci-local         Reproduce the CI pipeline locally (full clean, slow)\n\n'
	@printf '  \033[1mFormat & lint\033[0m\n'
	@printf '    make ci-fmt           Auto-format all files (trunk)\n'
	@printf '    make ci-check         Run formatting/lint checks (trunk)\n'
	@printf '    make openapi          Regenerate openapi/openapi.json (no daemon needed)\n'
	@printf '    make openapi-check    Validate openapi/openapi.json as OpenAPI 3.1, as CI does\n'
	@printf '    make man              Regenerate the man pages in packaging/man (needs help2man)\n'
	@printf '    make copyright-check  Verify SPDX headers (REUSE), as CI does\n'
	@printf '    make copyright-fix    Add missing SPDX headers, then re-check\n\n'
	@printf '  \033[1mRun & install\033[0m\n'
	@printf '    make dev-run          Incremental build + run daemon locally (sudo)\n'
	@printf '    make install          Install daemon + Qt binaries (DESTDIR aware)\n'
	@printf '    make install-source   Build + install everything from source (sudo)\n'
	@printf '    make dev-install      Install release binaries + restart the service\n'
	@printf '    make dev-install-desktop  The same with the new desktop app (beta)\n'
	@printf '    make dev-install-debug  Install a debug daemon + restart the service\n'
	@printf '    make clean            Remove all build artifacts\n\n'
	@printf '  \033[1mDev container\033[0m (see CONTRIBUTING.md)\n'
	@printf '    make dev-setup        Symlink ccont into ~/.local/bin and build\n'
	@printf '                          or update the container image (podman)\n'
	@printf '    make dev-shell        Shell into the dev container\n'
	@printf '    make dev-gui          Build + run the desktop app in the dev container\n'
	@printf '    make dev-purge        Remove ccont symlinks, the dev image and its caches\n\n'
	@printf '  Maintainer targets (appimages, sysext, docker-*, prerelease-local, bump, release, vendor, assets)\n'
	@printf '  live in make/*.mk.\n\n'

# can be run in parallel with make -j2
build: build-daemon build-qt

build-daemon: build-ui
	@$(MAKE) -C $(daemon_dir) build

build-qt:
	@$(MAKE) -C $(qt_dir) build

build-desktop:
	@$(MAKE) -C $(desktop_dir) build

build-ui:
	@$(MAKE) -C $(ui_dir) build

build-offline: build-daemon-offline build-qt

build-daemon-offline: build-ui-offline
	@$(MAKE) -C $(daemon_dir) build

build-ui-offline:
	@$(MAKE) -C $(ui_dir) offline

# parallelize with make -j4
test: validate-metadata test-daemon test-ui test-qt

test-daemon:
	@$(MAKE) -C $(daemon_dir) test

# Regenerate openapi/openapi.json. Needs no running daemon and no root: the spec is
# built from the daemon's route table. A test fails when the checked-in file is stale.
openapi:
	@$(MAKE) -C $(daemon_dir) openapi

# Regenerate the checked-in man pages, which distro packages install from packaging/man.
# The daemon's comes from its clap definition. Qt has no generator, so the desktop app's is
# read off its --help by help2man, which needs the built binary but no display.
man_see_also = [see also]\ncoolercontrold(8), https://docs.coolercontrol.org
man:
	@command -v help2man >/dev/null || { \
		echo 'help2man not found. Install it with your package manager.'; exit 1; }
	@$(MAKE) -C $(daemon_dir) $@
	@$(MAKE) build-qt
	@printf '$(man_see_also)\n' | QT_QPA_PLATFORM=offscreen LC_ALL=C help2man --no-info \
		--section=1 --name='desktop window for the CoolerControl daemon' \
		--include=/dev/stdin --output=packaging/man/coolercontrol.1 \
		$(qt_dir)/build/coolercontrol
	@echo "Wrote packaging/man/coolercontrol.1"

# Pinned so a validator release cannot fail an unchanged spec. Keep test_openapi's pin equal.
openapi_validator_version = 0.9.0
openapi_validator = $(shell command -v openapi-spec-validator || { command -v uvx >/dev/null && \
	echo uvx --quiet --from openapi-spec-validator==$(openapi_validator_version) openapi-spec-validator; })

# Validate the checked-in spec as OpenAPI 3.1; generated API clients read it. The daemon's
# freshness test keeps it equal to what the daemon generates. This is what the openapi CI job runs.
openapi-check:
	@test -n "$(openapi_validator)" || { \
		echo 'openapi-spec-validator not found. Install it with:'; \
		echo '    pipx install openapi-spec-validator==$(openapi_validator_version)'; \
		echo '(or install uv, and it runs through uvx)'; exit 1; }
	@$(openapi_validator) --schema 3.1 openapi/openapi.json

# Fuzz the REST API with Schemathesis against a sandboxed debug daemon. Local only, never CI: it
# takes minutes and its generated inputs change every run. Needs uv and user namespaces. See the
# script's header for the sandbox and the API_FUZZ_* knobs.
api-fuzz:
	@./scripts/api-fuzz/run.sh

# Fuzz the parsers of untrusted input with cargo-fuzz (libFuzzer). Local only, never CI: it needs
# nightly and cargo-fuzz, and runs FUZZ_TIME seconds per target. See the script's header.
fuzz:
	@./scripts/fuzz/run.sh

# Both fuzzers. The second runs even when the first fails, so one run reports everything.
fuzz-all:
	@status=0; \
	./scripts/api-fuzz/run.sh || status=1; \
	./scripts/fuzz/run.sh || status=1; \
	exit $$status

test-ui:
	@$(MAKE) -C $(ui_dir) test

test-qt:
	@$(MAKE) -C $(qt_dir) test

# install any needed CI tools
# Trunk needs: libxcrypt-compat on local system
ci-install:
	@./trunk install --ci
	@$(CARGO) install gitlab-report --locked
 
ci-test: validate-metadata ci-test-ui ci-test-daemon ci-test-qt ci-test-desktop

ci-test-daemon:
	@$(MAKE) -C $(daemon_dir) ci-test

ci-test-ui:
	@$(MAKE) -C $(ui_dir) ci-test

ci-test-qt:
	@$(MAKE) -C $(qt_dir) ci-test

ci-test-desktop:
	@$(MAKE) -C $(desktop_dir) ci-test

ci-check:
	@./trunk install --ci
	@./trunk check --ci

ci-fmt:
	@./trunk fmt --all

# `reuse` is a pip package, not bundled with trunk. The charset-normalizer extra
# avoids a hard dependency on the libmagic C library.
require_reuse = command -v reuse >/dev/null || { \
	echo 'reuse not found. Install it with:'; \
	echo '    pipx install "reuse[charset-normalizer]"'; \
	echo '(replace pipx with pip if you do not use pipx)'; exit 1; }

# Verify every file declares copyright and license (REUSE spec). This is what
# the copyright CI job runs.
copyright-check:
	@$(require_reuse)
	@reuse lint

# Fix what copyright-check reports: adds SPDX headers to source files that lack
# them, dating each from its first commit. Safe to re-run. Non-source files are
# covered by REUSE.toml and are never touched.
copyright-fix:
	@$(require_reuse)
	@python3 scripts/copyright-fix.py
	@reuse lint

clean: clean-ui
	@$(MAKE) -C $(daemon_dir) $@
	@$(MAKE) -C $(qt_dir) $@
	@$(MAKE) -C $(desktop_dir) $@
	@-$(RM) -rf assets-built

clean-ui:
	@$(MAKE) -C $(ui_dir) clean

install:
	@$(MAKE) -C $(daemon_dir) $@
	@$(MAKE) -C $(qt_dir) $@ 

# The data half of a source install. Split out of install-source so that target can
# run it under sudo on its own: prerequisites cannot be elevated selectively, so
# `sudo make install-source` would otherwise build as root and leave a root-owned
# target/, node_modules/ and build/ behind.
install-data:
	@install -Dm644 packaging/metadata/$(ap_id).desktop -t $(DESTDIR)/usr/share/applications/
	@install -Dm644 packaging/metadata/$(ap_id).metainfo.xml -t $(DESTDIR)/usr/share/metainfo/
	@install -Dm644 packaging/metadata/$(ap_id).png -t $(DESTDIR)/usr/share/icons/hicolor/256x256/apps/
	@install -Dm644 packaging/metadata/$(ap_id)-alert.png -t $(DESTDIR)/usr/share/icons/hicolor/256x256/apps/
	@install -Dm644 packaging/metadata/$(ap_id).svg -t $(DESTDIR)/usr/share/icons/hicolor/scalable/apps/
	@install -Dm644 packaging/metadata/$(ap_id)-alert.svg -t $(DESTDIR)/usr/share/icons/hicolor/scalable/apps/
	@install -Dm644 packaging/metadata/$(ap_id)-symbolic.svg -t $(DESTDIR)/usr/share/icons/hicolor/symbolic/apps/
	@install -Dm644 packaging/metadata/$(ap_id)-alert-symbolic.svg -t $(DESTDIR)/usr/share/icons/hicolor/symbolic/apps/
	@install -Dm644 packaging/systemd/coolercontrold.service -t $(DESTDIR)/etc/systemd/system/
	@install -Dm644 packaging/man/coolercontrold.8 -t $(DESTDIR)/usr/share/man/man8/
	@install -Dm644 packaging/man/coolercontrol.1 -t $(DESTDIR)/usr/share/man/man1/
# Distro packages refresh these from a post-install hook. Without it a panel keeps
# resolving the stale cache and a newly added icon name never appears. The stale
# entry is from source installs before the desktop file moved out of /usr/local;
# leaving it behind shows the app twice in the launcher.
ifeq ($(strip $(DESTDIR)),)
	@-$(RM) -f /usr/local/share/applications/$(ap_id).desktop
	@-gtk-update-icon-cache -f -t /usr/share/icons/hicolor
	@-update-desktop-database /usr/share/applications
# A restart alone will not re-read a changed unit. Best effort: OpenRC and
# container installs have no systemctl.
	@-systemctl daemon-reload
endif

# `sudo make install-source` is the documented way to install from source, so the
# build has to be handed back to the invoking user: run as root it leaves a
# root-owned target/, node_modules/ and build/ that later builds cannot write.
build_as_user = $(if $(SUDO_USER),sudo -u $(SUDO_USER) -H $(MAKE) build,$(MAKE) build)
# Empty when already root, so one recipe covers `make` and `sudo make` alike.
as_root = $(if $(filter 0,$(shell id -u)),,sudo)

# DESTDIR set means a staged install for packaging: no elevation, and the packager's
# own triggers own the caches.
install-source:
ifeq ($(strip $(DESTDIR)),)
	@$(sudo_keepalive) \
	$(build_as_user) && $(as_root) $(MAKE) install && $(as_root) $(MAKE) install-data
else
	@$(MAKE) build
	@$(MAKE) install
	@$(MAKE) install-data
endif

# Best effort throughout: a half-installed tree must still be removable, so no
# step may abort the rest.
uninstall:
	@-$(MAKE) -C $(daemon_dir) $@
	@-$(MAKE) -C $(qt_dir) $@
	@-$(MAKE) -C $(desktop_dir) $@
	@-$(RM) -f $(DESTDIR)/usr/share/applications/$(ap_id).desktop
# Pre-5.0.0 source installs put it under /usr/local; drop that too.
	@-$(RM) -f $(DESTDIR)/usr/local/share/applications/$(ap_id).desktop
	@-$(RM) -f $(DESTDIR)/usr/share/metainfo/$(ap_id).metainfo.xml
	@-$(RM) -f $(DESTDIR)/usr/share/pixmaps/$(ap_id).png
	@-$(RM) -f $(DESTDIR)/usr/share/icons/hicolor/256x256/apps/$(ap_id)*
	@-$(RM) -f $(DESTDIR)/usr/share/icons/hicolor/scalable/apps/$(ap_id)*
	@-$(RM) -f $(DESTDIR)/usr/share/icons/hicolor/symbolic/apps/$(ap_id)*
	@-$(RM) -f $(DESTDIR)/etc/systemd/system/coolercontrold.service
	@-$(RM) -f $(DESTDIR)/usr/share/man/man8/coolercontrold.8
	@-$(RM) -f $(DESTDIR)/usr/share/man/man1/coolercontrol.1

# For testing these make targets require that a system package is already installed

# Authenticate up front, then refresh the sudo timestamp every 50s so a long build never
# ends on a password prompt. Builds stay unprivileged; only the final step uses sudo. The
# trap reaps the refresher when the recipe exits, including on failure or Ctrl-C. If sudo
# caching is disabled the first refresh fails, the loop ends, and sudo just asks as before.
sudo_keepalive = sudo -v || exit 1; while sudo -n -v 2>/dev/null; do sleep 50; done & \
	keepalive=$$!; trap 'kill $$keepalive 2>/dev/null' EXIT;

dev-run:
	@$(sudo_keepalive) \
	$(MAKE) build-qt && $(MAKE) -C $(ui_dir) $@ && $(MAKE) -C $(daemon_dir) $@

# Symlink ccont to ~/.local/bin/ccont.
# Build or update the image; needs podman.
dev-setup:
	@./ccont setup

# Undo the dev container setup: ccont symlinks, the image and its cache volumes.
dev-purge:
	@./ccont purge

# Interactive shell in the dev container.
dev-shell:
	@./ccont shell

# Incremental build, then run the Qt desktop app in the dev container with the
# display forwarded. Needs the daemon running on the host.
dev-gui:
	@./ccont gui

# reproduce the CI pipeline locally: full clean, CI tooling, trunk checks, junit-producing tests
ci-local: clean ci-install validate-metadata ci-check ci-test-ui ci-test-daemon ci-test-qt ci-test-desktop

# pre-PR gate: lints the committed branch diff only, then UI and daemon tests, clippy pedantic, Qt build
# Daemon clippy and tests run in both profiles: debug as CI does (debug_assert!, overflow checks),
# release as distro builds do (cfg(not(debug_assertions)) code). `release=` drops the daemon
# targets' --release. Release builds refuse to build without the embedded UI, which a fresh
# worktree lacks.
# usage: make pr-check [base=<ref>]
base ?= main
pr-check: validate-metadata
	@if [ -n "$(openapi_validator)" ]; then $(MAKE) -s openapi-check; \
	else echo 'Skipping openapi-check: openapi-spec-validator not installed (CI runs it).'; fi
	@./trunk install --ci
	@git merge-base $(base) HEAD > /dev/null
	@git diff -z --name-only --diff-filter=d $(base)...HEAD | xargs -0 -r ./trunk check --ci
	@$(MAKE) -C $(ui_dir) check
	@test -f $(daemon_dir)/daemon/resources/app/index.html || \
		{ $(MAKE) -C $(ui_dir) dev-run && $(MAKE) -C $(daemon_dir) sync-app; }
	@$(MAKE) -C $(daemon_dir) clippy release=
	@$(MAKE) -C $(daemon_dir) clippy
	@$(MAKE) -C $(daemon_dir) clippy-tests
	@$(MAKE) -C $(daemon_dir) clippy-tests FEATURES="--features gated-tests"
	@$(MAKE) -C $(daemon_dir) test-liqctld
	@$(MAKE) -C $(daemon_dir) test release= FEATURES="--features gated-tests"
	@$(MAKE) -C $(daemon_dir) test FEATURES="--features gated-tests"
	@$(MAKE) -C $(qt_dir) build
	@$(MAKE) -C $(desktop_dir) ci-test

# installs the release coolercontrold daemon and desktop app binaries: (need CC pre-installed)
dev-install:
	@$(sudo_keepalive) \
	$(MAKE) build && sudo $(MAKE) install && sudo systemctl restart coolercontrold

# The same with the cargo desktop app in place of the CMake one. `make dev-install` puts that back.
dev-install-desktop:
	@$(sudo_keepalive) \
	$(MAKE) build-daemon && $(MAKE) build-desktop && sudo $(MAKE) -C $(daemon_dir) install && \
	sudo $(MAKE) -C $(desktop_dir) install && sudo systemctl restart coolercontrold

# For long runs on real hardware with debug_assert! and overflow checks on. A failed one shows as
# "panicked" in the journal. `make dev-install` puts the release build back.
dev-install-debug:
	@$(sudo_keepalive) \
	$(MAKE) build-ui && $(MAKE) -C $(daemon_dir) build release= && \
	sudo $(MAKE) -C $(daemon_dir) install release= && sudo systemctl restart coolercontrold

validate-metadata:
	@appstream-util --version || true
	@desktop-file-validate packaging/metadata/org.coolercontrol.CoolerControl.desktop
	@desktop-file-validate packaging/appimage/coolercontrol.desktop
	@desktop-file-validate packaging/appimage/coolercontrold.desktop
	@appstream-util validate-relax packaging/metadata/org.coolercontrol.CoolerControl.metainfo.xml

# Maintainer / release-engineering targets live in these includes. Optional (-include) so a partial
# checkout that has only this Makefile (the dockerhub images run `make build-daemon`) still parses.
-include make/docker.mk
-include make/release.mk
-include make/appimage.mk
-include make/sysext.mk

.DEFAULT_GOAL := build

.PHONY: build test ci-test vendor clean install uninstall

prefix := '/usr'
# Started by coolercontrol, not by users, so not in PATH.
windows := coolercontrol-window coolercontrol-mini
CARGO := $(shell command -v cargo)
# ccont links against its own Qt and glibc, so it builds in a directory of its own.
CC_QT_TARGET_DIR ?= target
# Extra cargo flags for the tests, e.g. FEATURES="--features gated-tests"
FEATURES :=

build:
	@$(CARGO) build --locked --release --target-dir $(CC_QT_TARGET_DIR)

test:
	@$(CARGO) test --locked --release --target-dir $(CC_QT_TARGET_DIR) $(FEATURES)

# Linted with and without `gated-tests`: each build compiles code the other leaves out.
ci-test: build
	@$(MAKE) --no-print-directory test FEATURES="--features gated-tests"
	@$(CARGO) clippy --locked --release --all-targets --target-dir $(CC_QT_TARGET_DIR) -- -D warnings
	@$(CARGO) clippy --locked --release --all-targets --target-dir $(CC_QT_TARGET_DIR) \
		--features gated-tests -- -D warnings

# See the daemon's vendor target for the chmod.
vendor:
	@mkdir -p .cargo
	@$(CARGO) vendor --locked > .cargo/config.toml
	@find vendor -type f -name '*.rs' -exec chmod a-x {} +

clean:
	@-$(RM) -rf $(CC_QT_TARGET_DIR)
	@-$(RM) -rf vendor
	@-$(RM) -f .cargo/config.toml

install:
	@install -Dm755 $(CC_QT_TARGET_DIR)/release/coolercontrol -t $(DESTDIR)$(prefix)/bin/
	@install -Dm755 $(windows:%=$(CC_QT_TARGET_DIR)/release/%) -t $(DESTDIR)$(prefix)/lib/coolercontrol/

uninstall:
	@-$(RM) -f $(DESTDIR)$(prefix)/bin/coolercontrol
	@-$(RM) -f $(windows:%=$(DESTDIR)$(prefix)/lib/coolercontrol/%)
	@-rmdir --ignore-fail-on-non-empty $(DESTDIR)$(prefix)/lib/coolercontrol

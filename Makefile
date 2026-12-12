BIN := youtube
CARGO ?= cargo

.PHONY: build release test lint fmt fmt-check clean install deps smoke verify dev

# Every target that produces a binary signs it. `cargo build` and
# `cargo install` ad-hoc sign, minting a new code identity each time, and
# macOS scopes keychain "Always Allow" grants to that identity: an unsigned
# rebuild silently revokes the grant and the next run prompts again.
build: SIGN_TARGET = target/debug/$(BIN)
build:
	$(CARGO) build
	@$(SIGN)

release: SIGN_TARGET = target/release/$(BIN)
release:
	$(CARGO) build --release
	@$(SIGN)

test:
	$(CARGO) test

lint:
	$(CARGO) clippy --all-targets -- -D warnings

fmt:
	$(CARGO) fmt

fmt-check:
	$(CARGO) fmt --check

clean:
	$(CARGO) clean

deps:
	$(CARGO) fetch

# `--locked` builds from Cargo.lock, the versions the tests and audit ran on.
install: SIGN_TARGET = $${CARGO_INSTALL_ROOT:-$$HOME/.cargo}/bin/$(BIN)
install:
	$(CARGO) install --path . --locked --force
	@$(SIGN)

dev: SIGN_TARGET = target/debug/$(BIN)
dev:
	$(CARGO) build
	@$(SIGN)

# Offline smoke test on the release binary. It never reads the real keychain:
# YOUTUBE_KEYCHAIN_SERVICE names a service that holds nothing, the config
# lives under target/smoke, and no command here reaches the network: each
# stops at a check, a dry run, or the missing sign-in.
SMOKE_DIR := $(CURDIR)/target/smoke
SMOKE := env -u YOUTUBE_CONFIG YOUTUBE_KEYCHAIN_SERVICE=piekstra.youtube.hermetic-tests 	XDG_CONFIG_HOME=$(SMOKE_DIR)/config HOME=$(SMOKE_DIR) 	./target/release/$(BIN)
smoke: release
	@rm -rf $(SMOKE_DIR) && mkdir -p $(SMOKE_DIR)
	@head -c 4096 /dev/zero > $(SMOKE_DIR)/clip.mp4
	@$(SMOKE) --version >/dev/null
	@$(SMOKE) info --json >/dev/null
	@$(SMOKE) quota --json >/dev/null
	@$(SMOKE) completions bash >/dev/null
	@$(SMOKE) config set time_zone Asia/Tokyo >/dev/null
	@$(SMOKE) config show --json >/dev/null
	@$(SMOKE) profiles list --json >/dev/null
	@$(SMOKE) auth status --json >/dev/null 2>&1; test $$? -eq 2
	@$(SMOKE) profiles add work --json >/dev/null
	@$(SMOKE) --profile work auth status --json >/dev/null
	@$(SMOKE) --profile work posts create $(SMOKE_DIR)/clip.mp4 --caption "Smoke test" --publish-at 2099-01-01T12:00 --dry-run --json >/dev/null
	@$(SMOKE) posts list --json >/dev/null 2>&1; test $$? -eq 2
	@$(SMOKE) --profile work posts list --json >/dev/null 2>&1; test $$? -eq 3
	@$(SMOKE) --profile work comments unanswered --json >/dev/null 2>&1; test $$? -eq 3
	@! $(SMOKE) --profile work posts create $(SMOKE_DIR)/clip.mp4 --caption x --privacy public --json >/dev/null 2>&1
	@for c in "auth login" "auth status" "auth logout" "auth set-client" "auth key" 		"channel" "accounts list" "posts create" "posts list" "posts get" "posts uploads" "posts recover" 		"posts forget" "comments list" "comments unanswered" "comments reply" 		"categories" "quota" "api" "config set" "config show" "self-update" \
		"profiles list" "profiles add" "profiles rename" "profiles remove" "profiles adopt"; do 		$(SMOKE) $$c --help >/dev/null || exit 1; done
	@echo "smoke ok"

verify: fmt-check lint test smoke

define SIGN
if [ -x "$$HOME/Dev/cli-common/scripts/dev-sign.sh" ]; then \
	"$$HOME/Dev/cli-common/scripts/dev-sign.sh" "$(SIGN_TARGET)"; \
else echo "cli-common/scripts/dev-sign.sh not found — $(SIGN_TARGET) left ad-hoc signed"; fi
endef

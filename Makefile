.PHONY: ui build build-image build-image-headless clean run-dev run-minimal wasm minimal-config help

TARGET ?= docker
TMPDIR ?= /tmp
MINIMAL_CONFIG := $(TMPDIR)/minimal-wanaku.yaml
DEV_MGMT_LISTEN ?= 127.0.0.1:8080

.DEFAULT_GOAL := help

ui:  ## Build admin UI
	cd ui/admin && yarn install && yarn build

build: ui  ## Build release binary
	cargo build --release -p wanaku-server

## Build the full container image.
## TARGET controls the build environment: docker (default), minikube, openshift.
## Example: make build-image TARGET=minikube
build-image:  ## Build the full container image.
	cargo build-image --target $(TARGET)

## Build the headless container image (no embedded admin UI).
## Example: make build-image-headless TARGET=openshift
build-image-headless:  ## Build the headless container image (no embedded admin UI).
	cargo build-image-headless --target $(TARGET)

clean-ui:  ## Remove UI build artifacts
	rm -rf ui/admin/dist ui/admin/node_modules

clean: clean-ui  ## Clean build artifacts
	cargo clean

##@ Development

## Build WASM action modules needed by the evaluator (safety-review,
## assembly-filter, opa-allow) and copy them into actions/dist/.
## Requires cargo-component and the Rust wasm32-wasip1 target.
## See Prerequisites in CONTRIBUTING.md.
wasm:  ## Build WASM action modules (safety-review, assembly-filter, opa-allow)
	@set -e; \
	export PATH="$(HOME)/.cargo/bin:$$PATH"; \
	if ! command -v cargo-component >/dev/null 2>&1; then \
		echo "ERROR: cargo-component is not installed."; \
		echo "  Install it with: cargo install cargo-component --version 0.21.1 --locked"; \
		echo "  See Prerequisites in CONTRIBUTING.md."; \
		exit 1; \
	fi; \
	if [ ! -d "$$(rustc --print target-libdir --target wasm32-wasip1)" ]; then \
		echo "ERROR: Rust target wasm32-wasip1 is not installed."; \
		echo "  With rustup: rustup target add wasm32-wasip1"; \
		echo "  See Prerequisites in CONTRIBUTING.md."; \
		exit 1; \
	fi; \
	for dir in actions/safety-review actions/assembly-filter actions/opa-allow; do \
		echo "Building $$dir..."; \
		(cd $$dir && cargo component build --release --locked); \
	done; \
	stage=$$(mktemp -d "actions/.dist-stage.XXXXXX"); \
	trap 'rm -rf "$$stage"' EXIT; \
	for dir in actions/safety-review actions/assembly-filter actions/opa-allow; do \
		name=$$(sed -n 's/^name[[:space:]]*=[[:space:]]*"\(.*\)"/\1/p' "$$dir/Cargo.toml" | head -n1 | tr '-' '_'); \
		cp "$$dir/target/wasm32-wasip1/release/$$name.wasm" "$$stage/$$name.wasm"; \
	done; \
	mkdir -p actions/dist; \
	for file in "$$stage"/*.wasm; do \
		cmp -s "$$file" "actions/dist/$${file##*/}" || mv -f "$$file" actions/dist/; \
	done; \
	trap - EXIT; \
	rm -rf "$$stage"; \
	echo "WASM actions built into actions/dist/"

# Minimal wanaku config for development (no forwards, no evaluators needing external services).
minimal-config:  ## Create minimal wanaku config in temp dir
	@set -e; \
	tmp=$$(mktemp "$(MINIMAL_CONFIG).XXXXXX"); \
	trap 'rm -f "$$tmp"' EXIT; \
	printf 'governance:\n  default:\n    mode: enforce\n    no_match: deny\n    on_failure: deny\n    audit_level: basic\n' > "$$tmp"; \
	mv -f "$$tmp" "$(MINIMAL_CONFIG)"; \
	trap - EXIT; \
	echo "Created $(MINIMAL_CONFIG)"

# Classic dev run: uses wanaku.yaml from the repo root.
# Management API binds to loopback by default; override DEV_MGMT_LISTEN to expose it.
# A non-loopback address also needs WANAKU_AUTH_BOUNDARY=public_unauthenticated_dev.
run-dev: wasm  ## Build WASM actions and start the server with the classic config
	WANAKU_MGMT_LISTEN="$(DEV_MGMT_LISTEN)" cargo run

# Minimal dev run: uses the generated minimal config without persisted state.
run-minimal: minimal-config  ## Start the server with the generated minimal config
	WANAKU_PERSIST_BACKEND=none WANAKU_MGMT_LISTEN="$(DEV_MGMT_LISTEN)" cargo run -- --wanaku-config "$(MINIMAL_CONFIG)"

help:  ## Display this help
	@awk 'BEGIN {FS = ":.*##"; printf "\nUsage:\n  make \033[36m<target>\033[0m\n"} /^[0-9A-Za-z_%-]+:.*?##/ { printf "  \033[36m%-30s\033[0m %s\n", $$1, $$2 } /^##@/ { printf "\n\033[1m%s\033[0m\n", substr($$0, 5) } ' $(MAKEFILE_LIST)

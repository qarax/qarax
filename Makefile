.PHONY: build build-release test test-deps clean openapi help lint fmt shfmt shellcheck ruff-fmt ci-checks verify-fast verify-integration verify-kvm verify-changed sqlx-prepare check-fmt check-clippy check-test check-sqlx check-openapi check-e2e-lint check-audit check-shell check-conventions check-webui webui appliance-build appliance-push run-local stop-local

# On macOS, override default musl target (linker fails cross-compiling from Mac)
UNAME_S := $(shell uname -s)
ifeq ($(UNAME_S),Darwin)
  CARGO_TARGET := --target $(shell rustc -vV 2>/dev/null | grep '^host:' | cut -d' ' -f2)
else
  CARGO_TARGET :=
endif

CONTAINER_ENGINE ?= docker
APPLIANCE_IMAGE ?= ghcr.io/yourorg/qarax-vmm-host
APPLIANCE_TAG ?= dev
APPLIANCE_TARGET ?= x86_64-unknown-linux-musl
CLOUD_HYPERVISOR_VERSION_FILE ?= versions/cloud-hypervisor-version
CLOUD_HYPERVISOR_VERSION ?= $(shell tr -d '\n' < $(CLOUD_HYPERVISOR_VERSION_FILE))
FIRECRACKER_VERSION_FILE ?= versions/firecracker-version
FIRECRACKER_VERSION ?= $(shell tr -d '\n' < $(FIRECRACKER_VERSION_FILE))

help:
	@echo "Available targets:"
	@echo "  make build      - Build all packages and generate OpenAPI spec"
	@echo "  make openapi    - Generate OpenAPI spec only"
	@echo "  make sqlx-prepare - Regenerate .sqlx, the offline query cache, after changing a query"
	@echo "  make test       - Run all tests (the DB tests in a throwaway Postgres container)"
	@echo "  make test-deps  - Start Postgres on localhost:5432 (sqlx-prepare needs it)"
	@echo "  make clean      - Clean build artifacts"
	@echo "  make lint       - Run clippy + e2e lint (same flags as CI)"
	@echo "  make fmt        - Run cargo fmt + shfmt (format)"
	@echo "  make verify-fast        - Fast verification tier (zero DB, zero /dev/kvm)"
	@echo "  make verify-integration - Integration tier (ephemeral Postgres + migrations + DB/HTTP tests)"
	@echo "  make verify-kvm         - KVM E2E tier (requires /dev/kvm), then a check for leftover Compose resources"
	@echo "  make verify-changed     - Fast verification routed to files changed since origin/master"
	@echo "  make ci-checks  - Run every non-KVM CI check (verify-fast + verify-integration)"
	@echo "  make webui      - Build the web UI (webui/build, served at /ui with UI_DIR=webui/build)"
	@echo "  make ruff-fmt   - Run ruff format on the e2e tests"
	@echo "  make appliance-build - Build bootc appliance image locally"
	@echo "  make appliance-push  - Push appliance image to registry"
	@echo "  make run-local       - Run full stack locally (qarax + qarax-node + Postgres) via Docker"
	@echo "  make run-local VM=1  - Same, but the node is the appliance image as a bootc microVM"
	@echo "  make stop-local      - Stop and remove the local Docker stack and volumes"

# Unified verification entrypoint (cargo xtask verify ...). Using CARGO_TARGET
# keeps it working on macOS where the workspace musl default cannot link.
XTASK = cargo run $(CARGO_TARGET) --package xtask --

# Writes openapi.yaml. Naming no package resolves features as a --workspace
# build does, so with that build's features (OPENAPI_FEATURES) it reuses it.
GENERATE_OPENAPI = SQLX_OFFLINE=true cargo run $(CARGO_TARGET) $(OPENAPI_FEATURES) --bin generate-openapi

build:
	cargo build --workspace $(CARGO_TARGET)
	$(GENERATE_OPENAPI)

# The release binaries CI hands to the e2e job (musl, with OpenTelemetry).
build-release:
	SQLX_OFFLINE=true cargo build --workspace --release $(OTEL_FEATURES) $(CARGO_TARGET)

openapi:
	$(GENERATE_OPENAPI)

# The Postgres sqlx-prepare makes its throwaway database in (make test-deps).
DATABASE_URL ?= postgres://qarax:qarax@localhost:5432/qarax

# The unit tests, then the DB-backed ones against a throwaway Postgres container.
test:
	$(XTASK) verify --tier fast --only unit
	$(XTASK) verify --tier integration --only db-tests

# Postgres on localhost:5432 (scripts/start_db.sh), for sqlx-prepare.
test-deps:
	@if nc -z localhost 5432 2>/dev/null; then \
		echo "Postgres appears to be running on 5432"; \
	else \
		./scripts/start_db.sh; \
	fi

clean:
	cargo clean

# Linting and formatting
lint:
	$(XTASK) verify --tier fast --only clippy,e2e-lint

fmt: ruff-fmt shfmt
	cargo +nightly fmt --all

# Unified verification tiers and thin CI check aliases (single source of truth:
# `xtask/`, invoked identically locally and in .github/workflows/*).
OTEL_FEATURES = --features qarax/otel,qarax-node/otel

verify-fast:
	$(XTASK) verify --tier fast

verify-integration:
	$(XTASK) verify --tier integration

verify-kvm:
	$(XTASK) verify --tier kvm

verify-changed:
	$(XTASK) verify --tier fast --changed

ci-checks: verify-fast verify-integration

check-fmt:
	$(XTASK) verify --tier fast --only fmt

check-clippy:
	$(XTASK) verify --tier fast --only clippy

check-test: test

check-openapi:
	$(XTASK) verify --tier fast --only openapi

check-sqlx:
	$(XTASK) verify --tier integration --only sqlx

# Writes .sqlx, the offline query cache SQLX_OFFLINE builds check the queries
# against.
sqlx-prepare:
	$(call sqlx_prepare)

# sqlx-cli's prepare against a throwaway database migrated from scratch and
# dropped afterwards, so a local database with another build's migrations
# applied can't get in the way and stays as it was. $(1): prepare's flags.
define sqlx_prepare
	@url=$(DATABASE_URL)_sqlx_$$$$; \
	trap 'cargo sqlx database drop -y -f -D "$$url" >/dev/null' EXIT; \
	cargo sqlx database create -D "$$url" && \
	cargo sqlx migrate run -D "$$url" && \
	cargo sqlx prepare --workspace $(1) -D "$$url"
endef

check-e2e-lint:
	$(XTASK) verify --tier fast --only e2e-lint

check-audit:
	$(XTASK) verify --tier fast --only audit

check-conventions:
	$(XTASK) verify --tier fast --only conventions

check-webui:
	$(XTASK) verify --tier fast --only webui

# The web UI's static build, in webui/build.
webui:
	cd webui && pnpm install --frozen-lockfile && pnpm build

check-shell:
	$(XTASK) verify --tier fast --only shell

# Tracked and new shell scripts that still exist (a deleted file stays in the
# index until it's staged).
SHELL_SCRIPTS = $(shell git ls-files -co --exclude-standard '*.sh' | while read -r f; do [ -f "$$f" ] && echo "$$f"; done)

shfmt:
	shfmt -w -i 0 $(SHELL_SCRIPTS)

shellcheck:
	shellcheck -x $(SHELL_SCRIPTS)

ruff-fmt:
	@cd e2e && uv run ruff format .

appliance-build:
	cargo build --release -p qarax-node -p qarax-init --target $(APPLIANCE_TARGET)
	$(CONTAINER_ENGINE) build \
		-f deployments/Containerfile.qarax-vmm \
		--build-arg CLOUD_HYPERVISOR_VERSION=$(CLOUD_HYPERVISOR_VERSION) \
		--build-arg FIRECRACKER_VERSION=$(FIRECRACKER_VERSION) \
		--build-arg NODE_ARTIFACTS_SHA=$(shell sha256sum versions/node-artifacts.env | cut -d' ' -f1) \
		--build-arg QARAX_VERSION=$(APPLIANCE_TAG) \
		-t $(APPLIANCE_IMAGE):$(APPLIANCE_TAG) \
		.

appliance-push:
	$(CONTAINER_ENGINE) push $(APPLIANCE_IMAGE):$(APPLIANCE_TAG)

run-local:
	./hack/run-local.sh $(if $(filter 1,$(VM)),--vm)

stop-local:
	./hack/run-local.sh --cleanup

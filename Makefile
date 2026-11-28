# fta — developer tasks. Run `make` or `make help` to list targets.
# Self-documenting: a target followed by `## text` shows up in `make help`;
# a line starting with `##@` starts a new section.

CARGO          ?= cargo
MDBOOK         ?= mdbook
MDBOOK_VERSION ?= 0.4.40
DOCS_DIR       := docs

.DEFAULT_GOAL := help
.PHONY: help build release test fmt fmt-check clippy layers affected proto-lint check ci clean \
        docs docs-serve docs-clean install-tools

##@ General

help: ## Show this help
	@printf "\nUsage: make \033[36m<target>\033[0m\n"
	@awk 'BEGIN {FS = ":.*## "} \
	  /^[a-zA-Z0-9_.-]+:.*?## / { printf "  \033[36m%-15s\033[0m %s\n", $$1, $$2 } \
	  /^##@/ { printf "\n\033[1m%s\033[0m\n", substr($$0, 5) }' $(MAKEFILE_LIST)
	@echo

##@ Build and test

build: ## Build the workspace (debug)
	$(CARGO) build --workspace

release: ## Build the workspace (release)
	$(CARGO) build --workspace --release

test: ## Build all binaries, then run all tests (end-to-end tests need the binaries)
	$(CARGO) build --workspace --bins
	FTA_E2E_REQUIRED=1 $(CARGO) test --workspace

fmt: ## Format all code
	$(CARGO) fmt --all

fmt-check: ## Check formatting without changing files
	$(CARGO) fmt --all --check

clippy: ## Lint with clippy (warnings are errors)
	$(CARGO) clippy --workspace --all-targets -- -D warnings

layers: ## Check architecture rules (layer order, license boundary, forbidden deps)
	$(CARGO) xtask layers

affected: ## List crates affected by changes since main (and their dependents)
	$(CARGO) xtask affected

proto-lint: ## Lint and format-check the protobuf schemas (needs buf)
	cd proto && buf lint && buf format -d --exit-code

check: fmt-check layers clippy test ## Run fmt-check, layers, clippy and tests

ci: check docs ## Run everything CI runs (checks + docs build)

clean: docs-clean ## Remove build artifacts
	$(CARGO) clean

##@ Documentation

docs: ## Build the design docs site (mdBook) into docs/book
	$(MDBOOK) build $(DOCS_DIR)

docs-serve: ## Serve the docs locally with live reload and open a browser
	$(MDBOOK) serve $(DOCS_DIR) --open

docs-clean: ## Remove the built docs site
	rm -rf $(DOCS_DIR)/book

##@ Setup

install-tools: ## Install developer tools (mdBook, rustfmt, clippy)
	$(CARGO) install mdbook --version $(MDBOOK_VERSION) --locked
	rustup component add rustfmt clippy

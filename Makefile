.PHONY: help run check fmt build install clean
.DEFAULT_GOAL := help

DIR ?= .

help: ## List targets
	@awk -F ':.*## ' '/^[a-z]+:.*## / {printf "%-9s %s\n", $$1, $$2}' $(MAKEFILE_LIST)

run: ## Run the picker (make run DIR=~/code)
	cargo run -- "$(DIR:~/%=$(HOME)/%)"

check: ## Check formatting, lint and test
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings
	cargo test

fmt: ## Format the code
	cargo fmt

build: ## Build the optimised binary, target/release/neiker
	cargo build --release --locked

install: ## Install neiker into ~/.cargo/bin
	cargo install --path . --locked

clean: ## Remove build output
	cargo clean

SHELL := /usr/bin/env bash
.ONESHELL:
.SHELLFLAGS := -euo pipefail -c

NODE_VERSION := $(shell tr -d '[:space:]' < console/.nvmrc)
FNM_NODE_BIN := $(HOME)/.local/share/fnm/node-versions/v$(NODE_VERSION)/installation/bin

.PHONY: check test test-rust test-console fmt-check clippy check-docs check-shell audit docker-build quickstart demo

check: fmt-check clippy test-rust test-console check-docs check-shell

test: test-rust test-console

fmt-check:
	cargo fmt --all --check

clippy:
	cargo clippy --workspace --all-targets --locked -- -D warnings

test-rust:
	bash scripts/test-rust.sh

test-console:
	if [ -d "$(FNM_NODE_BIN)" ]; then export PATH="$(FNM_NODE_BIN):$$PATH"; fi
	unset NODE_USE_SYSTEM_CA
	npm --prefix console ci --ignore-scripts --no-audit --no-fund
	npm --prefix console run typecheck
	npm --prefix console run lint
	npm --prefix console run build
	npm --prefix console test

check-docs:
	bash scripts/check-docs.sh

check-shell:
	find scripts deploy -type f -name '*.sh' -exec shellcheck -S warning {} +

audit:
	cargo audit

docker-build:
	docker build -f deploy/Dockerfile -t kurogate:dev .

quickstart:
	docker compose -f deploy/compose.quickstart.yaml up -d

demo:
	docker compose -f deploy/compose.local.yaml up --build -d

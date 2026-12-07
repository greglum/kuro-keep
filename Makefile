SHELL := $(shell command -v bash)
.ONESHELL:
.SHELLFLAGS := -euo pipefail -c

NODE_VERSION := $(shell tr -d '[:space:]' < console/.nvmrc)
FNM_NODE_BIN := $(HOME)/.local/share/fnm/node-versions/v$(NODE_VERSION)/installation/bin
NVM_NODE_BIN := $(HOME)/.nvm/versions/node/v$(NODE_VERSION)/bin
VOLTA_BIN := $(HOME)/.volta/bin
MISE_NODE_BIN := $(HOME)/.local/share/mise/installs/node/$(NODE_VERSION)/bin
ARGS ?=
PREVIEW_VALUES := deploy/helm/kurokeep/examples/preview-ingress.values.yaml
BEDROCK_VALUES := deploy/helm/kurokeep/examples/bedrock-host-credentials.values.yaml

.PHONY: check test test-rust bench-micro bench-load console-install test-console fmt fmt-check clippy check-rustdoc check-invariants check-docs check-shell test-probes helm-lint check-kubernetes compose-config audit deny docker-build quickstart demo

check: fmt-check clippy check-rustdoc test-rust test-console check-invariants check-docs check-shell

test: test-rust test-console

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all --check

clippy:
	cargo clippy --workspace --all-targets --locked -- -D warnings

check-rustdoc:
	RUSTDOCFLAGS='-D rustdoc::broken_intra_doc_links' cargo doc --workspace --no-deps --locked

test-rust:
	bash scripts/test-rust.sh $(ARGS)

bench-micro:
	@cargo bench -p resources --bench hot_paths --locked -- $(ARGS)

bench-load:
	@bash scripts/bench-load.sh $(ARGS)

console-install:
	@for dir in "$(FNM_NODE_BIN)" "$(NVM_NODE_BIN)" "$(VOLTA_BIN)" "$(MISE_NODE_BIN)"; do \
		if [ -d "$$dir" ]; then export PATH="$$dir:$$PATH"; fi; \
	done; \
	unset NODE_USE_SYSTEM_CA; \
	npm --prefix console ci --ignore-scripts --no-audit --no-fund

test-console:
	@for dir in "$(FNM_NODE_BIN)" "$(NVM_NODE_BIN)" "$(VOLTA_BIN)" "$(MISE_NODE_BIN)"; do \
		if [ -d "$$dir" ]; then export PATH="$$dir:$$PATH"; fi; \
	done; \
	unset NODE_USE_SYSTEM_CA; \
	if [ ! -f console/node_modules/.package-lock.json ] || [ console/package-lock.json -nt console/node_modules/.package-lock.json ]; then \
		npm --prefix console ci --ignore-scripts --no-audit --no-fund; \
	fi && \
	npm --prefix console run typecheck && \
	npm --prefix console run lint && \
	npm --prefix console run build && \
	npm --prefix console test

check-invariants:
	bash scripts/check-invariants.sh

check-docs:
	bash scripts/check-docs.sh

check-shell:
	find scripts deploy -type f -name '*.sh' -exec shellcheck -S warning {} +

test-probes:
	bash deploy/host/tests/apply-release-probe.sh
	bash deploy/host/tests/pull-update-probe.sh
	bash deploy/host/tests/recovery-reenable-probe.sh
	bash deploy/host/tests/recovery-fetch-probe.sh
	bash deploy/host/tests/backup-probe.sh

helm-lint:
	helm lint deploy/helm/kurokeep
	helm template kurokeep deploy/helm/kurokeep >/dev/null
	@if output=$$(helm template kurokeep deploy/helm/kurokeep --set replicaCount=2 2>&1); then \
		echo "chart unexpectedly allowed multiple replicas" >&2; exit 1; \
	fi; grep -F "Kurokeep requires replicaCount=1" <<< "$$output"
	@if ! config=$$(helm template kurokeep deploy/helm/kurokeep --show-only templates/configmap.yaml -f "$(PREVIEW_VALUES)" 2>&1); then \
		echo "$$config" >&2; echo "preview ingress: $(PREVIEW_VALUES) did not render" >&2; exit 1; \
	fi; \
	preview_host=$$(awk -F'"' '/^    host = "/ {host = $$2} /^    kind = "preview"$$/ {print host}' <<< "$$config"); \
	if [[ ! "$$preview_host" =~ ^[a-z0-9.-]+$$ ]]; then \
		echo "preview ingress: expected one preview origin in the rendered config" >&2; exit 1; \
	fi; \
	if ! output=$$(helm template kurokeep deploy/helm/kurokeep --show-only templates/ingress.yaml -f "$(PREVIEW_VALUES)" 2>&1); then \
		echo "$$output" >&2; echo "preview ingress: $(PREVIEW_VALUES) did not render" >&2; exit 1; \
	fi; \
	plain=$$(tr -d "\"'" <<< "$$output"); \
	wildcard="*.$$preview_host"; \
	route=$$'\n    - host: '"$$wildcard"$$'\n      http:\n        paths:\n          - path: /\n            pathType: Prefix\n'; \
	tls=$$'\n    - hosts:\n      - '"$$wildcard"$$'\n'; \
	secret="$$tls"$$'      secretName: kurokeep-preview-wildcard-tls\n'; \
	missing=""; \
	if [[ "$$plain" != *"$$route"* ]]; then missing="an ingress.hosts rule for $$wildcard with path / (Prefix)"; \
	elif [[ "$$plain" != *"$$tls"* ]]; then missing="an ingress.tls entry for $$wildcard"; \
	elif [[ "$$plain" != *"$$secret"* ]]; then missing="secretName kurokeep-preview-wildcard-tls on the wildcard ingress.tls entry"; fi; \
	if [[ -n "$$missing" ]]; then \
		echo "$$output" >&2; \
		echo "preview ingress: $(PREVIEW_VALUES) is missing $$missing" >&2; \
		echo "Minted previews open on subdomains. See Preview ingress in deploy/helm/kurokeep/README.md." >&2; exit 1; \
	fi; echo "preview ingress: wildcard route, TLS host and Secret match $$preview_host"
	@if ! output=$$(helm template kurokeep deploy/helm/kurokeep --show-only templates/deployment.yaml -f "$(BEDROCK_VALUES)" 2>&1); then \
		echo "$$output" >&2; echo "bedrock credentials: $(BEDROCK_VALUES) did not render" >&2; exit 1; \
	fi; \
	plain=$$(tr -d "\"'" <<< "$$output")$$'\n'; \
	env=$$'\n            - name: AWS_CONFIG_FILE\n              value: /run/kurokeep-aws/config\n            - name: AWS_EC2_METADATA_DISABLED\n              value: true\n'; \
	mount=$$'\n            - mountPath: /run/kurokeep-aws\n              name: aws-credentials\n              readOnly: true\n      volumes:\n'; \
	volume=$$'\n        - name: aws-credentials\n          persistentVolumeClaim:\n            claimName: kurokeep-aws-credentials\n            readOnly: true\n'; \
	missing=""; \
	if [[ "$$plain" != *"$$env"* ]]; then missing="AWS_CONFIG_FILE under the mount and AWS_EC2_METADATA_DISABLED=true"; \
	elif [[ "$$plain" != *"$$mount"* ]]; then missing="a read-only directory mount with no subPath"; \
	elif [[ "$$plain" != *"$$volume"* ]]; then missing="a persistentVolumeClaim volume with readOnly: true"; \
	elif [[ "$$plain" != *"automountServiceAccountToken: false"* || "$$plain" == *hostPath* ]]; then missing="automountServiceAccountToken: false with no hostPath volume"; fi; \
	if [[ -n "$$missing" ]]; then \
		echo "$$output" >&2; echo "bedrock credentials: $(BEDROCK_VALUES) is missing $$missing" >&2; exit 1; \
	fi; \
	base=$$(helm template kurokeep deploy/helm/kurokeep --show-only templates/postgres-statefulset.yaml); \
	with=$$(helm template kurokeep deploy/helm/kurokeep --show-only templates/postgres-statefulset.yaml -f "$(BEDROCK_VALUES)"); \
	if [[ "$$base" != "$$with" ]]; then echo "bedrock credentials: $(BEDROCK_VALUES) changes PostgreSQL" >&2; exit 1; fi; \
	echo "bedrock credentials: gateway has the read-only directory mount; PostgreSQL is unchanged"

# One shell with its own pipefail: GNU Make 3.81 (macOS /usr/bin/make) ignores
# .SHELLFLAGS, so a failed render piped into kubeconform would otherwise pass.
check-kubernetes: helm-lint
	set -euo pipefail; \
	kubectl kustomize deploy | kubeconform -strict -summary; \
	helm template kurokeep deploy/helm/kurokeep | kubeconform -strict -summary; \
	helm template kurokeep deploy/helm/kurokeep \
		--set ingress.enabled=true \
		--set ingress.className=nginx \
		--set "ingress.tls[0].secretName=kurokeep-tls" \
		--set "ingress.tls[0].hosts[0]=console.example.test" \
		--set serviceAccount.create=true \
		--set postgres.enabled=false \
		--set networkPolicy.enabled=true \
		--set image.digest=sha256:0000000000000000000000000000000000000000000000000000000000000000 \
		| kubeconform -strict -summary; \
	helm template kurokeep deploy/helm/kurokeep -f "$(PREVIEW_VALUES)" | kubeconform -strict -summary; \
	helm template kurokeep deploy/helm/kurokeep -f "$(BEDROCK_VALUES)" | kubeconform -strict -summary

compose-config:
	ACME_EMAIL=ops@example.test \
	CONSOLE_HOST=console.example.test \
	MIDDLEWARE_HOSTS=site.example.test \
	MIDDLEWARE_IMAGE=ghcr.io/greglum/kurokeep@sha256:0000000000000000000000000000000000000000000000000000000000000000 \
		docker compose -f deploy/compose.yaml config -q
	docker compose -f deploy/compose.local.yaml config -q
	docker compose -f deploy/compose.quickstart.yaml config -q

audit:
	cargo audit

deny:
	cargo deny check advisories bans licenses sources

docker-build:
	docker build -f deploy/Dockerfile -t kurokeep:dev .

quickstart:
	docker compose -f deploy/compose.quickstart.yaml up -d --build

demo:
	docker compose -f deploy/compose.local.yaml up --build -d

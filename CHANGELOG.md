# Changelog

All notable changes to KuroGate will be documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Standalone KuroGate repository extracted from the initial middleware core (`MIT OR Apache-2.0`).
- `KUROGATE_CONFIG` environment variable support (with `MIDDLEWARE_CONFIG` fallback for compatibility).
- `deploy/compose.quickstart.yaml` for 60-second local demo launches using published container images.
- Host pull-to-deploy poller (`deploy/host/pull-update.sh`), systemd service/timer (`deploy/host/kurogate-update.service`, `deploy/host/kurogate-update.timer`), and offline probe suite (`deploy/host/tests/pull-update-probe.sh`).
- Helm chart under `deploy/helm/kurogate` for Kubernetes deployments.
- GitHub Actions CI (`ci.yml`) and multi-arch OCI/Helm release (`release.yml`) workflows.
- `scripts/test-rust.sh` and root `Makefile` for unified local verification.
- SEMOSS selective feature porting guide in `.claude/skills/semoss-feature-port/SKILL.md`.

### Changed

- Primary server CLI binary renamed from `middleware` to `kurogate`, plus updated OpenAPI titles and console branding (`console/src/management/Shell.tsx`).
- Updated `deploy/host/apply-release.sh` to detect the host architecture dynamically (defaulting to `uname -m`, overridable via `MW_PLATFORM`) and accept `io.kurogate.schema` alongside `io.middleware.schema`.
- Updated `scripts/check-docs.sh` and `docs/*.md` to validate standalone repository references (`KUROGATE_*` and `MW_*`).

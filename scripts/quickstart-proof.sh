#!/usr/bin/env bash
# Prove an already started deploy/compose.quickstart.yaml stack.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
exec python3 "$root/scripts/e2e/quickstart.py" "$@"

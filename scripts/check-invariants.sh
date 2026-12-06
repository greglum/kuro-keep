#!/usr/bin/env bash
# Compare the working tree with an explicit base, or the branch point with origin/main.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

base=${1:-}
if [[ -z $base ]] && git rev-parse --verify --quiet refs/remotes/origin/main >/dev/null; then
  base=$(git merge-base HEAD refs/remotes/origin/main)
fi
if [[ -n $base ]]; then
  echo "Checking for edits to existing migrations since $base"
  git diff --exit-code --no-renames --diff-filter=a --name-status "$base" -- migrations/
else
  echo 'No base ref available for migration history'
fi

python3 - <<'PY'
import json
import os
import re
import subprocess
from pathlib import Path

paths = subprocess.check_output(
    ["git", "ls-files", "-z", "--", "migrations/", "crates/", "console/src/", "console/test/"]
)
versions = {}
largest = 0
violations = []

ALLOW_DENY_RE = re.compile(
    r"#!?\[\s*(?:allow|expect)\s*\([^)]*(?:clippy::(?:unwrap_used|todo|dbg_macro)|unsafe_code)[^)]*\)"
)
REQWEST_RAW_RE = re.compile(
    r"\breqwest::(?:Client::(?:new|builder)|ClientBuilder|get)\b"
)
REQWEST_ALLOWLIST = {
    "crates/resources/src/model/http.rs",
    "crates/access/src/oidc.rs",
}
BODY_LIMIT_DISABLE_RE = re.compile(r"\bDefaultBodyLimit::disable\s*\(")
BODY_LIMIT_ALLOWLIST = {"crates/releases/src/lib.rs"}
SETTLED_WRITE_RE = re.compile(r"\bSET\s+state\s*=\s*'settled'")
SETTLED_WRITE_ALLOWLIST = {"crates/resources/src/ledger.rs"}


def iter_non_test_rust_lines(text: str):
    """Yield (lineno, line) outside #[cfg(test)] blocks in a Rust source file."""
    in_cfg_test = False
    pending_cfg_test = False
    brace_depth = 0
    for lineno, line in enumerate(text.splitlines(), 1):
        stripped = line.strip()
        if not in_cfg_test:
            if re.match(r"^#\[cfg\(test\)\]", stripped):
                if "{" in stripped:
                    brace_depth = stripped.count("{") - stripped.count("}")
                    if brace_depth > 0:
                        in_cfg_test = True
                elif not stripped.endswith(";"):
                    pending_cfg_test = True
                continue
            if pending_cfg_test:
                if "{" in stripped:
                    brace_depth = stripped.count("{") - stripped.count("}")
                    pending_cfg_test = False
                    if brace_depth > 0:
                        in_cfg_test = True
                    continue
                if stripped.endswith(";"):
                    pending_cfg_test = False
                    continue
                if stripped.startswith("#[") or stripped.startswith("//") or not stripped:
                    continue
                # Function/mod header continuing onto next line before `{`.
                continue
            yield lineno, line
        else:
            brace_depth += stripped.count("{") - stripped.count("}")
            if brace_depth <= 0:
                in_cfg_test = False
                brace_depth = 0


for name in paths.split(b"\0"):
    if not name:
        continue
    rel = os.fsdecode(name)
    path = Path(rel)
    if path.parts[0] == "migrations":
        match = re.fullmatch(r"migrations/([012][0-9]{3})_[^/]+\.sql", rel)
        if not match or not path.is_file() or path.is_symlink():
            raise SystemExit(f"Invalid migration: {path}")
        version = match[1]
        if version in versions:
            raise SystemExit(f"Duplicate migration {version}: {versions[version]} and {path}")
        versions[version] = path
    elif path.suffix in {".rs", ".ts", ".tsx"}:
        size = path.stat().st_size
        if size > 20_000:
            raise SystemExit(f"{path}: {size:,} bytes exceeds 20,000")
        largest = max(largest, size)

        is_prod_rust = (
            path.suffix == ".rs"
            and len(path.parts) >= 3
            and path.parts[0] == "crates"
            and path.parts[1] != "fixtures"
            and path.parts[2] == "src"
            and not rel.endswith("_tests.rs")
            and path.name != "tests.rs"
        )
        if is_prod_rust:
            text = path.read_text(encoding="utf-8")
            for lineno, line in iter_non_test_rust_lines(text):
                code_part = line.split("//", 1)[0]
                if ALLOW_DENY_RE.search(code_part):
                    violations.append(
                        f"{rel}:{lineno}: production code must not suppress unsafe_code/unwrap_used/todo/dbg_macro; handle errors explicitly."
                    )
                if rel not in REQWEST_ALLOWLIST and REQWEST_RAW_RE.search(code_part):
                    violations.append(
                        f"{rel}:{lineno}: direct reqwest::Client bypasses crates/egress DNS pinning; use model::http_client instead."
                    )
                if rel not in BODY_LIMIT_ALLOWLIST and BODY_LIMIT_DISABLE_RE.search(code_part):
                    violations.append(
                        f"{rel}:{lineno}: DefaultBodyLimit::disable() is allowed only on streaming release uploads in crates/releases/src/lib.rs."
                    )
                if rel not in SETTLED_WRITE_ALLOWLIST and SETTLED_WRITE_RE.search(code_part):
                    violations.append(
                        f"{rel}:{lineno}: paid_operations settlement must go through crates/resources/src/ledger.rs (ADD_SETTLED CTE)."
                    )

# Verify deploy shutdown grace periods >= 3 * shutdown_grace_secs + 10.
limits_src = Path("crates/kernel/src/config/limits.rs").read_text(encoding="utf-8")
grace_match = re.search(r"shutdown_grace_secs:\s*(\d+)\s*,", limits_src)
if not grace_match:
    raise SystemExit("Could not locate default shutdown_grace_secs in crates/kernel/src/config/limits.rs")
min_grace = 3 * int(grace_match[1]) + 10

for deploy_path, pattern, label in (
    ("deploy/compose.yaml", r"^\s*stop_grace_period:\s*(\d+)s\b", "Compose stop_grace_period"),
    ("deploy/kubernetes/middleware.yaml", r"^\s*terminationGracePeriodSeconds:\s*(\d+)\b", "Kubernetes terminationGracePeriodSeconds"),
    ("deploy/helm/kurokeep/values.yaml", r"^\s*terminationGracePeriodSeconds:\s*(\d+)\b", "Helm terminationGracePeriodSeconds"),
):
    m = re.search(pattern, Path(deploy_path).read_text(encoding="utf-8"), re.M)
    if not m:
        violations.append(f"{deploy_path}: missing {label}")
    elif int(m[1]) < min_grace:
        violations.append(
            f"{deploy_path}: {label} is {m[1]}s, below required 3*shutdown_grace_secs+10 ({min_grace}s)."
        )

# Verify console/src/management/connectionPresets.ts wires every preset in connectionPresets.json.
preset_json = json.loads(Path("console/src/management/connectionPresets.json").read_text(encoding="utf-8"))
preset_ts = Path("console/src/management/connectionPresets.ts").read_text(encoding="utf-8")
for entry in preset_json:
    pid = entry["preset"]
    if f"server('{pid}')" not in preset_ts and f'server("{pid}")' not in preset_ts:
        violations.append(
            f"console/src/management/connectionPresets.ts: preset '{pid}' from connectionPresets.json is not wired via server('{pid}')."
        )

if violations:
    raise SystemExit("\n".join(violations))

print(f"{len(versions)} migration versions checked; largest source is {largest:,} bytes; all static invariants passed")
PY

dependencies=$(cargo tree -p server -e normal --locked --prefix none --format '{p}')
if grep -E '^fixtures v' <<< "$dependencies"; then
  echo 'server normal dependencies include fixtures' >&2
  exit 1
fi

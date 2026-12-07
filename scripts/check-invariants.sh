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

DENY_OVERRIDE_RE = re.compile(
    r"\b(?:allow|expect)\s*\([^)]*(?:clippy::(?:unwrap_used|todo|dbg_macro)|unsafe_code)[^)]*\)"
)
DISALLOWED_OVERRIDE_RE = re.compile(
    r"\b(?:allow|expect)\s*\([^)]*clippy::disallowed_methods[^)]*\)"
)
DISALLOWED_ALLOWLIST = {
    "crates/resources/src/model/http.rs",
    "crates/access/src/oidc.rs",
    "crates/releases/src/lib.rs",
}
PAID_OPS_STATE_UPDATE_RE = re.compile(
    r"\bUPDATE\s+paid_operations\b[\s\S]*?\bSET\b[\s\S]*?\bstate\s*=",
    re.IGNORECASE,
)
SETTLED_WRITE_ALLOWLIST = {"crates/resources/src/ledger.rs"}
CFG_TEST_RE = re.compile(r"^#\[\s*cfg\s*\(.*\btest\b.*\)\s*\]$", re.S)


def lex_rust(text: str):
    """Yield (kind, value, lineno) tokens for Rust source, skipping comments."""
    n = len(text)
    i = 0
    line = 1
    while i < n:
        ch = text[i]
        if ch == "\n":
            line += 1
            i += 1
            continue
        if ch.isspace():
            i += 1
            continue
        # Line comment.
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            nl = text.find("\n", i)
            if nl == -1:
                break
            i = nl + 1
            line += 1
            continue
        # Nested block comment.
        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                if text[i] == "\n":
                    line += 1
                    i += 1
                elif text[i : i + 2] == "/*":
                    depth += 1
                    i += 2
                elif text[i : i + 2] == "*/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        # Raw / byte-raw / c-raw string literals: r#"..."#, br#"..."#, cr#"..."#.
        raw_m = re.match(r'(?:br|cr|r)(#*)"', text[i:])
        if raw_m and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            start_line = line
            hashes = raw_m.group(1)
            body_start = i + len(raw_m.group(0))
            end_seq = '"' + hashes
            end_pos = text.find(end_seq, body_start)
            if end_pos == -1:
                body = text[body_start:]
                line += body.count("\n")
                i = n
            else:
                body = text[body_start:end_pos]
                line += body.count("\n")
                i = end_pos + len(end_seq)
            yield ("str", body, start_line)
            continue
        # Normal / byte / c string literals.
        if ch == '"' or (
            ch in ("b", "c")
            and i + 1 < n
            and text[i + 1] == '"'
            and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_"))
        ):
            start_line = line
            i += 1 if ch == '"' else 2
            buf = []
            while i < n:
                c = text[i]
                if c == "\\" and i + 1 < n:
                    if text[i + 1] == "\n":
                        line += 1
                    buf.append(text[i : i + 2])
                    i += 2
                    continue
                if c == '"':
                    i += 1
                    break
                if c == "\n":
                    line += 1
                buf.append(c)
                i += 1
            yield ("str", "".join(buf), start_line)
            continue
        # Char / byte-char literals (avoid confusing lifetimes like `'a`).
        if ch == "'" or (
            ch == "b"
            and i + 1 < n
            and text[i + 1] == "'"
            and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_"))
        ):
            start_line = line
            q = i if ch == "'" else i + 1
            if q + 1 < n and text[q + 1] == "\\":
                end = text.find("'", q + 2)
                if end != -1 and end - q <= 12:
                    line += text[i : end + 1].count("\n")
                    yield ("char", text[i : end + 1], start_line)
                    i = end + 1
                    continue
            elif q + 2 < n and text[q + 2] == "'" and text[q + 1] != "\n":
                yield ("char", text[i : q + 3], start_line)
                i = q + 3
                continue
        if ch.isalpha() or ch == "_":
            j = i + 1
            while j < n and (text[j].isalnum() or text[j] == "_"):
                j += 1
            yield ("ident", text[i:j], line)
            i = j
            continue
        yield ("punct", ch, line)
        i += 1


def extract_non_test_rust(text: str):
    """Return (attributes, string_literals) outside #[cfg(...test...)] items."""
    tokens = list(lex_rust(text))
    n = len(tokens)
    idx = 0
    attrs = []
    strings = []
    pending_test_item = False
    skip_item_brace_depth = 0
    in_skipped_item = False

    while idx < n:
        kind, val, lineno = tokens[idx]
        if in_skipped_item:
            if kind == "punct" and val == "{":
                skip_item_brace_depth += 1
            elif kind == "punct" and val == "}":
                skip_item_brace_depth -= 1
                if skip_item_brace_depth == 0:
                    in_skipped_item = False
            idx += 1
            continue

        # Attribute: #[ ... ] or #![ ... ].
        if kind == "punct" and val == "#":
            start = idx
            k = idx + 1
            if k < n and tokens[k][0] == "punct" and tokens[k][1] == "!":
                k += 1
            if k < n and tokens[k][0] == "punct" and tokens[k][1] == "[":
                depth = 1
                k += 1
                parts = [tokens[start][1]]
                if start + 1 < k - 1:
                    parts.append("!")
                parts.append("[")
                while k < n and depth > 0:
                    tk, tv, _ = tokens[k]
                    if tk == "punct" and tv == "[":
                        depth += 1
                    elif tk == "punct" and tv == "]":
                        depth -= 1
                    parts.append(f'"{tv}"' if tk == "str" else tv)
                    k += 1
                attr_text = re.sub(r"\s*([#!\[\]:(),])\s*", r"\1", " ".join(parts))
                if CFG_TEST_RE.match(attr_text):
                    pending_test_item = True
                elif not pending_test_item:
                    attrs.append((lineno, attr_text))
                idx = k
                continue

        if pending_test_item:
            if kind == "punct" and val == "{":
                pending_test_item = False
                in_skipped_item = True
                skip_item_brace_depth = 1
            elif kind == "punct" and val == ";":
                pending_test_item = False
            idx += 1
            continue

        if kind == "str":
            strings.append((lineno, val))
        idx += 1

    return attrs, strings


def strip_ts_comments(text: str) -> str:
    """Remove // and /* ... */ comments from TS while keeping string literals intact."""
    out = []
    n = len(text)
    i = 0
    while i < n:
        ch = text[i]
        if ch in ("'", '"', "`"):
            q = ch
            out.append(ch)
            i += 1
            while i < n:
                c = text[i]
                out.append(c)
                if c == "\\" and i + 1 < n:
                    out.append(text[i + 1])
                    i += 2
                    continue
                i += 1
                if c == q:
                    break
            continue
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            nl = text.find("\n", i)
            if nl == -1:
                break
            out.append("\n")
            i = nl + 1
            continue
        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            end = text.find("*/", i + 2)
            if end == -1:
                break
            i = end + 2
            continue
        out.append(ch)
        i += 1
    return "".join(out)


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
            attrs, strings = extract_non_test_rust(text)
            for lineno, attr in attrs:
                if DENY_OVERRIDE_RE.search(attr):
                    violations.append(
                        f"{rel}:{lineno}: production code must not suppress unsafe_code/unwrap_used/todo/dbg_macro; handle errors explicitly."
                    )
                if rel not in DISALLOWED_ALLOWLIST and DISALLOWED_OVERRIDE_RE.search(attr):
                    violations.append(
                        f"{rel}:{lineno}: clippy::disallowed_methods may only be allowed in {sorted(DISALLOWED_ALLOWLIST)}."
                    )
            if rel not in SETTLED_WRITE_ALLOWLIST:
                for lineno, lit in strings:
                    if PAID_OPS_STATE_UPDATE_RE.search(lit):
                        violations.append(
                            f"{rel}:{lineno}: paid_operations state updates must go through crates/resources/src/ledger.rs."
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
preset_ts = strip_ts_comments(Path("console/src/management/connectionPresets.ts").read_text(encoding="utf-8"))
for entry in preset_json:
    pid = entry["preset"]
    if f"server('{pid}')" not in preset_ts and f'server("{pid}")' not in preset_ts:
        violations.append(
            f"console/src/management/connectionPresets.ts: preset '{pid}' from connectionPresets.json is not wired via server('{pid}')."
        )

caddy_path = Path("deploy/caddy/Caddyfile")
required_log_redactions = {
    "request>headers>Cookie delete",
    "request>headers>Authorization delete",
    "request>headers>X-Api-Key delete",
    "request>headers>X-Csrf-Token delete",
    "request>headers>Tracestate delete",
    "resp_headers>Set-Cookie delete",
}
# Preserve quoted patterns and placeholders when counting block braces.
caddy_token_re = re.compile(r'"(?:\\.|[^"\\])*"|`[^`]*`|#.*|[^\s#]+')
caddy_lines = caddy_path.read_text(encoding="utf-8").splitlines() if caddy_path.is_file() else []
log_directives = set()
depth = 0
for line in caddy_lines:
    tokens = caddy_token_re.findall(line)
    if tokens and tokens[-1].startswith("#"):
        tokens.pop()
    if depth == 0:
        if tokens == ["(log_fields)", "{"]:
            depth = 1
        continue

    for token in tokens:
        if token == "{":
            depth += 1
        elif token == "}":
            depth -= 1
            if depth == 0:
                break
    if depth == 0:
        for directive in sorted(required_log_redactions - log_directives):
            violations.append(f"{caddy_path}: (log_fields) is missing '{directive}'")
        break
    log_directives.add(" ".join(tokens))
else:
    violations.append(f"{caddy_path}: could not find a complete (log_fields) block")

if violations:
    raise SystemExit("\n".join(violations))

print(f"{len(versions)} migration versions checked; largest source is {largest:,} bytes; all static invariants passed")
PY

dependencies=$(cargo tree -p server -e normal --locked --prefix none --format '{p}')
if grep -E '^fixtures v' <<< "$dependencies"; then
  echo 'server normal dependencies include fixtures' >&2
  exit 1
fi

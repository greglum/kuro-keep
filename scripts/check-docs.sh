#!/usr/bin/env bash
# Checks that Kurokeep Markdown documentation names paths, env vars, links, and make targets
# that exist in this repository, and that image toolchains and doc version pins match the repo.
# Usage: scripts/check-docs.sh [--list]
set -euo pipefail
mw="$(cd "$(dirname "$0")/.." && pwd)"

PY=""
for cand in "$(command -v python3 2>/dev/null || true)" /opt/homebrew/bin/python3 /usr/bin/python3; do
  if [[ -n $cand && -x $cand ]] && "$cand" -c 'import sys' >/dev/null 2>&1; then
    PY=$cand
    break
  fi
done
[[ -n $PY ]] || { echo "check-docs: working python3 not found" >&2; exit 1; }

exec "$PY" -I - "$mw" "$@" <<'PY'
import os, re, subprocess, sys

mw = os.path.realpath(sys.argv[1])
listing = "--list" in sys.argv[2:]

files = []
try:
    top = subprocess.run(
        ["git", "-C", mw, "rev-parse", "--show-toplevel"],
        capture_output=True, text=True, check=True,
    ).stdout.strip()
    if os.path.realpath(top) == mw:
        listed = subprocess.run(
            ["git", "-C", mw, "ls-files", "--cached", "--others", "--exclude-standard"],
            capture_output=True, text=True, check=True,
        ).stdout.splitlines()
        files = [f for f in listed if os.path.exists(os.path.join(mw, f))]
except (OSError, subprocess.CalledProcessError):
    files = []

if not files:
    skip_dirs = {".git", "target", "node_modules", ".local", "dist"}
    for root, dirnames, filenames in os.walk(mw):
        dirnames[:] = [d for d in dirnames if d not in skip_dirs]
        for fn in filenames:
            rel = os.path.relpath(os.path.join(root, fn), mw)
            files.append(rel.replace(os.sep, "/"))

file_set = set(files)
dirs = set()
for f in files:
    d = os.path.dirname(f)
    while d and d not in dirs:
        dirs.add(d)
        d = os.path.dirname(d)
basenames = {os.path.basename(f) for f in files}

TOPS = {"crates", "deploy", "docs", "scripts", "migrations", "console", ".github", ".claude"}
HOST = {"current", "state", "data", "secrets", "releases", "config", "artifacts", "pgdata", "backup-upload"}
CODE = (".rs", ".sh", ".sql", ".ts", ".tsx", ".mjs", ".py", ".tf")
FILE = CODE + (".md", ".toml", ".yaml", ".yml", ".json", ".lock", ".example", ".html", ".service", ".timer")
WORD = re.compile(r"[A-Za-z0-9_.][A-Za-z0-9_./-]*")

corpus_parts = []
for f in files:
    top_dir = f.split("/")[0]
    if top_dir in ("crates", "deploy", "scripts", ".github") and not f.endswith(".md") \
            and f != "scripts/check-docs.sh":
        try:
            with open(os.path.join(mw, f), encoding="utf-8", errors="replace") as fh:
                corpus_parts.append(fh.read())
        except OSError:
            pass
corpus = "\n".join(corpus_parts)

makefile = ""
mk_path = os.path.join(mw, "Makefile")
if os.path.exists(mk_path):
    makefile = open(mk_path, encoding="utf-8").read()

def exists(rel, base):
    for root in (base, mw):
        p = os.path.normpath(os.path.join(root, rel.rstrip("/")))
        r = os.path.relpath(p, mw).replace(os.sep, "/")
        if not r.startswith("..") and (r == "." or r in dirs or r in file_set):
            return True
    return False

def check_path(w, base):
    if not WORD.fullmatch(w) or ".." in w or "//" in w:
        return None
    first = w.split("/")[0]
    if "/" not in w:
        if not w.endswith(CODE):
            return None
        return w in basenames
    if first in HOST or w.startswith("/"):
        return None
    if not w.endswith(FILE) and first not in TOPS:
        return None
    if exists(w, base):
        return True
    if first in TOPS:
        return False
    return any(f.endswith("/" + w) for f in files)

def check_var(name, prefix):
    if prefix:
        return name in corpus
    return re.search(r"\b" + re.escape(name) + r"\b", corpus) is not None

failures = 0
seen = 0
def report(path, line, kind, what, ok):
    global failures, seen
    seen += 1
    if listing:
        print(f"{'ok  ' if ok else 'FAIL'} {kind:5} {path}:{line} {what}")
    elif not ok:
        failures += 1
        print(f"{path}:{line}: {kind} not found: {what}")

def vars_in(text, path, lineno):
    for env_prefix in ("MW_", "KUROKEEP_"):
        for m in re.finditer(env_prefix + r"[A-Z0-9_]*", text):
            name = m.group()
            nxt = text[m.end(): m.end() + 1]
            prefix = name.endswith("_") or nxt in ("*", "<")
            if name != env_prefix:
                report(path, lineno, "var", name + ("*" if prefix else ""), check_var(name, prefix))

# Append-only historical logs legitimately reference files from past releases and waves.
HISTORICAL_LOGS = {"CHANGELOG.md", "docs/improvement-log.md"}
mds = sorted(f for f in files if f.endswith(".md") and f not in HISTORICAL_LOGS)
for md in mds:
    base = os.path.dirname(os.path.join(mw, md))
    lines = open(os.path.join(mw, md), encoding="utf-8").read().split("\n")
    prose, fence = [], False
    for i, line in enumerate(lines, 1):
        if line.lstrip().startswith("```"):
            fence = not fence
            prose.append("")
            continue
        if fence:
            vars_in(line, md, i)
            prose.append("")
        else:
            prose.append(line)
    text = "\n".join(prose)
    def line_of(pos):
        return text.count("\n", 0, pos) + 1
    for m in re.finditer(r"(?<!`)(`+)(?!`)(.+?)(?<!`)\1(?!`)", text, re.S):
        span, ln = m.group(2).strip(), line_of(m.start())
        if "\n\n" in span:
            continue
        vars_in(span, md, ln)
        words = span.split()
        if len(words) >= 2 and words[0] == "make":
            t = words[1]
            report(md, ln, "make", t, re.search(rf"^{re.escape(t)}:", makefile, re.M) is not None)
        for w in words:
            w = w.strip(",;()")
            ok = check_path(w, base)
            if ok is not None:
                report(md, ln, "path", w, ok)
    for m in re.finditer(r"\]\(([^)\s]+)\)", text):
        target = m.group(1).split("#")[0]
        if not target or re.match(r"[a-z]+:", target):
            continue
        report(md, line_of(m.start()), "link", target, exists(target, base))

index = "llms.txt"
if os.path.exists(os.path.join(mw, index)):
    with open(os.path.join(mw, index), encoding="utf-8") as fh:
        for ln, line in enumerate(fh, 1):
            for target in re.findall(r"\]\(([^)\s]+)\)", line):
                report(index, ln, "link", target, exists(target, mw))

init_script = "deploy/postgres/initdb/10-roles.sh"
chart_script = "deploy/helm/kurokeep/files/10-roles.sh"
with open(os.path.join(mw, init_script), "rb") as init, open(os.path.join(mw, chart_script), "rb") as chart:
    report(chart_script, 1, "parity", init_script, init.read() == chart.read())

def pin(rel, pattern):
    """The one value `pattern` captures in `rel`, or None when it is not there exactly once."""
    with open(os.path.join(mw, rel), encoding="utf-8") as fh:
        found = re.findall(pattern, fh.read(), re.M)
    return found[0] if len(found) == 1 else None

# CI reads rust-toolchain.toml and console/.nvmrc, so only the image and doc pins can drift.
VERSION = r"(\d+\.\d+\.\d+)"
IMAGE = VERSION + r"-(?!alpha|beta|rc)[a-z][a-z0-9.-]*@sha256:[0-9a-f]{64} AS "
cargo_ver = pin("Cargo.toml", r'^version = "' + VERSION + r'"$')
cargo_minor = ".".join(cargo_ver.split(".")[:2]) + ".x" if cargo_ver else None
chart_ver = pin("deploy/helm/kurokeep/Chart.yaml", r'^version:\s*' + VERSION + r'$')
for rel, kind, actual, expected in (
    ("deploy/Dockerfile", "rust-pin", pin("deploy/Dockerfile", "^FROM rust:" + IMAGE + "builder$"),
     pin("rust-toolchain.toml", '^channel = "' + VERSION + '"$')),
    ("deploy/Dockerfile", "node-pin", pin("deploy/Dockerfile", "^FROM node:" + IMAGE + "console$"),
     pin("console/.nvmrc", "^" + VERSION + "$")),
    ("SECURITY.md", "version-pin", pin("SECURITY.md", r"pre-1\.0 \(`(\d+\.\d+\.x)`\)"), cargo_minor),
    ("deploy/helm/kurokeep/README.md", "chart-pin", pin("deploy/helm/kurokeep/README.md", r"--version " + VERSION + r"\b"), chart_ver),
):
    report(rel, 1, kind, f"{actual} (expected {expected})", actual is not None and actual == expected)

if failures:
    print(f"check-docs: {failures} broken reference(s) in {len(mds)} files")
    sys.exit(1)
print(f"check-docs: {seen} references in {len(mds)} files, all found")
PY

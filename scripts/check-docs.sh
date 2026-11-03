#!/usr/bin/env bash
# Checks that the middleware's Markdown names things that exist. For every *.md under
# apps/middleware it reads inline code spans and Markdown links, and fails with file:line when:
#   - a repository path (`crates/...`, `deploy/host/backup.sh`, `sql/mysql.rs`) or a code file
#     name (`lexer.rs`) matches no file;
#   - an MW_* environment variable (also in fenced blocks) appears nowhere in crates/, deploy/
#     or scripts/ (`MW_CONN_*` and `MW_CONN_<NAME>` are prefixes);
#   - a `make <target>` names no Makefile target, or a relative link points nowhere.
# Paths resolve against the Markdown file's folder, apps/middleware and the repository root;
# a path that does not start at a top-level folder may also be a suffix of a file in the subtree
# (`search/resp.rs`). Only the files local CI's middleware gate selects count (INPUTS below), so a
# reference elsewhere in the repository fails as not found. Host paths (`state/...`, `current/...`) and paths with placeholders are
# not checked. Needs the parent repository; a clean export skips the check.
# Usage: scripts/check-docs.sh [--list]   (--list prints what it checks)
set -euo pipefail
mw="$(cd "$(dirname "$0")/.." && pwd)"
exec python3 -I - "$mw" "$@" <<'PY'
import os, re, subprocess, sys

mw = sys.argv[1]
listing = "--list" in sys.argv[2:]
try:
    repo = subprocess.run(["git", "-C", mw, "rev-parse", "--show-toplevel"], capture_output=True,
                          text=True, check=True).stdout.strip()
except (OSError, subprocess.CalledProcessError):
    repo = ""
if not repo or not os.path.isdir(os.path.join(repo, "apps", "middleware")) or \
        not os.path.samefile(os.path.join(repo, "apps", "middleware"), mw):
    print("check-docs: skipped, needs the parent repository")
    sys.exit(0)

files = subprocess.run(["git", "-C", repo, "ls-files", "--cached", "--others", "--exclude-standard"],
                       capture_output=True, text=True, check=True).stdout.splitlines()
# Only the files local CI's middleware gate selects and keys on (scripts/ci/changed-paths.mjs
# MIDDLEWARE, gate-reuse.sh), so a change anywhere else cannot break this check unseen.
INPUTS = ("apps/middleware/", "scripts/middleware/", "infra/terraform/envs/middleware/",
          "docs/specs/middleware-cutover-runbook.md", "docs/specs/middleware-evidence/")
files = [f for f in files if f.startswith(INPUTS) and os.path.exists(os.path.join(repo, f))]
dirs = set()
for f in files:
    d = os.path.dirname(f)
    while d and d not in dirs:
        dirs.add(d)
        d = os.path.dirname(d)
basenames = {os.path.basename(f) for f in files}
sub = [f[len("apps/middleware/"):] for f in files if f.startswith("apps/middleware/")]

TOPS = {"crates", "deploy", "docs", "scripts", "migrations", "console", "infra", "apps"}
HOST = {"current", "state", "data", "secrets", "releases", "config", "artifacts", "pgdata"}
CODE = (".rs", ".sh", ".sql", ".ts", ".tsx", ".mjs", ".py", ".tf")
FILE = CODE + (".md", ".toml", ".yaml", ".yml", ".json", ".lock", ".tftpl", ".example", ".html")
WORD = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_./-]*")

corpus = []
for f in sub:
    if f.split("/")[0] in ("crates", "deploy", "scripts") and not f.endswith(".md") \
            and f != "scripts/check-docs.sh":
        try:
            with open(os.path.join(mw, f), encoding="utf-8", errors="replace") as fh:
                corpus.append(fh.read())
        except OSError:
            pass
corpus = "\n".join(corpus)

makefiles = ""
for m in (os.path.join(repo, "Makefile"), os.path.join(mw, "Makefile")):
    if os.path.exists(m):
        makefiles += open(m, encoding="utf-8").read()

def exists(rel, base):
    for root in (base, mw, repo):
        p = os.path.normpath(os.path.join(root, rel.rstrip("/")))
        r = os.path.relpath(p, repo)
        if not r.startswith("..") and (r in dirs or (r.startswith(INPUTS) and os.path.isfile(p))):
            return True
    return False

def check_path(w, base):
    """None when not a checked path, else True or False."""
    if not WORD.fullmatch(w) or ".." in w or "//" in w:
        return None
    first = w.split("/")[0]
    if "/" not in w:
        if not w.endswith(CODE):
            return None
        return w in basenames
    if first in HOST:
        return None
    if not w.endswith(FILE) and first not in TOPS:
        return None
    if exists(w, base):
        return True
    if first in TOPS:
        return False
    return any(f.endswith("/" + w) for f in sub)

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
    for m in re.finditer(r"MW_[A-Z0-9_]*", text):
        name = m.group()
        nxt = text[m.end(): m.end() + 1]
        prefix = name.endswith("_") or nxt in ("*", "<")
        if name != "MW_":
            report(path, lineno, "var", name + ("*" if prefix else ""), check_var(name, prefix))

mds = sorted(f for f in sub if f.endswith(".md"))
for md in mds:
    path = os.path.join("apps/middleware", md)
    base = os.path.dirname(os.path.join(mw, md))
    lines = open(os.path.join(mw, md), encoding="utf-8").read().split("\n")
    prose, fence = [], False
    for i, line in enumerate(lines, 1):
        if line.lstrip().startswith("```"):
            fence = not fence
            prose.append("")
            continue
        if fence:
            vars_in(line, path, i)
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
        vars_in(span, path, ln)
        words = span.split()
        if len(words) >= 2 and words[0] == "make":
            t = words[1]
            report(path, ln, "make", t, re.search(rf"^{re.escape(t)}:", makefiles, re.M) is not None)
        for w in words:
            w = w.strip(",;()")
            ok = check_path(w, base)
            if ok is not None:
                report(path, ln, "path", w, ok)
    for m in re.finditer(r"\]\(([^)\s]+)\)", text):
        target = m.group(1).split("#")[0]
        if not target or re.match(r"[a-z]+:", target):
            continue
        report(path, line_of(m.start()), "link", target, exists(target, base))

if failures:
    print(f"check-docs: {failures} broken reference(s) in {len(mds)} files")
    sys.exit(1)
print(f"check-docs: {seen} references in {len(mds)} files, all found")
PY

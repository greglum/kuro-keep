"""Run the local end-to-end proof in order and write the evidence ledger. Called by
scripts/e2e-local.sh, which owns stack bring-up. Dependent checks are SKIPPED after a failure.
"""

from __future__ import annotations

import argparse
import subprocess
import sys
import time
from pathlib import Path

import checks_access as access
import checks_paid as paid
import checks_releases as releases
import checks_ui as ui
from stack import DOCKER, GIT, MW, STACK, Fail, Ledger, compose, wait_for_fixture

CHECKS = [
    # id, title, function, needs
    ("a", "Operator sign-in through the fixture issuer", releases.operator_sign_in, ()),
    ("b", "Two apps activate independently; pinned assets survive activation and rollback", releases.release_lifecycle, ("a",)),
    ("d", "Identity, grants, substitution, revocation, rollback", access.ac02_ac03, ("b",)),
    ("e", "SQL, vector with sources, streamed generation, answer with sources", access.ac04_ac06, ("d",)),
    ("f1", "Concurrent admission and duplicate idempotency key", paid.ac07, ("d",)),
    ("f2", "Kill mid-stream leaves the operation unresolved", paid.ac09_kill, ("d",)),
    ("g", "Backup, verify, isolated restore", paid.ac11, ("f2",)),
    ("f3", "Reconcile with a reason, audited", paid.ac09_reconcile, ("f2",)),
    ("h", "Preview isolation (direct and in the console iframe)", ui.ac14, ("b", "d")),
    ("h2", "Preview renders the full release (iframe and direct visit)", ui.ac14_render, ("h",)),
    ("i", "Console and workbench accessibility, layout, keyboard", ui.ac12, ("d",)),
    ("j", "Console at /platform/: deep link, assets, sign-in, API, SSE", ui.ac15, ("d",)),
    # Last, so the records it leaves (disabled) never change an earlier check's evidence.
    ("k", "Console forms: connection, duplicate ID inline, model resource, grant and removal", ui.forms, ("d",)),
]


def selection_error(only: str) -> str | None:
    """Return why an --only selection cannot run, or None. Checks share in-memory state, so a
    selected check needs every check it depends on (transitively) in the same run. Missing
    checks are never added automatically: some of them change server state."""
    valid_ids = [c[0] for c in CHECKS]
    requested = {x.strip() for x in only.split(",")}
    unknown = sorted(requested.difference(valid_ids))
    if unknown:
        return f"invalid --only check id(s): {', '.join(unknown)}; valid ids: {', '.join(valid_ids)}"
    needs = {c[0]: c[3] for c in CHECKS}
    problems: list[str] = []
    wanted = set(requested)
    for cid in valid_ids:
        if cid not in requested:
            continue
        closure: set[str] = set()
        stack = list(needs[cid])
        while stack:
            n = stack.pop()
            if n not in closure:
                closure.add(n)
                stack.extend(needs[n])
        missing = closure - requested
        if missing:
            ordered = [x for x in valid_ids if x in closure]
            problems.append(f"check {cid} needs {', '.join(ordered)} (missing {', '.join(x for x in ordered if x in missing)})")
            wanted |= closure
    if not problems:
        return None
    fix = ",".join(x for x in valid_ids if x in wanted)
    return "; ".join(problems) + f". Run --only {fix}"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out")
    ap.add_argument("--only", help="comma-separated check ids (for iteration; full proof starts with --fresh)")
    ap.add_argument("--check-selection", action="store_true", help="validate --only and exit; touches no stack")
    args = ap.parse_args()
    only: set[str] | None = None
    if args.only is not None:
        if err := selection_error(args.only):
            print(f"error: {err}", file=sys.stderr)
            return 2
        only = {x.strip() for x in args.only.split(",")}
    if args.check_selection:
        return 0
    if not args.out:
        ap.error("--out is required")
    try:
        wait_for_fixture()
        server = compose("ps", "--quiet", "middleware").strip()
        if not server or "\n" in server:
            raise Fail("expected one running fixture server")
        image = subprocess.run(  # noqa: S603 - fixed Docker command and compose container ID
            [DOCKER, "inspect", "--type", "container", "--format", "{{.Image}}", server],
            capture_output=True,
            text=True,
            timeout=10,
            check=True,
        ).stdout.strip()
    except (Fail, subprocess.SubprocessError) as exc:
        print(f"e2e preflight: {exc}", file=sys.stderr)
        return 1
    head = subprocess.run(  # noqa: S603 - git on PATH
        [GIT, "-C", str(MW), "rev-parse", "--short", "HEAD"], capture_output=True, text=True
    ).stdout.strip()
    ledger = Ledger(
        Path(args.out),
        meta={
            "proof": "kurokeep local end-to-end (scripts/e2e-local.sh)",
            "started_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "worktree_head": head,
            "stack_dir": str(STACK.relative_to(MW)) if STACK.is_relative_to(MW) else "external",
            "stack_image": image,
            "note": "Fixtures only: OIDC issuer and deterministic model provider. No live provider, no spend. "
            "No cookies, tokens, keys or preview URLs are recorded.",
        },
    )
    ledger.meta["readyz"] = 200
    st: dict = {}
    for cid, title, fn, needs in CHECKS:
        if only and cid not in only:
            continue
        st["_ev"] = {}
        ledger.run(cid, title, lambda fn=fn: fn(st), needs, partial=lambda: st["_ev"])
    ledger.meta["finished_at"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    ledger.save()
    bad = [c["id"] for c in ledger.checks if c["result"] != "PASS"]
    print(f"\n{len(ledger.checks) - len(bad)} PASS, {len(bad)} not PASS {bad} -> {args.out}")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())

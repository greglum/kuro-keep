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
from stack import CONSOLE, GIT, MW, STACK, WORKAROUNDS, Ledger, request

CHECKS = [
    # id, title, function, needs
    ("a", "Operator sign-in through the fixture issuer", releases.operator_sign_in, ()),
    ("b", "AC01 two apps activate independently; pinned assets survive activation and rollback", releases.ac01, ("a",)),
    ("c", "AC13-local portfolio baseline against live and earlier local captures", releases.ac13_local, ("b",)),
    ("d", "AC02/AC03 identity, grants, substitution, revocation, rollback", access.ac02_ac03, ("b",)),
    ("e", "AC04-AC06 SQL, vector with sources, streamed generation, answer with sources", access.ac04_ac06, ("d",)),
    ("f1", "AC07 concurrent admission and duplicate idempotency key", paid.ac07, ("d",)),
    ("f2", "AC08/AC09 kill mid-stream leaves the operation unresolved", paid.ac09_kill, ("d",)),
    ("g", "AC11 backup, verify, isolated restore", paid.ac11, ("f2",)),
    ("f3", "AC09 reconcile with a reason, audited", paid.ac09_reconcile, ("f2",)),
    ("h", "AC14 preview isolation (direct and in the console iframe)", ui.ac14, ("b",)),
    ("h2", "AC14 preview renders the full release (iframe and direct visit)", ui.ac14_render, ("h",)),
    ("i", "AC12 console and workbench accessibility, layout, keyboard", ui.ac12, ("d",)),
    ("j", "AC15 console at /platform/: deep link, assets, sign-in, API, SSE", ui.ac15, ("d",)),
    # Last, so the records it leaves (disabled) never change an earlier check's evidence.
    ("k", "Console forms: connection, duplicate ID inline, model resource, grant and removal", ui.forms, ("d",)),
]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True)
    ap.add_argument("--only", help="comma-separated check ids (for iteration; the proof is a full run)")
    args = ap.parse_args()
    head = subprocess.run(  # noqa: S603 - git on PATH
        [GIT, "-C", str(MW), "rev-parse", "--short", "HEAD"], capture_output=True, text=True
    ).stdout.strip()
    export_head = STACK / "EXPORT_HEAD"
    ledger = Ledger(
        Path(args.out),
        meta={
            "proof": "middleware local end-to-end (scripts/e2e-local.sh)",
            "started_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "worktree_head": head,
            "stack_dir": str(STACK.relative_to(MW)) if STACK.is_relative_to(MW) else "external",
            "stack_source": export_head.read_text().strip() if export_head.exists() else "working tree",
            "note": "Fixtures only: OIDC issuer and deterministic model provider. No live provider, no spend. "
            "No cookies, tokens, keys or preview URLs are recorded.",
        },
    )
    ready = request(f"{CONSOLE}/readyz")
    ledger.meta["readyz"] = ready.status
    only = set(args.only.split(",")) if args.only else None
    st: dict = {}
    for cid, title, fn, needs in CHECKS:
        if only and cid not in only:
            continue
        st["_ev"] = {}
        ledger.run(cid, title, lambda fn=fn: fn(st), needs, partial=lambda: st["_ev"])
    ledger.meta["harness_workarounds"] = sorted(WORKAROUNDS)
    ledger.meta["finished_at"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    ledger.save()
    bad = [c["id"] for c in ledger.checks if c["result"] != "PASS"]
    print(f"\n{len(ledger.checks) - len(bad)} PASS, {len(bad)} not PASS {bad} -> {args.out}")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())

"""Checks f-g: AC07 admission and idempotency, AC08/AC09 kill mid-stream and reconciliation, AC11
backup and isolated restore (docs/RECOVERY.md). The model fixture's /v1/dispatches is the dispatch
oracle; it resets when the fixture container is recreated, so every count is a before/after delta.
"""

from __future__ import annotations

import http.client
import json
import os
import shutil
import subprocess
import threading
import time
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

from checks_access import generate, idem
from checks_releases import op
from stack import (
    COMPOSE,
    CONSOLE,
    FIXTURE,
    MODEL,
    OIDC,
    RESTORE_PORT,
    STACK,
    WORK,
    WORKBENCH,
    Fail,
    Session,
    State,
    compose,
    dispatches,
    expect,
    psql,
    request,
    sign_in,
    wait_http,
)

RESTORE_CONSOLE = f"http://console-restore.localhost:{RESTORE_PORT}"
RESTORE_SITE = f"http://site-restore.localhost:{RESTORE_PORT}"
# recovery.sh names sets by UTC stamp; a fixed one keeps reruns idempotent.
STAMP = "20000101T000000Z"
BACKUP = f"/var/lib/middleware/backups/{STAMP}"
BASH = shutil.which("bash") or "bash"


def _total() -> int:
    return int(dispatches().get("total", 0))


def ac07(st: State) -> dict[str, Any]:
    o, uid = op(st), st["user_id"]
    for body in (
        {"type": "user_app", "principal_id": uid, "app_id": "fixture"},
        {"type": "app_resource", "app_id": "fixture", "resource_id": "fixture-model", "operation": "model.generate"},
    ):
        r = o.post("/admin/grants", body)
        expect(r.status in (200, 201, 204), f"grant {body}: {r.brief()}")
    # One estimate (accounting::chat_tokens) is 11 for the text (8 brackets, three short words,
    # single spaces free) + 4 for the message + 3 for the reply + 20 max_tokens = 38 tokens; the
    # limit fits one, not two (76). [[slow]] keeps the first open while the second reserves.
    content, max_tokens, limit, estimate = "[[slow]] [[long]] go", 20, 40, 38
    r = o.call("PUT", "/admin/budgets/fixture", {"token_limit": limit, "cost_limit_micros": 1000000, "max_concurrent": 4})
    expect(r.status in (200, 204), f"fixture budget {r.brief()}")
    u = sign_in(FIXTURE, "user-1", app=True)

    before = _total()
    gate = threading.Barrier(2)
    results: list = [None, None]

    def call(i: int) -> None:
        gate.wait()
        results[i] = generate(u, content, max_tokens)

    threads = [threading.Thread(target=call, args=(i,)) for i in range(2)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(60)
    concurrent_dispatches = _total() - before
    outcomes = []
    for status, events in results:
        terminal = events[-1] if events else ("none", {})
        outcomes.append(
            {"status": status, "terminal": terminal[0], **({"code": terminal[1].get("code")} if status != 200 else {})}
        )
    ok = [x for x in outcomes if x["status"] == 200 and x["terminal"] == "done"]
    refused = [x for x in outcomes if x["status"] == 429 and x.get("code") == "allowance_exhausted"]
    expect(len(ok) == 1 and len(refused) == 1, f"concurrent outcomes {outcomes}")
    expect(concurrent_dispatches == 1, f"{concurrent_dispatches} dispatches for two concurrent calls")

    # Duplicate Idempotency-Key on the workbench: no second dispatch, no replayed output.
    w = st["user"]
    key = idem()
    before = _total()
    first = generate(w, "duplicate key check", 8, key)
    dup = w.post(
        "/models/fixture-model/generate",
        {"messages": [{"role": "user", "content": "duplicate key check"}], "max_tokens": 8},
        headers={"idempotency-key": key, "accept": "text/event-stream"},
    )
    other = w.post(
        "/models/fixture-model/generate",
        {"messages": [{"role": "user", "content": "different input"}], "max_tokens": 8},
        headers={"idempotency-key": key, "accept": "text/event-stream"},
    )
    dup_dispatches = _total() - before
    expect(first[0] == 200 and first[1][-1][0] == "done", f"first call {first[0]} {[n for n, _ in first[1]]}")
    expect(
        dup.status == 200 and (dup.json or {}).get("duplicate") is True,
        f"duplicate answered {dup.status} {dup.body[:200]!r}",
    )
    expect(b"delta" not in dup.body, "duplicate replayed output")
    expect(other.status == 409 and other.code == "idempotency_conflict", f"same key, other input: {other.brief()}")
    expect(dup_dispatches == 1, f"{dup_dispatches} dispatches for one key used three times")
    return {
        "budget": {"token_limit": limit, "estimate_tokens": estimate},
        "concurrent": outcomes,
        "concurrent_dispatches": concurrent_dispatches,
        "duplicate": {
            "first": first[0],
            "second": {"status": dup.status, "duplicate": True, "billing_state": dup.json.get("billing_state")},
            "same_key_other_input": other.brief(),
            "dispatches": dup_dispatches,
        },
    }


def _hang(w: Session, out: dict) -> None:
    """Open a [[hang]] generation and keep reading until the server goes away."""
    origin = urlsplit(w.origin)
    conn = http.client.HTTPConnection("127.0.0.1", origin.port, timeout=120)
    body = json.dumps({"messages": [{"role": "user", "content": "[[hang]] wait"}], "max_tokens": 16})
    conn.request(
        "POST",
        "/_mw/api/v1/models/fixture-model/generate",
        body=body,
        headers={
            "Host": origin.netloc,
            "content-type": "application/json",
            "accept": "text/event-stream",
            "Origin": WORKBENCH,
            "x-csrf-token": w.csrf,
            "idempotency-key": idem(),
            "Cookie": "; ".join(f"{k}={v}" for k, v in w.cookies.items()),
        },
    )
    try:
        r = conn.getresponse()
        out["status"], out["request_id"] = r.status, r.getheader("x-mw-request-id")
        out["received"] = r.read().decode(errors="replace")
    except (OSError, http.client.HTTPException) as e:
        out["ended"] = type(e).__name__
    finally:
        conn.close()


def ac09_kill(st: State) -> dict[str, Any]:
    w = st["user"]
    ev = st["_ev"]
    # AC08 provider failures first: a mid-stream failure ends with exactly one `error` event.
    status, events = generate(w, "[[fail-mid]] partial", 8)
    names = [n for n, _ in events]
    expect(status == 200 and names[-1] == "error" and names.count("done") == 0, f"fail-mid events {names}")
    rid = dict(events)["start"]["request_id"]
    rs = w.get(f"/requests/{rid}")
    ev["fail_mid"] = {
        "events": names,
        "request_status": rs.status,
        "billing_state": (rs.json or {}).get("billing_state"),
    }

    before = _total()
    out: dict = {}
    t = threading.Thread(target=_hang, args=(w, out), daemon=True)
    t.start()
    deadline = time.time() + 15
    while _total() == before and time.time() < deadline:
        time.sleep(0.2)
    expect(_total() == before + 1, "the [[hang]] generation never reached the provider")
    compose("kill", "middleware")
    t.join(10)
    ev["hang"] = {
        "http_status": out.get("status"),
        "client_end": out.get("ended", "eof"),
        "events_before_kill": [ln[6:].strip() for ln in out.get("received", "").splitlines() if ln.startswith("event:")],
    }
    rid = out.get("request_id")
    expect(bool(rid), "no request id from the hung stream")
    compose("start", "middleware")
    # The fixtures share the middleware's network namespace, which the kill destroyed.
    compose("up", "-d", "--no-deps", "--force-recreate", "oidc", "model")
    wait_http(f"{CONSOLE}/readyz")
    wait_http(f"{OIDC}/.well-known/openid-configuration")
    wait_http(f"{MODEL}/v1/dispatches")
    ops = op(st).get("/admin/operations?state=unresolved").json["items"]
    mine = [x for x in ops if x.get("request_id") == rid]
    expect(len(mine) == 1 and mine[0]["state"] == "unresolved", f"operation for {rid} not unresolved: {mine or ops}")
    st["unresolved"] = {"request_id": rid}
    ev["after_restart"] = {"unresolved_listed": True, "state": mine[0]["state"], "fields": sorted(mine[0])}
    return ev


def _exec(*cmd: str, timeout: int = 600) -> str:
    return compose("exec", "-T", "middleware", *cmd, timeout=timeout)


def _recovery(*args: str) -> str:
    """deploy/host/recovery.sh against the local stack, as the host runs it (bash 4 or later)."""
    root = WORK / "recovery-root"
    (root / "state").mkdir(parents=True, exist_ok=True)
    env = {**os.environ, "MW_ROOT": str(root), "MW_COMPOSE": " ".join(COMPOSE), "MW_LOCK_HELD": "1"}
    cmd = [BASH, str(STACK / "deploy/host/recovery.sh"), *args]
    p = subprocess.run(cmd, capture_output=True, text=True, timeout=900, env=env, check=False)  # noqa: S603 - fixed script
    if p.returncode != 0:
        raise Fail(f"recovery.sh {args[0]} exited {p.returncode}: {(p.stderr or p.stdout).strip()[-600:]}")
    return p.stdout


def ac11(st: State) -> dict[str, Any]:
    ev = st["_ev"]
    # recovery.sh refuses to overwrite a set or an isolated copy, so clear the previous run's.
    compose("--profile", "e2e", "rm", "-sf", "middleware-restore", check=False)
    _exec("rm", "-rf", BACKUP, "/var/lib/middleware/restore")
    psql("postgres", "DROP DATABASE IF EXISTS mw_restore")
    # The fixture app is public in the set, then off and protected on live: both must carry over.
    visibility = psql("mw_control", "SELECT asset_visibility FROM apps WHERE id = 'fixture'")
    # Two API keys in the set; one is revoked on live after it. GET /v1/models makes no provider call.
    o = op(st)
    me = next(p["id"] for p in o.get("/admin/principals?limit=200").json["items"] if p["subject"] == "operator-1")
    body = {"app_id": "workbench", "principal_id": me}
    made = [o.post("/admin/api-keys", {**body, "name": f"e2e-restore-{n}"}) for n in (1, 2)]
    expect(all(r.status == 201 for r in made), f"create api keys {[r.status for r in made]}")
    keys = [r.json for r in made]
    psql("mw_control", "UPDATE apps SET asset_visibility = 'public' WHERE id = 'fixture'")
    try:
        out = _recovery("set", BACKUP).splitlines()
    finally:
        psql("mw_control", f"UPDATE apps SET asset_visibility = '{visibility}' WHERE id = 'fixture'")  # noqa: S608 - read from the local test database
    ev["backup"] = next((ln for ln in out if ln.startswith("recovery set /")), "FAILED").replace(BACKUP, "<set>")
    ev["verify"] = "verified" if any(ln.startswith("recovery set verified") for ln in out) else "FAILED"
    expect(ev["verify"] == "verified", "verify-backup did not verify")
    manifest = json.loads(_exec("cat", f"{BACKUP}/recovery-manifest.json"))
    ev["manifest"] = {k: manifest.get(k) for k in ("snapshot_at", "migration_version")}
    ev["manifest"]["active"] = manifest.get("active")

    # After the snapshot, on the live database: revoke one grant, revoke and re-grant another, and
    # turn a model off. A restore must not bring the first back, keep the second, and leave the
    # model off rather than holding it for reenable (docs/RECOVERY.md).
    key = "principal_id::text || ' ' || resource_id || ' ' || operation"
    rows = psql("mw_control", f"SELECT {key} FROM user_resource_grants ORDER BY 1 LIMIT 2").splitlines()  # noqa: S608 - fixed SQL
    expect(len(rows) == 2, f"need two user-resource grants to revoke, found {rows}")
    # The live grants as they were, put back exactly on every path; later checks use them.
    psql("mw_control", "DROP TABLE IF EXISTS e2e_saved_grants; CREATE TABLE e2e_saved_grants AS TABLE user_resource_grants")
    try:
        first = f"({key}) = (SELECT min({key}) FROM e2e_saved_grants)"  # noqa: S608 - fixed SQL
        second = f"({key}) = (SELECT max(k) FROM (SELECT {key} AS k FROM e2e_saved_grants ORDER BY 1 LIMIT 2) s)"  # noqa: S608 - fixed SQL
        psql("mw_control", f"DELETE FROM user_resource_grants WHERE {first}")  # noqa: S608 - fixed SQL
        psql("mw_control", f"DELETE FROM user_resource_grants WHERE {second}")  # noqa: S608 - fixed SQL
        psql(
            "mw_control",
            "INSERT INTO user_resource_grants (principal_id, resource_id, operation) "  # noqa: S608 - fixed SQL
            f"SELECT principal_id, resource_id, operation FROM e2e_saved_grants WHERE {second}",
        )
        expect(o.post(f"/admin/api-keys/{keys[0]['id']}/revoke").status == 200, "revoke api key")
        psql("mw_control", "UPDATE resources SET enabled = false WHERE id = 'fixture-model'")
        psql("mw_control", "UPDATE apps SET enabled = false, asset_visibility = 'protected' WHERE id = 'fixture'")
        # docs/RECOVERY.md: one command restores into mw_restore and data/restore, carries those
        # revocations over, holds paid resources, and checks the copy against the manifest.
        out = _recovery("restore", STAMP).splitlines()
    finally:
        psql("mw_control", "UPDATE resources SET enabled = true WHERE id = 'fixture-model'")
        psql("mw_control", f"UPDATE apps SET enabled = true, asset_visibility = '{visibility}' WHERE id = 'fixture'")  # noqa: S608 - read from the local test database
        psql(
            "mw_control",
            "BEGIN; DELETE FROM user_resource_grants; "
            "INSERT INTO user_resource_grants SELECT * FROM e2e_saved_grants; DROP TABLE e2e_saved_grants; COMMIT;",
        )
        for k in keys:
            o.post(f"/admin/api-keys/{k['id']}/revoke")
    state = dict(ln.removeprefix("state ").split("=", 1) for ln in out if ln.startswith("state "))
    expect(state.get("database") == "mw_restore", f"restore reported {state}")
    copy = set(psql("mw_restore", f"SELECT {key} FROM user_resource_grants").splitlines())  # noqa: S608 - ids read from the local test database
    held = Path(state["held"]).read_text().split()
    model_on = psql("mw_restore", "SELECT enabled FROM resources WHERE id = 'fixture-model'")
    fixture_app = psql("mw_restore", "SELECT enabled::text || ' ' || asset_visibility FROM apps WHERE id = 'fixture'")
    ev["restore"] = {
        "checked": next((ln.split("checked: ", 1)[1] for ln in out if "checked: " in ln), None),
        "revocations": next((ln.split("recovery: ", 1)[1] for ln in out if "revocations applied" in ln), None),
        "held": held,
        "revoked_grant_absent": rows[0] not in copy,
        "regranted_grant_kept": rows[1] in copy,
        "model_turned_off_after_snapshot": {"enabled_in_copy": model_on, "held": "fixture-model" in held},
        "app_turned_off_and_protected_after_snapshot": fixture_app,
    }
    expect(rows[0] not in copy, "a grant revoked after the snapshot came back in the restored copy")
    expect(rows[1] in copy, "a grant revoked and re-granted after the snapshot is missing from the copy")
    expect(model_on == "f" and "fixture-model" not in held, f"model off on live: copy enabled={model_on}, held={held}")
    expect(fixture_app == "false protected", f"fixture app off and protected on live, in the copy: {fixture_app}")
    before = _total()
    compose("up", "-d", "--no-deps", "middleware-restore", profile=True)
    wait_http(f"{RESTORE_CONSOLE}/readyz", seconds=90)

    home = request(f"{RESTORE_SITE}/")
    expect(
        home.status == 200 and home.headers.get("x-mw-release") == "demo-site@1.0.0-test1",
        f"restored demo-site / {home.status} {home.headers.get('x-mw-release')}",
    )
    asset = next(
        (ln.split('"')[1] for ln in home.body.decode(errors="replace").split("src=")[1:] if ln.startswith('"/_r/')),
        None,
    )
    pinned = request(f"{RESTORE_SITE}{asset}").status if asset else None
    expect(pinned == 200, f"restored pinned asset {asset}: {pinned}")
    ro = sign_in(RESTORE_CONSOLE, "operator-1")
    apps = {a["id"]: a.get("active_release") for a in ro.get("/admin/apps").json["items"]}
    unresolved = ro.get("/admin/operations?state=unresolved").json["items"]
    ids = {x["request_id"]: x["state"] for x in unresolved}
    want = st["unresolved"]["request_id"]
    models = {r["id"]: r["enabled"] for r in ro.get("/admin/resources").json["items"] if r["kind"] == "model"}
    redispatched = _total() - before
    ev["restored"] = {
        "active_releases": apps,
        "demo_site_document": home.headers.get("x-mw-release"),
        "pinned_asset": pinned,
        "unresolved_operation_present": ids.get(want) == "unresolved",
        "model_resources_enabled": models,
        "dispatches_since_restore_start": redispatched,
    }
    expect(
        apps.get("demo-site") == "1.0.0-test1" and apps.get("workbench") and apps.get("fixture"),
        f"restored apps {apps}",
    )
    expect(ids.get(want) == "unresolved", f"restored operation state {ids.get(want)}")
    expect(redispatched == 0, f"{redispatched} dispatches after restore")
    auth = [request(f"{RESTORE_CONSOLE}/v1/models", headers={"authorization": f"Bearer {k['token']}"}) for k in keys]
    ev["restored"]["api_keys"] = [f"{r.status} {(r.json or {}).get('error', {}).get('code', '')}".strip() for r in auth]
    expect(ev["restored"]["api_keys"] == ["401 api_key_revoked", "200"], f"api keys after restore: {ev['restored']['api_keys']}")
    expect(not any(models.values()), f"model resources enabled after restore: {models}")
    compose("rm", "-sf", "middleware-restore", profile=True)
    return ev


def ac09_reconcile(st: State) -> dict[str, Any]:
    o, target = op(st), st["unresolved"]
    reason = "e2e: the fixture provider never answered the hung request, so nothing was produced"
    r = o.post(f"/admin/operations/{target['request_id']}/reconcile", {"to": "released_no_charge", "reason": reason})
    expect(r.status == 200, f"reconcile {r.brief()} {r.body[:200]!r}")
    again = o.post(
        f"/admin/operations/{target['request_id']}/reconcile",
        {"to": "settled", "reason": reason, "input_tokens": 1, "output_tokens": 1},
    )
    expect(again.status == 409, f"second reconcile {again.brief()}")
    left = [x for x in o.get("/admin/operations?state=unresolved").json["items"] if x["request_id"] == target["request_id"]]
    audit = o.get("/admin/audit?limit=200").json["items"]
    hits = [a for a in audit if a.get("action") == "operation.reconcile" and a.get("target_id") == target["request_id"]]
    outcomes = sorted({a.get("outcome") for a in hits})
    expect(not left and hits, f"still unresolved {bool(left)}, audit events {len(hits)}")
    return {
        "reconcile": r.status,
        "second_reconcile": again.brief(),
        "audit_events": len(hits),
        "audit_outcomes": outcomes,
        "audit_fields": sorted(hits[0]),
    }

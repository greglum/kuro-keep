"""Checks d-e: AC02/AC03 identity, grants, substitution and revocation; AC04-AC06 the governed
Workbench API (SQL, vector search with sources, streamed generation). Shared helpers for paid calls.
"""

from __future__ import annotations

import json
import os
import time
from typing import Any

from checks_releases import OPS, _activate, _grant, _release_of, _version, op
from stack import CONSOLE, DEMO_SITE, FIXTURE, WORKBENCH, Session, State, expect, request, sign_in

# --- d. AC02 / AC03 --------------------------------------------------------------------------


def _app_calls(s: Session) -> dict[str, int]:
    """One call per governed API, with the status each answered."""
    out = {"GET /app": s.get("/app").status, "GET /usage": s.get("/usage").status}
    out["POST /sql"] = s.post("/sql/facts-sql/regions", {"params": {}}).status
    out["POST /vector"] = s.post(
        "/vector/docs-vector/search",
        {"corpus": "handbook", "query": "visitor hours", "k": 3, "filters": {}},
        headers={"idempotency-key": idem()},
    ).status
    out["POST /generate"] = s.post(
        "/models/fixture-model/generate",
        {"messages": [{"role": "user", "content": "hi"}], "max_tokens": 8},
        headers={"idempotency-key": idem(), "accept": "text/event-stream"},
    ).status
    out["POST /embed"] = s.post("/models/fixture-model/embed", {"inputs": ["hi"]}, headers={"idempotency-key": idem()}).status
    out["GET / (protected asset)"] = request(f"{s.origin}/", cookies=s.cookies).status
    return out


def idem() -> str:
    return f"v1.{int(time.time())}.{os.urandom(16).hex()}"


def ac02_ac03(st: State) -> dict[str, Any]:
    ev = st["_ev"]
    # user-1 signs in on the workbench origin (the principal row is created on first sign-in).
    # 1. No user-app access: the app's files, discovery and every call are refused.
    user = sign_in(WORKBENCH, "user-1", app=True)
    principals = op(st).get("/admin/principals?limit=200").json["items"]
    uid = next((p["id"] for p in principals if p["subject"] == "user-1"), None)
    expect(uid is not None, "user-1 principal not created by sign-in")
    st["user_id"] = uid
    expect(user.csrf == "", "an app session without access was given a CSRF token")
    no_access = _app_calls(user)
    ev["without_app_access"] = no_access
    expect(all(v == 403 for v in no_access.values()), f"a call without app access was not 403: {no_access}")
    # 2. User-app access but no resource grant: discovery lists nothing, every call is forbidden.
    _grant(st, {"type": "user_app", "principal_id": uid, "app_id": "workbench"})
    user = sign_in(WORKBENCH, "user-1", app=True)
    expect(bool(user.csrf), "GET /_mw/api/v1/app returned no csrf_token for an app session with access")
    listed = user.get("/app").json.get("resources")
    calls = {k: v for k, v in _app_calls(user).items() if k.startswith("POST")}
    ev["without_resource_grants"] = {"listed_resources": listed, "calls": calls}
    expect(listed == [] and all(v == 403 for v in calls.values()), f"without resource grants: {listed} {calls}")

    for res, operation in OPS:
        _grant(st, {"type": "app_resource", "app_id": "workbench", "resource_id": res, "operation": operation})
        _grant(st, {"type": "user_resource", "principal_id": uid, "resource_id": res, "operation": operation})
    for body in (
        {"type": "app", "resource": "docs-vector", "corpus": "handbook", "app": "workbench"},
        {"type": "user", "resource": "docs-vector", "corpus": "handbook", "principal": uid},
    ):
        r = op(st).post("/admin/corpus-grants", body)
        expect(r.status in (200, 201, 204), f"corpus grant {body['type']}: {r.brief()}")
    r = op(st).call("PUT", "/admin/budgets/workbench", {"token_limit": 200000, "cost_limit_micros": 1000000, "max_concurrent": 4})
    expect(r.status in (200, 204), f"workbench budget: {r.brief()}")

    user = sign_in(WORKBENCH, "user-1", app=True)
    st["user"] = user
    after = _app_calls(user)
    ev["with_grants"] = after
    expect(all(200 <= v < 300 for v in after.values()), f"a granted call failed: {after}")

    # Substitution: the workbench session elsewhere, and app sessions against administration.
    sub = {
        "workbench cookie on fixture host /_mw/api/v1/app": request(f"{FIXTURE}/_mw/api/v1/app", cookies=user.cookies).brief(),
        "workbench cookie on demo-site host /_mw/api/v1/app": request(
            f"{DEMO_SITE}/_mw/api/v1/app", cookies=user.cookies
        ).brief(),
        "app session on workbench host /api/v1/admin/apps": request(
            f"{WORKBENCH}/api/v1/admin/apps", cookies=user.cookies
        ).brief(),
        "app session on console host /api/v1/admin/apps": request(f"{CONSOLE}/api/v1/admin/apps", cookies=user.cookies).brief(),
        "app session on console host /api/v1/me": request(f"{CONSOLE}/api/v1/me", cookies=user.cookies).brief(),
        "workbench cookie for fixture asset /": request(f"{FIXTURE}/", cookies=user.cookies).brief(),
        "mutation without CSRF": user.post("/sql/facts-sql/regions", {"params": {}}, headers={"x-csrf-token": "x"}).brief(),
        "mutation from another Origin": user.post("/sql/facts-sql/regions", {"params": {}}, headers={"Origin": FIXTURE}).brief(),
    }
    ev["substitution"] = sub
    leaked = {k: v for k, v in sub.items() if v["status"] < 400}
    expect(not leaked, f"substitution succeeded: {leaked}")

    # AC03: revoke, the next call is denied; a release rollback does not restore access.
    _grant(
        st,
        {"type": "user_resource", "principal_id": uid, "resource_id": "facts-sql", "operation": "sql.query"},
        "DELETE",
    )
    denied = user.post("/sql/facts-sql/regions", {"params": {}})
    expect(denied.status == 403, f"after revoke: {denied.brief()}")
    v = _version(st, "workbench")
    expect(_activate(st, "workbench", "wb-2", v).status == 200, "activate wb-2")
    expect(_activate(st, "workbench", "wb-1", v + 1).status == 200, "roll back to wb-1")
    still = user.post("/sql/facts-sql/regions", {"params": {}})
    expect(still.status == 403, f"rollback restored access: {still.brief()}")
    ev["revoke"] = {
        "next_call": denied.brief(),
        "after_release_rollback": still.brief(),
        "active": _release_of(f"{WORKBENCH}/", user.cookies)[1],
    }
    _grant(st, {"type": "user_resource", "principal_id": uid, "resource_id": "facts-sql", "operation": "sql.query"})
    return ev


# --- e. AC04-AC06 ----------------------------------------------------------------------------


def parse_sse(raw: bytes) -> list[tuple[str, dict]]:
    events = []
    for block in raw.decode(errors="replace").replace("\r\n", "\n").split("\n\n"):
        name, data = "message", []
        for line in block.split("\n"):
            if line.startswith("event:"):
                name = line[6:].strip()
            elif line.startswith("data:"):
                data.append(line[5:].lstrip())
        if data:
            try:
                events.append((name, json.loads("\n".join(data))))
            except ValueError:
                events.append((name, {"raw": "\n".join(data)[:80]}))
    return events


def generate(s: Session, content: str, max_tokens: int = 24, key: str | None = None) -> tuple[int, list[tuple[str, dict]]]:
    r = s.post(
        "/models/fixture-model/generate",
        {"messages": [{"role": "user", "content": content}], "max_tokens": max_tokens},
        headers={"idempotency-key": key or idem(), "accept": "text/event-stream"},
    )
    return r.status, (parse_sse(r.body) if r.status == 200 else [("http", r.brief())])


def ac04_ac06(st: State) -> dict[str, Any]:
    u: Session = st["user"]
    ev = st["_ev"]
    info = u.get("/app").json
    by_id = {r["id"]: r for r in info["resources"]}
    ops = [o["name"] for o in by_id["facts-sql"].get("sql_operations", [])]
    corpora = [c["id"] for c in by_id["docs-vector"].get("corpora", [])]
    leaked = [o["name"] for o in by_id["facts-sql"].get("sql_operations", []) if "sql" in o]
    leaked += ["database_url"] if "database_url" in json.dumps(info) else []
    ev["discovery"] = {
        "sql_operations": ops,
        "corpora": by_id["docs-vector"].get("corpora"),
        "release": info.get("release"),
        "csrf_token_present": bool(info.get("csrf_token")),
    }
    expect(
        ops == ["regions", "region_metrics"] and corpora == ["handbook"] and not leaked,
        f"discovery {ev['discovery']} leaked {leaked}",
    )
    r = u.post("/sql/facts-sql/regions", {"params": {}})
    expect(r.status == 200 and len(r.json["rows"]) == 3, f"regions: {r.brief()}")
    ev["sql_regions"] = {
        "rows": len(r.json["rows"]),
        "columns": [c if isinstance(c, str) else c.get("name") for c in r.json["columns"]],
        "truncated": r.json["truncated"],
    }
    r = u.post("/sql/facts-sql/region_metrics", {"params": {"region": "north"}})
    expect(r.status == 200 and len(r.json["rows"]) == 3, f"region_metrics north: {r.brief()}")
    inj = u.post("/sql/facts-sql/region_metrics", {"params": {"region": "x' OR '1'='1"}})
    expect(inj.status == 200 and len(inj.json["rows"]) == 0, f"injection param returned rows: {inj.brief()}")
    missing = u.post("/sql/facts-sql/region_metrics", {"params": {}})
    unknown = u.post("/sql/facts-sql/drop_everything", {"params": {}})
    expect(missing.status == 422 and unknown.status in (404, 422), f"missing {missing.brief()} unknown {unknown.brief()}")
    ev["sql_bounds"] = {"injection_rows": 0, "missing_param": missing.brief(), "unknown_operation": unknown.brief()}

    def search(q: str) -> list[dict]:
        r = u.post(
            "/vector/docs-vector/search",
            {"corpus": "handbook", "query": q, "k": 8, "filters": {}},
            headers={"idempotency-key": idem()},
        )
        expect(r.status == 200, f"search {q!r}: {r.brief()}")
        return r.json["matches"]

    m = search("staffing plan rangers High Hills")
    docs = sorted({x["document_id"] for x in m})
    expect(m and all(x.get("source_ref") and x.get("title") for x in m), "matches carry no sources")
    expect("staffing-plan" not in docs, "restricted document reached user-1 without a document grant")
    # The same corpus through search.query: sources on every result, the restricted document absent.
    r = u.post(
        "/search/docs-vector/query",
        {"corpus": "handbook", "query": "staffing plan rangers High Hills", "k": 8},
        headers={"idempotency-key": idem()},
    )
    expect(r.status == 200 and r.json["trace"]["adapter"] == "pgvector", f"search.query: {r.brief()}")
    found = r.json["results"]
    expect(found and all(x["source"].get("uri") for x in found), "search.query results carry no sources")
    expect("staffing-plan" not in {x["source"]["document_id"] for x in found}, "restricted document reached search.query")
    ev["vector"] = {
        "search_query_results": len(found),
        "matches": len(m),
        "documents": docs,
        "restricted_absent": True,
        "first_source": {k: m[0].get(k) for k in ("document_id", "title", "source_ref", "chunk")},
    }
    r = op(st).post(
        "/admin/corpus-grants",
        {
            "type": "document",
            "resource": "docs-vector",
            "corpus": "handbook",
            "principal": st["user_id"],
            "document": "staffing-plan",
        },
    )
    expect(r.status in (200, 201, 204), f"document grant {r.brief()}")
    with_grant = sorted({x["document_id"] for x in search("staffing plan rangers High Hills")})
    op(st).call(
        "DELETE",
        "/admin/corpus-grants",
        {
            "type": "document",
            "resource": "docs-vector",
            "corpus": "handbook",
            "principal": st["user_id"],
            "document": "staffing-plan",
        },
    )
    without = sorted({x["document_id"] for x in search("staffing plan rangers High Hills")})
    expect(
        "staffing-plan" in with_grant and "staffing-plan" not in without,
        f"document grant toggle: {with_grant} / {without}",
    )
    ev["vector"]["document_grant_toggle"] = {
        "granted": "staffing-plan" in with_grant,
        "revoked": "staffing-plan" not in without,
    }

    status, events = generate(u, "Summarize visitor hours.")
    names = [n for n, _ in events]
    expect(
        status == 200 and names[:1] == ["start"] and "delta" in names and names[-2:] == ["usage", "done"],
        f"stream events {status} {names}",
    )
    usage = dict(events)["usage"]
    ev["generate"] = {"events": names, "start_fields": sorted(dict(events)["start"]), "usage": usage}

    # Answer with sources: search, then generate over the cited chunks.
    hits = search("visitor hours")[:2]
    context = "\n".join(f"[{h['source_ref']}] {h['text']}" for h in hits)
    status, events = generate(u, f"Sources:\n{context}\nQuestion: when do visitor centers open?", max_tokens=64)
    text = "".join(d.get("text", "") for n, d in events if n == "delta")
    expect(status == 200 and events[-1][0] == "done" and text, f"answer stream {status} {[n for n, _ in events]}")
    ev["answer_with_sources"] = {
        "sources": [h["source_ref"] for h in hits],
        "answer_chars": len(text),
        "terminal": events[-1][0],
    }
    return ev

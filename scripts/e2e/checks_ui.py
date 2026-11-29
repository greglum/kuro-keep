"""Checks h-k: AC14 preview isolation, AC12 accessibility and layout, AC15 console at a subpath, and
the console forms journey.
HTTP-level checks run here; browser work runs in browser.mjs (chrome-headless-shell).
"""

from __future__ import annotations

import re
import time
from typing import Any

from checks_access import generate
from checks_preview import DEMO_APP, ac14 as ac14, ac14_render as ac14_render, browser, cookies_for
from checks_releases import op
from stack import CONSOLE, WORKBENCH, State, compose, expect, request, sign_in, wait_http

SUB_CONSOLE = "http://console-sub.localhost:8081"
SUB_WORKBENCH = "http://workbench-sub.localhost:8081"


def ac12(st: State) -> dict[str, Any]:
    o, user = op(st), st["user"]
    nonop = sign_in(CONSOLE, "user-1")
    # user-2 first has no access: the protected app's files are refused by the server, not the UI.
    nobody = sign_in(WORKBENCH, "user-2", app=True)
    refusal = request(f"{WORKBENCH}/", cookies=nobody.cookies)
    # Then user-app access without any resource grant: the Workbench's empty state.
    uid2 = next(p["id"] for p in o.get("/admin/principals?limit=200").json["items"] if p["subject"] == "user-2")
    r = o.post("/admin/grants", {"type": "user_app", "principal_id": uid2, "app_id": "workbench"})
    expect(r.status in (200, 201, 204), f"user-2 workbench access {r.brief()}")
    stranger = nobody
    opc, uc = cookies_for(o), cookies_for(user)
    console = [
        ("apps", "#/apps"),
        ("app-detail", f"#/apps/{DEMO_APP}"),
        ("resources", "#/resources"),
        ("access", "#/access"),
        ("overview", "#/overview"),
        ("audit", "#/operations/audit"),
        ("unresolved-empty", "#/operations/unresolved"),
    ]
    targets = [
        {
            "name": f"console-{n}",
            "url": f"{CONSOLE}/{h}",
            "cookies": opc,
            **({"keyboard": 25} if n in ("apps", "access") else {}),
        }
        for n, h in console
    ]
    targets += [
        {"name": "console-signed-out", "url": f"{CONSOLE}/#/apps", "cookies": []},
        {"name": "console-denied", "url": f"{CONSOLE}/#/apps", "cookies": cookies_for(nonop)},
        {"name": "workbench-main", "url": f"{WORKBENCH}/", "cookies": uc, "keyboard": 20},
        {
            "name": "workbench-sql",
            "url": f"{WORKBENCH}/",
            "cookies": uc,
            "steps": [{"clickRole": {"role": "tab", "name": "SQL"}}],
        },
        {
            "name": "workbench-search",
            "url": f"{WORKBENCH}/",
            "cookies": uc,
            "steps": [{"clickRole": {"role": "tab", "name": "Search"}}],
        },
        {"name": "workbench-empty", "url": f"{WORKBENCH}/", "cookies": cookies_for(stranger)},
        {
            "name": "workbench-streaming",
            "url": f"{WORKBENCH}/",
            "cookies": uc,
            "steps": [
                {"clickRole": {"role": "tab", "name": "Generate"}},
                {"fill": {"selector": "textarea[name=prompt]", "value": "[[slow]] [[long]] streaming state"}},
                {"submit": "[role=tabpanel]:not([hidden]) button[type=submit]"},
                {"wait": 1200},
            ],
        },
    ]
    res = browser({"task": "a11y", "targets": targets, "widths": [320, 1280], "schemes": ["light", "dark"]})
    rows, problems = [], []
    for r in res:
        v = r.get("violations") or []
        rows.append(
            {k: r.get(k) for k in ("target", "width", "scheme", "state", "overflowPx", "error", "pageErrors")}
            | {"violations": v, **({"keyboard": r["keyboard"]} if "keyboard" in r else {})}
        )
        tag = f"{r['target']}@{r['width']}/{r['scheme']}"
        if r.get("error"):
            problems.append(f"{tag}: {r['error']}")
        if v:
            problems.append(f"{tag}: axe {[(x['id'], x['impact'], x['nodes']) for x in v]}")
        if (r.get("overflowPx") or 0) > 0:
            problems.append(f"{tag}: horizontal overflow {r['overflowPx']}px")
        flags = (r.get("state") or {}).get("flags") or []
        if flags and r["target"] != "workbench-empty":
            problems.append(f"{tag}: {flags}")
        if r.get("pageErrors"):
            problems.append(f"{tag}: page errors {r['pageErrors'][:2]}")
        for k in r.get("keyboard") or []:
            if not k["focusVisible"]:
                problems.append(f"{tag}: focus not visible on {k['tag']} {k['name']!r}")
                break
    # Fixed management headers (console files and API) and the workbench app's header policy.
    want = [
        "content-security-policy",
        "x-frame-options",
        "x-content-type-options",
        "referrer-policy",
        "cross-origin-opener-policy",
        "permissions-policy",
    ]
    surfaces = {
        "console /": request(f"{CONSOLE}/"),
        "console /api/v1/me": request(f"{CONSOLE}/api/v1/me", cookies=o.cookies),
        "console /auth/login": request(f"{CONSOLE}/auth/login?return_to=/"),
        "workbench / (app header_policy)": request(f"{WORKBENCH}/", cookies=user.cookies),
    }
    headers = {k: {h: r.headers.get(h) for h in want} for k, r in surfaces.items()}
    for k, hv in headers.items():
        missing = [h for h, v in hv.items() if not v]
        if missing:
            problems.append(f"{k}@http: missing security headers {missing}")
    ev = st["_ev"]
    ev["security_headers"] = headers
    ev.update({"no_access_user_gets": {**refusal.brief(), "content-type": refusal.headers.get("content-type")}, "views": rows})
    # One line per distinct problem, with the views it appeared in.
    grouped: dict[str, list[str]] = {}
    for p in problems:
        tag, _, what = p.partition(": ")
        grouped.setdefault(what, []).append(tag)
    ev["problems"] = [{"problem": k, "views": v} for k, v in grouped.items()]
    expect(
        not problems,
        f"{len(grouped)} distinct problems: " + " | ".join(f"{k} [{len(v)} views]" for k, v in grouped.items()),
    )
    return ev


def ac15(st: State) -> dict[str, Any]:
    ev = st["_ev"]
    compose("up", "-d", "--no-deps", "middleware-subpath", profile=True)
    try:
        wait_http(f"{SUB_CONSOLE}/readyz", seconds=90)
        index = request(f"{SUB_CONSOLE}/platform/")
        cfg = request(f"{SUB_CONSOLE}/platform/config.json")
        assets = re.findall(r'(?:src|href)="\./(assets/[^"]+)"', index.body.decode(errors="replace"))
        asset_status = {a: request(f"{SUB_CONSOLE}/platform/{a}").status for a in assets}
        ev["http"] = {
            "/platform/": index.status,
            "config.json": cfg.json,
            "assets": asset_status,
            "/ (outside base)": request(f"{SUB_CONSOLE}/").status,
            "/platform/deep/link (SPA path)": request(f"{SUB_CONSOLE}/platform/operations").status,
        }
        expect(
            index.status == 200 and assets and all(s == 200 for s in asset_status.values()),
            f"subpath index/assets {ev['http']}",
        )
        expect((cfg.json or {}).get("basePath") == "/platform/", f"config.json {cfg.json}")
        b = browser({"task": "subpath", "console": SUB_CONSOLE, "subject": "operator-1"})
        ev["browser"] = b
        expect(
            b["landedPath"] == "/platform/" and b["landedHash"] == "#/operations/audit",
            f"sign-in round trip landed on {b['landedPath']}{b['landedHash']}",
        )
        expect(
            any(r.startswith("200 ") and r.endswith("/api/v1/admin/audit") for r in b["responses"]),
            "audit API not loaded after sign-in",
        )
        s = sign_in(SUB_CONSOLE, "operator-1")
        ev["api_me"] = s.get("/me").status
        w = sign_in(SUB_WORKBENCH, "user-1", app=True)
        status, events = generate(w, "subpath stream check", 8)
        names = [n for n, _ in events]
        ev["sse"] = {"status": status, "events": names}
        expect(
            ev["api_me"] == 200 and status == 200 and names[0] == "start" and names[-1] == "done",
            f"API/SSE {ev['api_me']} {status} {names}",
        )
    finally:
        compose("rm", "-sf", "middleware-subpath", profile=True, check=False)
    return ev


def _form_problems(b: dict, server: dict) -> list[str]:
    dup, table = b.get("duplicate") or {}, b.get("grantsTable") or {}
    problems = []
    if dup.get("ariaInvalid") != "true" or not dup.get("focused"):
        problems.append(f"duplicate ID not marked or focused: {dup}")
    if "conn-new-id-error" not in (dup.get("describedBy") or []):
        problems.append(f"ID field not described by its error: {dup.get('describedBy')}")
    if "already exists" not in (dup.get("errorText") or ""):
        problems.append(f"duplicate error text {dup.get('errorText')!r}")
    if dup.get("errorColor") != dup.get("borderColor"):
        problems.append(f"error {dup.get('errorColor')} and invalid border {dup.get('borderColor')} differ")
    if (table.get("overflowPx") or 0) > 0 or table.get("removeOutside"):
        problems.append(f"Grants table does not fit at 1280: {table}")
    if not (server["connection"] and server["resource"]):
        problems.append(f"server state {server}")
    if server["grants_left"] or not b.get("removeGone"):
        problems.append(f"grant not removed: {server['grants_left']} left")
    if b.get("pageErrors"):
        problems.append(f"page errors {b['pageErrors'][:2]}")
    return problems


def forms(st: State) -> dict[str, Any]:
    """The console's forms in the browser: connection, duplicate ID inline, model resource, grant."""
    o, ev = op(st), st["_ev"]
    run = format(int(time.time()), "x")
    conn, res = f"e2e-conn-{run}", f"e2e-model-{run}"
    # One unbroken 200-character name, the longest the server takes: the Grants table must wrap it.
    name = (f"journey-{res}-" + "long" * 50)[:200]
    grant = {"type": "app_resource", "app_id": DEMO_APP, "resource_id": res, "operation": "model.generate"}
    try:
        b = browser(
            {
                "task": "forms",
                "console": CONSOLE,
                "cookies": cookies_for(o),
                "connection": conn,
                "resource": res,
                "resourceName": name,
                "app": DEMO_APP,
                "baseUrl": "http://127.0.0.1:9091/v1",
            }
        )
        ev["browser"] = b
        conns = {c["id"] for c in o.get("/admin/connections?limit=200").json["items"]}
        model = next((r for r in o.get("/admin/resources?limit=200").json["items"] if r["id"] == res), None)
        left = o.get(f"/admin/grants?type=app_resource&resource_id={res}").json["items"]
        ev["server"] = {"connection": conn in conns, "resource": model is not None, "grants_left": len(left)}
        problems = _form_problems(b, ev["server"])
        expect(not problems, "; ".join(problems))
    finally:
        # Reruns use fresh IDs, and disabled leftovers take no new work. 404 where a step never ran.
        ev["cleanup"] = {
            "grant": o.call("DELETE", "/admin/grants", grant).status,
            "resource": o.call("PATCH", f"/admin/resources/{res}", {"enabled": False}).status,
            "connection": o.call("PATCH", f"/admin/connections/{conn}", {"enabled": False}).status,
        }
    return ev

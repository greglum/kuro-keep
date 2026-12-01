from __future__ import annotations

import json
import os
import re
import subprocess
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

from checks_releases import DEMO_SITE_RELEASE, op
from stack import CONSOLE, DEMO_SITE, NODE, PREVIEW, Session, State, expect, request, sign_in

# Synthetic external origins used to verify preview CSP (connect-src 'none') blocks outbound fetches.
API_ORIGINS = [
    "https://cdn.example.test",
    "https://api.example.test",
]
DEMO_APP = "demo-site"
PLAYWRIGHT_CORE = os.environ.get("PLAYWRIGHT_CORE", "")
AXE_CORE = os.environ.get("AXE_CORE", "")


def browser(task: dict) -> dict | list:
    env = {**os.environ, "PLAYWRIGHT_CORE": PLAYWRIGHT_CORE, "AXE_CORE": AXE_CORE}
    expect(Path(PLAYWRIGHT_CORE).is_dir(), f"playwright-core not found at {PLAYWRIGHT_CORE!r} (set PLAYWRIGHT_CORE)")
    expect(Path(AXE_CORE).is_dir(), f"axe-core not found at {AXE_CORE!r} (set AXE_CORE)")
    expect(bool(env.get("CHROME_PATH")), "CHROME_PATH (chrome-headless-shell) is not set")
    p = subprocess.run(  # noqa: S603 - fixed node script, task JSON on stdin
        [NODE, str(Path(__file__).with_name("browser.mjs"))],
        input=json.dumps(task),
        env=env,
        capture_output=True,
        text=True,
        timeout=900,
    )
    stderr = re.sub(r"(/_preview/)[0-9a-f]{64}", r"\1<token>", p.stderr, flags=re.IGNORECASE)
    expect(p.returncode == 0, f"browser task {task['task']} exited {p.returncode}: {stderr.strip()[-600:]}")
    return json.loads(p.stdout.strip().splitlines()[-1])


def cookies_for(session: Session) -> list[dict]:
    return [{"name": k, "value": v, "url": session.origin} for k, v in session.cookies.items()]


def _pinned_asset() -> str:
    body = request(f"{DEMO_SITE}/").body.decode(errors="replace")
    m = re.search(r'(/_r/[^"\']+\.(?:js|css))', body)
    expect(m is not None, "no release-pinned asset on the demo-site home page")
    return m.group(1)


def ac14(st: State) -> dict[str, Any]:
    o = op(st)
    ev = st["_ev"]
    asset = _pinned_asset()
    user = st["user"]
    nonop = sign_in(CONSOLE, "user-1")
    refused = {
        "anonymous GET /": request(f"{PREVIEW}/").brief(),
        "anonymous GET pinned asset (no preview open)": request(f"{PREVIEW}{asset}").brief(),
        "user-1 app cookie GET /": request(f"{PREVIEW}/", cookies=user.cookies).brief(),
        "user-1 (non-operator) POST /api/v1/admin/previews": nonop.post(
            "/admin/previews", {"app": DEMO_APP, "release": DEMO_SITE_RELEASE}
        ).brief(),
        "anonymous POST /api/v1/admin/previews": request(
            f"{CONSOLE}/api/v1/admin/previews", "POST", {"app": DEMO_APP, "release": DEMO_SITE_RELEASE}
        ).brief(),
        "anonymous bogus token": request(f"{PREVIEW}/_preview/{'0' * 64}").brief(),
        "anonymous console deep link /api/v1/admin/apps": request(f"{CONSOLE}/api/v1/admin/apps").brief(),
    }
    ev["refused"] = refused
    expect(all(v["status"] in (401, 403) for v in refused.values()), f"a refusal was not 401/403: {refused}")

    # One-time token: requires navigation Fetch Metadata and its minted subdomain host.
    created = o.post("/admin/previews", {"app": DEMO_APP, "release": DEMO_SITE_RELEASE})
    expect(created.status == 201, f"create preview {created.brief()}")
    url = created.json["url"]
    u = urlsplit(url)
    origin = f"{u.scheme}://{u.netloc}"
    expect(re.match(r"^pv-[0-9a-f]{32}\.preview\.localhost$", u.hostname or ""), f"unexpected preview hostname: {u.hostname}")
    nav = {"Sec-Fetch-Site": "none", "Sec-Fetch-Mode": "navigate", "Sec-Fetch-Dest": "document"}
    probe = request(url)
    wrong_host = request(f"{PREVIEW}{u.path}", headers=nav)
    first = request(url, headers=nav)
    second = request(url, headers=nav)
    cookie = first.headers.get("set-cookie", "")
    name, _, rest = cookie.partition("=")
    pc = {name: rest.split(";", 1)[0]}
    with_cookie = request(f"{origin}/", headers=nav, cookies=pc)
    ev["token"] = {
        "headerless_probe": probe.brief(),
        "wrong_host_probe": wrong_host.brief(),
        "first_use": first.status,
        "second_use": second.brief(),
        "cookie_attributes": sorted(a.strip().split("=")[0] for a in cookie.split(";")[1:]),
        "cookie_name": name,
        "preview_document": {
            "status": with_cookie.status,
            "x-mw-release": with_cookie.headers.get("x-mw-release"),
            "csp": with_cookie.headers.get("content-security-policy"),
        },
        "platform_paths_with_preview_cookie": {
            "/_mw/api/v1/app": request(f"{origin}/_mw/api/v1/app", cookies=pc).brief(),
            "/api/v1/me": request(f"{origin}/api/v1/me", cookies=pc).brief(),
            "POST /": request(f"{origin}/", "POST", b"x", cookies=pc).brief(),
        },
        "cookieless pinned asset (minted vs bare)": (
            request(f"{origin}{asset}").status,
            request(f"{PREVIEW}{asset}").status,
        ),
    }
    expect(
        probe.status == 403 and wrong_host.status == 403 and first.status == 302 and second.status == 403,
        f"token probe/reuse: probe {probe.status}, wrong {wrong_host.status}, first {first.status}, second {second.status}",
    )
    expect(
        with_cookie.status == 200 and with_cookie.headers.get("x-mw-release") == f"{DEMO_APP}@{DEMO_SITE_RELEASE}",
        f"preview document {with_cookie.status}",
    )
    expect(
        all(v["status"] >= 400 for v in ev["token"]["platform_paths_with_preview_cookie"].values()),
        "a platform path answered",
    )

    expect(
        ev["token"]["cookieless pinned asset (minted vs bare)"] == (200, 403),
        f"pinned asset status mismatch: {ev['token']['cookieless pinned asset (minted vs bare)']}",
    )
    direct = o.post("/admin/previews", {"app": DEMO_APP, "release": DEMO_SITE_RELEASE}).json["url"]
    b = browser(
        {
            "task": "preview",
            "console": CONSOLE,
            "preview": PREVIEW,
            "cookies": cookies_for(o),
            "directUrl": direct,
            "app": DEMO_APP,
            "release": DEMO_SITE_RELEASE,
            "apiOrigins": API_ORIGINS,
        }
    )
    ev["browser"] = b
    problems = []
    if b.get("iframeSandbox") != "allow-scripts allow-same-origin":
        problems.append(f"iframe sandbox {b.get('iframeSandbox')!r}")
    for where in ("iframe", "direct"):
        part = b.get(where, {})
        pr = part.get("probes") or {}
        if not pr:
            problems.append(f"{where}: preview document never loaded ({part.get('finalPath')})")
            continue
        if any(not v.startswith("blocked") for v in pr["fetches"].values()):
            problems.append(f"{where}: fetch allowed {pr['fetches']}")
        if not pr["stayedOnPage"]:
            problems.append(f"{where}: form submission navigated")
        if where == "iframe" and not pr["topNavigation"].startswith("blocked"):
            problems.append(f"{where}: top navigation {pr['topNavigation']}")
        if pr["popup"] != "blocked" and not pr["popup"].startswith("blocked"):
            problems.append(f"{where}: popup {pr['popup']}")
        if part.get("network", {}).get("reachedNetwork"):
            problems.append(f"{where}: requests reached the network: {part['network']['reachedNetwork']}")
        doc = part.get("document") or {}
        if doc.get("textChars", 0) < 200:
            problems.append(f"{where}: the demo-site did not render ({doc})")
    expect(not problems, "; ".join(problems))
    st["preview_browser"] = b
    return ev


def render_problems(where: str, net: dict[str, Any], doc: dict[str, Any]) -> list[str]:
    """Why one preview mode did not fully render. `net` is recorded before the isolation probes run."""
    problems = []
    if net["failed"]:
        examples = [f"{f['error']} {f['url'].removeprefix(PREVIEW)}" for f in net["failed"][:2]]
        problems.append(f"{where}: {len(net['failed'])} subresources failed, e.g. {examples}")
    if net["pending"]:
        problems.append(f"{where}: {len(net['pending'])} subresources still loading, e.g. {net['pending'][:2]}")
    # byStatus keys end in the status code, for example "pinned /_r/ 404" or "stable path no response".
    codes = {k: k.rsplit(" ", 1)[-1] for k in net["byStatus"]}
    http_errors = {k: n for k, n in net["byStatus"].items() if codes[k].isdigit() and int(codes[k]) >= 400}
    if http_errors:
        problems.append(f"{where}: subresources answered HTTP errors {http_errors}, e.g. {net.get('examplesNot200', [])[:2]}")
    if doc["imagesLoaded"] < doc["images"]:
        problems.append(f"{where}: {doc['imagesLoaded']} of {doc['images']} images loaded")
    return problems


def ac14_render(st: State) -> dict[str, Any]:
    """What the operator actually sees: every preview subresource should load in both modes."""
    b = st["preview_browser"]
    stable = request(f"{PREVIEW}/robots.txt").status  # a stable path without the preview cookie
    out, problems = st["_ev"], []
    out["cookieless stable path status"] = stable
    for where in ("iframe", "direct"):
        net, doc = b[where]["render"], b[where]["document"]
        out[where] = {
            "byStatus": net["byStatus"],
            "failed": len(net["failed"]),
            "failed_examples": [f"{f['error']} {f['url'].removeprefix(PREVIEW)}" for f in net["failed"][:5]],
            "imagesLoaded": f"{doc['imagesLoaded']}/{doc['images']}",
        }
        problems += render_problems(where, net, doc)
    expect(not problems, "; ".join(problems) + f" (a stable path without the cookie answers {stable})")
    return out

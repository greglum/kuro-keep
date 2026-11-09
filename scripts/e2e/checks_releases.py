"""Checks a-c: operator sign-in, AC01 releases and activation, AC13-local baseline. Each function
returns evidence or raises Fail; `st` is the shared run state.
"""

from __future__ import annotations

import io
import json
import os
import subprocess
import sys
import tarfile
from pathlib import Path
from typing import Any

from stack import (
    CONSOLE,
    DOCKER,
    FIXTURE,
    MW,
    NPM,
    PORTFOLIO,
    WORK,
    WORKBENCH,
    Resp,
    Session,
    Skip,
    State,
    expect,
    request,
    sign_in,
)

REPO = MW.parents[1]
# A strict header policy for the protected apps (the console as Workbench, and the fixture app):
# same-origin scripts, styles and API only, never framed.
APP_HEADER_POLICY = {
    "content-security-policy": "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; "
    "font-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'; "
    "object-src 'none'",
    "x-frame-options": "DENY",
    "x-content-type-options": "nosniff",
    "referrer-policy": "no-referrer",
    "cross-origin-opener-policy": "same-origin",
    "permissions-policy": "camera=(), microphone=(), geolocation=()",
}
EVIDENCE = REPO / "docs/specs/middleware-evidence"
PORTFOLIO_RELEASE = "5.0.0-test1"
NODE_VERSION = (MW / "console/.nvmrc").read_text().strip()
NODE_BIN = Path.home() / f".local/share/fnm/node-versions/v{NODE_VERSION}/installation/bin"
OPS = [
    ("facts-sql", "sql.query"),
    ("docs-vector", "vector.search"),
    ("docs-vector", "search.query"),
    ("fixture-model", "model.generate"),
    ("fixture-model", "model.embed"),
]


def op(st: State) -> Session:
    return st["op"]


# --- a. operator sign-in ---------------------------------------------------------------------


def operator_sign_in(st: State) -> dict[str, Any]:
    s = sign_in(CONSOLE, "operator-1")
    me = s.get("/me")
    expect(me.status == 200 and me.json.get("is_operator") is True, f"/me {me.status}, operator flag missing")
    st["op"] = s
    return {"me": me.status, "is_operator": True, "flow": "authorization code + PKCE via fixture issuer"}


# --- b. AC01 ---------------------------------------------------------------------------------


def _create_app(st: State, body: dict) -> None:
    r = op(st).post("/admin/apps", body)
    expect(r.status == 201, f"create app {body['id']}: {r.brief()}")


def _upload(st: State, app: str, archive: Path) -> Resp:
    return op(st).post(
        f"/admin/apps/{app}/releases", archive.read_bytes(), headers={"content-type": "application/gzip"}, timeout=900
    )


def _activate(st: State, app: str, release: str, expected: int) -> Resp:
    return op(st).post(f"/admin/apps/{app}/activate", {"release": release, "expected_version": expected})


def _version(st: State, app: str) -> int:
    return op(st).get(f"/admin/apps/{app}/releases").json["release_version"]


def _pack(dist: Path, app: str, release: str, spec: dict) -> Path:
    spec_path = WORK / f"{app}-{release}-spec.json"
    spec_path.write_text(json.dumps(spec))
    out = WORK / f"{app}-{release}.tar.gz"
    out.unlink(missing_ok=True)
    rel = lambda p: f"/w/{p.relative_to(WORK)}"  # noqa: E731
    p = subprocess.run(  # noqa: S603 - fixed local tools and paths
        [
            DOCKER,
            "run",
            "--rm",
            "-v",
            f"{WORK}:/w",
            "middleware-local:dev",
            "pack",
            rel(dist),
            app,
            release,
            rel(spec_path),
            rel(out),
        ],
        capture_output=True,
        text=True,
    )
    expect(p.returncode == 0, f"middleware pack {app} {release}: {p.stderr.strip()[-300:]}")
    return out


def _build_console(release: str) -> Path:
    out = WORK / f"dist-workbench-{release}"
    env = {**os.environ, "CONSOLE_RELEASE_BASE": f"/_r/{release}/", "PATH": f"{NODE_BIN}:{os.environ['PATH']}"}
    env.pop("NODE_USE_SYSTEM_CA", None)
    p = subprocess.run(  # noqa: S603 - fixed local tools and paths
        [NPM, "run", "build", "--", "--outDir", str(out), "--emptyOutDir"],
        cwd=MW / "console",
        env=env,
        capture_output=True,
        text=True,
        timeout=300,
    )
    expect(p.returncode == 0, f"console build for {release}: {p.stdout[-300:]} {p.stderr[-300:]}")
    return out


def _fixture_dist(release: str) -> Path:
    d = WORK / f"dist-fixture-{release}"
    d.mkdir(parents=True, exist_ok=True)
    (d / "index.html").write_text(
        f'<!doctype html><html lang="en"><head><meta charset="utf-8"><title>Fixture {release}</title>'
        f'<script src="/_r/{release}/app.js" defer></script></head>'
        f"<body><main><h1>Fixture app {release}</h1></main></body></html>\n"
    )
    (d / "app.js").write_text(f'document.body.dataset.release = "{release}";\n')
    return d


def _bad_archive(release: str) -> Path:
    """A release whose manifest digest does not match its file: must be rejected."""
    body = b"tampered\n"
    manifest = {
        "schema": 1,
        "app": "portfolio",
        "release": release,
        "base": f"/_r/{release}/",
        "entry": "index.html",
        "files": {"index.html": {"sha256": "0" * 64, "size": len(body)}},
        "routing": {},
        "stable_paths": [],
        "cache": [],
        "cross_origin_resource": [],
    }
    out = WORK / "portfolio-bad.tar.gz"
    with tarfile.open(out, "w:gz") as t:
        for name, data in (("manifest.json", json.dumps(manifest).encode()), ("index.html", body)):
            info = tarfile.TarInfo(name)
            info.size = len(data)
            t.addfile(info, io.BytesIO(data))
    return out


def _grant(st: State, body: dict, method: str = "POST") -> None:
    r = op(st).call(method, "/admin/grants", body)
    expect(r.status in (200, 201, 204), f"{method} grant {body}: {r.brief()}")


def _release_of(url: str, cookies: dict[str, str] | None = None) -> tuple[Resp, str]:
    r = request(url, cookies=cookies)
    return r, r.headers.get("x-mw-release", "")


def ac01(st: State) -> dict[str, Any]:
    ev = st["_ev"]
    policy = json.loads((WORK / "policy.json").read_text())
    _create_app(st, {"id": "portfolio", **policy})
    for app_id, name in (("workbench", "Workbench"), ("fixture", "Fixture")):
        _create_app(st, {"id": app_id, "display_name": name, "asset_visibility": "protected", "header_policy": APP_HEADER_POLICY})
    opid = op(st).get("/me").json["principal"]["id"]
    st["op_id"] = opid
    for app in ("workbench", "fixture"):
        _grant(st, {"type": "user_app", "principal_id": opid, "app_id": app})

    r = _upload(st, "portfolio", WORK / "portfolio.tar.gz")
    expect(r.status == 201 and r.json.get("state") == "validated", f"portfolio upload {r.brief()}")
    ev["portfolio_upload"] = {k: r.json[k] for k in ("release", "state", "file_count", "unpacked_bytes")}
    r = _activate(st, "portfolio", PORTFOLIO_RELEASE, 0)
    expect(r.status == 200, f"activate portfolio {r.brief()}")
    home, tag = _release_of(f"{PORTFOLIO}/")
    expect(home.status == 200 and tag == f"portfolio@{PORTFOLIO_RELEASE}", f"portfolio / {home.status} {tag!r}")

    # Rejected staging preserves the live release.
    r = _upload(st, "portfolio", _bad_archive("bad-1"))
    expect(r.status >= 400, f"tampered archive was accepted: {r.brief()}")
    _, tag = _release_of(f"{PORTFOLIO}/")
    expect(tag == f"portfolio@{PORTFOLIO_RELEASE}", f"live release changed after a rejected upload: {tag}")
    ev["rejected_upload"] = {**r.brief(), "live_after": tag}

    # Workbench: the console built as a release-pinned app (two builds, for the AC03 rollback).
    wb = {}
    for rel in ("wb-1", "wb-2"):
        archive = _pack(_build_console(rel), "workbench", rel, {"entry": "index.html", "routing": {"spa_fallback": "index.html"}})
        r = _upload(st, "workbench", archive)
        expect(r.status == 201, f"workbench {rel} upload {r.brief()}")
        wb[rel] = r.json["file_count"]
    expect(_activate(st, "workbench", "wb-1", 0).status == 200, "activate workbench wb-1")
    ev["workbench_releases"] = wb

    # Fixture: two tiny releases; old pinned files keep serving across activation and rollback.
    for rel in ("fx-1", "fx-2"):
        r = _upload(st, "fixture", _pack(_fixture_dist(rel), "fixture", rel, {"entry": "index.html"}))
        expect(r.status == 201, f"fixture {rel} upload {r.brief()}")
    fx = sign_in(FIXTURE, "operator-1", app=True)
    expect(_activate(st, "fixture", "fx-1", 0).status == 200, "activate fx-1")
    steps = []

    def look(label: str) -> tuple[str, Resp, Resp]:
        page, tag = _release_of(f"{FIXTURE}/", fx.cookies)
        a1 = request(f"{FIXTURE}/_r/fx-1/app.js", cookies=fx.cookies)
        a2 = request(f"{FIXTURE}/_r/fx-2/app.js", cookies=fx.cookies)
        steps.append(
            {
                "after": label,
                "document_release": tag,
                "fx-1/app.js": a1.status,
                "fx-2/app.js": a2.status,
                "fx-1_body_is_v1": b'"fx-1"' in a1.body,
            }
        )
        return tag, a1, a2

    tag, a1, _ = look("activate fx-1")
    expect(tag == "fixture@fx-1" and a1.status == 200, f"fx-1 not served: {tag} {a1.status}")
    expect(_activate(st, "fixture", "fx-2", 1).status == 200, "activate fx-2")
    tag, a1, _ = look("activate fx-2")
    expect(tag == "fixture@fx-2", f"fx-2 not active: {tag}")
    expect(a1.status == 200 and b'"fx-1"' in a1.body, "old /_r/fx-1/ asset stopped serving after activating v2")
    expect(_activate(st, "fixture", "fx-1", 2).status == 200, "rollback to fx-1")
    tag, a1, a2 = look("rollback to fx-1")
    expect(tag == "fixture@fx-1" and a2.status == 200, f"after rollback: {tag}, fx-2 asset {a2.status}")
    stale = _activate(st, "fixture", "fx-2", 1)
    expect(stale.status == 409 and stale.code == "conflict", f"stale expected_version gave {stale.brief()}")
    ev["fixture_steps"] = steps
    ev["stale_expected_version"] = stale.brief()

    # Independence: the other apps did not move.
    _, ptag = _release_of(f"{PORTFOLIO}/")
    wtag = _release_of(f"{WORKBENCH}/", sign_in(WORKBENCH, "operator-1", app=True).cookies)[1]
    expect(ptag == f"portfolio@{PORTFOLIO_RELEASE}" and wtag == "workbench@wb-1", f"apps moved: {ptag} {wtag}")
    ev["independent"] = {"portfolio": ptag, "workbench": wtag, "fixture": tag}
    return ev


# --- c. AC13-local baseline --------------------------------------------------------------------


def _compare(old: Path, new: Path) -> tuple[int, list[str]]:
    p = subprocess.run(  # noqa: S603 - fixed local tools and paths
        [sys.executable, str(REPO / "scripts/middleware/site_baseline.py"), "compare", str(old), str(new)],
        capture_output=True,
        text=True,
    )
    lines = [ln for ln in p.stdout.splitlines() if ln.startswith(("DIFF ", "ACCEPTED "))]
    # The saved October captures predate the tool's seo fields (#967), so a page read only in the
    # new capture says nothing about the page. A changed seo value in both captures still counts.
    kept = [ln for ln in lines if not ln.endswith("seo read only in the new capture")]
    # A crash prints no DIFF lines: it keeps its own exit status.
    return (0 if p.returncode == 0 or (lines and not kept) else p.returncode), kept


def _category(line: str) -> str:
    body = line.split(" ", 1)[1]
    if "header content-type" in body and "charset=utf-8" in body:
        return "content-type gains charset"
    if ": status 200 -> 301" in body or ("header location None ->" in body):
        return "newer Learn pages 301 to canonical path"
    if body.startswith(("/mele", "/learn/skills/")):
        return "Amplify quirk (/mele, unknown skill)"
    if "[bytes=" in body:
        return "416 range response carries security headers"
    return "unexpected"


def ac13_local(st: State) -> dict[str, Any]:
    if not (REPO / "scripts/middleware/site_baseline.py").exists() or not EVIDENCE.is_dir():
        raise Skip("needs the parent repository's baseline tool and captures (not in a clean export)")
    out = WORK / "baseline-local.json"
    p = subprocess.run(  # noqa: S603 - fixed local tools and paths
        [
            sys.executable,
            str(REPO / "scripts/middleware/site_baseline.py"),
            "capture",
            "--base",
            PORTFOLIO,
            "--out",
            str(out),
        ],
        capture_output=True,
        text=True,
        timeout=600,
    )
    expect(p.returncode == 0, f"capture failed: {p.stdout.strip()} {p.stderr.strip()[-300:]}")
    captured = json.loads(out.read_text())["results"]
    ev = {"capture": p.stdout.strip().split(" -> ")[0], "checks": len(captured)}
    # Against the live site: every difference must fall in a category the delivery record accepts.
    _, live = _compare(EVIDENCE / "baseline-live-2026-10-29.json", out)
    cats: dict[str, list[str]] = {}
    redirected = {ln.split(" ", 1)[1].split(":", 1)[0] for ln in live if ": status 200 -> 301" in ln}
    for ln in live:
        path = ln.split(" ", 1)[1].split(":", 1)[0]
        cat = "newer Learn pages 301 to canonical path" if path in redirected else _category(ln)
        cats.setdefault(cat, []).append(ln.split(" ", 1)[1])
    ev["vs_live"] = {
        "differences": len(live),
        "by_category": {k: len(v) for k, v in cats.items()},
        "unexpected": cats.get("unexpected", []),
    }
    # Against the earlier local middleware capture of the same release: no differences at all.
    code, local = _compare(EVIDENCE / "local-middleware-2026-10-29.json", out)
    ev["vs_local_2026_10_29"] = {"differences": len(local), "lines": local[:20]}
    st["baseline_out"] = str(out)
    bad = cats.get("unexpected", [])
    expect(not bad, f"{len(bad)} unexpected differences vs live: {bad[:5]}")
    expect(code == 0 and not local, f"{len(local)} differences vs the earlier local capture: {local[:5]}")
    return ev

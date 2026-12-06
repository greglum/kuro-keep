"""Checks a-b: operator sign-in, independent releases, and activation/rollback lifecycle."""

from __future__ import annotations

import io
import json
import os
import subprocess
import tarfile
from pathlib import Path
from typing import Any

from stack import (
    CONSOLE,
    DEMO_SITE,
    DOCKER,
    FIXTURE,
    MW,
    NODE,
    NPM,
    WORK,
    WORKBENCH,
    Resp,
    Session,
    State,
    compose,
    expect,
    request,
    sign_in,
)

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
DEMO_SITE_RELEASE = "1.0.0-test1"
OPS = [
    ("facts-sql", "sql.query"),
    ("docs-vector", "vector.search"),
    ("docs-vector", "search.query"),
    ("fixture-model", "model.generate"),
    ("fixture-model", "model.embed"),
]


def op(st: State) -> Session:
    return st["op"]


def operator_sign_in(st: State) -> dict[str, Any]:
    s = sign_in(CONSOLE, "operator-1")
    me = s.get("/me")
    expect(me.status == 200 and me.json.get("is_operator") is True, f"/me {me.status}, operator flag missing")
    st["op"] = s
    return {"me": me.status, "is_operator": True, "flow": "authorization code + PKCE via fixture issuer"}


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
    images = json.loads(compose("images", "--format", "json", "middleware"))
    expect(len(images) == 1 and images[0].get("ID"), "expected one running fixture server image")
    p = subprocess.run(  # noqa: S603 - fixed local tools and paths
        [
            DOCKER,
            "run",
            "--rm",
            "--user",
            f"{os.getuid()}:{os.getgid()}",
            "-v",
            f"{WORK}:/w",
            images[0]["ID"],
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
    expect(p.returncode == 0, f"kurokeep pack {app} {release}: {p.stderr.strip()[-300:]}")
    return out


def _build_console(release: str) -> Path:
    out = WORK / f"dist-workbench-{release}"
    expect(
        (MW / "console/node_modules/.bin/tsc").exists(),
        "console build: console/node_modules is missing; run `npm --prefix console ci --ignore-scripts --no-audit --no-fund` first",
    )
    env = {**os.environ, "CONSOLE_RELEASE_BASE": f"/_r/{release}/"}
    # Build with the same node that run.py resolved (scripts/e2e-local.sh pins it to console/.nvmrc).
    if Path(NODE).is_absolute():
        env["PATH"] = f"{Path(NODE).parent}{os.pathsep}{os.environ['PATH']}"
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


def _demo_site_dist(release: str) -> Path:
    d = WORK / f"dist-demo-site-{release}"
    d.mkdir(parents=True, exist_ok=True)
    (d / "robots.txt").write_text("User-agent: *\nAllow: /\n")
    (d / "site.css").write_text("body { font-family: system-ui, sans-serif; margin: 2rem; }\n")
    (d / "site.js").write_text(f'document.body.dataset.release = "{release}";\n')
    (d / "index.html").write_text(
        f'<!doctype html><html lang="en"><head><meta charset="utf-8"><title>Demo Site {release}</title>'
        f'<link rel="stylesheet" href="/_r/{release}/site.css">'
        f'<script src="/_r/{release}/site.js" defer></script></head>'
        f"<body><main><h1>Kurokeep Synthetic Demo Site</h1>"
        f"<p>Deterministic static release bundle generated for end-to-end verification of public app hosting, "
        f"immutable release-pinned assets, content security policy headers, and operator preview sandboxes across releases.</p>"
        f"</main></body></html>\n"
    )
    return d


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
        "app": "demo-site",
        "release": release,
        "base": f"/_r/{release}/",
        "entry": "index.html",
        "files": {"index.html": {"sha256": "0" * 64, "size": len(body)}},
        "routing": {},
        "stable_paths": [],
        "cache": [],
        "cross_origin_resource": [],
    }
    out = WORK / "demo-site-bad.tar.gz"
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


def release_lifecycle(st: State) -> dict[str, Any]:
    ev = st["_ev"]
    policy_file = WORK / "policy.json"
    archive_file = WORK / "demo-site.tar.gz"
    policy = (
        json.loads(policy_file.read_text())
        if policy_file.exists()
        else {"display_name": "Demo Site", "asset_visibility": "public", "header_policy": APP_HEADER_POLICY}
    )
    _create_app(st, {"id": "demo-site", **policy})
    for app_id, name in (("workbench", "Workbench"), ("fixture", "Fixture")):
        _create_app(st, {"id": app_id, "display_name": name, "asset_visibility": "protected", "header_policy": APP_HEADER_POLICY})
    opid = op(st).get("/me").json["principal"]["id"]
    st["op_id"] = opid
    for app in ("workbench", "fixture"):
        _grant(st, {"type": "user_app", "principal_id": opid, "app_id": app})

    if not archive_file.exists():
        archive_file = _pack(
            _demo_site_dist(DEMO_SITE_RELEASE),
            "demo-site",
            DEMO_SITE_RELEASE,
            {"entry": "index.html", "stable_paths": ["robots.txt"], "routing": {"spa_fallback": "index.html"}},
        )
    r = _upload(st, "demo-site", archive_file)
    expect(r.status == 201 and r.json.get("state") == "validated", f"demo-site upload {r.brief()}")
    ev["demo_site_upload"] = {k: r.json[k] for k in ("release", "state", "file_count", "unpacked_bytes")}
    r = _activate(st, "demo-site", DEMO_SITE_RELEASE, 0)
    expect(r.status == 200, f"activate demo-site {r.brief()}")
    home, tag = _release_of(f"{DEMO_SITE}/")
    expect(home.status == 200 and tag == f"demo-site@{DEMO_SITE_RELEASE}", f"demo-site / {home.status} {tag!r}")

    # Rejected staging preserves the live release.
    r = _upload(st, "demo-site", _bad_archive("bad-1"))
    expect(r.status >= 400, f"tampered archive was accepted: {r.brief()}")
    _, tag = _release_of(f"{DEMO_SITE}/")
    expect(tag == f"demo-site@{DEMO_SITE_RELEASE}", f"live release changed after a rejected upload: {tag}")
    ev["rejected_upload"] = {**r.brief(), "live_after": tag}

    # Workbench: the console built as a release-pinned app (two builds for rollback verification).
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
    _, dtag = _release_of(f"{DEMO_SITE}/")
    wtag = _release_of(f"{WORKBENCH}/", sign_in(WORKBENCH, "operator-1", app=True).cookies)[1]
    expect(dtag == f"demo-site@{DEMO_SITE_RELEASE}" and wtag == "workbench@wb-1", f"apps moved: {dtag} {wtag}")
    ev["independent"] = {"demo-site": dtag, "workbench": wtag, "fixture": tag}
    return ev

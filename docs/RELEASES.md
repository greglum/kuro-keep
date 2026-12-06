# Kurokeep releases

Part of [ARCHITECTURE.md](ARCHITECTURE.md).

Upload: `POST /api/v1/admin/apps/{app}/releases` on the management origin, body a `.tar` or
`.tar.gz` with `manifest.json` at the root. Limits come from config (defaults: 1 GiB compressed,
3 GiB unpacked, 25 000 files, path length 512). Rejected: absolute paths, `..`, symlinks/hard
links/devices, duplicate paths after normalization, case-only collisions, missing or extra files,
digest or size mismatch, a `release` id already used for the app. `manifest.json` may be at most 8 MiB (typical web apps are well under 100 KiB) and list no more files than the file limit; each list is
capped while it is parsed, so an oversized one is refused before it is built: `routing.redirects`,
`routing.rewrites` (also 2 000 together) and `stable_paths` at 2 000 entries, `cache` and
`cross_origin_resource` at 256. Stored rejection reasons are cut to 512 characters.

Disk and concurrency: a body is received without a lock once free disk covers
`min_free_disk_bytes` plus `upload_compressed_bytes` plus what other uploads in progress hold (a
body still arriving holds `upload_compressed_bytes`, an extraction `upload_unpacked_bytes`). At
most 4 bodies arrive at once and 2 per principal (else `503 overloaded`). A body must arrive within
`upload_compressed_bytes` / 1 MiB/s (about 17 minutes for 1 GiB, never under the request timeout),
and no read may stall past the request timeout. Extraction and placement run one at a time per
deployment under a lock on the staging directory, shared with `release-stage`, once free disk
covers `min_free_disk_bytes` plus `upload_unpacked_bytes` plus the other holds (else
`503 storage_pressure`); a second upload reaching that step gets `503 overloaded` (the CLI tries 5
times). The CLI cannot see the server's holds, so it needs `min_free_disk_bytes` plus both limits.
A write that fails while staging or extracting is `503 storage_pressure` on a full disk, else
`500`, with no rejected row; only a malformed archive is a `422` rejection. That step and its
cleanup finish even if the client disconnects. A restart loses an upload still arriving or
extracting (the client sees its connection close) and waits for the lock before clearing staging
and rejecting `staged` rows ("upload interrupted by a restart"); upload it again.

```json
{
  "schema": 1,
  "app": "demo-app",
  "release": "1.0.0-1a2b3c4",
  "base": "/_r/1.0.0-1a2b3c4/",
  "entry": "index.html",
  "files": { "index.html": { "sha256": "<hex>", "size": 2210 } },
  "routing": {
    "redirects": [{ "from": "/old-home", "to": "/home", "status": 301 }],
    "rewrites": [{ "from": "/home", "to": "pages/home.html" },
                 { "from": "/guides/<name>", "to": "pages/guides/<name>.html" }],
    "trailing_slash": "redirect_strip",
    "spa_fallback": "index.html"
  },
  "stable_paths": ["robots.txt", "images/", "media/"],
  "cache": [{ "prefix": "assets/", "cache_control": "public, max-age=31536000, immutable" }],
  "cross_origin_resource": ["artifact-preview.css"]
}
```

Upload states: `staged -> validated -> retired` or `staged -> rejected`. Live is not a state: the
active release is `apps.active_release`, and it stays `validated` (the release list marks it with
`active: true`). Only a validated, non-active release can be retired. Files are extracted
into a staging directory, verified, made read-only, then renamed into
`artifacts/<app>/<release>/`. A placement that fails before the rename marks the row `rejected`
("the release could not be stored"; `503 storage_pressure` on a full disk, else `500`). If the
`validated` write fails after the rename, the server reads the row again. Already `validated`
(the reply was lost after the commit): the upload succeeds. In every other case the upload
fails and the server leaves the placed files alone, because a newer upload could own that path.
Still `staged`: files and row both stay, and the row keeps the release id claimed, so a new
upload with that id answers `409 conflict` until the next server start removes the files and
rejects the row; after that start the id can be uploaded again. Unreadable: the row may be either
`staged` (handled as above at the next start) or already `validated` (the commit landed, so the
release stays with its files and the id stays taken). Already `rejected`: a server start already
removed the files and freed the id. Activation is `UPDATE apps SET active_release = $new, release_version = release_version + 1
WHERE id = $app AND release_version = $expected`; a stale `expected` returns `409 conflict`.
The same transaction stamps the release: `activated_at` keeps its first activation (what lets
`/_r/<release>/` serve), and `last_activated_at` moves on every activation, rollbacks included.
The release list reports the latter as `active_since` on the active release.
The operator CLI (`release-stage`, `release-activate`; see Operations) calls the same staging and
activation functions as these routes, so its archives meet the same limits and checks.

Serving on an app origin, in order:
1. `/_mw/*` platform routes; `/_r/<release>/<path>` serves that release's file if the release
   is `validated` (not staged, rejected or retired) and was activated at least once (`404`
   otherwise, never another release's bytes). A release never activated is reachable only through preview.
2. Manifest redirects, then trailing-slash rule.
3. Manifest rewrites and `/` to the entry.
4. `stable_paths`: exact files or prefixes resolved against the active release.
5. A path with a dot that matched nothing is `404`; an extensionless path gets `spa_fallback`.

Management-origin responses (console files, `/api/v1`, `/auth`) carry a fixed policy set by the server: CSP `default-src 'self'` with `connect-src 'self'`, `frame-src` limited to the configured preview subdomains and `frame-ancestors 'none'`, `X-Frame-Options: DENY`, `nosniff`, `Referrer-Policy: no-referrer`, `Cross-Origin-Opener-Policy: same-origin`, a restrictive `Permissions-Policy`, and HSTS when cookies are `Secure`. Documents carry `x-mw-release: <app>@<release>` and `x-mw-request-id`. Release-scoped files are
immutable and cacheable; documents are `no-cache`. Security headers (CSP, frame policy, HSTS, etc.)
are app configuration set by the operator, not manifest content. Every app-origin response,
`/_mw/*` and refusals included, gets a baseline where the operator's policy sets none:
`X-Content-Type-Options: nosniff`, `Referrer-Policy: strict-origin-when-cross-origin`, and CSP
`frame-ancestors 'none'` (left out when the operator sets a CSP or `X-Frame-Options`). Nothing
frames an app origin; the console frames only the configured preview subdomains. Apps with `asset_visibility =
"protected"` require an app session with user-app access for every file, including `/_r/`; their
`Cache-Control` is always `private` (a manifest `public` is replaced; `max-age` and `immutable`
stay), so no shared cache keeps them. Their files also refuse (`403`) any request whose browser
marks it `Sec-Fetch-Site: same-site` or `cross-site` and that is not a navigation: the app cookie
is `SameSite=Lax`, so without this a sibling app on the same site could load a protected app's
scripts with the viewer's session. Links from other sites still open the app; a protected app's
`cross_origin_resource` files therefore load only from its own origin. Because a browser keys its
cache by site, a sibling app could still get a cached copy without any request reaching that check,
so every other protected file is also sent with `Cross-Origin-Resource-Policy: same-origin`, which
browsers enforce on cached copies too. It replaces any `cross-origin-resource-policy` in the app's
`header_policy` for those files. See the [preview HTTP routes](HTTP-ROUTES-APP.md) for
the preview policy.

Public egress guard: every static byte served for a public app, signed in or not, and every
cookieless release-pinned preview file of a public app, is counted per app per UTC calendar month
and persisted; past `public_egress_budget_bytes` that app answers `503 egress_budget_exhausted`,
so a flood cannot exceed the transfer budget. The budget applies to each app separately, so size
it against the host quota divided by the number of public apps.
A cookieless preview asset is served only when exactly one public app has an active
preview for that release ID on the minted host. A valid matching preview cookie selects
its own app.

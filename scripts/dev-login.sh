#!/usr/bin/env bash
# Sign in to a local middleware origin through the fixture OIDC issuer and save the session
# cookie jar. Development only: the fixture approves the subject named by login_hint.
#   scripts/dev-login.sh <origin-url> <subject> <cookie-jar> [login-path]
# Prints the CSRF token for management origins (from /api/v1/me) or app origins (/_mw/api/v1/app).
set -euo pipefail
origin=${1:?origin url, e.g. http://console.localhost:8080}
subject=${2:?subject, e.g. operator-1}
jar=${3:?cookie jar path}
login_path=${4:-/auth/login}
rm -f "$jar"

# 1. The middleware starts the flow and redirects to the issuer.
authorize=$(curl -sS -o /dev/null -c "$jar" -b "$jar" -w '%{redirect_url}' "$origin$login_path?return_to=/")
[[ $authorize == http* ]] || { echo "login did not redirect to the issuer" >&2; exit 1; }
# 2. The fixture issuer approves the hinted subject and redirects back with a code.
callback=$(curl -sS -o /dev/null -w '%{redirect_url}' "$authorize&login_hint=$subject")
[[ $callback == "$origin"* ]] || { echo "issuer did not redirect to the callback" >&2; exit 1; }
# 3. The callback validates the ID token and sets the session cookie.
status=$(curl -sS -o /dev/null -c "$jar" -b "$jar" -w '%{http_code}' "$callback")
[[ $status == 30[23] ]] || { echo "callback failed with HTTP $status" >&2; exit 1; }

if [[ $login_path == /auth/login ]]; then
  curl -sS -b "$jar" "$origin/api/v1/me" | sed -n 's/.*"csrf_token":"\([^"]*\)".*/\1/p'
else
  curl -sS -b "$jar" "$origin/_mw/api/v1/app" | sed -n 's/.*"csrf_token":"\([^"]*\)".*/\1/p'
fi

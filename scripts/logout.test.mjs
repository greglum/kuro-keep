import assert from "node:assert/strict";
import test from "node:test";
import { configure, setCsrfToken, signOut } from "../console/src/lib/api.ts";

const csrfFailure = () =>
  Response.json({ error: { code: "csrf_failed" } }, { status: 403 });
const LOGOUT_URL =
  "https://auth.example.test/logout?client_id=c&logout_uri=https%3A%2F%2Fconsole.example.test%2F";
const signedOut = () => Response.json({ redirect: LOGOUT_URL });
const cases = [
  {
    name: "stale token recovers",
    first: csrfFailure,
    refresh: () => Response.json({ csrf_token: "fresh" }),
    retry: signedOut,
    calls: 3,
    assigned: LOGOUT_URL,
  },
  {
    name: "second CSRF refusal stops",
    first: csrfFailure,
    refresh: () => Response.json({ csrf_token: "fresh" }),
    retry: csrfFailure,
    calls: 3,
  },
  {
    name: "failed refresh stops",
    first: csrfFailure,
    refresh: () => new Response(null, { status: 401 }),
    calls: 2,
  },
  {
    name: "missing refreshed token stops",
    first: csrfFailure,
    refresh: () => Response.json({}),
    calls: 2,
  },
  {
    name: "refresh network failure stops",
    first: csrfFailure,
    refresh: () => {
      throw new TypeError("network");
    },
    calls: 2,
  },
  {
    name: "success navigates the browser to the issuer logout",
    first: signedOut,
    calls: 1,
    assigned: LOGOUT_URL,
  },
  {
    name: "success without an issuer logout goes home",
    first: () => Response.json({ redirect: "/" }),
    calls: 1,
    assigned: "/",
  },
  {
    name: "unsafe redirect value only reloads",
    first: () => Response.json({ redirect: "javascript:alert(1)" }),
    calls: 1,
  },
  {
    name: "other refusal needs no refresh",
    first: () =>
      Response.json({ error: { code: "forbidden" } }, { status: 403 }),
    calls: 1,
  },
  {
    name: "ambiguous failure needs no refresh",
    first: () => new Response(null, { status: 502 }),
    calls: 1,
  },
  {
    name: "network failure is never retried",
    first: () => {
      throw new TypeError("network failure after revocation");
    },
    calls: 1,
    rejects: true,
  },
  {
    name: "network failure on the retry is never retried",
    first: csrfFailure,
    refresh: () => Response.json({ csrf_token: "fresh" }),
    retry: () => {
      throw new TypeError("network failure after revocation");
    },
    calls: 3,
    rejects: true,
  },
];

// These fixtures import the real client. No request leaves this process.
for (const mode of ["management", "app"]) {
  for (const scenario of cases) {
    test(`${mode}: ${scenario.name}`, async (t) => {
      const apiBase = mode === "app" ? "/_mw/api/v1" : "/api/v1";
      const logout = mode === "app" ? "/_mw/auth/logout" : "/auth/logout";
      const session = `${apiBase}${mode === "app" ? "/app" : "/me"}`;
      const calls = [];
      let reloads = 0;
      const assigned = [];
      let cleared = 0;
      t.mock.method(globalThis, "fetch", async (url, options = {}) => {
        calls.push({ url, options });
        assert.equal(options.credentials, "same-origin");
        if (url === session) {
          assert.equal(options.method ?? "GET", "GET");
          return scenario.refresh();
        }
        assert.equal(url, logout);
        assert.equal(options.method, "POST");
        assert.equal(
          new Headers(options.headers).get("x-csrf-token"),
          calls.length === 1 ? "stale" : "fresh",
        );
        return calls.length === 1 ? scenario.first() : scenario.retry();
      });
      const oldLocation = Object.getOwnPropertyDescriptor(
        globalThis,
        "location",
      );
      const oldStorage = Object.getOwnPropertyDescriptor(
        globalThis,
        "localStorage",
      );
      Object.defineProperty(globalThis, "location", {
        configurable: true,
        value: {
          reload() {
            reloads++;
          },
          assign(url) {
            assigned.push(url);
          },
        },
      });
      Object.defineProperty(globalThis, "localStorage", {
        configurable: true,
        value: {
          removeItem(key) {
            assert.equal(key, "mw-had-session");
            cleared++;
          },
        },
      });
      t.after(() => {
        if (oldLocation)
          Object.defineProperty(globalThis, "location", oldLocation);
        else delete globalThis.location;
        if (oldStorage)
          Object.defineProperty(globalThis, "localStorage", oldStorage);
        else delete globalThis.localStorage;
      });
      configure({
        mode,
        apiBase,
        basePath: "/",
        managementOrigin: "",
        managementBasePath: "/",
        workbench: null,
      });
      setCsrfToken("stale");
      if (scenario.rejects) await assert.rejects(signOut(), TypeError);
      else await signOut();
      // Exactly one navigation: to the logout URL on success, a reload otherwise.
      assert.deepEqual(assigned, scenario.assigned ? [scenario.assigned] : []);
      assert.equal(reloads, scenario.assigned ? 0 : 1);
      assert.equal(cleared, 1);
      assert.equal(calls.length, scenario.calls);
      if (scenario.calls > 1) assert.equal(calls[1].url, session);
    });
  }
}

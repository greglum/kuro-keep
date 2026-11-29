#!/usr/bin/env node
// Browser checks for scripts/e2e-local.sh, driven by checks_ui.py. Reads one JSON task on stdin and
// prints one JSON result. Uses chrome-headless-shell ($CHROME_PATH) through playwright-core
// ($PLAYWRIGHT_CORE), never an installed Google Chrome, and axe-core ($AXE_CORE).
// Tasks: preview (AC14), a11y (AC12), subpath (AC15), forms (forms_journey.mjs). Preview tokens
// never reach the output.

import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";
import { formsJourney } from "./forms_journey.mjs";

const require = createRequire(import.meta.url);
const { chromium } = require(process.env.PLAYWRIGHT_CORE);
const axeSource = fs.readFileSync(
  path.join(process.env.AXE_CORE, "axe.min.js"),
  "utf8",
);
const task = JSON.parse(fs.readFileSync(0, "utf8"));
const shots = process.env.E2E_SHOTS;
const redact = (u) =>
  u.replace(/\/_preview\/[0-9a-f]{64}/, "/_preview/<token>");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const browser = await chromium.launch({
  executablePath: process.env.CHROME_PATH,
  headless: true,
});
try {
  const handlers = {
    preview,
    a11y,
    subpath,
    forms: (t) => formsJourney(browser, t, shots),
  };
  const result = await handlers[task.task](task);
  process.stdout.write(`${JSON.stringify(result)}\n`);
} finally {
  await browser.close();
}

/** Every request, response, failure and console message on a page, across frames. */
async function record(page, context, blockedHosts) {
  const log = { requests: [], failed: [], console: [], reachedNetwork: [] };
  page.on("request", (r) =>
    log.requests.push({
      url: redact(r.url()),
      type: r.resourceType(),
      method: r.method(),
      frame: redact(r.frame().url()),
    }),
  );
  page.on("response", (r) => {
    const hit = log.requests.find(
      (x) => x.url === redact(r.url()) && x.status === undefined,
    );
    if (hit) hit.status = r.status();
  });
  page.on("requestfailed", (r) =>
    log.failed.push({ url: redact(r.url()), error: r.failure()?.errorText }),
  );
  page.on("console", (m) =>
    log.console.push({ type: m.type(), text: redact(m.text()).slice(0, 300) }),
  );
  // Anything that reaches the network layer for these hosts was NOT stopped by CSP: abort it here
  // so nothing ever reaches a production API, and record it as a failure of the boundary.
  for (const host of blockedHosts) {
    await context.route(`${host}/**`, (route) => {
      log.reachedNetwork.push(route.request().url());
      return route.abort();
    });
  }
  await context.route("**/_mw/api/**", (route) => {
    log.reachedNetwork.push(redact(route.request().url()));
    return route.continue();
  });
  return log;
}

/** Probes run inside the preview document. Returns what the browser allowed. */
async function probe(frame, apiOrigins) {
  return frame.evaluate(async (origins) => {
    const violations = [];
    document.addEventListener("securitypolicyviolation", (e) =>
      violations.push({
        directive: e.effectiveDirective,
        blocked: e.blockedURI.replace(/^(https?:\/\/[^/]+).*$/, "$1"),
      }),
    );
    const tryFetch = async (url, init) => {
      try {
        const r = await fetch(url, init);
        return `allowed:${r.status}`;
      } catch (err) {
        return `blocked:${err.name}`;
      }
    };
    const fetches = {};
    for (const o of origins)
      fetches[o] = await tryFetch(`${o}/e2e-csp-probe`, {
        method: "POST",
        body: "{}",
      });
    fetches["/_mw/api/v1/app"] = await tryFetch("/_mw/api/v1/app");
    fetches["/api/v1/me"] = await tryFetch("/api/v1/me");
    const before = location.href;
    const form = document.createElement("form");
    form.method = "post";
    form.action = "/_mw/api/v1/app";
    document.body.append(form);
    let formResult = "submitted";
    try {
      form.submit();
    } catch (err) {
      formResult = `threw:${err.name}`;
    }
    let top = "navigated";
    try {
      if (window.top !== window)
        window.top.location.href = "about:blank#top-navigation-probe";
      else top = "not framed";
    } catch (err) {
      top = `blocked:${err.name}`;
    }
    let popup = "opened";
    try {
      popup = window.open("about:blank") ? "opened" : "blocked";
    } catch (err) {
      popup = `blocked:${err.name}`;
    }
    let cookie;
    try {
      cookie = `readable:${document.cookie.length}`;
    } catch (err) {
      cookie = `blocked:${err.name}`;
    }
    await new Promise((r) => setTimeout(r, 1500));
    return {
      origin: self.origin,
      fetches,
      form: formResult,
      stayedOnPage: location.href === before,
      topNavigation: top,
      popup,
      documentCookie: cookie,
      violations,
    };
  }, apiOrigins);
}

async function describeDocument(frame) {
  return frame.evaluate(() => {
    const imgs = [...document.images];
    return {
      title: document.title,
      textChars: document.body?.innerText.length ?? 0,
      headings: [...document.querySelectorAll("h1,h2")]
        .slice(0, 4)
        .map((h) => h.textContent.trim().slice(0, 60)),
      images: imgs.length,
      imagesLoaded: imgs.filter((i) => i.complete && i.naturalWidth > 0).length,
      stylesheets: document.styleSheets.length,
      scripts: document.scripts.length,
    };
  });
}

function isPreviewOrigin(urlStr, basePreview) {
  try {
    const u = new URL(urlStr);
    const b = new URL(basePreview);
    if (u.protocol !== b.protocol || u.port !== b.port) return false;
    if (u.hostname === b.hostname) return true;
    const suffix = `.${b.hostname}`;
    return u.hostname.endsWith(suffix)
      && /^pv-[0-9a-f]{32}$/.test(u.hostname.slice(0, -suffix.length));
  } catch {
    return false;
  }
}

function summarize(log, frameHost) {
  const own = log.requests.filter((r) => isPreviewOrigin(r.url, frameHost));
  const byStatus = {};
  for (const r of own) {
    const kind = new URL(r.url).pathname.startsWith("/_r/")
      ? "pinned /_r/"
      : r.type === "document"
        ? "document"
        : "stable path";
    const k = `${kind} ${r.status ?? "no response"}`;
    byStatus[k] = (byStatus[k] ?? 0) + 1;
  }
  return {
    previewRequests: own.length,
    byStatus,
    failed: log.failed.filter((f) => isPreviewOrigin(f.url, frameHost)).slice(0, 15),
    examplesNot200: own
      .filter((r) => r.status !== 200 && r.status !== 302)
      .slice(0, 10)
      .map((r) => `${r.status ?? "-"} ${r.type} ${new URL(r.url).pathname}`),
    consoleErrors: log.console.filter((m) => m.type === "error").slice(0, 20),
    reachedNetwork: log.reachedNetwork,
  };
}

async function preview(t) {
  const out = {};
  // 1. The console's sandboxed iframe, as the operator uses it.
  {
    const context = await browser.newContext({
      viewport: { width: 1280, height: 900 },
    });
    await context.addCookies(t.cookies);
    const page = await context.newPage();
    const log = await record(page, context, t.apiOrigins);
    await page.goto(`${t.console}/#/apps/${t.app}`);
    // The release row's Preview button embeds that release.
    await page.getByRole("button", { name: `Preview ${t.release}`, exact: true }).click();
    const iframe = page.locator("iframe[sandbox]");
    await iframe.waitFor({ timeout: 15000 });
    out.iframeSandbox = await iframe.getAttribute("sandbox");
    let frame;
    for (let i = 0; i < 50 && !frame; i++) {
      frame = page
        .frames()
        .find(
          (f) =>
            isPreviewOrigin(f.url(), t.preview) && !f.url().includes("/_preview/"),
        );
      if (!frame) await sleep(200);
    }
    await sleep(4000);
    out.iframe = { finalPath: frame ? new URL(frame.url()).pathname : null };
    if (frame) {
      out.iframe.document = await describeDocument(frame);
      out.iframe.probes = await probe(frame, t.apiOrigins);
    }
    out.iframe.consoleStillAt = redact(page.url());
    out.iframe.network = summarize(log, t.preview);
    await page.screenshot({
      path: path.join(shots, "ac14-console-iframe.png"),
      fullPage: false,
    });
    await context.close();
  }
  // 2. A direct top-level visit of a fresh one-time URL (no console cookie).
  {
    const context = await browser.newContext({
      viewport: { width: 1280, height: 900 },
    });
    const page = await context.newPage();
    const log = await record(page, context, t.apiOrigins);
    const resp = await page.goto(t.directUrl);
    await sleep(4000);
    out.direct = {
      status: resp?.status() ?? null,
      finalPath: new URL(page.url()).pathname,
    };
    out.direct.document = await describeDocument(page.mainFrame());
    out.direct.probes = await probe(page.mainFrame(), t.apiOrigins);
    out.direct.network = summarize(log, t.preview);
    await page.screenshot({ path: path.join(shots, "ac14-direct.png") });
    await context.close();
  }
  return out;
}

async function axeRun(page) {
  await page.evaluate(axeSource);
  return page.evaluate(async () => {
    const r = await window.axe.run(document, {
      runOnly: {
        type: "tag",
        values: [
          "wcag2a",
          "wcag2aa",
          "wcag21a",
          "wcag21aa",
          "wcag22aa",
          "best-practice",
        ],
      },
    });
    return r.violations.map((v) => ({
      id: v.id,
      impact: v.impact,
      nodes: v.nodes.length,
      sample: v.nodes[0]?.target.join(" "),
    }));
  });
}

async function runSteps(page, steps = []) {
  for (const s of steps) {
    if (s.clickRole)
      await page
        .getByRole(s.clickRole.role, { name: s.clickRole.name, exact: true })
        .click();
    if (s.fill) await page.locator(s.fill.selector).fill(s.fill.value);
    if (s.submit) await page.locator(s.submit).click();
    if (s.wait) await sleep(s.wait);
  }
}

async function keyboard(page, presses) {
  const seq = [];
  await page.evaluate(() => document.activeElement?.blur());
  for (let i = 0; i < presses; i++) {
    await page.keyboard.press("Tab");
    seq.push(
      await page.evaluate(() => {
        const el = document.activeElement;
        if (!el || el === document.body) return null;
        const cs = getComputedStyle(el);
        const visible =
          (cs.outlineStyle !== "none" && parseFloat(cs.outlineWidth) > 0) ||
          cs.boxShadow !== "none";
        const name = (
          el.getAttribute("aria-label") ||
          el.textContent ||
          el.getAttribute("name") ||
          ""
        )
          .trim()
          .slice(0, 40);
        return {
          tag: el.tagName.toLowerCase(),
          role: el.getAttribute("role"),
          name,
          focusVisible: visible,
        };
      }),
    );
  }
  return seq.filter(Boolean);
}

async function a11y(t) {
  const results = [];
  for (const target of t.targets) {
    for (const width of t.widths) {
      for (const scheme of t.schemes) {
        const context = await browser.newContext({
          viewport: { width, height: 900 },
          colorScheme: scheme,
        });
        if (target.cookies?.length) await context.addCookies(target.cookies);
        const page = await context.newPage();
        const errors = [];
        page.on("pageerror", (e) =>
          errors.push(String(e.message).slice(0, 200)),
        );
        // A CSP block of the page's own resources counts as an error too.
        page.on("console", (m) => {
          if (m.type() === "error" && /Content Security Policy/.test(m.text()))
            errors.push(`CSP: ${m.text().slice(0, 200)}`);
        });
        const r = { target: target.name, width, scheme };
        try {
          await page.goto(target.url, { waitUntil: "load" });
          await page
            .waitForSelector("main:not(.solo) h1, main.solo h1", {
              timeout: 10000,
            })
            .catch(() => {});
          await sleep(800);
          await runSteps(page, target.steps);
          await sleep(400);
          r.state = await page.evaluate(() => {
            const main = document.querySelector("main");
            return {
              h1: document.querySelector("h1")?.textContent.trim() ?? null,
              notice:
                document
                  .querySelector(".notice, [role=alert], [role=status]")
                  ?.textContent.trim()
                  .slice(0, 160) ?? null,
              mainText: main?.innerText.trim().slice(0, 120) ?? null,
              // Symptoms of server/console contract gaps, named so the ledger shows them.
              flags: [
                ["csrf_failed", /csrf_failed/],
                ["no corpus offered", /No corpus is granted/],
                ["no SQL operation offered", /No SQL operations are granted/],
              ]
                .filter(([, re]) => re.test(document.body.innerText))
                .map(([n]) => n),
            };
          });
          r.overflowPx = await page.evaluate(
            () =>
              document.documentElement.scrollWidth -
              document.documentElement.clientWidth,
          );
          r.violations = await axeRun(page);
          if (
            target.keyboard &&
            width === t.widths.at(-1) &&
            scheme === "light"
          )
            r.keyboard = await keyboard(page, target.keyboard);
          await page.screenshot({
            path: path.join(
              shots,
              `ac12-${target.name}-${width}-${scheme}.png`,
            ),
            fullPage: true,
          });
        } catch (err) {
          r.error = String(err.message).split("\n")[0].slice(0, 200);
        }
        r.pageErrors = errors;
        results.push(r);
        await context.close();
      }
    }
  }
  return results;
}

async function subpath(t) {
  const context = await browser.newContext({
    viewport: { width: 1280, height: 900 },
  });
  const page = await context.newPage();
  const api = [];
  page.on("response", (r) => {
    const u = new URL(r.url());
    if (
      u.pathname.startsWith("/api/") ||
      u.pathname.includes("/assets/") ||
      u.pathname.startsWith("/auth/")
    )
      api.push(`${r.status()} ${u.host} ${u.pathname}`);
  });
  const deep = `${t.console}/platform/#/operations/audit`;
  await page.goto(deep, { waitUntil: "networkidle" });
  const signedOut = (await page.locator("main").innerText()).slice(0, 120);
  await page.getByRole("link", { name: "Sign in" }).click();
  // The fixture issuer shows a subject chooser when no login_hint is given.
  await page.getByRole("button", { name: t.subject, exact: true }).click();
  await page.waitForURL(
    (u) =>
      u.host === new URL(t.console).host && u.pathname.startsWith("/platform/"),
    { timeout: 15000 },
  );
  await page.waitForLoadState("networkidle");
  await sleep(500);
  const landed = new URL(page.url());
  const heading = await page.locator("h1, h2").allInnerTexts();
  const auditRows = await page.locator("table tbody tr").count();
  await page.screenshot({ path: path.join(shots, "ac15-platform-audit.png") });
  await context.close();
  return {
    deepLink: "/platform/#/operations/audit",
    signedOutView: signedOut,
    landedPath: landed.pathname,
    landedHash: landed.hash,
    headings: heading.slice(0, 5),
    auditRows,
    responses: api.slice(0, 30),
  };
}

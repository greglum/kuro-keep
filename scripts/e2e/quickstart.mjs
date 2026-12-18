// Use a fresh browser context so the fixture chooser and callback must run.
import fs from "node:fs";
import { createRequire } from "node:module";

const task = JSON.parse(fs.readFileSync(0, "utf8"));
const fail = (reason) => { throw new Error(reason); };
let step = "launch Chromium";
let pageErrors = 0;
let consoleErrors = 0;
let failedScripts = 0;
let scripts = 0;
let browser;
let passed = false;

try {
  const require = createRequire(import.meta.url);
  const { chromium } = require(process.env.PLAYWRIGHT_CORE);
  browser = await chromium.launch({ executablePath: process.env.CHROME_PATH, headless: true });
  const page = await browser.newPage();
  page.setDefaultTimeout(15000);
  page.on("pageerror", () => { pageErrors++; });
  page.on("console", (msg) => { if (msg.type() === "error") consoleErrors++; });
  page.on("requestfailed", (req) => { if (req.resourceType() === "script") failedScripts++; });
  page.on("response", (resp) => {
    if (resp.request().resourceType() !== "script") return;
    if (resp.ok() && new URL(resp.url()).origin === task.workbench) scripts++;
    else failedScripts++;
  });

  step = "reach the fixture issuer from Workbench";
  await page.goto(task.workbench);
  const issuer = new URL(page.url());
  if (issuer.origin + issuer.pathname !== task.issuer + "/authorize") {
    fail(step);
  }
  step = "sign in as operator-1 and verify the Workbench principal";
  const [appResponse] = await Promise.all([
    page.waitForResponse(task.workbench + "/_mw/api/v1/app"),
    page.getByRole("button", { name: "operator-1", exact: true }).click(),
  ]);
  if (!appResponse.ok()) fail(step);
  const info = await appResponse.json();
  if (info.app?.id !== "workbench" || info.principal?.id !== task.operatorId) fail(step);

  step = "submit the question through Answer with sources";
  const panel = page.locator("#panel-answer");
  await page.getByRole("tab", { name: "Answer with sources", exact: true }).click();
  await panel.locator('textarea[name="question"]').fill(`What does the handbook say about visitor hours? ${task.nonce}`);
  await panel.getByRole("checkbox", { name: "Include the result of a SQL operation" }).uncheck();
  await panel.locator('input[name="k"]').fill("1");
  // The label wraps its select, so its text also holds the option names.
  await panel.locator("label", { has: page.locator('span:text-is("Model")') }).locator("select").selectOption("fixture-model");
  await panel.getByRole("button", { name: "Answer", exact: true }).click();

  step = "render the nonce in a completed answer";
  await panel.locator(".stream-status.is-done").waitFor();
  await panel.getByRole("region", { name: "Answer", exact: true }).filter({ hasText: task.nonce }).waitFor();
  step = "check browser errors and script loads";
  if (pageErrors || consoleErrors || failedScripts || !scripts) fail(step);
  passed = true;
} catch {
  // URLs and browser exception text can hold OIDC codes or other credentials.
} finally {
  if (browser) await browser.close();
}

process.stdout.write(JSON.stringify({ passed, step, pageErrors, consoleErrors, failedScripts, scripts }));
process.exitCode = passed ? 0 : 1;

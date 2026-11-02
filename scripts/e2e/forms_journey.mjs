// The forms journey for browser.mjs (task "forms"): in the running console, add a connection,
// submit the same ID again and read the inline field error, add a language model on that
// connection, grant it to an app, then remove the grant. checks_ui.forms passes fresh IDs each run
// and disables the connection and resource over HTTP afterwards, so reruns never collide.

import path from "node:path";

const TIMEOUT = 15000;

/** The "Add a ..." disclosure on a list page, opened, and the form inside it. */
async function openAddForm(page, summary) {
  const details = page.locator("details.disclosure", {
    has: page.locator("summary", { hasText: summary }),
  });
  await details.locator("summary").click();
  return details.locator("form");
}

async function fillConnection(form, t) {
  await form.locator("select[name=preset]").selectOption("generic");
  await form.locator("input[name=id]").fill(t.connection);
  await form.locator("input[name=display_name]").fill(`Journey ${t.connection}`);
  await form.locator("input[name=base_url]").fill(t.baseUrl);
  await form.locator("input[name=allow_private_network]").check();
  await form.getByRole("button", { name: "Add connection", exact: true }).click();
}

export async function formsJourney(browser, t, shots) {
  const out = { steps: [] };
  const context = await browser.newContext({ viewport: { width: 1280, height: 900 } });
  await context.addCookies(t.cookies);
  const page = await context.newPage();
  const pageErrors = [];
  page.on("pageerror", (e) => pageErrors.push(String(e.message).slice(0, 200)));
  const step = (name) => out.steps.push(name);
  try {
    // 1. A new connection: the form navigates to its page.
    await page.goto(`${t.console}/#/resources/connections`);
    await fillConnection(await openAddForm(page, "Add a connection"), t);
    await page.waitForURL((u) => u.hash === `#/resources/connections/${t.connection}`, { timeout: TIMEOUT });
    step("connection created");

    // 2. The same ID again: the server's 409 shows at the ID field, which takes focus.
    await page.goto(`${t.console}/#/resources/connections`);
    const again = await openAddForm(page, "Add a connection");
    await fillConnection(again, t);
    const idInput = again.locator("input[name=id]");
    await again.locator("input[name=id][aria-invalid=true]").waitFor({ timeout: TIMEOUT });
    // FieldError moves focus in an effect after it renders.
    await page
      .waitForFunction(() => document.activeElement?.getAttribute("name") === "id", null, { timeout: TIMEOUT })
      .catch(() => {});
    out.duplicate = await idInput.evaluate((el) => {
      const ids = (el.getAttribute("aria-describedby") ?? "").split(/\s+/).filter(Boolean);
      const error = ids.map((id) => document.getElementById(id)).find((n) => n?.classList.contains("field-error"));
      return {
        ariaInvalid: el.getAttribute("aria-invalid"),
        describedBy: ids,
        errorText: error?.textContent.trim().slice(0, 160) ?? null,
        errorColor: error ? getComputedStyle(error).color : null,
        borderColor: getComputedStyle(el).borderTopColor,
        focused: document.activeElement === el,
      };
    });
    await page.screenshot({ path: path.join(shots, "forms-duplicate-id.png") });
    step("duplicate refused inline");

    // 3. A language model on the connection. A keyless loopback connection needs no pricing.
    await page.goto(`${t.console}/#/resources/language`);
    const model = await openAddForm(page, "Add a language model");
    await model.locator("input[name=id]").fill(t.resource);
    await model.locator("input[name=display_name]").fill(t.resourceName);
    await model.locator("select[name=connection]").selectOption(t.connection);
    await model.locator("input[name=generate_model]").fill("journey-model");
    await model.getByRole("button", { name: "Add model", exact: true }).click();
    await page.locator("ul.cards li", { hasText: t.resource }).first().waitFor({ timeout: TIMEOUT });
    step("resource added");

    // 4. Grant it to the app, then find the grant's row.
    await page.goto(`${t.console}/#/access`);
    const grant = page.locator("form.grant-form");
    await grant.locator("input[name=goal][value=app_resource]").check();
    await grant.locator("select[name=app]").selectOption(t.app);
    await grant.locator("select[name=resource]").selectOption(t.resource);
    await grant.getByRole("button", { name: "Grant", exact: true }).click();
    await grant.getByText("Granted.", { exact: false }).waitFor({ timeout: TIMEOUT });
    const remove = page.getByRole("button", { name: new RegExp(`^Remove grant: .* can call model\\.generate on ${t.resourceName}$`) });
    await remove.waitFor({ timeout: TIMEOUT });
    step("granted");

    // The 200-character resource name must wrap inside the Grants table at this width.
    out.grantsTable = await page.evaluate(() => {
      const region = document.querySelector("[aria-label='Grants table']");
      const table = region?.querySelector("table");
      const box = region?.getBoundingClientRect();
      const buttons = [...(region?.querySelectorAll(".cell-actions button") ?? [])];
      return {
        regionWidth: box ? Math.round(box.width) : null,
        tableWidth: table ? Math.round(table.getBoundingClientRect().width) : null,
        overflowPx: region ? region.scrollWidth - region.clientWidth : null,
        removeOutside: box ? buttons.filter((b) => b.getBoundingClientRect().right > box.right + 1).length : null,
        whoWidth: Math.round(region?.querySelector("tbody th")?.getBoundingClientRect().width ?? 0),
      };
    });
    await page.screenshot({ path: path.join(shots, "forms-grant.png"), fullPage: true });

    // 5. Remove the grant through its dialog.
    await remove.click();
    const dialog = page.getByRole("dialog", { name: "Remove grant" });
    await dialog.getByRole("button", { name: "Remove grant", exact: true }).click();
    await page.getByText("Removed. The next request that needs it is refused.").waitFor({ timeout: TIMEOUT });
    // The dialog closes on success, then the list reloads without the row.
    await remove.waitFor({ state: "detached", timeout: TIMEOUT });
    out.removeGone = true;
    step("grant removed");
  } finally {
    out.pageErrors = pageErrors;
    await context.close();
  }
  return out;
}

// Opens the dashboard in a browser and reads, for an app on several
// servers, what the Domains tab says of them. Run by
// scripts/system-test.sh while such an app exists.
//
//   DASHBOARD_URL  the address `merkeb dashboard --no-open` printed
//   APP            the app
//   SERVERS        the names of its servers, the first one first
import assert from "node:assert/strict";
import { chromium } from "playwright";

const url = process.env.DASHBOARD_URL;
const app = process.env.APP;
const servers = (process.env.SERVERS || "").split(" ").filter(Boolean);
assert.ok(url && url.includes("#key="), "DASHBOARD_URL is not the address with the key");
assert.ok(app && servers.length > 1, "APP and SERVERS are not set");

const browser = await chromium.launch();
const page = await browser.newPage();
page.setDefaultTimeout(30_000);
const wrong = [];
page.on("pageerror", (error) => wrong.push(`error in the page: ${error}`));
try {
  await page.goto(url);
  await page.locator(`tr[data-app="${app}"] td:first-child a`).click();
  await page.locator('[data-test="app-title"]', { hasText: app }).waitFor();
  await page.locator('[data-tab="domains"]').click();
  await page.locator('[data-tab="domains"].here').waitFor();
  const note = page.locator('[data-test="domain-note"]', { hasText: "servers" });
  await note.waitFor();
  const text = await note.innerText();
  assert.ok(
    text.includes(`This app runs on ${servers.length} servers, and each of them answers for its domains.`),
    `the page says: ${text}`,
  );
  // Each server by its name, in their order, with an address or the
  // word that there is none.
  let from = 0;
  for (const server of servers) {
    const at = text.indexOf(`${server}: `, from);
    assert.ok(at >= 0, `${server} is not named in its place: ${text}`);
    from = at + server.length;
  }
  assert.ok(text.includes("it goes on working while any of them is up"), `the page says: ${text}`);
  assert.deepEqual(wrong, []);
  process.stdout.write(`  the Domains tab names ${servers.join(" and ")}\n`);
} catch (error) {
  await page.screenshot({ path: "dashboard-test-failure.png", fullPage: true }).catch(() => {});
  console.error(`\nFAILED: the servers of an app in the dashboard\n${error.stack || error}`);
  await browser.close();
  process.exit(1);
}
await browser.close();

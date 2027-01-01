// Uses the dashboard the way a person does, in a real browser: opens it,
// reads an app's output, sets a secret, adds a domain, goes back a release,
// stops and starts the app, backs a database up and restores it, and
// deletes both. Run by scripts/system-test.sh against a server made for it.
//
//   DASHBOARD_URL  the address `merkeb dashboard` printed, key included
//   APP            an app to use up. It has at least two releases and a
//                  database, and writes to its output when it starts:
//                    <img src=x onerror="window.hacked=1">
//                    secret is set        (or: secret is not set)
//                  depending on whether DASH_SECRET is in its environment
//   DATABASE       that app's database
//   ROLE           `user` to check instead what somebody who is not an
//                  administrator sees; nothing is changed then
import assert from "node:assert/strict";
import { chromium } from "playwright";

const url = process.env.DASHBOARD_URL;
const app = process.env.APP;
const database = process.env.DATABASE;
const role = process.env.ROLE || "admin";
// An address on the server that takes alerts, for the Alerts page.
const hook = process.env.HOOK;
assert.ok(url && url.includes("#key="), "DASHBOARD_URL is not the address with the key");
const base = url.split("#")[0];

const LONG = 180_000;
const browser = await chromium.launch();
const context = await browser.newContext();
const page = await context.newPage();
page.setDefaultTimeout(30_000);

// Nothing may go wrong in the page itself, and it opens no browser dialog.
const wrong = [];
page.on("pageerror", (error) => wrong.push(`error in the page: ${error}`));
page.on("dialog", (dialog) => {
  wrong.push(`a browser dialog opened: ${dialog.message()}`);
  dialog.dismiss();
});

async function step(name, work) {
  process.stdout.write(`  ${name}\n`);
  try {
    await work();
  } catch (error) {
    await page.screenshot({ path: "dashboard-test-failure.png", fullPage: true }).catch(() => {});
    console.error(`\nFAILED: ${name}\n${error.stack || error}`);
    await browser.close();
    process.exit(1);
  }
}
// Wait for the page to say something. Anything else it says went wrong
// fails the step at once, with the words.
// What it said is then dismissed, as a person would.
const said = async (text) => {
  const wanted = page.locator(".toast", { hasText: text }).first();
  const other = page.locator(".toast.bad").filter({ hasNotText: text }).first();
  await wanted.or(other).first().waitFor({ timeout: LONG });
  if (!(await wanted.count())) throw new Error(`the page said: ${await other.innerText()}`);
  await wanted.click();
  await wanted.waitFor({ state: "detached" });
};
const confirm = async (type) => {
  const go = page.locator('[data-test="confirm"]');
  if (type) {
    // What cannot be undone has to be typed out first.
    assert.equal(await go.isDisabled(), true, "the button works before the name is typed");
    await page.locator('[data-test="confirm-input"]').fill(`${type}x`);
    assert.equal(await go.isDisabled(), true, "the button works with another name typed");
    await page.locator('[data-test="confirm-input"]').fill(type);
  }
  await go.click();
};
const status = (wanted) =>
  page.locator(`[data-test="app-title"] .badge[data-status="${wanted}"]`).waitFor({ timeout: LONG });
const tab = async (name) => {
  await page.locator(`[data-tab="${name}"]`).click();
  await page.locator(`[data-tab="${name}"].here`).waitFor();
};
const section = (name) => page.locator("#nav a", { hasText: name }).click();
const logs = () => page.locator('[data-test="logs"]');

await step("it opens, and the key leaves the address", async () => {
  await page.goto(url);
  await page.waitForURL(/#\/apps$/);
  assert.ok(!page.url().includes("key="), "the key is still in the address");
  // The list of apps, which for a new account is empty.
  await page.locator('table[data-test="apps"]').waitFor({ state: "attached" });
  await page.locator("#who", { hasText: " on http" }).waitFor();
});

await step("without the key, or with another, it shows nothing", async () => {
  for (const address of [base, `${base}#key=${"0".repeat(64)}`]) {
    const other = await browser.newContext();
    const stranger = await other.newPage();
    await stranger.goto(address);
    await stranger.locator('[data-test="stopped"]').waitFor();
    assert.match(await stranger.locator('[data-test="stopped"]').innerText(), /not opened by/);
    assert.equal(await stranger.locator("table").count(), 0);
    await other.close();
  }
});

await step("the address of a later run opens in a tab that still shows an earlier one", async () => {
  await page.evaluate(() => sessionStorage.setItem("merkeb-key", "0".repeat(64)));
  await page.reload();
  await page.locator('[data-test="stopped"]').waitFor();
  await page.goto(url);
  await page.locator('table[data-test="apps"]').waitFor({ state: "attached" });
  await page.waitForURL(/#\/apps$/);
  assert.equal(await page.locator('[data-test="stopped"]').count(), 0);
});

if (role === "user") {
  await step("somebody who is not an administrator is not shown the activity", async () => {
    await page.locator("#nav a", { hasText: "Servers" }).waitFor();
    assert.equal(await page.locator("#nav a", { hasText: "Activity" }).count(), 0);
    await page.goto(`${base}#/activity`);
    await page.waitForURL(/#\/apps$/);
    // Its own servers and databases, which may be none.
    await section("Servers");
    await page.locator('table[data-test="servers"]').waitFor({ state: "attached" });
    await section("Databases");
    await page.locator('table[data-test="databases"]').waitFor({ state: "attached" });
    assert.equal(await page.locator("#trouble").count(), 0, "the page reports a problem");
  });

  if (hook) {
    await step("somebody who is not an administrator cannot have the server post to itself", async () => {
      await section("Alerts");
      await page.locator('table[data-test="alerts"]').waitFor({ state: "attached" });
      assert.equal(await page.locator('[data-test="alert-all"]').count(), 0, "offered everybody's apps");
      await page.locator('[data-test="alert-address"]').fill(hook);
      await page.locator('[data-test="add-alert"]').click();
      await said("https://");
      assert.equal(await page.locator("tr[data-alert]").count(), 0);
    });
  }
} else {
  assert.ok(app && database, "APP and DATABASE are not set");

  await step("the app is listed as running, and opens", async () => {
    const row = page.locator(`tr[data-app="${app}"]`);
    await row.locator('.badge[data-status="RUNNING"]').waitFor({ timeout: LONG });
    await row.locator("td:first-child a").click();
    await status("RUNNING");
    assert.match(await page.locator('[data-test="app-title"]').innerText(), new RegExp(app));
    // An empty value is left out, not written as a word.
    assert.doesNotMatch(await page.locator(".facts").first().innerText(), /null|undefined/);
  });

  await step("its output is shown as text, whatever is in it", async () => {
    await logs().getByText("<img src=x onerror=").first().waitFor();
    assert.equal(await logs().locator("img").count(), 0, "output became part of the page");
    assert.equal(await page.evaluate(() => window.hacked), undefined, "output ran as a script");
    await logs().getByText("secret is not set").first().waitFor();
  });

  await step("what the app uses is drawn, and read out at the pointer and by the keyboard", async () => {
    await tab("metrics");
    const figure = (name, pattern) => page.waitForFunction(
      ([test, source]) => new RegExp(source).test(document.querySelector(`[data-test="${test}"]`)?.textContent || ""),
      [name, pattern], { timeout: LONG });
    await figure("memory-latest", "^[1-9][0-9.]* (KB|MB|GB)$");
    await figure("memory-highest", "^[1-9][0-9.]* (KB|MB|GB)$");
    // The processor's share needs two readings.
    await figure("cpu-latest", "^[0-9]+\\.[0-9]%$");
    for (const name of ["memory", "cpu"]) {
      const chart = page.locator(`[data-test="chart-${name}"]`);
      const tip = page.locator(".plot", { has: chart }).locator('[data-test="tip"]');
      await chart.locator(".line, .point").first().waitFor({ state: "attached" });
      await chart.hover();
      await tip.waitFor();
      assert.match(await tip.innerText(), name === "cpu" ? /[0-9]%/ : /(KB|MB|GB)/);
      await page.mouse.move(0, 0);
      await tip.waitFor({ state: "hidden" });
      await chart.focus();
      await page.keyboard.press("ArrowLeft");
      await tip.waitFor();
      await chart.blur();
      await tip.waitFor({ state: "hidden" });
    }
    await page.locator('[data-test="metrics-table"] summary').click();
    await page.locator('[data-test="metrics-table"] tbody tr').first().waitFor();
    // A longer time holds the same readings, and no fewer.
    await page.locator('[data-range="168"]').click();
    await page.locator('[data-range="168"][aria-pressed="true"]').waitFor();
    await figure("memory-latest", "^[1-9][0-9.]* (KB|MB|GB)$");
    await page.locator('[data-test="chart-memory"] .line, [data-test="chart-memory"] .point').first().waitFor({ state: "attached" });
    assert.equal(await page.locator('[data-test="no-metrics"]').isVisible(), false);
    assert.equal(await page.locator("#trouble").count(), 0, "the page reports a problem");
  });

  await step("its jobs are listed, run when asked, and show how they ended", async () => {
    await tab("jobs");
    const row = (name) => page.locator(`tr[data-job="${name}"]`);
    const shows = (test, pattern) => page.waitForFunction(
      ([name, source]) => new RegExp(source).test(document.querySelector(`[data-test="${name}"]`)?.textContent || ""),
      [test, pattern], { timeout: LONG });
    await row("hello").waitFor();
    const listed = await row("hello").innerText();
    assert.match(listed, /0 0 1 1 \*/);
    assert.match(listed, /echo hello from the job/);
    assert.match(listed, /never/);
    await shows("job-next-hello", "^in ");
    assert.equal(await page.locator('[data-test="runs-title"]').innerText(), "The last runs of broken");
    assert.match(await page.locator(".panel", { has: page.locator('table[data-test="runs"]') }).innerText(), /It has not run yet/);

    await page.locator('[data-test="run-job-hello"]').click();
    await said("hello was asked to run");
    await shows("runs-title", "^The last runs of hello$");
    await shows("run-result", "^finished in ");
    assert.match(await page.locator('table[data-test="runs"] tbody tr').first().innerText(), /asked for/);
    await shows("job-result-hello", "^fine$");

    // One that fails says so.
    await page.locator('[data-test="run-job-broken"]').click();
    await said("broken was asked to run");
    await shows("runs-title", "^The last runs of broken$");
    await shows("run-result", "^failed: exit code 3$");
    await shows("job-result-broken", "^failed$");
    await page.locator('[data-test="show-runs-hello"]').click();
    await shows("runs-title", "^The last runs of hello$");
    await shows("run-result", "^finished in ");
    assert.equal(await page.locator('table[data-test="runs"] tbody tr').count(), 1);

    // What the job wrote is with the app's output.
    await tab("logs");
    await logs().getByText("hello from the job").first().waitFor({ timeout: LONG });
    await logs().getByText("Job broken failed after").first().waitFor({ timeout: LONG });
    assert.equal(await page.locator("#trouble").count(), 0, "the page reports a problem");
  });

  await step("a secret is saved, reaches the app, and is never shown", async () => {
    await tab("secrets");
    await page.locator('input[name="name"]').fill("1BAD");
    await page.locator('input[name="value"]').fill("x");
    await page.locator('[data-test="save-secret"]').click();
    await said("does not start with a digit");
    const value = "dash-secret-value-9173";
    await page.locator('input[name="name"]').fill("DASH_SECRET");
    await page.locator('input[name="value"]').fill(value);
    await page.locator('[data-test="save-secret"]').click();
    await said("DASH_SECRET was saved");
    await page.locator('tr[data-secret="DASH_SECRET"]').waitFor();
    assert.equal(await page.locator('input[name="value"]').inputValue(), "");
    assert.ok(!(await page.content()).includes(value), "the value is on the page");
    await tab("logs");
    await logs().getByText("secret is set", { exact: true }).first().waitFor({ timeout: LONG });
    assert.ok(!(await page.content()).includes(value), "the value is in the output");
  });

  await step("the app is logged in at a registry and out again, and the password is never shown", async () => {
    await tab("secrets");
    const password = "dash-registry-password-5512";
    await page.locator('input[name="registry"]').fill("ghcr.io/team");
    await page.locator('input[name="registry-user"]').fill("dash");
    await page.locator('input[name="registry-password"]').fill(password);
    await page.locator('[data-test="save-registry"]').click();
    await said("A registry is named by its host");
    await page.locator('input[name="registry"]').fill("GHCR.io");
    await page.locator('[data-test="save-registry"]').click();
    await said("is logged in at ghcr.io");
    const row = page.locator('tr[data-registry="ghcr.io"]');
    await row.waitFor();
    assert.ok((await row.innerText()).includes("dash"), "the username is not shown");
    assert.equal(await page.locator('input[name="registry-password"]').inputValue(), "");
    assert.ok(!(await page.content()).includes(password), "the password is on the page");
    await page.locator('[data-test="remove-registry-ghcr.io"]').click();
    await confirm();
    await said("is logged out at ghcr.io");
    await row.waitFor({ state: "detached" });
    assert.equal(await page.locator("#trouble").count(), 0, "the page reports a problem");
  });

  await step("the secret is removed, and the app starts without it", async () => {
    await tab("secrets");
    await page.locator('[data-test="remove-secret-DASH_SECRET"]').click();
    await confirm();
    await said("DASH_SECRET was removed");
    await page.locator('tr[data-secret="DASH_SECRET"]').waitFor({ state: "detached" });
    await tab("logs");
    await page.waitForFunction(() => {
      const lines = [...document.querySelectorAll('[data-test="logs"] > div')]
        .map((line) => line.querySelector(".m").textContent)
        .filter((text) => text.startsWith("secret is"));
      return lines.length >= 3 && lines[lines.length - 1] === "secret is not set";
    }, null, { timeout: LONG });
  });

  await step("a domain is added and removed, and a wrong one is refused", async () => {
    await tab("domains");
    await page.locator('input[name="domain"]').fill("not a domain");
    await page.locator('[data-test="add-domain"]').click();
    await said("That is not a domain name");
    await page.locator('input[name="domain"]').fill("Dash-Test.Example.COM");
    await page.locator('[data-test="add-domain"]').click();
    await said("dash-test.example.com now reaches");
    await page.locator('tr[data-domain="dash-test.example.com"]').waitFor();
    await page.locator('[data-test="remove-domain-dash-test.example.com"]').click();
    await confirm();
    await said("dash-test.example.com was removed");
    await page.locator('tr[data-domain="dash-test.example.com"]').waitFor({ state: "detached" });
  });

  await step("an earlier release runs again", async () => {
    await tab("releases");
    await page.locator("tr[data-release]").first().waitFor();
    const versions = await page.locator("tr[data-release]").evaluateAll((rows) =>
      rows.map((row) => Number(row.dataset.release)));
    assert.ok(versions.length >= 2, "the app has fewer than two releases");
    const [newest, before] = versions;
    await page.locator(`tr[data-release="${newest}"] .badge`, { hasText: "running" }).waitFor();
    await page.locator(`[data-test="rollback-${before}"]`).click();
    await confirm();
    await said(`going back to v${before}`);
    await page.locator(`tr[data-release="${before}"] .badge`, { hasText: "running" }).waitFor({ timeout: LONG });
    await status("RUNNING");
  });

  await step("the app stops, starts and restarts", async () => {
    const power = page.locator('[data-test="power"]');
    await power.click();
    await page.locator('[data-test="cancel"]').click();
    await status("RUNNING");
    await power.click();
    await confirm();
    await status("STOPPED");
    assert.equal(await power.innerText(), "Start");
    assert.equal(await page.locator('[data-test="restart"]').isVisible(), false);
    await power.click();
    await status("RUNNING");
    assert.equal(await power.innerText(), "Stop");
    await tab("logs");
    const before = await logs().locator("div").count();
    await page.locator('[data-test="restart"]').click();
    await confirm();
    await said("is restarting");
    await page.waitForFunction((count) =>
      document.querySelectorAll('[data-test="logs"] > div').length > count, before, { timeout: LONG });
    await status("RUNNING");
  });

  await step("the database is backed up, and the backup put back", async () => {
    await section("Databases");
    // Each database says what kind it is.
    assert.equal((await page.locator(`[data-test="kind-${database}"]`).innerText()).trim(), "PostgreSQL");
    if (process.env.MYSQL_DATABASE) {
      assert.equal(
        (await page.locator(`[data-test="kind-${process.env.MYSQL_DATABASE}"]`).innerText()).trim(),
        "MySQL",
      );
    }
    if (process.env.MONGODB_DATABASE) {
      assert.equal(
        (await page.locator(`[data-test="kind-${process.env.MONGODB_DATABASE}"]`).innerText()).trim(),
        "MongoDB",
      );
    }
    if (process.env.REDIS_DATABASE) {
      assert.equal(
        (await page.locator(`[data-test="kind-${process.env.REDIS_DATABASE}"]`).innerText()).trim(),
        "Redis",
      );
    }
    await page.locator(`tr[data-database="${database}"] td:first-child a`).click();
    await page.locator('[data-test="database-title"] .badge[data-status="READY"]').waitFor({ timeout: LONG });
    const byHand = page.locator('tr[data-reason="manual"]');
    const had = await byHand.count();
    await page.locator('[data-test="backup"]').click();
    await said("was backed up");
    await page.waitForFunction((count) =>
      document.querySelectorAll('tr[data-reason="manual"] .badge[data-status="READY"]').length > count, had, { timeout: LONG });
    await byHand.first().locator("button").click();
    await confirm(database);
    await said("now holds the backup");
    await page.locator('tr[data-reason="before-restore"]').first().waitFor({ timeout: LONG });
  });

  await step("the server is shown online, and what was done is on record", async () => {
    await section("Servers");
    await page.locator('table[data-test="servers"] .badge[data-status="ONLINE"]').first().waitFor();
    await section("Activity");
    const record = page.locator('table[data-test="activity"]');
    await record.getByText(`rolled the app '${app}' back`).first().waitFor();
    await record.getByText(`restored the database '${database}'`).first().waitFor();
  });

  if (hook) {
    await step("an alert is added once a test message arrived, tested, and removed", async () => {
      await section("Alerts");
      await page.locator('table[data-test="alerts"]').waitFor({ state: "attached" });
      const address = page.locator('[data-test="alert-address"]');
      assert.equal(await address.getAttribute("type"), "password", "the address is shown while typed");
      assert.equal(await page.locator('[data-test="alert-all"]').count(), 1);
      // Nothing listens there: it is not added.
      await address.fill("http://127.0.0.1:18099/nothing-listens");
      await page.locator('[data-test="add-alert"]').click();
      await said("so the alert was not added");
      assert.equal(await page.locator("tr[data-alert]").count(), 0);
      await address.fill(hook);
      await page.locator('[data-test="alert-name"]').fill("page");
      await page.locator('[data-test="add-alert"]').click();
      await said("the alert page was added");
      const row = page.locator('tr[data-alert="page"]');
      await row.waitFor();
      const shown = await row.innerText();
      assert.match(shown, /127\.0\.0\.1/);
      assert.doesNotMatch(shown, /\/hook/, "the address is shown");
      assert.equal(await address.inputValue(), "");
      // A second of the same name is refused.
      await address.fill(hook);
      await page.locator('[data-test="alert-name"]').fill("page");
      await page.locator('[data-test="add-alert"]').click();
      await said("already have an alert named");
      await page.locator('[data-test="test-alert-page"]').click();
      await said("A test message was sent to page");
      assert.equal(await row.locator('[data-test="alert-error"]').count(), 0);
      await page.locator('[data-test="remove-alert-page"]').click();
      await confirm();
      await said("The alert page was removed");
      await row.waitFor({ state: "detached" });
    });
  }

  await step("the app and its database are deleted", async () => {
    await section("Apps");
    await page.locator(`tr[data-app="${app}"] td:first-child a`).click();
    await status("RUNNING");
    await page.locator('[data-test="delete"]').click();
    await confirm(app);
    await said(`${app} was deleted`);
    await page.waitForURL(/#\/apps$/);
    await page.locator('table[data-test="apps"]').waitFor();
    await page.locator(`tr[data-app="${app}"]`).waitFor({ state: "detached" });
    await section("Databases");
    await page.locator(`tr[data-database="${database}"] td:first-child a`).click();
    await page.locator('[data-test="delete"]').click();
    await confirm(database);
    await said(`${database} is being deleted`);
    await page.waitForURL(/#\/databases$/);
    await page.locator(`tr[data-database="${database}"]`).waitFor({ state: "detached", timeout: LONG });
  });
}

await browser.close();
if (wrong.length) {
  console.error(`\nFAILED:\n${wrong.join("\n")}`);
  process.exit(1);
}
console.log("  the dashboard works");

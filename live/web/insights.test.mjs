import test from "node:test";
import assert from "node:assert/strict";
import { pathToFileURL } from "node:url";
import { startCollector } from "../server.mjs";

const repository = "example/packages";
const path = (id) => "/nix/store/" + id + "-libpq.drv";
const url = (id) => "/" + repository + "/runs/" + id + "/attempts/1";

function seed(store, id, failed) {
  const run = {
    repository,
    repositoryId: "44",
    runId: String(id),
    runAttempt: 1,
    workflow: "Packages",
    branch: "main",
    startedAtMs: id * 10000,
  };
  const start = run.startedAtMs;
  function publish(name, job, events) {
    const invocationId = id + "-" + name;
    store.register({ invocationId, run, job: { jobId: name, name, ...job } });
    store.append({
      invocationId,
      streamId: "events",
      events: events.map(([offset, event], i) => ({
        ...event,
        sequence: i + 1,
        occurredAtMs: start + offset,
      })),
    });
  }
  const finish = (status) => ({
    kind: "invocation_finish",
    terminal: true,
    status,
  });
  const begin = { kind: "invocation_start" };
  const drvPath = path(id);
  publish("Planner", { kind: "planner" }, [
    [0, begin],
    [
      150,
      {
        kind: "plan",
        derivations: [
          {
            drvPath,
            name: "libpq",
            system: "x86_64-linux",
            attributes: ["libpq"],
            dependencies: ["/nix/store/cc-" + id + ".drv"],
            outputs: ["/nix/store/out-" + id],
          },
        ],
      },
    ],
    [200, finish("success")],
  ]);
  publish("Postgres inputs", { kind: "shared", dependencies: ["Planner"] }, [
    [300, begin],
    [
      400,
      failed
        ? {
            kind: "failure",
            drvPath,
            name: "libpq",
            labels: { sourceType: "root_failure" },
            phase: "buildPhase",
          }
        : { kind: "job", drvPath, status: "cached" },
    ],
    [500, finish(failed ? "failed" : "success")],
  ]);
  if (failed)
    publish("Caqti", { kind: "package", dependencies: ["Postgres inputs"] }, [
      [600, finish("blocked")],
    ]);
  publish("Independent", { kind: "package", dependencies: ["Planner"] }, [
    [300, begin],
    [450, finish("success")],
  ]);
}

test(
  "follow a shared failure to a derivation change, history and a different run",
  {
    skip: !process.env.NIX_LIVE_BROWSER_TESTS,
    timeout: 40000,
  },
  async (t) => {
    const { chromium } = await import(
      process.env.PLAYWRIGHT_MODULE
        ? pathToFileURL(process.env.PLAYWRIGHT_MODULE).href
        : "playwright"
    );
    const server = await startCollector({
      databasePath: ":memory:",
      httpPort: 0,
      grpcPort: 0,
      auth: { mode: "oidc", audience: "test", repositories: [repository] },
    });
    t.after(() => server.close());
    seed(server.store, 100, false);
    seed(server.store, 101, true);
    const browser = await chromium.launch({
      headless: true,
      ...(process.env.CHROME_BINARY
        ? { executablePath: process.env.CHROME_BINARY }
        : {}),
    });
    t.after(() => browser.close());
    const page = await browser.newPage({
      viewport: { width: 1420, height: 920 },
    });
    page.setDefaultTimeout(6500);
    const errors = [];
    page.on("pageerror", (e) => errors.push(e.message));
    const button = (name) => page.getByRole("button", { name, exact: true });
    const params = () => new URL(page.url()).searchParams;
    await page.goto(server.httpAddress + url(101));
    await button("Only show path").click();
    assert.equal(params().get("path"), "critical");
    assert.deepEqual(await page.locator(".pt-label").allTextContents(), [
      "▸Plan package sets",
      "▸Shared prerequisites",
    ]);
    await button("Investigate").click();
    await page
      .getByText("1 downstream job without a successful result")
      .click();
    await button("Caqti").waitFor();
    await button("Inspect package").click();
    await page.getByText("Derivation path changed").waitFor();
    assert.equal(params().get("package"), path(101));
    assert.match(
      await page.locator(".pkg-inspector").innerText(),
      /cc-100\.drv/,
    );
    await page.reload();
    await button("Change baseline").click();
    await page.getByText("Compare runs", { exact: true }).waitFor();
    assert.equal(params().get("view"), "compare");
    await page.goBack();
    await page.getByRole("tab", { name: "Package history" }).click();
    await page.locator(".pkg-history button").first().click();
    await page.waitForURL((u) => u.pathname === url(100));
    assert.equal(params().get("package"), path(100));
    assert.equal(params().has("path"), false);
    assert.equal(params().has("baseline"), false);
    await page
      .getByRole("textbox", { name: "Search packages", exact: true })
      .fill("libpq");
    await page.locator("button.pkg-row").first().waitFor();
    assert.equal(params().get("q"), "libpq");
    assert.deepEqual(errors, []);
  },
);

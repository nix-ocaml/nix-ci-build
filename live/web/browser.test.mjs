import test from "node:test";
import assert from "node:assert/strict";
import http from "node:http";
import { readFile } from "node:fs/promises";
import { pathToFileURL } from "node:url";

// Opt in after `npm run build`; PLAYWRIGHT_MODULE may point to an existing local
// installation. This test neither installs a browser nor opens external services.
test(
  "live explorer preserves selection through SSE updates and shows separate workflow evidence",
  { skip: !process.env.NIX_LIVE_BROWSER_TESTS, timeout: 60000 },
  async () => {
    const { chromium } = await import(
      process.env.PLAYWRIGHT_MODULE
        ? pathToFileURL(process.env.PLAYWRIGHT_MODULE).href
        : "playwright"
    );
    const now = Math.floor(Date.now() / 1000),
      runId = "github:nix-ocaml/nix-overlays:1234:1";
    const job = (id, kind, needs, status, start, finish) => ({
      id,
      key: `invocation-${id}`,
      attemptId: "attempt-a",
      name: id,
      groupId: id,
      kind,
      needs,
      status,
      startedAt: start,
      finishedAt: finish,
      plannedAt: now - 130,
      lastEventAt: finish || now,
      heartbeatAt: now,
      system: "x86_64-linux",
      matrix:
        kind === "package"
          ? { ocaml: "5.4", target: id.includes("musl") ? "musl" : "native" }
          : {},
      metrics: {
        built: status === "success" ? 1 : 0,
        cached: 25,
        downloads: 3,
      },
      phases: [],
    });
    const jobs = [
      job("plan", "plan", [], "success", now - 120, now - 100),
      job("shared-topkg", "shared", ["plan"], "success", now - 99, now - 70),
      job("native-5.4", "package", ["shared-topkg"], "running", now - 68, null),
      job("musl-5.4", "package", ["shared-topkg"], "planned", null, null),
    ];
    jobs[3].key = "planned:musl-5.4";
    let revision = 1;
    const run = {
      id: runId,
      repository: "nix-ocaml/nix-overlays",
      workflow: "Build package sets",
      branch: "live-build-visualizer",
      commitSha: "aa11bb22cc33dd44",
      pullRequest: 2800,
      runNumber: 1234,
      runAttempt: 1,
      status: "running",
      startedAt: now - 120,
      updatedAt: now,
      url: "https://github.com/nix-ocaml/nix-overlays/actions/runs/1234",
      counts: { total: 4, success: 2, running: 1, planned: 1 },
      github: {
        status: "completed",
        conclusion: "failure",
        url: "https://github.com/nix-ocaml/nix-overlays/actions/runs/1234",
      },
    };
    const activities = [
      {
        id: "build-fmt",
        jobKey: "invocation-native-5.4",
        jobId: "native-5.4",
        attemptId: "attempt-a",
        kind: "build",
        name: "ocaml-fmt-0.10.0",
        status: "building",
        startedAt: now - 50,
        finishedAt: null,
        drvPath: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ocaml-fmt.drv",
        phase: "buildPhase",
      },
      {
        id: "cached-compiler",
        jobKey: "invocation-native-5.4",
        jobId: "native-5.4",
        attemptId: "attempt-a",
        kind: "request",
        name: "ocaml-5.4.0",
        status: "cached",
        startedAt: null,
        finishedAt: null,
      },
      {
        id: "download",
        jobKey: "invocation-native-5.4",
        jobId: "native-5.4",
        attemptId: "attempt-a",
        kind: "download",
        name: "libpq",
        status: "success",
        startedAt: now - 64,
        finishedAt: now - 55,
        durationSeconds: 9,
      },
    ];
    const githubJobs = [
      {
        id: 500,
        checkRunId: 600,
        name: "Upload reports",
        status: "completed",
        conclusion: "failure",
        runnerName: "ubuntu-24.04",
        createdAt: (now - 82) * 1000,
        startedAt: (now - 60) * 1000,
        completedAt: (now - 10) * 1000,
        steps: [
          {
            number: 1,
            name: "Upload artifact",
            status: "completed",
            conclusion: "failure",
            startedAt: (now - 60) * 1000,
            completedAt: (now - 10) * 1000,
          },
        ],
      },
    ];
    const streams = new Set();
    const server = http.createServer(async (request, response) => {
      const url = new URL(request.url, "http://localhost");
      if (url.pathname === "/api/session") {
        response.setHeader("Content-Type", "application/json");
        response.end(
          JSON.stringify({
            mode: "local",
            user: null,
            connections: [],
            signInUrl: null,
            installUrl: null,
          }),
        );
        return;
      }
      if (url.pathname === "/api/events") {
        response.writeHead(200, {
          "Content-Type": "text/event-stream",
          "Cache-Control": "no-cache",
        });
        response.write(
          `event: ready\ndata: ${JSON.stringify({ revision })}\n\n`,
        );
        streams.add(response);
        request.on("close", () => streams.delete(response));
        return;
      }
      if (url.pathname === "/api/runs") {
        response.setHeader("Content-Type", "application/json");
        response.end(
          JSON.stringify({
            schemaVersion: 1,
            now: Date.now() / 1000,
            revision,
            runs: [run],
          }),
        );
        return;
      }
      if (url.pathname.startsWith("/api/runs/")) {
        response.setHeader("Content-Type", "application/json");
        response.end(
          JSON.stringify({
            schemaVersion: 1,
            now: Date.now() / 1000,
            revision,
            run,
            jobs,
            activities,
            githubJobs,
            diagnostics: [],
          }),
        );
        return;
      }
      const filename =
        url.pathname === "/app.js"
          ? "app.js"
          : url.pathname === "/app.css"
            ? "app.css"
            : "index.html";
      response.setHeader(
        "Content-Type",
        filename.endsWith(".js")
          ? "text/javascript"
          : filename.endsWith(".css")
            ? "text/css"
            : "text/html",
      );
      try {
        response.end(
          await readFile(new URL(`../dist/${filename}`, import.meta.url)),
        );
      } catch {
        response.writeHead(404);
        response.end();
      }
    });
    await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
    const origin = `http://127.0.0.1:${server.address().port}`;
    const browser = await chromium.launch({
      headless: true,
      ...(process.env.CHROME_BINARY
        ? { executablePath: process.env.CHROME_BINARY }
        : {}),
    });
    try {
      const context = await browser.newContext({
        viewport: { width: 1600, height: 1100 },
        permissions: ["clipboard-read", "clipboard-write"],
      });
      const page = await context.newPage(),
        errors = [],
        external = [];
      page.on("pageerror", (error) => errors.push(error.message));
      page.on("request", (request) => {
        if (
          !request.url().startsWith(origin) &&
          !request.url().startsWith("data:")
        )
          external.push(request.url());
      });
      const runPath = "/nix-ocaml/nix-overlays/runs/1234/attempts/1";
      await page.goto(origin + runPath);
      await page
        .getByRole("heading", { name: /Build package sets.*1234/ })
        .waitFor();
      const timeline = page.getByRole("region", { name: "Workflow timeline" });
      await timeline.waitFor();
      assert.equal(new URL(page.url()).pathname, runPath);
      const slider = (name) => timeline.getByRole("slider", { name });
      const left = slider("Time window start");
      const right = slider("Time window end");
      const window = slider("Time window position");
      const gripVisible = (handle) => handle.locator("span").isVisible();
      const read = async (handle) =>
        Number(await handle.getAttribute("aria-valuenow"));
      const plot = timeline.locator(".overview-plot");
      const hoverAt = async (plot, fraction) => {
        const box = await plot.boundingBox();
        await page.mouse.move(
          box.x + box.width * fraction,
          box.y + box.height / 2,
        );
      };
      const shadowWidth = (track) =>
        track
          .first()
          .evaluate((el) => parseFloat(getComputedStyle(el, "::after").width));
      const drag = async (handle, fraction) => {
        const box = await handle.boundingBox();
        const width = (await plot.boundingBox()).width;
        const x = box.x + box.width / 2,
          y = box.y + box.height / 2;
        await page.mouse.move(x, y);
        await page.mouse.down();
        await page.mouse.move(x + fraction * width, y, { steps: 5 });
        await page.mouse.up();
      };
      await left.waitFor();
      const tooltip = timeline.getByRole("tooltip");
      const axis = timeline.locator(".pt-axis .pt-track");
      assert.equal(await gripVisible(left), false);
      await left.hover();
      assert.equal(await gripVisible(left), true);
      assert.equal(await gripVisible(right), false);
      await hoverAt(plot, 0.1);
      await tooltip.waitFor();
      assert.match(await tooltip.innerText(), /Running jobs\s+1/);
      assert.match(await tooltip.innerText(), /UTC/);
      const firstTime = await tooltip.locator("time").getAttribute("datetime");
      const crosshair = await tooltip.locator(".overview-shadow").boundingBox();
      assert.ok(crosshair.width > 0);
      assert.ok((await shadowWidth(axis)) > 0);
      // The cursor follows small movements even on a flat stretch.
      await page.mouse.move(
        crosshair.x + crosshair.width / 2 + 2,
        crosshair.y + 5,
      );
      const nextTime = await tooltip.locator("time").getAttribute("datetime");
      assert.ok(Date.parse(nextTime) > Date.parse(firstTime));
      assert.match(await tooltip.innerText(), /Queued jobs\s+0/);
      // The one-second gap between planning and shared work stays empty.
      await hoverAt(plot, 20.5 / (await read(right)));
      assert.match(await tooltip.innerText(), /Running jobs\s+0/);
      assert.equal(await tooltip.locator(".overview-point").count(), 0);
      await hoverAt(plot, 0.4);
      assert.match(await tooltip.innerText(), /Running jobs\s+1/);
      assert.match(await tooltip.innerText(), /Queued jobs\s+1/);
      await hoverAt(plot, 0.7);
      assert.match(await tooltip.innerText(), /Running jobs\s+2/);
      assert.match(await tooltip.innerText(), /Queued jobs\s+0/);
      await page.keyboard.press("Escape");
      await tooltip.waitFor({ state: "hidden" });
      assert.equal(await shadowWidth(axis), 0);
      assert.equal(await read(left), 0);
      const full = await read(right);
      const plotTop = (await plot.boundingBox()).y;
      await drag(left, 0.2);
      const zoomedTop = (await plot.boundingBox()).y;
      assert.ok(
        Math.abs(zoomedTop - plotTop) < 1,
        `zoom controls moved the chart from ${plotTop} to ${zoomedTop}`,
      );
      assert.equal(
        await left.evaluate((el) => el.matches(":focus-visible")),
        false,
      );
      assert.equal(await gripVisible(right), true);
      await drag(right, -0.4);
      assert.ok(
        (await read(left)) > full * 0.15 && (await read(right)) < full * 0.65,
      );
      await hoverAt(plot, 0.05);
      await tooltip.waitFor();
      assert.equal(await shadowWidth(axis), 0, "outside the zoomed range");
      await hoverAt(plot, 0.4);
      assert.ok((await shadowWidth(axis)) > 0);
      // Dragging inside the current selection draws a fresh range in either direction.
      assert.equal(
        await window.evaluate((el) => getComputedStyle(el).cursor),
        "crosshair",
      );
      await drag(window, 0.1);
      assert.ok(Math.abs((await read(left)) / full - 0.4) < 0.02);
      assert.ok(Math.abs((await read(right)) / full - 0.5) < 0.02);
      await drag(window, -0.15);
      assert.ok(Math.abs((await read(left)) / full - 0.3) < 0.02);
      assert.ok(Math.abs((await read(right)) / full - 0.45) < 0.02);
      await window.press("Home");
      assert.equal(await read(left), 0);
      await window.dblclick();
      assert.ok((await read(right)) >= full);
      assert.equal(await timeline.locator(".pt-dim").count(), 0);
      assert.equal(await gripVisible(left), false);
      await page.keyboard.press("Tab");
      assert.equal(await gripVisible(left), true);
      await page.getByRole("tab", { name: /Package activity/ }).click();
      await page
        .locator('.job-detail[aria-label="Job details: native-5.4"]')
        .waitFor();
      const packageOverview = page.getByRole("region", {
        name: "Run overview and time window",
      });
      const packageStart = packageOverview.getByRole("slider", {
        name: "Time window start",
      });
      const packagePlot = packageOverview.locator(".overview-plot");
      await hoverAt(packagePlot, 0.1);
      const packageTip = packageOverview.getByRole("tooltip");
      await packageTip.waitFor();
      assert.match(await packageTip.innerText(), /Builds\s+0/);
      assert.match(await packageTip.innerText(), /Downloads\s+1/);
      await hoverAt(packagePlot, 0.65);
      assert.match(await packageTip.innerText(), /Builds\s+1/);
      assert.match(await packageTip.innerText(), /Downloads\s+0/);
      assert.ok((await shadowWidth(page.locator(".wf-chart"))) > 0);
      await page.locator(".job-detail-heading").hover();
      await packageTip.waitFor({ state: "hidden" });
      assert.equal(await shadowWidth(page.locator(".wf-chart")), 0);
      await packageStart.press("ArrowRight");
      assert.ok((await read(packageStart)) > 0);
      assert.match(await packageTip.innerText(), /From/);
      await packageOverview.getByRole("button", { name: "Full run" }).click();
      assert.equal(await read(packageStart), 0);
      await page.getByRole("tab", { name: /Pipeline/ }).click();
      const timelineRow = timeline
        .locator(".pt-label")
        .filter({ hasText: "native-5.4" });
      await timelineRow.click();
      await timeline.getByRole("button", { name: "Fit job" }).click();
      await timeline.getByRole("button", { name: "Reset zoom" }).waitFor();
      assert.ok((await read(left)) > 0);
      await timeline.locator(".pt-axis .pt-track").dblclick();
      assert.equal(
        await timeline.getByRole("button", { name: "Reset zoom" }).count(),
        0,
      );
      const track = timeline.locator(".pt-open .pt-track");
      const box = await track.boundingBox();
      await page.mouse.move(box.x + box.width * 0.2, box.y + 6);
      await page.mouse.down();
      await page.mouse.move(box.x + box.width * 0.6, box.y + 6);
      await page.mouse.up();
      assert.ok((await read(left)) > 0);
      assert.ok((await read(right)) < full * 0.7);
      await timeline.getByRole("button", { name: "Reset zoom" }).click();
      assert.equal(await read(left), 0);
      await timelineRow.click();
      await page
        .getByRole("button", {
          name: "Inspect native-5.4: Running",
          exact: true,
        })
        .click();
      await page.locator(".wf-bar").first().waitFor();
      await page.locator(".wf-bar").first().click();
      await page.locator(".activity-inspector").waitFor();
      await page
        .getByRole("textbox", { name: "Search package activity" })
        .fill("kind:build");
      assert.equal(await page.locator(".wf-row").count(), 1);
      jobs.push(
        job("native-5.5", "package", ["shared-topkg"], "planned", null, null),
      );
      run.counts.total = 5;
      revision++;
      for (const stream of streams)
        stream.write(
          `event: invalidate\ndata: ${JSON.stringify({ revision, runId })}\n\n`,
        );
      await page
        .getByRole("button", {
          name: "Inspect native-5.5: Planned",
          exact: true,
        })
        .waitFor();
      assert.equal(
        await page
          .getByRole("textbox", { name: "Search package activity" })
          .inputValue(),
        "kind:build",
      );
      assert.ok(
        new URL(page.url()).searchParams.get("job") === "invocation-native-5.4",
      );
      await page
        .getByRole("button", {
          name: "Inspect musl-5.4: Planned",
          exact: true,
        })
        .click();
      await page
        .locator('.job-detail[aria-label="Job details: musl-5.4"]')
        .waitFor();
      assert.equal(
        new URL(page.url()).searchParams.get("job"),
        "planned:musl-5.4",
      );
      const plannedHistoryLength = await page.evaluate(() => history.length);
      jobs[3] = {
        ...jobs[3],
        key: "invocation-musl-5.4",
        status: "running",
        startedAt: now - 5,
      };
      revision++;
      for (const stream of streams)
        stream.write(
          `event: invalidate\ndata: ${JSON.stringify({ revision, runId })}\n\n`,
        );
      await page
        .getByRole("button", {
          name: "Inspect musl-5.4: Running",
          exact: true,
        })
        .waitFor();
      assert.equal(
        await page
          .locator('.job-detail[aria-label="Job details: musl-5.4"]')
          .count(),
        1,
        "the selected planned job remains open when its invocation registers",
      );
      await page.waitForURL(
        (url) => url.searchParams.get("job") === "invocation-musl-5.4",
      );
      assert.equal(
        await page.evaluate(() => history.length),
        plannedHistoryLength,
        "registration updates the current history entry",
      );
      assert.equal(
        await page.locator(".job-card.selected").getAttribute("data-job-key"),
        "invocation-musl-5.4",
      );
      await page
        .getByRole("button", {
          name: "Inspect native-5.4: Running",
          exact: true,
        })
        .click();
      await page
        .getByRole("button", { name: "Activity table", exact: true })
        .click();
      await page
        .getByRole("textbox", { name: "Search package activity" })
        .fill("status:cached");
      await page
        .getByRole("cell", { name: "ocaml-5.4.0", exact: true })
        .waitFor();
      assert.ok(
        (await page.locator(".activity-table").innerText()).includes("—"),
      );
      await page
        .getByRole("textbox", { name: "Search package activity" })
        .fill("status:cached duration:0");
      await page
        .getByText("No activities match this query.", { exact: true })
        .waitFor();
      // A live refresh can add enough matching rows for another page.
      for (let i = 0; i < 31; i++) {
        const id = "test-pkg-" + String(i).padStart(2, "0");
        activities.push({ ...activities[1], name: id, id });
      }
      revision++;
      for (const stream of streams)
        stream.write(
          `event: invalidate\ndata: ${JSON.stringify({ revision, runId })}\n\n`,
        );
      await page
        .getByRole("textbox", { name: "Search package activity" })
        .fill("test-pkg");
      const table = page.locator(".activity-table");
      await table.getByText("Page 1 of 2").waitFor();
      const header = table.getByRole("columnheader", {
        name: "Activity / package",
      });
      await header.getByRole("button").click();
      assert.equal(await header.getAttribute("aria-sort"), "ascending");
      assert.equal(await table.locator("tbody tr").count(), 30);
      await table.getByRole("button", { name: "Next", exact: true }).click();
      await table.getByText("Page 2 of 2").waitFor();
      assert.equal(await table.locator("tbody tr").count(), 1);
      await table.getByRole("button", { name: "test-pkg-30" }).waitFor();
      await header.getByRole("button").click();
      assert.equal(await header.getAttribute("aria-sort"), "descending");
      await table.getByText("Page 1 of 2").waitFor();
      await table.getByRole("button", { name: "test-pkg-30" }).press("Enter");
      await page
        .locator(".activity-inspector")
        .getByText("test-pkg-30")
        .first()
        .waitFor();
      await page.getByRole("tab", { name: /Workflow steps/i }).click();
      await page.getByText("Upload artifact", { exact: true }).waitFor();
      assert.ok(
        (await page.locator(".workflow-job-context").innerText()).includes(
          "No matching build invocation",
        ),
      );
      await page.getByRole("button", { name: "Dark", exact: true }).click();
      await page.locator(".radix-themes.dark").first().waitFor();
      await page.getByRole("button", { name: "Light", exact: true }).click();
      await page.locator(".radix-themes.light").first().waitFor();
      await page.getByRole("tab", { name: /Pipeline/i }).click();
      await page
        .getByRole("button", { name: "Waterfall", exact: true })
        .click();
      await page
        .getByRole("textbox", { name: "Search package activity" })
        .fill("");
      await page.screenshot({
        path: process.env.NIX_LIVE_SCREENSHOT || "/tmp/nix-ci-live-desktop.png",
        fullPage: true,
      });
      for (const width of [390, 320]) {
        await page.setViewportSize({ width, height: 900 });
        await page.waitForTimeout(80);
        await plot.evaluate((el) => el.scrollIntoView({ block: "center" }));
        for (const fraction of [0.005, 0.995]) {
          await hoverAt(plot, fraction);
          await tooltip.locator(".overview-shadow").waitFor();
          const tag = await tooltip.locator("time").boundingBox();
          assert.ok(tag.x >= 0 && tag.x + tag.width <= width);
        }
        await page.keyboard.press("Escape");
        const buttons = await page
          .locator(".header-actions button:visible")
          .evaluateAll((items) =>
            items.map((item) => item.getBoundingClientRect().toJSON()),
          );
        for (let i = 1; i < buttons.length; i++)
          assert.ok(
            buttons[i - 1].right <= buttons[i].left,
            "header buttons overlap",
          );
        const dimensions = await page.evaluate(() => ({
          width: innerWidth,
          scroll: document.documentElement.scrollWidth,
        }));
        assert.ok(
          dimensions.scroll <= dimensions.width,
          `viewport ${width} overflowed to ${dimensions.scroll}`,
        );
      }
      await page.screenshot({
        path: "/tmp/nix-ci-live-mobile.png",
        fullPage: true,
      });
      await page.route("**/api/session", (route) =>
        route.fulfill({
          json: {
            mode: "github",
            user: { id: "7", login: "alice" },
            isAdmin: true,
            connections: [],
            installUrl: null,
          },
        }),
      );
      await page.route("**/api/admin/health", (route) =>
        route.fulfill({
          json: {
            deliveries: {
              lastSuccess: Date.now(),
              failed: 3,
              recovered: 2,
              outstanding: 1,
              exhausted: 1,
            },
            installations: { lastSuccess: Date.now() },
            repositories: [
              {
                repository: "team/alpha",
                discovered: 32,
                lastFailure: Date.now(),
              },
            ],
          },
        }),
      );
      await page.goto(origin + "/connections");
      const health = page.getByRole("region", { name: "GitHub sync health" });
      await health.getByText("Run discovery", { exact: false }).click();
      await health.getByText("team/alpha · 32 found").waitFor();
      await health.getByText("Retrying", { exact: true }).waitFor();
      assert.ok(
        await page.evaluate(
          () => document.documentElement.scrollWidth <= innerWidth,
        ),
      );
      await page.screenshot({
        path: "/tmp/nix-ci-live-admin.png",
        fullPage: true,
      });
      assert.deepEqual(errors, []);
      assert.deepEqual(external, []);
    } finally {
      await browser.close();
      for (const stream of streams) stream.end();
      await new Promise((resolve) => server.close(resolve));
    }
  },
);

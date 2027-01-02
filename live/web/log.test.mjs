import test from "node:test";
import assert from "node:assert/strict";
import {
  diffLimit,
  joinPage,
  logDiff,
  logLines,
  logUrl,
  visibleLog,
} from "./log.js";

const file = {
  id: 5,
  invocationId: "job:2",
  start: 8,
  end: 12,
  total: 12,
  text: "🔥",
};

test("pagination pins the selected invocation, joins partial lines using server byte positions, and resets on rotation", () => {
  const url = (direction) =>
    new URL(
      logUrl("run/id", "/nix/store/a.drv", "job", file, direction),
      "http://localhost",
    );
  assert.equal(url("after").pathname, "/api/runs/run%2Fid");
  assert.equal(url("before").searchParams.get("before"), "8");
  assert.equal(url("after").searchParams.get("after"), "12");
  assert.equal(url("download").searchParams.get("job"), "job:2");
  assert.equal(url("download").searchParams.get("download"), "1");
  const previous = joinPage(
    file,
    { ...file, start: 0, end: 8, text: "warning " },
    "before",
  );
  const merged = joinPage(
    previous,
    { ...file, start: 12, end: 14, total: 14, text: "!\n" },
    "after",
  );
  assert.equal(merged.start, 0);
  assert.equal(merged.end, 14);
  assert.deepEqual(logLines(merged.text).plain, ["warning 🔥!"]);
  assert.deepEqual(
    joinPage(merged, { ...merged, start: 14, text: "" }, "after"),
    merged,
  );
  for (const change of [{ id: 6 }, { invocationId: "new" }, { start: 22 }]) {
    const rotated = {
      ...file,
      start: 14,
      end: 25,
      total: 25,
      text: "replacement",
      ...change,
    };
    assert.equal(joinPage(merged, rotated, "after"), rotated);
  }
});

test("automatic follow releases older pages and keeps them available by cursor", () => {
  const size = 256 * 1024;
  const first = {
    ...file,
    start: 0,
    end: size,
    total: size,
    text: "z".repeat(size),
  };
  const next = {
    ...file,
    start: size,
    end: size * 2,
    total: size * 2,
    text: "🔥".repeat(size / 4),
  };
  const followed = joinPage(first, next, "after", true);
  assert.equal(followed.start, size);
  assert.equal(followed.text, next.text);
  const full = joinPage(followed, { ...first, total: next.total }, "before");
  assert.equal(full.text, first.text + next.text);
});

test("diagnostics are searchable across SGR boundaries without running terminal commands", () => {
  const raw =
    "\x1b]0;rename\x07\x1b[2J\x1b[1;91mEr\x1b[39mror\x1b[0m\u202e\u2066\u061c\u200e\u0000\r\n" +
    "\x1b]8;;https://example.org\x1b\\file.ml\x1b]8;;\x1b\\\n\x1b[32mfirst\nsecond\x1b[m";
  const source = logLines(raw);
  assert.deepEqual(source.plain, ["Error", "file.ml", "first", "second"]);
  const matches = visibleLog(source, null, "error", null);
  assert.equal(matches.count, 1);
  assert.equal(matches.rows[0].parts[0].color, 1);
  assert.equal(matches.rows[0].parts[0].bold, true);
  assert.equal(
    visibleLog(source, null, "second", null).rows[0].parts[0].color,
    2,
  );
  const noisy = visibleLog(logLines("\x1b[1mx".repeat(2000)), null, "", null);
  assert.equal(noisy.rows[0].parts.length, 1);
  assert.equal(noisy.rows[0].parts[0].text.length, 2000);
});

test("large logs remain navigable and searchable beyond the comparison window", () => {
  const source = logLines("diagnostic\n" + "\n".repeat(100000) + "last\n");
  const latest = visibleLog(source, null, "", null);
  assert.equal(latest.count, 100002);
  assert.equal(latest.rows.at(-1).text, "last");
  assert.equal(visibleLog(source, null, "", 0).rows[0].text, "diagnostic");
  assert.equal(visibleLog(source, null, "diagnostic", null).rows[0].number, 1);
  const diff = logDiff(source, source);
  assert.ok(diff.partial);
  assert.equal(diff.rows.length, diffLimit);
  const exact = logDiff(
    logLines("start\nold\nstart\n"),
    logLines("\x1b[91mstart\x1b[0m\nnew\nstart\n"),
  );
  assert.deepEqual(
    exact.rows.map((row) => [row.change, row.text]),
    [
      [undefined, "start"],
      ["removed", "old"],
      ["added", "new"],
      [undefined, "start"],
    ],
  );
});

test(
  "viewer requests only new bytes, loads earlier output, filters and downloads the pinned log",
  { skip: process.env.NIX_LIVE_BROWSER_TESTS !== "1" },
  async (t) => {
    const { chromium } = await import("playwright");
    const { startCollector } = await import("../server.mjs");
    const collector = await startCollector({
      databasePath: ":memory:",
      httpPort: 0,
      grpcPort: 0,
      auth: { mode: "oidc", audience: "test", repositories: ["test/project"] },
    });
    t.after(() => collector.close());
    const now = Date.now();
    const path = "/nix/store/" + "1".repeat(32) + "-pkg.drv";
    const { store } = collector;
    store.register({
      invocationId: "worker",
      run: { repository: "test/project", runId: "7", runAttempt: 1 },
      job: { jobId: "build" },
    });
    store.append({
      invocationId: "worker",
      streamId: "test",
      events: [
        { kind: "invocation_start", sequence: 1, occurredAtMs: now },
        {
          kind: "plan",
          sequence: 2,
          occurredAtMs: now,
          derivations: [{ drvPath: path, name: "pkg" }],
        },
      ],
    });
    const browser = await chromium.launch();
    try {
      const page = await browser.newPage();
      page.setDefaultTimeout(15000);
      const requests = [];
      await page.route("**/api/runs/*?log=*", async (route) => {
        const params = new URL(route.request().url()).searchParams;
        requests.push(Object.fromEntries(params));
        const log = params.has("before")
          ? { ...file, start: 0, end: 8, total: 14, text: "warning " }
          : params.get("after") === "14"
            ? { ...file, start: 14, end: 14, total: 14, text: "" }
            : params.has("after")
              ? { ...file, start: 12, end: 14, total: 14, text: "!\n" }
              : file;
        await route.fulfill({ json: { log } });
      });
      const url =
        collector.httpAddress +
        "/test/project/runs/7/attempts/1?view=packages&package=" +
        encodeURIComponent(path);
      await page.goto(url);
      await page.getByRole("tab", { name: "Logs", exact: true }).click();
      const output = page.getByRole("region", { name: "Build output" });
      await output.getByText("🔥!", { exact: true }).waitFor();
      assert.equal(requests[1].after, "12");
      assert.equal(requests[1].job, "job:2");
      await page.getByRole("button", { name: "Load earlier output" }).click();
      await output.getByText("warning 🔥!", { exact: true }).waitFor();
      assert.equal(requests.at(-1).before, "8");
      await page.getByLabel("Filter log lines").fill("warning");
      assert.equal(await output.locator("mark").textContent(), "warning");
      const href = await page
        .getByRole("link", { name: "Download log" })
        .getAttribute("href");
      const download = new URL(href, url).searchParams;
      assert.equal(download.get("job"), file.invocationId);
      assert.equal(download.get("download"), "1");
    } finally {
      await browser.close();
    }
  },
);

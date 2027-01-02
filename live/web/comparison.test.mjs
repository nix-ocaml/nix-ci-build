import test from "node:test";
import assert from "node:assert/strict";
import {
  compareRuns,
  detailMetrics,
  priorRuns,
  recentMedian,
  selectBaseline,
  summaryMetrics,
} from "./comparison.js";
import { fetchBaseline } from "./comparison-data.js";

const run = (n, options = {}) => ({
  id: "run-" + n,
  githubRunId: String(n),
  runAttempt: 1,
  repository: "team/packages",
  repositoryId: "42",
  workflow: "Packages",
  workflowStatus: "success",
  branch: "feature",
  workflowStartedAt: n * 1000,
  workflowFinishedAt: n * 1000 + 110,
  firstRunnerStartedAt: n * 1000 + 10,
  ...options,
});

test("automatic comparison prefers an earlier attempt, PR, branch, then default branch", () => {
  const current = run(10, { runAttempt: 2, pullRequest: 56 });
  const previous = run(1, { githubRunId: "10" });
  const pr = run(2, { pullRequest: 56, branch: "renamed" });
  const branch = run(3);
  const primary = run(4, { branch: "master" });
  const other = run(5, { branch: "other" });
  const history = [previous, pr, branch, primary, other];
  while (history.length) {
    assert.equal(
      selectBaseline(current, [...history].reverse(), ""),
      history[0],
    );
    history.shift();
  }
  assert.equal(selectBaseline(current, []), null);
  const trunk = run(1, { branch: "trunk" });
  assert.equal(
    selectBaseline({ ...current, defaultBranch: "trunk" }, [
      trunk,
      primary,
      other,
    ]),
    trunk,
  );
});

test("PR comparisons prefer a successful push at the base SHA and respect a pinned comparison", () => {
  const current = run(10, { pullRequest: 23, baseSha: "base" });
  const base = run(1, { branch: "main", commitSha: "base" });
  const previous = run(8, { pullRequest: 23 });
  const history = [base, previous, run(9, { branch: "main" })];
  assert.equal(selectBaseline(current, history, ""), base);
  assert.equal(selectBaseline(current, history, previous.id), previous);
});

test("a baseline link only selects a completed allowed run in this workflow", () => {
  const current = run(10);
  const previous = run(1, { repository: "team/old-name" });
  const failed = run(2, { status: "success", workflowStatus: "failure" });
  const excluded = [
    current,
    run(3, { repositoryId: "98" }),
    run(4, { workflow: "Tests" }),
    run(5, { workflowStatus: "in_progress" }),
    run(6, { workflowFinishedAt: null }),
    run(7, { githubRunId: "10", runAttempt: 2 }),
    run(11),
  ];
  const runs = [previous, failed, ...excluded];
  assert.deepEqual(priorRuns(current, runs), [failed, previous]);
  assert.equal(selectBaseline(current, runs), previous);
  assert.equal(selectBaseline(current, runs, failed.id), failed);
  for (const item of [...excluded, { id: "unavailable" }])
    assert.equal(selectBaseline(current, runs, item.id), null);
  assert.equal(selectBaseline({ ...current, workflow: null }, runs), null);
});

test("wall improvements can conceal planning regressions on fully cached runs", () => {
  const payload = (n, wall, wait, plan, builder, evaluation) => {
    const startedAt = (n * 1000 + wait) * 1000;
    return {
      run: run(n, {
        workflowFinishedAt: n * 1000 + wall,
        firstRunnerStartedAt: null,
        planSummary: { cached: 20604, total: 20604 },
      }),
      githubJobs: [
        { conclusion: "skipped", startedAt: n * 1000000 },
        {
          name: "packages / Plan package sets",
          startedAt,
          completedAt: startedAt + plan * 1000,
          steps: [
            { name: "Set up job", startedAt, completedAt: startedAt + 4000 },
            {
              name: "Build and sign the pinned builder",
              startedAt: startedAt + 4000,
              completedAt: startedAt + 4000 + builder * 1000,
            },
            {
              name: "Evaluate sets and validate ownership",
              startedAt: startedAt + 8000 + builder * 1000,
              completedAt: startedAt + 8000 + (builder + evaluation) * 1000,
            },
          ],
        },
      ],
    };
  };
  const baseline = payload(1, 523, 315, 189, 57, 117);
  const current = payload(2, 249, 2, 230, 71, 143);
  const { changes } = compareRuns(
    current.run,
    baseline.run,
    detailMetrics(current),
    detailMetrics(baseline),
  );
  assert.deepEqual(
    [
      "wall",
      "wait",
      "execution",
      "planning",
      "bootstrap",
      "evaluation",
      "cached",
      "uncached",
    ].map((key) => changes[key].delta),
    [-274, -313, 39, 41, 14, 26, 0, 0],
  );
  assert.equal(changes.evaluation.regression, true);
  assert.equal(changes.wall.regression, false);
  assert.equal(changes.uncached.percent, null);
});

test("parallel workers contribute their interval union and missing endpoints stay unknown", () => {
  const jobs = [
    { kind: "shared", startedAt: 1, finishedAt: 10 },
    { kind: "package", startedAt: 5, finishedAt: 20 },
    { kind: "package", startedAt: 30, finishedAt: 33 },
  ];
  const metrics = detailMetrics({ run: run(1), jobs });
  assert.equal(metrics.workerWork, 22);
  assert.equal(metrics.workers, null);
  assert.equal(metrics.planning, null);
  jobs[1].finishedAt = null;
  assert.equal(detailMetrics({ run: run(1), jobs }).workerWork, null);
  assert.equal(
    summaryMetrics(run(1, { firstRunnerStartedAt: 1200 })).wait,
    null,
  );
  assert.equal(
    summaryMetrics(run(1, { firstRunnerStartedAt: null })).execution,
    null,
  );
  assert.equal(summaryMetrics(run(1)).uncached, null);
});

test("unfinished runs, failed workflows and mismatched timing sources never flag regressions", () => {
  const before = run(1);
  for (const current of [
    run(2, { workflowFinishedAt: 2300, workflowStatus: "failure" }),
    run(2, { workflowFinishedAt: null, workflowStatus: "in_progress" }),
    run(2, {
      workflowStartedAt: null,
      workflowFinishedAt: null,
      startedAt: 2000,
      finishedAt: 2300,
    }),
  ]) {
    const pair = compareRuns(
      current,
      before,
      summaryMetrics(current),
      summaryMetrics(before),
    );
    assert.equal(pair.complete, false);
    assert.equal(pair.changes.wall.regression, false);
    if (!pair.sameClock) assert.equal(pair.changes.wall.delta, null);
  }
});

test("medians use up to ten recent successful runs and require three observations", () => {
  const current = run(30);
  const runs = Array.from({ length: 13 }, (_, i) =>
    run(i + 1, { workflowFinishedAt: (i + 1) * 1000 + i + 100 }),
  );
  runs.push(run(15, { workflowStatus: "failed" }));
  assert.equal(
    recentMedian(current, priorRuns(current, runs.slice(0, 2))),
    null,
  );
  const history = priorRuns(current, runs);
  const median = recentMedian(current, history);
  assert.equal(median.count, 10);
  assert.equal(median.wall, 107.5);
  assert.equal(median.execution, 97.5);
  history[1].firstRunnerStartedAt = null;
  assert.equal(recentMedian(current, history).wait, null);
});

test("baseline reads are scoped, bounded and discard unrelated payload data", async (t) => {
  const id = "github:team/packages:12:1";
  const signal = new AbortController().signal;
  let response;
  t.mock.method(globalThis, "fetch", async (url, options) => {
    assert.equal(url, "/api/runs/" + encodeURIComponent(id));
    assert.equal(options.signal, signal);
    assert.equal(options.cache, "no-store");
    return response;
  });
  response = Response.json({
    run: run(1, { id }),
    activities: [{}],
    derivations: [{}],
  });
  assert.deepEqual(await fetchBaseline(id, signal), {
    metrics: detailMetrics({ run: run(1, { id }) }),
  });
  response = Response.json({ run: run(2) });
  await assert.rejects(fetchBaseline(id, signal), /mismatch/);
  response = new Response(null, { status: 403 });
  assert.deepEqual(await fetchBaseline(id, signal), { unavailable: true });
  response = new Response("{}", {
    headers: { "content-length": String(33 * 1024 * 1024) },
  });
  assert.deepEqual(await fetchBaseline(id, signal), { tooLarge: true });
  const chunk = new Uint8Array(1024 * 1024);
  let cancelled = false;
  response = new Response(
    new ReadableStream({
      pull(controller) {
        controller.enqueue(chunk);
      },
      cancel() {
        cancelled = true;
      },
    }),
  );
  assert.deepEqual(await fetchBaseline(id, signal), { tooLarge: true });
  assert.equal(cancelled, true);
});
test("worker clocks exclude unrelated jobs even when the caller is named Packages", () => {
  const metrics = detailMetrics({
    run: run(1),
    jobs: [
      {
        kind: "package",
        startedAt: 1021,
        finishedAt: 1050,
        phases: [{ phase: "bootstrap", startedAt: 1021, finishedAt: 1024 }],
      },
      {
        kind: "shared",
        startedAt: 1022,
        finishedAt: 1055,
        phases: [{ phase: "bootstrap", startedAt: 1022, finishedAt: 1023 }],
      },
    ],
    githubJobs: [
      {
        name: "Packages / Plan package sets",
        startedAt: 1010000,
        completedAt: 1020000,
      },
      {
        name: "Packages / x86_64-linux / Packages / set",
        startedAt: 1020000,
        completedAt: 1052000,
      },
      {
        name: "Packages / x86_64-linux / Prerequisites / shared",
        startedAt: 1021000,
        completedAt: 1058000,
      },
      {
        name: "Packages / Combined build report",
        startedAt: 1058000,
        completedAt: 1100000,
      },
    ],
  });
  assert.equal(metrics.workers, 38);
  assert.equal(metrics.workerSetup, 3);
  assert.equal(metrics.workerWork, 34);
});

test("a timing increase must cross both regression thresholds", () => {
  const baseline = run(1);
  const current = run(2);
  const compare = (before, value) =>
    compareRuns(current, baseline, { wall: value }, { wall: before }).changes
      .wall;
  assert.equal(compare(10, 19).regression, false);
  assert.equal(compare(110, 120).regression, false);
  assert.equal(compare(100, 110).regression, true);
  assert.equal(compare(0, 10).regression, false);
});

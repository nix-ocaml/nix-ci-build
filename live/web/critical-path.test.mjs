import test from "node:test";
import assert from "node:assert/strict";
import { pipelineTime } from "./pipeline-time.js";
import { criticalPath } from "./critical-path.js";
import { investigate } from "./failures.js";

function job(id, startedAt, finishedAt, needs = [], status = "success") {
  return { id, key: id, name: id, startedAt, finishedAt, needs, status };
}
function runner(id, start, end, name = id) {
  return {
    id,
    name,
    createdAt: start * 1000,
    startedAt: start * 1000,
    completedAt: end * 1000,
    conclusion: "success",
  };
}
const analyze = (jobs, githubJobs = []) =>
  criticalPath(pipelineTime({ run: { startedAt: 0 }, jobs, githubJobs }, 50));

test("last finishing dependency wins, skipping parallel time, retries and overlapping queues", () => {
  const analysis = analyze([
    job("plan", 2, 5),
    { ...job("tools", 4, 7), key: "previous" },
    job("tools", 6, 11, ["plan"]),
    job("other", 1, 10),
    { ...job("build", 13, 20, ["tools", "other"]), queuedAt: 9 },
  ]);
  assert.deepEqual(
    analysis.path.map((row) => row.id),
    ["plan", "tools", "build"],
  );
  assert.equal(analysis.queued, 2);
  assert.equal(analysis.running, 15);
  assert.equal(analysis.gap, 3);
  assert.equal(analysis.incomplete, false);
});

test("the reusable workflow waits for the matching builder, cross-system inputs and report", () => {
  const r = (id, start, end, name) => runner(id, start, end, "pkg / " + name);
  const result = analyze(
    [],
    [
      r(1, 0, 2, "Plan package sets"),
      r(2, 2, 4, "aarch64-linux / Builder"),
      r(3, 4, 8, "aarch64-linux / Prerequisites / shared"),
      r(4, 4, 10, "aarch64-linux / Packages / independent"),
      r(5, 10, 13, "Cross-system inputs / x86_64-linux / Packages / cross"),
      r(6, 13, 17, "Combined build report"),
      runner(7, 1, 15, "lint"),
      runner(8, 5, 16, "unrelated / Plan package sets"),
      { ...r(9, 18, 22, "skipped"), conclusion: "skipped" },
    ],
  );
  assert.deepEqual(
    result.path.map((row) => row.gh.id),
    [1, 2, 4, 5, 6],
  );
  assert.equal(result.incomplete, false);
  assert.equal(result.running, 17);
});

test("a worker follows its exact plan when only builder events are available", () => {
  const result = analyze([
    { ...job("mine", 0, 5), kind: "planner", planId: "plan-one" },
    { ...job("other", 0, 9), kind: "planner", planId: "plan-two" },
    { ...job("package", 11, 15), groupId: "package", planId: "plan-one" },
  ]);
  assert.deepEqual(
    result.path.map((row) => row.id),
    ["mine", "package"],
  );
});

test("a fully cached plan skips workers and preserves an empty gap before reporting", () => {
  const result = analyze(
    [],
    [
      runner(1, 0, 9, "Plan package sets"),
      runner(2, 11, 13, "Combined build report"),
    ],
  );
  assert.deepEqual(
    result.path.map((row) => row.gh.id),
    [1, 2],
  );
  assert.equal(result.gap, 2);
});

test("unobserved or cyclic dependencies cannot invent earlier work", () => {
  const result = analyze([
    job("b", 1, 3, ["a"]),
    job("a", 3, 5, ["b", "missing"]),
  ]);
  assert.equal(result.incomplete, true);
  assert.deepEqual(
    result.path.map((row) => row.id),
    ["b", "a"],
  );
  const queued = analyze(
    [],
    [{ id: 1, name: "job", status: "queued", createdAt: 12000 }],
  );
  assert.equal(queued.running, 0);
  assert.equal(queued.queued, 38);
});

test("failure investigation links reported evidence once, walks blocked consumers and respects recoveries", () => {
  const gh = {
    ...runner(1, 0, 12),
    conclusion: "failure",
    steps: [{ number: 1, name: "Build", conclusion: "failure" }],
  };
  const jobs = [
    {
      ...job("libpq", 1, 10, [], "failed"),
      github: gh,
      failedPaths: ["a.drv"],
      failures: [{ kind: "root_failure", drvPath: "a.drv", name: "libpq" }],
    },
    job("pg", null, null, ["libpq"], "blocked"),
    job("caqti", null, null, ["libpq", "pg"], "blocked"),
    job("musl", 9, 12, ["libpq"]),
    job("later", null, null, ["musl"], "incomplete"),
    { ...job("retry", 2, 5, [], "failed"), key: "first" },
    job("retry", 7, 10),
    job("unconfirmed", 4, null, [], "stale"),
  ];
  const activities = ["failed", "success"].map((status, i) => ({
    jobKey: "libpq",
    drvPath: "retry.drv",
    kind: "build",
    status,
    startedAt: i,
  }));
  const failures = investigate({ jobs, githubJobs: [gh], activities });
  assert.equal(failures.length, 1);
  assert.deepEqual(
    failures[0].downstream.map((j) => j.id),
    ["pg", "caqti"],
  );
  assert.deepEqual(
    failures[0].packages.map((item) => item.name),
    ["libpq"],
  );
  assert.equal(failures[0].steps[0].name, "Build");
});

test("a post-build step failure or GitHub-only failure does not implicate any package", () => {
  const gh = {
    ...runner(1, 0, 20),
    conclusion: "timed_out",
    steps: [{ conclusion: "failure", name: "Publish" }],
  };
  const failures = investigate({
    jobs: [{ ...job("one", 0, 10), github: gh, failedPaths: ["old.drv"] }],
    githubJobs: [gh, { ...runner(2, 0, 30), conclusion: "startup_failure" }],
  });
  assert.equal(failures.length, 2);
  assert.equal(failures[0].reason, "Publish");
  assert.equal(failures[0].packages.length, 0);
  assert.equal(failures[1].job, null);
});

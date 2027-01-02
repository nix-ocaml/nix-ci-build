import { normalizedStatus, statusOf, timestamp } from "./model.js";
import { overallStatus } from "./workspaces.js";

const start = (run) =>
  timestamp(run.workflowStartedAt) ?? timestamp(run.startedAt);
const end = (run) =>
  timestamp(run.workflowFinishedAt) ?? timestamp(run.finishedAt);
const workflow = (run) => timestamp(run.workflowStartedAt) !== null;
const seconds = (ms) => (Number.isFinite(ms) ? ms / 1000 : null);
const successful = (run) => outcome(run) === "success";
const nonnegative = (value) =>
  Number.isFinite(value) && value >= 0 ? value : null;
const span = (a, b) =>
  Number.isFinite(a) && Number.isFinite(b) ? nonnegative(b - a) : null;

export function outcome(run) {
  return overallStatus(
    run,
    run.github
      ? normalizedStatus(
          run.github.conclusion ||
            (run.github.status === "completed" ? "unknown" : run.github.status),
        )
      : statusOf(run),
  );
}

function sameWorkflow(run, other) {
  if (!run.workflow || run.workflow !== other.workflow) return false;
  if (run.repositoryId && other.repositoryId)
    return String(run.repositoryId) === String(other.repositoryId);
  return (
    run.repository &&
    run.repository.toLowerCase() === other.repository?.toLowerCase()
  );
}

function sameRun(run, previous) {
  return run.githubRunId && run.githubRunId === previous.githubRunId;
}

function earlier(run, candidate) {
  if (run.id === candidate.id || !sameWorkflow(run, candidate)) return false;
  if (sameRun(run, candidate)) return candidate.runAttempt < run.runAttempt;
  const current = start(run) ?? seconds(run.github?.createdAt);
  return (
    current !== null && start(candidate) !== null && start(candidate) < current
  );
}

// Keep the picker and deep links on exactly the same authorized history.
function eligible(run, candidate) {
  return (
    candidate.id &&
    earlier(run, candidate) &&
    ["success", "failed", "cancelled"].includes(outcome(candidate)) &&
    wallTime(candidate) !== null
  );
}

function comparable(run, previous) {
  return successful(previous) && workflow(run) === workflow(previous);
}

export function priorRuns(run, runs) {
  return runs
    .filter((candidate) => eligible(run, candidate))
    .sort((a, b) => start(b) - start(a) || b.runAttempt - a.runAttempt);
}

const samePR = (run, previous) =>
  run.pullRequest && run.pullRequest === previous.pullRequest;
const sameBranch = (run, previous) =>
  run.branch &&
  run.branch === previous.branch &&
  (!run.pullRequest || !previous.pullRequest || samePR(run, previous));

export function primaryBranch(run, previous) {
  if (
    previous.pullRequest ||
    previous.github?.event?.startsWith("pull_request")
  )
    return false;
  return run.defaultBranch
    ? previous.branch === run.defaultBranch
    : ["main", "master"].includes(previous.branch);
}

export function selectBaseline(run, runs, requestedId) {
  if (!run) return null;
  if (requestedId)
    return (
      runs.find((item) => item.id === requestedId && eligible(run, item)) ||
      null
    );
  return automaticBaseline(run, priorRuns(run, runs));
}

export function automaticBaseline(run, prior) {
  const history = prior.filter((other) => comparable(run, other));
  return (
    history.find(
      (item) =>
        run.baseSha && !item.pullRequest && item.commitSha === run.baseSha,
    ) ||
    history.find((item) => sameRun(run, item)) ||
    history.find((item) => samePR(run, item)) ||
    history.find((item) => sameBranch(run, item)) ||
    history.find((item) => primaryBranch(run, item)) ||
    history[0] ||
    null
  );
}

function wallTime(run) {
  const first = start(run),
    last = end(run);
  if (first !== null && last !== null) return span(first, last);
  return nonnegative(
    workflow(run) ? run.workflowDurationSeconds : run.durationSeconds,
  );
}

export function summaryMetrics(run, firstRunner = run.firstRunnerStartedAt) {
  const wall = wallTime(run);
  const initial = workflow(run) ? span(start(run), firstRunner) : null;
  const wait =
    wall !== null && initial !== null && initial > wall ? null : initial;
  const execution = span(wait, wall);
  const total = nonnegative(run.planSummary?.total);
  const cached = nonnegative(run.planSummary?.cached);
  return {
    wall,
    wait,
    execution,
    total,
    cached: total !== null && cached <= total ? cached : null,
    uncached: span(cached, total),
  };
}

export function recentMedian(run, history) {
  const recent = history.filter((other) => comparable(run, other)).slice(0, 10);
  if (recent.length < 3) return null;
  const sample = recent.map((item) => summaryMetrics(item));
  function median(key) {
    const values = sample.map((item) => item[key]);
    if (values.some((value) => value === null)) return null;
    values.sort((a, b) => a - b);
    const middle = Math.floor(values.length / 2);
    return (values[middle] + values[values.length - 1 - middle]) / 2;
  }
  return {
    count: recent.length,
    wall: median("wall"),
    wait: median("wait"),
    execution: median("execution"),
    total: median("total"),
    cached: median("cached"),
    uncached: median("uncached"),
  };
}

// Measure elapsed time covered by a category, counting parallel intervals once.
// A missing endpoint prevents a partial sum from looking like an improvement.
function covered(intervals) {
  if (!intervals.length || intervals.some(([a, b]) => span(a, b) === null))
    return null;
  let last = -Infinity,
    total = 0;
  for (const [a, b] of intervals.sort((x, y) => x[0] - y[0])) {
    total += Math.max(0, b - Math.max(last, a));
    last = Math.max(b, last);
  }
  return total;
}

const planner = (job) => ["plan", "planner", "planning"].includes(job.kind);
const worker = (job) => ["package", "shared"].includes(job.kind);
const githubInterval = (row) => [
  seconds(row.startedAt),
  seconds(row.completedAt),
];
const invocationInterval = (row) => [row.startedAt, row.finishedAt];

export function detailMetrics({ run, jobs = [], githubJobs = [] }) {
  const invocations = jobs.filter(worker);
  const linked = new Map(
    jobs.filter((job) => job.github).map((job) => [job.github.id, job]),
  );
  const planning = [],
    setup = [],
    bootstrap = [],
    evaluation = [],
    workers = [];
  let firstRunner = null;
  for (const job of githubJobs) {
    if (job.conclusion === "skipped") continue;
    const started = seconds(job.startedAt);
    if (started !== null && (firstRunner === null || started < firstRunner))
      firstRunner = started;
    const invocation = linked.get(job.id);
    const steps = (job.steps || []).filter(
      (step) => step.conclusion !== "skipped",
    );
    if (
      (invocation && worker(invocation)) ||
      /(?:^| \/ )[\w.-]+-(?:darwin|linux) \/ (?:Packages|Prerequisites) \/ /.test(
        job.name,
      ) ||
      steps.some((step) => /import prerequisites and execute/i.test(step.name))
    )
      workers.push(githubInterval(job));
    if (
      !(invocation && planner(invocation)) &&
      !/plan package sets/i.test(job.name) &&
      !steps.some((step) =>
        /evaluate sets|build and sign the pinned builder/i.test(step.name),
      )
    )
      continue;
    planning.push(githubInterval(job));
    for (const step of steps) {
      if (/build and sign .*builder/i.test(step.name))
        bootstrap.push(githubInterval(step));
      else if (/evaluate sets|plan package sets/i.test(step.name))
        evaluation.push(githubInterval(step));
      else if (
        /^(?:set up job|resolve caller package sets|(?:run )?(?:actions\/checkout|cachix\/install-nix-action))/i.test(
          step.name,
        )
      )
        setup.push(githubInterval(step));
    }
  }
  return {
    ...summaryMetrics(run, firstRunner ?? run.firstRunnerStartedAt),
    planning: covered(planning),
    setup: covered(setup),
    bootstrap: covered(bootstrap),
    evaluation: covered(evaluation),
    workers: covered(workers),
    plannerWork: covered(jobs.filter(planner).map(invocationInterval)),
    workerWork: covered(invocations.map(invocationInterval)),
    workerSetup: covered(
      invocations
        .flatMap((job) => job.phases || [])
        .filter((phase) => phase.phase === "bootstrap")
        .map(invocationInterval),
    ),
  };
}

export function compareRuns(run, baseline, current, previous) {
  const sameClock = workflow(run) === workflow(baseline);
  const complete =
    successful(run) &&
    successful(baseline) &&
    sameClock &&
    current.wall !== null &&
    previous.wall !== null;
  const changes = {};
  for (const [key, value] of Object.entries(current)) {
    const before = previous[key];
    const count = ["cached", "uncached", "total"].includes(key);
    const delta =
      (sameClock || count) && Number.isFinite(value) && Number.isFinite(before)
        ? value - before
        : null;
    const percent =
      delta !== null && before > 0 ? (delta / before) * 100 : null;
    const regression = complete && !count && delta >= 10 && percent >= 10;
    changes[key] = { before, value, delta, percent, regression, count };
  }
  return {
    changes,
    complete,
    sameClock,
    observed: sameClock && !workflow(run),
  };
}

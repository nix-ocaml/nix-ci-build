import {
  intervalConcurrency,
  observedEnd,
  normalizedStatus,
  shortName,
} from "./model.js";

export const categories = {
  queue: ["Queue", "#d39a38"],
  setup: ["Setup", "#94a4bf"],
  tool: ["Builder", "#527cc4"],
  plan: ["Evaluate & plan", "#8060c7"],
  import: ["Fetch & import", "#2796a1"],
  build: ["Nix build", "#a26ac6"],
  publish: ["Publish", "#399e74"],
  failure: ["Failed", "#da5363"],
};

const seconds = (ms) => (Number.isFinite(ms) ? ms / 1000 : null);
const failed = (status) => normalizedStatus(status) === "failed";
const planner = (job) => ["planner", "plan", "planning"].includes(job?.kind);
const phases = {
  import_plan: ["import", "Import plan"],
  import_prerequisites: ["import", "Import prerequisites"],
  refresh_cache: ["plan", "Refresh cache"],
  build: ["build", "Build requests"],
  publish: ["publish", "Publish outputs"],
};

function category(step) {
  if (failed(step.conclusion)) return "failure";
  if (/build and sign|import the exact builder/i.test(step.name)) return "tool";
  if (/evaluate sets|plan package/i.test(step.name)) return "plan";
  if (/import prerequisites and execute/i.test(step.name)) return "build";
  if (/download-artifact|signed prerequisites/i.test(step.name))
    return "import";
  if (/upload-artifact|publish|preserve|save reports/i.test(step.name))
    return "publish";
  return "setup";
}

function label(job, gh) {
  if (job?.kind === "shared") return "Shared prerequisites";
  if (planner(job)) return "Plan package sets";
  if (job?.consumers?.length === 1) return job.consumers[0];
  return job?.name || job?.id || gh?.name?.split(" / ").at(-1) || "Job";
}

// GitHub dates are milliseconds. The collector's intervals are in seconds.
// Keep the original clocks and the two layers separate: runner time includes
// Nix work, so adding their durations together would overstate elapsed time.
export function pipelineTime(
  { run, jobs, githubJobs = [], activities = [] },
  now,
) {
  const linked = new Map(
    jobs.filter((job) => job.github).map((job) => [String(job.github.id), job]),
  );
  const runners = githubJobs
    .filter((gh) => gh.conclusion !== "skipped")
    .map((gh) => ({ gh, job: linked.get(String(gh.id)) }));
  const attached = new Set(runners.map((r) => r.job?.key));
  for (const job of jobs)
    if (!attached.has(job.key) && job.startedAt != null)
      runners.push({ job, gh: job.github });
  const work = new Map();
  for (const item of activities) {
    if (!["build", "download", "upload", "import"].includes(item.kind))
      continue;
    if (!work.has(item.jobKey)) work.set(item.jobKey, []);
    work.get(item.jobKey).push(item);
  }
  const planEnd = seconds(
    runners.find(({ job }) => planner(job))?.gh?.completedAt,
  );
  const rows = [];
  for (const { job, gh } of runners) {
    const queued = seconds(gh?.createdAt) ?? job?.queuedAt ?? null;
    const started = seconds(gh?.startedAt) ?? job?.startedAt ?? null;
    const start =
      queued == null ? started : Math.min(queued, started ?? Infinity);
    if (start == null) continue;
    const runnerEnd = gh
      ? (seconds(gh.completedAt) ??
        (gh.status === "completed" ? null : (run.finishedAt ?? now)))
      : observedEnd(job, now);
    const end = Math.max(
      start,
      runnerEnd ?? job?.finishedAt ?? started ?? start,
    );
    const segments = [],
      nix = [];
    function add(target, kind, name, from, to, level = 0) {
      if (!Number.isFinite(from) || !Number.isFinite(to) || from > to) return;
      target.push({ kind, name, start: from, end: to, level });
    }
    add(segments, "queue", "Queued for a runner", queued, started ?? end);
    for (const step of gh?.steps || []) {
      if (step.conclusion === "skipped") continue;
      const name = step.name
        .replace(/^Run /, "")
        .replace(/@[a-f0-9]{40}$/i, "");
      add(
        segments,
        category(step),
        name,
        seconds(step.startedAt),
        seconds(step.completedAt) ?? end,
      );
    }
    const jobEnd = job && Math.min(observedEnd(job, now) ?? end, end);
    if (job?.startedAt != null && planner(job))
      add(nix, "plan", "Evaluate & plan", job.startedAt, jobEnd);
    for (const phase of job?.phases || []) {
      const [kind, name] = Object.hasOwn(phases, phase.phase)
        ? phases[phase.phase]
        : ["setup", phase.name];
      add(
        nix,
        failed(phase.status) ? "failure" : kind,
        name,
        phase.startedAt,
        phase.finishedAt ?? jobEnd,
      );
    }
    for (const item of work.get(job?.key) || []) {
      const kind = {
        build: "build",
        import: "import",
        download: "import",
        upload: "publish",
      }[item.kind];
      add(
        nix,
        failed(item.status) ? "failure" : kind,
        shortName(item.name || item.drvPath) || categories[kind][0],
        item.startedAt,
        item.finishedAt ?? jobEnd,
        1,
      );
    }
    const handoffs = job?.handoffs?.flatMap((item) => item.outputs) || [];
    const system =
      job?.system ||
      gh?.name.match(/(?:^| \/ )([\w-]+-(?:linux|darwin)) \/ /)?.[1];
    const state = normalizedStatus(gh?.conclusion || gh?.status || job?.status);
    rows.push({
      id: gh ? "gh-" + gh.id : job.key,
      job,
      gh,
      label: label(job, gh),
      system,
      started,
      start,
      end,
      state,
      segments,
      nix,
      handoffs,
      afterPlan:
        job?.groupId && queued != null && planEnd != null && queued >= planEnd
          ? queued - planEnd
          : null,
    });
  }
  rows.sort((a, b) => a.start - b.start || a.end - b.end);
  const start = Math.min(
    run.workflowStartedAt ?? run.startedAt ?? Infinity,
    rows[0]?.start ?? Infinity,
  );
  const end = Math.max(
    run.workflowFinishedAt ?? run.finishedAt ?? 0,
    ...rows.map((row) => row.end),
  );
  return { start, end, rows, stats: runnerStats(rows) };
}

// Count each runner once, independent of its nested steps and Nix work.
export function runnerStats(rows) {
  return {
    running: intervalConcurrency(
      rows
        .filter((r) => r.started != null)
        .map((r) => ({ start: r.started, end: r.end })),
    ),
    queued: intervalConcurrency(
      rows.map((r) => ({ start: r.start, end: r.started ?? r.end })),
    ),
  };
}

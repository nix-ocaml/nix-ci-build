import { latestJobs, normalizedStatus, statusOf, shortName } from "./model.js";

const failed = (value) => normalizedStatus(value) === "failed";

function downstream(job, children) {
  const seen = new Set([job.id]);
  const affected = [];
  const queue = [job];
  for (const parent of queue) {
    for (const child of children.get(parent.id) || []) {
      if (seen.has(child.id)) continue;
      seen.add(child.id);
      // A successfully completed consumer breaks the failure chain.
      if (statusOf(child) === "success") continue;
      queue.push(child);
      affected.push(child);
    }
  }
  return affected;
}

function evidence(job, activities) {
  const byPath = new Map();
  function add(path, name, reason) {
    const key = path || name || reason;
    if (byPath.has(key) || byPath.size >= 50) return;
    byPath.set(key, { path, name: name || shortName(path) || reason, reason });
  }
  for (const item of job.failures || []) {
    const kind = item.kind.replaceAll("-", "_");
    add(
      item.drvPath,
      item.name,
      item.phase ||
        (kind === "evaluation_error"
          ? "Evaluation"
          : kind === "root_failure"
            ? "Root failure"
            : "Builder failure"),
    );
  }
  const latest = new Map();
  for (const item of activities) {
    if (item.jobKey !== job.key || !item.drvPath) continue;
    const key = item.kind + ":" + item.drvPath;
    const prev = latest.get(key);
    if (
      !prev ||
      (item.startedAt ?? item.finishedAt ?? 0) >=
        (prev.startedAt ?? prev.finishedAt ?? 0)
    )
      latest.set(key, item);
  }
  for (const item of latest.values())
    if (failed(item.status))
      add(item.drvPath, item.name, item.phase || item.kind);
  for (const path of job.failedPaths || []) add(path, null, "Failed package");
  return [...byPath.values()];
}

// Only identical store paths establish a shared failing derivation. Keep
// setup, evaluation and publishing failures with their original jobs.
export function groupFailures(failures) {
  const byPath = new Map();
  for (const failure of failures) {
    for (const entry of failure.packages) {
      if (!entry.path) continue;
      if (!byPath.has(entry.path))
        byPath.set(entry.path, { ...entry, jobs: [] });
      byPath.get(entry.path).jobs.push(failure);
    }
  }
  return [...byPath.values()].filter((group) => group.jobs.length > 1);
}

// Keep workflow failures outside the wrapped command visible. A stale or
// incomplete stream alone never establishes a failure or its cause.
export function investigate(payload, jobs = latestJobs(payload.jobs)) {
  const children = new Map();
  const linked = new Map();
  for (const job of jobs) {
    for (const need of job.needs) {
      if (!children.has(need)) children.set(need, []);
      children.get(need).push(job);
    }
    if (job.github) linked.set(String(job.github.id), job);
  }
  const results = [];
  function record(job, gh) {
    const builderFailed = job && statusOf(job) === "failed";
    const steps = (gh?.steps || []).filter((s) => failed(s.conclusion));
    const packages = builderFailed
      ? evidence(job, payload.activities || [])
      : [];
    const phase =
      builderFailed && job.phases?.findLast((p) => failed(p.status));
    results.push({
      key: job?.key || "gh-" + gh.id,
      name: job?.name || gh.name,
      job,
      gh,
      packages,
      steps,
      reason:
        packages[0]?.name ||
        phase?.name ||
        phase?.phase ||
        steps[0]?.name ||
        (builderFailed ? "Build command failed" : "GitHub job failed"),
      downstream: job ? downstream(job, children) : [],
      at:
        (steps[0]?.completedAt ?? gh?.completedAt) / 1000 ||
        job?.finishedAt ||
        Infinity,
    });
  }
  const runners = new Map(
    (payload.githubJobs || []).map((r) => [String(r.id), r]),
  );
  for (const job of jobs) {
    const gh = runners.get(String(job.github?.id)) || job.github;
    if (statusOf(job) === "failed" || failed(gh?.conclusion)) record(job, gh);
  }
  for (const [id, gh] of runners)
    if (!linked.has(id) && failed(gh.conclusion)) record(null, gh);
  return results.sort((a, b) => a.at - b.at);
}

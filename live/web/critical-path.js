import { latestJobs } from "./model.js";

// The GitHub jobs endpoint omits needs. Only reconstruct the barriers we
// know from nix-ci-build-action's build.yml and system.yml. Keep parallel
// calls (and unrelated CI jobs) isolated, even on the same runner platform.
function workflowEdges(rows, parents) {
  const plans = rows.filter((r) =>
    /(?:^| \/ )Plan package sets$/.test(r.gh?.name),
  );
  for (const plan of plans) {
    const prefix = plan.gh.name.slice(0, -"Plan package sets".length);
    const workers = [],
      reports = [];
    for (const row of rows) {
      if (!row.gh?.name?.startsWith(prefix)) continue;
      const name = row.gh.name.slice(prefix.length);
      if (name === "Combined build report") reports.push(row);
      const parts =
        /^(Cross-system inputs \/ )?([\w.-]+-(?:darwin|linux)) \/ (Builder$|Prerequisites \/ |Packages \/ )/.exec(
          name,
        );
      if (parts)
        workers.push({
          row,
          cross: !!parts[1],
          system: parts[2],
          role: parts[3].split(" ")[0],
        });
    }
    for (const worker of workers) {
      const edges = parents.get(worker.row);
      edges.add(plan);
      for (const other of workers) {
        if (worker.cross && !other.cross) edges.add(other.row);
        if (worker.cross !== other.cross || worker.system !== other.system)
          continue;
        if (worker.role !== "Builder" && other.role === "Builder")
          edges.add(other.row);
        // An independent package can run before the shared stage finishes.
        if (
          worker.role === "Packages" &&
          worker.row.job?.needs?.length &&
          other.role === "Prerequisites"
        )
          edges.add(other.row);
      }
    }
    for (const report of reports) {
      parents.get(report).add(plan);
      for (const { row } of workers) parents.get(report).add(row);
    }
  }
}

// Follow the last finishing prerequisite at each fork. Counting the union
// of these intervals keeps overlapping queue time and nested Nix steps from
// inflating the result. It is an observation, not a scheduling prediction.
export function criticalPath({ rows, start, end }) {
  const latest = latestJobs(rows.flatMap((row) => (row.job ? [row.job] : [])));
  const active = new Set(latest.map((job) => job.key));
  const candidates = rows.filter((row) => !row.job || active.has(row.job.key));
  const byId = new Map(
    candidates.filter((r) => r.job).map((r) => [r.job.id, r]),
  );
  const parents = new Map(candidates.map((r) => [r, new Set()]));
  const partial = new Set();
  const planners = new Map(
    candidates
      .filter(
        (r) =>
          r.job?.planId && ["plan", "planner", "planning"].includes(r.job.kind),
      )
      .map((r) => [r.job.planId, r]),
  );
  for (const row of candidates) {
    const planner = planners.get(row.job?.planId);
    if (planner && row.job.groupId && row !== planner)
      parents.get(row).add(planner);
    for (const id of row.job?.needs || []) {
      const parent = byId.get(id);
      if (!parent) partial.add(row);
      else parents.get(row).add(parent);
    }
  }
  workflowEdges(candidates, parents);
  const later = (a, b) =>
    !a || b.end > a.end || (a.end === b.end && b.start < a.start) ? b : a;
  const path = [],
    seen = new Set();
  let current = candidates.reduce(later, null);
  let incomplete = false;
  while (current) {
    seen.add(current);
    path.push(current);
    if (
      partial.has(current) ||
      ["stale", "unknown", "incomplete"].includes(current.state)
    )
      incomplete = true;
    let next = null;
    for (const parent of parents.get(current)) {
      if (seen.has(parent) || parent.end > (current.started ?? current.end)) {
        incomplete = true;
        continue;
      }
      next = later(next, parent);
    }
    current = next;
  }
  path.reverse();
  let previous = start,
    queued = 0,
    running = 0;
  for (const row of path) {
    const from = Math.max(previous, row.start);
    const began = Math.min(row.end, Math.max(from, row.started ?? row.end));
    queued += began - from;
    running += row.end - began;
    previous = row.end;
  }
  return {
    path,
    queued,
    running,
    gap: Math.max(0, end - start - running - queued),
    incomplete,
  };
}

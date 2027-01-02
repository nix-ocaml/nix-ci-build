import { shortName } from "./model.js";

// These are exact store-path sets. Even two inputs with the same name and
// system can be different derivations. Never pair them by stripping the hash.
function pathChanges(before, after) {
  if (!Array.isArray(before) || !Array.isArray(after)) return null;
  const previous = new Set(before);
  const current = new Set(after);
  const added = [...current].filter((path) => !previous.has(path)).sort();
  const removed = [...previous].filter((path) => !current.has(path)).sort();
  return { added, removed, unchanged: current.size - added.length };
}

export function diffDerivations(before, after) {
  if (!before?.drvPath || !after?.drvPath) return null;
  // Absence of the dictionary (e.g. activity-only runs) is not evidence
  // that all inputs were added or removed.
  const metadata = before.hasMetadata !== false && after.hasMetadata !== false;
  const timed =
    before.status === after.status &&
    ["built", "downloaded"].includes(after.status) &&
    [before.durationSeconds, after.durationSeconds].every(
      (value) => Number.isFinite(value) && value >= 0,
    );
  return {
    changed: before.drvPath !== after.drvPath,
    inputs: metadata
      ? pathChanges(before.dependencies, after.dependencies)
      : null,
    outputs: metadata ? pathChanges(before.outputs, after.outputs) : null,
    seconds: timed ? after.durationSeconds - before.durationSeconds : null,
  };
}

// History is newest first. Unknown and cached observations cannot prove
// that a build succeeded, so mark gaps in the observed failure interval.
export function failureRange(current, history = []) {
  if (current.package?.status !== "failed") return null;
  let first = current,
    gap = false;
  for (const entry of history) {
    const state = entry.package?.status;
    if (state === "built" || state === "success")
      return { first, lastSuccess: entry, gap };
    if (state === "failed") first = entry;
    else gap = true;
  }
  return { first, gap };
}

export function packageEvidence(item, diff) {
  const plan = item.uncachedAtPlanning
    ? item.missingOutputs?.length
      ? item.missingOutputs.length === 1
        ? "One requested output was missing from the planner’s cache."
        : `${item.missingOutputs.length} requested outputs were missing from the planner’s cache.`
      : "At least one requested output was missing from the planner’s cache."
    : item.cachedAtPlanning
      ? "The planner found every requested output for this package in cache."
      : null;
  if (plan && item.status === "uncached")
    return plan + " No worker outcome was reported.";
  if (
    plan &&
    item.status === "cached" &&
    item.cachedAtPlanning &&
    !item.evidence?.length
  )
    return plan + " The cache source is unknown.";
  return [plan, outcomeEvidence(item, diff)].filter(Boolean).join(" ");
}

function outcomeEvidence(item, diff) {
  const build = item.evidence?.includes("build");
  const download = item.evidence?.includes("download");
  if (item.status === "cached") {
    if (build)
      return "This package was reported as cached. Build activity was also observed.";
    return "This package was reported as cached. The cache source is unknown.";
  }
  if (item.status === "downloaded")
    return build
      ? "A download completed. Build activity was also observed."
      : "A download completed for this derivation.";
  if (item.status === "failed")
    return (
      "The worker reported a failure." +
      (download || build
        ? " Activity was observed, but cache reuse is unconfirmed."
        : "") +
      " Inspect the logs and compare the last successful revision."
    );
  if (item.status !== "built") {
    if (build || download) {
      const kind =
        build && download ? "Build and download" : build ? "Build" : "Download";
      return `${kind} activity was observed. Cache reuse is unconfirmed.`;
    }
    if (item.status === "success")
      return "A successful result was reported. How the output was obtained is unknown.";
    return "No package-level build or cache outcome was confirmed.";
  }

  const fact = download
    ? "A build completed. Download activity was also observed."
    : "A build completed.";
  const reason = [];
  if (diff?.changed) {
    if (diff.inputs?.added.length || diff.inputs?.removed.length) {
      const { added, removed } = diff.inputs;
      const sample = shortName(added[0] || removed[0]);
      reason.push(
        added.length === 1 &&
          removed.length === 1 &&
          sample &&
          sample.length <= 64 &&
          shortName(removed[0]) === sample
          ? `The only direct input that changed was ${sample}.`
          : sample && sample.length <= 64
            ? `Changes to direct inputs such as ${sample} can explain the new derivation.`
            : "Changed direct inputs can explain the new derivation.",
      );
    } else if (diff.inputs)
      reason.push(
        "The derivation changed with the same reported direct input paths. Selected outputs, sources or other build parameters may have changed.",
      );
    else
      reason.push(
        "The derivation changed. Direct input evidence is incomplete.",
      );
    if (diff.outputs?.added.length)
      reason.push("The new output paths differ from the baseline.");
  } else if (diff) {
    reason.push(
      "The derivation is unchanged. The runner may have lacked a usable substitute or been asked to rebuild.",
    );
  }
  if (!item.cachedAtPlanning && !item.uncachedAtPlanning)
    reason.push(
      "Cache lookup results are unavailable, so a miss cannot be confirmed.",
    );
  return [fact, ...reason].join(" ");
}

import { useMemo, useState } from "react";
import { Badge, Tabs } from "@radix-ui/themes";
import { ArrowUpRight, ChevronRight, GitCompare, Package } from "lucide-react";
import { SearchField, STATUS_LABEL, Status, ToolButton } from "./controls.jsx";
import DependencyGraph from "./dependency-graph.jsx";
import { DerivationLog } from "./log.jsx";
import { priorRuns } from "./comparison.js";
import { duration, number, shortName } from "./model.js";
import {
  diffDerivations,
  packageEvidence,
  failureRange,
} from "./package-model.js";

const packageStates = {
  built: ["Built", "green"],
  downloaded: ["Downloaded", "cyan"],
  cached: ["Cached", "blue"],
  uncached: ["Uncached at planning", "amber"],
  success: ["Succeeded", "gray"],
};
export function packageLabel(status) {
  return packageStates[status]?.[0] || STATUS_LABEL[status] || status;
}
export function PackageStatus({ item }) {
  const state = packageStates[item.status];
  return state ? (
    <Badge size="1" color={state[1]}>
      {item.cachedAtPlanning && item.status === "cached"
        ? "Cached at planning"
        : state[0]}
    </Badge>
  ) : (
    <Status state={item.status} />
  );
}

export function pathId(path) {
  return path.split("/").at(-1).split("-")[0].slice(0, 9);
}

function runLabel(run) {
  const id = run.runNumber || run.githubRunId;
  return `${id ? "#" + id : run.id}${run.runAttempt > 1 ? " · attempt " + run.runAttempt : ""}`;
}

function matchLabel(entry) {
  if (!entry.package) {
    if (entry.pending) return "Indexing…";
    if (entry.unavailable) return "Unavailable";
    if (entry.match === "ambiguous") return "Multiple matches";
    return "No match";
  }
  return {
    path: "Same derivation",
    identity: "Matched by package set and attribute",
    name: "Matched by name",
    attribute: "Matched by attribute",
  }[entry.match];
}

function PathList({ paths, visit, sign, inputs, consumers = false }) {
  const [limit, setLimit] = useState(8);
  const [query, setQuery] = useState("");
  const lookup = useMemo(
    () => inputs && new Map(inputs.map((item) => [item.drvPath, item])),
    [inputs],
  );
  const matches = useMemo(() => {
    if (!query || paths.length <= 12) return paths;
    const lower = query.toLowerCase();
    return paths.filter((path) => path.toLowerCase().includes(lower));
  }, [paths, query]);
  return (
    <div className="pkg-paths">
      {paths.length > 12 && (
        <SearchField
          label="Filter store paths"
          placeholder="Filter paths…"
          value={query}
          onChange={(event) => setQuery(event.target.value)}
        />
      )}
      {matches.slice(0, limit).map((path) => {
        const input = lookup?.get(path);
        const linked = visit && (!inputs || input);
        const content = (
          <>
            {sign && <strong aria-hidden="true">{sign}</strong>}
            {(consumers || input) && !sign ? (
              <span className="pkg-name">
                <strong>{input?.name || shortName(path)}</strong>
                <code>
                  {[input?.system, pathId(path)].filter(Boolean).join(" · ")}
                </code>
              </span>
            ) : (
              <code>{path}</code>
            )}
            {input && !sign && <PackageStatus item={input} />}
            {linked && <ChevronRight size={12} aria-hidden="true" />}
          </>
        );
        return linked ? (
          <button
            className="pkg-path"
            title={path}
            key={path}
            onClick={() => visit(path)}
          >
            {content}
          </button>
        ) : (
          <div className="pkg-path" key={path}>
            {content}
          </div>
        );
      })}
      {!matches.length && <p>No paths match.</p>}
      {matches.length > limit && (
        <ToolButton
          label={`Show more · ${number(matches.length - limit)} remaining`}
          onClick={() => setLimit(limit + 25)}
        />
      )}
    </div>
  );
}

function Dependencies({ item, select }) {
  const {
    dependencies,
    reverseDependencies,
    reverseDependencyCount,
    inputs,
    outputs,
  } = item;
  return (
    <>
      <h3>
        Reverse dependencies{" "}
        <span className="count-badge">
          {number(reverseDependencyCount ?? reverseDependencies.length)}
        </span>
      </h3>
      {reverseDependencies.length ? (
        <>
          <p>Packages that directly depend on this derivation.</p>
          <PathList paths={reverseDependencies} visit={select} consumers />
          {reverseDependencyCount > reverseDependencies.length && (
            <p>
              Showing the first {number(reverseDependencies.length)} recorded
              consumers.
            </p>
          )}
        </>
      ) : (
        <p>No direct consumers were reported.</p>
      )}
      <h3>
        Dependencies{" "}
        <span className="count-badge">{number(dependencies?.length)}</span>
      </h3>
      {dependencies?.length ? (
        <PathList paths={dependencies} visit={select} inputs={inputs} />
      ) : (
        <p>
          {dependencies
            ? "No direct inputs were reported."
            : "Direct input paths are unavailable."}
        </p>
      )}
      <h3>
        Output paths{" "}
        <span className="count-badge">{number(outputs?.length)}</span>
      </h3>
      {outputs?.length ? (
        <PathList paths={outputs} />
      ) : (
        <p>No output paths were reported.</p>
      )}
    </>
  );
}

function PathDiff({ label, changes, select, openPrevious, before, after }) {
  if (!changes)
    return <p>{label} could not be compared. A path list is missing.</p>;
  const { added, removed, unchanged } = changes;
  if (!added.length && !removed.length)
    return (
      <p>
        {label} · {number(unchanged)} unchanged
      </p>
    );
  return (
    <details className="pkg-diff" open>
      <summary>
        {label}
        <span className="pkg-added">+{number(added.length)} added</span>
        <span className="pkg-removed">−{number(removed.length)} removed</span>
        {unchanged > 0 && <span>{number(unchanged)} unchanged</span>}
      </summary>
      {removed.length > 0 && (
        <div className="pkg-removed">
          <PathList
            paths={removed}
            visit={openPrevious}
            inputs={before}
            sign="−"
          />
        </div>
      )}
      {added.length > 0 && (
        <div className="pkg-added">
          <PathList paths={added} visit={select} inputs={after} sign="+" />
        </div>
      )}
    </details>
  );
}

function comparisonNotice(data, entry, invalid) {
  if (invalid)
    return "The selected baseline is unavailable. Choose another run or use the automatic baseline.";
  if (!entry) {
    if (data.pending) return "Looking for a matching package…";
    if (data.unavailable) return "No match in the available package records.";
    return "No matching package was found in recent runs.";
  }
  if (entry.pending) return "The baseline is being indexed.";
  if (entry.unavailable) return "The baseline package records are unavailable.";
  if (entry.match === "ambiguous")
    return "Multiple packages match in the baseline. A unique comparison is unavailable.";
  return "No matching package was reported in the baseline.";
}

function DerivationDiff({
  data,
  entry,
  diff,
  invalid,
  explicit,
  navigate,
  select,
  open,
}) {
  const earlier = entry?.package;
  const reset = () => navigate({ baseline: null });
  return (
    <>
      <div className="pkg-line">
        <h3>{entry ? `Baseline ${runLabel(entry.run)}` : "Baseline"}</h3>
        <ToolButton
          label={
            <>
              <GitCompare size={12} /> Change baseline
            </>
          }
          onClick={() => navigate({ tab: "compare" })}
        />
        {explicit && <ToolButton label="Use automatic" onClick={reset} />}
      </div>
      {!diff ? (
        <p>{comparisonNotice(data, entry, invalid)}</p>
      ) : (
        <>
          <div className="pkg-line">
            <PackageStatus item={earlier} />
            <span>{earlier.system || "Unknown system"}</span>
            <span>{matchLabel(entry)}</span>
            {Number.isFinite(earlier.durationSeconds) && (
              <span>{duration(earlier.durationSeconds)}</span>
            )}
            {diff.seconds !== null && (
              <span>
                {diff.seconds === 0
                  ? "Same duration"
                  : `${duration(Math.abs(diff.seconds))} ${diff.seconds > 0 ? "slower" : "faster"} now`}
              </span>
            )}
          </div>
          <button
            className="pkg-path"
            onClick={() => open(entry.run, earlier.drvPath)}
          >
            <code>{earlier.drvPath}</code>
            <ArrowUpRight size={12} aria-hidden="true" />
          </button>
          <h3>
            {diff.changed ? "Derivation path changed" : "Same derivation path"}
          </h3>
          <PathDiff
            label="Direct inputs"
            changes={diff.inputs}
            select={select}
            openPrevious={(path) => open(entry.run, path)}
            before={earlier.inputs}
            after={data.package.inputs}
          />
          <PathDiff label="Outputs" changes={diff.outputs} />
        </>
      )}
    </>
  );
}

function PackageHistory({ data, run, runs, baseline, compare, open }) {
  const choices = new Set(priorRuns(run, runs).map((entry) => entry.id));
  return (
    <>
      <h3>Previous workflow runs</h3>
      {!data.history.length && <p>No earlier workflow runs are available.</p>}
      {data.history.map((entry) => {
        const { run, package: item } = entry;
        const active = run.id === baseline?.run.id;
        const eligible = choices.has(run.id);
        const date = run.startedAt
          ? new Date(run.startedAt * 1000).toLocaleDateString()
          : null;
        return (
          <div className="pkg-history" key={run.id}>
            <button
              className="pkg-name"
              disabled={!item}
              title={item?.drvPath || run.title}
              onClick={() => open(run, item.drvPath)}
            >
              <strong>
                {[runLabel(run), run.branch, date].filter(Boolean).join(" · ")}
              </strong>
              <code>
                {[
                  run.commitSha?.slice(0, 8),
                  item && pathId(item.drvPath),
                  matchLabel(entry),
                ]
                  .filter(Boolean)
                  .join(" · ")}
              </code>
            </button>
            {item && (
              <>
                <PackageStatus item={item} />
                <code>{duration(item.durationSeconds)}</code>
                <ToolButton
                  label={active ? "Baseline" : "Compare"}
                  aria-label={`Compare with ${runLabel(run)}`}
                  active={active}
                  title={
                    !eligible
                      ? "Only completed runs with timing data can be selected."
                      : undefined
                  }
                  disabled={!eligible}
                  onClick={() => compare(run.id)}
                />
              </>
            )}
          </div>
        );
      })}
      {data.historyTruncated && (
        <p>Showing the last {data.history.length} runs of this workflow.</p>
      )}
    </>
  );
}

export default function PackageDetail({
  data,
  route,
  payload,
  paused,
  runs,
  invalidBaseline,
  explicit,
  navigate,
  select,
}) {
  const [localTab, setLocalTab] = useState("diff");
  const tab = route.graph ? "graph" : localTab;
  function setTab(next, change) {
    if (next !== "graph") setLocalTab(next);
    if (route.graph || next === "graph" || change)
      navigate({ graph: next === "graph" ? "inputs" : null, ...change });
  }
  const item = data.package;
  const entry = invalidBaseline ? null : data.baseline;
  const diff = useMemo(
    () => diffDerivations(entry?.package, item),
    [entry, item],
  );
  const range = failureRange({ run: payload.run, package: item }, data.history);
  const comparable =
    range?.lastSuccess &&
    priorRuns(payload.run, runs).some(
      (other) => other.id === range.lastSuccess.run.id,
    );
  const job = payload.jobs.find((job) => job.key === item.jobKey);
  const open = (run, path) =>
    navigate({
      runId: run.id,
      tab: "packages",
      jobKey: null,
      baseline: null,
      package: path,
      packageStatus: null,
      packageSystem: null,
      packageQuery: null,
    });
  const byName = (name) =>
    navigate({
      package: null,
      packageStatus: null,
      packageSystem: null,
      packageQuery: name,
    });

  return (
    <>
      <div className="pkg-identity">
        <div className="pkg-line">
          <Package size={16} aria-hidden="true" />
          <h2>{item.name}</h2>
          <PackageStatus item={item} />
        </div>
        <div className="pkg-line">
          <code>{item.system || "Unknown system"}</code>
          {Number.isFinite(item.durationSeconds) && (
            <span>{duration(item.durationSeconds)} observed</span>
          )}
          <ToolButton
            label="Find on all systems"
            onClick={() => byName(item.name)}
          />
          {job && (
            <ToolButton
              label={
                <>
                  {job.name} <ArrowUpRight size={12} />
                </>
              }
              onClick={() => navigate({ tab: "activity", jobKey: job.key })}
            />
          )}
        </div>
        <code className="pkg-store">{item.drvPath}</code>
        {item.attributes?.length > 0 && (
          <details>
            <summary>Attributes · {number(item.attributes.length)}</summary>
            {(item.identities?.length
              ? item.identities
              : item.attributes.map((attr) => ({ attr }))
            ).map(({ set, attr: attribute, outputs }, i) => (
              <button
                className="pkg-path"
                key={i}
                onClick={() => byName(attribute || set)}
              >
                <code>
                  {set && (attribute ? set + "." : set)}
                  {attribute}
                  {outputs?.length ? "^" + outputs.join(",") : ""}
                </code>
                <ChevronRight size={12} />
              </button>
            ))}
          </details>
        )}
      </div>
      <section className="pkg-evidence">
        <h3>
          {item.status === "built"
            ? "Why did this build?"
            : "Build and cache evidence"}
        </h3>
        <p>{packageEvidence(item, diff)}</p>
        {range && (
          <>
            <div className="pkg-line">
              {[
                ["First observed failure", range.first],
                ["Last observed success", range.lastSuccess],
              ].map(
                ([label, observation]) =>
                  observation && (
                    <ToolButton
                      key={label}
                      label={
                        label +
                        " · " +
                        (observation.run.commitSha?.slice(0, 8) ||
                          runLabel(observation.run))
                      }
                      onClick={() =>
                        observation.run.id === payload.run.id
                          ? setTab("logs")
                          : open(observation.run, observation.package.drvPath)
                      }
                    />
                  ),
              )}
              {range.lastSuccess && (
                <ToolButton
                  label="Compare with success"
                  disabled={!comparable}
                  title={
                    comparable
                      ? undefined
                      : "Only completed runs with timing data can be selected."
                  }
                  onClick={() => {
                    setTab("diff", { baseline: range.lastSuccess.run.id });
                  }}
                />
              )}
            </div>
            <p>
              Based on {data.history.length} earlier workflow runs.
              {range.gap && " Some runs lack a confirmed outcome."}
              {!range.lastSuccess &&
                " No earlier success was observed in this window."}
            </p>
          </>
        )}
        {item.missingOutputs?.length > 0 && (
          <details>
            <summary>
              Outputs missing at planning · {item.missingOutputs.length}
            </summary>
            <PathList paths={item.missingOutputs} />
          </details>
        )}
      </section>
      <Tabs.Root value={tab} onValueChange={setTab}>
        <Tabs.List size="1" aria-label="Package views">
          <Tabs.Trigger value="diff">Derivation diff</Tabs.Trigger>
          <Tabs.Trigger value="graph">Graph</Tabs.Trigger>
          <Tabs.Trigger value="dependencies">Dependencies</Tabs.Trigger>
          <Tabs.Trigger value="history">Package history</Tabs.Trigger>
          <Tabs.Trigger value="logs">Logs</Tabs.Trigger>
        </Tabs.List>
        <Tabs.Content value={tab} className="pkg-content">
          {tab === "diff" && (
            <DerivationDiff
              data={data}
              entry={entry}
              diff={diff}
              invalid={invalidBaseline}
              explicit={explicit}
              navigate={navigate}
              select={select}
              open={open}
            />
          )}
          {tab === "graph" && (
            <DependencyGraph
              route={route}
              navigate={navigate}
              revision={[data.graphRevision, entry?.graphRevision].join(":")}
              payload={payload}
              item={item}
              baseline={entry}
              select={select}
              open={open}
              paused={paused}
            />
          )}
          {tab === "logs" && (
            <DerivationLog
              runId={payload.run.id}
              drvPath={item.drvPath}
              baselineId={entry?.run.id}
              baselinePath={entry?.package?.drvPath}
              paused={paused}
              live={payload.run.telemetryStatus === "receiving"}
            />
          )}
          {tab === "dependencies" && (
            <Dependencies item={item} select={select} />
          )}
          {tab === "history" && (
            <PackageHistory
              data={data}
              run={payload.run}
              runs={runs}
              baseline={entry}
              compare={(id) => {
                setTab("diff", { baseline: id });
              }}
              open={open}
            />
          )}
        </Tabs.Content>
      </Tabs.Root>
    </>
  );
}

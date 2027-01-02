import { useEffect, useMemo, useState } from "react";
import { ArrowRight, ArrowRightLeft, TrendingUp } from "lucide-react";
import { Choice, STATUS_LABEL, ToolButton } from "./controls.jsx";
import { duration, number } from "./model.js";
import { runPath } from "../run-links.mjs";
import {
  compareRuns,
  detailMetrics,
  outcome,
  primaryBranch,
  priorRuns,
  recentMedian,
  automaticBaseline,
  summaryMetrics,
} from "./comparison.js";
import { fetchBaseline } from "./comparison-data.js";
import "./comparison.css";

const clocks = {
  wall: "Wall time",
  wait: "Initial wait",
  execution: "Execution",
};
const phases = {
  planning: "Plan job",
  setup: "Planner setup",
  bootstrap: "Builder bootstrap",
  evaluation: "Evaluation",
  workers: "Worker jobs",
  plannerWork: "Planner invocation",
  workerWork: "Worker invocations",
  workerSetup: "Worker bootstrap",
};
const roots = {
  total: "Requested roots",
  cached: "Cached roots",
  uncached: "Uncached roots",
};
const runName = (run) => {
  const id = run.runNumber || run.githubRunId;
  return (
    (id ? "#" + id : run.id) +
    (run.runAttempt > 1 ? " · attempt " + run.runAttempt : "")
  );
};
const optionLabel = (run, prefix = "") => (
  <span className="comparison-option">
    {prefix}
    {[
      runName(run),
      run.pullRequest && "PR #" + run.pullRequest,
      run.branch?.slice(0, 42),
      run.commitSha?.slice(0, 8),
      STATUS_LABEL[outcome(run)],
    ]
      .filter(Boolean)
      .join(" · ")}
  </span>
);
const signed = (value, format = duration) =>
  value == null
    ? "—"
    : value === 0
      ? "No change"
      : (value > 0 ? "+" : "−") + format(Math.abs(value));

export function ComparisonBrief({ payload: { run }, baseline, navigate }) {
  if (!baseline) return null;
  const { changes, complete } = compareRuns(
    run,
    baseline,
    summaryMetrics(run),
    summaryMetrics(baseline),
  );
  return (
    <button
      className="comparison-brief"
      onClick={() => navigate({ tab: "compare" })}
    >
      <ArrowRightLeft size={15} aria-hidden="true" />
      <strong>Compare with {runName(baseline)}</strong>
      {complete ? (
        Object.entries(clocks).map(([key, label]) => {
          const row = changes[key];
          return (
            row.delta !== null && (
              <span key={key}>
                {label}{" "}
                <b className={tone(row, complete)}>{signed(row.delta)}</b>
              </span>
            )
          );
        })
      ) : (
        <span>
          Baseline wall time <b>{duration(changes.wall.before)}</b>
        </span>
      )}
      <ArrowRight size={15} aria-hidden="true" />
    </button>
  );
}

function tone({ delta, regression, count }, complete) {
  if (count || !complete) return "";
  if (regression) return "comparison-slower";
  if (delta < 0) return "comparison-faster";
  return "";
}

function Overview({ changes, complete, sameClock, observed }) {
  const { wall, wait, execution, total, uncached } = changes;
  const highlights = [
    "evaluation",
    "bootstrap",
    "setup",
    "workers",
    "workerWork",
    "workerSetup",
  ]
    .filter(
      (key) =>
        changes[key]?.regression &&
        (key !== "workerWork" || !changes.workers?.regression),
    )
    .sort((a, b) => changes[b].delta - changes[a].delta);
  const split = wait.delta !== null && execution.delta !== null;
  return (
    <div className="comparison-overview">
      <div>
        <h3>
          {!complete || wall.delta === null
            ? "Run timings"
            : wall.delta === 0
              ? "Wall time was unchanged"
              : "Wall time " +
                (wall.delta < 0 ? "fell" : "rose") +
                " by " +
                duration(Math.abs(wall.delta))}
        </h3>
        {!sameClock ? (
          <p>
            Only one run has a GitHub workflow clock. Timing changes need
            matching sources.
          </p>
        ) : !complete ? (
          <p>Regression checks need two successful runs with final timings.</p>
        ) : observed ? (
          <p>Wall time covers observed builder invocations only.</p>
        ) : (
          split && (
            <p>
              Initial wait <strong>{signed(wait.delta)}</strong> · Execution{" "}
              <strong>{signed(execution.delta)}</strong>
            </p>
          )
        )}
        {highlights.length > 0 && (
          <p className="comparison-slower">
            Possible regressions ·{" "}
            {highlights
              .slice(0, 3)
              .map((key) => phases[key] + " " + signed(changes[key].delta))
              .join(" · ")}
          </p>
        )}
        {total.value > 0 &&
        total.delta === 0 &&
        uncached.before === 0 &&
        uncached.value === 0 ? (
          <p>Both plans had all {number(total.value)} roots cached.</p>
        ) : uncached.delta ? (
          <p>
            {number(Math.abs(uncached.delta))}{" "}
            {uncached.delta > 0 ? "more" : "fewer"} uncached roots at planning.
          </p>
        ) : null}
      </div>
      {split && (
        <div className="comparison-chart">
          {["before", "value"].map((key, i) => {
            const scale = Math.max(wall.value, wall.before, 1);
            return (
              <div key={key}>
                <span>{i ? "Current" : "Baseline"}</span>
                <div className="comparison-track" aria-hidden="true">
                  <i style={{ width: (100 * wait[key]) / scale + "%" }} />
                  <i style={{ width: (100 * execution[key]) / scale + "%" }} />
                </div>
                <b>{duration(wall[key])}</b>
              </div>
            );
          })}
          <div className="comparison-key">
            <i />
            Initial wait <i />
            Execution
          </div>
        </div>
      )}
    </div>
  );
}

function Metrics({ changes, complete, median, loading }) {
  return (
    <div className="comparison-scroll">
      <table aria-label="Timing and cache changes">
        <thead>
          <tr>
            <th>Measure</th>
            <th>Baseline</th>
            <th>Current</th>
            <th>Change</th>
            {median && <th>Median · {median.count} runs</th>}
          </tr>
        </thead>
        {[clocks, phases, roots].map((group, index) => (
          <tbody key={index}>
            {Object.entries(group).map(([key, label]) => {
              const row = changes[key];
              if (
                !row ||
                (group !== clocks && row.before == null && row.value == null)
              )
                return null;
              const format = row.count ? number : duration;
              return (
                <tr key={key}>
                  <th scope="row">{label}</th>
                  <td>
                    {loading && group === phases ? "…" : format(row.before)}
                  </td>
                  <td>{format(row.value)}</td>
                  <td className={tone(row, complete)}>
                    {row.regression && (
                      <TrendingUp aria-label="Possible regression" size={13} />
                    )}
                    {signed(row.delta, format)}
                    {!!row.delta && row.percent !== null && !row.count && (
                      <small>
                        {" "}
                        ({row.percent > 0 ? "+" : ""}
                        {row.percent.toFixed(1)}%)
                      </small>
                    )}
                  </td>
                  {median && <td>{format(median[key])}</td>}
                </tr>
              );
            })}
          </tbody>
        ))}
      </table>
    </div>
  );
}

function Report({ payload, baseline, paused, median }) {
  const [detail, setDetail] = useState(null);
  const current = useMemo(() => detailMetrics(payload), [payload]);
  useEffect(() => {
    if (paused || detail) return;
    const controller = new AbortController();
    const { signal } = controller;
    fetchBaseline(baseline.id, signal).then(
      (data) => {
        if (!signal.aborted) setDetail(data);
      },
      () => {
        if (!signal.aborted) setDetail({ error: true });
      },
    );
    return () => controller.abort();
  }, [paused, detail, baseline.id]);
  if (detail?.unavailable)
    return (
      <p className="comparison-note" role="status">
        This baseline is no longer available. Choose another run.
      </p>
    );
  const comparison = compareRuns(
    payload.run,
    baseline,
    current,
    detail?.metrics || summaryMetrics(baseline),
  );
  return (
    <>
      <Overview {...comparison} />
      {(detail?.error || detail?.tooLarge || !detail) && (
        <div className="comparison-note" role="status">
          {detail?.tooLarge ? (
            "Showing the baseline summary. The full report exceeds 32 MiB."
          ) : detail?.error ? (
            <>
              Couldn’t load baseline jobs.{" "}
              <ToolButton label="Retry" onClick={() => setDetail(null)} />
            </>
          ) : paused ? (
            "Resume live updates to load baseline jobs."
          ) : (
            "Loading baseline jobs…"
          )}
        </div>
      )}
      <Metrics {...comparison} median={median} loading={!detail && !paused} />
      <div className="comparison-note">
        <p>
          Initial wait ends when the first runner starts. Execution includes
          later waits and reporting. Overlapping intervals count once within a
          row. Rows can overlap.
        </p>
        <p>
          Arrows flag increases of at least 10 seconds and 10% on successful
          runs. A dash means a measurement is unavailable.
        </p>
        {median && (
          <p>
            Medians use the last {median.count} successful runs of this workflow
            with the same timing source.
          </p>
        )}
      </div>
    </>
  );
}

export function ComparisonHeader({
  title,
  run,
  history,
  baseline,
  route,
  navigate,
}) {
  const auto = useMemo(() => automaticBaseline(run, history), [run, history]);
  const branch = history.find(
    (item) => primaryBranch(run, item) && outcome(item) === "success",
  );
  const requested = route.baseline;
  const options = useMemo(
    () => [
      {
        value: "auto",
        label: auto ? optionLabel(auto, "Automatic · ") : "Automatic",
      },
      ...(!baseline && requested
        ? [{ value: "missing", label: "Unavailable run" }]
        : []),
      ...history.map((item) => ({ value: item.id, label: optionLabel(item) })),
    ],
    [auto, history, baseline, requested],
  );
  return (
    <header>
      <h2>{title}</h2>
      {!!history.length && (
        <Choice
          label="Baseline run"
          options={options}
          value={requested ? baseline?.id || "missing" : "auto"}
          onChange={(id) => navigate({ baseline: id === "auto" ? "" : id })}
        />
      )}
      {branch && branch.id !== baseline?.id && (
        <ToolButton
          label={"Use " + branch.branch}
          onClick={() => navigate({ baseline: branch.id })}
        />
      )}
      {baseline && (
        <a href={runPath(baseline.id)}>
          Open baseline <ArrowRight size={13} aria-hidden="true" />
        </a>
      )}
    </header>
  );
}

export default function Comparison({
  payload,
  runs,
  baseline,
  route,
  navigate,
  paused,
}) {
  const { run } = payload;
  const history = useMemo(() => priorRuns(run, runs), [run, runs]);
  const requested = route.baseline;
  return (
    <section className="comparison" aria-label="Run comparison">
      <ComparisonHeader
        title="Compare runs"
        run={run}
        history={history}
        baseline={baseline}
        route={route}
        navigate={navigate}
      />
      {baseline ? (
        <Report
          key={JSON.stringify([run.id, baseline.id, baseline.updatedAt])}
          payload={payload}
          baseline={baseline}
          paused={paused}
          median={recentMedian(run, history)}
        />
      ) : (
        <p className="comparison-note" role="status">
          {requested
            ? "The selected baseline is unavailable for this workflow."
            : !history.length
              ? "No earlier completed runs of this workflow are available in this repository."
              : "No earlier success has comparable timings. Select a completed run to inspect its measurements."}
        </p>
      )}
    </section>
  );
}

import React, { useEffect, useMemo, useRef, useState } from "react";
import { duration, safeUrl, shortName } from "./model.js";
import { clampWindow, timeTicks } from "./timeline-math.js";
import { criticalPath } from "./critical-path.js";
import { ToolButton } from "./controls.jsx";
import { categories, pipelineTime, runnerStats } from "./pipeline-time.js";
import TimelineOverview from "./timeline-overview.jsx";
import "./pipeline-time.css";

const jobSeries = [
  { key: "running", label: "Running jobs", color: "#58a9d1" },
  { key: "queued", label: "Queued jobs", color: categories.queue[1] },
];

const color = (kind) => categories[kind][1];
const range = (row) => duration(row.end - row.start);
const badge = (kind) => <i style={{ background: color(kind) }} />;
const clamp = (n) => Math.max(0, Math.min(1, n));
const percent = (n) => `${100 * n}%`;
const position = (e) => {
  const box = e.currentTarget.getBoundingClientRect();
  return clamp((e.clientX - box.left) / box.width);
};

function Breakdown({ row, inspect, focus }) {
  const { job, gh, handoffs, segments, nix } = row;
  const steps = [...segments, ...nix.filter((item) => !item.level)].sort(
    (a, b) => a.start - b.start,
  );
  return (
    <div className="pt-detail">
      <div className="pt-detail-head">
        <strong>{gh?.name || job.name}</strong>
        <span>{row.state}</span>
        {job?.source && (
          <span>
            {job.source === "artifact" ? "Saved report" : "Live stream"}
          </span>
        )}
        {row.afterPlan != null && (
          <span>Created {duration(row.afterPlan)} after planning</span>
        )}
        <div className="pt-actions">
          <button onClick={() => focus(row)}>Fit job</button>
          {job?.invocationId &&
            !["planner", "plan", "planning"].includes(job.kind) && (
              <button onClick={() => inspect(job)}>Package activity →</button>
            )}
          {safeUrl(gh?.url) && (
            <a target="_blank" rel="noreferrer" href={safeUrl(gh.url)}>
              GitHub job ↗
            </a>
          )}
        </div>
      </div>
      {handoffs.length > 0 && (
        <div className="pt-imports">
          <strong>Reused from prerequisites</strong>
          {handoffs.map((path) => (
            <code key={path} title={path}>
              {shortName(path)}
            </code>
          ))}
        </div>
      )}
      {job?.statusReason && <p>{job.statusReason}</p>}
      <div className="pt-steps">
        {steps.map((step, i) => (
          <div key={i} className={step.kind === "failure" ? "pt-failed" : ""}>
            {badge(step.kind)}
            <span title={step.name}>{step.name}</span>
            <b>{range(step)}</b>
          </div>
        ))}
      </div>
    </div>
  );
}

function PathSummary({
  analysis,
  live,
  onlyPath,
  togglePath,
  select,
  expanded,
}) {
  const { path, queued, running, gap, incomplete } = analysis;
  const single = path.length === 1;
  return (
    <div className="pt-path">
      <div className="pt-path-head">
        <strong>
          {single
            ? live
              ? "Latest active job"
              : "Last job"
            : live
              ? "Critical path so far"
              : "Critical path"}
        </strong>
        <span>
          {duration(running)} running · {duration(queued)} queued
          {gap > 0 && !single && <> · {duration(gap)} outside jobs</>}
        </span>
        {incomplete && <span>Partial evidence</span>}
        <details>
          <summary>How it’s calculated</summary>
          <p>
            Starting with the last job to finish, we follow the prerequisite
            that finished latest at each fork. The path uses declared
            dependencies and the reusable workflow’s scheduling rules.
            Overlapping waits count once. Parallel work and nested Nix steps add
            no extra time.
            {single && " No earlier dependency is confirmed for this job."}
            {incomplete &&
              " Some intervals or dependencies are missing or inconsistent."}
          </p>
        </details>
        <ToolButton
          label="Only show path"
          active={onlyPath}
          onClick={() => togglePath(!onlyPath)}
        />
      </div>
      <div className="pt-chain">
        {path.map((row, i) => (
          <React.Fragment key={row.id}>
            {i > 0 && <span aria-hidden="true">→</span>}
            <button
              aria-pressed={expanded === row.id}
              onClick={() => select(row)}
              title={row.gh?.name || row.label}
            >
              <i className={`pt-status pt-${row.state}`} />
              <span>{row.label}</span>
              <b>{range(row)}</b>
            </button>
          </React.Fragment>
        ))}
      </div>
    </div>
  );
}

export default function PipelineTime({
  payload,
  now,
  inspect,
  onlyPath,
  togglePath,
}) {
  const all = useMemo(() => pipelineTime(payload, now), [payload, now]);
  const analysis = useMemo(() => criticalPath(all), [all]);
  const model = useMemo(
    () =>
      onlyPath
        ? { ...all, rows: analysis.path, stats: runnerStats(analysis.path) }
        : all,
    [all, analysis, onlyPath],
  );
  const { start, end, rows } = model;
  const [zoom, setZoom] = useState(null);
  const [expanded, expand] = useState(null);
  const [hover, setHover] = useState(null);
  const [drag, setDrag] = useState(null);
  const labels = useRef(new Map());
  const axis = useRef(null);
  const tracks = useRef(null);
  const [width, setWidth] = useState(600);
  const visible = rows.length > 0 && end > start;
  useEffect(() => {
    if (!visible) return;
    const observer = new ResizeObserver(([entry]) =>
      setWidth(entry.contentRect.width),
    );
    observer.observe(axis.current);
    return () => observer.disconnect();
  }, [visible]);
  if (!visible) return null;
  const [from, to] = zoom ? clampWindow(...zoom, start, end) : [start, end];
  const setWindow = (left, right) => {
    const [a, b] = clampWindow(left, right, start, end);
    // A full window follows the clock as new jobs arrive.
    setZoom(a <= start && b >= end ? null : [a, b]);
    setHover(null);
  };
  const at = (time) => clamp((time - from) / (to - from));
  const offset = (x) => from + x * (to - from);
  const ticks = timeTicks(from, to, start, width).filter(
    (tick) => (1 - at(tick.time)) * width >= tick.label.length * 7 + 6,
  );
  const grid = ticks.map((tick) => (
    <i
      key={tick.time}
      className="pt-line"
      style={{ left: percent(at(tick.time)) }}
    />
  ));
  const reused = rows.reduce((a, row) => a + row.handoffs.length, 0);
  const imported = rows.reduce(
    (a, row) => a + (row.job?.importedPaths?.length || 0),
    0,
  );
  const showReuse = imported > 0;
  const focus = (row) => {
    const padding = Math.max(0.2, (row.end - row.start) / 16);
    setWindow(row.start - padding, row.end + padding);
  };
  const close = () => {
    setZoom(null);
    setHover(null);
    setDrag(null);
  };
  const place = (item) => ({
    left: percent(at(item.start)),
    width: percent(at(item.end) - at(item.start)),
  });
  function bar(item, i) {
    if (
      item.end < from ||
      item.start > to ||
      (item.end === item.start && item.kind !== "failure")
    )
      return null;
    return (
      <i
        className={item.kind === "failure" ? "pt-bar pt-error" : "pt-bar"}
        key={i}
        style={{ ...place(item), background: color(item.kind) }}
      />
    );
  }
  function select(e, row) {
    const x = position(e),
      time = offset(x);
    const current = (item) => item.start <= time && time <= item.end;
    const item = row.nix.findLast(current) || row.segments.findLast(current);
    setHover({ id: row.id, x, item });
    if (drag) setDrag({ ...drag, x });
  }
  function release(e, row) {
    if (!drag) return;
    const x = position(e);
    if (Math.abs(drag.from - x) * width > 5) {
      setWindow(offset(Math.min(x, drag.from)), offset(Math.max(x, drag.from)));
    } else if (e.detail <= 1)
      expand((current) => (current === row.id ? null : row.id));
    setDrag(null);
    setHover(null);
  }
  return (
    <section className="pt" aria-label="Workflow timeline">
      <div className="pt-head">
        <strong>Workflow timeline</strong>
        <span>
          {rows.length} {rows.length === 1 ? "job" : "jobs"} ·{" "}
          {duration(end - start)}
        </span>
        {showReuse && (
          <span className="pt-summary">
            {imported} path imports · {reused} from other workers
          </span>
        )}
        <div className="pt-zoom">
          <span inert={!!zoom}>Drag to zoom · Select a job for details</span>
          <div className="pt-actions" inert={!zoom}>
            <span>Drag to zoom · Double-click to reset</span>
            <button onClick={close}>Reset zoom</button>
          </div>
        </div>
      </div>
      {(all.rows.length > 1 || onlyPath) && (
        <PathSummary
          analysis={analysis}
          live={payload.run.finishedAt == null}
          onlyPath={onlyPath}
          togglePath={togglePath}
          expanded={expanded}
          select={(row) => {
            const open = expanded !== row.id;
            expand(open ? row.id : null);
            if (open) {
              if (row.end < from || row.start > to) focus(row);
              labels.current.get(row.id)?.scrollIntoView({ block: "nearest" });
            }
          }}
        />
      )}
      <TimelineOverview
        compact
        label="Workflow overview and time window"
        model={model}
        series={jobSeries}
        view={{ from, to }}
        setWindow={setWindow}
        tracks={tracks}
      />
      <div className="pt-legend">
        {Object.entries(categories)
          .filter(
            ([k]) => k !== "failure" || rows.some((r) => r.state === "failed"),
          )
          .map(([key, [name]]) => (
            <span key={key}>
              {badge(key)}
              {name}
            </span>
          ))}
      </div>
      <div
        ref={tracks}
        className="pt-scroll"
        onMouseLeave={() => !drag && setHover(null)}
      >
        <div className="pt-row pt-axis" onDoubleClick={close}>
          <span>Job</span>
          <div ref={axis} className="pt-track">
            {ticks.map((tick) => (
              <span key={tick.time} style={{ left: percent(at(tick.time)) }}>
                {tick.label}
              </span>
            ))}
          </div>
          <span>Elapsed</span>
        </div>
        {rows.map((row) => {
          const open = expanded === row.id;
          const over = row.id === hover?.id;
          const dim = row.start > to || row.end < from;
          const base = row.state === "failed" ? "pt-failed" : "";
          return (
            <React.Fragment key={row.id}>
              <div
                className={`pt-row ${open ? "pt-open" : ""} ${dim ? "pt-dim" : ""} ${base}`}
              >
                <button
                  className="pt-label"
                  ref={(node) => {
                    labels.current.set(row.id, node);
                    return () => labels.current.delete(row.id);
                  }}
                  aria-expanded={open}
                  onMouseEnter={() => setHover(null)}
                  onClick={() => expand(open ? null : row.id)}
                  title={row.gh?.name || row.label}
                >
                  <span aria-hidden="true">{open ? "▾" : "▸"}</span>
                  <i
                    className={`pt-status pt-${row.state}`}
                    title={row.state}
                  />
                  <span>{row.label}</span>
                  {row.system && (
                    <small>{row.system.replace(/-linux$/, "")}</small>
                  )}
                </button>
                <div
                  className="pt-track"
                  onDoubleClick={close}
                  onPointerDown={(e) => {
                    if (e.button !== 0) return;
                    e.currentTarget.setPointerCapture(e.pointerId);
                    const x = position(e);
                    setDrag({ from: x, x });
                  }}
                  onPointerMove={(e) => select(e, row)}
                  onPointerUp={(e) => release(e, row)}
                  onPointerLeave={() => !drag && setHover(null)}
                  onPointerCancel={() => setDrag(null)}
                >
                  {grid}
                  {!dim && (
                    <>
                      <div className="pt-runner" style={place(row)} />
                      <div className="pt-parts">{row.segments.map(bar)}</div>
                      <div className="pt-nix">{row.nix.map(bar)}</div>
                    </>
                  )}
                  {drag ? (
                    <div
                      className="pt-drag"
                      style={{
                        left: percent(Math.min(drag.from, drag.x)),
                        width: percent(Math.abs(drag.from - drag.x)),
                      }}
                    />
                  ) : (
                    hover && (
                      <span
                        className="pt-marker"
                        style={{ left: percent(hover.x) }}
                      />
                    )
                  )}
                  {over && !drag && hover.item && (
                    <div
                      className="pt-tip"
                      style={
                        hover.x < 0.5
                          ? { left: percent(hover.x) }
                          : { right: percent(1 - hover.x) }
                      }
                    >
                      {badge(hover.item.kind)} {hover.item.name} ·{" "}
                      {range(hover.item)}
                    </div>
                  )}
                </div>
                <span className="pt-duration">{range(row)}</span>
              </div>
              {open && <Breakdown row={row} inspect={inspect} focus={focus} />}
            </React.Fragment>
          );
        })}
      </div>
    </section>
  );
}

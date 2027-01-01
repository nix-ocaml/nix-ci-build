import { memo } from "react";
import { concurrencyAt, formatTime } from "./timeline-math.js";

const day = new Intl.DateTimeFormat("en-US", {
  weekday: "short",
  month: "short",
  day: "2-digit",
  timeZone: "UTC",
});
const height = (value, peak) => (peak ? (88 * value) / peak : 0);

// Start a separate area after each idle gap. SVG closes the fill along the
// baseline without drawing a line through the gap. Never round event times
// to pixels: the stroke keeps even a subpixel burst visible.
function stepPath(steps, start, end, peak) {
  if (!peak || end <= start) return "";
  const y = (value) => 100 - height(value, peak);
  let value = concurrencyAt(steps, start);
  let path = value ? `M0 100V${y(value)}` : "";
  for (const step of steps) {
    if (step.time >= end) break;
    if (step.time <= start || step.value === value) continue;
    const x = (1000 * (step.time - start)) / (end - start);
    path += value ? `H${x}` : `M${x} 100`;
    value = step.value;
    path += `V${y(value)}`;
  }
  return value ? path + "H1000V100" : path;
}

export const ConcurrencyChart = memo(function ConcurrencyChart({
  series,
  model,
  peak,
}) {
  const description = series
    .map(({ label, key }) => `${label} (peak ${model.stats[key].peak})`)
    .join(", ");
  return (
    <svg
      viewBox="0 0 1000 100"
      preserveAspectRatio="none"
      role="img"
      aria-label={`Concurrency over time. ${description}`}
    >
      {[33, 66].map((y) => (
        <line
          key={y}
          x1="0"
          x2="1000"
          y1={y}
          y2={y}
          className="overview-gridline"
        />
      ))}
      {series.map(({ key, color }) => (
        <path
          key={key}
          className="overview-area"
          d={stepPath(model.stats[key].steps, model.start, model.end, peak)}
          fill={color}
          stroke={color}
          vectorEffect="non-scaling-stroke"
        />
      ))}
    </svg>
  );
});

// The readout is independent of the brush, so it never intercepts a drag.
export function OverviewReadout({
  id,
  series,
  model,
  width,
  peak,
  edge,
  time,
}) {
  const x = ((time - model.start) / (model.end - model.start)) * width;
  const left = x > width / 2;
  const readings = series.map(({ key, label, color }) => ({
    key,
    label,
    color,
    value: concurrencyAt(model.stats[key].steps, time),
  }));
  const highest = Math.max(...readings.map(({ value }) => value));
  const stamp = new Date(Math.round(time * 1000));
  const iso = stamp.toISOString();
  const clock = iso.slice(11, 23);
  const elapsed = formatTime(time - model.start, 0.001);
  return (
    <div
      id={id}
      className="overview-readout"
      role="tooltip"
      style={{
        "--cursor": `${x}px`,
        "--plot-width": `${width}px`,
      }}
    >
      {!edge && (
        <>
          <div className="overview-shadow" />
          {readings.map(
            ({ key, color, value }) =>
              value > 0 && (
                <i
                  key={key}
                  className="overview-point"
                  style={{
                    bottom: `${height(value, peak)}%`,
                    background: color,
                  }}
                />
              ),
          )}
          <div
            className={`overview-callout${left ? " to-left" : ""}`}
            style={{ bottom: `${height(highest, peak)}%` }}
          >
            {readings.map(({ key, label, color, value }) => (
              <div key={key} className="overview-reading">
                <span style={{ "--series": color }}>{label}</span>
                <b>{value}</b>
              </div>
            ))}
          </div>
        </>
      )}
      <div className="overview-time">
        <span>
          {edge ? edge + " " : "+"}
          {elapsed}
        </span>
        <time dateTime={iso}>
          {clock} {width > 540 && day.format(stamp).replace(",", "") + " "}UTC
        </time>
      </div>
    </div>
  );
}

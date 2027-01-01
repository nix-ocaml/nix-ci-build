import { memo } from "react";
import { formatTime } from "./timeline-math.js";

const day = new Intl.DateTimeFormat("en-US", {
  weekday: "short",
  month: "short",
  day: "2-digit",
  timeZone: "UTC",
});
const height = (value, peak) => (value ? Math.max(3, (88 * value) / peak) : 0);

export const Histogram = memo(function Histogram({
  buckets,
  series,
  model,
  width,
}) {
  const span = model.end - model.start;
  const peak = Math.max(...series.map(({ key }) => model.stats[key].peak));
  const description = series
    .map(({ label, key }) => `${label} (peak ${model.stats[key].peak})`)
    .join(", ");
  return (
    <svg
      viewBox={`0 0 ${width} 100`}
      preserveAspectRatio="none"
      role="img"
      aria-label={`Peak concurrency by interval. ${description}`}
    >
      {[33, 66].map((y) => (
        <line
          key={y}
          x1="0"
          x2={width}
          y1={y}
          y2={y}
          className="overview-gridline"
        />
      ))}
      {buckets.map(({ from, to, peaks }, index) => {
        const left = ((from - model.start) * width) / span;
        const size = ((to - from) * width) / span;
        const visible = series
          .map(({ key, color }, i) => ({ key, color, value: peaks[i] }))
          .filter(({ value }) => value > 0);
        if (!visible.length) return null;
        // Concurrent series sit side by side. Their peaks can occur at
        // different instants, so stacking them would invent a higher peak.
        const gap = Math.min(2, size * 0.2);
        const column = (size - gap) / visible.length;
        return visible.map(({ key, color, value }, i) => {
          const h = height(value, peak);
          return (
            <rect
              key={`${index}-${key}`}
              fill={color}
              x={left + gap / 2 + i * column}
              width={column}
              y={100 - h}
              height={h}
            />
          );
        });
      })}
    </svg>
  );
});

// The readout is independent of the brush, so it never intercepts a drag.
export function OverviewReadout({
  id,
  series,
  model,
  width,
  bucket,
  edge,
  time,
}) {
  const span = model.end - model.start;
  const interval = bucket && bucket.to - bucket.from;
  const x = ((time + (interval || 0) / 2 - model.start) / span) * width;
  const left = x > width / 2;
  const scale = Math.max(...series.map(({ key }) => model.stats[key].peak));
  const peak = bucket && Math.max(...bucket.peaks);
  const stamp = new Date(Math.round(time * 1000));
  const iso = stamp.toISOString();
  const clock = iso.slice(11, !bucket || interval < 1 ? 23 : 19);
  const elapsed = formatTime(time - model.start, interval || 0.001);
  const size = bucket
    ? formatTime(interval, Number.isInteger(interval) ? 1 : 0.001)
    : edge;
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
      {bucket && (
        <>
          <div
            className="overview-shadow"
            style={{
              left: `${((bucket.from - model.start) * 100) / span}%`,
              width: `${(interval * 100) / span}%`,
            }}
          />
          <div
            className={`overview-callout${left ? " to-left" : ""}`}
            style={{ bottom: `${height(peak, scale)}%` }}
          >
            {series.map(
              ({ key, label, color }, i) =>
                (bucket.peaks[i] > 0 || !peak) && (
                  <div key={key} className="overview-reading">
                    <span style={{ "--series": color }}>{label}</span>
                    <b>{bucket.peaks[i]}</b>
                  </div>
                ),
            )}
          </div>
        </>
      )}
      <div className="overview-time">
        <span>{size}</span>
        <time dateTime={iso}>
          {width > 245 && <>+{elapsed} · </>}
          {clock} {width > 540 && day.format(stamp).replace(",", "") + " "}UTC
        </time>
      </div>
    </div>
  );
}

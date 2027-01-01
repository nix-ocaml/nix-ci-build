import React, {
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { Button, Text } from "@radix-ui/themes";
import {
  clampWindow,
  concurrencyBuckets,
  panWindow,
  minimumSpan,
  formatTime,
  timeTicks,
} from "./timeline-math.js";
import { Histogram, OverviewReadout } from "./overview-histogram.jsx";
import "./timeline-overview.css";

const clamp = (value, low, high) => Math.max(low, Math.min(high, value));
const activitySeries = [
  { key: "builds", label: "Builds", color: "#9d72c6" },
  { key: "downloads", label: "Downloads", color: "#4a9fad" },
];

export default function TimelineOverview({
  model,
  view,
  setWindow,
  tracks,
  series = activitySeries,
  label = "Run overview and time window",
  compact = false,
}) {
  const gestureHelp = useId();
  const keyboardHelp = useId();
  const tooltipId = useId();
  const plot = useRef(null);
  const gesture = useRef(null);
  const frame = useRef(null);
  const pending = useRef(null);
  const update = useRef(setWindow);
  update.current = setWindow;
  const [plotWidth, setPlotWidth] = useState(800);
  const [dragging, setDragging] = useState(false);
  const [inspection, inspect] = useState(null);
  const start = model.start;
  const end = model.end;
  const extent = Math.max(0, end - start);
  const minimum = Math.min(extent, minimumSpan(start, end));
  const [from, to] = clampWindow(view.from, view.to, start, end);
  const current = useRef([from, to]);
  current.current = [from, to];
  const span = to - from;
  const full = !extent || span >= extent - minimum / 2;
  const percent = (time) => (extent ? ((time - start) / extent) * 100 : 0);
  const peak = Math.max(...series.map(({ key }) => model.stats[key].peak));
  const { step, buckets } = useMemo(
    () =>
      concurrencyBuckets(
        start,
        end,
        plotWidth,
        series.map(({ key }) => model.stats[key].steps),
      ),
    [start, end, plotWidth, model, series],
  );
  const edge = inspection === "start" || inspection === "end";
  // Keep the shadow under a stationary pointer as a live run grows.
  const offset =
    inspection === "window"
      ? (from + to) / 2 - start
      : typeof inspection === "number"
        ? inspection * extent
        : null;
  const bucket =
    offset !== null
      ? buckets[Math.min(buckets.length - 1, Math.floor(offset / step))]
      : null;
  const ticks = useMemo(
    () => timeTicks(start, end, start, plotWidth),
    [start, end, plotWidth],
  );
  // Project the hovered interval onto the zoomed rows without rendering
  // the full workflow or waterfall again for each pointer movement.
  useLayoutEffect(() => {
    const target = tracks?.current;
    if (!target || !bucket) return;
    const left = Math.max(from, bucket.from);
    const right = Math.min(to, bucket.to);
    if (left >= right) return;
    target.style.setProperty(
      "--overview-left",
      `${(100 * (left - from)) / span}%`,
    );
    target.style.setProperty(
      "--overview-width",
      `${(100 * (right - left)) / span}%`,
    );
    return () => {
      target.style.removeProperty("--overview-left");
      target.style.removeProperty("--overview-width");
    };
  }, [tracks, bucket, from, to, span]);
  const precision = Math.max(0.001, span / 100);
  const rangeLabel = `${formatTime(from - start, precision)} → ${formatTime(to - start, precision)}`;

  useLayoutEffect(() => {
    const element = plot.current;
    if (!element) return;
    const measure = () => setPlotWidth(element.clientWidth || 800);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  function cancelFrame() {
    if (frame.current !== null) cancelAnimationFrame(frame.current);
    frame.current = null;
    pending.current = null;
  }
  function queue(next) {
    pending.current = next;
    if (frame.current !== null) return;
    frame.current = requestAnimationFrame(() => {
      frame.current = null;
      const next = pending.current;
      pending.current = null;
      if (next && gesture.current) update.current(...next);
    });
  }
  function cancelGesture() {
    const active = gesture.current;
    inspect(null);
    gesture.current = null;
    cancelFrame();
    setDragging(false);
    if (active) update.current(...active.original);
  }
  useEffect(() => {
    const escape = (event) => {
      if (event.key !== "Escape") return;
      inspect(null);
      if (gesture.current) {
        event.preventDefault();
        event.stopPropagation();
        cancelGesture();
      }
    };
    document.addEventListener("keydown", escape, true);
    return () => {
      document.removeEventListener("keydown", escape, true);
      gesture.current = null;
      cancelFrame();
    };
  }, []);

  function fractionAt(clientX, rect) {
    return clamp((clientX - rect.left) / Math.max(1, rect.width), 0, 1);
  }
  function timeAt(clientX, rect) {
    return start + fractionAt(clientX, rect) * extent;
  }
  function gestureWindow(active, clientX) {
    const time = timeAt(clientX, active.rect);
    const [a, b] = active.original;
    const delta = ((clientX - active.x) / active.rect.width) * extent;
    if (active.mode === "start")
      return [clamp(a + delta, start, b - minimum), b];
    if (active.mode === "end") return [a, clamp(b + delta, a + minimum, end)];
    if (active.mode === "pan") return panWindow(a, b, delta, start, end);
    return clampWindow(active.anchor, time, start, end, minimum);
  }
  function pointerDown(event) {
    if (event.button !== 0 || !extent || gesture.current) return;
    inspect(null);
    const rect = plot.current.getBoundingClientRect();
    const anchor = timeAt(event.clientX, rect);
    const edge = event.target.closest("[data-overview-edge]")?.dataset
      .overviewEdge;
    const inside = anchor >= from && anchor <= to;
    const mode =
      edge ||
      (event.shiftKey || (inside && full)
        ? "select"
        : inside
          ? "pan"
          : "outside");
    gesture.current = {
      pointerId: event.pointerId,
      x: event.clientX,
      rect,
      anchor,
      mode,
      original: [...current.current],
      moved: false,
    };
    event.target.closest("[role=slider]")?.focus({ preventScroll: true });
    plot.current.setPointerCapture(event.pointerId);
    event.preventDefault();
  }
  function pointerMove(event) {
    const active = gesture.current;
    if (!active) {
      if (event.pointerType !== "touch" && !event.buttons) {
        const handle = event.target.closest("[data-overview-edge]");
        inspect(
          handle?.dataset.overviewEdge ||
            fractionAt(event.clientX, plot.current.getBoundingClientRect()),
        );
      }
      return;
    }
    if (active.pointerId !== event.pointerId) return;
    if (!active.moved && Math.abs(event.clientX - active.x) < 4) return;
    active.moved = true;
    setDragging(true);
    if (active.mode === "start" || active.mode === "end") inspect(active.mode);
    queue(gestureWindow(active, event.clientX));
  }
  function pointerUp(event) {
    const active = gesture.current;
    if (!active || active.pointerId !== event.pointerId) return;
    const next = active.moved
      ? gestureWindow(active, event.clientX)
      : active.mode === "outside"
        ? panWindow(
            ...active.original,
            active.anchor - (active.original[0] + active.original[1]) / 2,
            start,
            end,
          )
        : null;
    gesture.current = null;
    cancelFrame();
    setDragging(false);
    inspect(
      !next && event.pointerType === "touch"
        ? active.mode === "start" || active.mode === "end"
          ? active.mode
          : fractionAt(active.x, active.rect)
        : null,
    );
    if (next) update.current(...next);
    if (plot.current.hasPointerCapture(event.pointerId))
      plot.current.releasePointerCapture(event.pointerId);
  }
  function reset() {
    inspect(null);
    gesture.current = null;
    cancelFrame();
    setDragging(false);
    update.current(start, end);
  }
  function keyboard(event, edge) {
    if (!extent) return;
    const directions = {
      ArrowLeft: -1,
      ArrowDown: -1,
      ArrowRight: 1,
      ArrowUp: 1,
      PageUp: -10,
      PageDown: 10,
    };
    const direction = directions[event.key];
    if (!direction && !["Home", "End"].includes(event.key)) return;
    event.preventDefault();
    event.stopPropagation();
    inspect(edge || "window");
    const step = extent * (event.shiftKey ? 0.001 : 0.01);
    let next;
    if (edge === "start") {
      const position =
        event.key === "Home"
          ? start
          : event.key === "End"
            ? to - minimum
            : from + direction * step;
      next = [clamp(position, start, to - minimum), to];
    } else if (edge === "end") {
      const position =
        event.key === "Home"
          ? from + minimum
          : event.key === "End"
            ? end
            : to + direction * step;
      next = [from, clamp(position, from + minimum, end)];
    } else {
      const delta =
        event.key === "Home"
          ? start - from
          : event.key === "End"
            ? end - to
            : direction * step;
      next = panWindow(from, to, delta, start, end);
    }
    update.current(...next);
  }

  const range = (
    <output className="overview-range-value">
      {rangeLabel}
      {!full && <span> · {formatTime(span, precision)} window</span>}
    </output>
  );
  return (
    <section
      className={compact ? "timeline-overview compact" : "timeline-overview"}
      aria-label={label}
    >
      <div className="overview-heading">
        {!compact && (
          <Text as="span" size="1" weight="bold">
            Overview
          </Text>
        )}
        <div className="overview-legend" aria-label="Observed concurrency">
          {series.map(({ key, color, label }) => (
            <span key={key}>
              <i style={{ background: color }} />
              {label}
            </span>
          ))}
          <span className="overview-peak">
            {peak
              ? `Peak per ${formatTime(step)}`
              : compact
                ? "No timed jobs"
                : "No timed builds or downloads"}
          </span>
        </div>
        {compact ? (
          range
        ) : (
          <Button size="1" onClick={reset}>
            Full run
          </Button>
        )}
      </div>
      <div className="overview-range">
        <div
          ref={plot}
          className={`overview-plot${full ? " is-full" : ""}${dragging ? " is-dragging" : ""}`}
          data-testid="overview-plot"
          onFocus={(event) => {
            if (event.target.matches(":focus-visible"))
              inspect(event.target.dataset.overviewEdge || "window");
          }}
          onBlur={() => inspect(null)}
          onPointerLeave={(event) => {
            if (!gesture.current && event.pointerType !== "touch")
              inspect(null);
          }}
          onPointerDown={pointerDown}
          onPointerMove={pointerMove}
          onPointerUp={pointerUp}
          onPointerCancel={cancelGesture}
          onLostPointerCapture={() => {
            if (gesture.current) cancelGesture();
          }}
          onDoubleClick={(event) => {
            event.preventDefault();
            reset();
          }}
        >
          <Histogram
            model={model}
            series={series}
            buckets={buckets}
            width={plotWidth}
          />
          <div
            className="overview-shade overview-shade-start"
            style={{ width: `${percent(from)}%` }}
          />
          <div
            className="overview-shade overview-shade-end"
            style={{ width: `${extent ? 100 - percent(to) : 0}%` }}
          />
          <div
            className="overview-brush"
            style={{
              left: `${percent(from)}%`,
              width: `${extent ? (span / extent) * 100 : 100}%`,
            }}
          >
            <div
              className="overview-window"
              data-testid="overview-window"
              role="slider"
              tabIndex={extent ? 0 : -1}
              aria-label="Time window position"
              aria-orientation="horizontal"
              aria-valuemin={0}
              aria-valuemax={Math.max(0, extent - span)}
              aria-valuenow={from - start}
              aria-valuetext={`${rangeLabel}, ${formatTime(span, precision)} wide`}
              aria-describedby={`${gestureHelp} ${keyboardHelp}${bucket ? " " + tooltipId : ""}`}
              onKeyDown={(event) => keyboard(event)}
            />
            <div
              className="overview-handle overview-handle-start"
              data-overview-edge="start"
              role="slider"
              tabIndex={extent ? 0 : -1}
              aria-label="Time window start"
              aria-orientation="horizontal"
              aria-valuemin={0}
              aria-valuemax={Math.max(0, to - start - minimum)}
              aria-valuenow={from - start}
              aria-valuetext={`${formatTime(from - start, precision)} into run`}
              aria-describedby={
                inspection === "start"
                  ? `${keyboardHelp} ${tooltipId}`
                  : keyboardHelp
              }
              onKeyDown={(event) => keyboard(event, "start")}
            >
              <span aria-hidden="true" />
            </div>
            <div
              className="overview-handle overview-handle-end"
              data-overview-edge="end"
              role="slider"
              tabIndex={extent ? 0 : -1}
              aria-label="Time window end"
              aria-orientation="horizontal"
              aria-valuemin={Math.min(extent, from - start + minimum)}
              aria-valuemax={extent}
              aria-valuenow={to - start}
              aria-valuetext={`${formatTime(to - start, precision)} into run`}
              aria-describedby={
                inspection === "end"
                  ? `${keyboardHelp} ${tooltipId}`
                  : keyboardHelp
              }
              onKeyDown={(event) => keyboard(event, "end")}
            >
              <span aria-hidden="true" />
            </div>
          </div>
          {extent > 0 && (bucket || edge) && (
            <OverviewReadout
              id={tooltipId}
              series={series}
              model={model}
              width={plotWidth}
              bucket={bucket}
              edge={inspection === "start" ? "From" : "To"}
              time={bucket?.from ?? (inspection === "start" ? from : to)}
            />
          )}
        </div>
        <div className="overview-scale" aria-hidden="true">
          {ticks.map((tick) => (
            <span key={tick.time} style={{ left: `${percent(tick.time)}%` }}>
              {tick.label}
            </span>
          ))}
        </div>
      </div>
      {!compact && (
        <div className="overview-footer">
          {range}
          <Text as="span" size="1" color="gray">
            Double-click to reset
          </Text>
        </div>
      )}
      <span className="overview-sr-only" id={gestureHelp}>
        Drag the window to pan. Drag a handle to adjust its boundary. Shift-drag
        to select a new range. Click outside the window to recenter it.
        Double-click to reset the full run.
      </span>
      <span className="overview-sr-only" id={keyboardHelp}>
        Arrow keys adjust one percent of the run. Hold Shift for a finer
        adjustment. Home and End move to the allowed bounds. Escape cancels a
        drag.
      </span>
    </section>
  );
}

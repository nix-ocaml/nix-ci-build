import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { ArrowDownToLine, ChevronLeft, ChevronRight } from "lucide-react";
import { SearchField, ToolButton } from "./controls.jsx";
import { json } from "./data.jsx";
import { number } from "./model.js";
import {
  diffLimit,
  joinPage,
  logDiff,
  logLines,
  logUrl,
  visibleLog,
} from "./log.js";
import "./log.css";

function useLog(runId, path, job, live = false, paused = false) {
  const [result, setResult] = useState(null);
  const actions = useRef(null);
  const key = runId && path ? logUrl(runId, path, job) : null;
  // One reader per invocation. Explicit paging cancels an in-flight poll.
  // Neither a late response nor a stale timer can overwrite a newer window.
  useEffect(() => {
    if (!key) return;
    let log,
      timer,
      controller,
      active = false,
      pending = null,
      finishRead = false;
    async function load(direction = "after") {
      clearTimeout(timer);
      controller?.abort();
      controller = new AbortController();
      const { signal } = controller;
      pending = direction;
      let advanced = false;
      if (direction !== "after") setResult({ key, log, loading: true });
      try {
        const read = async (mode) =>
          (await json(logUrl(runId, path, job, log, mode), signal)).log;
        let page = await read(direction);
        if (signal.aborted) return;
        if (log && page && log.id !== page.id && direction !== "latest") {
          // Rotation invalidates both cursors, even if the new file happens
          // to be at least as long as the old one.
          page = await read("latest");
          if (signal.aborted) return;
          direction = "latest";
        }
        advanced =
          direction === "after" &&
          page &&
          page.end > (log?.end ?? 0) &&
          page.end < page.total;
        log = joinPage(log, page, direction, active || advanced);
        setResult({ key, log });
      } catch (error) {
        if (signal.aborted) return;
        if ([401, 403, 404].includes(error.status)) {
          log = null;
          active = false;
          finishRead = false;
        }
        setResult({ key, log, error: error.message, retry: direction });
      }
      pending = null;
      if (active || advanced || finishRead)
        timer = setTimeout(load, advanced || finishRead ? 0 : 2500);
      finishRead = false;
    }
    actions.current = {
      load,
      poll(enabled, finished) {
        clearTimeout(timer);
        if (active && !enabled && !finished && pending === "after") {
          controller.abort();
          pending = null;
        }
        finishRead = active && finished && !!pending;
        active = enabled;
        if (!pending && (active || finished)) load();
      },
    };
    load("latest");
    return () => {
      controller.abort();
      clearTimeout(timer);
      actions.current = null;
    };
  }, [key, runId, path, job]);
  useEffect(() => {
    actions.current?.poll(live && !paused, !live && !paused);
  }, [key, live, paused]);
  return {
    ...(result?.key === key ? result : null),
    request: (mode) => actions.current?.load(mode),
    download:
      result?.key === key && result.log
        ? logUrl(runId, path, job, result.log, "download")
        : null,
  };
}

function Output({ row, search }) {
  if (search) {
    const start = row.text.toLowerCase().indexOf(search);
    const end = start + search.length;
    return (
      <>
        {row.text.slice(0, start)}
        <mark>{row.text.slice(start, end)}</mark>
        {row.text.slice(end)}
      </>
    );
  }
  return row.parts.map(({ text, bold, color }, i) => (
    <span key={i} data-fg={color} className={bold ? "log-bold" : undefined}>
      {text}
    </span>
  ));
}

function Download({ url, label }) {
  return (
    <a className="log-download" download href={url}>
      <ArrowDownToLine size={13} aria-hidden="true" />
      {label}
    </a>
  );
}

function LogPane({
  runId,
  drvPath,
  jobId,
  baselineId,
  baselinePath,
  live,
  paused,
}) {
  const [search, setSearch] = useState("");
  const [compare, setCompare] = useState(false);
  const [follow, setFollow] = useState(true);
  const [wrap, setWrap] = useState(true);
  const [first, setFirst] = useState(null);
  const pane = useRef(null);
  const query = search.trim().toLowerCase();
  const current = useLog(
    runId,
    drvPath,
    jobId,
    live,
    paused || (live && (!follow || !!query || compare)),
  );
  const baseline = useLog(compare && baselineId, baselinePath);
  const { log, error, loading, request } = current;
  const source = useMemo(() => logLines(log?.text), [log?.text]);
  const previous = useMemo(
    () => baseline.log && logLines(baseline.log.text),
    [baseline.log?.text],
  );
  const diff = useMemo(
    () => previous && logDiff(previous, source),
    [previous, source],
  );
  const page = useMemo(
    () => visibleLog(source, diff, query, first),
    [source, diff, query, first],
  );
  const generation = useRef(null);
  useEffect(() => {
    if (log && generation.current !== null && generation.current !== log.id) {
      setFirst(null);
      setFollow(true);
      setCompare(false);
      setSearch("");
    }
    if (log) generation.current = log.id;
  }, [log?.id]);
  useLayoutEffect(() => {
    if (!pane.current) return;
    if (first != null || query) pane.current.scrollTop = 0;
    else if (follow) pane.current.scrollTop = pane.current.scrollHeight;
  }, [page, follow, query, wrap, first]);

  if (!log) {
    if (error)
      return (
        <p role="alert">
          {error} <ToolButton label="Retry" onClick={() => request("latest")} />
        </p>
      );
    if (!current.key || loading) return <p>Loading derivation log…</p>;
    return (
      <p>
        {live && !paused
          ? "Waiting for build output…"
          : "No build log was recorded for this derivation. A cache hit can skip the build entirely."}
      </p>
    );
  }

  function move(index) {
    setFirst(index);
    setFollow(false);
  }
  const partial = log.start > 0 || log.end < log.total;
  const earlier = log.start > (log.retainedFrom ?? 0) && !compare;
  return (
    <section className="drv-log" aria-label="Derivation log">
      <div className="log-tools">
        <SearchField
          label="Filter log lines"
          placeholder={partial ? "Filter loaded lines…" : "Filter log lines…"}
          value={search}
          onChange={(e) => {
            setSearch(e.target.value);
            setFirst(e.target.value ? 0 : null);
          }}
        />
        <ToolButton label="Wrap" active={wrap} onClick={() => setWrap(!wrap)} />
        {live && !paused && (
          <ToolButton
            label="Follow"
            active={follow && !query && !compare}
            disabled={!!query || compare}
            onClick={() => {
              setFollow(!follow);
              setFirst(null);
            }}
          />
        )}
        {baselineId && baselinePath && (
          <ToolButton
            label="Compare logs"
            active={compare}
            onClick={() => {
              setCompare(!compare);
              setFirst(null);
            }}
          />
        )}
        <Download url={current.download} label="Download log" />
      </div>
      {error && (
        <p role="alert">
          {error}{" "}
          <ToolButton label="Retry" onClick={() => request(current.retry)} />
        </p>
      )}
      <div className="log-info">
        <span>
          {partial && log.start < log.end
            ? "Loaded bytes " +
              number(log.start + 1) +
              "–" +
              number(log.end) +
              " of " +
              number(log.total)
            : number(log.end - log.start) + " bytes"}
        </span>
        {earlier && (
          <ToolButton
            label={loading ? "Loading…" : "Load earlier output"}
            disabled={loading}
            onClick={() => {
              move(0);
              request("before");
            }}
          />
        )}
        {compare &&
          (diff ? (
            <>
              <span>
                <b>− Baseline</b> <strong>+ Current</strong>
              </span>
              <Download url={baseline.download} label="Download baseline" />
            </>
          ) : (
            <span>
              {!baseline.key || baseline.loading
                ? "Loading baseline…"
                : baseline.error || "No baseline log recorded."}
            </span>
          ))}
      </div>
      {(log.truncated || baseline.log?.truncated) && (
        <p role="status">
          Earlier output is unavailable in{" "}
          {log.truncated && baseline.log?.truncated
            ? "both logs"
            : baseline.log?.truncated
              ? "the baseline log"
              : "this log"}
          . Downloads contain all available output.
        </p>
      )}
      {diff && (diff.partial || partial || baseline.log.start > 0) && (
        <p>
          Comparing up to the last {number(diffLimit)} loaded lines of each log.
          Download both logs for a full comparison.
        </p>
      )}
      {partial && !compare && (
        <p>
          Line numbers and search cover loaded output. The first line may be
          incomplete.
        </p>
      )}
      <div className="log-info">
        <span>
          {page.count > page.rows.length &&
            number(page.start + 1) + "–" + number(page.end) + " of "}
          {number(page.count)} {query ? "matching " : ""}
          {page.count === 1 ? "line" : "lines"}
        </span>
        {page.count > page.rows.length && (
          <div className="log-tools">
            <ToolButton
              label={
                <>
                  <ChevronLeft size={13} /> Previous lines
                </>
              }
              disabled={!page.start}
              onClick={() => move(Math.max(0, page.start - page.rows.length))}
            />
            <ToolButton
              label={
                <>
                  Next lines <ChevronRight size={13} />
                </>
              }
              disabled={page.end === page.count}
              onClick={() => move(page.end)}
            />
            <ToolButton
              label="Latest"
              onClick={() => {
                setFirst(null);
                setFollow(true);
              }}
            />
          </div>
        )}
      </div>
      <div
        className="log-pane"
        data-wrap={wrap}
        ref={pane}
        tabIndex={0}
        role="region"
        aria-label="Build output"
        onScroll={(e) => {
          const { scrollTop, scrollHeight, clientHeight } = e.currentTarget;
          if (
            !query &&
            live &&
            !compare &&
            follow &&
            scrollTop + clientHeight < scrollHeight - 8
          )
            setFollow(false);
        }}
      >
        {page.rows.map((row, i) => (
          <div className="log-line" key={i} data-change={row.change}>
            <span aria-hidden="true" className="log-number">
              {row.number}{" "}
              {row.change === "removed" ? "−" : row.change ? "+" : " "}
            </span>
            <span>
              <Output row={row} search={query} />
            </span>
          </div>
        ))}
        {!page.rows.length && (
          <div className="log-line">
            {query ? "No matching lines." : "No output available."}
          </div>
        )}
      </div>
    </section>
  );
}

export function DerivationLog({ collapsed = false, ...props }) {
  const [open, setOpen] = useState(false);
  if (!props.drvPath || !props.runId) return null;
  const view = (
    <LogPane
      key={JSON.stringify([props.runId, props.drvPath, props.jobId])}
      {...props}
    />
  );
  if (!collapsed) return view;
  return (
    <details
      className="log-details"
      onToggle={(e) => setOpen(e.currentTarget.open)}
    >
      <summary>Derivation log</summary>
      {open && view}
    </details>
  );
}

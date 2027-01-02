import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { SearchField, ToolButton } from "./controls.jsx";
import { json } from "./data.jsx";
import { logDiff, logLines } from "./log.js";
import "./log.css";

function useLog(runId, path, jobId, live, paused) {
  const [state, setState] = useState(null);
  const query = new URLSearchParams({ log: path });
  if (jobId) query.set("job", jobId);
  const url =
    runId && path
      ? "/api/runs/" + encodeURIComponent(runId) + "?" + query
      : null;
  useEffect(() => {
    if (!url) {
      setState(null);
      return;
    }
    const controller = new AbortController();
    const { signal } = controller;
    let timer;
    async function load() {
      try {
        const data = await json(url, signal);
        if (signal.aborted) return;
        setState({ ...data, url });
        if (!data.enabled) return;
      } catch (error) {
        if (signal.aborted) return;
        setState({ error: error.message, url });
        if ([401, 403, 404].includes(error.status)) return;
      }
      if (live && !paused) timer = setTimeout(load, 2500);
    }
    load();
    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  }, [url, live, paused]);
  return state?.url === url ? state : null;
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
  const pane = useRef(null);
  const current = useLog(runId, drvPath, jobId, live, paused);
  const baseline = useLog(compare && baselineId, baselinePath);
  const text = current?.log?.text;
  const before = baseline?.log?.text;
  const data = useMemo(() => {
    const output = logLines(text);
    if (!before) return output;
    const base = logLines(before);
    return {
      rows: logDiff(base.rows, output.rows),
      skipped: output.skipped + base.skipped,
    };
  }, [text, before]);
  const query = search.trim().toLowerCase();
  const rows = query
    ? data.rows.filter((row) => row.text.toLowerCase().includes(query))
    : data.rows;
  useLayoutEffect(() => {
    if (pane.current)
      pane.current.scrollTop = query
        ? 0
        : follow
          ? pane.current.scrollHeight
          : pane.current.scrollTop;
  }, [data, follow, query, wrap]);

  if (!current) return <p>Loading derivation log…</p>;
  if (current.error) return <p role="alert">{current.error}</p>;
  if (!current.enabled)
    return <p>Log collection is disabled on this collector.</p>;
  if (!current.log)
    return (
      <p>
        {live && !paused
          ? "Waiting for output. Only builds with log reporting enabled send derivation logs."
          : "No retained log for this derivation. Cached packages and builds without log reporting have no output here."}
      </p>
    );
  const truncated =
    data.skipped > 0 || current.log.truncated || baseline?.log?.truncated;
  return (
    <section className="drv-log" aria-label="Derivation log">
      <div className="log-tools">
        <SearchField
          label="Filter log lines"
          placeholder="Filter log lines…"
          value={search}
          onChange={(e) => setSearch(e.target.value)}
        />
        <ToolButton label="Wrap" active={wrap} onClick={() => setWrap(!wrap)} />
        {live && !paused && (
          <ToolButton
            label="Follow"
            active={follow}
            disabled={!!query}
            onClick={() => setFollow(!follow)}
          />
        )}
        {baselineId && baselinePath && (
          <ToolButton
            label="Compare logs"
            active={compare}
            onClick={() => setCompare(!compare)}
          />
        )}
      </div>
      <div className="log-info">
        <span>
          {rows.length} {query ? "matching " : ""}
          {rows.length === 1 ? "line" : "lines"}
          {truncated ? " · Tail only" : ""}
        </span>
        {compare &&
          (before ? (
            <span>
              <b>− Baseline</b> <strong>+ Current</strong>
            </span>
          ) : (
            <span>
              {!baseline
                ? "Loading baseline…"
                : baseline.error || "No baseline log retained."}
            </span>
          ))}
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
          if (!query && live && scrollTop + clientHeight < scrollHeight - 8)
            setFollow(false);
        }}
      >
        {rows.map((row, i) => (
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
        {!rows.length && <div className="log-line">No matching lines.</div>}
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

import { useEffect, useRef, useState } from "react";
import { ChevronLeft, ChevronRight, Package, X } from "lucide-react";
import { Choice, SearchField, ToolButton } from "./controls.jsx";
import { json } from "./data.jsx";
import { duration, number } from "./model.js";
import PackageDetail, {
  PackageStatus,
  packageLabel,
  pathId,
} from "./package-detail.jsx";
import "./packages.css";

const PAGE_SIZE = 40;

// The index is built lazily. Keep the latest page visible as blocks arrive,
// and coalesce live invalidations behind any in-flight read. A new URL must
// never briefly display a different package's results.
function usePackages(url, revision, paused, delay = 0, withoutBaseline) {
  const [result, setResult] = useState(null);
  const [retry, setRetry] = useState(0);
  const refresh = useRef(null);
  const current = result?.url === url ? result : null;
  const frozen = paused && !!current;
  useEffect(() => {
    if (!url || frozen) return;
    const controller = new AbortController();
    let busy = false;
    let again = false;
    let timer;
    function schedule(ms) {
      if (busy) again = true;
      else if (!timer) timer = setTimeout(load, ms);
    }
    async function load() {
      timer = null;
      busy = true;
      try {
        const data = await json(url, controller.signal).catch(async (error) => {
          // The candidate can become unavailable after the run list was read.
          // Load the current package, keeping the suggested replacement hidden.
          if (!withoutBaseline || error.status !== 404) throw error;
          const current = await json(withoutBaseline, controller.signal);
          return { ...current, baseline: null, invalidBaseline: true };
        });
        if (controller.signal.aborted) return;
        setResult({ url, data });
        busy = false;
        if (data.pending || again) schedule(data.pending ? 1000 : 300);
      } catch (error) {
        if (!controller.signal.aborted) setResult({ url, error });
        busy = false;
      }
      again = false;
    }
    refresh.current = schedule;
    schedule(delay);
    return () => {
      controller.abort();
      clearTimeout(timer);
      refresh.current = null;
    };
  }, [url, delay, frozen, retry, withoutBaseline]);
  useEffect(() => {
    if (!paused) refresh.current?.(300);
  }, [revision, paused]);
  return {
    ...current,
    reload() {
      setResult(null);
      setRetry((value) => value + 1);
    },
  };
}

function RequestState({ request }) {
  const { data, error, reload } = request;
  if (data && !data.unavailable && !data.pending) return null;
  return (
    <div className="pkg-request" role={error ? "alert" : "status"}>
      {error?.message ||
        (data?.unavailable
          ? "Some package records are unavailable. The results may be partial."
          : data?.pending
            ? "Indexing package records…"
            : "Loading packages…")}
      {(error || data?.unavailable) && (
        <ToolButton label="Retry" onClick={reload} />
      )}
    </div>
  );
}

function options(values = [], selected, label, format = String) {
  const choices = new Set(values);
  if (selected) choices.add(selected);
  return [
    { value: "all", label },
    ...Array.from(choices, (value) => ({ value, label: format(value) })),
  ];
}

function PackageList({ data, selected, select, page }) {
  const { items, offset, matched, total, pending, unavailable } = data;
  if (!items.length) {
    if (pending || unavailable) return null;
    return (
      <div className="empty-state">
        <Package size={22} aria-hidden="true" />
        <h3>
          {total ? "No packages match these filters" : "No package records yet"}
        </h3>
        <p>
          {total
            ? "Try a different search, status or system."
            : "Packages appear when the collector receives a plan or derivation activity."}
        </p>
      </div>
    );
  }
  return (
    <>
      <div className="pkg-page">
        <span role="status">
          {number(offset + 1)}–{number(offset + items.length)} of{" "}
          {number(matched)}
          {matched !== total && ` · ${number(total)} total`}
        </span>
        {matched > PAGE_SIZE && (
          <div>
            <ToolButton
              label={<ChevronLeft size={14} />}
              aria-label="Previous packages"
              disabled={!offset}
              onClick={() => page(Math.max(0, offset - PAGE_SIZE))}
            />
            <ToolButton
              label={<ChevronRight size={14} />}
              aria-label="Next packages"
              disabled={offset + items.length >= matched}
              onClick={() => page(offset + PAGE_SIZE)}
            />
          </div>
        )}
      </div>
      <div className="pkg-rows" key={offset}>
        <div className="pkg-row pkg-head" aria-hidden="true">
          <span>Package / attribute</span>
          <span className="pkg-wide">System</span>
          <span className="pkg-wide">Derivation</span>
          <span>Status</span>
          <span className="pkg-wide">Time</span>
          <span />
        </div>
        {items.map((item) => (
          <button
            className="pkg-row"
            key={item.drvPath}
            title={item.drvPath}
            aria-current={selected === item.drvPath ? "true" : undefined}
            aria-label={`Inspect ${item.name} · ${item.system || "Unknown system"} · ${pathId(item.drvPath)} · ${packageLabel(item.status)}`}
            onClick={(event) => select(item.drvPath, event.currentTarget)}
          >
            <span className="pkg-name">
              <strong>{item.name}</strong>
              {item.attributes?.length > 0 && (
                <code className="pkg-wide">{item.attributes[0]}</code>
              )}
              <code className="pkg-compact">
                {item.system || "Unknown system"} · {pathId(item.drvPath)}
              </code>
            </span>
            <code className="pkg-wide">{item.system || "—"}</code>
            <code className="pkg-wide">{pathId(item.drvPath)}</code>
            <PackageStatus item={item} />
            <code className="pkg-wide">{duration(item.durationSeconds)}</code>
            <ChevronRight size={13} aria-hidden="true" />
          </button>
        ))}
      </div>
    </>
  );
}

export default function Packages({
  payload,
  runs,
  route,
  navigate,
  baseline,
  paused,
}) {
  const [sort, setSort] = useState("name");
  const [page, setPage] = useState({});
  const inspector = useRef(null);
  const opener = useRef(null);
  const selected = route.package;
  const q = route.packageQuery || "";
  const system = route.packageSystem || "";
  const status = route.packageStatus || "";
  const filter = (change, replace) =>
    navigate({ package: null, ...change }, replace);
  const reset = () =>
    filter({ packageQuery: null, packageSystem: null, packageStatus: null });
  const select = (path, button) => {
    if (button) opener.current = button;
    navigate({ package: path });
  };
  const close = () => {
    select(null);
    requestAnimationFrame(() => opener.current?.focus());
  };
  const base = `/api/runs/${encodeURIComponent(payload.run.id)}`;
  const params = new URLSearchParams({ sort, limit: PAGE_SIZE });
  if (q.trim()) params.set("q", q.trim());
  if (system) params.set("system", system);
  if (status) params.set("status", status);
  const listKey = `${base}?packages&${params}`;
  const offset = page.key === listKey ? page.offset : 0;
  // A missing heartbeat can change the activity state without a new event.
  const revision = `${payload.revision}:${payload.run.stale}`;
  const list = usePackages(
    `${listKey}&offset=${offset}`,
    revision,
    paused,
    q ? 150 : 0,
  );
  const { data } = list;
  useEffect(() => {
    if (offset && data && !data.pending && offset >= data.matched) setPage({});
  }, [data, offset]);
  const details =
    selected && `${base}?${new URLSearchParams({ package: selected })}`;
  const detail = usePackages(
    details && baseline
      ? `${details}&baseline=${encodeURIComponent(baseline.id)}`
      : details,
    revision,
    paused,
    0,
    baseline && details,
  );
  useEffect(() => {
    inspector.current?.focus({ preventScroll: true });
    inspector.current?.scrollIntoView({ block: "nearest" });
  }, [selected]);

  return (
    <section
      className={`pkg-explorer${selected ? " has-selection" : ""}`}
      aria-label="Package explorer"
    >
      <div className="pkg-controls">
        <SearchField
          label="Search packages"
          value={q}
          maxLength={2048}
          placeholder="Package, attribute or store path…"
          onChange={(event) =>
            filter({ packageQuery: event.target.value }, true)
          }
        />
        <Choice
          label="Package status"
          options={options(
            data?.statuses,
            status,
            "All statuses",
            packageLabel,
          )}
          value={status || "all"}
          onChange={(value) =>
            filter({ packageStatus: value === "all" ? null : value })
          }
        />
        <Choice
          label="Package system"
          options={options(data?.systems, system, "All systems")}
          value={system || "all"}
          onChange={(value) =>
            filter({ packageSystem: value === "all" ? null : value })
          }
        />
        <Choice
          label="Package order"
          options={[
            { value: "name", label: "Name A–Z" },
            { value: "duration", label: "Longest first" },
          ]}
          value={sort}
          onChange={setSort}
        />
        {(q || system || status) && (
          <ToolButton label="Clear filters" onClick={reset} />
        )}
      </div>
      <div className="pkg-workspace">
        <section className="pkg-list" aria-label="Packages in this run">
          <RequestState request={list} />
          {data && (
            <PackageList
              data={data}
              selected={selected}
              select={select}
              page={(offset) => setPage({ key: listKey, offset })}
            />
          )}
        </section>
        {selected && (
          <section
            className="pkg-inspector"
            ref={inspector}
            tabIndex={-1}
            aria-label="Package details"
            onKeyDown={(event) => {
              if (event.key === "Escape" && !event.defaultPrevented) close();
            }}
            key={selected}
          >
            <button
              className="icon-button pkg-close"
              aria-label="Close package details"
              onClick={close}
            >
              <X size={16} />
            </button>
            <RequestState request={detail} />
            {detail.data?.package ? (
              <PackageDetail
                data={detail.data}
                payload={payload}
                runs={runs}
                invalidBaseline={
                  detail.data.invalidBaseline || (!!route.baseline && !baseline)
                }
                explicit={!!route.baseline}
                navigate={navigate}
                select={select}
              />
            ) : detail.data &&
              !detail.data.pending &&
              !detail.data.unavailable ? (
              <p className="inline-empty">
                This derivation was not reported in the selected run.
              </p>
            ) : null}
          </section>
        )}
      </div>
    </section>
  );
}

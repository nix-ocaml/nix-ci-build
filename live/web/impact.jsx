import { useEffect, useMemo, useState } from "react";
import { Badge } from "@radix-ui/themes";
import {
  ArrowRight,
  ChevronLeft,
  ChevronRight,
  GitCompare,
} from "lucide-react";
import { ComparisonHeader } from "./comparison.jsx";
import { priorRuns } from "./comparison.js";
import { Choice, SearchField, ToolButton } from "./controls.jsx";
import { usePackages } from "./data.jsx";
import { number } from "./model.js";
import { pathId } from "./package-detail.jsx";
import "./impact.css";

const changes = {
  affected: "All changes",
  changed: "Changed",
  added: "Added",
  removed: "Removed",
  unchanged: "Unchanged",
  all: "All attributes",
};
const caches = {
  all: "Any cache state",
  uncached: "Uncached",
  cached: "Cached",
  unknown: "Unknown",
};
const choices = (entries) =>
  Object.entries(entries).map(([value, label]) => ({ value, label }));

function useImpact({ payload, baseline, paused }, options, delay = 0) {
  const { run } = payload;
  const params = new URLSearchParams({ baseline: baseline?.id, ...options });
  // Worker heartbeats do not change the plan. Refresh when more graph
  // blocks arrive, either plan finishes or a report is recovered.
  const revision = JSON.stringify([
    run.planId,
    run.planSummary,
    run.telemetryStatus,
    run.reportState,
    payload.derivationBlocks?.length,
    payload.derivations?.length,
    baseline?.updatedAt,
  ]);
  return usePackages(
    baseline && `/api/runs/${encodeURIComponent(run.id)}?impact&${params}`,
    revision,
    paused,
    delay,
  );
}

function comparisonLabel(run, baseline) {
  const id = baseline.commitSha?.slice(0, 8) || baseline.id;
  if (!run.pullRequest) return `Baseline ${id}`;
  if (!run.baseSha) return `PR base unknown · comparing with ${id}`;
  if (!baseline.pullRequest && run.baseSha === baseline.commitSha)
    return `PR base ${id}`;
  return `PR base ${run.baseSha.slice(0, 8)} · comparing with ${id}`;
}

export function ImpactBrief(props) {
  const {
    payload: { run },
    baseline,
    navigate,
  } = props;
  const { data } = useImpact(props, { brief: "" });
  if (!data?.complete) return null;
  const { changed, uncached, unknown, added, removed } = data.summary;
  return (
    <button
      className="comparison-brief"
      onClick={() => navigate({ tab: "impact" })}
    >
      <GitCompare size={15} aria-hidden="true" />
      <strong>Package impact</strong>
      <span>
        <b>{number(changed)}</b> changed · <b>{number(uncached)}</b> uncached
        {!!unknown && ` · ${number(unknown)} unknown`}
      </span>
      <span>
        {number(added)} added · {number(removed)} removed
      </span>
      <span>{comparisonLabel(run, baseline)}</span>
      <ArrowRight size={15} aria-hidden="true" />
    </button>
  );
}

function Summary({ summary }) {
  const {
    total,
    changed,
    unchanged,
    added,
    removed,
    cached,
    uncached,
    unknown,
    affectedSets,
    attributes,
    sets,
    downstream,
    addedCache,
    unknownSelections,
  } = summary;
  return (
    <div className="comparison-overview impact-summary">
      <div>
        <h3>
          {number(changed)} {changed === 1 ? "root" : "roots"} changed ·{" "}
          {number(unchanged)} unchanged
        </h3>
        <p>
          {number(added)} added · {number(removed)} removed · {number(total)}{" "}
          unique roots in this run
        </p>
        {(attributes.changed !== changed ||
          attributes.added !== added ||
          attributes.removed !== removed) && (
          <p>
            Including aliases, {number(attributes.changed)} attributes changed,{" "}
            {number(attributes.added)} were added and{" "}
            {number(attributes.removed)} were removed.
          </p>
        )}
        <p>
          {number(affectedSets)} of {number(sets)} package sets affected.
          {changed > 1 &&
            ` Recorded inputs link ${number(downstream)} of ${number(changed)} changed roots to another changed root upstream.`}
        </p>
        {!!unknownSelections && (
          <p>
            Only paths were available for {number(unknownSelections)} output
            comparisons.
          </p>
        )}
      </div>
      {!!(changed || added) && (
        <div className="impact-cache">
          <strong>Cache at planning</strong>
          {[
            ["Changed", { cached, uncached, unknown }],
            ["Added", addedCache],
          ].map(
            ([label, counts]) =>
              counts.cached + counts.uncached + counts.unknown > 0 && (
                <div key={label}>
                  <span>{label}</span>
                  <div className="impact-track" aria-hidden="true">
                    {Object.entries(counts).map(
                      ([state, count]) =>
                        count > 0 && (
                          <i
                            key={state}
                            data-cache={state}
                            style={{ flex: count }}
                          />
                        ),
                    )}
                  </div>
                  <span>
                    {number(counts.cached)} cached · {number(counts.uncached)}{" "}
                    uncached
                    {!!counts.unknown && ` · ${number(counts.unknown)} unknown`}
                  </span>
                </div>
              ),
          )}
        </div>
      )}
    </div>
  );
}

function Rows({ data, page, open }) {
  const { matched, offset, items, limit } = data;
  return (
    <>
      <div className="pkg-page">
        <span role="status">
          {matched
            ? `${number(offset + 1)}–${number(offset + items.length)} of ${number(matched)} attribute mappings`
            : "No matching attributes"}
        </span>
        {matched > limit && (
          <div>
            <ToolButton
              label={<ChevronLeft size={14} />}
              aria-label="Previous attributes"
              disabled={!offset}
              onClick={() => page(offset - limit)}
            />
            <ToolButton
              label={<ChevronRight size={14} />}
              aria-label="Next attributes"
              disabled={offset + items.length >= matched}
              onClick={() => page(offset + limit)}
            />
          </div>
        )}
      </div>
      {!!items.length && (
        <div className="impact-rows" key={offset}>
          <div className="impact-row pkg-head" aria-hidden="true">
            <span>Attribute / package set</span>
            <span>Change</span>
            <span className="impact-wide">Baseline → current</span>
            <span className="impact-wide">Consumers</span>
            <span>Cache</span>
            <span />
          </div>
          {items.map((item) => {
            const { set, attr, status, cache, before, after, consumers } = item;
            const { selectorChanges } = item;
            return (
              <button
                className="impact-row"
                key={JSON.stringify([set, attr])}
                title={
                  selectorChanges
                    ? `${after} · ${selectorChanges}`
                    : [before, after].filter(Boolean).join(" → ")
                }
                onClick={() => open(item)}
              >
                <span className="pkg-name">
                  <strong>{attr || set}</strong>
                  <code>{attr ? set : "Direct flake output"}</code>
                  {selectorChanges && <code>{selectorChanges}</code>}
                </span>
                <Badge
                  size="1"
                  color={
                    {
                      changed: "violet",
                      added: "green",
                      removed: "red",
                      unchanged: "gray",
                    }[status]
                  }
                >
                  {selectorChanges ? "Outputs" : changes[status]}
                </Badge>
                <code className="impact-wide">
                  {before ? pathId(before) : "—"} →{" "}
                  {after ? pathId(after) : "—"}
                </code>
                <span className="impact-wide">{number(consumers)}</span>
                <span data-cache={cache}>{caches[cache] || "—"}</span>
                <ChevronRight size={13} aria-hidden="true" />
              </button>
            );
          })}
        </div>
      )}
    </>
  );
}

function Report(props) {
  const {
    baseline,
    navigate,
    route,
    payload: { run },
  } = props;
  const status = Object.hasOwn(changes, route.impactStatus)
    ? route.impactStatus
    : "affected";
  const cache = Object.hasOwn(caches, route.impactCache)
    ? route.impactCache
    : "all";
  const q = route.impactQuery || "";
  const key = JSON.stringify([status, cache, q]);
  const [page, setPage] = useState({});
  const offset = page.key === key ? page.offset : 0;
  const { data, error, reload } = useImpact(
    props,
    { status, q, offset, ...(cache !== "all" && { cache }) },
    q ? 150 : 0,
  );
  useEffect(() => {
    if (offset && data?.complete && offset >= data.matched) setPage({});
  }, [data, offset]);
  // Keep run totals stationary while just the attribute filter changes.
  const [previous, remember] = useState(null);
  useEffect(() => {
    if (data || error) remember(data?.summary);
  }, [data, error]);
  const summary = data || error ? data?.summary : previous;
  const open = ({ before, after }) =>
    navigate({
      ...(after ? { baseline: baseline.id } : { runId: baseline.id }),
      tab: "packages",
      package: after || before,
      packageQuery: "",
      packageSystem: "",
      packageStatus: "",
      jobKey: null,
    });
  return (
    <>
      <p className="comparison-note">
        {comparisonLabel(run, baseline)} →{" "}
        {run.commitSha?.slice(0, 8) || run.id}
      </p>
      {summary && <Summary summary={summary} />}
      <div className="pkg-controls">
        <SearchField
          label="Search impact"
          value={q}
          maxLength={2048}
          placeholder="Set, attribute or store path…"
          onChange={(event) =>
            navigate({ impactQuery: event.target.value }, true)
          }
        />
        <Choice
          label="Attribute change"
          options={choices(changes)}
          value={status}
          onChange={(status) =>
            navigate({ impactStatus: status === "affected" ? "" : status })
          }
        />
        <Choice
          label="Cache at planning"
          options={choices(caches)}
          value={cache}
          onChange={(cache) =>
            navigate({ impactCache: cache === "all" ? "" : cache })
          }
        />
      </div>
      {data?.complete ? (
        <>
          <Rows
            data={data}
            page={(offset) => setPage({ key, offset })}
            open={open}
          />
          <p className="comparison-note">
            Each row matches a package set and attribute. The totals count each
            current derivation once. A moved alias or changed output selection
            marks the root as changed. Consumers count derivations that directly
            depend on this package in the recorded plan. Removed attributes open
            in the baseline.
          </p>
        </>
      ) : (
        <div className="comparison-note" role={error ? "alert" : "status"}>
          {error?.message ||
            data?.warning ||
            (data?.unavailable
              ? "The package records are unavailable."
              : data?.pending
                ? "Indexing both plans…"
                : "Comparing package sets…")}
          {data?.same != null &&
            ` ${number(data.same)} requested paths appear in both plans.`}
          {(error || data?.unavailable) && (
            <ToolButton label="Retry" onClick={reload} />
          )}
        </div>
      )}
    </>
  );
}

export default function Impact(props) {
  const {
    payload: { run },
    runs,
    baseline,
  } = props;
  const history = useMemo(() => priorRuns(run, runs), [run, runs]);
  return (
    <section className="comparison impact" aria-label="Package impact">
      <ComparisonHeader
        {...props}
        run={run}
        history={history}
        title="Package impact"
      />
      {baseline ? (
        <Report key={JSON.stringify([run.id, baseline.id])} {...props} />
      ) : (
        <p className="comparison-note" role="status">
          {history.length
            ? "Select an earlier run with a plan to compare package sets."
            : "No earlier completed runs of this workflow are available in this repository."}
        </p>
      )}
    </section>
  );
}

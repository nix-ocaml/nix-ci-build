import { useEffect, useRef, useState } from "react";
import { Badge } from "@radix-ui/themes";
import {
  ArrowDown,
  ArrowRight,
  ArrowUp,
  ArrowUpRight,
  Box,
  ChevronLeft,
  ChevronRight,
  GitFork,
} from "lucide-react";
import { SearchField, ToolButton } from "./controls.jsx";
import { usePackages } from "./data.jsx";
import { number, shortName } from "./model.js";
import "./dependency-graph.css";

const modes = {
  inputs: "Inputs",
  consumers: "Consumers",
  changes: "Trace changes",
};
const name = (node) => node.name || shortName(node.drvPath);
const hash = (node) => node.drvPath.split("/").at(-1).split("-")[0].slice(0, 9);
const hops = (n) => number(n) + (n === 1 ? " hop" : " hops");

function Vertex({ node, focus, visit, distance, inspect }) {
  const linked = visit && node.indexed;
  const Row = linked ? "button" : "div";
  return (
    <Row
      className={"dep-vertex" + (focus ? " dep-focus" : "")}
      title={node.drvPath}
      onClick={linked ? () => visit(node.drvPath) : undefined}
    >
      <Box size={14} aria-hidden="true" />
      <span className="pkg-name">
        <strong>{name(node)}</strong>
        <code>{[node.system, hash(node)].filter(Boolean).join(" · ")}</code>
      </span>
      {!node.indexed && (
        <Badge color="gray" size="1">
          No definition
        </Badge>
      )}
      {distance != null && <span>{hops(distance)}</span>}
      {linked && <ChevronRight size={13} aria-hidden="true" />}
      {inspect && (
        <ToolButton
          label={
            <>
              Inspect <ArrowUpRight size={12} />
            </>
          }
          onClick={() => inspect(node.drvPath)}
        />
      )}
    </Row>
  );
}

function Explore({ data, consumers, searching, visit, page, select }) {
  const { path, skipped, items, matched, offset, limit } = data;
  const relation = consumers ? "consumers" : "inputs";
  const Arrow = consumers ? ArrowUp : ArrowDown;
  return (
    <>
      <div className="pkg-line">
        <h3>
          <GitFork size={13} aria-hidden="true" /> {number(data.reachable)}{" "}
          reachable {data.reachable === 1 ? relation.slice(0, -1) : relation}
        </h3>
        <span>
          {number(data.roots)} requested{" "}
          {data.roots === 1 ? "package" : "packages"}
        </span>
      </div>
      {!!data.missingEdges && (
        <p>
          Traversal stops at {number(data.missingEdges)} input{" "}
          {data.missingEdges === 1 ? "reference" : "references"} with no
          recorded definition. Counts cover indexed packages only.
        </p>
      )}
      {path.length > 1 && (
        <div className="pkg-line">
          <h3>Shortest recorded path · {hops(data.hops)}</h3>
          <ToolButton label="Reset path" onClick={() => visit(null)} />
        </div>
      )}
      <div className="dep-canvas">
        {path.map((node, i) => {
          const focus = i === path.length - 1;
          return (
            <div key={node.drvPath}>
              {i === 1 && skipped > 0 && (
                <p>… {number(skipped)} intermediate steps omitted</p>
              )}
              {i > 0 && (
                <div className="dep-arrow">
                  <Arrow size={16} aria-hidden="true" />
                  {consumers ? "is required by" : "requires"}
                </div>
              )}
              <Vertex
                node={node}
                visit={!focus && visit}
                focus={focus}
                inspect={focus && i > 0 && select}
              />
            </div>
          );
        })}
        <div className="dep-results pkg-line">
          <h3>
            {searching ? "Matching " : "Direct "}
            {relation} · {number(matched)}
          </h3>
          {matched > limit && (
            <>
              <span>
                {number(offset + 1)}–{number(offset + items.length)}
              </span>
              <ToolButton
                aria-label="Previous graph results"
                label={<ChevronLeft size={14} />}
                disabled={!offset}
                onClick={() => page(Math.max(0, offset - limit))}
              />
              <ToolButton
                aria-label="Next graph results"
                label={<ChevronRight size={14} />}
                disabled={offset + limit >= matched}
                onClick={() => page(offset + limit)}
              />
            </>
          )}
        </div>
        {!items.length && (
          <p>
            {searching
              ? "No recorded paths match this search."
              : "No direct " + relation + " recorded."}
          </p>
        )}
        <div className={searching ? "dep-matches" : "dep-children"}>
          {items.map((node) => (
            <div className="dep-branch" key={node.drvPath}>
              <Vertex
                node={node}
                visit={visit}
                distance={searching ? node.distance : null}
              />
            </div>
          ))}
        </div>
      </div>
    </>
  );
}

const reasons = {
  noBaseline: "Choose a baseline run to trace changed inputs.",
  same: "This package has the same derivation path in both runs.",
  missing: "No matching package was recorded in the baseline.",
  ambiguous: "Several baseline packages match. A unique path cannot be traced.",
};
const changes = {
  local: ["Same recorded input paths", "amber"],
  shared: ["Expanded elsewhere", "gray"],
  missing: ["Definition unavailable", "gray"],
  limit: ["Trace limit", "gray"],
  changed: ["Changed", "violet"],
  outputs: ["Selected outputs changed", "amber"],
  added: ["Added input", "green"],
  removed: ["Removed input", "red"],
};
const matchLabels = {
  ambiguous: "Multiple matches",
  name: "Matched by name",
  attribute: "Matched by attribute",
  identity: "Matched by set and attribute",
};

function Revision({ node, outputs, label, visit }) {
  return (
    <button
      disabled={!node.indexed}
      title={node.drvPath}
      onClick={() => visit(node.drvPath)}
    >
      {label} <code>{hash(node)}</code>
      {outputs && <code>[{outputs.join(", ")}]</code>}
      {!node.indexed && " · No definition"}
    </button>
  );
}

function Trace({ data, baseline, select, open }) {
  if (data.reason) return <p>{reasons[data.reason]}</p>;
  const children = data.nodes.map(() => []);
  data.nodes.forEach(({ parent }, i) => {
    if (parent !== null) children[parent].push(i);
  });
  function branch(i, depth) {
    const { kind, before, after, via, oldOutputs, outputs } = data.nodes[i];
    const [label, color] = changes[kind];
    const renamed = before && after && name(before) !== name(after);
    return (
      <div key={i} className="dep-branch">
        <div className="dep-change">
          <div className="pkg-line">
            <strong>
              {renamed && <>{name(before)} → </>}
              {name(after || before)}
            </strong>
            <Badge color={color} size="1">
              {label}
            </Badge>
          </div>
          <div className="dep-paths">
            {before && (
              <Revision
                node={before}
                outputs={oldOutputs}
                label="Before"
                visit={(path) => open(baseline.run, path)}
              />
            )}
            {before && after && <ArrowRight size={12} aria-hidden="true" />}
            {after && (
              <Revision
                node={after}
                outputs={outputs}
                label="Now"
                visit={select}
              />
            )}
            {matchLabels[via] && <span>{matchLabels[via]}</span>}
          </div>
        </div>
        {children[i].length > 0 && (
          <div className={"dep-children" + (depth >= 5 ? " dep-dense" : "")}>
            {children[i].map((j) => branch(j, depth + 1))}
          </div>
        )}
      </div>
    );
  }
  return (
    <>
      <h3>
        Changed inputs since{" "}
        {baseline.run.commitSha?.slice(0, 8) || "#" + baseline.run.githubRunId}
      </h3>
      <p>
        Follow changed derivations to the first differing inputs. Source files,
        builder settings and environment changes can also change a derivation
        without changing its recorded inputs.
      </p>
      {data.truncated && (
        <p role="status">
          Partial trace. This graph exceeds the comparison limit. Inspect a
          changed input to continue from there.
        </p>
      )}
      {!!data.unknownSelectors && (
        <p>
          {number(data.unknownSelectors)} shared{" "}
          {data.unknownSelectors === 1 ? "input has" : "inputs have"} no
          recorded output selection. The trace compares derivation paths only
          for these inputs.
        </p>
      )}
      {!!data.shared && (
        <p>Shared derivations are expanded once along a shortest path.</p>
      )}
      <div className="dep-canvas">{branch(0, 0)}</div>
    </>
  );
}

export default function DependencyGraph({
  route,
  navigate,
  revision,
  payload,
  item,
  baseline,
  select,
  open,
  paused,
}) {
  const direction = Object.hasOwn(modes, route.graph) ? route.graph : "inputs";
  const { graphTarget: target, graphQuery: q = "" } = route;
  const [position, setPosition] = useState({});
  const section = useRef(null);
  const params = new URLSearchParams({ graph: item.drvPath, direction });
  const compare = direction === "changes";
  const consumers = direction === "consumers";
  if (compare && baseline) params.set("baseline", baseline.run.id);
  if (target) params.set("target", target);
  if (q.trim()) params.set("q", q.trim());
  const key = params.toString();
  const offset = position.key === key ? position.offset : 0;
  if (offset) params.set("offset", offset);
  const url = "/api/runs/" + encodeURIComponent(payload.run.id) + "?" + params;
  const { data, error, reload } = usePackages(
    url,
    revision,
    paused,
    q ? 150 : 0,
  );
  // Keep the selected node visible in the scrollable package inspector,
  // without shifting the viewport on each edit of the search field.
  const ready = !!(data?.path || data?.nodes);
  useEffect(() => {
    if (!ready || q) return;
    const panel = section.current;
    const focus = target && panel.querySelector(".dep-focus");
    (focus || panel).scrollIntoView({ block: "nearest" });
  }, [direction, target, ready, q]);
  function search(value) {
    navigate({ graphTarget: "", graphQuery: value }, true);
  }
  function visit(path) {
    navigate({ graphTarget: path, graphQuery: "" });
  }
  return (
    <section ref={section} className="dep-graph" aria-label="Dependency graph">
      <div className="pkg-line">
        {Object.entries(modes).map(([key, label]) => (
          <ToolButton
            key={key}
            label={label}
            active={key === direction}
            onClick={() =>
              navigate({ graph: key, graphTarget: "", graphQuery: "" })
            }
          />
        ))}
        {compare && (
          <ToolButton
            label="Change baseline"
            onClick={() => navigate({ tab: "compare" })}
          />
        )}
      </div>
      {!compare && (
        <div className="dep-search">
          <SearchField
            label="Find a dependency path"
            maxLength={2048}
            placeholder={
              consumers
                ? "Find a package that depends on this one…"
                : "Find a direct or transitive input…"
            }
            value={q}
            onChange={(e) => search(e.target.value)}
          />
          {q && <ToolButton label="Clear" onClick={() => search("")} />}
        </div>
      )}
      {(error || data?.unavailable) && (
        <div className="pkg-line" role="alert">
          {error?.message ||
            "Some definition blocks are unavailable. Results may be partial."}
          <ToolButton label="Retry" onClick={reload} />
        </div>
      )}
      {!error && (!data || data.pending) && (
        <p role="status">
          {data?.pending ? "Indexing derivations…" : "Loading graph…"}
        </p>
      )}
      {data?.missing && (
        <p>No derivation graph was recorded for this package.</p>
      )}
      {data?.disconnected && (
        <div className="pkg-line">
          No recorded path to this package.
          <ToolButton label="Reset path" onClick={() => visit(null)} />
        </div>
      )}
      {data?.path && (
        <Explore
          data={data}
          consumers={consumers}
          searching={!!q.trim()}
          visit={visit}
          page={(offset) => setPosition({ key, offset })}
          select={select}
        />
      )}
      {(data?.reason || data?.nodes) && (
        <Trace data={data} baseline={baseline} select={select} open={open} />
      )}
    </section>
  );
}

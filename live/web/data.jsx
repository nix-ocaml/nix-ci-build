import { useCallback, useEffect, useRef, useState } from "react";
import { normalizePayload } from "./model.js";
import { isRunRepository, runKeyFromPath, runPath } from "../run-links.mjs";

const runParams = {
  baseline: "baseline",
  impactQuery: "impactQ",
  impactStatus: "change",
  impactCache: "cache",
  package: "package",
  packageQuery: "q",
  packageSystem: "system",
  packageStatus: "status",
  graph: "graph",
  graphTarget: "target",
  graphQuery: "find",
  critical: "path",
};

export function readLocation() {
  const runId = runKeyFromPath(location.pathname);
  const query = new URLSearchParams(location.search);
  return {
    page:
      location.pathname.replace(/\/$/, "") === "/connections"
        ? "connections"
        : "runs",
    runId,
    ...Object.fromEntries(
      Object.entries(runParams).map(([key, param]) => [
        key,
        query.get(param) || "",
      ]),
    ),
    jobKey: query.get("job"),
    tab: query.get("view") || "pipeline",
    workspace: query.get("workspace") || "all",
    repository: query.get("repository") || history.state?.repository || "all",
  };
}

export function useLocation() {
  const [route, setRoute] = useState(readLocation);
  useEffect(() => {
    const change = () => setRoute(readLocation());
    window.addEventListener("popstate", change);
    return () => window.removeEventListener("popstate", change);
  }, []);
  const navigate = useCallback((change, replace = false) => {
    setRoute((previous) => {
      const reset =
        Object.hasOwn(change, "runId") && change.runId !== previous.runId;
      const next = {
        ...previous,
        ...(reset
          ? {
              jobKey: null,
              tab: "pipeline",
              ...Object.fromEntries(
                Object.keys(runParams).map((key) => [key, ""]),
              ),
            }
          : {}),
        ...change,
      };
      if (next.tab !== "impact") {
        next.impactQuery = "";
        next.impactStatus = "";
        next.impactCache = "";
      }
      // A graph path is relative to its root and its direction.
      if (
        next.tab !== "packages" ||
        next.package !== previous.package ||
        !next.package
      )
        next.graph = "";
      if (!next.graph || next.graph !== previous.graph) {
        next.graphTarget = "";
        next.graphQuery = "";
      }
      const params = new URLSearchParams();
      if (next.jobKey) params.set("job", next.jobKey);
      if (next.tab && next.tab !== "pipeline") params.set("view", next.tab);
      for (const [key, param] of Object.entries(runParams))
        if (next[key]) params.set(param, next[key]);
      if (next.workspace && next.workspace !== "all")
        params.set("workspace", next.workspace);
      const runId = next.page === "runs" && next.runId;
      if (
        next.repository &&
        next.repository !== "all" &&
        !isRunRepository(runId, next.repository)
      )
        params.set("repository", next.repository);
      const path =
        next.page === "connections"
          ? "/connections"
          : runId
            ? runPath(runId)
            : "/";
      // A run already names its repository. Remember the sidebar filter on
      // this history entry so Back and reload restore the user's selection.
      history[replace ? "replaceState" : "pushState"](
        { repository: next.repository },
        "",
        path + (params.size ? `?${params}` : ""),
      );
      return next;
    });
  }, []);
  return [route, navigate];
}

export async function json(url, signal) {
  const response = await fetch(url, {
    signal,
    cache: "no-store",
    headers: { Accept: "application/json" },
  });
  if (!response.ok) {
    const error = new Error(
      response.status === 401
        ? "Your session has expired."
        : response.status === 403
          ? "You no longer have access to this run."
          : response.status === 404
            ? "This run is not available in your workspace."
            : "Build updates are temporarily unavailable.",
    );
    error.status = response.status;
    throw error;
  }
  return response.json();
}

export function useSession() {
  const [session, setSession] = useState(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState(null);
  const [mutationError, setMutationError] = useState(null);
  const [refreshing, setRefreshing] = useState(false);
  const [signingOut, setSigningOut] = useState(false);
  const [expired, setExpired] = useState(false);
  const [notice, setNotice] = useState("");
  const refs = useRef({ session: null, generation: 0 });
  refs.current.session = session;
  const load = useCallback(async (options = {}) => {
    const background = options.background === true;
    const generation = ++refs.current.generation;
    if (!background) setLoading(true);
    setError(null);
    try {
      const result = await json("/api/session");
      if (!["local", "github"].includes(result.mode))
        throw new Error("Unable to open your workspace. Please try again.");
      if (generation !== refs.current.generation) return;
      setSession({ ...result, connections: result.connections || [] });
      setLoading(false);
    } catch {
      if (generation !== refs.current.generation) return;
      setLoading(false);
      if (background)
        setMutationError(
          "We couldn't update your repository access. Refresh connections to try again.",
        );
      else
        setError(
          "We couldn't reach your workspace. Check your connection and try again.",
        );
    }
  }, []);
  useEffect(() => {
    load();
    return () => {
      refs.current.generation++;
    };
  }, [load]);
  const expire = useCallback(() => {
    refs.current.generation++;
    setSession((previous) => ({
      ...previous,
      mode: "github",
      user: null,
      connections: [],
    }));
    setExpired(true);
    setMutationError(null);
    setNotice("");
  }, []);
  const mutate = useCallback(
    async (path) => {
      const csrfToken = refs.current.session?.csrfToken;
      const response = await fetch(path, {
        method: "POST",
        credentials: "same-origin",
        headers: {
          "Content-Type": "application/json",
          ...(csrfToken ? { "x-csrf-token": csrfToken } : {}),
        },
        body: "{}",
      });
      if (response.status === 401) {
        expire();
        throw new Error("Please sign in again to continue.");
      }
      if (!response.ok)
        throw new Error(
          path === "/auth/logout"
            ? "We couldn't sign you out. Please try again."
            : "We couldn't refresh your connections. Your previous view is still available.",
        );
      return response.json();
    },
    [expire],
  );
  const refreshConnections = useCallback(async () => {
    const generation = refs.current.generation;
    setRefreshing(true);
    setMutationError(null);
    setNotice("");
    try {
      const result = await mutate("/api/connections/refresh");
      if (generation !== refs.current.generation) return;
      setSession({ ...result, connections: result.connections || [] });
      setNotice("Connections refreshed. Your repository access is up to date.");
    } catch (cause) {
      setMutationError(cause.message);
    } finally {
      setRefreshing(false);
    }
  }, [mutate]);
  const signOut = useCallback(async () => {
    refs.current.generation++;
    setSigningOut(true);
    setMutationError(null);
    try {
      await mutate("/auth/logout");
      refs.current.generation++;
      setSession((previous) => ({
        ...previous,
        user: null,
        connections: [],
        csrfToken: undefined,
      }));
      setExpired(false);
    } catch (cause) {
      setMutationError(cause.message);
    } finally {
      setSigningOut(false);
    }
  }, [mutate]);
  return {
    session,
    loading,
    error,
    load,
    expire,
    expired,
    refreshConnections,
    refreshing,
    mutationError,
    notice,
    signOut,
    signingOut,
  };
}

export function useLiveData(
  runId,
  paused,
  enabled = true,
  onUnauthorized,
  onAccess,
) {
  const [runs, setRuns] = useState([]);
  const [payload, setPayload] = useState(null);
  const [connection, setConnection] = useState("connecting");
  const [error, setError] = useState(null);
  const [loading, setLoading] = useState(true);
  const [receivedAt, setReceivedAt] = useState(null);
  const [serverTime, setServerTime] = useState(null);
  const [revision, setRevision] = useState(0);
  const [pending, setPending] = useState(false);
  const refs = useRef({
    runId,
    paused,
    controller: null,
    again: false,
    generation: 0,
    timer: null,
    mounted: true,
    enabled,
    onUnauthorized,
  });
  refs.current.runId = runId;
  refs.current.paused = paused;
  refs.current.enabled = enabled;
  refs.current.onUnauthorized = onUnauthorized;
  refs.current.onAccess = onAccess;

  const refresh = useCallback(async function refresh(background = false) {
    const state = refs.current;
    if (!state.enabled) return;
    if (state.paused) {
      setPending(true);
      return;
    }
    // An invalidation can arrive faster than a large response. Finish the
    // current read and collapse a burst into one follow-up. Navigation and
    // pause still cancel immediately.
    if (background && state.controller && !state.controller.signal.aborted) {
      state.again = true;
      return;
    }
    state.again = false;
    state.controller?.abort();
    const controller = new AbortController();
    state.controller = controller;
    const generation = ++state.generation,
      target = state.runId;
    const current = () =>
      state.mounted &&
      state.enabled &&
      generation === state.generation &&
      !controller.signal.aborted;
    try {
      const [listResult, detailResult] = await Promise.allSettled([
        json("/api/runs", controller.signal),
        target
          ? json(`/api/runs/${encodeURIComponent(target)}`, controller.signal)
          : Promise.resolve(null),
      ]);
      if (!current()) return;
      if (listResult.status === "fulfilled")
        setRuns(listResult.value.runs || []);
      // An explicit denial takes precedence over a concurrent transient failure.
      const accessFailure = [listResult, detailResult].find(
        (result) =>
          result.status === "rejected" &&
          [401, 403, 404].includes(result.reason.status),
      );
      if (accessFailure) throw accessFailure.reason;
      if (listResult.status === "rejected") throw listResult.reason;
      if (detailResult.status === "rejected") throw detailResult.reason;
      const list = listResult.value,
        detail = detailResult.value;
      setRuns(list.runs || []);
      setPayload(detail ? normalizePayload(detail) : null);
      setRevision(Math.max(list.revision || 0, detail?.revision || 0));
      setServerTime(detail?.now ?? list.now ?? Date.now() / 1000);
      setReceivedAt(Date.now() / 1000);
      setError(null);
      setPending(false);
      setLoading(false);
    } catch (cause) {
      if (!current()) return;
      if (cause.status === 401) {
        setRuns([]);
        setPayload(null);
        setConnection("signed-out");
        setLoading(false);
        state.source?.close();
        state.onUnauthorized?.();
        return;
      }
      if (cause.status === 403 || cause.status === 404) {
        setPayload(null);
        setReceivedAt(null);
        setServerTime(null);
        setPending(false);
        state.onAccess?.({ background: true });
      }
      setError(cause.message);
      setLoading(false);
    } finally {
      if (state.controller === controller) {
        state.controller = null;
        if (state.again && current()) void refresh(true);
      }
    }
  }, []);

  useEffect(() => {
    setPayload(null);
    setLoading(true);
    setError(null);
  }, [runId, enabled]);
  useEffect(() => {
    if (paused) {
      refs.current.controller?.abort();
      refs.current.generation++;
    } else refresh();
  }, [runId, paused, enabled, refresh]);
  useEffect(() => {
    const state = refs.current;
    state.mounted = true;
    if (!enabled) {
      setRuns([]);
      setPayload(null);
      setLoading(false);
      setError(null);
      setConnection("idle");
      return;
    }
    setConnection("connecting");
    let lastSignal = 0;
    const schedule = () => {
      lastSignal = Date.now();
      if (state.paused) {
        setPending(true);
        return;
      }
      if (!state.timer)
        state.timer = setTimeout(() => {
          state.timer = null;
          refresh(true);
        }, 300);
    };
    const source = new EventSource("/api/events");
    state.source = source;
    source.addEventListener("open", () => setConnection("live"));
    source.addEventListener("ready", () => {
      setConnection("live");
      schedule();
    });
    source.addEventListener("invalidate", schedule);
    source.addEventListener("access", () =>
      state.onAccess?.({ background: true }),
    );
    source.addEventListener("auth", () => {
      source.close();
      setRuns([]);
      setPayload(null);
      setConnection("signed-out");
      state.onUnauthorized?.();
    });
    source.addEventListener("error", () => {
      setConnection("reconnecting");
      refresh(true);
    });
    // The collector already sends liveness notifications every 15 seconds.
    // Poll only as a fallback when notifications stop arriving.
    const poll = setInterval(() => {
      if (Date.now() - lastSignal > 20000) refresh(true);
    }, 15000);
    const visible = () => {
      if (document.visibilityState === "visible") refresh(true);
    };
    document.addEventListener("visibilitychange", visible);
    return () => {
      state.mounted = false;
      source.close();
      state.controller?.abort();
      clearInterval(poll);
      clearTimeout(state.timer);
      state.timer = null;
      document.removeEventListener("visibilitychange", visible);
    };
  }, [enabled, refresh]);

  return {
    runs,
    payload,
    connection,
    error,
    loading,
    receivedAt,
    serverTime,
    revision,
    pending,
    refresh,
  };
}

export function useClock(serverTime, receivedAt, paused, disconnected) {
  const [clock, setClock] = useState(Date.now() / 1000);
  useEffect(() => {
    const id = setInterval(() => setClock(Date.now() / 1000), 1000);
    return () => clearInterval(id);
  }, []);
  return serverTime === null
    ? clock
    : paused || disconnected
      ? serverTime
      : serverTime + Math.max(0, clock - (receivedAt ?? clock));
}

// The index is built lazily. Keep the latest page visible as blocks arrive,
// and coalesce live invalidations behind any in-flight read. A new URL must
// never briefly display a different package's results.
export function usePackages(url, revision, paused, delay = 0, withoutBaseline) {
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

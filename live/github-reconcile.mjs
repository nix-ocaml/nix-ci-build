import { withDownloadedReport, maxArchiveBytes } from './artifacts.mjs';
import { prepareEvidence } from './evidence.mjs';
import { normalizeRun, runKey } from './store.mjs';

const API = 'https://api.github.com';
const timestamp = value => value && Number.isFinite(Date.parse(value)) ? Date.parse(value) : null;
const text = value => typeof value === 'string' ? value : '';
const present = value => Object.fromEntries(Object.entries(value).filter(([, item]) => item !== null && item !== undefined && item !== ''));

export function githubRunMetadata(run, repository = run.repository) {
  if (!repository?.full_name) return undefined;
  return present({
    repository: repository.full_name.toLowerCase(), repositoryId: String(repository.id),
    runId: String(run.id), runAttempt: Number(run.run_attempt),
    workflow: text(run.name), branch: text(run.head_branch), headSha: text(run.head_sha),
    title: text(run.display_title), actor: text(run.actor?.login),
    runUrl: text(run.html_url), commitMessage: text(run.head_commit?.message),
    eventName: text(run.event), startedAtMs: timestamp(run.run_started_at),
    pullRequestNumber: run.pull_requests?.[0]?.number,
    baseSha: run.pull_requests?.[0]?.base?.sha,
  });
}

export function normalizeGithubJob(job) {
  return {
    id: String(job.id),
    checkRunId: /\/check-runs\/(\d+)$/.exec(text(job.check_run_url))?.[1] || '',
    name: text(job.name), status: text(job.status), conclusion: text(job.conclusion), url: text(job.html_url),
    runnerName: text(job.runner_name), runnerGroupName: text(job.runner_group_name),
    labels: (job.labels || []).filter(label => typeof label === 'string'),
    createdAt: timestamp(job.created_at), startedAt: timestamp(job.started_at), completedAt: timestamp(job.completed_at),
    steps: (job.steps || []).map(step => ({
      number: Number(step.number), name: text(step.name), status: text(step.status), conclusion: text(step.conclusion),
      startedAt: timestamp(step.started_at), completedAt: timestamp(step.completed_at),
    })),
  };
}

export function normalizeGithub(run, jobs, { now = Date.now(), truncated = false } = {}) {
  const linked = run.pull_requests?.length === 1 ? run.pull_requests[0] : null;
  return {
    source: 'api',
    metadata: githubRunMetadata(run),
    fetchedAt: now,
    jobsTruncated: truncated,
    run: {
      id: String(run.id),
      attempt: Number(run.run_attempt),
      status: text(run.status),
      conclusion: text(run.conclusion),
      url: text(run.html_url),
      createdAt: timestamp(run.created_at),
      startedAt: timestamp(run.run_started_at),
      updatedAt: timestamp(run.updated_at),
      headSha: text(run.head_sha),
      headRepositoryId: run.head_repository?.id ? String(run.head_repository.id) : undefined,
      verifiedPullRequest: !!linked && linked.head?.sha === run.head_sha &&
        linked.head?.repo?.id === run.head_repository?.id && linked.base?.repo?.id === run.repository?.id,
      baseBranch: text(linked?.base?.ref),
      headBranch: text(run.head_branch),
      event: text(run.event),
    },
    jobs: jobs.map(normalizeGithubJob),
  };
}

// The token stays in the collector. This read-only client never receives a
// runner's GITHUB_TOKEN and never follows an endpoint from uploaded metadata.
export function createGithubReader({ token, tokenProvider, isRepositoryConnected = () => true, fetchImpl = fetch, timeoutMs = 10000 } = {}) {
  if (!token && !tokenProvider) throw new Error('GitHub reconciliation requires a read-only Actions token');
  const cache = new Map();

  async function get(path, signal, bearer, identity) {
    const cacheKey = `${identity.repositoryId || identity.repository}:${path}`;
    const cached = cache.get(cacheKey);
    const headers = {
      accept: 'application/vnd.github+json',
      authorization: `Bearer ${bearer}`,
      'user-agent': 'nix-ci-build-live',
      'x-github-api-version': '2022-11-28',
    };
    if (cached?.etag) headers['if-none-match'] = cached.etag;
    const response = await fetchImpl(`${API}${path}`, {
      headers,
      redirect: 'error',
      signal: signal ? AbortSignal.any([signal, AbortSignal.timeout(timeoutMs)]) : AbortSignal.timeout(timeoutMs),
    });
    if (response.status === 304 && cached) return cached.body;
    if (!response.ok) {
      const error = new Error(`GitHub reconciliation HTTP ${response.status}`);
      error.status = response.status;
      const reset = Number(response.headers.get('x-ratelimit-reset')) * 1000;
      const retry = Number(response.headers.get('retry-after')) * 1000;
      error.retryAfterMs = Math.max(0, Math.min(3600000, retry || (reset - Date.now()) || 0));
      throw error;
    }
    const body = await response.json();
    cache.set(cacheKey, { etag: response.headers.get('etag'), body });
    // Bound cache use even on a long-lived collector with many historical runs.
    if (cache.size > 2048) cache.delete(cache.keys().next().value);
    return body;
  }

  async function access(identity) {
    if (!await isRepositoryConnected(identity)) return null;
    return tokenProvider ? await tokenProvider(identity) : token;
  }

  async function read(identity, { signal } = {}) {
    const { repository, runId, runAttempt } = identity;
    if (!/^[\w.-]+\/[\w.-]+$/.test(repository) || !/^\d+$/.test(String(runId)) || !Number.isInteger(runAttempt) || runAttempt < 1) {
      throw new Error('Invalid GitHub run identity');
    }
    // Check before token acquisition, including cached installation tokens.
    const bearer = await access(identity);
    if (!bearer) return null;
    const path = `/repos/${repository}/actions/runs/${runId}/attempts/${runAttempt}`;
    const [run, page] = await Promise.all([
      get(path, signal, bearer, identity),
      get(`${path}/jobs?per_page=100&page=1`, signal, bearer, identity),
    ]);
    if (String(run.id) !== String(runId) || Number(run.run_attempt) !== runAttempt) {
      throw new Error('GitHub returned a different workflow attempt');
    }
    if (identity.repositoryId && String(run.repository?.id) !== identity.repositoryId) throw new Error('GitHub returned a different repository');
    const jobs = [...(page.jobs || [])];
    const total = Math.max(jobs.length, Number(page.total_count) || 0);
    for (let pageNumber = 2; jobs.length < total && pageNumber <= 10; pageNumber++) {
      const next = await get(`${path}/jobs?per_page=100&page=${pageNumber}`, signal, bearer, identity);
      if (!next.jobs?.length) break;
      jobs.push(...next.jobs);
    }
    // An attempt endpoint must not silently mix jobs from a subsequent retry.
    if (jobs.some(job => job.run_attempt != null && Number(job.run_attempt) !== runAttempt)) {
      throw new Error('GitHub returned jobs from a different workflow attempt');
    }
    const snapshot = normalizeGithub(run, jobs, { truncated: jobs.length < total });
    if (run.referenced_workflows?.some(workflow =>
      workflow.path?.startsWith('nix-ocaml/nix-ci-build-action/.github/workflows/build.yml@'))) snapshot.usesAction = true;
    return snapshot;
  }

  read.reports = async function reports(identity, snapshot, { signal, store, onChange, dictionary }) {
    const { repository, repositoryId, runId, runAttempt } = identity;
    const bearer = await access(identity);
    if (!bearer) return false;
    const path = `/repos/${repository}/actions/runs/${runId}/artifacts?per_page=100`;
    const sets = new Map();
    for (let page = 1; page <= 10; page++) {
      const data = await get(`${path}&page=${page}`, signal, bearer, identity);
      for (const artifact of data.artifacts) {
        const match = /^(nix-ci-[0-9a-f-]{36})-(plan|report|worker-(?:package|shared)-[0-9a-f]{32})(?:-([1-9]\d*))?$/.exec(artifact.name);
        if (!match || artifact.expired || artifact.size_in_bytes > maxArchiveBytes) continue;
        const [, prefix, type, attempt] = match;
        const owner = artifact.workflow_run;
        if (type === 'plan' ? attempt : Number(attempt) !== runAttempt) continue;
        if (owner && (String(owner.id) !== runId || (repositoryId && String(owner.repository_id) !== repositoryId))) continue;
        const set = sets.get(prefix) || { workers: [] };
        if (type.startsWith('worker-')) set.workers.push({ id: artifact.id, groupId: type.slice(7) });
        else set[type] = artifact.id;
        sets.set(prefix, set);
      }
      if (!data.artifacts.length || data.total_count <= page * 100) break;
    }

    // While the run is active, read each finished worker once. Afterward
    // prefer the combined report, including for runs first seen by discovery.
    let budget = 8;
    const deadline = AbortSignal.any([signal, AbortSignal.timeout(20000)]);
    async function save(id, options) {
      const key = dictionary ? id + ':dictionary-v2' : id;
      if (store.hasArtifact(identity.id, key)) return true;
      if (!budget || deadline.aborted || !await isRepositoryConnected(identity)) return false;
      budget--;
      const records = await withDownloadedReport({ api: API, repository, id, bearer, fetchImpl, signal: deadline },
        archive => prepareEvidence({ archive, run: identity, jobs: snapshot.jobs, options }, deadline));
      if (signal.aborted || !await isRepositoryConnected(identity)) return false;
      if (dictionary && JSON.parse(records.headers)[0]?.registration.job.planId !== dictionary) return false;
      const result = store.savePreparedArtifact(identity.id, key, records);
      if (result.changed) onChange(result);
      return true;
    }
    let combined = 0;
    for (const set of sets.values()) {
      if (dictionary) {
        // Enrich an immutable report only if we already imported this exact
        // archive. Keep all its original timings and worker streams.
        if (set.report && store.hasArtifact(identity.id, set.report)
            && await save(set.report, { kind: 'dictionary' })) return true;
        continue;
      }
      if (set.report) {
        const previous = set.plan && !store.hasArtifact(identity.id, set.report)
          ? store.artifactReports(identity.id, set.plan)[0] : undefined;
        if (await save(set.report, { previous })) {
          combined++;
          continue;
        }
      }
      if (!set.plan || !await save(set.plan, { kind: 'plan' }) || !set.workers.length) continue;
      const [planner] = store.artifactHeaders(identity.id, set.plan);
      if (!planner) continue;
      for (const {id,groupId} of set.workers) {
        if (!budget) break;
        await save(id, { kind: 'worker', planner, groupId });
      }
    }
    return combined > 0;
  };

  read.discover = async function discover(identity, { signal, pageNumber = 1 } = {}) {
    if (!/^[\w.-]+\/[\w.-]+$/.test(identity.repository) || !/^[1-9]\d*$/.test(identity.repositoryId)) throw new Error('Invalid GitHub repository identity');
    const bearer = await access(identity);
    if (!bearer) return null;
    const suffix = pageNumber === 1 ? '' : `&page=${pageNumber}`;
    const page = await get(`/repos/${identity.repository}/actions/runs?per_page=30${suffix}`, signal, bearer, identity);
    if (!Array.isArray(page.workflow_runs)) throw new Error('GitHub returned an invalid workflow list');
    return page.workflow_runs.slice(0, 30).map(run => {
      if (String(run.repository?.id) !== identity.repositoryId) throw new Error('GitHub returned a different repository');
      if (!/^[1-9]\d*$/.test(String(run.id)) || (typeof run.id === 'number' && !Number.isSafeInteger(run.id))
        || !Number.isSafeInteger(run.run_attempt) || run.run_attempt < 1) throw new Error('GitHub returned an invalid workflow identity');
      const snapshot = { ...normalizeGithub(run, [], { truncated: true }), source: 'discovery' };
      snapshot.metadata = normalizeRun(snapshot.metadata);
      return snapshot;
    });
  };
  return read;
}

// On upgrade, recover a recent comparison pair without downloading the
// repository's entire history. Each candidate is tried at most once per
// process, one per tick after live reconciliation.
function legacyPlans(store, now) {
  const latest = new Map();
  for (const run of store.listRuns()) {
    if (!run.repositoryId || !run.workflow || !(run.startedAtMs >= now - 14 * 86400000)) continue;
    const key = JSON.stringify([run.repositoryId, run.workflow, !!run.pullRequestNumber]);
    if (latest.get(key)?.startedAtMs >= run.startedAtMs) continue;
    if (store.github(run.id)?.reportState === 'complete') latest.set(key, run);
  }
  return [...latest.values()];
}

export function startGithubReconciler({
  store, onChange = () => {}, token, tokenProvider, isRepositoryConnected = () => true, intervalMs = 30000,
  listRepositories, sync, checks, discoveryIntervalMs = 60000, now = () => Date.now(),
  onWarning = message => console.warn(message),
  fetchImpl = fetch,
} = {}) {
  if (!token && !tokenProvider) return async () => {};
  const read = createGithubReader({ token, tokenProvider, isRepositoryConnected, fetchImpl });
  const controller = new AbortController();
  const failures = new Map();
  const discovery = new Map();
  // Keep the order across scans. New runs join the tail, and each selected
  // run moves to the back even when other runs finish between polls.
  const rotation = new Set();
  const upgrades = legacyPlans(store, now());
  let stopped = false;
  let timer;
  let repositoryCursor = 0;
  let pending;
  let globallyPausedUntil = 0;

  async function discover() {
    if (!listRepositories || stopped) return;
    const repositories = await listRepositories();
    if (!repositories.length || stopped) return;
    let identity;
    for (let offset = 0; offset < repositories.length; offset++) {
      const index = (repositoryCursor + offset) % repositories.length;
      const candidate = repositories[index];
      if ((discovery.get(candidate.repositoryId)?.retryAt || 0) <= now()) {
        identity = candidate;
        repositoryCursor = (index + 1) % repositories.length;
        break;
      }
    }
    if (!identity) return;
    const previous = discovery.get(identity.repositoryId);
    discovery.set(identity.repositoryId, { count: previous?.count || 0, retryAt: now() + discoveryIntervalMs });
    const scope = 'repo:' + identity.repositoryId;
    try {
      // Seed a newly connected repository with one page. Subsequent scans
      // overlap the last complete scan and can span multiple ticks/restarts.
      const previousScan = sync?.progress(scope);
      const started = previousScan?.started ?? now();
      const since = previousScan?.succeeded && previousScan.succeeded - 5 * 60_000;
      const known = new Set(store.listRuns().map(run => `${run.repositoryId}:${run.runId}:${run.runAttempt}`));
      let pageNumber = previousScan?.next_page ?? 1;
      for (let pages = 0; pages < 4; pages++, pageNumber++) {
        const snapshots = await read.discover(identity, { signal: controller.signal, pageNumber });
        // A disconnected repository is not a successful empty scan.
        if (stopped || !snapshots) return;
        let count = 0;
        for (const snapshot of snapshots) {
          const metadata = snapshot.metadata;
          const key = `${metadata.repositoryId}:${metadata.runId}:${metadata.runAttempt}`;
          if (known.has(key)) continue;
          const result = store.updateGithub(runKey(metadata), snapshot);
          known.add(key);
          if (result.changed) { onChange(result); count++; }
        }
        const done = !since || snapshots.length < 30 || snapshots.some(s => s.run.createdAt && s.run.createdAt < since);
        sync?.advance(scope, started, done ? null : pageNumber + 1, count);
        if (done) {
          sync?.success(scope, started);
          break;
        }
      }
      discovery.set(identity.repositoryId, { count: 0, retryAt: now() + discoveryIntervalMs });
    } catch (error) {
      if (stopped) return;
      sync?.failure(scope);
      const count = (previous?.count || 0) + 1;
      const backoff = Math.max(discoveryIntervalMs, error.retryAfterMs || 0, Math.min(300000, intervalMs * 2 ** Math.min(count, 4)));
      discovery.set(identity.repositoryId, { count, retryAt: now() + backoff });
      if (count === 1) onWarning(`GitHub run discovery unavailable for ${identity.repository}; retrying.`);
    }
  }

  function nextBatch() {
    const ready = new Map();
    const at = now();
    for (const run of store.listRuns()) {
      if (!/^\d+$/.test(String(run.runId)) || failures.get(run.id)?.retryAt > at) continue;
      const previous = store.github(run.id);
      const completed = previous?.run?.status === 'completed';
      if (completed && previous.reportState !== 'pending' && !previous.needsReconcile &&
          !previous.jobsTruncated && previous.jobs.every(job => job.status === 'completed')) continue;
      ready.set(run.id, { run, completed });
      rotation.add(run.id);
    }
    const active = [], history = [];
    for (const id of rotation) {
      const item = ready.get(id);
      if (!item) { rotation.delete(id); continue; }
      (item.completed ? history : active).push(item.run);
    }
    // Refresh live steps first. Reserve one of five reads for completed
    // attempts when both queues are busy. Either queue can use spare slots.
    const batch = active.slice(0, history.length ? 4 : 5);
    return batch.concat(history.slice(0, 5 - batch.length));
  }

  async function tick() {
    if (globallyPausedUntil > now()) return;
    try { await discover(); } catch { if (!stopped) onWarning('GitHub repository discovery unavailable; retrying.'); }
    if (stopped) return;
    for (const run of nextBatch()) {
      if (stopped) break;
      rotation.delete(run.id);
      rotation.add(run.id);
      const failure = failures.get(run.id);
      try {
        const snapshot = await read(run, { signal: controller.signal });
        if (!snapshot) continue;
        const previous = store.github(run.id);
        const completed = snapshot.run.status === 'completed' && !snapshot.jobsTruncated;
        const usesAction = snapshot.usesAction || snapshot.jobs.some(job => job.steps.some(step =>
          step.name === 'Evaluate sets and validate ownership' || step.name === 'Import prerequisites and execute the group'));
        if (completed && usesAction && !previous?.reportState) snapshot.reportState = 'pending';
        const result = store.updateGithub(run.id, snapshot);
        failures.delete(run.id);
        if (result.changed) onChange(result);

        // Commit the workflow outcome first. Artifact publication can lag the
        // webhook or fail independently. Bound retries across restarts.
        if ((!completed && usesAction) || (snapshot.reportState || previous?.reportState) === 'pending') {
          const attempts = (previous?.reportAttempts || 0) + 1;
          let imported = false;
          try {
            imported = await read.reports(store.run(run.id), snapshot, { signal: controller.signal, store, onChange });
          } catch {
            if (stopped) break;
          }
          if (stopped) break;
          if (usesAction) checks?.schedule(store.run(run.id), snapshot);
          if (!completed) continue;
          const state = imported ? 'complete' : attempts >= 3 ? 'unavailable' : 'pending';
          const update = store.updateGithub(run.id, { ...snapshot, reportState: state, reportAttempts: attempts });
          if (update.changed) onChange(update);
          if (state === 'unavailable') onWarning(`Combined build report unavailable for ${run.repository} run ${run.runId}.`);
        }
      } catch (error) {
        if (stopped) break;
        const count = (failure?.count || 0) + 1;
        const backoff = Math.max(error.retryAfterMs || 0, Math.min(300000, intervalMs * 2 ** Math.min(count, 4)));
        failures.set(run.id, { count, retryAt: now() + backoff });
        // One installation losing access must not stall unrelated teams. A
        // shared PAT retains the original global authentication backoff.
        if (!tokenProvider && [401, 403, 429].includes(error.status)) globallyPausedUntil = now() + backoff;
        // Do not include response bodies, headers, credentials, or untrusted
        // server messages in diagnostics. Existing snapshots stay available.
        if (count === 1) onWarning(`GitHub status refresh unavailable for ${run.repository} run ${run.runId}; retrying.`);
        if (globallyPausedUntil > now()) break;
      }
    }
    if (stopped || globallyPausedUntil > now()) return;
    checks?.retry();
    if (!upgrades.length) return;
    const run = upgrades.shift();
    const planners = store.artifactHeaders(run.id).filter(r => r.registration.job.kind === 'planner');
    const dictionary = planners[0]?.registration.job.planId;
    if (!dictionary || planners.some(r => store.artifactEvents(r).some(e => e.labels?.dictionaryVersion === '2'))) return;
    try {
      await read.reports(run, store.github(run.id), { signal: controller.signal, store, onChange, dictionary });
    } catch {
      if (!stopped) onWarning(`Existing plan metadata unavailable for ${run.repository} run ${run.runId}.`);
    }
  }

  function schedule() {
    if (stopped) return;
    pending = tick().catch(() => onWarning('GitHub status refresh unavailable; retrying.')).finally(() => {
      if (!stopped) {
        timer = setTimeout(schedule, Math.max(1000, intervalMs));
        timer.unref();
      }
    });
  }
  schedule();
  return async function stop() {
    stopped = true;
    clearTimeout(timer);
    controller.abort();
    await pending;
  };
}

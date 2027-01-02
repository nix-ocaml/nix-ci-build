import { impactCheck } from './impact.mjs';
import { runPath } from './run-links.mjs';

const validSha = sha => /^[a-f0-9]{40}$/.test(sha || '');
const name = 'Nix package impact';

// Only fresh, repository-bound Actions API responses can trigger writes. A
// runner's registration, report contents or webhook cannot choose a commit.
function eligible(run, snapshot) {
  const head = snapshot.metadata;
  return snapshot.source === 'api' && snapshot.run.event === 'pull_request'
    && snapshot.run.verifiedPullRequest && head?.pullRequestNumber > 0 && head.repositoryId === run.repositoryId
    && head.repository === run.repository && head.runId === run.runId && head.runAttempt === run.runAttempt
    && snapshot.run.headRepositoryId === run.repositoryId && validSha(head.headSha)
    && validSha(head.baseSha) && head.headSha === snapshot.run.headSha;
}

function candidates(store, head, branch) {
  const prior = store.listRuns().filter(run =>
    run.repositoryId === head.repositoryId && run.workflow === head.workflow
    && run.startedAtMs < head.startedAtMs && !run.pullRequestNumber && validSha(run.headSha)
    && (run.headSha === head.baseSha || (branch && run.branch === branch)))
    .sort((a, b) => Number(b.headSha === head.baseSha) - Number(a.headSha === head.baseSha)
      || b.startedAtMs - a.startedAtMs);
  return prior.filter(run => {
    const github = store.github(run.id)?.run;
    return github?.conclusion === 'success' && github.headSha === run.headSha && github.event === 'push';
  }).slice(0, 3);
}

export class ImpactChecks {
  active = null;

  constructor({ app, store, packages, signal, now = Date.now, onWarning = console.warn }) {
    Object.assign(this, { app, store, packages, signal, now, onWarning });
    store.db.exec(`CREATE TABLE IF NOT EXISTS impact_checks (
      run_key TEXT PRIMARY KEY, target TEXT NOT NULL, due INTEGER, attempts INTEGER NOT NULL DEFAULT 0
    ) STRICT`);
  }

  idle() { return this.active; }

  schedule(run, snapshot) {
    if (!eligible(run, snapshot) || this.signal.aborted) return;
    // Avoid posting retrospective checks while discovering historical runs.
    if (!(snapshot.metadata.startedAtMs >= this.now() - 86400000) || !this.app.canPublishChecks(snapshot.metadata)) return;
    const { repository, repositoryId, runId, runAttempt, workflow, startedAtMs, headSha, baseSha } = snapshot.metadata;
    const target = { repository, repositoryId, runId, runAttempt, workflow, startedAtMs, headSha, baseSha,
      branch: snapshot.run.baseBranch };
    this.store.db.prepare('INSERT OR IGNORE INTO impact_checks(run_key, target, due) VALUES (?, ?, ?)')
      .run(run.id, JSON.stringify(target), this.now());
    this.retry();
  }

  // A baseline may arrive after the PR's final report. Retry independently
  // from report ingestion, including across a collector restart.
  retry() {
    if (this.active || this.signal.aborted) return;
    this.active = this.drain().catch(() => {
      if (!this.signal.aborted) this.onWarning('Could not process pending impact checks.');
    }).finally(() => { this.active = null; });
  }

  async drain() {
    const db = this.store.db;
    const due = db.prepare('SELECT * FROM impact_checks WHERE due <= ? ORDER BY due LIMIT 3').all(this.now());
    for (const row of due) {
      this.signal.throwIfAborted();
      const head = JSON.parse(row.target);
      const run = this.store.run(row.run_key);
      let finished = false;
      try {
        // Retire pending checks when permission is withdrawn. Re-approval
        // only covers runs that start under the new grant.
        const eligible = run && run.repositoryId === head.repositoryId && run.repository === head.repository
          && head.startedAtMs >= this.now() - 86400000 && this.app.canPublishChecks(head);
        finished = !eligible || await this.publish(run, head);
      } catch {
        if (!row.attempts && !this.signal.aborted && this.app.canPublishChecks(head))
          this.onWarning(`Could not publish package impact for ${head.repository} run ${head.runId}.`);
      }
      const next = finished || row.attempts >= 8 ? null : this.now() + Math.min(300000, 30000 * 2 ** row.attempts);
      db.prepare('UPDATE impact_checks SET due = ?, attempts = attempts + 1 WHERE run_key = ?').run(next, row.run_key);
    }
  }

  async publish(run, head) {
    const { app, packages, signal, store } = this;
    if (!await app.isRepositoryConnected(head)) return;
    let base, output;
    for (const candidate of candidates(store, head, head.branch)) {
      const query = new URLSearchParams({ impact: '', brief: '', baseline: candidate.id });
      const read = () => packages.query(run, query, new Set([head.repositoryId]));
      let report = await read();
      if (report.pending) {
        await packages.index.queue;
        signal.throwIfAborted();
        report = await read();
      }
      if (report.pending || report.unavailable) return;
      output = impactCheck(report);
      if (output) { base = candidate; break; }
    }
    if (!output) return;

    const sha = head.headSha;
    const path = `/repos/${head.repository}`;
    const id = `nix-ci-build:${head.runId}:${head.runAttempt}`;
    const token = await app.installationToken(head, { checks: true, signal });
    if (!token) return;
    // A previous POST may have succeeded even if its response was lost.
    const list = await app.request(`${path}/commits/${sha}/check-runs?app_id=${app.config.appId}&check_name=${encodeURIComponent(name)}&filter=all&per_page=100`, token, { signal });
    if (!list.check_runs.some(check => check.external_id === id && String(check.app?.id) === String(app.config.appId))) {
      if (list.total_count > list.check_runs.length || !await app.verifyChecks(head, signal)) return;
      const comparison = base.headSha === head.baseSha ? 'PR base' : 'Earlier successful push on the base branch (exact PR base unavailable)';
      const details = app.config.publicUrl + runPath(run.id) + '?view=impact&baseline=' + encodeURIComponent(base.id);
      const summary = `${comparison} · \`${base.headSha.slice(0, 12)}\` → \`${sha.slice(0, 12)}\`\n\n${output.summary}`;
      await app.request(path + '/check-runs', token, { signal, method: 'POST', body: {
        name, head_sha: sha, external_id: id, status: 'completed', conclusion: 'neutral',
        details_url: details, output: { title: output.title, summary },
      } });
    }
    return true;
  }
}

import test from 'node:test';
import assert from 'node:assert/strict';
import { runKeyFromPath, runPath, isRunRepository } from './run-links.mjs';
import { predictedReportUrl } from './run.mjs';

test('CI and the browser agree on repository, run and retry without rounding IDs', () => {
  const run = { repository: 'Owner/Build.Tools_2', runId: '99999999999999999', runAttempt: 3 };
  const key = 'github:owner/build.tools_2:99999999999999999:3';
  const path = '/owner/build.tools_2/runs/99999999999999999/attempts/3';
  assert.equal(runPath(key), path);
  assert.equal(predictedReportUrl('https://example.org/', { run }), 'https://example.org' + path);
  assert.equal(runKeyFromPath(path + '/'), key);
  assert.equal(runKeyFromPath('/runs/' + encodeURIComponent(key)), null);
  assert.ok(isRunRepository(key, run.repository));
  assert.ok(!isRunRepository(key, 'different/project'));
});

test('non-GitHub IDs stay opaque and arbitrary paths do not become run routes', () => {
  for (const key of ['github:local/build:my-fixture:1', 'arbitrary?#/key', 'github:owner/..:11:1']) {
    assert.equal(runPath(key), '/runs/' + encodeURIComponent(key));
    assert.equal(runKeyFromPath(runPath(key)), key);
  }
  for (const path of ['/runs/%zz', '/runs/a/b', '/connections', '/app.js', '/a/b/runs/10/attempts/0', '//a/b/runs/10/attempts/1']) {
    assert.equal(runKeyFromPath(path), null);
  }
});

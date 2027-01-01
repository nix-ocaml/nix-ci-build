import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtemp, mkdir, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { delimiter, join } from 'node:path';
import { fileURLToPath } from 'node:url';

test('the action selects the executable output of a builder with out and man outputs', { skip: process.platform === 'win32' }, async t => {
  const directory = await mkdtemp(join(tmpdir(), 'nix-ci-action-outputs-'));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const tools = join(directory, 'tools'), out = join(directory, 'out'), man = join(directory, 'man');
  await mkdir(tools);
  await mkdir(join(out, 'bin'), { recursive: true });
  const requested = join(directory, 'requested.json'), ran = join(directory, 'ran.json');
  await writeFile(join(tools, 'nix'), `#!${process.execPath}
    const fs = require('node:fs'), args = process.argv.slice(2);
    fs.writeFileSync(${JSON.stringify(requested)}, JSON.stringify(args));
    console.log(args.at(-1).endsWith('^out') ? ${JSON.stringify(out)} : ${JSON.stringify(`${man}\n${out}`)});
  `, { mode: 0o755 });
  await writeFile(join(out, 'bin/nix-ci-build'), `#!${process.execPath}
    require('node:fs').writeFileSync(${JSON.stringify(ran)}, JSON.stringify(process.argv.slice(2)));
  `, { mode: 0o755 });
  const action = fileURLToPath(new URL('../action/index.mjs', import.meta.url));
  for (const reference of ['github:example/builder/reviewed', 'github:example/builder/reviewed#package^*']) {
    let log = '';
    const child = spawn(process.execPath, [action], { cwd: directory, env: {
      PATH: `${tools}${delimiter}${process.env.PATH}`,
      HOME: process.env.HOME,
      'INPUT_BUILDER-FLAKE': reference,
      'INPUT_REPORT-DIR': join(directory, 'report'),
    }, stdio: ['ignore', 'pipe', 'pipe'] });
    child.stdout.on('data', chunk => { log += chunk; });
    child.stderr.on('data', chunk => { log += chunk; });
    const outcome = await new Promise((resolve, reject) => {
      child.once('error', reject);
      child.once('close', (code, signal) => resolve({ code, signal }));
    });
    assert.deepEqual(outcome, { code: 0, signal: null }, log);
    const args = JSON.parse(await readFile(requested, 'utf8'));
    assert.equal(args.at(-1), reference.split('^')[0] + '^out');
    assert.deepEqual(JSON.parse(await readFile(ran, 'utf8')), ['--report-dir', join(directory, 'report')]);
  }
});

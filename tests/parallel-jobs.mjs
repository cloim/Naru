import { mkdtempSync, mkdirSync, writeFileSync, readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { setTimeout as sleep } from 'node:timers/promises';
import assert from 'node:assert/strict';
const root = mkdtempSync(join(tmpdir(), 'naru-queue-'));
const config = join(root, '.config', 'Naru'),
  jobs = join(root, 'jobs');
mkdirSync(config, { recursive: true });
mkdirSync(jobs);
const write = (f, v) => writeFileSync(f, JSON.stringify(v));
write(join(config, 'app.json'), { port: 0 });
write(join(config, 'settings.json'), { maxParallelJobs: 2, autoStart: false });
const ids = Array.from({ length: 5 }, () => randomUUID());
const file = (i) => join(jobs, ids[i] + '.json');
const read = (i) => JSON.parse(readFileSync(file(i), 'utf8'));
for (const [i, key] of ['a', 'a', 'b', 'c', 'd'].entries()) {
  const job = {
    id: ids[i],
    type: 'containerAction',
    createdAt: new Date().toISOString(),
    state: 'queued',
    scheduled: true,
    order: i,
    containerIds: [key.repeat(64)],
    engineId: 'local',
    engineScopeId: i === 4 ? 'remote' : 'local',
  };
  if (i === 0) Object.assign(job, { state: 'running', pid: process.pid, slots: 1 });
  write(file(i), job);
  // Invalid payload ensures a real worker exits before reaching the engine.
  write(join(jobs, ids[i] + '.input.json.private'), { action: 'invalid' });
}
const server = spawn('target/debug/naru.exe', ['--serve'], {
  windowsHide: true,
  env: { ...process.env, NARU_DATA_DIR: root, USERPROFILE: root, NARU_API_ONLY: '1' },
  stdio: 'ignore',
});
async function waitFor(indices) {
  for (let i = 0; i < 150; i++) {
    if (indices.every((n) => read(n).state === 'failed')) return;
    if (server.exitCode !== null) throw Error('server exit ' + server.exitCode);
    await sleep(100);
  }
  throw Error('timeout ' + ids.map((_, i) => read(i).state));
}
try {
  await waitFor([2, 3, 4]);
  assert.equal(read(1).state, 'queued');
  assert.equal(read(1).dispatchedAt, undefined);
  assert.ok(read(2).finishedAt <= read(3).dispatchedAt);
  assert.equal(read(2).slots, 1);
  assert.match(read(2).error, /action/);
  write(file(0), { ...read(0), state: 'succeeded' });
  await waitFor([1]);
  assert.match(read(1).error, /action/);
  console.log('Worker queue recovery, capacity, failure isolation and conflict release passed');
} finally {
  server.kill();
}
